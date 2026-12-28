//! Firmware upload to a Cypress EZ-USB FX2 or FX2LP, whose core answers the firmware load
//! request itself, before any firmware runs (EZ-USB technical reference manual, "Firmware
//! Load" vendor request `0xa0`). The DSLogic and the fx2lafw logic analyzers are FX2 devices.

use std::time::Duration;

use crate::usb::{UsbError, UsbTransport};

/// EZ-USB "firmware load" vendor request.
pub const FIRMWARE_LOAD: u8 = 0xa0;
/// The CPUCS register: bit 0 holds the 8051 in reset.
pub const CPUCS: u16 = 0xe600;
const CHUNK: usize = 4096;
const TIMEOUT: Duration = Duration::from_millis(3000);

/// `ezusb_upload_firmware()` of libsigrok4DSL: holds the CPU in reset, writes the image from
/// address 0 and releases the reset. The device then disconnects and comes back running the
/// firmware.
pub fn upload_firmware(usb: &dyn UsbTransport, image: &[u8]) -> Result<(), UsbError> {
    usb.control_out(FIRMWARE_LOAD, CPUCS, 0, &[1], TIMEOUT)?;
    for (index, chunk) in image.chunks(CHUNK).enumerate() {
        let address = (index * CHUNK) as u16;
        usb.control_out(FIRMWARE_LOAD, address, 0, chunk, TIMEOUT)?;
    }
    usb.control_out(FIRMWARE_LOAD, CPUCS, 0, &[0], TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockDevice, MockTransport, UsbCall};

    struct Loader;

    impl MockDevice for Loader {
        fn control_out(&mut self, _: u8, _: u16, _: u16, _: &[u8]) -> Result<(), UsbError> {
            Ok(())
        }
        fn control_in(&mut self, _: u8, _: u16, _: u16, _: u16) -> Result<Vec<u8>, UsbError> {
            Ok(Vec::new())
        }
        fn bulk_out(&mut self, _: u8, _: &[u8]) -> Result<(), UsbError> {
            Ok(())
        }
        fn bulk_in(&mut self, _: u8, _: usize) -> Option<Result<Vec<u8>, UsbError>> {
            None
        }
    }

    fn load(address: u16, data: Vec<u8>) -> UsbCall {
        UsbCall::ControlOut {
            request: FIRMWARE_LOAD,
            value: address,
            index: 0,
            data,
        }
    }

    #[test]
    fn writes_the_image_in_4_kib_chunks_while_the_cpu_is_held_in_reset() {
        let usb = MockTransport::new(Loader);
        let image: Vec<u8> = (0..9000u32).map(|byte| byte as u8).collect();
        upload_firmware(&usb, &image).expect("upload");
        assert_eq!(
            usb.calls(),
            vec![
                load(CPUCS, vec![1]),
                load(0x0000, image[..4096].to_vec()),
                load(0x1000, image[4096..8192].to_vec()),
                load(0x2000, image[8192..].to_vec()),
                load(CPUCS, vec![0]),
            ]
        );
    }
}
