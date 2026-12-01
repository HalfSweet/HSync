//! `hsync-cli mcp`: stateful Model Context Protocol (MCP) server over stdio JSON-RPC 2.0.
//!
//! Keeps an open logic analyzer (preserving firmware/bitstream state across captures) and an
//! in-memory registry of captures across multi-turn agent tool calls, including two-phase
//! arm-then-act (`capture_arm` -> DUT stimulus -> `capture_collect`).

mod schema;
mod session;

use std::collections::HashSet;
use std::io::{self, BufRead, BufWriter, Write};
use std::sync::Arc;

use crossbeam_channel::Receiver;
use parking_lot::Mutex;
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
    let cancelled = CancelledRequests::default();
    let lines = spawn_reader(io::BufReader::new(io::stdin()), cancelled.clone());
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    let mut session = McpSession::new(resources.clone(), cancelled);
    serve(&lines, &mut writer, &mut session)
}

/// The ids of requests the client cancelled with `notifications/cancelled`. The stdin reader
/// notes them as soon as the notification arrives, so that a tool still running (a capture)
/// sees it; the notification is forgotten once the message loop reaches it in turn.
#[derive(Clone, Default)]
pub struct CancelledRequests(Arc<Mutex<HashSet<String>>>);

impl CancelledRequests {
    /// Whether the client cancelled request `id`.
    pub fn contains(&self, id: &Value) -> bool {
        request_key(id).is_some_and(|key| self.0.lock().contains(&key))
    }

    fn forget(&self, id: &Value) {
        if let Some(key) = request_key(id) {
            self.0.lock().remove(&key);
        }
    }

    /// Notes the requests the message `line` (one message or a batch) cancels.
    fn note(&self, line: &[u8]) {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let messages = match &message {
            Value::Array(items) => items.iter().collect(),
            other => vec![other],
        };
        for msg in messages {
            if msg.get("id").is_none()
                && msg.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
                && let Some(key) = msg
                    .get("params")
                    .and_then(|p| p.get("requestId"))
                    .and_then(request_key)
            {
                self.0.lock().insert(key);
            }
        }
    }
}

/// A request id as a set key; JSON-RPC ids are strings or integers.
fn request_key(id: &Value) -> Option<String> {
    match id {
        Value::String(_) | Value::Number(_) => Some(id.to_string()),
        _ => None,
    }
}

/// Reads `reader` line by line on its own thread, noting cancellations as they arrive, and
/// passes the lines on. The channel closes at the end of input; a read error is passed on.
fn spawn_reader<R: BufRead + Send + 'static>(
    mut reader: R,
    cancelled: CancelledRequests,
) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::spawn(move || {
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    cancelled.note(&line);
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
    });
    rx
}

/// Core JSON-RPC 2.0 transport loop over the lines [`spawn_reader`] passes on.
fn serve<W: Write>(
    lines: &Receiver<io::Result<Vec<u8>>>,
    writer: &mut W,
    session: &mut McpSession,
) -> Result<(), CliError> {
    for line in lines {
        let line = line?;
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
        // A cancellation without a requestId names nothing to cancel.
        if method == "notifications/cancelled"
            && let Some(cancel_id) = params.get("requestId")
        {
            session.request_cancelled(cancel_id);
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

    // The client gave up on a cancelled request: it gets no response (MCP cancellation).
    if session.is_cancelled(&req_id) {
        return None;
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellations_are_noted_from_single_and_batched_messages() {
        let cancelled = CancelledRequests::default();
        cancelled.note(
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}"#,
        );
        cancelled.note(
            br#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"abc"}}]"#,
        );
        assert!(cancelled.contains(&json!(7)));
        assert!(cancelled.contains(&json!("abc")));
        assert!(!cancelled.contains(&json!("7")), "ids keep their type");
        cancelled.forget(&json!(7));
        assert!(!cancelled.contains(&json!(7)));
    }

    #[test]
    fn cancellations_without_a_request_id_name_nothing() {
        let cancelled = CancelledRequests::default();
        cancelled.note(br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}"#);
        cancelled.note(
            br#"{"jsonrpc":"2.0","id":3,"method":"notifications/cancelled","params":{"requestId":3}}"#,
        );
        cancelled.note(b"\xff not json");
        assert!(cancelled.0.lock().is_empty());
    }
}
