//! Recognising fx2lafw analyzers and loading their firmware.
//!
//! A clone and an original Saleae Logic share the USB id [`VENDOR_ID`]:[`PRODUCT_ID`] and
//! cannot be told apart before firmware runs, so both are offered; sigrok supports both with
//! the same firmware. The firmware only ever goes into the FX2's RAM: the request that loads
//! it ([`hsync_driver::ezusb`]) cannot reach the EEPROM, and unplugging the device brings back
//! what it had.

use std::sync::Arc;

use hsync_driver::usb::NusbTransport;
use hsync_driver::{Candidate, CandidateStatus, Device, Driver, DriverError, FirmwareDir, ezusb};

use crate::device::Fx2lafwDevice;
use crate::firmware;

use crate::protocol::{
    FIRMWARE_FILE, FIRMWARE_PRODUCT, Link, PRODUCT_ID, USB_CONFIGURATION, USB_INTERFACE, VENDOR_ID,
    Version,
};

/// Drives FX2 analyzers running sigrok's fx2lafw firmware, which it reads from the first of
/// its directories that has it.
#[derive(Debug, Clone)]
pub struct Fx2lafwDriver {
    firmware: Vec<FirmwareDir>,
}

/// A device running fx2lafw, opened and checked.
#[derive(Debug)]
pub struct Opened {
    pub link: Link,
    pub version: Version,
    pub chip_revision: u8,
}

impl Fx2lafwDriver {
    /// Reads the firmware from `firmware`, else from where sigrok installs it
    /// ([`firmware::sigrok_dirs`]).
    pub fn new(firmware: FirmwareDir) -> Self {
        let mut dirs = vec![firmware];
        dirs.extend(firmware::sigrok_dirs(|name| std::env::var_os(name)));
        Self::with_dirs(dirs)
    }

    /// Reads the firmware from the first of `dirs` that has it.
    pub fn with_dirs(dirs: Vec<FirmwareDir>) -> Self {
        Self { firmware: dirs }
    }

    /// Where the firmware would be read from, if any of the directories has it.
    pub fn firmware_path(&self) -> Option<std::path::PathBuf> {
        self.firmware
            .iter()
            .map(|dir| dir.0.join(FIRMWARE_FILE))
            .find(|path| path.is_file())
    }

    /// Recognises a USB device of this driver.
    pub fn identify_usb(&self, usb: &nusb::DeviceInfo) -> Option<Candidate> {
        if (usb.vendor_id(), usb.product_id()) != (VENDOR_ID, PRODUCT_ID) {
            return None;
        }
        Some(Candidate {
            id: location(usb),
            driver: crate::DRIVER_NAME,
            vendor: crate::VENDOR.to_owned(),
            model: crate::MODEL.to_owned(),
            status: status(usb.speed(), usb.product_string()),
            usb: Some(usb.clone()),
        })
    }

    /// Opens a candidate running fx2lafw, or loads the firmware into one that is not and
    /// fails with [`DriverError::Restarting`]: it disconnects and comes back running it.
    pub fn open_link(&self, candidate: &Candidate) -> Result<Opened, DriverError> {
        let usb = candidate.usb.as_ref().ok_or(DriverError::Unsupported)?;
        match candidate.status {
            CandidateStatus::Ready => {
                let transport = NusbTransport::open(usb, USB_CONFIGURATION, USB_INTERFACE)
                    .map_err(DriverError::opening)?;
                let link = Link::new(Arc::new(transport));
                let version = link.check_version()?;
                let chip_revision = link.chip_revision()?;
                log::info!(
                    "opened fx2lafw {version} on FX2 revision {chip_revision:#04x} at {}",
                    candidate.id
                );
                Ok(Opened {
                    link,
                    version,
                    chip_revision,
                })
            }
            CandidateStatus::NeedsFirmware => {
                let image = firmware::load(&self.firmware)?;
                let transport =
                    NusbTransport::open_configured(usb, USB_CONFIGURATION, USB_INTERFACE)
                        .map_err(DriverError::opening)?;
                ezusb::upload_firmware(&transport, &image)?;
                log::info!(
                    "loaded {FIRMWARE_FILE} ({} bytes) into RAM at {}, waiting for it to restart",
                    image.len(),
                    candidate.id
                );
                Err(DriverError::Restarting)
            }
            CandidateStatus::SpeedTooLow | CandidateStatus::Unsupported => {
                Err(DriverError::Unsupported)
            }
        }
    }
}

impl Driver for Fx2lafwDriver {
    fn name(&self) -> &'static str {
        crate::DRIVER_NAME
    }

    fn identify(&self, usb: &nusb::DeviceInfo) -> Option<Candidate> {
        self.identify_usb(usb)
    }

    fn open(&self, candidate: &Candidate) -> Result<Box<dyn Device>, DriverError> {
        let opened = self.open_link(candidate)?;
        crate::acquisition::settle(&opened.link)?;
        Ok(Box::new(Fx2lafwDevice::new(
            opened.link,
            opened.version,
            candidate.id.clone(),
        )))
    }
}

/// Whether a device with this link speed and product string is ready, needs the firmware, or
/// is on a link too slow to be worth capturing over. A platform that does not report the
/// speed is taken to be at high speed, as the device is at most.
pub(crate) fn status(speed: Option<nusb::Speed>, product: Option<&str>) -> CandidateStatus {
    match speed {
        Some(nusb::Speed::Low | nusb::Speed::Full) => CandidateStatus::SpeedTooLow,
        _ if product == Some(FIRMWARE_PRODUCT) => CandidateStatus::Ready,
        _ => CandidateStatus::NeedsFirmware,
    }
}

/// Stable while the device stays on the same port, also across the firmware upload.
fn location(usb: &nusb::DeviceInfo) -> String {
    let ports: Vec<String> = usb.port_chain().iter().map(u8::to_string).collect();
    format!(
        "{}:{}-{}",
        crate::DRIVER_NAME,
        usb.bus_id(),
        ports.join(".")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_ready_only_when_fx2lafw_runs() {
        let high = Some(nusb::Speed::High);
        assert_eq!(status(high, Some("fx2lafw")), CandidateStatus::Ready);
        assert_eq!(status(None, Some("fx2lafw")), CandidateStatus::Ready);
        // A clone straight after plugging in reports no strings.
        assert_eq!(status(high, None), CandidateStatus::NeedsFirmware);
        // One that Saleae's software loaded its own firmware into.
        assert_eq!(status(high, Some("Logic")), CandidateStatus::NeedsFirmware);
    }

    #[test]
    fn refuses_links_below_high_speed() {
        for speed in [nusb::Speed::Low, nusb::Speed::Full] {
            assert_eq!(
                status(Some(speed), Some("fx2lafw")),
                CandidateStatus::SpeedTooLow
            );
            assert_eq!(status(Some(speed), None), CandidateStatus::SpeedTooLow);
        }
    }
}
