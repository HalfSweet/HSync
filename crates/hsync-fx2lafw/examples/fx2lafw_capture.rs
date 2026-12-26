//! Captures from an fx2lafw analyzer, loading its firmware first when it needs it, and writes
//! the samples one byte each, D`n` in bit `n` (sigrok-cli's `-O binary` layout).
//!
//! `cargo run -p hsync-fx2lafw --example fx2lafw_capture -- <firmware dir> <rate> <samples> <out>`

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hsync_driver::{
    CandidateStatus, CapturePlan, DeviceManager, DriverError, FirmwareDir, OptionKey, OptionValue,
    Packet,
};
use hsync_fx2lafw::Fx2lafwDriver;

const RESTART_TIMEOUT: Duration = Duration::from_secs(8);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, rate, samples, out] = &args[..] else {
        return Err("usage: fx2lafw_capture <firmware dir> <rate> <samples> <out>".into());
    };
    let (rate, samples): (u64, u64) = (rate.parse()?, samples.parse()?);
    let driver = Fx2lafwDriver::new(FirmwareDir(PathBuf::from(dir)));
    let manager = DeviceManager::new(vec![std::sync::Arc::new(driver)]);
    let mut candidate = manager
        .scan()
        .into_iter()
        .next()
        .ok_or("no fx2lafw analyzer found")?;
    if candidate.status == CandidateStatus::NeedsFirmware {
        let loaded = Instant::now();
        match manager.open(&candidate) {
            Err(DriverError::Restarting) => {}
            other => return Err(format!("loading the firmware: {:?}", other.err()).into()),
        }
        candidate = loop {
            if loaded.elapsed() > RESTART_TIMEOUT {
                return Err("the device did not come back running fx2lafw".into());
            }
            std::thread::sleep(Duration::from_millis(250));
            if let Some(ready) = manager
                .scan()
                .into_iter()
                .find(|c| c.id == candidate.id && c.status == CandidateStatus::Ready)
            {
                break ready;
            }
        };
        println!(
            "loaded the firmware, back in {} ms",
            loaded.elapsed().as_millis()
        );
    }
    let mut device = manager.open(&candidate)?;
    println!("{:?}", device.info());
    device.set_option(OptionKey::Samplerate, &OptionValue::Integer(rate))?;
    device.set_option(OptionKey::SampleLimit, &OptionValue::Integer(samples))?;

    let (sink, packets) = crossbeam_channel::unbounded();
    let started = Instant::now();
    let acquisition = device.start(CapturePlan::default(), sink)?;
    let mut channels = Vec::new();
    let mut cross = Vec::new();
    let reason = loop {
        match packets.recv_timeout(Duration::from_secs(30))? {
            Packet::Start { channels: c, .. } => channels = c,
            Packet::Logic(bytes) => cross.extend_from_slice(&bytes),
            Packet::End(reason) => break reason,
            other => println!("{other:?}"),
        }
    };
    acquisition.wait();
    let elapsed = started.elapsed();

    // Back from the cross format to one byte per sample.
    let words = channels.len() * 8;
    let mut bytes = Vec::with_capacity(cross.len() / channels.len().max(1) * 8);
    for group in cross.chunks_exact(words) {
        for sample in 0..64 {
            let mut byte = 0u8;
            for (place, &channel) in channels.iter().enumerate() {
                let word = u64::from_le_bytes(
                    group[place * 8..place * 8 + 8]
                        .try_into()
                        .expect("a whole word"),
                );
                byte |= ((word >> sample & 1) as u8) << channel;
            }
            bytes.push(byte);
        }
    }
    std::fs::write(out, &bytes)?;
    println!(
        "{reason:?}: {} samples in {:.0} ms ({:.1} MS/s effective)",
        bytes.len(),
        elapsed.as_secs_f64() * 1e3,
        bytes.len() as f64 / elapsed.as_secs_f64() / 1e6
    );
    Ok(())
}
