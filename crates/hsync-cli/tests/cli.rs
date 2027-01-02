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

#[test]
fn diff_reports_identical_and_diverged_captures() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");

    // Identical comparison
    let out = run_cli(&["diff", dsl_str, dsl_str, "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let same = parse_json(&out);
    assert_eq!(same["identical"], true);
    assert_eq!(same["channelsChanged"], 0);
    assert_eq!(same["streamsDiverged"], 0);

    // Diverged comparison: capture a shorter replay of the protocol pattern
    let short_file = temp_path("protocol-short.hsync");
    let short_str = short_file.to_str().expect("utf8");
    let out = run_cli(&[
        "capture",
        "--demo",
        "--samples",
        "32768",
        "-o",
        short_str,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = run_cli(&["diff", dsl_str, short_str, "--stream", "i2c", "--json"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let diff = parse_json(&out);
    assert_eq!(diff["identical"], false);
    assert!(diff["channelsChanged"].as_u64().expect("changed") > 0);
    assert!(diff["streamsDiverged"].as_u64().expect("diverged") >= 1);
    let i2c = &diff["streams"][0];
    assert_eq!(i2c["stream"], "i2c");
    assert_eq!(i2c["identical"], false);
    assert!(i2c["firstDivergence"].is_object());

    let _ = std::fs::remove_file(&short_file);
}

#[test]
fn assert_validates_signal_and_protocol_rules_and_exits_4_on_failure() {
    let counter_file = temp_path("assert-counter.hsync");
    let counter_str = counter_file.to_str().expect("utf8");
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
        "-o",
        counter_str,
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Signal checks pass -> exit 0
    let out = run_cli(&[
        "assert",
        counter_str,
        "--active",
        "CLK",
        "--freq",
        "CLK=490kHz..510kHz",
        "--no-glitches",
        "CLK:500ns",
        "--no-glitches",
        "D1:1500ns",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let pass = parse_json(&out);
    assert_eq!(pass["passed"], true);
    assert_eq!(pass["passedCount"], 4);
    assert_eq!(pass["failedCount"], 0);

    // Signal checks fail -> exit 4 with structured report on stdout
    let out = run_cli(&[
        "assert",
        counter_str,
        "--constant-high",
        "CLK",
        "--freq",
        "CLK=10kHz..20kHz",
        "--json",
    ]);
    assert_eq!(
        out.status.code(),
        Some(4),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let fail = parse_json(&out);
    assert_eq!(fail["passed"], false);
    assert_eq!(fail["failedCount"], 2);

    // Protocol assertions via --rules JSON file on protocol.dsl
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");
    let rules_file = temp_path("rules.json");
    let rules_str = rules_file.to_str().expect("utf8");
    std::fs::write(
        &rules_file,
        r#"[
            {"kind": "expectEvent", "stream": "i2c", "query": "address 0x62"},
            {"kind": "forbidEvent", "stream": "i2c", "query": "address 0x7F"},
            {"kind": "minEvents", "stream": "i2c", "min": 5}
        ]"#,
    )
    .expect("write rules");

    let out = run_cli(&["assert", dsl_str, "--rules", rules_str, "--json"]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let proto_pass = parse_json(&out);
    assert_eq!(proto_pass["passed"], true);
    assert_eq!(proto_pass["passedCount"], 3);

    let _ = std::fs::remove_file(&counter_file);
    let _ = std::fs::remove_file(&rules_file);
}

#[test]
fn capture_live_protocol_stop_triggers_early_and_times_out_when_unmet() {
    // 1. Stop on decoded event match
    let out = run_cli(&[
        "capture",
        "--demo",
        "--stop-on-event",
        "address 0x62",
        "--post-trigger",
        "5ms",
        "--timeout",
        "5s",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let hit = parse_json(&out);
    assert_eq!(hit["triggered"], true);
    assert_eq!(hit["endReason"], "protocolTrigger");
    assert_eq!(hit["protocolTrigger"]["reason"], "event");
    assert_eq!(hit["protocolTrigger"]["stream"], "i2c");
    assert!(hit["protocolTrigger"]["matchedEvent"].is_object());

    // 2. Stop after N decoded events
    let out = run_cli(&[
        "capture",
        "--demo",
        "--stop-after-events",
        "5",
        "--timeout",
        "5s",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let count_hit = parse_json(&out);
    assert_eq!(count_hit["triggered"], true);
    assert_eq!(count_hit["endReason"], "protocolTrigger");
    assert_eq!(count_hit["protocolTrigger"]["reason"], "eventCount");
    assert!(
        count_hit["protocolTrigger"]["eventCount"]
            .as_u64()
            .expect("eventCount")
            >= 5
    );

    // 3. Unmet structured protocol stop times out with exit code 3
    let out = run_cli(&[
        "capture",
        "--demo",
        "--stop-stream",
        "i2c",
        "--stop-where",
        "address=0x7F",
        "--timeout",
        "400ms",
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

    // 4. Demo preset decoders survive --name overrides when pattern=protocol
    let out = run_cli(&[
        "capture",
        "--demo",
        "--name",
        "0=MY_SDA",
        "--stop-on-event",
        "address 0x62",
        "--post-trigger",
        "5ms",
        "--timeout",
        "5s",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let renamed_hit = parse_json(&out);
    assert_eq!(renamed_hit["endReason"], "protocolTrigger");

    // 5. Demo counter pattern has no preset decoders -> fails fast with cli.stopRequiresDecoder
    let out = run_cli(&[
        "capture",
        "--demo",
        "--option",
        "pattern=counter",
        "--stop-on-error",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let err_json: Value = serde_json::from_slice(&out.stderr).expect("json error");
    assert_eq!(err_json["error"]["code"], "cli.stopRequiresDecoder");
}

#[test]
fn assert_edge_cases_reject_missing_streams_channels_and_decoder_errors() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");

    // --forbid-event on a nonexistent stream must fail (exit 4), never false-green
    let out = run_cli(&[
        "assert",
        dsl_str,
        "--forbid-event",
        "nonexistent_stream:address 0x62",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let rep = parse_json(&out);
    assert_eq!(rep["passed"], false);
    assert_eq!(
        rep["checks"][0]["actual"],
        "no matching decoded stream found"
    );

    // Leading ':' escapes literal colons without splitting a stream prefix
    let out = run_cli(&["assert", dsl_str, "--forbid-event", ":foo:bar", "--json"]);
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // --no-errors must fail when an explicit decoder fails to start (missing channel)
    let out = run_cli(&[
        "assert",
        dsl_str,
        "--decoder",
        "i2c(scl=99,sda=98)",
        "--no-errors",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(4));
    let rep = parse_json(&out);
    assert_eq!(rep["passed"], false);
    assert!(
        rep["checks"][0]["actual"]
            .as_str()
            .expect("actual")
            .contains("failed")
    );

    // --active on a channel not in the capture fails with config error (exit 2)
    let out = run_cli(&["assert", dsl_str, "--active", "D99", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let err_json: Value = serde_json::from_slice(&out.stderr).expect("json error");
    assert_eq!(err_json["error"]["code"], "error.session.unknownChannel");
}

fn error_code(output: &Output) -> String {
    let err: Value = serde_json::from_slice(&output.stderr).expect("JSON error on stderr");
    err["error"]["code"]
        .as_str()
        .expect("error code")
        .to_owned()
}

#[test]
fn protocol_stop_counts_decoded_events_across_a_looping_ring() {
    // A 32 Ki-sample ring holds far fewer than 300 I²C events: the count must survive the
    // ring dropping its oldest ones.
    let out = run_cli(&[
        "capture",
        "--demo",
        "--samples",
        "32768",
        "--stop-after-events",
        "300",
        "--stop-stream",
        "i2c",
        "--timeout",
        "30s",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = parse_json(&out);
    assert_eq!(report["endReason"], "protocolTrigger");
    assert_eq!(report["sampleCount"], 32768);
    assert_eq!(report["protocolTrigger"]["reason"], "eventCount");
    assert_eq!(report["protocolTrigger"]["eventCount"], 300);
}

#[test]
fn protocol_stop_after_events_with_a_filter_stops_at_the_nth_match() {
    let out = run_cli(&[
        "capture",
        "--demo",
        "--samples",
        "1M",
        "--stop-where",
        "address=0x62",
        "--stop-after-events",
        "3",
        "--stop-stream",
        "i2c",
        "--timeout",
        "30s",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hit = &parse_json(&out)["protocolTrigger"];
    assert_eq!(hit["reason"], "eventCount");
    assert_eq!(hit["matchCount"], 3);
    assert_eq!(hit["matchedEvent"]["payload"]["address"], 0x62);
}

#[test]
fn protocol_stop_fails_fast_when_it_cannot_match_and_rejects_stray_options() {
    // The decoder reads channels that are not enabled: fail with its error, not a timeout.
    let started = std::time::Instant::now();
    let out = run_cli(&[
        "capture",
        "--demo",
        "--channels",
        "0-1",
        "--decoder",
        "i2c(scl=2,sda=3)",
        "--stop-on-error",
        "--timeout",
        "30s",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error_code(&out), "error.decode.missingChannels");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));

    let out = run_cli(&[
        "capture",
        "--demo",
        "--decoder",
        "i2c(scl=1,sda=0)",
        "--stop-on-error",
        "--stop-stream",
        "nosuch",
        "--timeout",
        "30s",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error_code(&out), "cli.unknownStopStream");

    for stray in [
        &["--stop-after-events", "0"][..],
        &["--stop-stream", "i2c"][..],
        &["--post-trigger", "5ms"][..],
    ] {
        let mut args = vec![
            "capture",
            "--demo",
            "--decoder",
            "i2c(scl=1,sda=0)",
            "--json",
        ];
        args.extend(stray);
        let out = run_cli(&args);
        assert_eq!(out.status.code(), Some(2), "{stray:?}");
        assert_eq!(error_code(&out), "cli.usage", "{stray:?}");
    }
}

#[test]
fn explicit_decoders_keep_the_demo_patterns_channel_names() {
    let out = run_cli(&[
        "capture",
        "--demo",
        "--samples",
        "32768",
        "--decoder",
        "i2c(scl=1,sda=0)",
        "--json",
    ]);
    assert!(out.status.success());
    let channels = &parse_json(&out)["channels"];
    assert_eq!(channels[0]["name"], "SDA");
    assert_eq!(channels[1]["name"], "SCL");
}

#[test]
fn assert_rules_take_camel_case_fields_and_reject_others() {
    let dsl = demo_protocol_dsl();
    let dsl_str = dsl.to_str().expect("utf-8 path");
    let rules = temp_path("camel-rules.json");
    std::fs::write(
        &rules,
        r#"[{ "kind": "noGlitches", "channel": "D0", "maxWidth": "10ns" },
            { "kind": "channelActivity", "channel": "D0", "expected": "active" }]"#,
    )
    .expect("write rules");
    let out = run_cli(&[
        "assert",
        dsl_str,
        "--rules",
        rules.to_str().expect("utf8"),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    std::fs::write(
        &rules,
        r#"[{ "kind": "noGlitches", "channel": "D0", "max_width": "10ns" }]"#,
    )
    .expect("write rules");
    let out = run_cli(&[
        "assert",
        dsl_str,
        "--rules",
        rules.to_str().expect("utf8"),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));
    let _ = std::fs::remove_file(rules);
}

/// An I²C bus as a VCD file: SCL and SDA, 5 µs to a step.
struct I2cVcd {
    text: String,
    tick: u32,
}

impl I2cVcd {
    fn new() -> Self {
        let text = "$timescale 1us $end\n$scope module bus $end\n\
                    $var wire 1 c scl $end\n$var wire 1 d sda $end\n\
                    $upscope $end\n$enddefinitions $end\n#0\n1c\n1d\n";
        Self {
            text: text.into(),
            tick: 0,
        }
    }

    fn set(&mut self, line: char, high: bool) {
        self.tick += 5;
        self.text
            .push_str(&format!("#{}\n{}{line}\n", self.tick, u8::from(high)));
    }

    fn start(&mut self) {
        self.set('d', true);
        self.set('c', true);
        self.set('d', false);
        self.set('c', false);
    }

    fn byte(&mut self, value: u8, ack: bool) {
        for bit in (0..8).rev().map(|n| value >> n & 1 == 1).chain([!ack]) {
            self.set('d', bit);
            self.set('c', true);
            self.set('c', false);
        }
    }

    fn stop(&mut self) {
        self.set('d', false);
        self.set('c', true);
        self.set('d', true);
        self.tick += 50;
        self.text.push_str(&format!("#{}\n", self.tick));
    }
}

#[test]
fn transcripts_show_measured_values_in_decimal_and_words_in_hex() {
    let mut bus = I2cVcd::new();
    // An LM75 at 48h: its temperature register, then the two bytes of 23.5 °C.
    bus.start();
    bus.byte(0x90, true);
    bus.byte(0x00, true);
    bus.start();
    bus.byte(0x91, true);
    bus.byte(0x17, true);
    bus.byte(0x80, false);
    bus.stop();
    let path = temp_path("measured.vcd");
    std::fs::write(&path, &bus.text).expect("write the capture");

    let output = run_cli(&[
        "decode",
        path.to_str().expect("utf-8 path"),
        "--decoder",
        "i2c(scl=0,sda=1) | lm75",
    ]);
    let _ = std::fs::remove_file(&path);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    let line = |kind: &str| {
        text.lines()
            .find(|line| line.contains(&format!("] {kind} ")))
            .unwrap_or_else(|| panic!("no {kind} in {text}"))
    };
    assert!(line("temperature").contains("value=23500000"), "{text}");
    assert!(line("byte").contains("value=0x17"), "{text}");
}
