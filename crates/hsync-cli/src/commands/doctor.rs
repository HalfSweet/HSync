//! `hsync-cli doctor`: inspect USB devices, firmware availability, demo assets, decoder count
//! and platform-specific driver/permission hints.

use hsync_driver::{CandidateStatus, DeviceSummary};
use hsync_session::Instrument;
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::resources::{FirmwareReadiness, Resources};

pub const USAGE: &str = "\
hsync-cli doctor [--json] [--firmware-dir <dir>] [--demo-file <file>]

  Diagnoses connected logic analyzers, host-side firmware files, bundled demo assets,
  decoder catalog availability and OS USB driver/permission notes.
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub version: &'static str,
    pub platform: &'static str,
    pub firmware_dir: Option<String>,
    pub demo_file: Option<String>,
    pub firmware: FirmwareReadiness,
    pub builtin_decoders: usize,
    pub devices: Vec<DeviceSummary>,
    pub notes: Vec<String>,
}

/// Builds a full environment and hardware readiness report.
pub fn build_report(resources: &Resources) -> DoctorReport {
    let mut instrument = Instrument::new(resources.device_manager());
    let devices = instrument.scan();
    let readiness = resources.readiness();
    let builtin_decoders = hsync_session::catalog().len();

    let mut notes = Vec::new();
    if !readiness.dslogic || !readiness.pxlogic {
        notes.push(
            "Host-side DSLogic/PXLogic firmware directory was not found or is incomplete; set HSYNC_FIRMWARE_DIR or pass --firmware-dir <dir>.".into(),
        );
    }
    if !readiness.fx2lafw {
        notes.push(
            "fx2lafw-saleae-logic.fw (sigrok-firmware-fx2lafw) was found neither in the firmware directory nor where sigrok installs it; FX2 Saleae Logic clones cannot be opened.".into(),
        );
    }
    if !readiness.demo {
        notes.push(
            "Bundled protocol.dsl demo capture was not found; --demo will generate synthetic signals instead.".into(),
        );
    }
    for dev in &devices {
        match dev.status {
            CandidateStatus::NeedsFirmware => notes.push(format!(
                "Device {} ({}) needs firmware upload; opening it will upload firmware and wait for USB re-enumeration.",
                dev.id, dev.model
            )),
            CandidateStatus::SpeedTooLow => notes.push(format!(
                "Device {} ({}) is connected below USB 2.0 High Speed; reconnect to a faster port.",
                dev.id, dev.model
            )),
            CandidateStatus::Unsupported => notes.push(format!(
                "Device {} ({}) is recognized but unsupported in this version.",
                dev.id, dev.model
            )),
            CandidateStatus::Ready => {}
        }
    }
    let physical_count = devices
        .iter()
        .filter(|d| d.driver != hsync_demo::DRIVER_NAME)
        .count();
    if physical_count == 0 {
        if cfg!(target_os = "linux") {
            notes.push(
                "No physical USB analyzer detected. If one is plugged in on Linux, ensure udev rules grant access without root (see HSync README).".into(),
            );
        } else if cfg!(target_os = "windows") {
            notes.push(
                "No physical USB analyzer detected. On Windows, ensure the WinUSB driver is installed via Zadig.".into(),
            );
        } else {
            notes.push(
                "No physical USB analyzer detected. Use `--demo` to test capture and decode without hardware.".into(),
            );
        }
    }

    DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        platform: std::env::consts::OS,
        firmware_dir: resources
            .firmware_dir
            .as_ref()
            .map(|p| p.display().to_string()),
        demo_file: resources
            .demo_file
            .as_ref()
            .map(|p| p.display().to_string()),
        firmware: readiness,
        builtin_decoders,
        devices,
        notes,
    }
}

pub fn run(args: &Args, resources: &Resources, json: bool) -> Result<(), CliError> {
    args.only(&[])?;
    let report = build_report(resources);

    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }

    outln!("HSync CLI {} ({})", report.version, report.platform);
    outln!(
        "Firmware dir: {}",
        report.firmware_dir.as_deref().unwrap_or("(not found)")
    );
    outln!(
        "  DSLogic: {}  PXLogic: {}  ATK-Logic: {}  SLogic: {}  fx2lafw: {}",
        ok_str(report.firmware.dslogic),
        ok_str(report.firmware.pxlogic),
        ok_str(report.firmware.atklogic),
        ok_str(report.firmware.slogic),
        ok_str(report.firmware.fx2lafw),
    );
    outln!(
        "Demo capture: {}",
        report.demo_file.as_deref().unwrap_or("(not found)")
    );
    outln!("Built-in decoders: {}", report.builtin_decoders);
    outln!("Devices ({}):", report.devices.len());
    for dev in &report.devices {
        outln!(
            "  - {:<24} {:<14} {} {} [{:?}]",
            dev.id,
            dev.driver,
            dev.vendor,
            dev.model,
            dev.status
        );
    }
    if !report.notes.is_empty() {
        outln!("Notes:");
        for note in &report.notes {
            outln!("  * {note}");
        }
    }
    Ok(())
}

fn ok_str(ok: bool) -> &'static str {
    if ok { "ready" } else { "missing" }
}
