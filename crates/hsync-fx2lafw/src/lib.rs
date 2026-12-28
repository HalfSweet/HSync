//! Cypress FX2 logic analyzers running sigrok's fx2lafw firmware, such as the 8-channel
//! Saleae Logic clones, through Rust and nusb.
//!
//! The protocol is written from the fx2lafw firmware's source (see [`protocol`]); no code of
//! libsigrok's fx2lafw driver is used. The firmware itself is GPL-2.0-or-later: HSync ships it
//! in its firmware directory (`src-tauri/resources/firmware`), and it is read from there at run
//! time, or else from sigrok's ([`firmware`]), never built into this crate.

#![forbid(unsafe_code)]

mod acquisition;
mod convert;
mod device;
mod driver;
pub mod firmware;
pub mod protocol;
pub mod rate;
pub mod trigger;

pub use device::{CHANNELS, Fx2lafwDevice, MAX_SAMPLES, MIN_SAMPLES, Settings};
pub use driver::{Fx2lafwDriver, Opened};

/// Driver name recorded in capture files.
pub const DRIVER_NAME: &str = "fx2lafw";
/// What the device list shows as the maker: the firmware, as the hardware has many makers.
pub const VENDOR: &str = "fx2lafw";
/// What the device list shows as the model.
pub const MODEL: &str = "Saleae Logic compatible";
