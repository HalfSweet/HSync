//! `hsync-cli devices`: list connected logic analyzers or inspect one device's options,
//! channel modes, rate tiers, trigger capabilities and analog inputs.

use hsync_driver::{DeviceSummary, OptionKind, OptionValue};
use hsync_session::{DeviceState, Instrument};
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::resources::Resources;
use crate::units::format_freq_hz;

pub const USAGE: &str = "\
hsync-cli devices [list | info <device-id>] [--json]

  list                  List all discovered hardware analyzers and the built-in Demo device
  info <device-id>      Open a device and print its options, rate tiers, trigger capabilities,
                        hardware depth and analog inputs (use `virtual-demo` for Demo)
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceListOutput {
    devices: Vec<DeviceSummary>,
}

pub fn run(args: &Args, resources: &Resources, json: bool) -> Result<(), CliError> {
    args.only(&[])?;
    let pos = args.positional();
    match pos.get(1).map(String::as_str) {
        None | Some("list") => list_devices(resources, json),
        Some("info") => {
            let query = pos
                .get(2)
                .ok_or_else(|| CliError::usage("devices info requires <device-id>"))?;
            device_info(resources, query, json)
        }
        Some(other) => Err(CliError::usage(format!(
            "unknown devices subcommand '{other}' (expected 'list' or 'info <id>')"
        ))),
    }
}

/// Resolves a user-supplied device selector (exact id, `--demo`, or unique substring) against
/// the scanned devices of `instrument`.
pub fn resolve_device_id(
    instrument: &mut Instrument,
    requested: Option<&str>,
    demo: bool,
) -> Result<String, CliError> {
    let devices = instrument.scan();
    if demo {
        return Ok(hsync_demo::DRIVER_NAME.to_owned());
    }
    if let Some(req) = requested {
        if let Some(exact) = devices.iter().find(|d| d.id == req) {
            return Ok(exact.id.clone());
        }
        let lower = req.to_lowercase();
        let matches: Vec<&DeviceSummary> = devices
            .iter()
            .filter(|d| {
                d.id.to_lowercase().contains(&lower)
                    || d.driver.to_lowercase().contains(&lower)
                    || d.model.to_lowercase().contains(&lower)
            })
            .collect();
        return match matches.as_slice() {
            [only] => Ok(only.id.clone()),
            [] => Err(CliError::config(
                "error.session.unknownDevice",
                format!("no device matches '{req}'"),
                Some(format!(
                    "Available devices: {}. Pass --demo for the built-in demo analyzer.",
                    devices
                        .iter()
                        .map(|d| d.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            )),
            many => Err(CliError::config(
                "cli.ambiguousDevice",
                format!("multiple devices match '{req}'"),
                Some(format!(
                    "Specify an exact --device ID: {}",
                    many.iter()
                        .map(|d| d.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            )),
        };
    }

    let physical: Vec<&DeviceSummary> = devices
        .iter()
        .filter(|d| d.driver != hsync_demo::DRIVER_NAME)
        .collect();
    match physical.as_slice() {
        [only] => Ok(only.id.clone()),
        [] => Err(CliError::config(
            "cli.noHardwareDevice",
            "no physical logic analyzer is connected",
            Some("Connect a supported analyzer or pass --demo to capture from the built-in Demo device.".into()),
        )),
        many => Err(CliError::config(
            "cli.multipleDevices",
            format!("{} physical logic analyzers are connected; specify --device <id>", many.len()),
            Some(format!(
                "Connected devices: {}",
                many.iter().map(|d| d.id.as_str()).collect::<Vec<_>>().join(", ")
            )),
        )),
    }
}

fn list_devices(resources: &Resources, json: bool) -> Result<(), CliError> {
    let mut instrument = Instrument::new(resources.device_manager());
    let devices = instrument.scan();
    if json {
        let out = DeviceListOutput { devices };
        outln!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }
    outln!(
        "{:<24} {:<14} {:<16} {:<18} STATUS",
        "ID",
        "DRIVER",
        "VENDOR",
        "MODEL"
    );
    for dev in &devices {
        outln!(
            "{:<24} {:<14} {:<16} {:<18} {:?}",
            dev.id,
            dev.driver,
            dev.vendor,
            dev.model,
            dev.status
        );
    }
    Ok(())
}

fn device_info(resources: &Resources, query: &str, json: bool) -> Result<(), CliError> {
    let mut instrument = Instrument::new(resources.device_manager());
    let id = resolve_device_id(&mut instrument, Some(query), false)?;
    let state = instrument.open(&id)?;
    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&state).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }
    print_device_state(&state);
    Ok(())
}

fn print_device_state(state: &DeviceState) {
    outln!(
        "{} {} ({}) [id={}]",
        state.info.vendor,
        state.info.model,
        state.info.driver,
        state.info.id
    );
    if let Some(fw) = &state.info.firmware {
        outln!("  firmware: {fw}");
    }
    if let Some(speed) = &state.info.usb_speed {
        let slow = if state.info.slow_port {
            " (warning: USB 3 device on slower port)"
        } else {
            ""
        };
        outln!("  usb speed: {speed}{slow}");
    }
    outln!(
        "  channels: {} total, {} enabled ({:?})",
        state.channel_count,
        state.enabled_channels.len(),
        state.enabled_channels
    );
    if let Some(depth) = state.hardware_depth {
        outln!("  hardware memory depth: {depth} samples/ch");
    }
    outln!(
        "  trigger: max_position={}%, advanced={}, loop={}",
        state.trigger.max_position,
        state.trigger.advanced,
        state.can_loop
    );
    if !state.analog_inputs.is_empty() {
        outln!("  analog inputs:");
        for a in &state.analog_inputs {
            outln!(
                "    A{} (replaces {:?}, {:.1}..{:.1} V, enabled={})",
                a.index - hsync_core::ANALOG_BASE,
                a.inputs,
                a.low,
                a.high,
                a.enabled
            );
        }
    }
    if !state.rate_tiers.is_empty() {
        outln!("  rate tiers:");
        for (i, tier) in state.rate_tiers.iter().enumerate() {
            let active = if state.rate_tier == Some(i as u32) {
                "*"
            } else {
                " "
            };
            let span_desc = if tier.leading {
                format!("D0..D{}", tier.span.saturating_sub(1))
            } else {
                format!(
                    "up to {} of D0..D{}",
                    tier.channels,
                    tier.span.saturating_sub(1)
                )
            };
            outln!(
                "   {active}[{i}] {span_desc}: max {} ({} rates)",
                format_freq_hz(tier.max_samplerate as f64),
                tier.samplerates.len()
            );
        }
    }
    outln!("  options:");
    for opt in &state.options {
        let key = serde_json::to_value(opt.key)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", opt.key));
        let val = format_option_value(&opt.value);
        let allowed = match &opt.kind {
            OptionKind::Bool => "bool".to_owned(),
            OptionKind::Choice { choices } => {
                let ids: Vec<&str> = choices.iter().map(|c| c.id.as_str()).collect();
                format!("choices=[{}]", ids.join(", "))
            }
            OptionKind::Integers { values } => {
                if let (Some(first), Some(last)) = (values.first(), values.last()) {
                    format!(
                        "{}..{} ({} steps)",
                        format_freq_hz(*first as f64),
                        format_freq_hz(*last as f64),
                        values.len()
                    )
                } else {
                    "[]".into()
                }
            }
            OptionKind::Range { min, max, step } => format!("range={min}..{max} step={step}"),
        };
        let disabled = if opt.enabled { "" } else { " [disabled]" };
        outln!("    {key:<18} = {val:<14} ({allowed}){disabled}");
    }
}

fn format_option_value(val: &OptionValue) -> String {
    match val {
        OptionValue::Bool(b) => b.to_string(),
        OptionValue::Integer(n) => n.to_string(),
        OptionValue::Number(f) => format!("{f}"),
        OptionValue::Choice(c) => c.clone(),
    }
}
