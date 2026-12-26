//! Finds an fx2lafw analyzer, loads the firmware into it when it needs it, waits for it to
//! come back and reads its firmware version and chip revision.
//!
//! `cargo run -p hsync-fx2lafw --example fx2lafw_probe -- <firmware dir>`

use std::path::PathBuf;
use std::time::{Duration, Instant};

use hsync_driver::{CandidateStatus, DriverError, FirmwareDir};
use hsync_fx2lafw::Fx2lafwDriver;
use nusb::MaybeFuture;

const RESTART_TIMEOUT: Duration = Duration::from_secs(8);

fn scan(driver: &Fx2lafwDriver) -> Vec<hsync_driver::Candidate> {
    nusb::list_devices()
        .wait()
        .map(|devices| {
            devices
                .filter_map(|usb| driver.identify_usb(&usb))
                .collect()
        })
        .unwrap_or_default()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::args()
        .nth(1)
        .ok_or("usage: fx2lafw_probe <firmware dir>")?;
    let driver = Fx2lafwDriver::new(FirmwareDir(PathBuf::from(dir)));
    let candidate = scan(&driver)
        .into_iter()
        .next()
        .ok_or("no fx2lafw analyzer found")?;
    println!(
        "found {} {} at {}: {:?}",
        candidate.vendor, candidate.model, candidate.id, candidate.status
    );
    let candidate = if candidate.status == CandidateStatus::NeedsFirmware {
        let uploaded = Instant::now();
        match driver.open_link(&candidate) {
            Err(DriverError::Restarting) => {}
            Err(error) => return Err(format!("loading the firmware: {error:?}").into()),
            Ok(_) => return Err("opened without loading the firmware".into()),
        }
        println!(
            "loaded the firmware in {} ms",
            uploaded.elapsed().as_millis()
        );
        loop {
            if uploaded.elapsed() > RESTART_TIMEOUT {
                return Err("the device did not come back running fx2lafw".into());
            }
            std::thread::sleep(Duration::from_millis(250));
            if let Some(ready) = scan(&driver)
                .into_iter()
                .find(|c| c.id == candidate.id && c.status == CandidateStatus::Ready)
            {
                println!("back after {} ms", uploaded.elapsed().as_millis());
                break ready;
            }
        }
    } else {
        candidate
    };
    let opened = driver.open_link(&candidate)?;
    println!(
        "fx2lafw {} on FX2 revision {:#04x}",
        opened.version, opened.chip_revision
    );
    Ok(())
}
