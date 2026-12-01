//! `hsync-cli`: standalone, agent-friendly command-line interface for HSync logic analyzers,
//! captures and protocol decoding.

#![forbid(unsafe_code)]

#[macro_use]
mod output;

mod args;
mod commands;
mod error;
mod mcp;
mod open;
mod pipeline;
mod resources;
mod stop_on;
mod transcript;
mod units;

use std::process::ExitCode;

use args::Args;
use error::CliError;
use resources::Resources;

const USAGE: &str = "\
hsync-cli — standalone command-line interface for HSync logic analyzers

  Environment & discovery:
    hsync-cli doctor                  Diagnose USB devices, firmware files and permissions
    hsync-cli devices [info <id>]     List connected analyzers or inspect one device's options
    hsync-cli catalog [show <proto>]  Browse built-in and custom uiharu protocol decoders
    hsync-cli mcp                     Start stateful stdio MCP (JSON-RPC 2.0) server for agents

  Capture & analysis:
    hsync-cli capture [options]       Capture from hardware or --demo (with timeout & --exec)
    hsync-cli inspect <file>          L0 signal triage: activity, edges, frequencies & bursts
    hsync-cli decode <file>           L1/L2 protocol decoding: summary, transcript, rows, NDJSON
    hsync-cli transitions <file>      L3 lossless multi-channel edge transition table
    hsync-cli wave <file>             L3 compact Unicode timing diagram over a window
    hsync-cli measure <file>          L3 pulse, edge counts, glitches and cross-channel deltas
    hsync-cli search <file>           Find raw logic/edge patterns or decoded protocol events
    hsync-cli diff <before> <after>   Compare two captures (signal metrics + first decode divergence)
    hsync-cli assert <file> [checks]  Evaluate declarative pass/fail assertions (exit 4 on failure)
    hsync-cli export <file> -o <out>  Slice and convert captures (.hsync/.dsl/.csv/.vcd/.fst/.sr/.bin)

  Global options (valid on every command):
    --json                            Emit structured JSON (including structured errors on stderr)
    --firmware-dir <dir>              Override firmware directory (or set HSYNC_FIRMWARE_DIR)
    --demo-file <file>                Override bundled demo protocol.dsl capture
    -h, --help                        Show command help
    -V, --version                     Show version

  Exit codes:
    0 = success, 1 = runtime/hardware/IO error, 2 = usage/config error,
    3 = trigger timeout, 4 = assertion failed
";

fn subcommand_usage(command: Option<&str>) -> &'static str {
    match command {
        Some("doctor") => commands::doctor::USAGE,
        Some("devices") => commands::devices::USAGE,
        Some("catalog") => commands::catalog::USAGE,
        Some("capture") => commands::capture::USAGE,
        Some("inspect") => commands::inspect::USAGE,
        Some("decode") => commands::decode::USAGE,
        Some("transitions") => commands::wave::TRANSITIONS_USAGE,
        Some("wave") => commands::wave::WAVE_USAGE,
        Some("measure") => commands::measure::USAGE,
        Some("search") => commands::search::USAGE,
        Some("diff") => commands::diff::USAGE,
        Some("assert") => commands::assert::USAGE,
        Some("export") => commands::export::USAGE,
        Some("mcp") => mcp::USAGE,
        _ => USAGE,
    }
}

fn flags_for(command: Option<&str>) -> Vec<&'static str> {
    let mut flags = Vec::new();
    match command {
        Some("capture") => flags.extend_from_slice(commands::capture::FLAGS),
        Some("decode") => flags.extend_from_slice(commands::decode::FLAGS),
        Some("measure") => flags.extend_from_slice(commands::measure::FLAGS),
        Some("search") => flags.extend_from_slice(commands::search::FLAGS),
        Some("assert") => flags.extend_from_slice(commands::assert::FLAGS),
        Some("export") => flags.extend_from_slice(commands::export::FLAGS),
        _ => {}
    }
    flags
}

fn options_for(command: Option<&str>) -> &'static [&'static str] {
    match command {
        Some("catalog") => &["category", "search", "input", "ir"],
        Some("capture") => &[
            "device",
            "channels",
            "analog",
            "name",
            "rate",
            "duration",
            "samples",
            "mode",
            "threshold",
            "option",
            "trigger",
            "trigger-json",
            "trigger-pos",
            "trigger-timeout",
            "timeout",
            "exec",
            "exec-grace",
            "stop-on-event",
            "stop-where",
            "stop-after-events",
            "stop-stream",
            "post-trigger",
            "max-memory",
            "out",
            "decoder",
            "graph",
            "ir",
        ],
        Some("inspect") => &["channels", "from", "to", "burst-gap", "max-bursts"],
        Some("decode") => &[
            "decoder", "graph", "ir", "save", "stream", "from", "to", "kind", "role", "where",
            "search", "view", "offset", "limit",
        ],
        Some("transitions") => &["channels", "from", "to", "limit"],
        Some("wave") => &["channels", "from", "to", "width"],
        Some("measure") => &[
            "pulse",
            "glitches",
            "delta",
            "channels",
            "from",
            "to",
            "max-width",
            "max-delta",
            "limit",
        ],
        Some("search") => &[
            "pattern", "query", "from", "to", "decoder", "graph", "ir", "limit",
        ],
        Some("diff") => &["channels", "decoder", "graph", "ir", "stream", "context"],
        Some("assert") => &[
            "min-events",
            "max-events",
            "expect-event",
            "forbid-event",
            "freq",
            "active",
            "constant-high",
            "constant-low",
            "no-glitches",
            "delta-bound",
            "rules",
            "decoder",
            "graph",
            "ir",
            "stream",
        ],
        Some("export") => &["out", "format", "channels", "from", "to"],
        _ => &[],
    }
}

fn dispatch(raw: Vec<String>) -> (bool, Result<(), CliError>) {
    let json_hint = raw.iter().any(|arg| arg == "--json");
    // Locate the first non-option token so `--json capture ...` and `capture --json ...` both work.
    let subcommand = first_positional(&raw).map(str::to_owned);
    let flags = flags_for(subcommand.as_deref());
    let options = options_for(subcommand.as_deref());
    let args = match Args::parse(raw, &flags, options, &[('o', "out")]) {
        Ok(args) => args,
        Err(err) => return (json_hint, Err(err)),
    };
    let json = args.flag("json");
    let command = args.positional().first().map(String::as_str);

    if args.flag("version") {
        if json {
            outln!(
                "{}",
                serde_json::json!({ "name": "hsync-cli", "version": env!("CARGO_PKG_VERSION") })
            );
        } else {
            outln!("hsync-cli {}", env!("CARGO_PKG_VERSION"));
        }
        return (json, Ok(()));
    }
    if args.flag("help") || command.is_none() {
        out!("{}", subcommand_usage(command));
        return (json, Ok(()));
    }

    let resources = Resources::discover(args.value("firmware-dir"), args.value("demo-file"));
    let result = match command {
        Some("doctor") => commands::doctor::run(&args, &resources, json),
        Some("devices") => commands::devices::run(&args, &resources, json),
        Some("catalog") => commands::catalog::run(&args, json),
        Some("capture") => commands::capture::run(&args, &resources, json),
        Some("inspect") => commands::inspect::run(&args, json),
        Some("decode") => commands::decode::run(&args, json),
        Some("transitions") => commands::wave::run_transitions(&args, json),
        Some("wave") => commands::wave::run_wave(&args, json),
        Some("measure") => commands::measure::run(&args, json),
        Some("search") => commands::search::run(&args, json),
        Some("diff") => commands::diff::run(&args, json),
        Some("assert") => commands::assert::run(&args, json),
        Some("export") => commands::export::run(&args, json),
        Some("mcp") => mcp::run(&args, &resources),
        Some(other) => Err(CliError::usage(format!(
            "unknown command '{other}' (run `hsync-cli --help` for commands)"
        ))),
        None => Ok(()),
    };
    (json, result)
}

fn first_positional(raw: &[String]) -> Option<&str> {
    let mut skip_next = false;
    for arg in raw {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == "--" {
            continue;
        }
        if let Some(rest) = arg.strip_prefix("--") {
            if !rest.contains('=') && args::GLOBAL_OPTIONS.contains(&rest) {
                skip_next = true;
            }
            continue;
        }
        if arg.starts_with('-') && arg.len() == 2 {
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

fn main() -> ExitCode {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let (json, outcome) = dispatch(raw);
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            err.print(json);
            err.exit_code()
        }
    }
}
