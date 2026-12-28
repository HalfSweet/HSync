//! The USB protocol of sigrok's fx2lafw firmware, written from the firmware's own source
//! (sigrok-firmware-fx2lafw, release 0.1.7 and master at 0f2d324), not from a host driver:
//!
//! - the vendor requests and the start payload: `include/command.h`, `handle_vendorcommand()`
//!   in `fx2lafw.c`;
//! - the data endpoint and the strings a device running it reports: `include/dscr.inc` and
//!   `hw/saleae-logic/dscr.a51`.

use std::sync::Arc;
use std::time::Duration;

use hsync_driver::DriverError;
use hsync_driver::usb::UsbTransport;

/// The USB id of the Saleae Logic and of its clones, both before and after fx2lafw loads
/// (`hw/saleae-logic/dscr.a51` keeps it).
pub const VENDOR_ID: u16 = 0x0925;
/// See [`VENDOR_ID`].
pub const PRODUCT_ID: u16 = 0x3881;
/// The product string of a device running fx2lafw (`include/dscr.inc`). Before it loads, a
/// clone reports no strings, or Saleae's when Saleae's own software loaded its firmware.
pub const FIRMWARE_PRODUCT: &str = "fx2lafw";
/// The firmware image for these devices, as sigrok-firmware-fx2lafw names it.
pub const FIRMWARE_FILE: &str = "fx2lafw-saleae-logic.fw";

pub const USB_CONFIGURATION: u8 = 1;
pub const USB_INTERFACE: u8 = 0;
/// Bulk IN endpoint 2, which carries the samples.
pub const DATA_ENDPOINT: u8 = 0x82;

/// The vendor requests of `include/command.h`.
pub mod cmd {
    /// Answers [`super::Version`]: two bytes, major then minor.
    pub const GET_FW_VERSION: u8 = 0xb0;
    /// Takes [`super::StartCommand`] and starts sampling.
    pub const START: u8 = 0xb1;
    /// Answers the FX2's `REVID` register: one byte.
    pub const GET_REVID_VERSION: u8 = 0xb2;
}

/// The firmware major version this driver speaks. fx2lafw raises the major version only for
/// changes that need a new host driver (NEWS of release 0.1.7, which reports 1.4).
pub const SUPPORTED_MAJOR: u8 = 1;

const CONTROL_TIMEOUT: Duration = Duration::from_millis(1000);

/// The firmware version (`struct version_info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u8,
    pub minor: u8,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// The payload of [`cmd::START`] (`struct cmd_start_acquisition`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartCommand {
    pub flags: u8,
    pub delay_high: u8,
    pub delay_low: u8,
}

impl StartCommand {
    /// The three bytes in the order the firmware reads them.
    pub fn to_bytes(self) -> [u8; 3] {
        [self.flags, self.delay_high, self.delay_low]
    }
}

/// The vendor requests of a device running fx2lafw.
#[derive(Clone)]
pub struct Link {
    usb: Arc<dyn UsbTransport>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link").finish_non_exhaustive()
    }
}

impl Link {
    pub fn new(usb: Arc<dyn UsbTransport>) -> Self {
        Self { usb }
    }

    /// The transport, for the bulk transfers of a capture.
    pub fn usb(&self) -> &Arc<dyn UsbTransport> {
        &self.usb
    }

    /// Reads the firmware version.
    pub fn version(&self) -> Result<Version, DriverError> {
        let reply = self
            .usb
            .control_in(cmd::GET_FW_VERSION, 0, 0, 2, CONTROL_TIMEOUT)?;
        match reply[..] {
            [major, minor] => Ok(Version { major, minor }),
            _ => Err(DriverError::Protocol(format!(
                "firmware version reply of {} bytes",
                reply.len()
            ))),
        }
    }

    /// Reads the revision of the FX2 chip.
    pub fn chip_revision(&self) -> Result<u8, DriverError> {
        let reply = self
            .usb
            .control_in(cmd::GET_REVID_VERSION, 0, 0, 1, CONTROL_TIMEOUT)?;
        match reply[..] {
            [revision] => Ok(revision),
            _ => Err(DriverError::Protocol(format!(
                "chip revision reply of {} bytes",
                reply.len()
            ))),
        }
    }

    /// Reads the version and refuses firmware of another major version.
    pub fn check_version(&self) -> Result<Version, DriverError> {
        let version = self.version()?;
        if version.major != SUPPORTED_MAJOR {
            return Err(DriverError::FirmwareIncompatible(version.to_string()));
        }
        Ok(version)
    }

    /// Sends [`cmd::START`]; the firmware then fills the data endpoint until its FIFO
    /// overflows. It has no stop request.
    pub fn start(&self, command: StartCommand) -> Result<(), DriverError> {
        self.usb
            .control_out(cmd::START, 0, 0, &command.to_bytes(), CONTROL_TIMEOUT)?;
        Ok(())
    }
}
