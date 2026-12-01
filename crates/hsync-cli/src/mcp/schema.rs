//! MCP tool definitions (`tools/list`) with JSON Schema `inputSchema` for every stateful
//! HSync tool, and the check of a call's arguments against them.

use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use crate::error::CliError;

/// Returns the complete MCP `tools` array advertised by `tools/list`.
pub fn tools_list() -> Vec<Value> {
    tools().to_vec()
}

/// The tools, built once.
fn tools() -> &'static [Value] {
    static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
    TOOLS.get_or_init(build_tools)
}

/// Checks the arguments of a call to tool `name` against its input schema: every parameter
/// must be one the tool declares and of the declared type, range and choices, and every
/// required one must be there. `null` counts as leaving a parameter out. An unknown tool
/// passes; the dispatcher reports it.
pub fn check_arguments(name: &str, args: &Value) -> Result<(), CliError> {
    let Some(schema) = tools()
        .iter()
        .find(|tool| tool["name"] == name)
        .map(|tool| &tool["inputSchema"])
    else {
        return Ok(());
    };
    let empty = Map::new();
    let props = schema["properties"].as_object().unwrap_or(&empty);
    let given = args.as_object().unwrap_or(&empty);
    for (key, value) in given {
        let Some(prop) = props.get(key) else {
            let mut known: Vec<&str> = props.keys().map(String::as_str).collect();
            known.sort_unstable();
            return Err(
                CliError::usage(format!("unknown parameter '{key}' for tool '{name}'")).with_hint(
                    if known.is_empty() {
                        format!("Tool '{name}' takes no parameters.")
                    } else {
                        format!("Parameters of '{name}': {}.", known.join(", "))
                    },
                ),
            );
        };
        if !value.is_null() {
            check_value(key, value, prop)?;
        }
    }
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap_or_default();
        if given.get(key).is_none_or(Value::is_null) {
            return Err(CliError::usage(format!(
                "missing required parameter '{key}' for tool '{name}'"
            )));
        }
    }
    Ok(())
}

/// Checks one value against its property schema (`type`, `enum`, `minimum`, `maximum`,
/// `items`, `additionalProperties`).
fn check_value(path: &str, value: &Value, schema: &Value) -> Result<(), CliError> {
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() && !types.iter().any(|t| has_type(value, t)) {
        return Err(CliError::usage(format!(
            "parameter '{path}' must be {}, not {}",
            types.join(" or "),
            type_name(value)
        )));
    }
    if let Some(choices) = schema["enum"].as_array()
        && !choices.contains(value)
    {
        let names: Vec<String> = choices.iter().map(Value::to_string).collect();
        return Err(CliError::usage(format!(
            "parameter '{path}' must be one of {}",
            names.join(", ")
        )));
    }
    if let Some(n) = value.as_f64() {
        if let Some(min) = schema["minimum"].as_f64()
            && n < min
        {
            return Err(CliError::usage(format!(
                "parameter '{path}' must be at least {min}"
            )));
        }
        if let Some(max) = schema["maximum"].as_f64()
            && n > max
        {
            return Err(CliError::usage(format!(
                "parameter '{path}' must be at most {max}"
            )));
        }
    }
    if let (Some(items), Some(list)) = (schema.get("items"), value.as_array()) {
        for (i, item) in list.iter().enumerate() {
            check_value(&format!("{path}[{i}]"), item, items)?;
        }
    }
    if let (Some(inner), Some(map)) = (
        schema.get("additionalProperties").filter(|v| v.is_object()),
        value.as_object(),
    ) {
        for (key, item) in map {
            check_value(&format!("{path}.{key}"), item, inner)?;
        }
    }
    Ok(())
}

fn has_type(value: &Value, ty: &str) -> bool {
    match ty {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "an integer",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn build_tools() -> Vec<Value> {
    vec![
        tool(
            "doctor",
            "Diagnose USB analyzers, firmware readiness, demo capture availability, decoder count and OS USB permission notes.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "devices_list",
            "Scan and list connected hardware logic analyzers plus the built-in Demo device (`virtual-demo`).",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "device_open",
            "Open a logic analyzer (or `virtual-demo`) and keep it open across captures so firmware/FPGA bitstreams stay loaded.",
            json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Exact device ID or unique substring (driver/model). Omit to auto-select single physical analyzer." },
                    "demo": { "type": "boolean", "description": "Open the built-in virtual-demo device." }
                }
            }),
        ),
        tool(
            "device_info",
            "Return the open device's state (channels, rate tiers, options, trigger caps, hardware depth, analog inputs). Optionally opens `device` if none is open.",
            json!({
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Optional device ID or substring to open first." },
                    "demo": { "type": "boolean", "description": "Open virtual-demo if no device is open." }
                }
            }),
        ),
        tool(
            "device_close",
            "Close the currently open USB device so other tools (such as HSync GUI) can claim it.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "catalog_list",
            "List built-in and loaded custom uiharu protocol decoders.",
            json!({
                "type": "object",
                "properties": {
                    "category": { "type": "string", "enum": ["bus", "line", "device"] },
                    "search": { "type": "string", "description": "Substring filter on decoder name or summary." },
                    "input": { "type": "string", "description": "Filter by input schema (e.g. logic.samples, spi.events, i2c.events, uart.events)." }
                }
            }),
        ),
        tool(
            "catalog_show",
            "Inspect one protocol decoder's ports, config schema, event kinds, stackable downstream decoders and shorthand example.",
            json!({
                "type": "object",
                "required": ["protocol"],
                "properties": {
                    "protocol": { "type": "string", "description": "Protocol name (e.g. i2c, spi, spi-nor, uart, can, swd)." }
                }
            }),
        ),
        tool(
            "module_load",
            "Hot-load a compiled uiharu TypeScript DSL IR JSON module into the MCP session for the captures it holds, the armed one and future ones. The module is kept in memory, so its file may change or go afterwards; `failed` lists captures it could not be loaded into.",
            json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to compiled uiharu IR JSON file." }
                }
            }),
        ),
        tool(
            "capture",
            "One-shot declarative capture from the open (or specified) analyzer into memory. Supports dryRun, memory guardrails, triggerTimeout, fallbackInstant, exec stimulus, save, inspect and decoders.",
            capture_schema(true),
        ),
        tool(
            "capture_arm",
            "Two-phase Arm-then-Act step 1: configure device, arm hardware trigger, and return immediately once the analyzer enters Waiting phase so the agent can stimulate the DUT before calling capture_collect.",
            capture_schema(false),
        ),
        tool(
            "capture_collect",
            "Two-phase Arm-then-Act step 2: wait for the armed capture to finish (or time out), store it in memory as a captureId, and optionally save, decode or inspect it.",
            json!({
                "type": "object",
                "properties": {
                    "triggerTimeout": { "type": "string", "description": "Max time to wait for the trigger, counted from this call (e.g. '10s', '500ms'; default '10s')." },
                    "timeout": { "type": "string", "description": "Max total wall-clock wait, counted from this call (default: the armed capture's length x1.5, plus triggerTimeout, plus 10s; at least '60s')." },
                    "fallbackInstant": { "type": "boolean", "description": "On trigger timeout, take a brief instant snapshot to inspect idle pin states." },
                    "outPath": { "type": "string", "description": "Optional path to save (.hsync/.dsl/.csv/.vcd/.fst/.sr/.bin)." },
                    "decoders": { "type": "array", "items": { "type": "string" }, "description": "Shorthand decoder chains or JSON specs to attach immediately." },
                    "inspect": { "type": "boolean", "description": "Include L0 per-channel inspect report in response." }
                }
            }),
        ),
        tool(
            "capture_stop",
            "Cancel an armed or running capture.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "capture_open",
            "Load an existing capture (.hsync, .dsl, .vcd, .fst, .ghw) into session memory and set it as active.",
            json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to capture or waveform file." }
                }
            }),
        ),
        tool(
            "capture_list",
            "List all captures currently held in session memory with their captureIds and metadata.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "capture_close",
            "Drop a capture from session memory to free RAM.",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." }
                }
            }),
        ),
        tool(
            "capture_save",
            "Save or export an in-memory capture (or slice of it) to .hsync, .dsl, .csv, .vcd, .fst, .sr or .bin.",
            json!({
                "type": "object",
                "required": ["outPath"],
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "outPath": { "type": "string", "description": "Destination file path." },
                    "format": { "type": "string", "enum": ["hsync", "dsl", "csv", "vcd", "fst", "sr", "bin"] },
                    "channels": { "type": "string", "description": "Optional channel subset (e.g. '0-3' or 'SCL,SDA')." },
                    "from": { "type": "string", "description": "Start time/sample (e.g. '10ms', 't-100us', '@0')." },
                    "to": { "type": "string", "description": "End time/sample (e.g. '20ms', 't+500us', 'end')." },
                    "everySample": { "type": "boolean", "description": "CSV only: emit every sample instead of transitions only." }
                }
            }),
        ),
        tool(
            "capture_inspect",
            "L0 signal triage: channel activity states, edge counts, duty cycles, pulse/frequency/baud estimates, activity burst intervals, analog ranges and heuristic hints.",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "channels": { "type": "string", "description": "Channel subset (e.g. '0-7' or 'SCL,SDA')." },
                    "from": { "type": "string", "description": "Start position." },
                    "to": { "type": "string", "description": "End position." },
                    "burstGap": { "type": "string", "description": "Idle gap splitting bursts (e.g. '100us' or '@2000')." },
                    "maxBursts": { "type": "integer", "minimum": 1, "description": "Max bursts per channel (default 32)." }
                }
            }),
        ),
        tool(
            "decode_set",
            "Attach or replace protocol decoder pipelines on an in-memory capture using shorthand (e.g. 'spi(clk=0,cs=1,mosi=2,miso=3) | spi-nor') or JSON, wait for decoding, and return L1 summaries.",
            json!({
                "type": "object",
                "required": ["decoders"],
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "decoders": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of shorthand pipeline strings or JSON DecoderEntry strings."
                    },
                    "errorLimit": { "type": "integer", "minimum": 0, "description": "Max sample errors per stream (default 10)." }
                }
            }),
        ),
        tool(
            "decode_summary",
            "L1 decode overview: event counts by kind and role, activity spans, gaps, error counts and leading errors for every decoder attached to the capture.",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "errorLimit": { "type": "integer", "minimum": 0, "description": "Max leading error rows per stream (default 10)." }
                }
            }),
        ),
        tool(
            "decode_query",
            "L2 decoded event retrieval: compact protocol transcript (default, 5-10x fewer tokens) or paginated raw rows, with structured filtering by stream, time window, kind, role, errorsOnly, field predicates (`where`) and search query.",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "stream": { "type": "string", "description": "Restrict to exposed stream name (e.g. 'i2c', 'spi', 'uart')." },
                    "view": { "type": "string", "enum": ["transcript", "rows"], "description": "Output view (default 'transcript')." },
                    "from": { "type": "string", "description": "Start time/sample." },
                    "to": { "type": "string", "description": "End time/sample." },
                    "kinds": { "type": "array", "items": { "type": "string" }, "description": "Filter by event kind." },
                    "roles": { "type": "array", "items": { "type": "string" }, "description": "Filter by role (error, data, address, command, framing, check, handshake, control, line)." },
                    "errorsOnly": { "type": "boolean", "description": "Shorthand for roles=['error']." },
                    "where": { "type": "array", "items": { "type": "string" }, "description": "Field predicates (e.g. 'address=0x50', 'value>=128', 'reason~=nack')." },
                    "search": { "type": "string", "description": "Needle token/byte-sequence search (e.g. '0x4F 0x32')." },
                    "offset": { "type": "integer", "minimum": 0, "description": "Row offset (default 0)." },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max lines/rows returned (default 50)." }
                }
            }),
        ),
        tool(
            "capture_transitions",
            "L3 lossless edge table: every sample where any selected channel changes level inside [from, to).",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string" },
                    "channels": { "type": "string", "description": "Channels to include (default: all)." },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max rows (default 100)." }
                }
            }),
        ),
        tool(
            "capture_wave",
            "L3 Unicode timing diagram (high=▔ low=▁ rise=╱ fall=╲ multi-edge=▓) for visual phase and alignment checks.",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string" },
                    "channels": { "type": "string", "description": "Channels to render (default: all)." },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "width": { "type": "integer", "minimum": 16, "maximum": 240, "description": "Columns (default 80; never more than one column per sample)." }
                }
            }),
        ),
        tool(
            "capture_measure",
            "L3 precision timing measurements: pulse width/frequency at a point (a pulse cut off by the capture start or end is marked truncated and has no period), edge counts in a window, narrow-pulse glitch scan, or cross-channel edge-to-edge deltas.",
            json!({
                "type": "object",
                "required": ["mode"],
                "properties": {
                    "captureId": { "type": "string" },
                    "mode": { "type": "string", "enum": ["pulse", "edges", "glitches", "delta"] },
                    "channel": { "type": "string", "description": "Channel for mode=pulse or mode=glitches." },
                    "channels": { "type": "string", "description": "Channel list for mode=edges." },
                    "at": { "type": "string", "description": "Position for mode=pulse (e.g. '1.5ms', '@100', 't+10us')." },
                    "maxWidth": { "type": "string", "description": "Max glitch pulse width for mode=glitches (e.g. '200ns', '@4')." },
                    "delta": { "type": "string", "description": "Spec for mode=delta (e.g. 'CS:fall..CLK:rise')." },
                    "maxDelta": { "type": "string", "description": "Optional max delay window for mode=delta." },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max hits (default 50)." }
                }
            }),
        ),
        tool(
            "capture_search",
            "Search raw logic/edge patterns (`pattern`, e.g. 'D0=R D1=1') or decoded protocol events (`query`, e.g. '0x4F address').",
            json!({
                "type": "object",
                "properties": {
                    "captureId": { "type": "string" },
                    "pattern": { "type": "string", "description": "Raw level/edge pattern (e.g. 'D0=R D1=1')." },
                    "query": { "type": "string", "description": "Decoded event search query." },
                    "from": { "type": "string" },
                    "to": { "type": "string" },
                    "reverse": { "type": "boolean" },
                    "limit": { "type": "integer", "minimum": 1, "description": "Max hits (default 50)." }
                }
            }),
        ),
        tool(
            "capture_diff",
            "Compare two in-memory captures (beforeCaptureId vs afterCaptureId) across signal metrics (activity, edges, frequency) and decoded transcripts (first divergence).",
            json!({
                "type": "object",
                "required": ["beforeCaptureId", "afterCaptureId"],
                "properties": {
                    "beforeCaptureId": { "type": "string", "description": "Baseline captureId." },
                    "afterCaptureId": { "type": "string", "description": "Comparison captureId." },
                    "channels": { "type": "string", "description": "Optional channel subset." },
                    "streams": { "type": "array", "items": { "type": "string" }, "description": "Optional exposed stream filter." },
                    "context": { "type": "integer", "minimum": 0, "description": "Context transcript lines before first divergence (default 2)." }
                }
            }),
        ),
        tool(
            "capture_assert",
            "Evaluate declarative assertions (noErrors, minEvents, maxEvents, expectEvent, forbidEvent, frequencyRange, channelActivity, noGlitches, deltaBound) against an in-memory capture.",
            json!({
                "type": "object",
                "required": ["assertions"],
                "properties": {
                    "captureId": { "type": "string", "description": "Capture handle (defaults to active capture)." },
                    "assertions": {
                        "type": "array",
                        "description": "Array of assertion objects tagged by 'kind'; field names are camelCase and unknown fields are rejected.",
                        "items": assertion_schema()
                    }
                }
            }),
        ),
    ]
}

/// One assertion of `capture_assert`: an object per `kind` with its own fields, as
/// `AssertionSpec` reads them.
fn assertion_schema() -> Value {
    let string = json!({ "type": "string" });
    let kind = |name: &str, required: &[&str], props: Value| {
        let mut properties = json!({ "kind": { "const": name } });
        if let (Some(all), Some(extra)) = (properties.as_object_mut(), props.as_object()) {
            all.extend(extra.clone());
        }
        let mut required: Vec<&str> = required.to_vec();
        required.insert(0, "kind");
        json!({
            "type": "object",
            "required": required,
            "properties": properties,
            "additionalProperties": false,
        })
    };
    json!({
        "type": "object",
        "oneOf": [
            kind("noErrors", &[], json!({ "stream": string })),
            kind("minEvents", &["stream", "min"], json!({ "stream": string, "min": { "type": "integer", "minimum": 0 } })),
            kind("maxEvents", &["stream", "max"], json!({ "stream": string, "max": { "type": "integer", "minimum": 0 } })),
            kind("expectEvent", &["query"], json!({ "stream": string, "query": string })),
            kind("forbidEvent", &["query"], json!({ "stream": string, "query": string })),
            kind("frequencyRange", &["channel", "minHz", "maxHz"], json!({ "channel": string, "minHz": { "type": "number" }, "maxHz": { "type": "number" } })),
            kind("channelActivity", &["channel", "expected"], json!({ "channel": string, "expected": { "enum": ["active", "constantHigh", "constantLow", "empty"] } })),
            kind("noGlitches", &["channel", "maxWidth"], json!({ "channel": string, "maxWidth": { "type": "string", "description": "Widest pulse counted as a glitch, e.g. '200ns'." } })),
            kind("deltaBound", &["delta", "min", "max"], json!({ "delta": { "type": "string", "description": "e.g. 'CS:fall..CLK:rise'." }, "min": string, "max": string })),
        ]
    })
}

fn tool(name: &str, description: &str, mut input_schema: Value) -> Value {
    // Every tool rejects parameters it does not declare (see `check_arguments`).
    if let Some(schema) = input_schema.as_object_mut() {
        schema
            .entry("additionalProperties")
            .or_insert(Value::Bool(false));
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

fn capture_schema(include_one_shot: bool) -> Value {
    let mut props = serde_json::Map::new();
    props.insert(
        "device".into(),
        json!({ "type": "string", "description": "Device ID or substring (uses open device if omitted)." }),
    );
    props.insert(
        "demo".into(),
        json!({ "type": "boolean", "description": "Use virtual-demo device." }),
    );
    props.insert(
        "channels".into(),
        json!({ "type": "string", "description": "Channels to enable (e.g. '0-7', 'D0,D1,D4-D7')." }),
    );
    props.insert(
        "analog".into(),
        json!({ "type": "string", "description": "Analog inputs to enable (e.g. '0,1')." }),
    );
    props.insert(
        "names".into(),
        json!({ "type": "object", "additionalProperties": { "type": "string" }, "description": "Map of channel index/token to name, e.g. {\"0\": \"SCL\", \"1\": \"SDA\"}." }),
    );
    props.insert(
        "rate".into(),
        json!({ "type": "string", "description": "Sample rate (e.g. '25MHz', '400kHz')." }),
    );
    props.insert(
        "duration".into(),
        json!({ "type": "string", "description": "Capture duration (e.g. '100ms'). Mutually exclusive with samples." }),
    );
    props.insert(
        "samples".into(),
        json!({ "type": "string", "description": "Exact sample count (e.g. '4096', '1M'). Mutually exclusive with duration." }),
    );
    props.insert(
        "mode".into(),
        json!({ "type": "string", "description": "Hardware operation mode ('buffer' or 'stream')." }),
    );
    props.insert(
        "threshold".into(),
        json!({ "type": "string", "description": "Input threshold voltage (e.g. '1.8', '3.3')." }),
    );
    props.insert(
        "options".into(),
        json!({ "type": "object", "additionalProperties": { "type": ["string", "number", "boolean"] }, "description": "Raw device options (e.g. {\"pattern\": \"counter\", \"rle\": true})." }),
    );
    props.insert(
        "trigger".into(),
        json!({ "type": "string", "description": "Simple trigger spec (e.g. 'D0=R,D1=1' or 'CS=F')." }),
    );
    props.insert(
        "triggerPos".into(),
        json!({ "type": "integer", "minimum": 0, "maximum": 90, "description": "Pre-trigger share in percent (default 10)." }),
    );
    props.insert(
        "instant".into(),
        json!({ "type": "boolean", "description": "Start immediately and ignore triggers." }),
    );
    props.insert(
        "maxMemory".into(),
        json!({ "type": "string", "description": "RAM guardrail for the new capture plus every capture held in the session (default '512M'); capture_close frees memory." }),
    );
    if include_one_shot {
        props.insert(
            "dryRun".into(),
            json!({ "type": "boolean", "description": "Validate config and return memory estimate without capturing." }),
        );
        props.insert(
            "triggerTimeout".into(),
            json!({ "type": "string", "description": "Max wait for trigger before aborting (default '10s')." }),
        );
        props.insert(
            "timeout".into(),
            json!({ "type": "string", "description": "Max total wall-clock capture time (default: the requested length x1.5, plus triggerTimeout when armed, plus 10s; at least '60s')." }),
        );
        props.insert(
            "fallbackInstant".into(),
            json!({ "type": "boolean", "description": "On trigger timeout, take a short instant snapshot to inspect idle levels." }),
        );
        props.insert(
            "exec".into(),
            json!({ "type": "string", "description": "Shell command executed once capture is armed/started (stdin is empty)." }),
        );
        props.insert(
            "execGrace".into(),
            json!({ "type": "string", "description": "How long exec may keep running after the capture ends before it is killed (default '10s')." }),
        );
        props.insert(
            "outPath".into(),
            json!({ "type": "string", "description": "Optional output file path (.hsync/.dsl/.csv/.vcd/.fst/.sr/.bin)." }),
        );
        props.insert(
            "decoders".into(),
            json!({ "type": "array", "items": { "type": "string" }, "description": "Decoder pipelines to attach immediately." }),
        );
        props.insert(
            "inspect".into(),
            json!({ "type": "boolean", "description": "Include L0 inspect profile in response." }),
        );
        props.insert(
            "stopOnError".into(),
            json!({ "type": "boolean", "description": "Software protocol trigger: stop live capture once any decoder reports an error." }),
        );
        props.insert(
            "stopOnEvent".into(),
            json!({ "type": "string", "description": "Software protocol trigger: stop live capture once a decoded event matches this query." }),
        );
        props.insert(
            "stopWhere".into(),
            json!({ "type": "array", "items": { "type": "string" }, "description": "Structured field filters for software protocol trigger (e.g. 'address=0x62')." }),
        );
        props.insert(
            "stopAfterEvents".into(),
            json!({ "type": "integer", "minimum": 1, "description": "Stop live capture at a stream's Nth decoded event, or at its Nth event matching stopOnEvent/stopWhere when either is given." }),
        );
        props.insert(
            "stopStream".into(),
            json!({ "type": "string", "description": "Restrict software protocol trigger to this exposed stream, or to the streams of the decoder with this label." }),
        );
        props.insert(
            "postTrigger".into(),
            json!({ "type": "string", "description": "Trailing capture duration after protocol trigger hits (e.g. '5ms')." }),
        );
    }
    json!({
        "type": "object",
        "properties": props,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_rejects_undeclared_parameters() {
        for tool in tools() {
            assert_eq!(
                tool["inputSchema"]["additionalProperties"],
                Value::Bool(false),
                "{}",
                tool["name"]
            );
        }
    }

    #[test]
    fn misspelled_or_mistyped_arguments_are_usage_errors() {
        let unknown = check_arguments("capture", &json!({ "sampleRate": "1MHz" }))
            .expect_err("unknown parameter");
        assert_eq!(unknown.code(), "cli.usage");
        assert!(unknown.message().contains("sampleRate"));
        assert!(unknown.hint().is_some_and(|h| h.contains("rate")));

        let numeric = check_arguments("capture", &json!({ "samples": 4096 }))
            .expect_err("a number where a string is declared");
        assert!(numeric.message().contains("'samples' must be string"));
        assert!(check_arguments("capture", &json!({ "inspect": "true" })).is_err());
        assert!(check_arguments("capture_close", &json!({ "captureId": 1 })).is_err());
        assert!(check_arguments("decode_set", &json!({ "decoders": [1] })).is_err());
        assert!(check_arguments("decode_query", &json!({ "view": "row" })).is_err());
        assert!(check_arguments("decode_query", &json!({ "offset": -1 })).is_err());
        assert!(check_arguments("capture_wave", &json!({ "width": 12.5 })).is_err());
    }

    #[test]
    fn out_of_range_and_missing_required_arguments_are_usage_errors() {
        let pos = check_arguments("capture", &json!({ "triggerPos": 300 }))
            .expect_err("beyond the maximum");
        assert!(pos.message().contains("at most 90"));
        let missing = check_arguments("catalog_show", &json!({})).expect_err("required parameter");
        assert!(missing.message().contains("protocol"));
        assert!(check_arguments("catalog_show", &json!({ "protocol": null })).is_err());
    }

    #[test]
    fn declared_arguments_and_nulls_pass() {
        check_arguments(
            "capture",
            &json!({
                "demo": true,
                "rate": "1MHz",
                "samples": "4096",
                "triggerPos": 50,
                "names": { "0": "CLK" },
                "options": { "pattern": "counter", "rle": true, "depth": 4 },
                "decoders": ["i2c(scl=0,sda=1)"],
                "outPath": null,
            }),
        )
        .expect("valid arguments");
        assert!(check_arguments("capture", &json!({ "names": { "0": 1 } })).is_err());
        check_arguments("no_such_tool", &json!({ "anything": 1 }))
            .expect("unknown tools are left to the dispatcher");
    }
}
