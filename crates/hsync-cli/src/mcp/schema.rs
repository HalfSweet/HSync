//! MCP tool definitions (`tools/list`) with JSON Schema `inputSchema` for every stateful
//! HSync tool.

use serde_json::{Value, json};

/// Returns the complete MCP `tools` array advertised by `tools/list`.
pub fn tools_list() -> Vec<Value> {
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
            "Hot-load a compiled uiharu TypeScript DSL IR JSON module into the MCP session for current and future captures.",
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
                    "triggerTimeout": { "type": "string", "description": "Max time to wait for trigger (e.g. '10s', '500ms'; default '10s')." },
                    "timeout": { "type": "string", "description": "Max total wall-clock wait time (default '60s')." },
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
                    "width": { "type": "integer", "minimum": 16, "maximum": 240, "description": "Columns (default 80)." }
                }
            }),
        ),
        tool(
            "capture_measure",
            "L3 precision timing measurements: pulse width/frequency at a point, edge counts in a window, narrow-pulse glitch scan, or cross-channel edge-to-edge deltas.",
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
                        "description": "Array of AssertionSpec objects (tagged by 'kind').",
                        "items": { "type": "object" }
                    }
                }
            }),
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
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
        json!({ "type": "object", "additionalProperties": { "type": "string" }, "description": "Raw device options (e.g. {\"pattern\": \"counter\", \"rle\": \"true\"})." }),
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
        json!({ "type": "string", "description": "RAM guardrail (default '512M')." }),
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
            json!({ "type": "string", "description": "Max total wall-clock capture time (default '60s')." }),
        );
        props.insert(
            "fallbackInstant".into(),
            json!({ "type": "boolean", "description": "On trigger timeout, take a short instant snapshot to inspect idle levels." }),
        );
        props.insert(
            "exec".into(),
            json!({ "type": "string", "description": "Shell command executed once capture is armed/started." }),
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
            json!({ "type": "integer", "minimum": 1, "description": "Stop live capture once a matching decoded stream reaches N events." }),
        );
        props.insert(
            "stopStream".into(),
            json!({ "type": "string", "description": "Restrict software protocol trigger to this exposed stream." }),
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
