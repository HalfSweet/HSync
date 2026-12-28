//! The vendor requests, replayed against a scripted device.

use std::sync::Arc;

use hsync_driver::DriverError;
use hsync_driver::mock::{MockDevice, MockTransport, UsbCall};
use hsync_driver::usb::UsbError;
use hsync_fx2lafw::protocol::{Link, StartCommand, Version, cmd};

/// Answers the version and revision requests with fixed bytes.
struct Firmware {
    version: Vec<u8>,
    revision: Vec<u8>,
}

impl MockDevice for Firmware {
    fn control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<(), UsbError> {
        Ok(())
    }
    fn control_in(&mut self, request: u8, _: u16, _: u16, _: u16) -> Result<Vec<u8>, UsbError> {
        Ok(match request {
            cmd::GET_FW_VERSION => self.version.clone(),
            cmd::GET_REVID_VERSION => self.revision.clone(),
            _ => Vec::new(),
        })
    }
    fn bulk_out(&mut self, _: u8, _: &[u8]) -> Result<(), UsbError> {
        Ok(())
    }
    fn bulk_in(&mut self, _: u8, _: usize) -> Option<Result<Vec<u8>, UsbError>> {
        None
    }
}

fn link(version: &[u8]) -> (Arc<MockTransport<Firmware>>, Link) {
    let usb = Arc::new(MockTransport::new(Firmware {
        version: version.to_vec(),
        revision: vec![0x01],
    }));
    (usb.clone(), Link::new(usb))
}

#[test]
fn reads_the_version_and_revision_the_firmware_reports() {
    let (usb, link) = link(&[1, 4]);
    assert_eq!(
        link.check_version().expect("version"),
        Version { major: 1, minor: 4 }
    );
    assert_eq!(link.chip_revision().expect("revision"), 0x01);
    assert_eq!(
        usb.calls(),
        vec![
            UsbCall::ControlIn {
                request: 0xb0,
                value: 0,
                index: 0,
                length: 2,
            },
            UsbCall::ControlIn {
                request: 0xb2,
                value: 0,
                index: 0,
                length: 1,
            },
        ]
    );
}

#[test]
fn refuses_another_major_version() {
    let (_, link) = link(&[2, 0]);
    match link.check_version() {
        Err(DriverError::FirmwareIncompatible(version)) => assert_eq!(version, "2.0"),
        other => panic!("expected an incompatible firmware, got {other:?}"),
    }
}

#[test]
fn refuses_a_version_reply_of_the_wrong_length() {
    for reply in [&[][..], &[1][..], &[1, 4, 0][..]] {
        let (_, link) = link(reply);
        assert!(
            matches!(link.version(), Err(DriverError::Protocol(_))),
            "{reply:?}"
        );
    }
}

#[test]
fn sends_the_start_payload_as_flags_then_the_delay() {
    let (usb, link) = link(&[1, 4]);
    link.start(StartCommand {
        flags: 0x40,
        delay_high: 0x00,
        delay_low: 0x01,
    })
    .expect("start");
    assert_eq!(
        usb.calls(),
        vec![UsbCall::ControlOut {
            request: 0xb1,
            value: 0,
            index: 0,
            data: vec![0x40, 0x00, 0x01],
        }]
    );
}
