//! Stateful MCP session: persistent open analyzer, multi-capture in-memory registry,
//! hot-loaded custom DSL IR modules, and two-phase Arm-then-Act capture coordination.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use hsync_capture::ProfileOptions;
use hsync_core::{ChannelIndex, SampleIndex};
use hsync_driver::OptionKey;
use hsync_session::{
    CaptureRequest, DeviceState, EndKind, EventFilter, EventRole, EventSink, ExportKind,
    ExportRequest, Instrument, LivePhase, LiveStatus, SessionEvent, Workspace,
};
use hsync_uiharu::Needle;
use serde_json::{Value, json};

use crate::commands::assert::{AssertionSpec, evaluate_assertions};
use crate::commands::capture::{
    DEFAULT_MAX_MEMORY, DEFAULT_TOTAL_TIMEOUT, DEFAULT_TRIGGER_TIMEOUT, DeviceConfigInput,
    ExecHandle, ExecResult, configure_device, current_choice_option, current_integer_option,
    estimate_memory_bytes, save_or_export_capture, spawn_exec, take_fallback_snapshot,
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
use crate::open::{channel_name_map, open_capture_file};
use crate::pipeline::parse_decoder_spec;
use crate::resources::Resources;
use crate::stop_on::{ProtocolStopHit, ProtocolStopMatcher, ProtocolStopSpec};
use crate::transcript::build_transcript;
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

struct ArmedJob {
    job_id: String,
    request_id: Option<Value>,
    workspace: Workspace,
    capture_id: u64,
    device_state: DeviceState,
    channel_names: BTreeMap<ChannelIndex, String>,
    has_trigger: bool,
    rx: Receiver<SessionEvent>,
    latest: LiveStatus,
    started: Instant,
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
    loaded_modules: Vec<PathBuf>,
}

impl McpSession {
    pub fn new(resources: Resources) -> Self {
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
            loaded_modules: Vec::new(),
        }
    }

    pub fn set_current_request_id(&mut self, id: Option<Value>) {
        self.current_request_id = id;
    }

    /// Cancels an armed capture if `request_id` is omitted or matches the request that armed it.
    pub fn cancel_armed_if_matching(&mut self, request_id: Option<&Value>) {
        let should_cancel = self
            .armed
            .as_ref()
            .is_some_and(|job| request_id.is_none() || job.request_id.as_ref() == request_id);
        if should_cancel {
            self.instrument.stop();
        }
    }

    /// Dispatches one MCP `tools/call` invocation.
    pub fn call_tool(&mut self, name: &str, args: &Value) -> Result<Value, CliError> {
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

    fn new_workspace_with_events(&self, sink: EventSink) -> Result<Workspace, CliError> {
        let mut ws = Workspace::with_events(sink);
        for path in &self.loaded_modules {
            ws.load_module(path)?;
        }
        Ok(ws)
    }

    fn new_workspace(&self) -> Result<Workspace, CliError> {
        let mut ws = Workspace::new();
        for path in &self.loaded_modules {
            ws.load_module(path)?;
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

    fn ensure_device_open(&mut self, args: &Value) -> Result<DeviceState, CliError> {
        let demo = bool_arg(args, "demo").unwrap_or(false);
        let requested = str_arg(args, "device");
        if requested.is_none()
            && !demo
            && let Some(state) = self.instrument.state()
        {
            return Ok(state);
        }
        let target_id = resolve_device_id(&mut self.instrument, requested, demo)?;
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
        Ok(json!({
            "openDevice": self.instrument.open_id(),
            "devices": devices,
        }))
    }

    fn tool_device_open(&mut self, args: &Value) -> Result<Value, CliError> {
        let state = self.ensure_device_open(args)?;
        to_value(&state)
    }

    fn tool_device_info(&mut self, args: &Value) -> Result<Value, CliError> {
        let state = self.ensure_device_open(args)?;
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
        let path_str = require_str(args, "path")?;
        let path = PathBuf::from(path_str);
        // Validate immediately against a workspace.
        let mut probe = self.new_workspace()?;
        let info = probe.load_module(&path)?;
        if !self.loaded_modules.contains(&path) {
            self.loaded_modules.push(path.clone());
        }
        // Reload into every existing in-memory capture so its catalog sees the module.
        for stored in self.captures.values_mut() {
            let _ = stored.workspace.load_module(&path);
        }
        to_value(&info)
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
        let trigger_pos = u64_arg(args, "triggerPos").unwrap_or(10) as u8;
        if trigger_pos > 90 {
            return Err(CliError::usage("'triggerPos' must be between 0 and 90"));
        }

        let state = self.ensure_device_open(args)?;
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
        if estimated_memory > max_memory {
            return Err(CliError::config(
                "cli.memoryLimit",
                format!(
                    "estimated capture memory ({}) exceeds maxMemory ({})",
                    format_bytes(estimated_memory),
                    format_bytes(max_memory)
                ),
                Some("Lower rate, shorten duration/samples, enable fewer channels, or raise maxMemory.".into()),
            ));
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
        let post_trigger = match str_arg(args, "postTrigger") {
            Some(raw) => parse_duration(raw)?,
            None => Duration::ZERO,
        };
        let stop_matcher = ProtocolStopMatcher::compile(ProtocolStopSpec {
            on_error: bool_arg(args, "stopOnError").unwrap_or(false),
            query: str_arg(args, "stopOnEvent").map(str::to_owned),
            where_exprs: opt_str_array(args, "stopWhere")?,
            after_events: u64_arg(args, "stopAfterEvents"),
            stream: str_arg(args, "stopStream").map(str::to_owned),
            post_trigger,
        })?;

        let (tx, rx) = crossbeam_channel::unbounded::<SessionEvent>();
        let sink: EventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let decoder_specs = opt_str_array(args, "decoders")?;
        let mut ws = self.new_workspace_with_events(Arc::clone(&sink))?;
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
                "durationNs": (samplerate > 0).then(|| sample_limit as f64 * 1e9 / samplerate as f64),
                "enabledChannels": state.enabled_channels,
                "analogChannels": active_analog,
                "hardwareDepth": state.hardware_depth,
                "estimatedMemoryBytes": estimated_memory,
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
            None => DEFAULT_TOTAL_TIMEOUT,
        };
        let exec_cmd = str_arg(args, "exec").map(str::to_owned);
        let fallback_instant = bool_arg(args, "fallbackInstant").unwrap_or(false);
        let out_path = str_arg(args, "outPath");
        let do_inspect = bool_arg(args, "inspect").unwrap_or(false);

        let live_decoders = if !decoder_entries.is_empty() {
            let values: Vec<Value> = decoder_entries
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
            Some(Value::Array(values))
        } else {
            None
        };
        let live_decoders_attached = live_decoders.is_some();
        if let Some(decoders) = live_decoders {
            request.preset = Some(hsync_driver::CapturePreset {
                channel_names: channel_names.clone(),
                decoders: Some(decoders),
            });
        }
        request.looping = stop_matcher.is_some() && state.can_loop;

        let started = Instant::now();
        let summary = self.instrument.start(&mut ws, request, Arc::clone(&sink))?;
        let cap_id = summary.id;

        let initial_status = LiveStatus {
            capture_id: cap_id,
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

        self.finish_capture_loop(
            ws,
            cap_id,
            state,
            channel_names,
            has_trigger,
            rx,
            initial_status,
            started,
            trigger_timeout,
            total_timeout,
            exec_cmd,
            fallback_instant,
            out_path,
            decoder_entries,
            live_decoders_attached,
            stop_matcher,
            do_inspect,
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
        let (tx, rx) = crossbeam_channel::unbounded::<SessionEvent>();
        let sink: EventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let mut ws = self.new_workspace_with_events(Arc::clone(&sink))?;
        let started = Instant::now();
        let summary = self.instrument.start(&mut ws, request, Arc::clone(&sink))?;
        let cap_id = summary.id;

        // Wait briefly until hardware confirms Waiting/Capturing/Ended status.
        let mut latest = LiveStatus {
            capture_id: cap_id,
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
        let deadline = Instant::now() + Duration::from_millis(200);
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(rem) {
                Ok(SessionEvent::Live(status)) => {
                    latest = status;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let job_id = format!("job-{}", self.next_job_seq);
        self.next_job_seq += 1;
        let phase = latest.phase;
        let device = state.info.id.clone();
        let model = state.info.model.clone();
        self.armed = Some(ArmedJob {
            job_id: job_id.clone(),
            request_id: self.current_request_id.clone(),
            workspace: ws,
            capture_id: cap_id,
            device_state: state,
            channel_names,
            has_trigger,
            rx,
            latest,
            started,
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
        // Validate every argument BEFORE removing `self.armed` so invalid parameters
        // never orphan a running acquisition and lock the session in `error.session.busy`.
        let trigger_timeout = match str_arg(args, "triggerTimeout") {
            Some(raw) => parse_duration(raw)?,
            None => DEFAULT_TRIGGER_TIMEOUT,
        };
        let total_timeout = match str_arg(args, "timeout") {
            Some(raw) => parse_duration(raw)?,
            None => DEFAULT_TOTAL_TIMEOUT,
        };
        let fallback_instant = bool_arg(args, "fallbackInstant").unwrap_or(false);
        let out_path = str_arg(args, "outPath");
        let do_inspect = bool_arg(args, "inspect").unwrap_or(false);
        let decoder_specs = opt_str_array(args, "decoders")?;
        let decoder_entries = {
            let job_ref = self.armed.as_ref().ok_or_else(|| {
                CliError::config(
                    "cli.noArmedCapture",
                    "no armed capture is waiting; call capture_arm first",
                    None,
                )
            })?;
            parse_decoder_list(&job_ref.workspace, &decoder_specs, &job_ref.channel_names)?
        };
        let job = self.armed.take().expect("verified armed job");

        let mut response = self.finish_capture_loop(
            job.workspace,
            job.capture_id,
            job.device_state,
            job.channel_names,
            job.has_trigger,
            job.rx,
            job.latest,
            job.started,
            trigger_timeout,
            total_timeout,
            None,
            fallback_instant,
            out_path,
            decoder_entries,
            false,
            None,
            do_inspect,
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
            if job.latest.phase != LivePhase::Ended {
                while Instant::now() < deadline {
                    match job.rx.recv_timeout(Duration::from_millis(25)) {
                        Ok(SessionEvent::Live(status)) if status.phase == LivePhase::Ended => break,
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

    #[allow(clippy::too_many_arguments)]
    fn finish_capture_loop(
        &mut self,
        mut ws: Workspace,
        cap_id: u64,
        state: DeviceState,
        channel_names: BTreeMap<ChannelIndex, String>,
        has_trigger: bool,
        rx: Receiver<SessionEvent>,
        mut latest: LiveStatus,
        started: Instant,
        trigger_timeout: Duration,
        total_timeout: Duration,
        exec_cmd: Option<String>,
        fallback_instant: bool,
        out_path: Option<&str>,
        decoder_entries: Vec<hsync_session::DecoderEntry>,
        live_decoders_attached: bool,
        stop_matcher: Option<ProtocolStopMatcher>,
        do_inspect: bool,
    ) -> Result<Value, CliError> {
        let live_decoding = ws.decoding(cap_id)?;
        let samplerate = current_integer_option(&state, OptionKey::Samplerate).unwrap_or(0);
        let mut exec_handle: Option<ExecHandle> = None;
        let mut trigger_timed_out = false;
        let mut total_timed_out = false;
        let mut stop_sent = false;
        let mut protocol_hit: Option<ProtocolStopHit> = None;
        let mut protocol_hit_at: Option<Instant> = None;

        if latest.phase != LivePhase::Ended {
            loop {
                match rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(SessionEvent::Live(status)) => {
                        latest = status;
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
                        && let Some(hit) =
                            matcher.check(&live_decoding, samplerate, latest.trigger_sample)
                    {
                        protocol_hit = Some(hit);
                        protocol_hit_at = Some(Instant::now());
                    }
                    if !stop_sent
                        && let Some(hit_at) = protocol_hit_at
                        && hit_at.elapsed() >= matcher.post_trigger()
                    {
                        stop_sent = true;
                        self.instrument.stop();
                    }
                }
                let elapsed = started.elapsed();
                if !stop_sent && latest.phase == LivePhase::Waiting && elapsed >= trigger_timeout {
                    trigger_timed_out = true;
                    stop_sent = true;
                    self.instrument.stop();
                } else if !stop_sent && elapsed >= total_timeout {
                    total_timed_out = true;
                    stop_sent = true;
                    self.instrument.stop();
                }
            }
        }

        let exec_result: Option<ExecResult> = exec_handle
            .and_then(|h| h.finish(trigger_timed_out || total_timed_out, Duration::from_secs(2)));
        live_decoding.wait();
        if let Some(matcher) = &stop_matcher {
            let (final_rate, final_trig) = ws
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
                            "No decoded event matched the protocol stop condition before timeout; check channel mapping, decoder config, or raise timeout.",
                        )
                    } else {
                        (
                            started.elapsed().as_millis() as u64,
                            "Finite capture ended before any decoded event matched the protocol stop condition; switch to mode='stream', widen duration/samples, or check decoder config.",
                        )
                    };
                    return Err(CliError::trigger_timeout(elapsed_ms, Some(hint.into())));
                }
                (None, None) => {}
            }
        }

        if trigger_timed_out {
            let timeout_ms = trigger_timeout.as_millis() as u64;
            if fallback_instant {
                let fallback = take_fallback_snapshot(
                    &mut self.instrument,
                    &mut ws,
                    &state,
                    out_path,
                    &channel_names,
                )?;
                let snap_id = ws.summary().map(|s| s.id).unwrap_or(cap_id);
                let handle =
                    self.register_capture(ws, snap_id, format!("fallback:{}", state.info.model));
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

        if let Some(ui_err) = &latest.error {
            return Err(CliError::from_ui_error(ui_err));
        }
        if total_timed_out && latest.samples == 0 {
            return Err(CliError::runtime(
                "cli.captureTimeout",
                format!(
                    "capture exceeded timeout ({} ms) with no samples",
                    total_timeout.as_millis()
                ),
                true,
                Some("Increase timeout or shorten duration/samples.".into()),
            ));
        }

        for (&ch, name) in &channel_names {
            let _ = ws.rename_channel(cap_id, ch, name);
        }

        let mut decoder_reports = Vec::new();
        if !decoder_entries.is_empty() && !live_decoders_attached {
            let values: Vec<Value> = decoder_entries
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
            ws.set_decoders(cap_id, Value::Array(values))?;
            let decoding = ws.decoding(cap_id)?;
            decoding.wait();
            let cap_summary = ws.summary().ok_or_else(|| {
                CliError::runtime("error.session.noCapture", "capture missing", false, None)
            })?;
            decoder_reports = collect_summaries(&decoding, &cap_summary, 10);
        } else if live_decoders_attached || protocol_hit.is_some() {
            let decoding = ws.decoding(cap_id)?;
            decoding.wait();
            let cap_summary = ws.summary().ok_or_else(|| {
                CliError::runtime("error.session.noCapture", "capture missing", false, None)
            })?;
            decoder_reports = collect_summaries(&decoding, &cap_summary, 10);
        }

        let output_file = if let Some(path_str) = out_path {
            save_or_export_capture(&mut ws, cap_id, Path::new(path_str), false)?;
            Some(path_str.to_owned())
        } else {
            None
        };

        let final_summary = ws.summary().ok_or_else(|| {
            CliError::runtime("error.session.noCapture", "capture missing", false, None)
        })?;
        let inspect_report = if do_inspect {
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

        let rate = final_summary.info.samplerate;
        let trig = final_summary.info.trigger_sample;
        let handle = self.register_capture(
            ws,
            cap_id,
            output_file
                .clone()
                .unwrap_or_else(|| format!("device:{}", state.info.model)),
        );

        Ok(json!({
            "captureId": handle,
            "device": state.info.id,
            "driver": state.info.driver,
            "model": state.info.model,
            "triggered": (!has_trigger || latest.trigger_sample.is_some())
                && (stop_matcher.is_none() || protocol_hit.is_some()),
            "endReason": end_reason,
            "overflow": latest.overflow,
            "samplerate": rate,
            "sampleCount": final_summary.info.sample_count,
            "durationNs": (rate > 0).then(|| final_summary.info.sample_count as f64 * 1e9 / rate as f64),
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
            "durationNs": (rate > 0).then(|| summary.info.sample_count as f64 * 1e9 / rate as f64),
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
            stored
                .workspace
                .save(stored.capture_id, out_path, json!({}))?;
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
        let max_bursts = u64_arg(args, "maxBursts").unwrap_or(32) as usize;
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
        let error_limit = u64_arg(args, "errorLimit").unwrap_or(10) as usize;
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
        if !specs.is_empty() {
            check_decoder_errors(&decoding)?;
        }
        let decoders = collect_summaries(&decoding, &updated, error_limit);
        Ok(json!({
            "captureId": handle,
            "decoders": decoders,
        }))
    }

    fn tool_decode_summary(&self, args: &Value) -> Result<Value, CliError> {
        let error_limit = u64_arg(args, "errorLimit").unwrap_or(10) as usize;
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
        let view = str_arg(args, "view").unwrap_or("transcript");
        let offset = u64_arg(args, "offset").unwrap_or(0) as u32;
        let limit = u64_arg(args, "limit").unwrap_or(DEFAULT_LIMIT as u64) as usize;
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
                match view {
                    "rows" => {
                        let Some(page) =
                            decoding.filter(dec.index, st.index, &filter, offset, limit as u32)
                        else {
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
                    "transcript" => {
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
                        let (lines, lines_trunc) =
                            build_transcript(&st.schema, &page.rows, rate, trig, limit);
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
                    other => {
                        return Err(CliError::usage(format!(
                            "invalid view '{other}' (expected 'transcript' or 'rows')"
                        )));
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
        let limit = u64_arg(args, "limit").unwrap_or(100) as usize;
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
                    "deltaNs": r.delta.and_then(|d| (rate > 0).then(|| d as f64 * 1e9 / rate as f64)),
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
        let width = u64_arg(args, "width").unwrap_or(80) as usize;
        if !(16..=240).contains(&width) {
            return Err(CliError::usage("'width' must be between 16 and 240"));
        }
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
        let limit = u64_arg(args, "limit").unwrap_or(DEFAULT_LIMIT as u64) as usize;
        let to_ns = |s: SampleIndex| (rate > 0).then(|| s as f64 * 1e9 / rate as f64);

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
                let period = info.next_end.map(|n| n - info.start);
                Ok(json!({
                    "captureId": handle,
                    "channel": ch,
                    "name": names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
                    "high": info.high,
                    "start": Timestamp::of(info.start, rate, trig),
                    "end": Timestamp::of(info.end, rate, trig),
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
        let limit = u64_arg(args, "limit").unwrap_or(DEFAULT_LIMIT as u64) as usize;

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
