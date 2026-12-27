//! Captures replayed against a scripted device: what is requested of it, in which order, and
//! how the stream ending early is reported.

use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use hsync_core::UiError;
use hsync_driver::mock::{MockDevice, MockTransport, UsbCall};
use hsync_driver::usb::UsbError;
use hsync_driver::{CapturePlan, Device, DriverError, EndReason, OptionKey, OptionValue, Packet};
use hsync_fx2lafw::Fx2lafwDevice;
use hsync_fx2lafw::protocol::{DATA_ENDPOINT, Link, Version};

/// What the data endpoint does with each transfer, in turn; full transfers after the script.
#[derive(Clone)]
enum Answer {
    /// Completes it with as many bytes as it asked for.
    Full,
    /// Completes it with this many bytes.
    Short(usize),
    /// Leaves it pending.
    Nothing,
    /// The device has gone.
    Gone,
}

struct Analyzer {
    script: Vec<Answer>,
    /// Samples sent so far; sample `n` is byte `n`, so the order shows in the data.
    sent: usize,
}

impl Analyzer {
    fn new(script: Vec<Answer>) -> Self {
        Self { script, sent: 0 }
    }

    fn samples(&mut self, length: usize) -> Vec<u8> {
        let data = (self.sent..self.sent + length).map(|n| n as u8).collect();
        self.sent += length;
        data
    }
}

impl MockDevice for Analyzer {
    fn control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<(), UsbError> {
        Ok(())
    }
    fn control_in(&mut self, _: u8, _: u16, _: u16, _: u16) -> Result<Vec<u8>, UsbError> {
        Ok(vec![1, 4])
    }
    fn bulk_out(&mut self, _: u8, _: &[u8]) -> Result<(), UsbError> {
        Ok(())
    }
    fn bulk_in(&mut self, endpoint: u8, length: usize) -> Option<Result<Vec<u8>, UsbError>> {
        assert_eq!(endpoint, DATA_ENDPOINT);
        let answer = if self.script.is_empty() {
            Answer::Full
        } else {
            self.script[0].clone()
        };
        match answer {
            Answer::Nothing => return None,
            Answer::Gone => {
                return Some(Err(UsbError::Transfer(
                    nusb::transfer::TransferError::Disconnected,
                )));
            }
            _ => {}
        }
        self.script.drain(..1.min(self.script.len()));
        Some(Ok(match answer {
            Answer::Short(bytes) => self.samples(bytes),
            _ => self.samples(length),
        }))
    }
}

fn device(script: Vec<Answer>) -> (Arc<MockTransport<Analyzer>>, Fx2lafwDevice) {
    let usb = Arc::new(MockTransport::new(Analyzer::new(script)));
    let device = Fx2lafwDevice::new(
        Link::new(usb.clone()),
        Version { major: 1, minor: 4 },
        "fx2lafw:test".to_owned(),
    );
    (usb, device)
}

fn set(device: &mut Fx2lafwDevice, rate: u64, samples: u64) {
    device
        .set_option(OptionKey::Samplerate, &OptionValue::Integer(rate))
        .expect("rate");
    device
        .set_option(OptionKey::SampleLimit, &OptionValue::Integer(samples))
        .expect("limit");
}

/// The packets of a capture up to its end.
fn collect(packets: &Receiver<Packet>) -> Vec<Packet> {
    let mut all = Vec::new();
    loop {
        let packet = packets
            .recv_timeout(Duration::from_secs(10))
            .expect("the capture ends");
        let end = matches!(packet, Packet::End(_));
        all.push(packet);
        if end {
            return all;
        }
    }
}

/// Every sample of the logic packets, back to one byte each with D`n` in bit `n`.
fn samples(packets: &[Packet], channels: &[u8]) -> Vec<u8> {
    let cross: Vec<u8> = packets
        .iter()
        .filter_map(|packet| match packet {
            Packet::Logic(bytes) => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let mut out = Vec::new();
    for group in cross.chunks(channels.len() * 8) {
        for sample in 0..64 {
            let mut byte = 0u8;
            for (place, &channel) in channels.iter().enumerate() {
                let word = u64::from_le_bytes(group[place * 8..][..8].try_into().expect("a word"));
                byte |= ((word >> sample & 1) as u8) << channel;
            }
            out.push(byte);
        }
    }
    out
}

fn end(packets: &[Packet]) -> &EndReason {
    match packets.last() {
        Some(Packet::End(reason)) => reason,
        other => panic!("no end: {other:?}"),
    }
}

fn overflow() -> EndReason {
    EndReason::Failed(UiError::new("error.device.fx2lafw.overflow"))
}

#[test]
fn queues_the_transfers_before_starting_and_delivers_exactly_the_requested_samples() {
    let (usb, mut device) = device(Vec::new());
    set(&mut device, 1_000_000, 30 * 1024);
    let (sink, packets) = crossbeam_channel::unbounded();
    let acquisition = device.start(CapturePlan::default(), sink).expect("start");
    let packets = collect(&packets);
    acquisition.wait();

    assert_eq!(
        packets[0],
        Packet::Start {
            channels: (0..8).collect(),
            samplerate: 1_000_000,
            analog: Vec::new(),
        }
    );
    assert_eq!(end(&packets), &EndReason::Completed);
    let expected: Vec<u8> = (0..30 * 1024).map(|n: usize| n as u8).collect();
    assert_eq!(samples(&packets, &[0, 1, 2, 3, 4, 5, 6, 7]), expected);

    // 1 MHz: transfers of 10 ms in whole packets, 16 of them, then the start command for
    // 48 MHz / 48.
    let calls = usb.calls();
    let submit = UsbCall::BulkInSubmit {
        endpoint: DATA_ENDPOINT,
        length: 10_240,
    };
    assert_eq!(calls[..16], vec![submit; 16][..]);
    assert_eq!(
        calls[16],
        UsbCall::ControlOut {
            request: 0xb1,
            value: 0,
            index: 0,
            data: vec![0x40, 0x00, 47],
        }
    );
}

#[test]
fn sends_only_the_enabled_channels() {
    let (_, mut device) = device(Vec::new());
    set(&mut device, 1_000_000, 1024);
    device.set_enabled_channels(&[1, 6]).expect("channels");
    let (sink, packets) = crossbeam_channel::unbounded();
    device
        .start(CapturePlan::default(), sink)
        .expect("start")
        .wait();
    let packets = collect(&packets);
    let Packet::Start { channels, .. } = &packets[0] else {
        panic!("no start: {:?}", packets[0]);
    };
    assert_eq!(channels, &vec![1, 6]);
    let expected: Vec<u8> = (0..1024).map(|n: usize| n as u8 & 0b0100_0010).collect();
    assert_eq!(samples(&packets, &[1, 6]), expected);
}

#[test]
fn a_short_transfer_before_the_end_is_an_overflow_not_a_complete_capture() {
    let (_, mut device) = device(vec![Answer::Full, Answer::Short(512)]);
    set(&mut device, 1_000_000, 100 * 1024);
    let (sink, packets) = crossbeam_channel::unbounded();
    device
        .start(CapturePlan::default(), sink)
        .expect("start")
        .wait();
    let packets = collect(&packets);
    assert_eq!(end(&packets), &overflow());
    // What came before the overflow is intact and in order.
    let expected: Vec<u8> = (0..10_240 + 512).map(|n: usize| n as u8).collect();
    assert_eq!(samples(&packets, &[0, 1, 2, 3, 4, 5, 6, 7]), expected);
}

#[test]
fn a_stream_that_stops_coming_is_an_overflow() {
    let (_, mut device) = device(vec![Answer::Full, Answer::Nothing]);
    set(&mut device, 1_000_000, 100 * 1024);
    let (sink, packets) = crossbeam_channel::unbounded();
    device
        .start(CapturePlan::default(), sink)
        .expect("start")
        .wait();
    let packets = collect(&packets);
    assert_eq!(end(&packets), &overflow());
}

#[test]
fn a_device_that_goes_away_is_detached() {
    let (_, mut device) = device(vec![Answer::Full, Answer::Gone]);
    set(&mut device, 1_000_000, 100 * 1024);
    let (sink, packets) = crossbeam_channel::unbounded();
    device
        .start(CapturePlan::default(), sink)
        .expect("start")
        .wait();
    assert_eq!(end(&collect(&packets)), &EndReason::Detached);
}

#[test]
fn stopping_ends_as_stopped_and_settings_are_refused_until_it_has() {
    // No transfer completes; the stop comes long before that counts as a stall.
    let (_, mut device) = device(vec![Answer::Nothing]);
    set(&mut device, 1_000_000, 1 << 30);
    let (sink, packets) = crossbeam_channel::unbounded();
    let acquisition = device.start(CapturePlan::default(), sink).expect("start");
    let first = packets.recv_timeout(Duration::from_secs(5)).expect("start");
    assert!(matches!(first, Packet::Start { .. }));
    assert!(matches!(
        device.set_option(OptionKey::Samplerate, &OptionValue::Integer(24_000_000)),
        Err(DriverError::Localized(error)) if error.code == "error.device.fx2lafw.captureRunning"
    ));
    acquisition.stop();
    acquisition.wait();
    let rest = collect(&packets);
    assert_eq!(end(&rest), &EndReason::Stopped);
    device
        .set_option(OptionKey::Samplerate, &OptionValue::Integer(24_000_000))
        .expect("idle again once ended");
}

#[test]
fn offers_only_rates_it_can_set_and_limits_in_whole_kibisamples() {
    let (_, mut device) = device(Vec::new());
    for rate in [20_000_000, 48_000_000, 7] {
        assert!(
            device
                .set_option(OptionKey::Samplerate, &OptionValue::Integer(rate))
                .is_err(),
            "{rate}"
        );
    }
    for limit in [0, 1000, 1025] {
        assert!(
            device
                .set_option(OptionKey::SampleLimit, &OptionValue::Integer(limit))
                .is_err(),
            "{limit}"
        );
    }
    let rates = device
        .options()
        .into_iter()
        .find(|option| option.key == OptionKey::Samplerate)
        .expect("a rate option");
    assert_eq!(
        rates.kind,
        hsync_driver::OptionKind::Integers {
            values: hsync_fx2lafw::rate::SAMPLERATES.to_vec()
        }
    );
}

#[test]
fn refuses_a_capture_without_channels() {
    let (usb, mut device) = device(Vec::new());
    device.set_enabled_channels(&[]).expect("none");
    let (sink, _packets) = crossbeam_channel::unbounded();
    assert!(matches!(
        device.start(CapturePlan::default(), sink),
        Err(DriverError::Localized(error)) if error.code == "error.device.fx2lafw.noChannels"
    ));
    assert!(usb.calls().is_empty(), "nothing reached the device");
}

#[test]
fn a_trigger_keeps_its_share_of_the_capture_before_it_and_marks_where_it_fell() {
    use hsync_core::TriggerCondition;
    // Sample n is n as a byte, so D7 rises at every n = 128 mod 256. With 1024 samples to keep
    // before it, the trigger arms at sample 1024 and fires at 1152.
    let (_, mut device) = device(Vec::new());
    set(&mut device, 1_000_000, 10 * 1024);
    let plan = CapturePlan {
        triggers: vec![(7, TriggerCondition::Rise)],
        trigger_position: 10,
        ..CapturePlan::default()
    };
    let (sink, packets) = crossbeam_channel::unbounded();
    device.start(plan, sink).expect("start").wait();
    let packets = collect(&packets);
    assert_eq!(packets[1], Packet::Trigger { sample: 1024 });
    assert_eq!(end(&packets), &EndReason::Completed);
    let expected: Vec<u8> = (128..128 + 10 * 1024).map(|n: usize| n as u8).collect();
    assert_eq!(samples(&packets, &[0, 1, 2, 3, 4, 5, 6, 7]), expected);
}

#[test]
fn an_instant_capture_ignores_the_trigger_and_advanced_triggers_are_refused() {
    use hsync_core::TriggerCondition;
    let (_, mut device) = device(Vec::new());
    set(&mut device, 1_000_000, 1024);
    let plan = CapturePlan {
        triggers: vec![(7, TriggerCondition::Rise)],
        trigger_position: 50,
        instant: true,
        ..CapturePlan::default()
    };
    let (sink, packets) = crossbeam_channel::unbounded();
    device.start(plan, sink).expect("start").wait();
    let packets = collect(&packets);
    assert!(
        !packets
            .iter()
            .any(|packet| matches!(packet, Packet::Trigger { .. }))
    );
    let expected: Vec<u8> = (0..1024).map(|n: usize| n as u8).collect();
    assert_eq!(samples(&packets, &[0, 1, 2, 3, 4, 5, 6, 7]), expected);

    let (sink, _packets) = crossbeam_channel::unbounded();
    let advanced = CapturePlan {
        advanced: Some(hsync_driver::AdvancedTrigger::Stages { stages: Vec::new() }),
        ..CapturePlan::default()
    };
    assert!(matches!(
        device.start(advanced, sink),
        Err(DriverError::Localized(error)) if error.code == "error.device.fx2lafw.triggerType"
    ));
    let (sink, _packets) = crossbeam_channel::unbounded();
    let missing = CapturePlan {
        triggers: vec![(8, TriggerCondition::High)],
        ..CapturePlan::default()
    };
    assert!(matches!(
        device.start(missing, sink),
        Err(DriverError::Localized(error)) if error.code == "error.device.fx2lafw.channel"
    ));
}

#[test]
fn conditions_on_disabled_channels_are_left_out_of_the_trigger() {
    use hsync_core::TriggerCondition;
    // D0 rises at every odd sample and D3 at every n = 8 mod 16, never at the same one, so a
    // trigger that still needed the disabled D3 would never fire. With 1024 samples before it,
    // D0 alone fires at 1025.
    let (_, mut device) = device(Vec::new());
    set(&mut device, 1_000_000, 10 * 1024);
    device.set_enabled_channels(&[0, 1, 2]).expect("channels");
    let plan = CapturePlan {
        triggers: vec![(0, TriggerCondition::Rise), (3, TriggerCondition::Rise)],
        trigger_position: 10,
        ..CapturePlan::default()
    };
    let (sink, packets) = crossbeam_channel::unbounded();
    device.start(plan, sink).expect("start").wait();
    let packets = collect(&packets);
    assert_eq!(packets[1], Packet::Trigger { sample: 1024 });
    assert_eq!(end(&packets), &EndReason::Completed);
    let expected: Vec<u8> = (1..1 + 10 * 1024).map(|n: usize| n as u8 & 0b111).collect();
    assert_eq!(samples(&packets, &[0, 1, 2]), expected);

    // With conditions on disabled channels only, the capture starts at once.
    let plan = CapturePlan {
        triggers: vec![(3, TriggerCondition::Rise)],
        trigger_position: 50,
        ..CapturePlan::default()
    };
    let (sink, packets) = crossbeam_channel::unbounded();
    device.start(plan, sink).expect("start").wait();
    let packets = collect(&packets);
    assert!(
        !packets
            .iter()
            .any(|packet| matches!(packet, Packet::Trigger { .. }))
    );
    assert_eq!(end(&packets), &EndReason::Completed);
}

#[test]
fn a_long_history_arrives_whole_and_in_pieces() {
    use hsync_core::TriggerCondition;
    // 2 Mi samples before the trigger: D7 rises at every n = 128 mod 256, so it fires at
    // 2 Mi + 128 and the capture starts at 128.
    const SAMPLES: usize = 4 << 20;
    let (_, mut device) = device(Vec::new());
    set(&mut device, 24_000_000, SAMPLES as u64);
    let plan = CapturePlan {
        triggers: vec![(7, TriggerCondition::Rise)],
        trigger_position: 50,
        ..CapturePlan::default()
    };
    let (sink, packets) = crossbeam_channel::unbounded();
    device.start(plan, sink).expect("start").wait();
    let packets = collect(&packets);
    assert_eq!(packets[1], Packet::Trigger { sample: 2 << 20 });
    assert_eq!(end(&packets), &EndReason::Completed);
    let expected: Vec<u8> = (128..128 + SAMPLES).map(|n: usize| n as u8).collect();
    assert_eq!(samples(&packets, &[0, 1, 2, 3, 4, 5, 6, 7]), expected);
    // No packet holds more than 1 Mi samples of the 8 channels.
    for packet in &packets {
        if let Packet::Logic(bytes) = packet {
            assert!(bytes.len() <= 1 << 20, "a packet of {} bytes", bytes.len());
        }
    }
}
