//! End-to-end stdio JSON-RPC 2.0 integration tests for `hsync-cli mcp`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn cli_bin() -> &'static str {
    env!("CARGO_BIN_EXE_hsync-cli")
}

fn demo_protocol_dsl() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("src-tauri")
        .join("resources")
        .join("demo")
        .join("protocol.dsl")
}

fn temp_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "hsync-mcp-test-{}-{nanos}-{name}",
        std::process::id()
    ))
}

/// The compiled UART decoder module renamed `uartcopy`, so that it names no built-in decoder;
/// prepared by `pnpm dsl:generate`.
fn renamed_uart_module(path: &Path) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../uiharu/dsl/ir/uart.json");
    let text = std::fs::read_to_string(&source).unwrap_or_else(|err| {
        panic!(
            "{} is missing ({err}); run `pnpm dsl:generate` before Cargo tests",
            source.display()
        )
    });
    let mut module: Value = serde_json::from_str(&text).expect("module JSON");
    module["name"] = json!("uartcopy");
    std::fs::write(path, module.to_string()).expect("write module");
}

/// A demo capture of the counter pattern: 4096 samples at 1 MHz on channels 0-3.
fn counter_capture() -> Value {
    json!({
        "demo": true,
        "options": { "pattern": "counter" },
        "rate": "1MHz",
        "samples": "4096",
        "channels": "0-3",
    })
}

fn with(mut base: Value, extra: Value) -> Value {
    let map = base.as_object_mut().expect("object");
    for (k, v) in extra.as_object().expect("object") {
        map.insert(k.clone(), v.clone());
    }
    base
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn() -> Self {
        let mut child = Command::new(cli_bin())
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawns hsync-cli mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").expect("write notification");
        self.stdin.flush().expect("flush");
    }

    /// Sends a request without waiting for its response; returns its id.
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{msg}").expect("write request");
        self.stdin.flush().expect("flush");
        id
    }

    /// Reads the next message the server sends.
    fn read_message(&mut self) -> Value {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "unexpected EOF from MCP server");
        serde_json::from_str(line.trim()).expect("valid JSON-RPC response")
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        let parsed = self.read_message();
        assert_eq!(parsed["id"], id);
        parsed
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        assert!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC error: {resp}"
        );
        resp["result"].clone()
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_handshake_tools_resources_and_progressive_analysis_flow() {
    let mut client = McpClient::spawn();

    // 1. Initialize & list tools/resources
    let init = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "0.1.0" },
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "hsync-mcp");
    client.send_notification("notifications/initialized", json!({}));

    let tools_resp = client.request("tools/list", json!({}));
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.len() >= 20);
    assert!(tools.iter().any(|t| t["name"] == "capture_arm"));
    assert!(tools.iter().any(|t| t["name"] == "capture_collect"));

    let res_resp = client.request("resources/list", json!({}));
    assert!(
        res_resp["result"]["resources"]
            .as_array()
            .expect("resources")
            .iter()
            .any(|r| r["uri"] == "hsync://skill/hsync-cli")
    );
    let skill = client.request(
        "resources/read",
        json!({ "uri": "hsync://skill/hsync-cli" }),
    );
    assert!(
        skill["result"]["contents"][0]["text"]
            .as_str()
            .expect("skill text")
            .contains("hsync-cli")
    );

    // 2. Open protocol.dsl into session memory and run L0 -> L1 -> L2 -> L3 without reloading disk
    let dsl = demo_protocol_dsl();
    let opened = client.call_tool(
        "capture_open",
        json!({ "path": dsl.to_str().expect("utf8") }),
    );
    assert_eq!(opened["isError"], false);
    let cap_id = opened["structuredContent"]["captureId"]
        .as_str()
        .expect("captureId")
        .to_owned();

    // L0 inspect (uses active capture when captureId omitted)
    let inspected = client.call_tool("capture_inspect", json!({}));
    assert_eq!(inspected["isError"], false);
    assert_eq!(inspected["structuredContent"]["captureId"], cap_id);
    assert!(
        inspected["structuredContent"]["channels"]
            .as_array()
            .expect("channels")
            .len()
            >= 16
    );

    // L1 decode_summary
    let summary = client.call_tool("decode_summary", json!({ "captureId": cap_id }));
    assert_eq!(summary["isError"], false);
    assert!(
        !summary["structuredContent"]["decoders"]
            .as_array()
            .expect("decoders")
            .is_empty()
    );

    // L2 decode_query transcript on i2c stream
    let query = client.call_tool(
        "decode_query",
        json!({
            "stream": "i2c",
            "view": "transcript",
            "limit": 4,
        }),
    );
    assert_eq!(query["isError"], false);
    let lines = query["structuredContent"]["streams"][0]["transcript"]
        .as_array()
        .expect("transcript lines");
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["text"], "W 0x62: 04");
    assert_eq!(lines[1]["text"], "R 0x62: 4F!NACK");

    // L3 wave & measure
    let wave = client.call_tool(
        "capture_wave",
        json!({
            "channels": "0,1",
            "from": "0",
            "to": "@4000",
            "width": 32,
        }),
    );
    assert_eq!(wave["isError"], false);
    assert_eq!(
        wave["structuredContent"]["channels"][0]["waveform"]
            .as_str()
            .expect("waveform")
            .chars()
            .count(),
        32
    );

    let closed = client.call_tool("capture_close", json!({ "captureId": cap_id }));
    assert_eq!(closed["isError"], false);
    assert_eq!(closed["structuredContent"]["closed"], cap_id);
}

#[test]
fn mcp_persistent_device_and_two_phase_arm_collect() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    // Open virtual-demo once; subsequent captures reuse the open device.
    let opened = client.call_tool("device_open", json!({ "demo": true }));
    assert_eq!(opened["isError"], false);
    assert_eq!(
        opened["structuredContent"]["info"]["driver"],
        "virtual-demo"
    );

    // Two-phase arm -> collect flow
    let armed = client.call_tool(
        "capture_arm",
        json!({
            "options": { "pattern": "counter" },
            "rate": "1MHz",
            "samples": "4096",
            "channels": "0-3",
            "names": { "0": "CLK" },
            "trigger": "CLK=R",
        }),
    );
    assert_eq!(armed["isError"], false);
    assert_eq!(armed["structuredContent"]["armed"], true);

    let collected = client.call_tool(
        "capture_collect",
        json!({
            "triggerTimeout": "5s",
            "inspect": true,
        }),
    );
    assert_eq!(collected["isError"], false);
    assert_eq!(collected["structuredContent"]["triggered"], true);
    assert_eq!(collected["structuredContent"]["sampleCount"], 4096);
    assert!(collected["structuredContent"]["captureId"].is_string());
    assert!(collected["structuredContent"]["inspect"]["channels"].is_array());

    // Error handling: tool errors return isError=true with structured hint
    let bad = client.call_tool("catalog_show", json!({ "protocol": "nonexistent-proto" }));
    assert_eq!(bad["isError"], true);
    assert_eq!(
        bad["structuredContent"]["error"]["code"],
        "cli.unknownDecoder"
    );
    assert!(bad["structuredContent"]["error"]["hint"].is_string());

    let closed = client.call_tool("device_close", json!({}));
    assert_eq!(closed["isError"], false);
    assert_eq!(closed["structuredContent"]["closed"], "virtual-demo");
}

#[test]
fn mcp_batch_strict_validation_and_recoverable_arm_collect() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    // 1. JSON-RPC 2.0 batch request returns a matching response array.
    let batch = json!([
        { "jsonrpc": "2.0", "id": 100, "method": "ping", "params": {} },
        { "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} },
        { "jsonrpc": "2.0", "id": 101, "method": "ping", "params": {} }
    ]);
    writeln!(client.stdin, "{batch}").expect("write batch");
    client.stdin.flush().expect("flush");
    let mut line = String::new();
    client.stdout.read_line(&mut line).expect("read batch");
    let parsed: Value = serde_json::from_str(line.trim()).expect("valid batch json");
    let arr = parsed.as_array().expect("batch array response");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], 100);
    assert_eq!(arr[1]["id"], 101);

    // 2. Non-object tools/call arguments returns JSON-RPC -32602.
    let bad_args = client.request(
        "tools/call",
        json!({ "name": "doctor", "arguments": "not-an-object" }),
    );
    assert_eq!(bad_args["error"]["code"], -32602);

    // 3. Invalid capture_collect parameters must NOT orphan/drop the armed capture.
    let _ = client.call_tool("device_open", json!({ "demo": true }));
    let armed = client.call_tool(
        "capture_arm",
        json!({
            "options": { "pattern": "counter" },
            "rate": "1MHz",
            "samples": "4096",
            "channels": "0-3",
        }),
    );
    assert_eq!(armed["isError"], false);

    let bad_collect = client.call_tool("capture_collect", json!({ "triggerTimeout": "bogus" }));
    assert_eq!(bad_collect["isError"], true);

    // Subsequent valid collect must still succeed on the same armed job.
    let ok_collect = client.call_tool("capture_collect", json!({ "timeout": "5s" }));
    assert_eq!(ok_collect["isError"], false);
    assert_eq!(ok_collect["structuredContent"]["sampleCount"], 4096);

    // 4. capture_search(query) with no decoders returns cli.noDecoders.
    let no_dec = client.call_tool("capture_search", json!({ "query": "0x62" }));
    assert_eq!(no_dec["isError"], true);
    assert_eq!(
        no_dec["structuredContent"]["error"]["code"],
        "cli.noDecoders"
    );

    // 5. decode_set rejects missing or wrong-type decoders instead of silently clearing them.
    let dsl = demo_protocol_dsl();
    let _ = client.call_tool(
        "capture_open",
        json!({ "path": dsl.to_str().expect("utf8") }),
    );
    let bad_set = client.call_tool("decode_set", json!({ "decoders": "i2c(scl=1,sda=0)" }));
    assert_eq!(bad_set["isError"], true);
    let still_there = client.call_tool("decode_summary", json!({}));
    assert!(
        !still_there["structuredContent"]["decoders"]
            .as_array()
            .expect("decoders")
            .is_empty()
    );
}

fn error_of(result: &Value) -> &Value {
    assert_eq!(result["isError"], true, "expected a tool error: {result}");
    &result["structuredContent"]["error"]
}

#[test]
fn mcp_survives_non_utf8_input_and_rejects_bad_arguments() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    client
        .stdin
        .write_all(b"\xff\xfe not utf-8\n")
        .expect("write");
    client.stdin.flush().expect("flush");
    let parse_error = client.read_message();
    assert_eq!(parse_error["error"]["code"], -32700);
    assert_eq!(parse_error["id"], Value::Null);
    assert!(client.request("ping", json!({}))["result"].is_object());

    let numeric = client.call_tool("capture", json!({ "demo": true, "samples": 4096 }));
    assert_eq!(error_of(&numeric)["code"], "cli.usage");
    assert!(
        error_of(&numeric)["message"]
            .as_str()
            .expect("message")
            .contains("samples")
    );
    let misspelled = client.call_tool("capture", json!({ "demo": true, "sampleRate": "1MHz" }));
    assert!(
        error_of(&misspelled)["hint"]
            .as_str()
            .expect("hint")
            .contains("rate")
    );
    let pos = client.call_tool("capture", json!({ "demo": true, "triggerPos": 300 }));
    assert_eq!(error_of(&pos)["code"], "cli.usage");
    let view = client.call_tool("decode_query", json!({ "view": "row" }));
    assert_eq!(error_of(&view)["code"], "cli.usage");
    // Nothing was captured on the way.
    let list = client.call_tool("capture_list", json!({}));
    assert_eq!(list["structuredContent"]["captures"], json!([]));
}

#[test]
fn mcp_cancels_a_running_capture_without_answering_it() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    let _ = client.call_tool("device_open", json!({ "demo": true }));

    // 1 Mi samples at 10 kHz: the demo takes about 100 s in real time.
    let long = json!({
        "options": { "pattern": "counter" },
        "rate": "10kHz",
        "samples": "1M",
        "timeout": "120s",
    });
    let capture_id = client.send_request(
        "tools/call",
        json!({ "name": "capture", "arguments": long.clone() }),
    );
    std::thread::sleep(Duration::from_millis(500));
    client.send_notification(
        "notifications/cancelled",
        json!({ "requestId": capture_id, "reason": "test" }),
    );
    let started = Instant::now();
    let ping_id = client.send_request("ping", json!({}));
    let next = client.read_message();
    assert_eq!(
        next["id"], ping_id,
        "the cancelled capture sends no response"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    let list = client.call_tool("capture_list", json!({}));
    assert_eq!(list["structuredContent"]["captures"], json!([]));

    // A cancellation without a requestId names nothing: the armed capture keeps running
    // until collect's own timeout stops it.
    let mut arm = long;
    arm.as_object_mut().expect("object").remove("timeout");
    let armed = client.call_tool("capture_arm", arm);
    assert_eq!(armed["isError"], false, "{armed}");
    client.send_notification("notifications/cancelled", json!({ "reason": "no id" }));
    let collected = client.call_tool("capture_collect", json!({ "timeout": "1s" }));
    assert_eq!(collected["isError"], false, "{collected}");
    assert_eq!(collected["structuredContent"]["endReason"], "timeout");
}

#[test]
fn mcp_collect_counts_its_timeouts_from_the_collect_call() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    let armed = client.call_tool(
        "capture_arm",
        with(counter_capture(), json!({ "trigger": "D0=R" })),
    );
    assert_eq!(armed["isError"], false);
    // The agent stimulates the DUT for longer than triggerTimeout.
    std::thread::sleep(Duration::from_millis(1500));
    let collected = client.call_tool("capture_collect", json!({ "triggerTimeout": "1s" }));
    assert_eq!(collected["isError"], false, "{collected}");
    assert_eq!(collected["structuredContent"]["triggered"], true);
}

#[test]
fn mcp_decode_set_failure_keeps_the_previous_decoders() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    let dsl = demo_protocol_dsl();
    let _ = client.call_tool(
        "capture_open",
        json!({ "path": dsl.to_str().expect("utf8") }),
    );
    let before = client.call_tool("decode_summary", json!({}));
    let rejected = client.call_tool("decode_set", json!({ "decoders": ["i2c(scl=40,sda=41)"] }));
    assert_eq!(rejected["isError"], true);
    let after = client.call_tool("decode_summary", json!({}));
    assert_eq!(
        after["structuredContent"]["decoders"],
        before["structuredContent"]["decoders"]
    );
}

#[test]
fn mcp_checks_out_path_first_and_keeps_a_capture_whose_save_fails() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    let missing = client.call_tool(
        "capture",
        with(
            counter_capture(),
            json!({ "outPath": "/nonexistent-hsync-dir/run.hsync" }),
        ),
    );
    assert_eq!(error_of(&missing)["code"], "cli.outputDirMissing");
    let bad_ext = client.call_tool(
        "capture",
        with(counter_capture(), json!({ "outPath": "run.txt" })),
    );
    assert_eq!(error_of(&bad_ext)["code"], "cli.usage");
    let list = client.call_tool("capture_list", json!({}));
    assert_eq!(list["structuredContent"]["captures"], json!([]));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_path("read-only");
        std::fs::create_dir(&dir).expect("create dir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))
            .expect("make read-only");
        let out = dir.join("run.hsync");
        let failed = client.call_tool(
            "capture",
            with(
                counter_capture(),
                json!({ "outPath": out.to_str().expect("utf8") }),
            ),
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .expect("make writable");
        let _ = std::fs::remove_dir_all(&dir);
        let kept = error_of(&failed)["params"]["captureId"]
            .as_str()
            .expect("the error names the kept capture")
            .to_owned();
        let list = client.call_tool("capture_list", json!({}));
        assert_eq!(list["structuredContent"]["captures"][0]["captureId"], kept);
    }
}

#[test]
fn mcp_max_memory_counts_the_captures_held() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    // 1 Mi samples on 16 channels: about 2.2 MiB each.
    let big = json!({
        "demo": true,
        "options": { "pattern": "counter" },
        "rate": "100MHz",
        "samples": "1M",
        "maxMemory": "3M",
    });
    let first = client.call_tool("capture", big.clone());
    assert_eq!(first["isError"], false, "{first}");
    let cap = first["structuredContent"]["captureId"]
        .as_str()
        .expect("captureId")
        .to_owned();
    let second = client.call_tool("capture", big.clone());
    let err = error_of(&second);
    assert_eq!(err["code"], "cli.memoryLimit");
    assert!(err["params"]["heldBytes"].as_u64().expect("heldBytes") > 0);
    assert!(
        err["hint"]
            .as_str()
            .expect("hint")
            .contains("capture_close")
    );
    let _ = client.call_tool("capture_close", json!({ "captureId": cap }));
    let third = client.call_tool("capture", big);
    assert_eq!(third["isError"], false, "{third}");
}

#[test]
fn mcp_modules_stay_in_memory_and_reach_the_armed_capture() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    let module = temp_path("uartcopy.json");
    renamed_uart_module(&module);

    let armed = client.call_tool("capture_arm", counter_capture());
    assert_eq!(armed["isError"], false);
    let loaded = client.call_tool(
        "module_load",
        json!({ "path": module.to_str().expect("utf8") }),
    );
    assert_eq!(loaded["isError"], false, "{loaded}");
    assert_eq!(loaded["structuredContent"]["failed"], json!([]));
    std::fs::remove_file(&module).expect("remove module");

    let collected = client.call_tool(
        "capture_collect",
        json!({ "decoders": ["uartcopy(line=0)"] }),
    );
    assert_eq!(collected["isError"], false, "{collected}");
    assert_eq!(
        collected["structuredContent"]["decoders"][0]["label"],
        "uartcopy"
    );

    // New workspaces load the module from memory, its file gone.
    let dsl = demo_protocol_dsl();
    let opened = client.call_tool(
        "capture_open",
        json!({ "path": dsl.to_str().expect("utf8") }),
    );
    assert_eq!(opened["isError"], false, "{opened}");
    let shown = client.call_tool("catalog_show", json!({ "protocol": "uartcopy" }));
    assert_eq!(shown["isError"], false, "{shown}");
}

#[test]
fn mcp_measures_waves_searches_and_saves_like_the_cli() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    // An .hsync file carrying a view session.
    let dsl = demo_protocol_dsl();
    let source = temp_path("with-session.hsync");
    let session = json!({ "cursors": [{ "at": 1234 }], "note": "keep me" });
    let mut workspace = hsync_session::Workspace::new();
    let opened = workspace.open_file(&dsl).expect("opens the demo capture");
    workspace
        .save(opened.id, &source, session.clone())
        .expect("saves an .hsync file with a session");
    let _ = client.call_tool(
        "capture_open",
        json!({ "path": source.to_str().expect("utf8") }),
    );

    let pulse = client.call_tool(
        "capture_measure",
        json!({ "mode": "pulse", "channel": "0", "at": "@0" }),
    );
    let pulse = &pulse["structuredContent"];
    assert_eq!(pulse["startIsEdge"], false);
    assert_eq!(pulse["truncated"], true);
    assert_eq!(pulse["periodSamples"], Value::Null);
    assert_eq!(pulse["frequencyHz"], Value::Null);

    let wave = client.call_tool(
        "capture_wave",
        json!({ "channels": "0", "from": "@0", "to": "@10", "width": 80 }),
    );
    assert_eq!(wave["structuredContent"]["width"], 10);
    assert_eq!(
        wave["structuredContent"]["channels"][0]["waveform"]
            .as_str()
            .expect("waveform")
            .chars()
            .count(),
        10
    );

    let search = client.call_tool("capture_search", json!({ "pattern": "D40=R" }));
    assert_eq!(error_of(&search)["code"], "error.session.unknownChannel");

    let saved = temp_path("saved.hsync");
    let result = client.call_tool(
        "capture_save",
        json!({ "outPath": saved.to_str().expect("utf8") }),
    );
    assert_eq!(result["isError"], false, "{result}");
    let mut check = hsync_session::Workspace::new();
    let back = check.open_file(&saved).expect("reopens the saved file");
    assert_eq!(back.session, Some(session));
    let _ = std::fs::remove_file(&source);
    let _ = std::fs::remove_file(&saved);
}

#[cfg(unix)]
#[test]
fn mcp_exec_gets_an_empty_stdin_and_its_grace() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    // `cat` would read the JSON-RPC stream if it inherited stdin; `sleep 3` outlasts the
    // capture but not execGrace.
    let captured = client.call_tool(
        "capture",
        with(
            counter_capture(),
            json!({ "exec": "cat; sleep 3; echo done", "execGrace": "10s" }),
        ),
    );
    assert_eq!(captured["isError"], false, "{captured}");
    let exec = &captured["structuredContent"]["exec"];
    assert_eq!(exec["success"], true, "{exec}");
    assert_eq!(exec["stdout"].as_str().expect("stdout").trim(), "done");
    assert!(client.request("ping", json!({}))["result"].is_object());
}

#[test]
fn mcp_diff_assert_and_live_protocol_stop() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    let tools_resp = client.request("tools/list", json!({}));
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.iter().any(|t| t["name"] == "capture_diff"));
    assert!(tools.iter().any(|t| t["name"] == "capture_assert"));

    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf8");

    let open_a = client.call_tool("capture_open", json!({ "path": dsl_str }));
    assert_eq!(open_a["isError"], false);
    let cap_a = open_a["structuredContent"]["captureId"]
        .as_str()
        .expect("cap_a")
        .to_owned();

    let open_b = client.call_tool("capture_open", json!({ "path": dsl_str }));
    assert_eq!(open_b["isError"], false);
    let cap_b = open_b["structuredContent"]["captureId"]
        .as_str()
        .expect("cap_b")
        .to_owned();

    // Identical diff
    let diff_same = client.call_tool(
        "capture_diff",
        json!({
            "beforeCaptureId": cap_a,
            "afterCaptureId": cap_b,
        }),
    );
    assert_eq!(diff_same["isError"], false);
    assert_eq!(diff_same["structuredContent"]["identical"], true);
    assert_eq!(diff_same["structuredContent"]["streamsDiverged"], 0);

    // Shorter capture via virtual-demo -> diverged diff
    let short_cap = client.call_tool(
        "capture",
        json!({
            "demo": true,
            "samples": "32768",
        }),
    );
    assert_eq!(short_cap["isError"], false);
    let cap_short = short_cap["structuredContent"]["captureId"]
        .as_str()
        .expect("cap_short")
        .to_owned();

    let diff_short = client.call_tool(
        "capture_diff",
        json!({
            "beforeCaptureId": cap_a,
            "afterCaptureId": cap_short,
            "streams": ["i2c"],
        }),
    );
    assert_eq!(diff_short["isError"], false);
    assert_eq!(diff_short["structuredContent"]["identical"], false);
    assert!(
        diff_short["structuredContent"]["streamsDiverged"]
            .as_u64()
            .expect("streamsDiverged")
            >= 1
    );
    assert!(diff_short["structuredContent"]["streams"][0]["firstDivergence"].is_object());

    // Assertions: passing + failing
    let pass_assert = client.call_tool(
        "capture_assert",
        json!({
            "captureId": cap_a,
            "assertions": [
                { "kind": "expectEvent", "stream": "i2c", "query": "address 0x62" },
                { "kind": "forbidEvent", "stream": "i2c", "query": "address 0x7F" },
                { "kind": "minEvents", "stream": "i2c", "min": 5 }
            ]
        }),
    );
    assert_eq!(pass_assert["isError"], false);
    assert_eq!(pass_assert["structuredContent"]["passed"], true);
    assert_eq!(pass_assert["structuredContent"]["failedCount"], 0);

    let fail_assert = client.call_tool(
        "capture_assert",
        json!({
            "captureId": cap_a,
            "assertions": [
                { "kind": "forbidEvent", "stream": "i2c", "query": "address 0x62" }
            ]
        }),
    );
    assert_eq!(fail_assert["isError"], false);
    assert_eq!(fail_assert["structuredContent"]["passed"], false);
    assert_eq!(fail_assert["structuredContent"]["failedCount"], 1);

    // Live software protocol-event early stop
    let proto_cap = client.call_tool(
        "capture",
        json!({
            "demo": true,
            "stopOnEvent": "address 0x62",
            "postTrigger": "5ms",
            "timeout": "5s",
        }),
    );
    assert_eq!(proto_cap["isError"], false);
    assert_eq!(proto_cap["structuredContent"]["triggered"], true);
    assert_eq!(
        proto_cap["structuredContent"]["endReason"],
        "protocolTrigger"
    );
    assert_eq!(
        proto_cap["structuredContent"]["protocolTrigger"]["reason"],
        "event"
    );
    assert_eq!(
        proto_cap["structuredContent"]["protocolTrigger"]["stream"],
        "i2c"
    );
    assert!(proto_cap["structuredContent"]["protocolTrigger"]["matchedEvent"].is_object());

    // Demo counter pattern without explicit decoders must reject protocol stop fast
    let bad_stop = client.call_tool(
        "capture",
        json!({
            "demo": true,
            "options": { "pattern": "counter" },
            "stopOnError": true,
        }),
    );
    assert_eq!(bad_stop["isError"], true);
    assert_eq!(
        bad_stop["structuredContent"]["error"]["code"],
        "cli.stopRequiresDecoder"
    );
}

#[test]
fn mcp_cancels_a_running_protocol_stop_capture() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));
    // A looping capture whose stop condition never matches runs until its timeout.
    let capture_id = client.send_request(
        "tools/call",
        json!({
            "name": "capture",
            "arguments": {
                "demo": true,
                "samples": "32768",
                "decoders": ["i2c(scl=1,sda=0)"],
                "stopOnEvent": "zz never zz",
                "timeout": "60s",
            },
        }),
    );
    std::thread::sleep(Duration::from_millis(500));
    client.send_notification(
        "notifications/cancelled",
        json!({ "requestId": capture_id, "reason": "test" }),
    );
    let started = Instant::now();
    let ping_id = client.send_request("ping", json!({}));
    let next = client.read_message();
    assert_eq!(
        next["id"], ping_id,
        "the cancelled capture sends no response"
    );
    assert!(started.elapsed() < Duration::from_secs(20));
    let list = client.call_tool("capture_list", json!({}));
    assert_eq!(list["structuredContent"]["captures"], json!([]));
}

#[test]
fn mcp_protocol_stop_and_assertions_check_their_arguments() {
    let mut client = McpClient::spawn();
    let _ = client.request("initialize", json!({ "protocolVersion": "2025-03-26" }));

    let zero = client.call_tool(
        "capture",
        json!({ "demo": true, "decoders": ["i2c(scl=1,sda=0)"], "stopAfterEvents": 0 }),
    );
    assert_eq!(error_of(&zero)["code"], "cli.usage");
    let stray = client.call_tool(
        "capture",
        json!({ "demo": true, "decoders": ["i2c(scl=1,sda=0)"], "stopStream": "i2c" }),
    );
    assert_eq!(error_of(&stray)["code"], "cli.usage");
    let unknown = client.call_tool(
        "capture",
        json!({
            "demo": true,
            "decoders": ["i2c(scl=1,sda=0)"],
            "stopOnError": true,
            "stopStream": "nosuch",
        }),
    );
    assert_eq!(error_of(&unknown)["code"], "cli.unknownStopStream");

    let dsl = demo_protocol_dsl();
    let opened = client.call_tool(
        "capture_open",
        json!({ "path": dsl.to_str().expect("utf8") }),
    );
    let cap = opened["structuredContent"]["captureId"]
        .as_str()
        .expect("captureId")
        .to_owned();
    let camel = client.call_tool(
        "capture_assert",
        json!({
            "captureId": cap,
            "assertions": [
                { "kind": "noGlitches", "channel": "D0", "maxWidth": "10ns" },
                { "kind": "channelActivity", "channel": "D0", "expected": "active" },
                { "kind": "noErrors", "stream": "I²C" }
            ]
        }),
    );
    assert_eq!(camel["isError"], false, "{camel}");
    assert_eq!(camel["structuredContent"]["passed"], true, "{camel}");
    let snake = client.call_tool(
        "capture_assert",
        json!({
            "captureId": cap,
            "assertions": [{ "kind": "noGlitches", "channel": "D0", "max_width": "10ns" }]
        }),
    );
    assert_eq!(error_of(&snake)["code"], "cli.usage");
}
