//! End-to-end stdio JSON-RPC 2.0 integration tests for `hsync-cli mcp`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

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

    fn request(&mut self, method: &str, params: Value) -> Value {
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
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).expect("read response");
        assert!(read > 0, "unexpected EOF from MCP server");
        let parsed: Value = serde_json::from_str(line.trim()).expect("valid JSON-RPC response");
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
