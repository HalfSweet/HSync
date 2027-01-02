//! Stateful MCP session: persistent open analyzer, multi-capture in-memory registry,
//! hot-loaded custom DSL IR modules, and two-phase Arm-then-Act capture coordination.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use hsync_capture::ProfileOptions;
use hsync_core::{ChannelIndex, SampleIndex};
use hsync_driver::OptionKey;
use hsync_session::{
    CaptureRequest, DeviceState, EndKind, EventFilter, EventRole, EventSink, ExportKind,
    ExportRequest, Instrument, LivePhase, LiveStatus, SessionError, SessionEvent, Workspace,
};
use hsync_uiharu::Needle;
use serde_json::{Value, json};

use crate::commands::assert::{AssertionSpec, evaluate_assertions};
use crate::commands::capture::{
    CaptureLoop, CaptureRun, DEFAULT_EXEC_GRACE, DEFAULT_MAX_MEMORY, DEFAULT_TRIGGER_TIMEOUT,
    DeviceConfigInput, check_output_path, configure_device, current_choice_option,
    current_integer_option, default_total_timeout, drive_capture, estimate_memory_bytes,
    live_preset, save_or_export_capture, take_fallback_snapshot,
};
use crate::commands::catalog::{filter_catalog, inspect_protocol};
use crate::commands::decode::{
    check_decoder_errors, collect_summaries, parse_role, parse_where_expr, timed_row,
};
use crate::commands::devices::resolve_device_id;
use crate::commands::diff::compute_diff;
use crate::commands::doctor;
use crate::commands::inspect;
use crate::commands::measure::parse_delta_spec;
use crate::commands::search::parse_pattern;
use crate::commands::wave::render_bins;
use crate::error::CliError;
use crate::mcp::CancelledRequests;
use crate::open::{channel_name_map, open_capture_file};
use crate::pipeline::parse_decoder_spec;
use crate::resources::Resources;
use crate::stop_on::{ProtocolStopHit, ProtocolStopMatcher, ProtocolStopSpec, ProtocolWatch};
use crate::transcript::{Measured, build_transcript};
use crate::units::{
    Timestamp, format_bytes, parse_bytes, parse_channel_list, parse_duration, parse_position,
    parse_span_samples, parse_span_samples_floor, parse_trigger_spec, resolve_channel,
};

const DEFAULT_LIMIT: usize = 50;
const TRANSCRIPT_FETCH_CAP: u32 = 10_000;

struct StoredCapture {
    workspace: Workspace,
    capture_id: u64,
    source_label: String,
}

struct PreparedCapture {
    state: DeviceState,
    channel_names: BTreeMap<ChannelIndex, String>,
    request: CaptureRequest,
    has_trigger: bool,
    samplerate: u64,
    sample_limit: u64,
    estimated_memory: u64,
}

/// A capture that has been started on the instrument and not yet collected.
struct RunningCapture {
    workspace: Workspace,
    capture_id: u64,
    device_state: DeviceState,
    channel_names: BTreeMap<ChannelIndex, String>,
    has_trigger: bool,
    rx: Receiver<LiveStatus>,
    latest: LiveStatus,
}

/// How `capture` and `capture_collect` wait for a [`RunningCapture`] and what they do with it.
struct CollectPlan<'a> {
    started: Instant,
    trigger_timeout: Duration,
    total_timeout: Duration,
    exec: Option<String>,
    exec_grace: Duration,
    fallback_instant: bool,
    out_path: Option<&'a str>,
    decoders: Vec<hsync_session::DecoderEntry>,
    /// The decoders were attached when the capture started and ran live.
    live_decoders: bool,
    /// Stop the capture once its live decoders see this (a protocol stop).
    stop: Option<ProtocolStopMatcher>,
    inspect: bool,
}

struct ArmedJob {
    job_id: String,
    request_id: Option<Value>,
    running: RunningCapture,
    samplerate: u64,
    sample_limit: u64,
}

/// Long-lived state of one MCP stdio session.
pub struct McpSession {
    resources: Resources,
    instrument: Instrument,
    captures: BTreeMap<String, StoredCapture>,
    active_capture: Option<String>,
    next_capture_seq: u64,
    next_job_seq: u64,
    armed: Option<ArmedJob>,
    current_request_id: Option<Value>,
    cancelled: CancelledRequests,
    loaded_modules: Vec<KeptModule>,
}

/// A decoder module `module_load` loaded, kept as text so that new workspaces load it even
/// after its file has changed or gone.
struct KeptModule {
    name: String,
    path: String,
    json: String,
}

impl McpSession {
    pub fn new(resources: Resources, cancelled: CancelledRequests) -> Self {
        let instrument = Instrument::new(resources.device_manager());
        Self {
            resources,
            instrument,
            captures: BTreeMap::new(),
            active_capture: None,
            next_capture_seq: 1,
            next_job_seq: 1,
            armed: None,
            current_request_id: None,
            cancelled,
            loaded_modules: Vec::new(),
        }
    }

    pub fn set_current_request_id(&mut self, id: Option<Value>) {
        self.current_request_id = id;
    }

    /// Handles the client's `notifications/cancelled` for `request_id` once the message loop
    /// reaches it: the request it names has finished by then (a running capture saw the
    /// cancellation earlier, see [`CancelledRequests`]), so only an armed capture started by
    /// that request is left to stop.
    pub fn request_cancelled(&mut self, request_id: &Value) {
        if self
            .armed
            .as_ref()
            .is_some_and(|job| job.request_id.as_ref() == Some(request_id))
        {
            self.instrument.stop();
        }
        self.cancelled.forget(request_id);
    }

    /// Whether the client cancelled request `id`.
    pub fn is_cancelled(&self, id: &Value) -> bool {
        self.cancelled.contains(id)
    }

    /// A check that tells whether the client has cancelled the request being handled.
    fn cancel_check(&self) -> impl Fn() -> bool + use<> {
        let cancelled = self.cancelled.clone();
        let request = self.current_request_id.clone();
        move || request.as_ref().is_some_and(|id| cancelled.contains(id))
    }

    /// Dispatches one MCP `tools/call` invocation.
    pub fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, CliError> {
        // A mistyped or misspelled argument must fail, not fall back to a default.
        super::schema::check_arguments(name, args)?;
        match name {
            "doctor" => self.tool_doctor(),
            "devices_list" => self.tool_devices_list(),
            "device_open" => self.tool_device_open(args),
            "device_info" => self.tool_device_info(args),
            "device_close" => self.tool_device_close(),
            "catalog_list" => self.tool_catalog_list(args),
            "catalog_show" => self.tool_catalog_show(args),
            "module_load" => self.tool_module_load(args),
            "capture" => self.tool_capture(args),
            "capture_arm" => self.tool_capture_arm(args),
            "capture_collect" => self.tool_capture_collect(args),
            "capture_stop" => self.tool_capture_stop(),
            "capture_open" => self.tool_capture_open(args),
            "capture_list" => self.tool_capture_list(),
            "capture_close" => self.tool_capture_close(args),
            "capture_save" => self.tool_capture_save(args),
            "capture_inspect" => self.tool_capture_inspect(args),
            "decode_set" => self.tool_decode_set(args),
            "decode_summary" => self.tool_decode_summary(args),
            "decode_query" => self.tool_decode_query(args),
            "capture_transitions" => self.tool_capture_transitions(args),
            "capture_wave" => self.tool_capture_wave(args),
            "capture_measure" => self.tool_capture_measure(args),
            "capture_search" => self.tool_capture_search(args),
            "capture_diff" => self.tool_capture_diff(args),
            "capture_assert" => self.tool_capture_assert(args),
            other => Err(CliError::usage(format!("unknown MCP tool '{other}'"))),
        }
    }

    fn new_workspace(&self) -> Result<Workspace, CliError> {
        let mut ws = Workspace::new();
        for module in &self.loaded_modules {
            ws.load_module_json(&module.path, &module.json)?;
        }
        Ok(ws)
    }

    fn register_capture(
        &mut self,
        workspace: Workspace,
        capture_id: u64,
        source_label: String,
    ) -> String {
        let handle = format!("cap-{}", self.next_capture_seq);
        self.next_capture_seq += 1;
        self.captures.insert(
            handle.clone(),
            StoredCapture {
                workspace,
                capture_id,
                source_label,
            },
        );
        self.active_capture = Some(handle.clone());
        handle
    }

    /// Saves the capture just kept under `handle` to `out_path`, if given. A failure names
    /// the captureId the capture is still held under, so the agent can save it elsewhere.
    fn save_kept_capture(&mut self, handle: &str, out_path: Option<&str>) -> Result<(), CliError> {
        let Some(path) = out_path else {
            return Ok(());
        };
        let stored = self
            .captures
            .get_mut(handle)
            .expect("capture just registered");
        match save_or_export_capture(&mut stored.workspace, stored.capture_id, Path::new(path), false)
        {
            Ok(()) => {
                stored.source_label = path.to_owned();
                Ok(())
            }
            Err(err) => Err(err.with_param("captureId", handle).with_hint(format!(
                "The capture is still held in memory as {handle}; save it with capture_save and another outPath."
            ))),
        }
    }

    /// The estimated memory of every capture held in the session.
    fn held_memory(&self) -> u64 {
        self.captures
            .values()
            .filter_map(|stored| stored.workspace.summary())
            .map(|summary| {
                estimate_memory_bytes(
                    summary.info.sample_count,
                    summary.channels.len(),
                    summary.analog.len(),
                )
            })
            .fold(0, u64::saturating_add)
    }

    fn resolve_capture_key(&self, args: &Value) -> Result<String, CliError> {
        if let Some(id) = str_arg(args, "captureId") {
            if self.captures.contains_key(id) {
                return Ok(id.to_owned());
            }
            return Err(CliError::config(
                "cli.unknownCapture",
                format!("no in-memory capture with captureId '{id}'"),
                Some(
                    "Call capture_list to inspect open captures, or capture_open / capture first."
                        .into(),
                ),
            ));
        }
        self.active_capture.clone().ok_or_else(|| {
            CliError::config(
                "error.session.noCapture",
                "no active capture in session",
                Some("Call capture_open or capture first.".into()),
            )
        })
    }

    fn get_capture(&self, args: &Value) -> Result<(String, &StoredCapture), CliError> {
        let key = self.resolve_capture_key(args)?;
        let stored = self.captures.get(&key).expect("verified key");
        Ok((key, stored))
    }

    fn get_capture_mut(&mut self, args: &Value) -> Result<(String, &mut StoredCapture), CliError> {
        let key = self.resolve_capture_key(args)?;
        let stored = self.captures.get_mut(&key).expect("verified key");
        Ok((key, stored))
    }

    /// Opens the device `args` name, or keeps the open one. With `rescan` (device_open,
    /// device_info) a scan first notices an open analyzer that was unplugged or plugged back
    /// in, so that it is opened again instead of reusing its dead handle.
    fn ensure_device_open(&mut self, args: &Value, rescan: bool) -> Result<DeviceState, CliError> {
        let demo = bool_arg(args, "demo").unwrap_or(false);
        let requested = str_arg(args, "device");
        if rescan {
            self.instrument.scan();
            self.instrument.drop_if_gone();
        }
        if requested.is_none()
            && !demo
            && let Some(state) = self.instrument.state()
        {
            return Ok(state);
        }
        let target_id = resolve_device_id(&mut self.instrument, requested, demo)?;
        // The scan above may show the open analyzer unplugged or plugged back in: then its
        // handle is dead and the device must be opened again.
        self.instrument.drop_if_gone();
        if self.instrument.open_id() == Some(target_id.as_str())
            && let Some(state) = self.instrument.state()
        {
            return Ok(state);
        }
        self.instrument.open(&target_id).map_err(Into::into)
    }

    fn tool_doctor(&self) -> Result<Value, CliError> {
        let report = doctor::build_report(&self.resources);
        to_value(&report)
    }

    fn tool_devices_list(&mut self) -> Result<Value, CliError> {
        let devices = self.instrument.scan();
        self.instrument.drop_if_gone();
        Ok(json!({
            "openDevice": self.instrument.open_id(),
            "devices": devices,
        }))
    }

    fn tool_device_open(&mut self, args: &Value) -> Result<Value, CliError> {
        let state = self.ensure_device_open(args, true)?;
        to_value(&state)
    }

    fn tool_device_info(&mut self, args: &Value) -> Result<Value, CliError> {
        let state = self.ensure_device_open(args, true)?;
        to_value(&state)
    }

    fn tool_device_close(&mut self) -> Result<Value, CliError> {
        let closed = self.instrument.open_id().map(str::to_owned);
        self.instrument.close()?;
        Ok(json!({ "closed": closed }))
    }

    fn tool_catalog_list(&self, args: &Value) -> Result<Value, CliError> {
        let ws = self.new_workspace()?;
        let catalog = ws.catalog();
        let items = filter_catalog(
            &catalog,
            str_arg(args, "category"),
            str_arg(args, "search"),
            str_arg(args, "input"),
        );
        Ok(json!({
            "count": items.len(),
            "decoders": items,
        }))
    }

    fn tool_catalog_show(&self, args: &Value) -> Result<Value, CliError> {
        let protocol = require_str(args, "protocol")?;
        let ws = self.new_workspace()?;
        let out = inspect_protocol(&ws.catalog(), protocol)?;
        to_value(&out)
    }

    fn tool_module_load(&mut self, args: &Value) -> Result<Value, CliError> {
        let path = require_str(args, "path")?;
        let json = std::fs::read_to_string(path).map_err(|err| SessionError::Module {
            path: path.to_owned(),
            detail: err.to_string(),
        })?;
        // Validate against a fresh workspace before touching the session.
        let info = self.new_workspace()?.load_module_json(path, &json)?;
        self.loaded_modules
            .retain(|module| module.name != info.name);
        self.loaded_modules.push(KeptModule {
            name: info.name.clone(),
            path: path.to_owned(),
            json: json.clone(),
        });
        // Load it into every capture held, and into the armed one, so their catalogs see it.
        let mut failed = Vec::new();
        for (handle, stored) in &mut self.captures {
            if let Err(err) = stored.workspace.load_module_json(path, &json) {
                failed.push(json!({ "captureId": handle, "error": CliError::from(err) }));
            }
        }
        if let Some(job) = &mut self.armed
            && let Err(err) = job.running.workspace.load_module_json(path, &json)
        {
            failed.push(json!({ "jobId": job.job_id, "error": CliError::from(err) }));
        }
        let mut value = to_value(&info)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("failed".into(), Value::Array(failed));
        }
        Ok(value)
    }

    fn prepare_capture(&mut self, args: &Value) -> Result<PreparedCapture, CliError> {
        if self.armed.is_some() {
            return Err(CliError::runtime(
                "error.session.busy",
                "an armed capture is already active; call capture_collect or capture_stop first",
                true,
                None,
            ));
        }
        if str_arg(args, "duration").is_some() && str_arg(args, "samples").is_some() {
            return Err(CliError::usage(
                "specify either 'duration' or 'samples', not both",
            ));
        }

        let channel_names = parse_names_object(args.get("names"))?;
        let max_memory = match str_arg(args, "maxMemory") {
            Some(raw) => parse_bytes(raw)?,
            None => DEFAULT_MAX_MEMORY,
        };
        // Range-check before narrowing: `300 as u8` would wrap to 44.
        let trigger_pos = u8::try_from(u64_arg(args, "triggerPos").unwrap_or(10))
            .ok()
            .filter(|&pos| pos <= 90)
            .ok_or_else(|| CliError::usage("'triggerPos' must be between 0 and 90"))?;

        let state = self.ensure_device_open(args, false)?;
        let options = parse_options_object(args.get("options"))?;
        let config = DeviceConfigInput {
            mode: str_arg(args, "mode").map(str::to_owned),
            analog: str_arg(args, "analog").map(str::to_owned),
            channels: str_arg(args, "channels").map(str::to_owned),
            rate: str_arg(args, "rate").map(str::to_owned),
            samples: str_arg(args, "samples").map(str::to_owned),
            duration: str_arg(args, "duration").map(str::to_owned),
            threshold: str_arg(args, "threshold").map(str::to_owned),
            options,
        };
        let state = configure_device(&mut self.instrument, state, &config, &channel_names)?;

        let samplerate = current_integer_option(&state, OptionKey::Samplerate).unwrap_or(0);
        let sample_limit = current_integer_option(&state, OptionKey::SampleLimit).unwrap_or(0);
        let active_analog = state.analog_inputs.iter().filter(|a| a.enabled).count();
        let estimated_memory =
            estimate_memory_bytes(sample_limit, state.enabled_channels.len(), active_analog);
        // The guardrail covers the whole session: captures held stay in memory until closed.
        let held = self.held_memory();
        if estimated_memory.saturating_add(held) > max_memory {
            let message = if held == 0 {
                format!(
                    "estimated capture memory ({}) exceeds maxMemory ({})",
                    format_bytes(estimated_memory),
                    format_bytes(max_memory)
                )
            } else {
                format!(
                    "estimated capture memory ({}) plus the {} capture(s) held in this session ({}) exceeds maxMemory ({})",
                    format_bytes(estimated_memory),
                    self.captures.len(),
                    format_bytes(held),
                    format_bytes(max_memory)
                )
            };
            let hint = if held == 0 {
                "Lower rate, shorten duration/samples, enable fewer channels, or raise maxMemory."
            } else {
                "Call capture_close on captures you no longer need (capture_list shows them), lower rate, shorten duration/samples, enable fewer channels, or raise maxMemory."
            };
            return Err(
                CliError::config("cli.memoryLimit", message, Some(hint.into()))
                    .with_param("heldBytes", held),
            );
        }

        let triggers = match str_arg(args, "trigger") {
            Some(raw) => parse_trigger_spec(raw, &channel_names)?,
            None => Vec::new(),
        };
        let instant = bool_arg(args, "instant").unwrap_or(false) || triggers.is_empty();
        let has_trigger = !instant;
        let request = CaptureRequest {
            triggers,
            trigger_position: trigger_pos.min(state.trigger.max_position),
            instant,
            advanced: None,
            looping: false,
            hold: false,
            keep_stopped: false,
            preset: None,
        };
        Ok(PreparedCapture {
            state,
            channel_names,
            request,
            has_trigger,
            samplerate,
            sample_limit,
            estimated_memory,
        })
    }

    fn tool_capture(&mut self, args: &Value) -> Result<Value, CliError> {
        if let Some(path) = str_arg(args, "outPath") {
            check_output_path(Path::new(path))?;
        }
        let PreparedCapture {
            state,
            channel_names,
            mut request,
            has_trigger,
            samplerate,
            sample_limit,
            estimated_memory,
        } = self.prepare_capture(args)?;
        let max_memory = match str_arg(args, "maxMemory") {
            Some(raw) => parse_bytes(raw)?,
            None => DEFAULT_MAX_MEMORY,
        };
        let post_trigger = str_arg(args, "postTrigger")
            .map(parse_duration)
            .transpose()?;
        let stop_matcher = ProtocolStopMatcher::compile(ProtocolStopSpec {
            on_error: bool_arg(args, "stopOnError").unwrap_or(false),
            query: str_arg(args, "stopOnEvent").map(str::to_owned),
            where_exprs: opt_str_array(args, "stopWhere")?,
            after_events: u64_arg(args, "stopAfterEvents"),
            stream: str_arg(args, "stopStream").map(str::to_owned),
            post_trigger,
        })?;
        let decoder_specs = opt_str_array(args, "decoders")?;
        let mut ws = self.new_workspace()?;
        let decoder_entries = parse_decoder_list(&ws, &decoder_specs, &channel_names)?;
        let demo_has_preset_decoders = state.info.driver == hsync_demo::DRIVER_NAME
            && current_choice_option(&state, OptionKey::Pattern).as_deref() == Some("protocol");
        if stop_matcher.is_some() && decoder_entries.is_empty() && !demo_has_preset_decoders {
            return Err(CliError::config(
                "cli.stopRequiresDecoder",
                "protocol stop conditions (stopOnError / stopOnEvent / stopAfterEvents) require at least one decoder in 'decoders'",
                Some("Pass decoders: [\"i2c(scl=0,sda=1)\"] alongside stopOnEvent.".into()),
            ));
        }

        if bool_arg(args, "dryRun").unwrap_or(false) {
            let active_analog: Vec<ChannelIndex> = state
                .analog_inputs
                .iter()
                .filter(|a| a.enabled)
                .map(|a| a.index)
                .collect();
            return Ok(json!({
                "dryRun": true,
                "device": state.info.id,
                "driver": state.info.driver,
                "model": state.info.model,
                "mode": current_choice_option(&state, OptionKey::OperationMode),
                "samplerate": samplerate,
                "sampleLimit": sample_limit,
                "durationNs": (samplerate > 0).then_some(sample_limit as f64 * 1e9 / samplerate as f64),
                "enabledChannels": state.enabled_channels,
                "analogChannels": active_analog,
                "hardwareDepth": state.hardware_depth,
                "estimatedMemoryBytes": estimated_memory,
                "heldMemoryBytes": self.held_memory(),
                "maxMemoryBytes": max_memory,
                "triggered": has_trigger,
            }));
        }

        let trigger_timeout = match str_arg(args, "triggerTimeout") {
            Some(raw) => parse_duration(raw)?,
            None => DEFAULT_TRIGGER_TIMEOUT,
        };
        let total_timeout = match str_arg(args, "timeout") {
            Some(raw) => parse_duration(raw)?,
            None => default_total_timeout(
                sample_limit,
                samplerate,
                has_trigger.then_some(trigger_timeout),
            ),
        };
        let exec_grace = match str_arg(args, "execGrace") {
            Some(raw) => parse_duration(raw)?,
            None => DEFAULT_EXEC_GRACE,
        };
        let exec_cmd = str_arg(args, "exec").map(str::to_owned);
        let fallback_instant = bool_arg(args, "fallbackInstant").unwrap_or(false);
        let out_path = str_arg(args, "outPath");
        let do_inspect = bool_arg(args, "inspect").unwrap_or(false);

        // Decoders attached when the capture starts run live, so a protocol stop can see them.
        let live_decoders = !decoder_entries.is_empty();
        if live_decoders {
            let values: Vec<Value> = decoder_entries
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
            request.preset = Some(live_preset(
                &self.instrument,
                &channel_names,
                Value::Array(values),
            ));
        }
        request.looping = stop_matcher.is_some() && state.can_loop;

        let (tx, rx) = crossbeam_channel::unbounded::<LiveStatus>();
        let sink: EventSink = Arc::new(move |event| {
            if let SessionEvent::Live(status) = event {
                let _ = tx.send(status);
            }
        });
        let started = Instant::now();
        let summary = self.instrument.start(&mut ws, request, sink)?;
        let cap_id = summary.id;

        let latest = initial_status(cap_id, has_trigger, sample_limit);
        self.finish_capture_loop(
            RunningCapture {
                workspace: ws,
                capture_id: cap_id,
                device_state: state,
                channel_names,
                has_trigger,
                rx,
                latest,
            },
            CollectPlan {
                started,
                trigger_timeout,
                total_timeout,
                exec: exec_cmd,
                exec_grace,
                fallback_instant,
                out_path,
                decoders: decoder_entries,
                live_decoders,
                stop: stop_matcher,
                inspect: do_inspect,
            },
        )
    }

    fn tool_capture_arm(&mut self, args: &Value) -> Result<Value, CliError> {
        if let Some(existing) = &self.armed {
            return Err(CliError::config(
                "cli.alreadyArmed",
                format!("an armed capture ({}) is already pending", existing.job_id),
                Some("Call capture_collect or capture_stop before arming another capture.".into()),
            ));
        }
        let PreparedCapture {
            state,
            channel_names,
            request,
            has_trigger,
            samplerate,
            sample_limit,
            ..
        } = self.prepare_capture(args)?;
        let mut ws = self.new_workspace()?;
        let (tx, rx) = crossbeam_channel::unbounded::<LiveStatus>();
        let sink: EventSink = Arc::new(move |event| {
            if let SessionEvent::Live(status) = event {
                let _ = tx.send(status);
            }
        });
        let summary = self.instrument.start(&mut ws, request, sink)?;
        let cap_id = summary.id;

        // Wait briefly until hardware confirms Waiting/Capturing/Ended status.
        let mut latest = initial_status(cap_id, has_trigger, sample_limit);
        if let Ok(status) = rx.recv_timeout(Duration::from_millis(200)) {
            latest = status;
        }
        let job_id = format!("job-{}", self.next_job_seq);
        self.next_job_seq += 1;
        let phase = latest.phase;
        let device = state.info.id.clone();
        let model = state.info.model.clone();
        self.armed = Some(ArmedJob {
            job_id: job_id.clone(),
            request_id: self.current_request_id.clone(),
            running: RunningCapture {
                workspace: ws,
                capture_id: cap_id,
                device_state: state,
                channel_names,
                has_trigger,
                rx,
                latest,
            },
            samplerate,
            sample_limit,
        });
        Ok(json!({
            "jobId": job_id,
            "phase": phase,
            "device": device,
            "model": model,
            "samplerate": samplerate,
            "sampleLimit": sample_limit,
            "armed": true,
        }))
    }

    fn tool_capture_collect(&mut self, args: &Value) -> Result<Value, CliError> {
        // The waits count from this call: the agent may have stimulated the DUT for a long
        // while since capture_arm.
        let started = Instant::now();
        // Validate every argument BEFORE removing `self.armed` so invalid parameters
        // never orphan a running acquisition and lock the session in `error.session.busy`.
        let trigger_timeout = match str_arg(args, "triggerTimeout") {
            Some(raw) => parse_duration(raw)?,
            None => DEFAULT_TRIGGER_TIMEOUT,
        };
        let explicit_total = str_arg(args, "timeout").map(parse_duration).transpose()?;
        let fallback_instant = bool_arg(args, "fallbackInstant").unwrap_or(false);
        let out_path = str_arg(args, "outPath");
        if let Some(path) = out_path {
            check_output_path(Path::new(path))?;
        }
        let do_inspect = bool_arg(args, "inspect").unwrap_or(false);
        let decoder_specs = opt_str_array(args, "decoders")?;
        let (decoder_entries, total_timeout) = {
            let job_ref = self.armed.as_ref().ok_or_else(|| {
                CliError::config(
                    "cli.noArmedCapture",
                    "no armed capture is waiting; call capture_arm first",
                    None,
                )
            })?;
            let entries = parse_decoder_list(
                &job_ref.running.workspace,
                &decoder_specs,
                &job_ref.running.channel_names,
            )?;
            let total = explicit_total.unwrap_or_else(|| {
                default_total_timeout(
                    job_ref.sample_limit,
                    job_ref.samplerate,
                    job_ref.running.has_trigger.then_some(trigger_timeout),
                )
            });
            (entries, total)
        };
        let job = self.armed.take().expect("verified armed job");

        let mut response = self.finish_capture_loop(
            job.running,
            CollectPlan {
                started,
                trigger_timeout,
                total_timeout,
                exec: None,
                exec_grace: Duration::ZERO,
                fallback_instant,
                out_path,
                decoders: decoder_entries,
                live_decoders: false,
                stop: None,
                inspect: do_inspect,
            },
        )?;
        if let Some(obj) = response.as_object_mut() {
            obj.insert("jobId".into(), json!(job.job_id));
        }
        Ok(response)
    }

    fn tool_capture_stop(&mut self) -> Result<Value, CliError> {
        let armed = self.armed.take();
        let was_capturing = armed.is_some() || self.instrument.is_capturing();
        let had = armed.as_ref().map(|j| j.job_id.clone());
        self.instrument.stop();
        // Wait briefly for acquisition shutdown so an immediate capture_arm/device_close does not race.
        let deadline = Instant::now() + Duration::from_secs(1);
        if let Some(job) = armed {
            if job.running.latest.phase != LivePhase::Ended {
                while Instant::now() < deadline {
                    match job.running.rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(status) if status.phase == LivePhase::Ended => break,
                        Ok(_) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
        } else {
            while self.instrument.is_capturing() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        Ok(json!({
            "stopped": was_capturing,
            "jobId": had,
        }))
    }

    /// Waits for `running` to end as `plan` says, then keeps it in memory under a new
    /// captureId (after decoding, inspecting and saving it as asked).
    fn finish_capture_loop(
        &mut self,
        running: RunningCapture,
        plan: CollectPlan<'_>,
    ) -> Result<Value, CliError> {
        let RunningCapture {
            workspace: mut ws,
            capture_id: cap_id,
            device_state: state,
            channel_names,
            has_trigger,
            rx,
            latest,
        } = running;
        let cancelled = self.cancel_check();
        let live_decoding = ws.decoding(cap_id)?;
        let samplerate = current_integer_option(&state, OptionKey::Samplerate).unwrap_or(0);
        let mut watch = plan
            .stop
            .map(|matcher| ProtocolWatch::new(matcher, Arc::clone(&live_decoding), samplerate));
        let watching = watch.is_some();
        let mut poll_watch = |status: &LiveStatus| watch.as_mut().is_some_and(|w| w.poll(status));
        let CaptureRun {
            latest,
            trigger_timed_out,
            total_timed_out,
            cancelled: was_cancelled,
            watch_stopped,
            exec: exec_result,
        } = drive_capture(
            &self.instrument,
            &rx,
            latest,
            CaptureLoop {
                started: plan.started,
                trigger_timeout: has_trigger.then_some(plan.trigger_timeout),
                total_timeout: plan.total_timeout,
                exec: plan.exec,
                exec_grace: plan.exec_grace,
                cancelled: &cancelled,
                watch: if watching {
                    Some(&mut poll_watch)
                } else {
                    None
                },
            },
        )?;
        if was_cancelled {
            return Err(cancelled_error());
        }
        if !live_decoding.wait_unless(&cancelled) {
            return Err(cancelled_error());
        }
        let out_path = plan.out_path;

        if trigger_timed_out {
            let timeout_ms = plan.trigger_timeout.as_millis() as u64;
            if plan.fallback_instant {
                let fallback = take_fallback_snapshot(
                    &mut self.instrument,
                    &mut ws,
                    &state,
                    None,
                    &channel_names,
                )?;
                let snap_id = ws.summary().map(|s| s.id).unwrap_or(cap_id);
                let handle =
                    self.register_capture(ws, snap_id, format!("fallback:{}", state.info.model));
                self.save_kept_capture(&handle, out_path)?;
                return Ok(json!({
                    "captureId": handle,
                    "device": state.info.id,
                    "triggered": false,
                    "endReason": "triggerTimeout",
                    "timeoutMs": timeout_ms,
                    "outputFile": out_path,
                    "exec": exec_result,
                    "fallbackSnapshot": fallback,
                }));
            }
            return Err(CliError::trigger_timeout(
                timeout_ms,
                Some("Retry with fallbackInstant=true to inspect idle pin levels, or check wiring/trigger polarity.".into()),
            ));
        }

        // A device failure is the error to report, before any protocol stop it kept from
        // matching.
        if let Some(ui_err) = &latest.error {
            return Err(CliError::from_ui_error(ui_err));
        }
        let mut protocol_hit: Option<ProtocolStopHit> = None;
        if let Some(watch) = watch {
            let (final_rate, final_trig) = ws
                .summary()
                .map(|s| (s.info.samplerate, s.info.trigger_sample))
                .unwrap_or((samplerate, latest.trigger_sample));
            protocol_hit = Some(watch.judge(&latest, final_rate, final_trig, || {
                let (elapsed_ms, hint) = if total_timed_out {
                    (
                        plan.total_timeout.as_millis() as u64,
                        "No decoded event matched the protocol stop condition before timeout; check channel mapping, decoder config, or raise timeout.",
                    )
                } else {
                    (
                        plan.started.elapsed().as_millis() as u64,
                        "Finite capture ended before any decoded event matched the protocol stop condition; switch to mode='stream', widen duration/samples, or check decoder config.",
                    )
                };
                CliError::trigger_timeout(elapsed_ms, Some(hint.into()))
            })?);
        }
        if total_timed_out && latest.samples == 0 {
            return Err(CliError::runtime(
                "cli.captureTimeout",
                format!(
                    "capture exceeded timeout ({} ms) with no samples",
                    plan.total_timeout.as_millis()
                ),
                true,
                Some("Increase timeout or shorten duration/samples.".into()),
            ));
        }

        for (&ch, name) in &channel_names {
            let _ = ws.rename_channel(cap_id, ch, name);
        }

        let mut decoder_reports = Vec::new();
        if plan.live_decoders || protocol_hit.is_some() {
            let cap_summary = ws.summary().ok_or_else(|| {
                CliError::runtime("error.session.noCapture", "capture missing", false, None)
            })?;
            decoder_reports = collect_summaries(&live_decoding, &cap_summary, 10);
        } else if !plan.decoders.is_empty() {
            let values: Vec<Value> = plan
                .decoders
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
            ws.set_decoders(cap_id, Value::Array(values))?;
            let decoding = ws.decoding(cap_id)?;
            if !decoding.wait_unless(&cancelled) {
                return Err(cancelled_error());
            }
            let cap_summary = ws.summary().ok_or_else(|| {
                CliError::runtime("error.session.noCapture", "capture missing", false, None)
            })?;
            decoder_reports = collect_summaries(&decoding, &cap_summary, 10);
        }

        let final_summary = ws.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let inspect_report = if plan.inspect {
            let cap = ws.capture(cap_id)?;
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

        let rate = final_summary.info.samplerate;
        let trig = final_summary.info.trigger_sample;
        // Keep the capture before saving it, so a failed save does not lose it.
        let handle = self.register_capture(ws, cap_id, format!("device:{}", state.info.model));
        self.save_kept_capture(&handle, out_path)?;
        let output_file = out_path.map(str::to_owned);

        Ok(json!({
            "captureId": handle,
            "device": state.info.id,
            "driver": state.info.driver,
            "model": state.info.model,
            "triggered": (!has_trigger || latest.trigger_sample.is_some())
                && (!watching || protocol_hit.is_some()),
            "endReason": end_reason,
            "overflow": latest.overflow,
            "samplerate": rate,
            "sampleCount": final_summary.info.sample_count,
            "durationNs": (rate > 0).then_some(final_summary.info.sample_count as f64 * 1e9 / rate as f64),
            "trigger": trig.map(|s| Timestamp::of(s, rate, trig)),
            "channels": final_summary.channels,
            "analog": final_summary.analog,
            "outputFile": output_file,
            "exec": exec_result,
            "protocolTrigger": protocol_hit,
            "inspect": inspect_report,
            "decoders": decoder_reports,
        }))
    }

    fn tool_capture_open(&mut self, args: &Value) -> Result<Value, CliError> {
        let path_str = require_str(args, "path")?;
        let mut ws = self.new_workspace()?;
        let summary = open_capture_file(&mut ws, Path::new(path_str))?;
        let decoding = ws.decoding(summary.id)?;
        decoding.wait();
        let rate = summary.info.samplerate;
        let trig = summary.info.trigger_sample;
        let decoders = collect_summaries(&decoding, &summary, 5);
        let handle = self.register_capture(ws, summary.id, path_str.to_owned());
        Ok(json!({
            "captureId": handle,
            "path": path_str,
            "samplerate": rate,
            "sampleCount": summary.info.sample_count,
            "durationNs": (rate > 0).then_some(summary.info.sample_count as f64 * 1e9 / rate as f64),
            "trigger": trig.map(|s| Timestamp::of(s, rate, trig)),
            "channels": summary.channels,
            "analog": summary.analog,
            "decoders": decoders,
        }))
    }

    fn tool_capture_list(&self) -> Result<Value, CliError> {
        let list: Vec<Value> = self
            .captures
            .iter()
            .map(|(handle, stored)| {
                let summary = stored.workspace.summary();
                json!({
                    "captureId": handle,
                    "active": self.active_capture.as_deref() == Some(handle.as_str()),
                    "source": stored.source_label,
                    "samplerate": summary.as_ref().map(|s| s.info.samplerate),
                    "sampleCount": summary.as_ref().map(|s| s.info.sample_count),
                    "channels": summary.as_ref().map(|s| s.channels.len()),
                })
            })
            .collect();
        Ok(json!({
            "activeCapture": self.active_capture,
            "captures": list,
        }))
    }

    fn tool_capture_close(&mut self, args: &Value) -> Result<Value, CliError> {
        let key = self.resolve_capture_key(args)?;
        self.captures.remove(&key);
        if self.active_capture.as_deref() == Some(key.as_str()) {
            self.active_capture = self
                .captures
                .keys()
                .max_by_key(|k| {
                    k.strip_prefix("cap-")
                        .and_then(|n| n.parse::<u64>().ok())
                        .unwrap_or(0)
                })
                .cloned();
        }
        Ok(json!({
            "closed": key,
            "activeCapture": self.active_capture,
        }))
    }

    fn tool_capture_save(&mut self, args: &Value) -> Result<Value, CliError> {
        let out_str = require_str(args, "outPath")?;
        let out_path = Path::new(out_str);
        let format_name = match str_arg(args, "format") {
            Some(f) => f.to_lowercase(),
            None => out_path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_lowercase)
                .unwrap_or_else(|| "hsync".into()),
        };
        let kind = match format_name.as_str() {
            "hsync" => ExportKind::Hsync,
            "dsl" => ExportKind::Dsl,
            "csv" => ExportKind::Csv,
            "vcd" => ExportKind::Vcd,
            "fst" => ExportKind::Fst,
            "sr" | "sigrok" => ExportKind::Sigrok,
            "bin" | "binary" => ExportKind::Binary,
            other => {
                return Err(CliError::usage(format!(
                    "unsupported format '{other}' (expected hsync, dsl, csv, vcd, fst, sr, or bin)"
                )));
            }
        };

        let (handle, stored) = self.get_capture_mut(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let names = channel_name_map(&summary);
        let rate = summary.info.samplerate;
        let len = summary.info.sample_count;
        let trig = summary.info.trigger_sample;
        let from = match str_arg(args, "from") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => 0,
        };
        let to = match str_arg(args, "to") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => len,
        };
        if from >= to {
            return Err(CliError::usage("'from' must be strictly less than 'to'"));
        }
        let range = (from > 0 || to < len).then_some((from, to.saturating_sub(1)));
        let channels = match str_arg(args, "channels") {
            Some(raw) => {
                let parsed = parse_channel_list(raw, &names)?;
                validate_capture_channels(&parsed, &summary)?;
                parsed
            }
            None => Vec::new(),
        };

        if kind == ExportKind::Hsync && range.is_none() && channels.is_empty() {
            // Keep the view session a capture opened from an .hsync file carries.
            let session = summary.session.clone().unwrap_or_else(|| json!({}));
            stored
                .workspace
                .save(stored.capture_id, out_path, session)?;
        } else {
            let source = stored.workspace.export_source(stored.capture_id)?;
            source.export(
                out_path,
                &ExportRequest {
                    kind,
                    every_sample: bool_arg(args, "everySample").unwrap_or(false),
                    range,
                    channels,
                },
                &mut |_| true,
            )?;
        }

        Ok(json!({
            "captureId": handle,
            "output": out_str,
            "format": format_name,
            "rangeStart": Timestamp::of(from, rate, trig),
            "rangeEnd": Timestamp::of(to, rate, trig),
        }))
    }

    fn tool_capture_inspect(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let cap_arc = stored.workspace.capture(stored.capture_id)?;
        let capture = cap_arc.read();
        let names = channel_name_map(&summary);
        let rate = capture.samplerate();
        let len = capture.len();
        let trig = capture.trigger_sample();
        let from = match str_arg(args, "from") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => 0,
        };
        let to = match str_arg(args, "to") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => len,
        };
        if from > to {
            return Err(CliError::usage("'from' must not exceed 'to'"));
        }
        let selected = match str_arg(args, "channels") {
            Some(raw) => {
                let parsed = parse_channel_list(raw, &names)?;
                validate_capture_channels(&parsed, &summary)?;
                Some(parsed)
            }
            None => None,
        };
        let burst_gap = match str_arg(args, "burstGap") {
            Some(raw) => Some(parse_span_samples(raw, rate)?),
            None => None,
        };
        let max_bursts = usize_arg(args, "maxBursts", 32);
        let report = inspect::build_report(
            &capture,
            &summary,
            selected.as_deref(),
            from..to,
            ProfileOptions {
                burst_gap,
                max_bursts,
                ..ProfileOptions::default()
            },
        );
        let mut val = to_value(&report)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("captureId".into(), json!(handle));
        }
        Ok(val)
    }

    fn tool_decode_set(&mut self, args: &Value) -> Result<Value, CliError> {
        let specs = require_str_array(args, "decoders")?;
        let error_limit = usize_arg(args, "errorLimit", 10);
        let (handle, stored) = self.get_capture_mut(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let names = channel_name_map(&summary);
        let entries = parse_decoder_list(&stored.workspace, &specs, &names)?;
        let values: Vec<Value> = entries
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
        let updated = stored
            .workspace
            .set_decoders(stored.capture_id, Value::Array(values))?;
        let decoding = stored.workspace.decoding(stored.capture_id)?;
        decoding.wait();
        if !specs.is_empty()
            && let Err(err) = check_decoder_errors(&decoding)
        {
            // A rejected change leaves the capture as it was: put the previous decoders back.
            let previous = summary.decoders.clone().unwrap_or_else(|| json!([]));
            stored.workspace.set_decoders(stored.capture_id, previous)?;
            return Err(err);
        }
        let decoders = collect_summaries(&decoding, &updated, error_limit);
        Ok(json!({
            "captureId": handle,
            "decoders": decoders,
        }))
    }

    fn tool_decode_summary(&self, args: &Value) -> Result<Value, CliError> {
        let error_limit = usize_arg(args, "errorLimit", 10);
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let decoding = stored.workspace.decoding(stored.capture_id)?;
        decoding.wait();
        let decoders = collect_summaries(&decoding, &summary, error_limit);
        Ok(json!({
            "captureId": handle,
            "samplerate": summary.info.samplerate,
            "sampleCount": summary.info.sample_count,
            "decoders": decoders,
        }))
    }

    fn tool_decode_query(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let catalog = stored.workspace.catalog();
        let decoding = stored.workspace.decoding(stored.capture_id)?;
        decoding.wait();
        let decoders = collect_summaries(&decoding, &summary, 5);
        if decoders.is_empty() {
            return Err(CliError::config(
                "cli.noDecoders",
                "capture has no decoders attached",
                Some("Call decode_set with shorthand decoder pipelines first.".into()),
            ));
        }

        let rate = summary.info.samplerate;
        let len = summary.info.sample_count;
        let trig = summary.info.trigger_sample;
        // Checked before the streams: a stream filter that matches nothing must not hide it.
        let rows_view = match str_arg(args, "view").unwrap_or("transcript") {
            "transcript" => false,
            "rows" => true,
            other => {
                return Err(CliError::usage(format!(
                    "invalid view '{other}' (expected 'transcript' or 'rows')"
                )));
            }
        };
        let offset = u32::try_from(u64_arg(args, "offset").unwrap_or(0))
            .map_err(|_| CliError::usage(format!("'offset' must be at most {}", u32::MAX)))?;
        let limit = usize_arg(args, "limit", DEFAULT_LIMIT);
        let stream_filter = str_arg(args, "stream");

        let range = if str_arg(args, "from").is_some() || str_arg(args, "to").is_some() {
            let from = match str_arg(args, "from") {
                Some(raw) => parse_position(raw, rate, len, trig)?,
                None => 0,
            };
            let to = match str_arg(args, "to") {
                Some(raw) => parse_position(raw, rate, len, trig)?,
                None => len,
            };
            if from > to {
                return Err(CliError::usage("'from' must not exceed 'to'"));
            }
            Some(from..to)
        } else {
            None
        };

        let kinds = opt_str_array(args, "kinds")?;
        let mut roles = Vec::new();
        if bool_arg(args, "errorsOnly").unwrap_or(false) {
            roles.push(EventRole::Error);
        }
        for r in opt_str_array(args, "roles")? {
            let parsed = parse_role(&r)?;
            if !roles.contains(&parsed) {
                roles.push(parsed);
            }
        }
        let needle = match str_arg(args, "search") {
            Some(q) => {
                Some(Needle::parse(q).ok_or_else(|| CliError::usage("'search' cannot be blank"))?)
            }
            None => None,
        };
        let mut fields = Vec::new();
        for expr in opt_str_array(args, "where")? {
            fields.push(parse_where_expr(&expr)?);
        }
        let filter = EventFilter {
            range,
            kinds,
            roles,
            needle,
            fields,
        };

        let mut streams = Vec::new();
        for dec in &decoders {
            for st in &dec.streams {
                if let Some(want) = stream_filter
                    && !want.eq_ignore_ascii_case(&st.name)
                {
                    continue;
                }
                match rows_view {
                    true => {
                        let Some(page) = decoding.filter(
                            dec.index,
                            st.index,
                            &filter,
                            offset,
                            u32::try_from(limit).unwrap_or(u32::MAX),
                        ) else {
                            continue;
                        };
                        let truncated =
                            (page.offset as usize + page.rows.len()) < page.total as usize;
                        let rows: Vec<_> = page
                            .rows
                            .into_iter()
                            .map(|r| timed_row(r, rate, trig))
                            .collect();
                        streams.push(json!({
                            "decoder": dec.index,
                            "stream": st.index,
                            "name": st.name,
                            "schema": st.schema,
                            "matchedEvents": page.total,
                            "offset": page.offset,
                            "truncated": truncated,
                            "rows": rows,
                        }));
                    }
                    false => {
                        let Some(page) = decoding.filter(
                            dec.index,
                            st.index,
                            &filter,
                            offset,
                            TRANSCRIPT_FETCH_CAP,
                        ) else {
                            continue;
                        };
                        let fetched_all =
                            (page.offset as usize + page.rows.len()) >= page.total as usize;
                        let measured = Measured::of(&catalog, &st.schema);
                        let (lines, lines_trunc) =
                            build_transcript(&st.schema, &measured, &page.rows, rate, trig, limit);
                        streams.push(json!({
                            "decoder": dec.index,
                            "stream": st.index,
                            "name": st.name,
                            "schema": st.schema,
                            "matchedEvents": page.total,
                            "offset": page.offset,
                            "truncated": lines_trunc || !fetched_all,
                            "transcript": lines,
                        }));
                    }
                }
            }
        }

        Ok(json!({
            "captureId": handle,
            "samplerate": rate,
            "streams": streams,
        }))
    }

    fn tool_capture_transitions(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let cap_arc = stored.workspace.capture(stored.capture_id)?;
        let capture = cap_arc.read();
        let names = channel_name_map(&summary);
        let rate = capture.samplerate();
        let len = capture.len();
        let trig = capture.trigger_sample();
        let from = match str_arg(args, "from") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => 0,
        };
        let to = match str_arg(args, "to") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => len,
        };
        if from > to {
            return Err(CliError::usage("'from' must not exceed 'to'"));
        }
        let limit = usize_arg(args, "limit", 100);
        let channels = match str_arg(args, "channels") {
            Some(raw) => parse_channel_list(raw, &names)?,
            None => summary.channels.iter().map(|c| c.index).collect(),
        };
        let (raw_rows, truncated) =
            capture
                .transitions(&channels, from..to, limit)
                .ok_or_else(|| {
                    CliError::config(
                        "error.session.unknownChannel",
                        "one or more requested channels do not exist in this capture",
                        None,
                    )
                })?;
        let rows: Vec<Value> = raw_rows
            .into_iter()
            .map(|r| {
                json!({
                    "at": Timestamp::of(r.sample, rate, trig),
                    "deltaSamples": r.delta,
                    "deltaNs": r.delta.and_then(|d| (rate > 0).then_some(d as f64 * 1e9 / rate as f64)),
                    "levels": r.levels.into_iter().map(u8::from).collect::<Vec<_>>(),
                    "changed": r.changed,
                })
            })
            .collect();
        Ok(json!({
            "captureId": handle,
            "samplerate": rate,
            "channels": channels,
            "truncated": truncated,
            "rows": rows,
        }))
    }

    fn tool_capture_wave(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let cap_arc = stored.workspace.capture(stored.capture_id)?;
        let capture = cap_arc.read();
        let names = channel_name_map(&summary);
        let rate = capture.samplerate();
        let len = capture.len();
        let trig = capture.trigger_sample();
        let from = match str_arg(args, "from") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => 0,
        };
        let to = match str_arg(args, "to") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => len,
        };
        if from >= to {
            return Err(CliError::usage("'from' must be strictly less than 'to'"));
        }
        let width = usize_arg(args, "width", 80);
        if !(16..=240).contains(&width) {
            return Err(CliError::usage("'width' must be between 16 and 240"));
        }
        // A window narrower than `width` columns would leave columns without samples (drawn
        // as gaps); show one column per sample instead.
        let width = width.min(usize::try_from(to - from).unwrap_or(usize::MAX));
        let channels = match str_arg(args, "channels") {
            Some(raw) => parse_channel_list(raw, &names)?,
            None => summary.channels.iter().map(|c| c.index).collect(),
        };
        let trigger_column = trig
            .filter(|&t| t >= from && t < to)
            .map(|t| (((t - from) as u128 * width as u128) / (to - from) as u128) as usize);
        let mut out_channels = Vec::new();
        for ch in channels {
            let Some(data) = capture.channel(ch) else {
                return Err(CliError::config(
                    "error.session.unknownChannel",
                    format!("capture has no channel D{ch}"),
                    None,
                ));
            };
            let bins = data.bins(from, to, width);
            out_channels.push(json!({
                "channel": ch,
                "name": names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
                "waveform": render_bins(&bins),
            }));
        }
        Ok(json!({
            "captureId": handle,
            "samplerate": rate,
            "rangeStart": Timestamp::of(from, rate, trig),
            "rangeEnd": Timestamp::of(to, rate, trig),
            "samplesPerCol": (to - from) as f64 / width as f64,
            "width": width,
            "triggerColumn": trigger_column,
            "legend": "▔=high ▁=low ╱=rise ╲=fall ▓=multi-edge",
            "channels": out_channels,
        }))
    }

    fn tool_capture_measure(&self, args: &Value) -> Result<Value, CliError> {
        let mode = require_str(args, "mode")?;
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let cap_arc = stored.workspace.capture(stored.capture_id)?;
        let capture = cap_arc.read();
        let names = channel_name_map(&summary);
        let rate = capture.samplerate();
        let len = capture.len();
        let trig = capture.trigger_sample();
        let from = match str_arg(args, "from") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => 0,
        };
        let to = match str_arg(args, "to") {
            Some(raw) => parse_position(raw, rate, len, trig)?,
            None => len,
        };
        if from > to {
            return Err(CliError::usage("'from' must not exceed 'to'"));
        }
        let limit = usize_arg(args, "limit", DEFAULT_LIMIT);
        let to_ns = |s: SampleIndex| (rate > 0).then_some(s as f64 * 1e9 / rate as f64);

        match mode {
            "pulse" => {
                let ch = resolve_channel(require_str(args, "channel")?, &names)?;
                let at_raw = require_str(args, "at")?;
                let pos = if at_raw.trim().eq_ignore_ascii_case("end") && len > 0 {
                    len - 1
                } else {
                    parse_position(at_raw, rate, len, trig)?
                };
                let info = hsync_session::pulse(&capture, ch, pos)?
                    .ok_or_else(|| CliError::usage("position lies outside capture"))?;
                let width = info.end - info.start;
                // A pulse cut off by the capture start has no known start, so no period either;
                // `next_end` is already `None` when the end or the following run is cut off.
                let period = info
                    .next_end
                    .filter(|_| info.start_is_edge)
                    .map(|n| n - info.start);
                Ok(json!({
                    "captureId": handle,
                    "channel": ch,
                    "name": names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
                    "high": info.high,
                    "start": Timestamp::of(info.start, rate, trig),
                    "end": Timestamp::of(info.end, rate, trig),
                    "startIsEdge": info.start_is_edge,
                    "endIsEdge": info.end_is_edge,
                    "truncated": !info.start_is_edge || !info.end_is_edge,
                    "widthSamples": width,
                    "widthNs": to_ns(width),
                    "periodSamples": period,
                    "periodNs": period.and_then(to_ns),
                    "frequencyHz": period.filter(|&p| p > 0 && rate > 0).map(|p| rate as f64 / p as f64),
                    "dutyCycle": period.filter(|&p| p > 0).map(|p| width as f64 / p as f64),
                }))
            }
            "edges" => {
                let channels = match str_arg(args, "channels") {
                    Some(raw) => parse_channel_list(raw, &names)?,
                    None => summary.channels.iter().map(|c| c.index).collect(),
                };
                let rows: Vec<Value> = if from >= to {
                    validate_capture_channels(&channels, &summary)?;
                    channels
                        .into_iter()
                        .map(|ch| {
                            json!({
                                "channel": ch,
                                "name": names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
                                "rising": 0,
                                "falling": 0,
                            })
                        })
                        .collect()
                } else {
                    let counts =
                        hsync_session::edges(&capture, from, to.saturating_sub(1), &channels)?;
                    counts
                        .into_iter()
                        .map(|e| {
                            json!({
                                "channel": e.channel,
                                "name": names.get(&e.channel).cloned().unwrap_or_else(|| e.channel.to_string()),
                                "rising": e.rising,
                                "falling": e.falling,
                            })
                        })
                        .collect()
                };
                Ok(json!({
                    "captureId": handle,
                    "rangeStart": Timestamp::of(from, rate, trig),
                    "rangeEnd": Timestamp::of(to, rate, trig),
                    "channels": rows,
                }))
            }
            "glitches" => {
                let ch = resolve_channel(require_str(args, "channel")?, &names)?;
                let max_width = parse_span_samples_floor(require_str(args, "maxWidth")?, rate)?;
                let data = capture.channel(ch).ok_or_else(|| {
                    CliError::config(
                        "error.session.unknownChannel",
                        format!("capture has no channel D{ch}"),
                        None,
                    )
                })?;
                let (hits, truncated) = data.find_glitches(from..to, max_width, limit);
                let glitches: Vec<Value> = hits
                    .into_iter()
                    .map(|h| {
                        json!({
                            "start": Timestamp::of(h.start, rate, trig),
                            "end": Timestamp::of(h.end, rate, trig),
                            "widthSamples": h.width,
                            "widthNs": to_ns(h.width),
                            "high": h.high,
                        })
                    })
                    .collect();
                Ok(json!({
                    "captureId": handle,
                    "channel": ch,
                    "maxWidthSamples": max_width,
                    "count": glitches.len(),
                    "truncated": truncated,
                    "glitches": glitches,
                }))
            }
            "delta" => {
                let (ch_a, edge_a, ch_b, edge_b) =
                    parse_delta_spec(require_str(args, "delta")?, &names)?;
                let max_delta = match str_arg(args, "maxDelta") {
                    Some(raw) => Some(parse_span_samples(raw, rate)?),
                    None => None,
                };
                let stats = capture
                    .measure_edge_deltas((ch_a, edge_a), (ch_b, edge_b), from..to, max_delta, limit)
                    .ok_or_else(|| {
                        CliError::config(
                            "error.session.unknownChannel",
                            "one of the channels in 'delta' does not exist in this capture",
                            None,
                        )
                    })?;
                let hits: Vec<Value> = stats
                    .hits
                    .into_iter()
                    .map(|h| {
                        json!({
                            "from": Timestamp::of(h.from_sample, rate, trig),
                            "to": Timestamp::of(h.to_sample, rate, trig),
                            "deltaSamples": h.delta,
                            "deltaNs": to_ns(h.delta),
                        })
                    })
                    .collect();
                Ok(json!({
                    "captureId": handle,
                    "fromChannel": ch_a,
                    "fromEdge": edge_a,
                    "toChannel": ch_b,
                    "toEdge": edge_b,
                    "count": stats.count,
                    "minSamples": stats.min,
                    "medianSamples": stats.median,
                    "p95Samples": stats.p95,
                    "maxSamples": stats.max,
                    "minNs": stats.min.and_then(to_ns),
                    "medianNs": stats.median.and_then(to_ns),
                    "p95Ns": stats.p95.and_then(to_ns),
                    "maxNs": stats.max.and_then(to_ns),
                    "truncated": stats.truncated,
                    "hits": hits,
                }))
            }
            other => Err(CliError::usage(format!(
                "invalid measure mode '{other}' (expected pulse, edges, glitches, or delta)"
            ))),
        }
    }

    fn tool_capture_search(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let summary = stored.workspace.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let rate = summary.info.samplerate;
        let len = summary.info.sample_count;
        let trig = summary.info.trigger_sample;
        let limit = usize_arg(args, "limit", DEFAULT_LIMIT);

        match (str_arg(args, "pattern"), str_arg(args, "query")) {
            (Some(raw_pattern), None) => {
                let cap_arc = stored.workspace.capture(stored.capture_id)?;
                let capture = cap_arc.read();
                let names = channel_name_map(&summary);
                let from = match str_arg(args, "from") {
                    Some(raw) => parse_position(raw, rate, len, trig)?,
                    None => 0,
                };
                let to = match str_arg(args, "to") {
                    Some(raw) => parse_position(raw, rate, len, trig)?,
                    None => len,
                };
                if from > to {
                    return Err(CliError::usage("'from' must not exceed 'to'"));
                }
                let conditions = parse_pattern(raw_pattern, &names)?;
                // `find_pattern` finds nothing on a missing channel; report the typo instead
                // of 0 hits.
                if let Some(missing) = conditions
                    .iter()
                    .find(|c| capture.channel(c.channel).is_none())
                {
                    return Err(SessionError::UnknownChannel(missing.channel).into());
                }
                let reverse = bool_arg(args, "reverse").unwrap_or(false);
                let mut hits = Vec::new();
                let mut truncated = false;
                if from < to && len > 0 {
                    if reverse {
                        let mut cursor = to.min(len).saturating_sub(1);
                        while let Some(hit) = capture.find_pattern(&conditions, cursor, false) {
                            if hit < from {
                                break;
                            }
                            if hits.len() >= limit {
                                truncated = true;
                                break;
                            }
                            hits.push(Timestamp::of(hit, rate, trig));
                            if hit == 0 {
                                break;
                            }
                            cursor = hit - 1;
                        }
                    } else {
                        let mut cursor = from;
                        while cursor < to {
                            let Some(hit) = capture.find_pattern(&conditions, cursor, true) else {
                                break;
                            };
                            if hit >= to {
                                break;
                            }
                            if hits.len() >= limit {
                                truncated = true;
                                break;
                            }
                            hits.push(Timestamp::of(hit, rate, trig));
                            cursor = hit.saturating_add(1);
                        }
                    }
                }
                Ok(json!({
                    "captureId": handle,
                    "pattern": raw_pattern,
                    "count": hits.len(),
                    "truncated": truncated,
                    "hits": hits,
                }))
            }
            (None, Some(query)) => {
                if bool_arg(args, "reverse").unwrap_or(false) {
                    return Err(CliError::usage(
                        "'reverse' is only supported with 'pattern', not 'query'",
                    ));
                }
                let decoding = stored.workspace.decoding(stored.capture_id)?;
                decoding.wait();
                let statuses = decoding.statuses();
                if statuses.is_empty() {
                    return Err(CliError::config(
                        "cli.noDecoders",
                        "capture has no decoders to search",
                        Some("Call decode_set before searching decoded events.".into()),
                    ));
                }
                let (hits, truncated) =
                    if str_arg(args, "from").is_some() || str_arg(args, "to").is_some() {
                        let from = match str_arg(args, "from") {
                            Some(raw) => parse_position(raw, rate, len, trig)?,
                            None => 0,
                        };
                        let to = match str_arg(args, "to") {
                            Some(raw) => parse_position(raw, rate, len, trig)?,
                            None => len,
                        };
                        if from > to {
                            return Err(CliError::usage("'from' must not exceed 'to'"));
                        }
                        let needle = Needle::parse(query)
                            .ok_or_else(|| CliError::usage("'query' cannot be blank"))?;
                        let filter = EventFilter {
                            range: Some(from..to),
                            needle: Some(needle),
                            ..EventFilter::default()
                        };
                        let fetch = limit.saturating_add(1).min(u32::MAX as usize) as u32;
                        let mut rows = Vec::new();
                        let mut any_trunc = false;
                        for dec in statuses {
                            for st in dec.streams {
                                if let Some(page) =
                                    decoding.filter(dec.index, st.index, &filter, 0, fetch)
                                {
                                    if page.total as usize > page.rows.len() {
                                        any_trunc = true;
                                    }
                                    for row in page.rows {
                                        rows.push((dec.index, st.index, row));
                                    }
                                }
                            }
                        }
                        rows.sort_by_key(|(d, s, r)| (r.start, *d, *s, r.index));
                        let trunc = any_trunc || rows.len() > limit;
                        let hits: Vec<Value> = rows
                            .into_iter()
                            .take(limit)
                            .map(|(d, s, row)| {
                                json!({
                                    "decoder": d,
                                    "stream": s,
                                    "row": row.index,
                                    "start": Timestamp::of(row.start, rate, trig),
                                    "end": Timestamp::of(row.end, rate, trig),
                                    "kind": row.kind,
                                    "payload": row.payload,
                                })
                            })
                            .collect();
                        (hits, trunc)
                    } else {
                        let result = decoding
                            .search(query)
                            .ok_or_else(|| CliError::usage("'query' cannot be blank"))?;
                        let truncated = result.truncated || result.hits.len() > limit;
                        let hits: Vec<Value> = result
                            .hits
                            .into_iter()
                            .take(limit)
                            .map(|hit| {
                                let row = decoding
                                    .stream(hit.decoder, hit.stream, None, false, hit.row, 1)
                                    .and_then(|page| page.rows.into_iter().next());
                                json!({
                                    "decoder": hit.decoder,
                                    "stream": hit.stream,
                                    "row": hit.row,
                                    "start": Timestamp::of(hit.start, rate, trig),
                                    "end": Timestamp::of(hit.end, rate, trig),
                                    "kind": row.as_ref().map(|r| r.kind.clone()),
                                    "payload": row.map(|r| r.payload),
                                })
                            })
                            .collect();
                        (hits, truncated)
                    };
                Ok(json!({
                    "captureId": handle,
                    "query": query,
                    "count": hits.len(),
                    "truncated": truncated,
                    "hits": hits,
                }))
            }
            _ => Err(CliError::usage(
                "capture_search requires exactly one of 'pattern' or 'query'",
            )),
        }
    }

    fn tool_capture_diff(&self, args: &Value) -> Result<Value, CliError> {
        let before_id = require_str(args, "beforeCaptureId")?;
        let after_id = require_str(args, "afterCaptureId")?;
        let before = self.captures.get(before_id).ok_or_else(|| {
            CliError::config(
                "cli.unknownCapture",
                format!("no in-memory capture with beforeCaptureId '{before_id}'"),
                Some("Call capture_list to inspect open captures.".into()),
            )
        })?;
        let after = self.captures.get(after_id).ok_or_else(|| {
            CliError::config(
                "cli.unknownCapture",
                format!("no in-memory capture with afterCaptureId '{after_id}'"),
                Some("Call capture_list to inspect open captures.".into()),
            )
        })?;
        let before_summary = before.workspace.summary().ok_or_else(|| {
            CliError::runtime(
                "error.session.noCapture",
                "before capture missing",
                false,
                None,
            )
        })?;
        let mut names = channel_name_map(&before_summary);
        if let Some(after_summary) = after.workspace.summary() {
            for (ch, name) in channel_name_map(&after_summary) {
                names.entry(ch).or_insert(name);
            }
        }
        let selected = match str_arg(args, "channels") {
            Some(raw) => Some(parse_channel_list(raw, &names)?),
            None => None,
        };
        let streams = opt_str_array(args, "streams")?;
        let context = u64_arg(args, "context").unwrap_or(2) as usize;

        let report = compute_diff(
            &before.workspace,
            before.capture_id,
            &after.workspace,
            after.capture_id,
            selected.as_deref(),
            &streams,
            context,
        )?;
        let mut value = serde_json::to_value(&report)
            .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("beforeCaptureId".into(), json!(before_id));
            obj.insert("afterCaptureId".into(), json!(after_id));
        }
        Ok(value)
    }

    fn tool_capture_assert(&self, args: &Value) -> Result<Value, CliError> {
        let (handle, stored) = self.get_capture(args)?;
        let raw_assertions = args
            .get("assertions")
            .ok_or_else(|| CliError::usage("capture_assert requires an 'assertions' array"))?;
        let specs: Vec<AssertionSpec> = serde_json::from_value(raw_assertions.clone())
            .map_err(|e| CliError::usage(format!("invalid 'assertions' specification: {e}")))?;
        if specs.is_empty() {
            return Err(CliError::usage("'assertions' array must not be empty"));
        }
        let report = evaluate_assertions(&stored.workspace, stored.capture_id, &specs)?;
        let mut value = serde_json::to_value(&report)
            .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("captureId".into(), json!(handle));
        }
        Ok(value)
    }
}

/// The error a cancelled request ends with; the client is not sent it (see `handle_single`).
fn cancelled_error() -> CliError {
    CliError::runtime(
        "cli.cancelled",
        "the client cancelled the request",
        false,
        None,
    )
}

/// The status of a capture just started, until the instrument reports its own.
fn initial_status(capture_id: u64, has_trigger: bool, limit: u64) -> LiveStatus {
    LiveStatus {
        capture_id,
        phase: if has_trigger {
            LivePhase::Waiting
        } else {
            LivePhase::Capturing
        },
        samples: 0,
        limit,
        trigger_sample: None,
        hardware_triggered: false,
        hardware_samples: None,
        overflow: false,
        dropped: 0,
        end: None,
        error: None,
    }
}

fn validate_capture_channels(
    channels: &[ChannelIndex],
    summary: &hsync_session::CaptureSummary,
) -> Result<(), CliError> {
    for &ch in channels {
        if !summary.channels.iter().any(|c| c.index == ch) {
            return Err(CliError::config(
                "error.session.unknownChannel",
                format!("capture has no channel D{ch}"),
                Some("Call capture_inspect to list available channels.".into()),
            ));
        }
    }
    Ok(())
}

fn parse_decoder_list(
    workspace: &Workspace,
    specs: &[String],
    channel_names: &BTreeMap<ChannelIndex, String>,
) -> Result<Vec<hsync_session::DecoderEntry>, CliError> {
    let catalog = workspace.catalog();
    specs
        .iter()
        .map(|spec| parse_decoder_spec(spec, &catalog, channel_names))
        .collect()
}

fn parse_names_object(value: Option<&Value>) -> Result<BTreeMap<ChannelIndex, String>, CliError> {
    let mut map = BTreeMap::new();
    let Some(val) = value else {
        return Ok(map);
    };
    if val.is_null() {
        return Ok(map);
    }
    let obj = val.as_object().ok_or_else(|| {
        CliError::usage("'names' must be a JSON object mapping channels to strings")
    })?;
    for (k, v) in obj {
        let ch = resolve_channel(k, &BTreeMap::new())?;
        let name = v
            .as_str()
            .ok_or_else(|| CliError::usage(format!("channel name for '{k}' must be a string")))?;
        map.insert(ch, name.trim().to_owned());
    }
    Ok(map)
}

fn parse_options_object(value: Option<&Value>) -> Result<Vec<(String, String)>, CliError> {
    let mut out = Vec::new();
    let Some(val) = value else {
        return Ok(out);
    };
    if val.is_null() {
        return Ok(out);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| CliError::usage("'options' must be a JSON object"))?;
    for (k, v) in obj {
        let text = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        out.push((k.clone(), text));
    }
    Ok(out)
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn require_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, CliError> {
    str_arg(args, key)
        .ok_or_else(|| CliError::usage(format!("missing required string parameter '{key}'")))
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(Value::as_bool)
}

fn u64_arg(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(Value::as_u64)
}

/// A count parameter; a value beyond `usize` (only on narrow targets) saturates.
fn usize_arg(args: &Value, key: &str, default: usize) -> usize {
    u64_arg(args, key).map_or(default, |v| usize::try_from(v).unwrap_or(usize::MAX))
}

fn opt_str_array(args: &Value, key: &str) -> Result<Vec<String>, CliError> {
    let Some(val) = args.get(key) else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    parse_str_array(val, key)
}

fn require_str_array(args: &Value, key: &str) -> Result<Vec<String>, CliError> {
    let val = args
        .get(key)
        .ok_or_else(|| CliError::usage(format!("missing required array parameter '{key}'")))?;
    parse_str_array(val, key)
}

fn parse_str_array(val: &Value, key: &str) -> Result<Vec<String>, CliError> {
    let arr = val
        .as_array()
        .ok_or_else(|| CliError::usage(format!("parameter '{key}' must be an array of strings")))?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| CliError::usage(format!("parameter '{key}[{idx}]' must be a string")))?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn to_value<T: serde::Serialize>(value: &T) -> Result<Value, CliError> {
    serde_json::to_value(value)
        .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))
}
