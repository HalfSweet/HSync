//! `hsync-cli mcp`: stateful Model Context Protocol (MCP) server over stdio JSON-RPC 2.0.
//!
//! Keeps an open logic analyzer (preserving firmware/bitstream state across captures) and an
//! in-memory registry of captures across multi-turn agent tool calls, including two-phase
//! arm-then-act (`capture_arm` -> DUT stimulus -> `capture_collect`).

mod schema;
mod session;

use std::io::{self, BufRead, BufWriter, Write};

use serde_json::{Value, json};

use crate::args::Args;
use crate::error::CliError;
use crate::resources::Resources;
use session::McpSession;

const SUPPORTED_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];
const SKILL_MD: &str = include_str!("../../../../skills/hsync-cli/SKILL.md");
const CLI_DOCS_MD: &str = include_str!("../../../../docs/cli.md");

const SERVER_INSTRUCTIONS: &str = "\
HSync MCP server for logic analyzer capture and protocol decoding.
Follow progressive disclosure to minimize tokens:
1. doctor / devices_list / device_open (keeps hardware open & firmware resident)
2. capture or two-phase capture_arm -> stimulate DUT -> capture_collect (saves captureId in memory)
3. capture_inspect (L0 channel profile, bursts, frequency/baud hints)
4. catalog_list / catalog_show + decode_set / decode_summary (L1 event & error overview)
5. decode_query (L2 compact transcript or filtered rows)
6. capture_transitions / capture_wave / capture_measure (L3 raw timing & phase debugging)";

pub const USAGE: &str = "\
hsync-cli mcp [--firmware-dir <dir>] [--demo-file <file>]

  Starts a stateful Model Context Protocol (MCP) server on stdin/stdout using
  newline-delimited JSON-RPC 2.0. All diagnostics are written to stderr.
";

/// Runs the stdio MCP server loop until stdin closes.
pub fn run(args: &Args, resources: &Resources) -> Result<(), CliError> {
    args.only(&[])?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut session = McpSession::new(resources.clone());
    serve(&mut reader, &mut writer, &mut session)
}

/// Core JSON-RPC 2.0 stdio transport loop (factored for direct unit testing as well as stdio).
pub fn serve<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    session: &mut McpSession,
) -> Result<(), CliError> {
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes = reader.read_until(b'\n', &mut line)?;
        if bytes == 0 {
            break;
        }
        // A line that is not UTF-8 gets a parse error like any other malformed message
        // instead of ending the session and losing its captures.
        let response = match std::str::from_utf8(&line) {
            Ok(text) if text.trim().is_empty() => continue,
            Ok(text) => handle_message(text.trim(), session),
            Err(err) => Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {err}"),
            )),
        };
        if let Some(reply) = response {
            write_message(writer, &reply)?;
        }
    }
    Ok(())
}

/// Writes one JSON-RPC message as a line and flushes it. A failed write (the client went
/// away) ends the session with an error.
fn write_message<W: Write>(writer: &mut W, message: &Value) -> Result<(), CliError> {
    serde_json::to_writer(&mut *writer, message)
        .map_err(|e| CliError::runtime("mcp.serialize", e.to_string(), false, None))?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn handle_message(raw: &str, session: &mut McpSession) -> Option<Value> {
    let msg: Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(err) => {
            return Some(jsonrpc_error(
                Value::Null,
                -32700,
                &format!("Parse error: {err}"),
            ));
        }
    };

    match msg {
        Value::Object(_) => handle_single(msg, session),
        Value::Array(items) => {
            if items.is_empty() {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: empty batch",
                ));
            }
            let replies: Vec<Value> = items
                .into_iter()
                .filter_map(|item| handle_single(item, session))
                .collect();
            if replies.is_empty() {
                None
            } else {
                Some(Value::Array(replies))
            }
        }
        _ => Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON object or batch array",
        )),
    }
}

fn handle_single(msg: Value, session: &mut McpSession) -> Option<Value> {
    if !msg.is_object() {
        return Some(jsonrpc_error(
            Value::Null,
            -32600,
            "Invalid Request: batch element must be a JSON object",
        ));
    }
    let id = msg.get("id").cloned();
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // Ignore client responses or malformed notifications without an id.
        return id.map(|id| jsonrpc_error(id, -32600, "Invalid Request: missing method"));
    };

    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    // Notifications (no `id`) must never receive a JSON-RPC response.
    let Some(req_id) = id else {
        if method == "notifications/cancelled" {
            let cancel_id = params.get("requestId");
            session.cancel_armed_if_matching(cancel_id);
        }
        return None;
    };

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": schema::tools_list() })),
        "tools/call" => handle_tool_call(&req_id, &params, session),
        "resources/list" => Ok(handle_resources_list()),
        "resources/read" => handle_resources_read(&params),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    Some(match result {
        Ok(value) => json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": value,
        }),
        Err((code, message)) => jsonrpc_error(req_id, code, &message),
    })
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(SUPPORTED_VERSIONS[0]);
    let version = if SUPPORTED_VERSIONS.contains(&requested) {
        requested
    } else {
        SUPPORTED_VERSIONS[0]
    };
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "subscribe": false, "listChanged": false },
        },
        "serverInfo": {
            "name": "hsync-mcp",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": SERVER_INSTRUCTIONS,
    })
}

fn handle_tool_call(
    req_id: &Value,
    params: &Value,
    session: &mut McpSession,
) -> Result<Value, (i32, String)> {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err((-32602, "tools/call requires string parameter 'name'".into()));
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(obj @ Value::Object(_)) => obj.clone(),
        Some(_) => {
            return Err((
                -32602,
                "tools/call 'arguments' must be a JSON object".into(),
            ));
        }
    };

    session.set_current_request_id(Some(req_id.clone()));
    let outcome = session.call_tool(name, &arguments);
    session.set_current_request_id(None);

    match outcome {
        Ok(payload) => {
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": payload,
                "isError": false,
            }))
        }
        Err(err) => {
            let envelope = json!({ "error": err });
            let text =
                serde_json::to_string_pretty(&envelope).unwrap_or_else(|_| envelope.to_string());
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": envelope,
                "isError": true,
            }))
        }
    }
}

fn handle_resources_list() -> Value {
    json!({
        "resources": [
            {
                "uri": "hsync://skill/hsync-cli",
                "name": "HSync Agent Debugging Playbook",
                "description": "Best practices for progressive-disclosure logic analyzer capture and protocol debugging with HSync.",
                "mimeType": "text/markdown",
            },
            {
                "uri": "hsync://docs/cli",
                "name": "HSync CLI & Pipeline Reference",
                "description": "Complete reference for unit/time syntax, shorthand decoder chains, --where predicates and exit codes.",
                "mimeType": "text/markdown",
            },
        ]
    })
}

fn handle_resources_read(params: &Value) -> Result<Value, (i32, String)> {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return Err((
            -32602,
            "resources/read requires string parameter 'uri'".into(),
        ));
    };
    let text = match uri {
        "hsync://skill/hsync-cli" => SKILL_MD,
        "hsync://docs/cli" => CLI_DOCS_MD,
        other => return Err((-32602, format!("Unknown resource URI: {other}"))),
    };
    Ok(json!({
        "contents": [{
            "uri": uri,
            "mimeType": "text/markdown",
            "text": text,
        }]
    }))
}
