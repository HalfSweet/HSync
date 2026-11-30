//! `hsync-cli export`: slice and convert captures between `.hsync`, `.dsl`, `.csv`, `.vcd`,
//! `.fst`, `.sr` (sigrok) and raw `.bin` (interleaved binary for `uiharu decode`).

use std::path::Path;

use hsync_session::{ExportKind, ExportRequest, Workspace};
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::units::{Timestamp, parse_channel_list, parse_position};

pub const FLAGS: &[&str] = &["every-sample"];

pub const USAGE: &str = "\
hsync-cli export <input> -o <output> [options]

  Exports or slices a capture (.hsync, .dsl, .vcd, .fst, .ghw) to another format.

  Options:
      -o, --out <file>        Destination file path (required)
      --format <fmt>          Explicit format: hsync, dsl, csv, vcd, fst, sr, bin
                              (inferred from output extension when omitted)
      --channels <list>       Channels to export (default: all)
      --from <pos>            Start time/sample (default: 0)
      --to <pos>              End time/sample (default: end)
      --every-sample          CSV only: emit one row per sample instead of per transition
      --json                  Emit structured JSON summary
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportOutput {
    input: String,
    output: String,
    format: String,
    channels: Vec<u16>,
    range_start: Timestamp,
    range_end: Timestamp,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["out", "format", "channels", "from", "to", "every-sample"])?;
    let input = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("export requires <input>"))?;
    let output = args
        .value("out")
        .ok_or_else(|| CliError::usage("export requires -o / --out <file>"))?;

    let out_path = Path::new(output);
    let format_name = match args.value("format") {
        Some(f) => f.to_lowercase(),
        None => out_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase)
            .ok_or_else(|| {
                CliError::usage(
                    "cannot infer export format from output path; pass --format hsync|dsl|csv|vcd|fst|sr|bin",
                )
            })?,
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
                "unsupported export format '{other}' (expected hsync, dsl, csv, vcd, fst, sr, or bin)"
            )));
        }
    };

    let mut workspace = Workspace::new();
    let summary = open_capture_file(&mut workspace, Path::new(input))?;
    let names = channel_name_map(&summary);
    let rate = summary.info.samplerate;
    let len = summary.info.sample_count;
    let trig = summary.info.trigger_sample;

    let from = match args.value("from") {
        Some(raw) => parse_position(raw, rate, len, trig)?,
        None => 0,
    };
    let to = match args.value("to") {
        Some(raw) => parse_position(raw, rate, len, trig)?,
        None => len,
    };
    if from >= to {
        return Err(CliError::usage("--from must be strictly less than --to"));
    }
    let range = (from > 0 || to < len).then_some((from, to.saturating_sub(1)));

    let channels = match args.value("channels") {
        Some(raw) => {
            let parsed = parse_channel_list(raw, &names)?;
            for &ch in &parsed {
                if !summary.channels.iter().any(|c| c.index == ch) {
                    return Err(CliError::config(
                        "error.session.unknownChannel",
                        format!("capture has no channel D{ch}"),
                        Some("Run `hsync-cli inspect <file>` to list available channels.".into()),
                    ));
                }
            }
            parsed
        }
        None => Vec::new(),
    };
    let exported_channels = if channels.is_empty() {
        summary.channels.iter().map(|c| c.index).collect()
    } else {
        channels.clone()
    };

    let source = workspace.export_source(summary.id)?;
    source.export(
        out_path,
        &ExportRequest {
            kind,
            every_sample: args.flag("every-sample"),
            range,
            channels,
        },
        &mut |_| true,
    )?;

    let report = ExportOutput {
        input: input.clone(),
        output: output.to_owned(),
        format: format_name,
        channels: exported_channels,
        range_start: Timestamp::of(from, rate, trig),
        range_end: Timestamp::of(to, rate, trig),
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
    } else {
        println!(
            "Exported {} -> {} ({}, {} ch, samples {}..{})",
            report.input,
            report.output,
            report.format,
            report.channels.len(),
            from,
            to
        );
    }
    Ok(())
}
