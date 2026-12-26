//! A running capture: bulk transfers from the data endpoint, converted to the cross format.
//!
//! The firmware samples until its FIFO is full and then stops for good: the GPIF waveform
//! branches to idle on a full FIFO and `gpif_poll()` resets the endpoint
//! (`gpif-acquisition.c`). Samples are never dropped silently, but a host that falls behind
//! sees the stream end early: a transfer that completes short, or no transfer completing at
//! all. Either, before the requested samples are in, ends the capture as an overflow, never
//! as complete. There is no stop request: a capture ends by no longer reading, after which the
//! FIFO fills and the firmware goes idle by itself, resetting the FIFO.
//!
//! The queued transfers are left to complete rather than cancelled. Cancelling them during a
//! fast stream (24 MHz) leaves the next capture, at any rate, with 512-byte packets up to four
//! places out of order, even inside one transfer; measured on a clone with fx2lafw 0.1.7 and
//! reproduced with sigrok-cli, so a race in how the firmware resets its FIFO while a packet is
//! under way. With the transfers completed first it did not happen in 22 captures.
//!
//! Until it does, a new start is not safe: the firmware's `gpif_acquisition_prepare()` waits
//! for the running waveform to end, and transfers of a new capture keep draining it, so the
//! new capture would get the old waveform's samples and leave its own prepared for the one
//! after (seen at 50 kHz followed by 20 kHz). A capture therefore ends only once the FIFO has
//! had time to fill ([`quiet_time`]), and an opened device is first [`settle`]d.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use hsync_core::{ChannelIndex, UiError};
use hsync_driver::usb::{BulkIn, UsbError, transfers_within};
use hsync_driver::{Acquisition, DriverError, EndReason, Packet};

use crate::convert::Converter;
use crate::protocol::{DATA_ENDPOINT, Link};
use crate::rate;
use crate::trigger::{Trigger, Waiting};

/// The endpoint's packet size at high speed; transfers are whole packets.
const PACKET: usize = 512;
/// The largest transfer: about 10 ms of samples at 24 MHz.
const MAX_TRANSFER: usize = 256 << 10;
/// Transfers kept queued, when the system's budget allows: about 160 ms at 24 MHz.
const TRANSFERS: usize = 16;
/// How long a transfer may take beyond its own filling time before the stream counts as
/// stalled.
const MIN_STALL: Duration = Duration::from_millis(500);
/// How often a waiting capture looks at its stop request.
const POLL: Duration = Duration::from_millis(20);
/// The firmware's FIFO for the data endpoint: four buffers of 1024 bytes (`EP2CFG` in
/// `setup_endpoints()` of `fx2lafw.c`).
const FIFO: u64 = 4 * 1024;
/// How long cancelled transfers get to complete.
const CANCEL_GRACE: Duration = Duration::from_secs(1);

/// What one capture samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub samplerate: u64,
    /// Samples to capture: a whole number of groups.
    pub samples: u64,
    /// The enabled channels, ascending.
    pub channels: Vec<u8>,
    /// The trigger to wait for, with the samples to keep before it; none to start at once.
    pub trigger: Option<(Trigger, u64)>,
}

/// The size of each transfer, about 10 ms of samples, and how many to keep queued.
pub(crate) fn transfers(samplerate: u64, budget: Option<usize>) -> (usize, usize) {
    let size = usize::try_from(samplerate / 100)
        .unwrap_or(MAX_TRANSFER)
        .next_multiple_of(PACKET)
        .clamp(PACKET, MAX_TRANSFER);
    (size, transfers_within(budget, size, TRANSFERS))
}

/// How long the stream may go without a completed transfer: four times a transfer's filling
/// time, and never under [`MIN_STALL`].
pub(crate) fn stall_timeout(samplerate: u64, size: usize) -> Duration {
    let filling = Duration::from_secs_f64(size as f64 / samplerate.max(1) as f64);
    (filling * 4).max(MIN_STALL)
}

/// How long, once nothing reads the data endpoint, the firmware takes at most to fill its FIFO
/// at `samplerate` and go idle, with a margin: twice the filling time and 10 ms.
pub(crate) fn quiet_time(samplerate: u64) -> Duration {
    Duration::from_secs_f64(2.0 * FIFO as f64 / samplerate.max(1) as f64)
        + Duration::from_millis(10)
}

/// Brings a device that may have a waveform running or prepared, left by another program or
/// an ended one, to idle: a queued transfer starts a prepared waveform, and once it is
/// cancelled any waveform stops within the slowest rate's [`quiet_time`].
pub(crate) fn settle(link: &Link) -> Result<(), DriverError> {
    let mut bulk = link.usb().bulk_in(DATA_ENDPOINT)?;
    bulk.submit(PACKET);
    let leftover =
        matches!(bulk.next(Duration::from_millis(50)), Some(Ok(data)) if !data.is_empty());
    cancel(bulk.as_mut());
    if leftover {
        log::info!("an fx2lafw capture was still running; waiting for it to stop");
    }
    std::thread::sleep(quiet_time(rate::SAMPLERATES[0]));
    Ok(())
}

/// The overflow the firmware's early end means.
fn overflow() -> EndReason {
    EndReason::Failed(UiError::new("error.device.fx2lafw.overflow"))
}

fn failed(error: UsbError) -> EndReason {
    if error.is_disconnected() {
        EndReason::Detached
    } else {
        EndReason::Failed(UiError::from(&DriverError::Usb(error)))
    }
}

/// Queues the transfers, starts the firmware sampling and streams on a thread of its own.
/// `busy` is set until the capture has ended.
pub(crate) fn start(
    link: &Link,
    plan: Plan,
    sink: Sender<Packet>,
    busy: Arc<AtomicBool>,
) -> Result<Box<dyn Acquisition>, DriverError> {
    let command = rate::start_command(plan.samplerate)
        .ok_or_else(|| DriverError::Localized(UiError::new("error.device.fx2lafw.samplerate")))?;
    let (size, count) = transfers(plan.samplerate, link.usb().transfer_budget());
    let mut bulk = link.usb().bulk_in(DATA_ENDPOINT)?;
    // Queued before the start, so that the firmware's FIFO drains from its first sample.
    for _ in 0..count {
        bulk.submit(size);
    }
    if let Err(error) = link.start(command) {
        cancel(bulk.as_mut());
        return Err(error);
    }
    log::debug!(
        "fx2lafw capture of {} samples at {} Hz on {:?}: {count} transfers of {size} bytes, start {command:?}",
        plan.samples,
        plan.samplerate,
        plan.channels
    );
    let _ = sink.send(Packet::Start {
        channels: plan
            .channels
            .iter()
            .map(|&c| ChannelIndex::from(c))
            .collect(),
        samplerate: plan.samplerate,
        analog: Vec::new(),
    });
    let stop = Arc::new(AtomicBool::new(false));
    busy.store(true, Ordering::Release);
    let worker = Worker {
        bulk,
        size,
        stall: stall_timeout(plan.samplerate, size),
        quiet: quiet_time(plan.samplerate),
        remaining: plan.samples,
        waiting: plan
            .trigger
            .map(|(trigger, pre)| Waiting::new(trigger, pre)),
        converter: Converter::new(plan.channels),
        sink,
        stop: stop.clone(),
    };
    let thread = std::thread::Builder::new()
        .name("fx2lafw capture".to_owned())
        .spawn(move || {
            worker.run();
            busy.store(false, Ordering::Release);
        });
    match thread {
        Ok(thread) => Ok(Box::new(Running {
            stop,
            thread: Some(thread),
        })),
        Err(error) => {
            log::warn!("starting the fx2lafw capture thread: {error}");
            Err(DriverError::Localized(UiError::new(
                "error.device.fx2lafw.captureThread",
            )))
        }
    }
}

/// Cancels every pending transfer and waits, bounded, for them to complete.
fn cancel(bulk: &mut dyn BulkIn) {
    bulk.cancel_all();
    let deadline = Instant::now() + CANCEL_GRACE;
    while bulk.pending() > 0 && Instant::now() < deadline {
        let _ = bulk.next(POLL);
    }
    if bulk.pending() > 0 {
        log::warn!(
            "{} fx2lafw transfers did not complete after cancelling",
            bulk.pending()
        );
    }
}

struct Worker {
    bulk: Box<dyn BulkIn>,
    size: usize,
    stall: Duration,
    /// See [`quiet_time`].
    quiet: Duration,
    remaining: u64,
    /// Until the trigger fires.
    waiting: Option<Waiting>,
    converter: Converter,
    sink: Sender<Packet>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn run(mut self) {
        let reason = self.receive();
        // Let the queued transfers complete rather than cancelling them mid-stream, so that the
        // firmware's FIFO fills, and its FIFO reset runs, while no IN transfer is under way.
        let deadline = Instant::now() + self.stall;
        while self.bulk.pending() > 0 && Instant::now() < deadline {
            if let Some(Err(_)) = self.bulk.next(POLL) {
                break;
            }
        }
        cancel(self.bulk.as_mut());
        // Until the firmware is idle, a new capture must not start (see the module).
        std::thread::sleep(self.quiet);
        log::debug!("fx2lafw capture ended: {reason:?}");
        let _ = self.sink.send(Packet::End(reason));
    }

    fn receive(&mut self) -> EndReason {
        let mut last = Instant::now();
        let mut out = Vec::new();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return EndReason::Stopped;
            }
            let data = match self.bulk.next(POLL) {
                None if last.elapsed() > self.stall => {
                    log::warn!(
                        "no fx2lafw transfer completed for {:?} with {} samples to go",
                        last.elapsed(),
                        self.remaining
                    );
                    return overflow();
                }
                None => continue,
                Some(Err(error)) => return failed(error),
                Some(Ok(data)) => data,
            };
            last = Instant::now();
            let mut samples = &data[..];
            if let Some(waiting) = &mut self.waiting {
                let Some((history, at)) = waiting.scan(&data) else {
                    if data.len() < self.size {
                        log::warn!(
                            "short fx2lafw transfer of {} of {} bytes before the trigger",
                            data.len(),
                            self.size
                        );
                        return overflow();
                    }
                    self.bulk.submit(self.size);
                    continue;
                };
                let pre = history.len() as u64;
                log::debug!("fx2lafw trigger fired with {pre} samples before it");
                if self.sink.send(Packet::Trigger { sample: pre }).is_err() {
                    return EndReason::Stopped;
                }
                out.clear();
                self.converter.push(&history, &mut out);
                if !out.is_empty()
                    && self
                        .sink
                        .send(Packet::Logic(std::mem::take(&mut out)))
                        .is_err()
                {
                    return EndReason::Stopped;
                }
                self.remaining -= pre;
                self.waiting = None;
                samples = &data[at..];
            }
            let take = samples
                .len()
                .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
            out.clear();
            self.converter.push(&samples[..take], &mut out);
            if !out.is_empty()
                && self
                    .sink
                    .send(Packet::Logic(std::mem::take(&mut out)))
                    .is_err()
            {
                return EndReason::Stopped;
            }
            self.remaining -= take as u64;
            if self.remaining == 0 {
                return EndReason::Completed;
            }
            if data.len() < self.size {
                log::warn!(
                    "short fx2lafw transfer of {} of {} bytes with {} samples to go",
                    data.len(),
                    self.size,
                    self.remaining
                );
                return overflow();
            }
            self.bulk.submit(self.size);
        }
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Acquisition for Running {
    fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    fn wait(mut self: Box<Self>) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_transfers_to_about_10_ms_in_whole_packets() {
        assert_eq!(transfers(24_000_000, None), (240_128, TRANSFERS));
        assert_eq!(transfers(1_000_000, None), (10_240, TRANSFERS));
        assert_eq!(transfers(20_000, None), (512, TRANSFERS));
        // A tight usbfs budget keeps fewer, never none.
        assert_eq!(transfers(24_000_000, Some(1 << 20)).1, 4);
        assert_eq!(transfers(24_000_000, Some(1)).1, 1);
    }

    #[test]
    fn waits_for_the_fifo_to_fill_twice_over() {
        assert_eq!(
            quiet_time(20_000),
            Duration::from_millis(419) + Duration::from_micros(600)
        );
        assert_eq!(
            quiet_time(24_000_000),
            Duration::from_micros(10_341) + Duration::from_nanos(333)
        );
    }

    #[test]
    fn allows_four_filling_times_and_at_least_half_a_second() {
        assert_eq!(stall_timeout(24_000_000, 240_128), MIN_STALL);
        assert_eq!(stall_timeout(1_000, 1_000), Duration::from_secs(4));
    }
}
