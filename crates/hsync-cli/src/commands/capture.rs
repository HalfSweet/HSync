//! `hsync-cli capture`: declarative hardware/demo acquisition with rate-tier resolution,
//! memory guardrails, trigger timeouts, `--fallback-instant`, `--exec` arm-then-act stimulus
//! coordination, optional inline decoding/inspection and `.hsync` / export saving.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use hsync_capture::ProfileOptions;
use hsync_core::{ANALOG_BASE, ChannelIndex};
use hsync_driver::{AdvancedTrigger, CapturePreset, OptionKey, OptionKind, OptionValue};
use hsync_session::{
    CaptureRequest, DeviceState, EndKind, EventSink, ExportKind, ExportRequest, Instrument,
    LivePhase, LiveStatus, SessionEvent, Workspace,
};
use serde::Serialize;

use crate::args::Args;
use crate::commands::decode::{self, DecoderSummaryReport};
use crate::commands::devices::resolve_device_id;
use crate::commands::inspect::{self, InspectReport};
use crate::error::CliError;
use crate::pipeline::{load_graph_file, parse_decoder_spec};
use crate::resources::Resources;
use crate::stop_on::{ProtocolStopHit, ProtocolStopMatcher, ProtocolStopSpec};
use crate::units::{
    Timestamp, format_bytes, format_freq_hz, format_samples_time, parse_bytes, parse_channel_list,
    parse_count, parse_duration, parse_duration_ns, parse_frequency_hz, parse_trigger_spec,
    resolve_channel,
};

/// Default memory guardrail (512 MiB) so an agent cannot accidentally allocate gigabytes.
pub const DEFAULT_MAX_MEMORY: u64 = 512 * 1024 * 1024;
pub const DEFAULT_TRIGGER_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const EXEC_OUTPUT_CAP: usize = 4096;

pub const FLAGS: &[&str] = &[
    "demo",
    "instant",
    "dry-run",
    "inspect",
    "fallback-instant",
    "every-sample",
    "stop-on-error",
];

pub const USAGE: &str = "\
hsync-cli capture [options]

  Captures samples from a connected logic analyzer or the built-in Demo device.

  Device & acquisition options:
      --device <id>             Device ID (or unique driver/model substring); auto-picks if one
                                physical analyzer is attached
      --demo                    Use the built-in Demo device (virtual-demo)
      --channels <list>         Logic channels to enable (e.g. 0-7, D0,D1,D4-D7)
      --analog <list>           Analog inputs to enable (e.g. 0,1 for A0,A1 on SLogic32U3)
      --name <ch=NAME>          Name a channel (repeatable, e.g. --name 0=SCL --name 1=SDA)
      --rate <freq>             Sample rate (e.g. 25MHz, 400kHz)
      --duration <time>         Capture duration (e.g. 100ms, 5ms, 2s)
      --samples <N>             Exact sample count per channel (e.g. 1M, 250000)
      --mode <buffer|stream>    Hardware operation mode (if supported by device)
      --threshold <volts>       Input threshold voltage (e.g. 1.8, 3.3)
      --option <key=val>        Set any raw device option (repeatable, e.g. rle=true, pattern=counter)

  Triggers & automation:
      --trigger <spec>          Simple trigger (e.g. D0=R,D1=1 or SCL=F)
      --trigger-json <file>     Advanced multi-stage or serial trigger JSON file
      --trigger-pos <0..90>     Pre-trigger percentage (default 10)
      --instant                 Ignore triggers and capture immediately
      --trigger-timeout <time>  Abort if trigger does not fire in time (default 10s; exit code 3)
      --timeout <time>          Maximum total wall-clock capture time (default 60s)
      --fallback-instant        On trigger timeout, take a short instant snapshot to inspect idle levels
      --exec <command>          Arm-then-act: run shell command once capture is armed/started
      --stop-on-error           Software protocol trigger: stop once live decoding sees an error
      --stop-on-event <query>   Software protocol trigger: stop once a decoded event matches <query>
      --stop-where <expr>       Software protocol trigger field filter (repeatable, e.g. address=0x62)
      --stop-after-events <N>   Stop once a matching decoded stream reaches N events
      --stop-stream <name>      Restrict software protocol trigger to this exposed stream
      --post-trigger <time>     Trailing capture duration after protocol trigger hits (default 0s)

  Guardrails & outputs:
      --max-memory <size>       Refuse captures estimated above this RAM limit (default 512M)
      --dry-run                 Validate settings and print plan + memory estimate without capturing
      -o, --out <file>          Save capture (.hsync, .dsl, .csv, .vcd, .fst, .sr, .bin)
      --every-sample            CSV export only: emit one row per sample instead of per transition
      --decoder <spec>          Attach decoder pipeline shorthand (repeatable)
      --graph <file>            Attach decoder pipeline JSON file (repeatable)
      --ir <file>               Load custom uiharu DSL IR JSON module (repeatable)
      --inspect                 Include L0 per-channel signal profile in output
      --json                    Emit structured JSON
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DryRunReport {
    dry_run: bool,
    device: String,
    driver: String,
    model: String,
    mode: Option<String>,
    samplerate: u64,
    sample_limit: u64,
    duration_ns: Option<f64>,
    enabled_channels: Vec<ChannelIndex>,
    analog_channels: Vec<ChannelIndex>,
    hardware_depth: Option<u64>,
    estimated_memory_bytes: u64,
    max_memory_bytes: u64,
    triggered: bool,
    trigger_position_percent: u8,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecResult {
    pub command: String,
    pub exit_code: Option<i32>,
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// Declarative device configuration parameters shared by the CLI and MCP server.
#[derive(Debug, Default, Clone)]
pub struct DeviceConfigInput {
    pub mode: Option<String>,
    pub analog: Option<String>,
    pub channels: Option<String>,
    pub rate: Option<String>,
    pub samples: Option<String>,
    pub duration: Option<String>,
    pub threshold: Option<String>,
    pub options: Vec<(String, String)>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CaptureReport {
    device: String,
    driver: String,
    model: String,
    triggered: bool,
    end_reason: String,
    overflow: bool,
    samplerate: u64,
    sample_count: u64,
    duration_ns: Option<f64>,
    trigger: Option<Timestamp>,
    channels: Vec<hsync_session::ChannelSummary>,
    analog: Vec<hsync_session::ChannelSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exec: Option<ExecResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol_trigger: Option<ProtocolStopHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inspect: Option<InspectReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    decoders: Vec<DecoderSummaryReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_snapshot: Option<InspectReport>,
}

pub fn run(args: &Args, resources: &Resources, json: bool) -> Result<(), CliError> {
    args.only(&[
        "device",
        "demo",
        "channels",
        "analog",
        "name",
        "rate",
        "duration",
        "samples",
        "mode",
        "threshold",
        "option",
        "trigger",
        "trigger-json",
        "trigger-pos",
        "instant",
        "trigger-timeout",
        "timeout",
        "fallback-instant",
        "exec",
        "stop-on-error",
        "stop-on-event",
        "stop-where",
        "stop-after-events",
        "stop-stream",
        "post-trigger",
        "max-memory",
        "dry-run",
        "out",
        "decoder",
        "graph",
        "ir",
        "inspect",
        "every-sample",
    ])?;

    if args.value("duration").is_some() && args.value("samples").is_some() {
        return Err(CliError::usage(
            "specify either --duration or --samples, not both",
        ));
    }
    if args.value("trigger").is_some() && args.value("trigger-json").is_some() {
        return Err(CliError::usage(
            "specify either --trigger or --trigger-json, not both",
        ));
    }

    let channel_names = parse_name_bindings(&args.values("name"))?;
    let max_memory = match args.value("max-memory") {
        Some(raw) => parse_bytes(raw)?,
        None => DEFAULT_MAX_MEMORY,
    };
    let trigger_timeout = match args.value("trigger-timeout") {
        Some(raw) => parse_duration(raw)?,
        None => DEFAULT_TRIGGER_TIMEOUT,
    };
    let total_timeout = match args.value("timeout") {
        Some(raw) => parse_duration(raw)?,
        None => DEFAULT_TOTAL_TIMEOUT,
    };
    let trigger_pos: u8 = args.parsed("trigger-pos", 10u8)?;
    if trigger_pos > 90 {
        return Err(CliError::usage("--trigger-pos must be between 0 and 90"));
    }

    let mut instrument = Instrument::new(resources.device_manager());
    let device_id = resolve_device_id(&mut instrument, args.value("device"), args.flag("demo"))?;
    let mut state = instrument.open(&device_id)?;

    // Declarative configuration in dependency order:
    // 1. Operation mode + early pattern/channelMode options
    // 2. Analog inputs
    // 3. Channels + rate tier selection
    // 4. Sample rate
    // 5. Sample limit (from --samples or --duration)
    // 6. Threshold voltage & remaining options
    state = apply_declarative_config(&mut instrument, state, args, &channel_names)?;

    let samplerate = current_integer_option(&state, OptionKey::Samplerate).unwrap_or(0);
    let sample_limit = current_integer_option(&state, OptionKey::SampleLimit).unwrap_or(0);
    let active_analog: Vec<ChannelIndex> = state
        .analog_inputs
        .iter()
        .filter(|a| a.enabled)
        .map(|a| a.index)
        .collect();
    let estimated_memory = estimate_memory_bytes(
        sample_limit,
        state.enabled_channels.len(),
        active_analog.len(),
    );

    if estimated_memory > max_memory {
        return Err(CliError::config(
            "cli.memoryLimit",
            format!(
                "estimated capture memory ({}) exceeds --max-memory ({})",
                format_bytes(estimated_memory),
                format_bytes(max_memory)
            ),
            Some(
                "Lower --rate, shorten --duration/--samples, enable fewer --channels, or raise --max-memory."
                    .into(),
            ),
        ));
    }

    let triggers = match args.value("trigger") {
        Some(raw) => parse_trigger_spec(raw, &channel_names)?,
        None => Vec::new(),
    };
    let advanced = match args.value("trigger-json") {
        Some(path) => {
            let text = fs::read_to_string(path)?;
            let spec: AdvancedTrigger = serde_json::from_str(&text)
                .map_err(|e| CliError::usage(format!("invalid --trigger-json '{path}': {e}")))?;
            spec.check(state.channel_count)
                .map_err(|msg| CliError::config("cli.invalidTrigger", msg, None))?;
            Some(spec)
        }
        None => None,
    };
    let instant = args.flag("instant") || (triggers.is_empty() && advanced.is_none());
    let has_trigger = !instant;

    let post_trigger = match args.value("post-trigger") {
        Some(raw) => parse_duration(raw)?,
        None => Duration::ZERO,
    };
    let stop_after_events = match args.value("stop-after-events") {
        Some(raw) => Some(parse_count(raw)?),
        None => None,
    };
    let stop_matcher = ProtocolStopMatcher::compile(ProtocolStopSpec {
        on_error: args.flag("stop-on-error"),
        query: args.value("stop-on-event").map(str::to_owned),
        where_exprs: args
            .values("stop-where")
            .into_iter()
            .map(str::to_owned)
            .collect(),
        after_events: stop_after_events,
        stream: args.value("stop-stream").map(str::to_owned),
        post_trigger,
    })?;

    // Validate custom IR & decoders BEFORE starting hardware capture so bad syntax fails fast.
    let (tx, rx) = crossbeam_channel::unbounded::<SessionEvent>();
    let sink: EventSink = Arc::new(move |event| {
        let _ = tx.send(event);
    });
    let mut workspace = Workspace::with_events(Arc::clone(&sink));
    for ir_path in args.values("ir") {
        workspace.load_module(Path::new(ir_path))?;
    }
    let catalog = workspace.catalog();
    let mut decoder_entries = Vec::new();
    for spec in args.values("decoder") {
        decoder_entries.push(parse_decoder_spec(spec, &catalog, &channel_names)?);
    }
    for graph_path in args.values("graph") {
        decoder_entries.push(load_graph_file(Path::new(graph_path))?);
    }
    let demo_has_preset_decoders = state.info.driver == hsync_demo::DRIVER_NAME
        && current_choice_option(&state, OptionKey::Pattern).as_deref() == Some("protocol");
    if stop_matcher.is_some() && decoder_entries.is_empty() && !demo_has_preset_decoders {
        return Err(CliError::config(
            "cli.stopRequiresDecoder",
            "protocol stop conditions (--stop-on-error / --stop-on-event / --stop-after-events) require at least one --decoder or --graph",
            Some("Pass --decoder 'i2c(scl=0,sda=1)' alongside --stop-on-event.".into()),
        ));
    }

    if args.flag("dry-run") {
        let report = DryRunReport {
            dry_run: true,
            device: state.info.id.clone(),
            driver: state.info.driver.clone(),
            model: state.info.model.clone(),
            mode: current_choice_option(&state, OptionKey::OperationMode),
            samplerate,
            sample_limit,
            duration_ns: (samplerate > 0).then(|| sample_limit as f64 * 1e9 / samplerate as f64),
            enabled_channels: state.enabled_channels.clone(),
            analog_channels: active_analog,
            hardware_depth: state.hardware_depth,
            estimated_memory_bytes: estimated_memory,
            max_memory_bytes: max_memory,
            triggered: has_trigger,
            trigger_position_percent: trigger_pos,
        };
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| CliError::runtime(
                    "cli.json",
                    e.to_string(),
                    false,
                    None
                ))?
            );
        } else {
            println!(
                "Dry run: {} ({}) [id={}]",
                report.model, report.driver, report.device
            );
            println!(
                "  rate={}  samples={} ({})  channels={:?}",
                format_freq_hz(report.samplerate as f64),
                report.sample_limit,
                format_samples_time(report.sample_limit, report.samplerate),
                report.enabled_channels
            );
            println!(
                "  estimated memory={} (limit {})  trigger={}",
                format_bytes(report.estimated_memory_bytes),
                format_bytes(report.max_memory_bytes),
                if report.triggered { "armed" } else { "instant" }
            );
        }
        return Ok(());
    }

    let live_decoders = if !decoder_entries.is_empty() {
        let values: Vec<serde_json::Value> = decoder_entries
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
        Some(serde_json::Value::Array(values))
    } else {
        None
    };
    // Only attach a CapturePreset when explicit live decoders are supplied; leaving `preset` as
    // `None` otherwise preserves `DemoDevice::preset()` (and `rename_channel` applies `--name`
    // overrides right after acquisition).
    let preset = live_decoders.as_ref().map(|decoders| CapturePreset {
        channel_names: channel_names.clone(),
        decoders: Some(decoders.clone()),
    });
    let looping = stop_matcher.is_some() && state.can_loop;
    let request = CaptureRequest {
        triggers,
        trigger_position: trigger_pos.min(state.trigger.max_position),
        instant,
        advanced,
        looping,
        hold: false,
        keep_stopped: false,
        preset,
    };

    let started = Instant::now();
    let summary = instrument.start(&mut workspace, request, Arc::clone(&sink))?;
    let capture_id = summary.id;
    let live_decoding = workspace.decoding(capture_id)?;

    let exec_cmd = args.value("exec").map(str::to_owned);
    let mut exec_handle: Option<ExecHandle> = None;
    let mut latest = LiveStatus {
        capture_id,
        phase: if has_trigger {
            LivePhase::Waiting
        } else {
            LivePhase::Capturing
        },
        samples: 0,
        limit: sample_limit,
        trigger_sample: None,
        hardware_triggered: false,
        hardware_samples: None,
        overflow: false,
        dropped: 0,
        end: None,
        error: None,
    };
    let mut trigger_timed_out = false;
    let mut total_timed_out = false;
    let mut stop_sent = false;
    let mut protocol_hit: Option<ProtocolStopHit> = None;
    let mut protocol_hit_at: Option<Instant> = None;

    loop {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(SessionEvent::Live(status)) => {
                latest = status;
                // Spawn `--exec` stimulus as soon as hardware is armed (Waiting) or capturing.
                if exec_handle.is_none()
                    && let Some(cmd) = exec_cmd.clone()
                    && matches!(latest.phase, LivePhase::Waiting | LivePhase::Capturing)
                {
                    exec_handle = Some(spawn_exec(cmd));
                }
                if latest.phase == LivePhase::Ended {
                    break;
                }
            }
            Ok(
                SessionEvent::DecodeProgress { .. }
                | SessionEvent::Decoded { .. }
                | SessionEvent::ModulesChanged,
            ) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
        if let Some(matcher) = &stop_matcher {
            if protocol_hit.is_none()
                && let Some(hit) = matcher.check(&live_decoding, samplerate, latest.trigger_sample)
            {
                protocol_hit = Some(hit);
                protocol_hit_at = Some(Instant::now());
            }
            if !stop_sent
                && let Some(hit_at) = protocol_hit_at
                && hit_at.elapsed() >= matcher.post_trigger()
            {
                stop_sent = true;
                instrument.stop();
            }
        }
        let elapsed = started.elapsed();
        if !stop_sent && latest.phase == LivePhase::Waiting && elapsed >= trigger_timeout {
            trigger_timed_out = true;
            stop_sent = true;
            instrument.stop();
        } else if !stop_sent && elapsed >= total_timeout {
            total_timed_out = true;
            stop_sent = true;
            instrument.stop();
        }
    }

    let exec_result = exec_handle
        .and_then(|h| h.finish(trigger_timed_out || total_timed_out, Duration::from_secs(2)));
    live_decoding.wait();
    if let Some(matcher) = &stop_matcher {
        let (final_rate, final_trig) = workspace
            .summary()
            .map(|s| (s.info.samplerate, s.info.trigger_sample))
            .unwrap_or((samplerate, latest.trigger_sample));
        let rechecked = matcher.check(&live_decoding, final_rate, final_trig);
        match (protocol_hit.as_mut(), rechecked) {
            (_, Some(fresh)) => protocol_hit = Some(fresh),
            (Some(prior), None) => prior.evicted_from_buffer = true,
            (None, None) if !trigger_timed_out => {
                let (elapsed_ms, hint) = if total_timed_out {
                    (
                        total_timeout.as_millis() as u64,
                        "No decoded event matched the protocol stop condition before --timeout; check channel mapping, decoder config, or raise --timeout.",
                    )
                } else {
                    (
                        started.elapsed().as_millis() as u64,
                        "Finite capture ended before any decoded event matched the protocol stop condition; switch to --mode stream, widen --duration/--samples, or check decoder config.",
                    )
                };
                return Err(CliError::trigger_timeout(elapsed_ms, Some(hint.into())));
            }
            (None, None) => {}
        }
    }

    if trigger_timed_out {
        let timeout_ms = trigger_timeout.as_millis() as u64;
        if args.flag("fallback-instant") {
            let fallback = take_fallback_snapshot(
                &mut instrument,
                &mut workspace,
                &state,
                args.value("out"),
                &channel_names,
            )?;
            let report = CaptureReport {
                device: state.info.id.clone(),
                driver: state.info.driver.clone(),
                model: state.info.model.clone(),
                triggered: false,
                end_reason: "triggerTimeout".into(),
                overflow: false,
                samplerate: fallback.samplerate,
                sample_count: fallback.sample_count,
                duration_ns: fallback.duration_ns,
                trigger: None,
                channels: Vec::new(),
                analog: Vec::new(),
                output_file: args.value("out").map(str::to_owned),
                exec: exec_result,
                protocol_trigger: None,
                inspect: None,
                decoders: Vec::new(),
                fallback_snapshot: Some(fallback),
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|e| CliError::runtime(
                        "cli.json",
                        e.to_string(),
                        false,
                        None
                    ))?
                );
            } else {
                eprintln!(
                    "Trigger timed out after {timeout_ms} ms; captured fallback instant snapshot:"
                );
                if let Some(snap) = &report.fallback_snapshot {
                    inspect::print_human_report(snap);
                }
            }
            return Err(CliError::trigger_timeout(
                timeout_ms,
                Some(
                    "Fallback instant snapshot was printed above to inspect idle pin levels."
                        .into(),
                ),
            ));
        }
        return Err(CliError::trigger_timeout(
            timeout_ms,
            Some(
                "Verify pin wiring/trigger polarity, increase --trigger-timeout, use --exec to stimulate the DUT, or add --fallback-instant to inspect idle pin levels."
                    .into(),
            ),
        ));
    }

    if let Some(ui_err) = &latest.error {
        return Err(CliError::from_ui_error(ui_err));
    }
    if total_timed_out && latest.samples == 0 {
        return Err(CliError::runtime(
            "cli.captureTimeout",
            format!(
                "capture exceeded --timeout ({} ms) with no samples",
                total_timeout.as_millis()
            ),
            true,
            Some("Increase --timeout or shorten --duration/--samples.".into()),
        ));
    }

    // Apply explicit channel renames.
    for (&ch, name) in &channel_names {
        let _ = workspace.rename_channel(capture_id, ch, name);
    }

    // Collect live decoder summaries (decoders already ran during capture when attached via preset).
    let mut decoder_reports = Vec::new();
    if !decoder_entries.is_empty() || protocol_hit.is_some() {
        let decoding = workspace.decoding(capture_id)?;
        decoding.wait();
        let cap_summary = workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        decoder_reports = decode::collect_summaries(&decoding, &cap_summary, 10);
    }

    // Save or export if `-o / --out` was provided.
    let output_file = if let Some(out_path) = args.value("out") {
        let path = Path::new(out_path);
        save_or_export_capture(&mut workspace, capture_id, path, args.flag("every-sample"))?;
        Some(out_path.to_owned())
    } else {
        None
    };

    let final_summary = workspace.summary().ok_or_else(|| {
        CliError::runtime("error.session.noCapture", "capture missing", false, None)
    })?;
    let inspect_report = if args.flag("inspect") {
        let cap = workspace.capture(capture_id)?;
        let guard = cap.read();
        Some(inspect::build_report(
            &guard,
            &final_summary,
            None,
            0..guard.len(),
            ProfileOptions::default(),
        ))
    } else {
        None
    };

    let end_reason = match latest.end {
        Some(EndKind::Completed) => "completed",
        Some(EndKind::Stopped) => {
            if protocol_hit.is_some() {
                "protocolTrigger"
            } else if total_timed_out {
                "timeout"
            } else {
                "stopped"
            }
        }
        Some(EndKind::Detached) => "detached",
        Some(EndKind::Failed) => "failed",
        None => "completed",
    };

    let report = CaptureReport {
        device: state.info.id.clone(),
        driver: state.info.driver.clone(),
        model: state.info.model.clone(),
        triggered: (!has_trigger || latest.trigger_sample.is_some())
            && (stop_matcher.is_none() || protocol_hit.is_some()),
        end_reason: end_reason.into(),
        overflow: latest.overflow,
        samplerate: final_summary.info.samplerate,
        sample_count: final_summary.info.sample_count,
        duration_ns: (final_summary.info.samplerate > 0).then(|| {
            final_summary.info.sample_count as f64 * 1e9 / final_summary.info.samplerate as f64
        }),
        trigger: final_summary.info.trigger_sample.map(|s| {
            Timestamp::of(
                s,
                final_summary.info.samplerate,
                final_summary.info.trigger_sample,
            )
        }),
        channels: final_summary.channels.clone(),
        analog: final_summary.analog.clone(),
        output_file,
        exec: exec_result,
        protocol_trigger: protocol_hit,
        inspect: inspect_report,
        decoders: decoder_reports,
        fallback_snapshot: None,
    };

    if json {
        println!(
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

    println!(
        "Captured {} samples ({}) @ {} from {} ({}) [{}]",
        report.sample_count,
        format_samples_time(report.sample_count, report.samplerate),
        format_freq_hz(report.samplerate as f64),
        report.model,
        report.driver,
        report.end_reason
    );
    if let Some(trig) = &report.trigger {
        println!(
            "  trigger at sample {} ({})",
            trig.sample,
            format_samples_time(trig.sample, report.samplerate)
        );
    }
    if report.overflow {
        println!("  warning: USB overflow occurred during capture");
    }
    if let Some(file) = &report.output_file {
        println!("  saved: {file}");
    }
    if let Some(exec) = &report.exec {
        println!("  exec `{}` -> exit={:?}", exec.command, exec.exit_code);
    }
    if let Some(inspect) = &report.inspect {
        println!();
        inspect::print_human_report(inspect);
    }
    if !report.decoders.is_empty() {
        println!();
        decode::print_summaries(&report.decoders, report.samplerate);
    }
    Ok(())
}

fn parse_name_bindings(raw_names: &[&str]) -> Result<BTreeMap<ChannelIndex, String>, CliError> {
    let mut map = BTreeMap::new();
    for raw in raw_names {
        let (ch_str, name) = raw.split_once('=').ok_or_else(|| {
            CliError::usage(format!(
                "invalid --name '{raw}': expected CH=NAME (e.g. 0=SCL or D1=SDA)"
            ))
        })?;
        let ch = resolve_channel(ch_str, &BTreeMap::new())?;
        map.insert(ch, name.trim().to_owned());
    }
    Ok(map)
}

fn apply_declarative_config(
    instrument: &mut Instrument,
    state: DeviceState,
    args: &Args,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<DeviceState, CliError> {
    let mut options = Vec::new();
    for raw in args.values("option") {
        let (k, v) = raw.split_once('=').ok_or_else(|| {
            CliError::usage(format!("invalid --option '{raw}': expected key=value"))
        })?;
        options.push((k.trim().to_owned(), v.trim().to_owned()));
    }
    configure_device(
        instrument,
        state,
        &DeviceConfigInput {
            mode: args.value("mode").map(str::to_owned),
            analog: args.value("analog").map(str::to_owned),
            channels: args.value("channels").map(str::to_owned),
            rate: args.value("rate").map(str::to_owned),
            samples: args.value("samples").map(str::to_owned),
            duration: args.value("duration").map(str::to_owned),
            threshold: args.value("threshold").map(str::to_owned),
            options,
        },
        names,
    )
}

/// Applies declarative hardware/demo settings in dependency order (mode -> early options ->
/// analog -> channels & rate tiers -> sample rate -> sample limit -> threshold -> extra options).
pub fn configure_device(
    instrument: &mut Instrument,
    mut state: DeviceState,
    input: &DeviceConfigInput,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<DeviceState, CliError> {
    let mut raw_options = Vec::with_capacity(input.options.len());
    for (k, v) in &input.options {
        raw_options.push((parse_option_key(k)?, v.clone()));
    }

    // 1. Operation mode first (changes available rate tiers, depth, and triggers).
    if let Some(mode) = input.mode.as_deref() {
        state = set_choice_option(instrument, &state, OptionKey::OperationMode, mode)?;
    }

    // 2. Apply early mode-defining raw options (Pattern on Demo, ChannelMode on DSLogic/PXLogic).
    for &(key, ref raw_val) in &raw_options {
        if matches!(
            key,
            OptionKey::OperationMode | OptionKey::Pattern | OptionKey::ChannelMode
        ) {
            state = set_parsed_option(instrument, &state, key, raw_val)?;
        }
    }

    // 3. Analog inputs (e.g. SLogic32U3 ADC modules).
    if let Some(analog_raw) = input.analog.as_deref() {
        let requested = parse_analog_list(analog_raw)?;
        for input in state.analog_inputs.clone() {
            let want = requested.contains(&input.index);
            if want != input.enabled {
                state = instrument.set_analog_enabled(input.index, want)?;
            }
        }
    }

    // 4. Channels + Rate tier resolution.
    let requested_channels = match input.channels.as_deref() {
        Some(raw) => Some(parse_channel_list(raw, names)?),
        None => None,
    };
    let requested_rate = match input.rate.as_deref() {
        Some(raw) => Some(parse_frequency_hz(raw)?),
        None => None,
    };

    if requested_channels.is_some() || requested_rate.is_some() {
        let target_channels = requested_channels
            .clone()
            .unwrap_or_else(|| state.enabled_channels.clone());
        if !state.rate_tiers.is_empty() {
            let chosen = state.rate_tiers.iter().enumerate().find(|(_, tier)| {
                tier.fits(&target_channels)
                    && requested_rate.is_none_or(|r| {
                        if tier.samplerates.is_empty() {
                            r <= tier.max_samplerate
                        } else {
                            tier.samplerates.contains(&r)
                        }
                    })
            });
            match chosen {
                Some((tier_idx, _)) => {
                    state = instrument.select_rate_tier(tier_idx, &target_channels)?;
                }
                None => {
                    let tiers_desc: Vec<String> = state
                        .rate_tiers
                        .iter()
                        .enumerate()
                        .map(|(i, t)| {
                            format!(
                                "tier {i}: <= {} ch in D0..D{}, max {}",
                                t.channels,
                                t.span.saturating_sub(1),
                                format_freq_hz(t.max_samplerate as f64)
                            )
                        })
                        .collect();
                    return Err(CliError::config(
                        "cli.unsupportedRateTier",
                        format!(
                            "channels {:?} and rate {:?} do not fit any rate tier of {}",
                            target_channels,
                            requested_rate.map(|r| format_freq_hz(r as f64)),
                            state.info.model
                        ),
                        Some(format!("Available tiers: {}", tiers_desc.join("; "))),
                    ));
                }
            }
        } else if let Some(channels) = requested_channels {
            state = instrument.set_enabled_channels(&channels)?;
        }
    }

    // 5. Sample rate.
    if let Some(rate) = requested_rate {
        if let Some(opt) = state
            .options
            .iter()
            .find(|o| o.key == OptionKey::Samplerate)
            && let OptionKind::Integers { values } = &opt.kind
            && !values.contains(&rate)
        {
            let lower = values.iter().copied().rfind(|&v| v < rate);
            let upper = values.iter().copied().find(|&v| v > rate);
            let mut near = Vec::new();
            if let Some(v) = lower {
                near.push(format_freq_hz(v as f64));
            }
            if let Some(v) = upper {
                near.push(format_freq_hz(v as f64));
            }
            return Err(CliError::config(
                "cli.unsupportedSamplerate",
                format!(
                    "sample rate {} is not supported in the current mode/channel tier",
                    format_freq_hz(rate as f64)
                ),
                Some(format!(
                    "Nearest supported rates: {}. Run `hsync-cli devices info {}` for all rates.",
                    near.join(", "),
                    state.info.id
                )),
            ));
        }
        state = instrument.set_option(OptionKey::Samplerate, &OptionValue::Integer(rate))?;
    }

    // 6. Sample limit from --samples or --duration.
    let effective_rate = current_integer_option(&state, OptionKey::Samplerate).unwrap_or(0);
    let requested_samples = if let Some(raw) = input.samples.as_deref() {
        Some(parse_count(raw)?)
    } else if let Some(raw) = input.duration.as_deref() {
        if effective_rate == 0 {
            return Err(CliError::usage(
                "--duration requires a non-zero sample rate; pass --samples instead",
            ));
        }
        let ns = parse_duration_ns(raw)?;
        let exact_f = ((ns * effective_rate as f64) / 1e9).round();
        if !exact_f.is_finite() || exact_f < 0.0 || exact_f > u64::MAX as f64 {
            return Err(CliError::usage(format!(
                "--duration '{raw}' exceeds representable sample count at {effective_rate} Hz"
            )));
        }
        Some((exact_f as u64).max(1))
    } else {
        None
    };
    if let Some(limit) = requested_samples {
        state = set_sample_limit(instrument, &state, limit)?;
    }

    // 7. Threshold voltage.
    if let Some(raw) = input.threshold.as_deref() {
        let volts: f64 = raw
            .trim()
            .trim_end_matches(['v', 'V'])
            .parse()
            .map_err(|_| CliError::usage(format!("invalid --threshold '{raw}' (e.g. 1.8, 3.3)")))?;
        if !volts.is_finite() || volts < 0.0 {
            return Err(CliError::usage(format!(
                "invalid --threshold '{raw}': voltage must be non-negative"
            )));
        }
        if state
            .options
            .iter()
            .any(|o| o.key == OptionKey::Vth && o.enabled)
        {
            state = instrument.set_option(OptionKey::Vth, &OptionValue::Number(volts))?;
        } else if let Some(opt) = state
            .options
            .iter()
            .find(|o| o.key == OptionKey::Threshold && o.enabled)
            && let OptionKind::Choice { choices } = &opt.kind
        {
            let matched = choices
                .iter()
                .find(|c| {
                    parse_threshold_choice_volts(&c.id).is_some_and(|v| (v - volts).abs() <= 0.05)
                        || c.id.eq_ignore_ascii_case(raw.trim())
                })
                .map(|c| c.id.clone())
                .ok_or_else(|| {
                    let ids: Vec<&str> = choices.iter().map(|c| c.id.as_str()).collect();
                    CliError::config(
                        "cli.unsupportedThreshold",
                        format!("threshold {volts}V does not match any fixed threshold choice"),
                        Some(format!("Available choices: {}", ids.join(", "))),
                    )
                })?;
            state = instrument.set_option(OptionKey::Threshold, &OptionValue::Choice(matched))?;
        } else {
            return Err(CliError::config(
                "cli.unsupportedThreshold",
                format!(
                    "{} does not support adjustable threshold voltage",
                    state.info.model
                ),
                None,
            ));
        }
    }

    // 8. Remaining raw --option key=value overrides.
    for &(key, ref raw_val) in &raw_options {
        if !matches!(
            key,
            OptionKey::OperationMode | OptionKey::Pattern | OptionKey::ChannelMode
        ) {
            state = set_parsed_option(instrument, &state, key, raw_val)?;
        }
    }

    Ok(state)
}

pub fn align_sample_limit(state: &DeviceState, samples: u64) -> u64 {
    if let Some(opt) = state
        .options
        .iter()
        .find(|o| o.key == OptionKey::SampleLimit)
    {
        match &opt.kind {
            OptionKind::Range { min, max, step } => {
                let min_u = (*min).max(1.0) as u64;
                let max_u = *max as u64;
                let step_u = (*step).max(1.0) as u64;
                let clamped = samples.clamp(min_u, max_u);
                let aligned = clamped.div_ceil(step_u) * step_u;
                aligned.min(max_u)
            }
            OptionKind::Integers { values } => values
                .iter()
                .copied()
                .find(|&v| v >= samples)
                .or_else(|| values.last().copied())
                .unwrap_or(samples),
            _ => samples,
        }
    } else {
        samples
    }
}

fn set_sample_limit(
    instrument: &mut Instrument,
    state: &DeviceState,
    limit: u64,
) -> Result<DeviceState, CliError> {
    if let Some(opt) = state
        .options
        .iter()
        .find(|o| o.key == OptionKey::SampleLimit)
    {
        let aligned = align_sample_limit(state, limit);
        if let OptionKind::Range { min, max, .. } = opt.kind
            && ((limit as f64) < min || (limit as f64) > max)
        {
            return Err(CliError::config(
                "cli.invalidSampleLimit",
                format!("requested {limit} samples is outside supported range {min:.0}..{max:.0}"),
                Some(format!(
                    "Choose a sample count between {min:.0} and {max:.0}."
                )),
            ));
        }
        return instrument
            .set_option(OptionKey::SampleLimit, &OptionValue::Integer(aligned))
            .map_err(Into::into);
    }
    Ok(state.clone())
}

fn parse_analog_list(raw: &str) -> Result<Vec<ChannelIndex>, CliError> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let s = part.trim();
        if s.is_empty() {
            continue;
        }
        let num_str = s
            .strip_prefix('A')
            .or_else(|| s.strip_prefix('a'))
            .unwrap_or(s);
        let idx: u16 = num_str.parse().map_err(|_| {
            CliError::usage(format!(
                "invalid analog channel '{s}' (expected 0, 1, A0, A1)"
            ))
        })?;
        let full = if idx >= ANALOG_BASE {
            idx
        } else {
            ANALOG_BASE + idx
        };
        if !out.contains(&full) {
            out.push(full);
        }
    }
    Ok(out)
}

fn parse_option_key(name: &str) -> Result<OptionKey, CliError> {
    match name.to_lowercase().replace(['-', '_'], "").as_str() {
        "operationmode" | "mode" => Ok(OptionKey::OperationMode),
        "channelmode" => Ok(OptionKey::ChannelMode),
        "samplerate" | "rate" => Ok(OptionKey::Samplerate),
        "samplelimit" | "samples" => Ok(OptionKey::SampleLimit),
        "threshold" => Ok(OptionKey::Threshold),
        "vth" => Ok(OptionKey::Vth),
        "filter" => Ok(OptionKey::Filter),
        "rle" => Ok(OptionKey::Rle),
        "externalclock" => Ok(OptionKey::ExternalClock),
        "clockfallingedge" => Ok(OptionKey::ClockFallingEdge),
        "externaltrigger" => Ok(OptionKey::ExternalTrigger),
        "bufferoption" => Ok(OptionKey::BufferOption),
        "pattern" => Ok(OptionKey::Pattern),
        _ => Err(CliError::usage(format!(
            "unknown device option '{name}'; run `hsync-cli devices info <id>` to list option keys"
        ))),
    }
}

fn set_choice_option(
    instrument: &mut Instrument,
    state: &DeviceState,
    key: OptionKey,
    raw: &str,
) -> Result<DeviceState, CliError> {
    let opt = state.options.iter().find(|o| o.key == key).ok_or_else(|| {
        CliError::config(
            "cli.unsupportedOption",
            format!("{} does not support option {:?}", state.info.model, key),
            None,
        )
    })?;
    if let OptionKind::Choice { choices } = &opt.kind {
        let matched = choices
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(raw))
            .map(|c| c.id.clone())
            .ok_or_else(|| {
                let ids: Vec<&str> = choices.iter().map(|c| c.id.as_str()).collect();
                CliError::config(
                    "cli.invalidOptionValue",
                    format!("invalid value '{raw}' for {:?}", key),
                    Some(format!("Allowed values: {}", ids.join(", "))),
                )
            })?;
        return instrument
            .set_option(key, &OptionValue::Choice(matched))
            .map_err(Into::into);
    }
    Err(CliError::usage(format!(
        "option {:?} is not a choice option",
        key
    )))
}

fn set_parsed_option(
    instrument: &mut Instrument,
    state: &DeviceState,
    key: OptionKey,
    raw: &str,
) -> Result<DeviceState, CliError> {
    let opt = state.options.iter().find(|o| o.key == key).ok_or_else(|| {
        CliError::config(
            "cli.unsupportedOption",
            format!("{} does not support option {:?}", state.info.model, key),
            None,
        )
    })?;
    let val = match &opt.kind {
        OptionKind::Bool => match raw.to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => OptionValue::Bool(true),
            "false" | "0" | "no" | "off" => OptionValue::Bool(false),
            _ => {
                return Err(CliError::usage(format!(
                    "invalid boolean '{raw}' for {:?}",
                    key
                )));
            }
        },
        OptionKind::Choice { choices } => {
            let matched = choices
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(raw))
                .map(|c| c.id.clone())
                .ok_or_else(|| {
                    let ids: Vec<&str> = choices.iter().map(|c| c.id.as_str()).collect();
                    CliError::config(
                        "cli.invalidOptionValue",
                        format!("invalid value '{raw}' for {:?}", key),
                        Some(format!("Allowed values: {}", ids.join(", "))),
                    )
                })?;
            OptionValue::Choice(matched)
        }
        OptionKind::Integers { .. } => {
            let n = parse_frequency_hz(raw).or_else(|_| parse_count(raw))?;
            OptionValue::Integer(n)
        }
        OptionKind::Range { .. } => {
            if key == OptionKey::SampleLimit {
                OptionValue::Integer(parse_count(raw)?)
            } else {
                let f: f64 = raw.parse().map_err(|_| {
                    CliError::usage(format!("invalid number '{raw}' for {:?}", key))
                })?;
                OptionValue::Number(f)
            }
        }
    };
    instrument.set_option(key, &val).map_err(Into::into)
}

pub fn current_integer_option(state: &DeviceState, key: OptionKey) -> Option<u64> {
    state
        .options
        .iter()
        .find(|o| o.key == key)
        .and_then(|o| o.value.as_integer())
}

pub fn current_choice_option(state: &DeviceState, key: OptionKey) -> Option<String> {
    state
        .options
        .iter()
        .find(|o| o.key == key)
        .and_then(|o| o.value.as_choice().map(str::to_owned))
}

pub fn estimate_memory_bytes(samples: u64, logic_channels: usize, analog_channels: usize) -> u64 {
    let logic_bytes = samples.div_ceil(8).saturating_mul(logic_channels as u64);
    let analog_bytes = samples
        .saturating_mul(2)
        .saturating_mul(analog_channels as u64);
    let raw = logic_bytes.saturating_add(analog_bytes);
    // Include ~10% headroom for mipmap summaries and staging buffers.
    raw.saturating_add(raw / 10)
}

/// Killable background handle for `--exec` DUT stimulus commands so timeouts never hang.
pub struct ExecHandle {
    kill_flag: Arc<AtomicBool>,
    thread: JoinHandle<ExecResult>,
}

impl ExecHandle {
    /// Signals termination immediately if `kill_now` is true, or waits up to `grace` before
    /// terminating a still-running command, then collects its [`ExecResult`].
    pub fn finish(self, kill_now: bool, grace: Duration) -> Option<ExecResult> {
        if kill_now {
            self.kill_flag.store(true, Ordering::Release);
        } else {
            let deadline = Instant::now() + grace;
            while !self.thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(15));
            }
            if !self.thread.is_finished() {
                self.kill_flag.store(true, Ordering::Release);
            }
        }
        self.thread.join().ok()
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<Vec<u8>>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = reader.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut guard = buf.lock();
            if guard.len() <= EXEC_OUTPUT_CAP {
                let take = (EXEC_OUTPUT_CAP + 1 - guard.len()).min(n);
                guard.extend_from_slice(&chunk[..take]);
            }
        }
    })
}

fn parse_threshold_choice_volts(id: &str) -> Option<f64> {
    let lower = id.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix('v') {
        if !rest.contains('.') && rest.len() == 2 && rest.chars().all(|c| c.is_ascii_digit()) {
            return rest.parse::<f64>().ok().map(|n| n / 10.0);
        }
        if let Ok(v) = rest.parse::<f64>() {
            return Some(v);
        }
    }
    lower.trim_end_matches('v').parse::<f64>().ok()
}

pub fn spawn_exec(command: String) -> ExecHandle {
    let kill_flag = Arc::new(AtomicBool::new(false));
    let flag_bg = Arc::clone(&kill_flag);
    let thread = std::thread::spawn(move || {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", &command]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", &command]);
            c
        };
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                return ExecResult {
                    command,
                    exit_code: None,
                    success: false,
                    stdout: String::new(),
                    stderr: format!("failed to execute command: {err}"),
                    truncated: false,
                };
            }
        };

        let stdout_buf = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf = Arc::new(Mutex::new(Vec::new()));
        let out_reader = child
            .stdout
            .take()
            .map(|r| spawn_pipe_reader(r, Arc::clone(&stdout_buf)));
        let err_reader = child
            .stderr
            .take()
            .map(|r| spawn_pipe_reader(r, Arc::clone(&stderr_buf)));

        let mut killed = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {}
                Err(_) => break None,
            }
            if flag_bg.load(Ordering::Acquire) {
                killed = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            std::thread::sleep(Duration::from_millis(15));
        };

        if killed {
            let drain_until = Instant::now() + Duration::from_millis(100);
            for handle in [out_reader, err_reader].into_iter().flatten() {
                while !handle.is_finished() && Instant::now() < drain_until {
                    std::thread::sleep(Duration::from_millis(10));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        } else {
            for handle in [out_reader, err_reader].into_iter().flatten() {
                let _ = handle.join();
            }
        }

        let (stdout, trunc_out) = truncate_utf8(&stdout_buf.lock(), EXEC_OUTPUT_CAP);
        let (mut stderr, trunc_err) = truncate_utf8(&stderr_buf.lock(), EXEC_OUTPUT_CAP);
        if killed && stderr.is_empty() {
            stderr = "terminated after capture ended or timed out".into();
        }
        ExecResult {
            command,
            exit_code: status.and_then(|s| s.code()),
            success: !killed && status.is_some_and(|s| s.success()),
            stdout,
            stderr,
            truncated: trunc_out || trunc_err,
        }
    });
    ExecHandle { kill_flag, thread }
}

fn truncate_utf8(bytes: &[u8], cap: usize) -> (String, bool) {
    if bytes.len() <= cap {
        (String::from_utf8_lossy(bytes).into_owned(), false)
    } else {
        (String::from_utf8_lossy(&bytes[..cap]).into_owned(), true)
    }
}

pub fn take_fallback_snapshot(
    instrument: &mut Instrument,
    workspace: &mut Workspace,
    state: &DeviceState,
    out_path: Option<&str>,
    channel_names: &BTreeMap<ChannelIndex, String>,
) -> Result<InspectReport, CliError> {
    let rate = current_integer_option(state, OptionKey::Samplerate).unwrap_or(1_000_000);
    let original_limit = current_integer_option(state, OptionKey::SampleLimit);
    let limit = original_limit.unwrap_or(65_536);
    let snap_samples = align_sample_limit(state, limit.min((rate / 50).max(4096)).min(65_536));
    let _ = instrument.set_option(OptionKey::SampleLimit, &OptionValue::Integer(snap_samples));

    let (tx, rx) = crossbeam_channel::unbounded::<LiveStatus>();
    let sink: EventSink = Arc::new(move |event| {
        if let SessionEvent::Live(status) = event {
            let _ = tx.send(status);
        }
    });
    let started = instrument.start(
        workspace,
        CaptureRequest {
            instant: true,
            ..CaptureRequest::default()
        },
        sink,
    );
    let summary = match started {
        Ok(summary) => summary,
        Err(err) => {
            if let Some(orig) = original_limit {
                let _ = instrument.set_option(OptionKey::SampleLimit, &OptionValue::Integer(orig));
            }
            return Err(err.into());
        }
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() >= deadline {
            instrument.stop();
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(status) if status.phase == LivePhase::Ended => break,
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(orig) = original_limit {
        let _ = instrument.set_option(OptionKey::SampleLimit, &OptionValue::Integer(orig));
    }
    for (&ch, name) in channel_names {
        let _ = workspace.rename_channel(summary.id, ch, name);
    }
    if let Some(path) = out_path {
        save_or_export_capture(workspace, summary.id, Path::new(path), false)?;
    }
    let final_summary = workspace.summary().ok_or_else(|| {
        CliError::runtime("error.session.noCapture", "snapshot missing", false, None)
    })?;
    let cap = workspace.capture(summary.id)?;
    let guard = cap.read();
    Ok(inspect::build_report(
        &guard,
        &final_summary,
        None,
        0..guard.len(),
        ProfileOptions::default(),
    ))
}

/// Saves or exports capture `capture_id` based on the destination file extension.
pub fn save_or_export_capture(
    workspace: &mut Workspace,
    capture_id: u64,
    path: &Path,
    every_sample: bool,
) -> Result<(), CliError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    let kind = match ext.as_deref() {
        Some("hsync") | None => ExportKind::Hsync,
        Some("dsl") => ExportKind::Dsl,
        Some("csv") => ExportKind::Csv,
        Some("vcd") => ExportKind::Vcd,
        Some("fst") => ExportKind::Fst,
        Some("sr") => ExportKind::Sigrok,
        Some("bin") => ExportKind::Binary,
        Some(other) => {
            return Err(CliError::usage(format!(
                "unsupported output format '.{other}' (expected .hsync, .dsl, .csv, .vcd, .fst, .sr, .bin)"
            )));
        }
    };
    if kind == ExportKind::Hsync {
        workspace.save(capture_id, path, serde_json::json!({}))?;
    } else {
        let source = workspace.export_source(capture_id)?;
        source.export(
            path,
            &ExportRequest {
                kind,
                every_sample,
                range: None,
                channels: Vec::new(),
            },
            &mut |_| true,
        )?;
    }
    Ok(())
}
