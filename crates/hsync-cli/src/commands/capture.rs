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
use hsync_core::{ANALOG_BASE, ChannelIndex, UiError};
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
use crate::stop_on::{ProtocolStopHit, ProtocolStopMatcher, ProtocolStopSpec, ProtocolWatch};
use crate::units::{
    Timestamp, format_bytes, format_freq_hz, format_samples_time, parse_bytes, parse_channel_list,
    parse_count, parse_duration, parse_duration_ns, parse_frequency_hz, parse_trigger_spec,
    resolve_channel,
};

/// Default memory guardrail (512 MiB) so an agent cannot accidentally allocate gigabytes.
pub const DEFAULT_MAX_MEMORY: u64 = 512 * 1024 * 1024;
pub const DEFAULT_TRIGGER_TIMEOUT: Duration = Duration::from_secs(10);
/// Floor of the default `--timeout`.
pub const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Fixed allowance of the default `--timeout` for arming, upload and saving.
const TOTAL_TIMEOUT_MARGIN: Duration = Duration::from_secs(10);
/// How long a capture may take to end after it was told to stop before the CLI gives up on it.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long `--exec` may keep running after a capture ends before it is killed.
pub const DEFAULT_EXEC_GRACE: Duration = Duration::from_secs(10);
const EXEC_OUTPUT_CAP: usize = 4096;
/// How long `--exec` output readers may keep draining after the command has exited.
const EXEC_DRAIN: Duration = Duration::from_millis(500);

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
      --timeout <time>          Maximum total wall-clock capture time (default: the requested
                                length x1.5 + trigger timeout + 10s, at least 60s)
      --fallback-instant        On trigger timeout, take a short instant snapshot to inspect idle levels
      --exec <command>          Arm-then-act: run shell command once capture is armed/started
                                (its stdin is empty)
      --exec-grace <time>       How long --exec may keep running after the capture ends before
                                it is killed (default 10s)
      --stop-on-error           Software protocol trigger: stop once live decoding sees an error
      --stop-on-event <query>   Software protocol trigger: stop once a decoded event matches <query>
      --stop-where <expr>       Software protocol trigger field filter (repeatable, e.g. address=0x62)
      --stop-after-events <N>   Stop at a stream's Nth decoded event, or at its Nth event matching
                                --stop-on-event/--stop-where when either is given
      --stop-stream <name>      Restrict software protocol trigger to this exposed stream (or the
                                streams of the decoder with this label)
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
        "exec-grace",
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
    let explicit_total_timeout = args.value("timeout").map(parse_duration).transpose()?;
    let exec_grace = match args.value("exec-grace") {
        Some(raw) => parse_duration(raw)?,
        None => DEFAULT_EXEC_GRACE,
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
    // 5. Remaining raw options
    // 6. Sample limit (from --samples or --duration)
    // 7. Threshold voltage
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
    let total_timeout = explicit_total_timeout.unwrap_or_else(|| {
        default_total_timeout(
            sample_limit,
            samplerate,
            has_trigger.then_some(trigger_timeout),
        )
    });

    let post_trigger = args.value("post-trigger").map(parse_duration).transpose()?;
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
    let mut workspace = Workspace::new();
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
            duration_ns: (samplerate > 0).then_some(sample_limit as f64 * 1e9 / samplerate as f64),
            enabled_channels: state.enabled_channels.clone(),
            analog_channels: active_analog,
            hardware_depth: state.hardware_depth,
            estimated_memory_bytes: estimated_memory,
            max_memory_bytes: max_memory,
            triggered: has_trigger,
            trigger_position_percent: trigger_pos,
        };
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
        } else {
            outln!(
                "Dry run: {} ({}) [id={}]",
                report.model,
                report.driver,
                report.device
            );
            outln!(
                "  rate={}  samples={} ({})  channels={:?}",
                format_freq_hz(report.samplerate as f64),
                report.sample_limit,
                format_samples_time(report.sample_limit, report.samplerate),
                report.enabled_channels
            );
            outln!(
                "  estimated memory={} (limit {})  trigger={}",
                format_bytes(report.estimated_memory_bytes),
                format_bytes(report.max_memory_bytes),
                if report.triggered { "armed" } else { "instant" }
            );
        }
        return Ok(());
    }

    // A capture that cannot be saved would be lost after it was taken: check first.
    if let Some(out_path) = args.value("out") {
        check_output_path(Path::new(out_path))?;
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
    let preset = live_decoders.map(|decoders| live_preset(&instrument, &channel_names, decoders));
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

    let (tx, rx) = crossbeam_channel::unbounded::<LiveStatus>();
    let sink: EventSink = Arc::new(move |event| {
        if let SessionEvent::Live(status) = event {
            let _ = tx.send(status);
        }
    });
    let started = Instant::now();
    let summary = instrument.start(&mut workspace, request, sink)?;
    let capture_id = summary.id;
    let live_decoding = workspace.decoding(capture_id)?;
    let mut watch = stop_matcher
        .map(|matcher| ProtocolWatch::new(matcher, Arc::clone(&live_decoding), samplerate));
    let watching = watch.is_some();
    let mut poll_watch = |status: &LiveStatus| watch.as_mut().is_some_and(|w| w.poll(status));

    let initial = LiveStatus {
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
    let CaptureRun {
        latest,
        trigger_timed_out,
        total_timed_out,
        watch_stopped,
        exec: exec_result,
        ..
    } = drive_capture(
        &instrument,
        &rx,
        initial,
        CaptureLoop {
            started,
            trigger_timeout: has_trigger.then_some(trigger_timeout),
            total_timeout,
            exec: args.value("exec").map(str::to_owned),
            exec_grace,
            cancelled: &|| false,
            watch: if watching {
                Some(&mut poll_watch)
            } else {
                None
            },
        },
    )?;

    live_decoding.wait();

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
                outln!(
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

    // A device failure is the error to report, before any protocol stop it kept from
    // matching.
    if let Some(ui_err) = &latest.error {
        return Err(CliError::from_ui_error(ui_err));
    }
    let mut protocol_hit: Option<ProtocolStopHit> = None;
    if let Some(watch) = watch {
        let (final_rate, final_trig) = workspace
            .summary()
            .map(|s| (s.info.samplerate, s.info.trigger_sample))
            .unwrap_or((samplerate, latest.trigger_sample));
        protocol_hit = Some(watch.judge(&latest, final_rate, final_trig, || {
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
            CliError::trigger_timeout(elapsed_ms, Some(hint.into()))
        })?);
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
            if watch_stopped && protocol_hit.is_some() {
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
            && (!watching || protocol_hit.is_some()),
        end_reason: end_reason.into(),
        overflow: latest.overflow,
        samplerate: final_summary.info.samplerate,
        sample_count: final_summary.info.sample_count,
        duration_ns: (final_summary.info.samplerate > 0).then_some(
            final_summary.info.sample_count as f64 * 1e9 / final_summary.info.samplerate as f64,
        ),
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

    outln!(
        "Captured {} samples ({}) @ {} from {} ({}) [{}]",
        report.sample_count,
        format_samples_time(report.sample_count, report.samplerate),
        format_freq_hz(report.samplerate as f64),
        report.model,
        report.driver,
        report.end_reason
    );
    if let Some(trig) = &report.trigger {
        outln!(
            "  trigger at sample {} ({})",
            trig.sample,
            format_samples_time(trig.sample, report.samplerate)
        );
    }
    if report.overflow {
        outln!("  warning: USB overflow occurred during capture");
    }
    if let Some(file) = &report.output_file {
        outln!("  saved: {file}");
    }
    if let Some(exec) = &report.exec {
        outln!("  exec `{}` -> exit={:?}", exec.command, exec.exit_code);
    }
    if let Some(inspect) = &report.inspect {
        outln!();
        inspect::print_human_report(inspect);
    }
    if !report.decoders.is_empty() {
        outln!();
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
/// analog -> channels & rate tiers -> sample rate -> extra options -> sample limit -> threshold).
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
    let raw_sets = |key: OptionKey| raw_options.iter().any(|(k, _)| *k == key);
    if raw_sets(OptionKey::Samplerate) && input.rate.is_some() {
        return Err(CliError::usage(
            "specify the sample rate once: either --rate or --option samplerate",
        ));
    }
    if raw_sets(OptionKey::SampleLimit) && (input.samples.is_some() || input.duration.is_some()) {
        return Err(CliError::usage(
            "specify the sample count once: either --samples/--duration or --option samples",
        ));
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

    // 6. Remaining raw --option key=value overrides, before the sample limit: a raw sample
    //    rate changes how many samples --duration means, and options such as RLE change the
    //    allowed range of the limit.
    for &(key, ref raw_val) in &raw_options {
        if !matches!(
            key,
            OptionKey::OperationMode | OptionKey::Pattern | OptionKey::ChannelMode
        ) {
            state = set_parsed_option(instrument, &state, key, raw_val)?;
        }
    }

    // 7. Sample limit from --samples or --duration.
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

    // 8. Threshold voltage.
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

/// The preset of a capture whose `decoders` run live: the open device's own channel names
/// (such as the Demo protocol pattern's SCL and SDA) with `names` over them, and `decoders` in
/// place of the device's.
pub fn live_preset(
    instrument: &Instrument,
    names: &BTreeMap<ChannelIndex, String>,
    decoders: serde_json::Value,
) -> CapturePreset {
    let mut channel_names = instrument
        .device_preset()
        .map(|preset| preset.channel_names)
        .unwrap_or_default();
    channel_names.extend(names.iter().map(|(&ch, name)| (ch, name.clone())));
    CapturePreset {
        channel_names,
        decoders: Some(decoders),
    }
}

/// The `--timeout` used when none is given: the requested capture length plus half again, the
/// trigger timeout when a trigger is armed and a fixed margin, but never less than 60 s, so a
/// long `--duration` is not cut off by the default.
pub fn default_total_timeout(
    sample_limit: u64,
    samplerate: u64,
    trigger_wait: Option<Duration>,
) -> Duration {
    let capture = if samplerate > 0 {
        Duration::try_from_secs_f64(sample_limit as f64 / samplerate as f64)
            .unwrap_or(Duration::MAX)
    } else {
        Duration::ZERO
    };
    capture
        .saturating_add(capture / 2)
        .saturating_add(trigger_wait.unwrap_or(Duration::ZERO))
        .saturating_add(TOTAL_TIMEOUT_MARGIN)
        .max(DEFAULT_TOTAL_TIMEOUT)
}

/// What the capture loop must do next, as decided by [`CaptureDeadlines::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeadlineAction {
    /// Keep waiting for the capture.
    Wait,
    /// The trigger did not fire in time: stop the capture.
    StopTrigger,
    /// The capture ran past the total timeout: stop it.
    StopTotal,
    /// The capture did not end within the grace period after being stopped.
    GiveUp,
}

/// Wall-clock limits of a running capture: how long the trigger may take to fire, how long the
/// whole capture may take, and how long the device may take to end once stopped.
#[derive(Debug, Clone, Copy)]
struct CaptureDeadlines {
    /// Trigger timeout; `None` for an instant capture.
    trigger: Option<Duration>,
    total: Duration,
    stop_grace: Duration,
}

impl CaptureDeadlines {
    /// Decides the next step from whether the trigger has fired (see [`trigger_fired`]), the
    /// time since the capture started and, once stop has been sent, the time it was sent.
    fn check(
        &self,
        fired: bool,
        elapsed: Duration,
        stopped_at: Option<Duration>,
    ) -> DeadlineAction {
        if let Some(at) = stopped_at {
            return if elapsed.saturating_sub(at) >= self.stop_grace {
                DeadlineAction::GiveUp
            } else {
                DeadlineAction::Wait
            };
        }
        if let Some(trigger) = self.trigger
            && !fired
            && elapsed >= trigger
        {
            return DeadlineAction::StopTrigger;
        }
        if elapsed >= self.total {
            return DeadlineAction::StopTotal;
        }
        DeadlineAction::Wait
    }
}

/// Whether the trigger has fired. In buffer mode, DSLogic and ATK-Logic stay `Waiting` until
/// the filled buffer uploads, but report the trigger earlier through `hardware_triggered`.
fn trigger_fired(status: &LiveStatus) -> bool {
    status.phase != LivePhase::Waiting
        || status.hardware_triggered
        || status.trigger_sample.is_some()
}

/// The error returned when a stopped capture never ends.
fn stop_timeout_error(grace: Duration) -> CliError {
    CliError::runtime(
        "cli.captureTimeout",
        format!(
            "capture did not end within {} ms after it was stopped",
            grace.as_millis()
        ),
        true,
        Some("Unplug the logic analyzer, plug it back in, and retry.".into()),
    )
}

/// What [`drive_capture`] needs besides the instrument and the capture's status channel.
pub struct CaptureLoop<'a> {
    /// The instant the trigger and total timeouts are counted from.
    pub started: Instant,
    /// How long the trigger may take to fire; `None` for an instant capture.
    pub trigger_timeout: Option<Duration>,
    /// How long the whole capture may take before it is stopped.
    pub total_timeout: Duration,
    /// `--exec` stimulus started once the hardware is armed or capturing.
    pub exec: Option<String>,
    /// How long the stimulus may keep running after the capture ends.
    pub exec_grace: Duration,
    /// Polled while the capture runs; once it returns true the capture is stopped.
    pub cancelled: &'a dyn Fn() -> bool,
    /// Looked at with the latest status after every batch of statuses and every poll until the
    /// capture has been stopped; once it returns true the capture is stopped (a protocol stop).
    pub watch: Option<&'a mut dyn FnMut(&LiveStatus) -> bool>,
}

/// How [`drive_capture`] left a capture.
pub struct CaptureRun {
    /// The last status the capture reported.
    pub latest: LiveStatus,
    /// The trigger did not fire in time, so the capture was stopped.
    pub trigger_timed_out: bool,
    /// The capture ran past the total timeout, so it was stopped.
    pub total_timed_out: bool,
    /// [`CaptureLoop::cancelled`] asked for the capture to stop.
    pub cancelled: bool,
    /// [`CaptureLoop::watch`] asked for the capture to stop.
    pub watch_stopped: bool,
    /// What the `--exec` stimulus did, if one ran.
    pub exec: Option<ExecResult>,
}

/// Follows a started capture through `rx` until it ends, applying the trigger timeout (only
/// until the trigger has fired, see [`trigger_fired`]), the total timeout, cancellation and the
/// [`CaptureLoop::watch`] hook. Statuses queued while nobody was reading (as after
/// `capture_arm`) are read before any timeout is checked. Once stopped, the capture gets
/// [`STOP_GRACE`] to end before this gives up with `cli.captureTimeout`. When the status
/// channel closes without the capture ending, it is reported as failed with
/// `error.device.lost`; callers must therefore not keep a sender of `rx` themselves.
pub fn drive_capture(
    instrument: &Instrument,
    rx: &crossbeam_channel::Receiver<LiveStatus>,
    mut latest: LiveStatus,
    opts: CaptureLoop<'_>,
) -> Result<CaptureRun, CliError> {
    let deadlines = CaptureDeadlines {
        trigger: opts.trigger_timeout,
        total: opts.total_timeout,
        stop_grace: STOP_GRACE,
    };
    let mut exec_cmd = opts.exec;
    let mut watch = opts.watch;
    let mut exec_handle: Option<ExecHandle> = None;
    let mut trigger_timed_out = false;
    let mut total_timed_out = false;
    let mut cancelled = false;
    let mut watch_stopped = false;
    let mut stopped_at: Option<Duration> = None;

    'capture: while latest.phase != LivePhase::Ended {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(first) => {
                // Read everything queued before judging the deadlines: a capture collected late
                // may have fired its trigger, or ended, long ago.
                let mut next = Some(first);
                while let Some(status) = next {
                    // Start the `--exec` stimulus as soon as the hardware is armed or capturing.
                    if exec_handle.is_none()
                        && matches!(status.phase, LivePhase::Waiting | LivePhase::Capturing)
                        && let Some(cmd) = exec_cmd.take()
                    {
                        exec_handle = Some(spawn_exec(cmd));
                    }
                    latest = status;
                    if latest.phase == LivePhase::Ended {
                        break 'capture;
                    }
                    next = rx.try_recv().ok();
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                // The capture thread went away without saying the capture ended (it panicked,
                // say): nothing more will come, so the capture is lost.
                latest.phase = LivePhase::Ended;
                latest.end = Some(EndKind::Failed);
                latest
                    .error
                    .get_or_insert_with(|| UiError::new("error.device.lost"));
                break;
            }
        }
        let elapsed = opts.started.elapsed();
        if stopped_at.is_none() && (opts.cancelled)() {
            cancelled = true;
            stopped_at = Some(elapsed);
            instrument.stop();
        }
        if stopped_at.is_none()
            && let Some(watch) = watch.as_mut()
            && watch(&latest)
        {
            watch_stopped = true;
            stopped_at = Some(elapsed);
            instrument.stop();
        }
        match deadlines.check(trigger_fired(&latest), elapsed, stopped_at) {
            DeadlineAction::Wait => {}
            DeadlineAction::StopTrigger => {
                trigger_timed_out = true;
                stopped_at = Some(elapsed);
                instrument.stop();
            }
            DeadlineAction::StopTotal => {
                total_timed_out = true;
                stopped_at = Some(elapsed);
                instrument.stop();
            }
            DeadlineAction::GiveUp => {
                if let Some(handle) = exec_handle {
                    let _ = handle.finish(true, Duration::ZERO);
                }
                return Err(stop_timeout_error(STOP_GRACE));
            }
        }
    }

    let exec = exec_handle.and_then(|h| {
        h.finish(
            trigger_timed_out || total_timed_out || cancelled,
            opts.exec_grace,
        )
    });
    Ok(CaptureRun {
        latest,
        trigger_timed_out,
        total_timed_out,
        cancelled,
        watch_stopped,
        exec,
    })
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
        let mut cmd = shell_command(&command);
        // Under `hsync-cli mcp`, stdin is the JSON-RPC stream: the command must not read it.
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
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

        // A background process the command started (`server &`) may keep the pipes open long
        // after the shell exits, so the readers get a bounded time to drain and are then left
        // behind instead of joined.
        let drain = if killed {
            Duration::from_millis(100)
        } else {
            EXEC_DRAIN
        };
        let drain_until = Instant::now() + drain;
        for handle in [out_reader, err_reader].into_iter().flatten() {
            while !handle.is_finished() && Instant::now() < drain_until {
                std::thread::sleep(Duration::from_millis(10));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }

        let (stdout, trunc_out) = truncate_utf8(&stdout_buf.lock(), EXEC_OUTPUT_CAP);
        let (mut stderr, trunc_err) = truncate_utf8(&stderr_buf.lock(), EXEC_OUTPUT_CAP);
        if killed && stderr.is_empty() {
            stderr = "terminated after the capture timed out or --exec-grace ran out".into();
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

/// The shell invocation that runs `command`: `cmd /C` on Windows, `sh -c` elsewhere.
#[cfg(windows)]
fn shell_command(command: &str) -> Command {
    use std::os::windows::process::CommandExt;
    // `cmd.exe` parses its command line itself; the MSVC-style escaping `arg` applies would
    // turn every inner `"` into `\"`, so the command goes through verbatim.
    let mut c = Command::new("cmd");
    c.arg("/C").raw_arg(command);
    c
}

/// The shell invocation that runs `command`: `cmd /C` on Windows, `sh -c` elsewhere.
#[cfg(not(windows))]
fn shell_command(command: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]);
    c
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
    let snapshot_started = Instant::now();
    let deadlines = CaptureDeadlines {
        trigger: None,
        total: Duration::from_secs(5),
        stop_grace: STOP_GRACE,
    };
    let mut stopped_at: Option<Duration> = None;
    let mut gave_up = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(status) if status.phase == LivePhase::Ended => break,
            Ok(_) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
        let elapsed = snapshot_started.elapsed();
        match deadlines.check(true, elapsed, stopped_at) {
            DeadlineAction::Wait => {}
            DeadlineAction::StopTrigger | DeadlineAction::StopTotal => {
                stopped_at = Some(elapsed);
                instrument.stop();
            }
            DeadlineAction::GiveUp => {
                gave_up = true;
                break;
            }
        }
    }
    if let Some(orig) = original_limit {
        let _ = instrument.set_option(OptionKey::SampleLimit, &OptionValue::Integer(orig));
    }
    if gave_up {
        return Err(stop_timeout_error(STOP_GRACE));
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

/// The export format a capture saved to `path` gets, from its extension (`.hsync` when none).
pub fn export_kind_for_path(path: &Path) -> Result<ExportKind, CliError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase);
    match ext.as_deref() {
        Some("hsync") | None => Ok(ExportKind::Hsync),
        Some("dsl") => Ok(ExportKind::Dsl),
        Some("csv") => Ok(ExportKind::Csv),
        Some("vcd") => Ok(ExportKind::Vcd),
        Some("fst") => Ok(ExportKind::Fst),
        Some("sr") => Ok(ExportKind::Sigrok),
        Some("bin") => Ok(ExportKind::Binary),
        Some(other) => Err(CliError::usage(format!(
            "unsupported output format '.{other}' (expected .hsync, .dsl, .csv, .vcd, .fst, .sr, .bin)"
        ))),
    }
}

/// Checks, before anything is captured, that a capture can be saved to `path`: a known
/// extension and an existing folder.
pub fn check_output_path(path: &Path) -> Result<(), CliError> {
    export_kind_for_path(path)?;
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
        && !dir.is_dir()
    {
        return Err(CliError::config(
            "cli.outputDirMissing",
            format!(
                "cannot save to '{}': folder '{}' does not exist",
                path.display(),
                dir.display()
            ),
            Some("Create the folder first or choose another output path.".into()),
        ));
    }
    Ok(())
}

/// Saves or exports capture `capture_id` based on the destination file extension.
pub fn save_or_export_capture(
    workspace: &mut Workspace,
    capture_id: u64,
    path: &Path,
    every_sample: bool,
) -> Result<(), CliError> {
    let kind = export_kind_for_path(path)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn waiting() -> LiveStatus {
        LiveStatus {
            capture_id: 1,
            phase: LivePhase::Waiting,
            samples: 0,
            limit: 1024,
            trigger_sample: None,
            hardware_triggered: false,
            hardware_samples: None,
            overflow: false,
            dropped: 0,
            end: None,
            error: None,
        }
    }

    const DEADLINES: CaptureDeadlines = CaptureDeadlines {
        trigger: Some(Duration::from_secs(10)),
        total: Duration::from_secs(60),
        stop_grace: Duration::from_secs(5),
    };

    #[test]
    fn buffer_trigger_reported_by_hardware_counts_as_fired() {
        // DSLogic buffer mode: still Waiting while the buffer fills, but the trigger fired.
        let filling = LiveStatus {
            hardware_triggered: true,
            hardware_samples: Some(512),
            ..waiting()
        };
        assert!(!trigger_fired(&waiting()));
        assert!(trigger_fired(&filling));
        let secs = |s| Duration::from_secs(s);
        assert_eq!(
            DEADLINES.check(trigger_fired(&filling), secs(30), None),
            DeadlineAction::Wait
        );
        assert_eq!(
            DEADLINES.check(trigger_fired(&waiting()), secs(10), None),
            DeadlineAction::StopTrigger
        );
        assert_eq!(
            DEADLINES.check(trigger_fired(&filling), secs(60), None),
            DeadlineAction::StopTotal
        );
        let instant = CaptureDeadlines {
            trigger: None,
            ..DEADLINES
        };
        assert_eq!(
            instant.check(trigger_fired(&waiting()), secs(30), None),
            DeadlineAction::Wait
        );
    }

    #[test]
    fn a_stopped_capture_that_never_ends_is_given_up_after_the_grace() {
        let at = Some(Duration::from_secs(60));
        assert_eq!(
            DEADLINES.check(true, Duration::from_secs(64), at),
            DeadlineAction::Wait
        );
        assert_eq!(
            DEADLINES.check(true, Duration::from_secs(65), at),
            DeadlineAction::GiveUp
        );
        assert_eq!(
            stop_timeout_error(Duration::from_secs(5)).code(),
            "cli.captureTimeout"
        );
    }

    #[test]
    fn default_total_timeout_covers_long_requests_with_a_60s_floor() {
        let secs = Duration::from_secs;
        // 100 ms at 1 MHz: the floor.
        assert_eq!(default_total_timeout(100_000, 1_000_000, None), secs(60));
        // 2 minutes: 120 s + 60 s + 10 s.
        assert_eq!(
            default_total_timeout(120_000_000, 1_000_000, None),
            secs(190)
        );
        // An armed trigger adds its timeout.
        assert_eq!(
            default_total_timeout(120_000_000, 1_000_000, Some(secs(10))),
            secs(200)
        );
        assert_eq!(default_total_timeout(u64::MAX, 0, None), secs(60));
        assert_eq!(default_total_timeout(u64::MAX, 1, None), Duration::MAX);
    }

    fn idle_instrument() -> Instrument {
        Instrument::new(hsync_driver::DeviceManager::new(Vec::new()))
    }

    #[test]
    fn statuses_queued_before_collect_are_read_before_any_timeout() {
        // capture_collect 20 s after arming: the first queued status is the old Waiting one,
        // but the trigger fired and the capture ended since.
        let (tx, rx) = crossbeam_channel::unbounded();
        tx.send(waiting()).expect("send");
        tx.send(LiveStatus {
            phase: LivePhase::Capturing,
            trigger_sample: Some(100),
            ..waiting()
        })
        .expect("send");
        tx.send(LiveStatus {
            phase: LivePhase::Ended,
            trigger_sample: Some(100),
            end: Some(EndKind::Completed),
            ..waiting()
        })
        .expect("send");
        let started = Instant::now()
            .checked_sub(Duration::from_secs(20))
            .expect("20 s ago");
        let run = drive_capture(
            &idle_instrument(),
            &rx,
            waiting(),
            CaptureLoop {
                started,
                trigger_timeout: Some(Duration::from_secs(10)),
                total_timeout: Duration::from_secs(60),
                exec: None,
                exec_grace: Duration::ZERO,
                cancelled: &|| false,
                watch: None,
            },
        )
        .expect("the capture ends");
        assert!(!run.trigger_timed_out);
        assert!(!run.total_timed_out);
        assert_eq!(run.latest.phase, LivePhase::Ended);
        assert_eq!(run.latest.trigger_sample, Some(100));
    }

    #[test]
    fn a_cancelled_capture_is_stopped_and_reported_as_cancelled() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let _ = tx.send(LiveStatus {
                phase: LivePhase::Ended,
                end: Some(EndKind::Stopped),
                ..waiting()
            });
        });
        let run = drive_capture(
            &idle_instrument(),
            &rx,
            waiting(),
            CaptureLoop {
                started: Instant::now(),
                trigger_timeout: Some(Duration::from_secs(10)),
                total_timeout: Duration::from_secs(60),
                exec: None,
                exec_grace: Duration::ZERO,
                cancelled: &|| true,
                watch: None,
            },
        )
        .expect("the stopped capture ends");
        ender.join().expect("sender thread");
        assert!(run.cancelled);
        assert!(!run.trigger_timed_out);
        assert_eq!(run.latest.end, Some(EndKind::Stopped));
    }

    #[test]
    fn the_watch_hook_stops_the_capture_and_says_so() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let ender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            let _ = tx.send(LiveStatus {
                phase: LivePhase::Ended,
                end: Some(EndKind::Stopped),
                ..waiting()
            });
        });
        let mut looks = 0;
        let mut watch = |_: &LiveStatus| {
            looks += 1;
            looks == 2
        };
        let run = drive_capture(
            &idle_instrument(),
            &rx,
            waiting(),
            CaptureLoop {
                started: Instant::now(),
                trigger_timeout: Some(Duration::from_secs(10)),
                total_timeout: Duration::from_secs(60),
                exec: None,
                exec_grace: Duration::ZERO,
                cancelled: &|| false,
                watch: Some(&mut watch),
            },
        )
        .expect("the stopped capture ends");
        ender.join().expect("sender thread");
        assert!(run.watch_stopped);
        assert!(!run.cancelled && !run.total_timed_out && !run.trigger_timed_out);
        // Once the capture has been stopped the hook is not asked again.
        assert_eq!(looks, 2);
    }

    #[test]
    fn a_status_channel_closed_before_the_end_reports_a_lost_device() {
        let (tx, rx) = crossbeam_channel::unbounded::<LiveStatus>();
        drop(tx);
        let started = Instant::now();
        let run = drive_capture(
            &idle_instrument(),
            &rx,
            waiting(),
            CaptureLoop {
                started,
                trigger_timeout: Some(Duration::from_secs(10)),
                total_timeout: Duration::from_secs(60),
                exec: None,
                exec_grace: Duration::ZERO,
                cancelled: &|| false,
                watch: None,
            },
        )
        .expect("returns at once");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(run.latest.phase, LivePhase::Ended);
        assert_eq!(run.latest.end, Some(EndKind::Failed));
        assert_eq!(
            run.latest.error.as_ref().map(|e| e.code.as_str()),
            Some("error.device.lost")
        );
    }

    #[test]
    fn output_paths_are_checked_before_capturing() {
        assert!(check_output_path(Path::new("run.hsync")).is_ok());
        assert!(check_output_path(Path::new("run")).is_ok());
        assert!(check_output_path(&std::env::temp_dir().join("run.vcd")).is_ok());
        assert_eq!(
            check_output_path(Path::new("run.txt"))
                .expect_err("unknown extension")
                .code(),
            "cli.usage"
        );
        assert_eq!(
            check_output_path(Path::new("/nonexistent-hsync-dir/run.hsync"))
                .expect_err("missing folder")
                .code(),
            "cli.outputDirMissing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exec_reads_an_empty_stdin() {
        let result = spawn_exec("cat; echo end".into())
            .finish(false, Duration::from_secs(10))
            .expect("exec result");
        assert!(result.success, "{result:?}");
        assert_eq!(result.stdout.trim(), "end");
    }

    #[cfg(unix)]
    #[test]
    fn exec_with_a_background_child_holding_its_pipes_still_finishes() {
        let started = Instant::now();
        let handle = spawn_exec("sleep 20 & echo started".into());
        let result = handle
            .finish(false, Duration::from_secs(10))
            .expect("exec result");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert!(result.success, "{result:?}");
        assert_eq!(result.stdout.trim(), "started");
    }

    #[cfg(unix)]
    #[test]
    fn exec_runs_to_completion_within_the_grace_and_is_killed_after_it() {
        let done = spawn_exec("sleep 3; echo done".into())
            .finish(false, Duration::from_secs(10))
            .expect("exec result");
        assert!(done.success, "{done:?}");
        assert_eq!(done.stdout.trim(), "done");

        let started = Instant::now();
        let killed = spawn_exec("sleep 20".into())
            .finish(false, Duration::from_millis(200))
            .expect("exec result");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(!killed.success);
        assert!(killed.stderr.contains("--exec-grace"), "{killed:?}");
    }
}
