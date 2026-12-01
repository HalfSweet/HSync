//! End-to-end integration tests for `hsync-cli` using the bundled `protocol.dsl` demo capture
//! and the built-in `virtual-demo` device.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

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
        "hsync-cli-test-{}-{nanos}-{name}",
        std::process::id()
    ))
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(cli_bin())
        .args(args)
        .output()
        .expect("runs hsync-cli")
}

fn parse_json(output: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "invalid JSON stdout ({err}):\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

#[test]
fn doctor_devices_and_catalog_report_structured_metadata() {
    let out = run_cli(&["doctor", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json(&out);
    assert!(json["firmware"]["dslogic"].as_bool().expect("dslogic"));
    assert!(json["firmware"]["pxlogic"].as_bool().expect("pxlogic"));
    assert!(json["firmware"]["demo"].as_bool().expect("demo"));
    assert!(json["builtinDecoders"].as_u64().expect("count") >= 30);

    let out = run_cli(&["devices", "info", "virtual-demo", "--json"]);
    assert!(out.status.success());
    let dev = parse_json(&out);
    assert_eq!(dev["info"]["driver"], "virtual-demo");
    assert_eq!(dev["channelCount"], 16);

    let out = run_cli(&[
        "catalog",
        "--category",
        "device",
        "--input",
        "spi.events",
        "--json",
    ]);
    assert!(out.status.success());
    let cat = parse_json(&out);
    let names: Vec<&str> = cat["decoders"]
        .as_array()
        .expect("decoders array")
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(names.contains(&"spi-nor"));

    let out = run_cli(&["catalog", "show", "spi", "--json"]);
    assert!(out.status.success());
    let show = parse_json(&out);
    assert_eq!(show["entry"]["name"], "spi");
    assert!(
        show["stackableDownstream"]
            .as_array()
            .expect("downstream")
            .iter()
            .any(|v| v == "spi-nor")
    );
}

#[test]
fn inspect_decode_transitions_wave_measure_and_search_on_demo_capture() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");

    // L0 inspect
    let out = run_cli(&["inspect", dsl_str, "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let inspected = parse_json(&out);
    assert!(inspected["sampleCount"].as_u64().expect("samples") > 0);
    assert!(inspected["samplerate"].as_u64().expect("rate") > 0);
    let channels = inspected["channels"].as_array().expect("channels");
    assert!(!channels.is_empty());
    assert!(
        channels
            .iter()
            .any(|c| c["activity"] == "active" && c["rising"].as_u64().unwrap_or(0) > 0)
    );

    // L1 summary + L2 transcript using saved decoders
    let out = run_cli(&["decode", dsl_str, "--view", "summary", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let decoded = parse_json(&out);
    let decoders = decoded["decoders"].as_array().expect("decoders");
    assert!(!decoders.is_empty());
    assert!(
        decoders
            .iter()
            .flat_map(|d| d["streams"].as_array().expect("streams"))
            .any(|s| s["total"].as_u64().unwrap_or(0) > 0)
    );

    // L2 transcript + explicit shorthand decoder + NDJSON
    let out = run_cli(&[
        "decode",
        dsl_str,
        "--view",
        "transcript",
        "--limit",
        "10",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tr = parse_json(&out);
    assert!(!tr["streams"].as_array().expect("streams").is_empty());

    let out = run_cli(&["decode", dsl_str, "--view", "ndjson", "--limit", "5"]);
    assert!(out.status.success());
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(lines.len(), 5);
    for line in lines {
        let item: Value = serde_json::from_str(line).expect("valid ndjson line");
        assert!(item["start"]["sample"].is_u64());
        assert!(item["kind"].is_string());
    }

    // L3 transitions & ASCII wave
    let out = run_cli(&[
        "transitions",
        dsl_str,
        "--channels",
        "0,1",
        "--limit",
        "15",
        "--json",
    ]);
    assert!(out.status.success());
    let trans = parse_json(&out);
    assert!(trans["rows"].as_array().expect("rows").len() >= 2);

    let out = run_cli(&[
        "wave",
        dsl_str,
        "--channels",
        "0,1",
        "--from",
        "0",
        "--to",
        "@5000",
        "--width",
        "40",
        "--json",
    ]);
    assert!(out.status.success());
    let wave = parse_json(&out);
    assert_eq!(wave["width"], 40);
    assert_eq!(
        wave["channels"][0]["waveform"]
            .as_str()
            .expect("waveform")
            .chars()
            .count(),
        40
    );

    // L3 measure edges & pulse
    let out = run_cli(&["measure", dsl_str, "--edges", "--channels", "0,1", "--json"]);
    assert!(out.status.success());
    let edges = parse_json(&out);
    assert_eq!(edges["channels"].as_array().expect("ch").len(), 2);

    let out = run_cli(&["measure", dsl_str, "--pulse", "0@100", "--json"]);
    assert!(out.status.success());
    let pulse = parse_json(&out);
    assert!(pulse["widthSamples"].as_u64().expect("width") > 0);

    // Search raw pattern
    let out = run_cli(&[
        "search",
        dsl_str,
        "--pattern",
        "D0=R",
        "--limit",
        "5",
        "--json",
    ]);
    assert!(out.status.success());
    let hits = parse_json(&out);
    assert!(!hits["hits"].as_array().expect("hits").is_empty());
}

#[test]
fn capture_demo_supports_dry_run_memory_guard_exec_save_and_export() {
    // Dry run
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--rate",
        "1MHz",
        "--samples",
        "4096",
        "--channels",
        "0-3",
        "--dry-run",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dry = parse_json(&out);
    assert_eq!(dry["dryRun"], true);
    assert_eq!(dry["samplerate"], 1_000_000);
    assert_eq!(dry["sampleLimit"], 4096);

    // Memory guardrail rejects oversized capture with exit code 2
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--rate",
        "1MHz",
        "--samples",
        "1M",
        "--max-memory",
        "1K",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let err_json: Value = serde_json::from_slice(&out.stderr).expect("json error on stderr");
    assert_eq!(err_json["error"]["code"], "cli.memoryLimit");

    // Live capture from Demo with --exec, --name, --inspect and .hsync output
    let hsync_file = temp_path("counter.hsync");
    let vcd_file = temp_path("counter.vcd");
    let hsync_str = hsync_file.to_str().expect("utf8");
    let vcd_str = vcd_file.to_str().expect("utf8");

    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--rate",
        "1MHz",
        "--samples",
        "4096",
        "--channels",
        "0-3",
        "--name",
        "0=CLK",
        "--trigger",
        "CLK=R",
        "--exec",
        "echo dut-stimulated",
        "--inspect",
        "-o",
        hsync_str,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cap = parse_json(&out);
    assert_eq!(cap["triggered"], true);
    assert_eq!(cap["sampleCount"], 4096);
    assert!(
        cap["exec"]["stdout"]
            .as_str()
            .expect("exec stdout")
            .contains("dut-stimulated")
    );
    assert!(cap["inspect"]["channels"].is_array());
    assert!(hsync_file.is_file());

    // Export .hsync -> .vcd and re-inspect the VCD
    let out = run_cli(&[
        "export",
        hsync_str,
        "-o",
        vcd_str,
        "--channels",
        "0,1",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(vcd_file.is_file());

    let out = run_cli(&["inspect", vcd_str, "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let vcd_insp = parse_json(&out);
    assert_eq!(vcd_insp["channels"].as_array().expect("ch").len(), 2);

    let _ = std::fs::remove_file(&hsync_file);
    let _ = std::fs::remove_file(&vcd_file);
}

#[test]
fn capture_trigger_timeout_exits_with_code_3_and_supports_fallback_instant() {
    // Counter channel D15 toggles every 32768 samples; at 1 kHz that takes ~32s,
    // so a 150ms trigger timeout reliably fires and exits with code 3.
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--rate",
        "1kHz",
        "--samples",
        "4096",
        "--trigger",
        "D15=R",
        "--trigger-timeout",
        "150ms",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let err_json: Value = serde_json::from_slice(&out.stderr).expect("json error");
    assert_eq!(err_json["error"]["code"], "cli.triggerTimeout");
    assert_eq!(err_json["error"]["retryable"], true);

    // Fallback instant snapshot prints idle-level profile on stdout while still exiting 3.
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--rate",
        "1kHz",
        "--samples",
        "4096",
        "--trigger",
        "D15=R",
        "--trigger-timeout",
        "150ms",
        "--fallback-instant",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(3));
    let fb = parse_json(&out);
    assert_eq!(fb["triggered"], false);
    assert_eq!(fb["endReason"], "triggerTimeout");
    assert!(fb["fallbackSnapshot"]["channels"].is_array());

    // A blocking --exec stimulus must be killed on trigger timeout instead of hanging.
    if cfg!(not(windows)) {
        let start = std::time::Instant::now();
        let out = run_cli(&[
            "capture",
            "--demo",
            "--option",
            "pattern=counter",
            "--rate",
            "1kHz",
            "--samples",
            "4096",
            "--trigger",
            "D15=R",
            "--trigger-timeout",
            "150ms",
            "--exec",
            "sleep 30",
            "--json",
        ]);
        assert_eq!(out.status.code(), Some(3));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "timed-out capture hung waiting on --exec child"
        );
    }
}

#[test]
fn cli_rejects_unknown_flags_invalid_channels_and_respects_query_bounds() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");

    // Unknown --flag must never swallow subcommand or exit 0.
    let out = run_cli(&["--bogus", "capture", "--json"]);
    assert_eq!(out.status.code(), Some(2));

    // Unknown short flag must exit 2.
    let out = run_cli(&["inspect", dsl_str, "-x", "--json"]);
    assert_eq!(out.status.code(), Some(2));

    // Empty edge window must return zero counts, and pulse at `end` must succeed.
    let out = run_cli(&[
        "measure",
        dsl_str,
        "--edges",
        "--channels",
        "0,1",
        "--from",
        "@100",
        "--to",
        "@100",
        "--json",
    ]);
    assert!(out.status.success());
    let edges = parse_json(&out);
    assert_eq!(edges["channels"][0]["rising"], 0);
    assert_eq!(edges["channels"][0]["falling"], 0);

    let out = run_cli(&["measure", dsl_str, "--pulse", "0@end", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Nonexistent channel must fail in inspect and export.
    let out = run_cli(&["inspect", dsl_str, "--channels", "999", "--json"]);
    assert_eq!(out.status.code(), Some(2));

    let tmp = temp_path("bad-ch.vcd");
    let out = run_cli(&[
        "export",
        dsl_str,
        "-o",
        tmp.to_str().expect("utf8"),
        "--channels",
        "0,999",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));

    // Decoded search must respect --from..--to and reject --reverse.
    let out = run_cli(&[
        "search",
        dsl_str,
        "--query",
        "address 0x62",
        "--from",
        "0",
        "--to",
        "@10",
        "--json",
    ]);
    assert!(out.status.success());
    let bounded = parse_json(&out);
    assert_eq!(bounded["count"], 0);

    let out = run_cli(&["search", dsl_str, "--query", "0x62", "--reverse", "--json"]);
    assert_eq!(out.status.code(), Some(2));

    // Explicit decoder with missing channel must exit 2 instead of silently exiting 0.
    let out = run_cli(&[
        "decode",
        dsl_str,
        "--decoder",
        "i2c(scl=99,sda=98)",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn raw_rate_option_sizes_duration_and_conflicts_are_rejected() {
    // A raw sample rate must apply before --duration is turned into samples:
    // 1 ms at 10 MHz is 10 000 samples, aligned up to the demo's 1024-sample step.
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "samplerate=10MHz",
        "--duration",
        "1ms",
        "--dry-run",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dry = parse_json(&out);
    assert_eq!(dry["samplerate"], 10_000_000);
    assert_eq!(dry["sampleLimit"], 10_240);

    for conflict in [
        ["--option", "samplerate=10MHz", "--rate", "1MHz"],
        ["--option", "samples=4096", "--duration", "1ms"],
    ] {
        let mut args = vec!["capture", "--demo", "--dry-run", "--json"];
        args.extend(conflict);
        let out = run_cli(&args);
        assert_eq!(out.status.code(), Some(2), "{conflict:?}");
    }
}

#[test]
fn decode_save_keeps_the_view_session_of_an_hsync_file() {
    let dsl = demo_protocol_dsl();
    let source = temp_path("with-session.hsync");
    let resaved = temp_path("resaved.hsync");
    let session = serde_json::json!({ "cursors": [{ "at": 1234 }], "note": "keep me" });

    let mut workspace = hsync_session::Workspace::new();
    let opened = workspace.open_file(&dsl).expect("opens protocol.dsl");
    workspace
        .save(opened.id, &source, session.clone())
        .expect("saves an .hsync file with a session");

    let out = run_cli(&[
        "decode",
        source.to_str().expect("utf8"),
        "--view",
        "summary",
        "--save",
        resaved.to_str().expect("utf8"),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut workspace = hsync_session::Workspace::new();
    let back = workspace
        .open_file(&resaved)
        .expect("opens the re-saved file");
    assert_eq!(back.session, Some(session));
    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(resaved);
}

#[test]
fn pulses_cut_off_by_the_capture_are_marked_truncated_without_a_period() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");

    let out = run_cli(&["measure", dsl_str, "--pulse", "0@start", "--json"]);
    assert!(out.status.success());
    let cut = parse_json(&out);
    assert_eq!(cut["startIsEdge"], false);
    assert_eq!(cut["truncated"], true);
    assert!(cut.get("periodSamples").is_none(), "{cut}");
    assert!(cut.get("frequencyHz").is_none(), "{cut}");
    assert!(cut.get("dutyCycle").is_none(), "{cut}");

    let out = run_cli(&["measure", dsl_str, "--pulse", "0@end", "--json"]);
    assert!(out.status.success());
    let tail = parse_json(&out);
    assert_eq!(tail["endIsEdge"], false);
    assert_eq!(tail["truncated"], true);

    // A pulse between two edges keeps its period.
    let out = run_cli(&[
        "transitions",
        dsl_str,
        "--channels",
        "0",
        "--limit",
        "3",
        "--json",
    ]);
    assert!(out.status.success());
    let edge = parse_json(&out)["rows"][1]["at"]["sample"]
        .as_u64()
        .expect("first edge");
    let spec = format!("0@@{edge}");
    let out = run_cli(&["measure", dsl_str, "--pulse", &spec, "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let whole = parse_json(&out);
    assert_eq!(whole["startIsEdge"], true);
    assert_eq!(whole["truncated"], false);
    assert!(whole["periodSamples"].as_u64().is_some(), "{whole}");
}

#[test]
fn wave_draws_one_column_per_sample_in_narrow_windows() {
    let dsl = demo_protocol_dsl();
    let out = run_cli(&[
        "wave",
        dsl.to_str().expect("utf-8 path"),
        "--from",
        "@100",
        "--to",
        "@120",
        "--width",
        "80",
        "--channels",
        "0,1",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let wave = parse_json(&out);
    assert_eq!(wave["width"], 20);
    for row in wave["channels"].as_array().expect("channels") {
        let drawn = row["waveform"].as_str().expect("waveform");
        assert_eq!(drawn.chars().count(), 20, "{drawn:?}");
        assert!(!drawn.contains(' '), "gaps in {drawn:?}");
    }
}

#[test]
fn search_pattern_on_a_missing_channel_fails() {
    let dsl = demo_protocol_dsl();
    let out = run_cli(&[
        "search",
        dsl.to_str().expect("utf-8 path"),
        "--pattern",
        "D20=R",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stderr).expect("json error on stderr");
    assert_eq!(err["error"]["code"], "error.session.unknownChannel");
}

#[test]
fn closing_stdout_early_ends_quietly_with_exit_code_0() {
    let dsl = demo_protocol_dsl();
    let mut child = Command::new(cli_bin())
        .args([
            "decode",
            dsl.to_str().expect("utf-8 path"),
            "--view",
            "ndjson",
            "--all",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("runs hsync-cli");
    let mut first = String::new();
    // The reader is dropped at the end of the statement, closing the pipe with most of the
    // (well over 64 KiB of) output still unwritten.
    BufReader::new(child.stdout.take().expect("stdout"))
        .read_line(&mut first)
        .expect("reads the first row");
    assert!(first.starts_with('{'), "{first:?}");
    let out = child.wait_with_output().expect("waits for hsync-cli");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    assert!(!stderr.contains("panicked"), "stderr: {stderr}");
}

#[cfg(unix)]
#[test]
fn exec_keeps_running_within_exec_grace_after_the_capture() {
    let base = [
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--samples",
        "4096",
        "--json",
    ];
    // Longer than the old fixed 2 s, within the default 10 s grace.
    let mut args = base.to_vec();
    args.extend(["--exec", "sleep 3; echo done"]);
    let out = run_cli(&args);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_json(&out);
    assert_eq!(report["exec"]["success"], true, "{report}");
    assert_eq!(
        report["exec"]["stdout"].as_str().map(str::trim),
        Some("done")
    );

    let mut args = base.to_vec();
    args.extend(["--exec", "sleep 20", "--exec-grace", "200ms"]);
    let out = run_cli(&args);
    assert!(out.status.success());
    let report = parse_json(&out);
    assert_eq!(report["exec"]["success"], false, "{report}");
}
