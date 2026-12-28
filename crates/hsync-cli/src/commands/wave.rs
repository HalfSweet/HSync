//! L3 local raw-waveform inspection commands:
//! - `hsync-cli transitions <file>`: exact lossless transition table
//! - `hsync-cli wave <file>`: Unicode ASCII timing diagram over a window

use std::path::Path;

use hsync_capture::cell;
use hsync_core::ChannelIndex;
use hsync_session::Workspace;
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::units::{
    Timestamp, format_ns_clean, format_samples_time, parse_channel_list, parse_position,
};

const DEFAULT_TRANSITION_LIMIT: usize = 100;
const DEFAULT_WAVE_WIDTH: usize = 80;

pub const TRANSITIONS_USAGE: &str = "\
hsync-cli transitions <file> [options]

  Extracts a lossless table of every sample where any selected channel changes level.

  Options:
      --channels <list>       Channels to include (default: all)
      --from <pos>            Start time/sample (default: 0)
      --to <pos>              End time/sample (default: end)
      --limit <N>             Maximum transition rows (default 100)
      --json                  Emit structured JSON
";

pub const WAVE_USAGE: &str = "\
hsync-cli wave <file> [options]

  Renders a compact Unicode timing diagram for text-based inspection of phase, setup/hold
  and edge alignment (legend: high=▔  low=▁  rise=╱  fall=╲  multi-edge=▓).

  Options:
      --channels <list>       Channels to render (default: all)
      --from <pos>            Start time/sample (default: 0)
      --to <pos>              End time/sample (default: end)
      --width <cols>          Diagram width in characters, 16..240 (default 80; never more
                              than one column per sample)
      --json                  Emit structured JSON including rendered rows
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TransitionView {
    at: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta_samples: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta_ns: Option<f64>,
    levels: Vec<u8>,
    changed: Vec<ChannelIndex>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TransitionsOutput {
    samplerate: u64,
    channels: Vec<hsync_session::ChannelSummary>,
    range_start: Timestamp,
    range_end: Timestamp,
    truncated: bool,
    rows: Vec<TransitionView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WaveChannelRow {
    channel: ChannelIndex,
    name: String,
    waveform: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WaveOutput {
    samplerate: u64,
    range_start: Timestamp,
    range_end: Timestamp,
    samples_per_col: f64,
    width: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger_column: Option<usize>,
    channels: Vec<WaveChannelRow>,
}

pub fn run_transitions(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["channels", "from", "to", "limit"])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("transitions requires <file>"))?;
    let limit: usize = args.parsed("limit", DEFAULT_TRANSITION_LIMIT)?;

    let mut workspace = Workspace::new();
    let summary = open_capture_file(&mut workspace, Path::new(file))?;
    let cap_arc = workspace.capture(summary.id)?;
    let capture = cap_arc.read();
    let names = channel_name_map(&summary);

    let rate = capture.samplerate();
    let len = capture.len();
    let trig = capture.trigger_sample();
    let from = match args.value("from") {
        Some(raw) => parse_position(raw, rate, len, trig)?,
        None => 0,
    };
    let to = match args.value("to") {
        Some(raw) => parse_position(raw, rate, len, trig)?,
        None => len,
    };
    if from > to {
        return Err(CliError::usage("--from must not exceed --to"));
    }

    let channels = match args.value("channels") {
        Some(raw) => parse_channel_list(raw, &names)?,
        None => summary.channels.iter().map(|c| c.index).collect(),
    };
    let (raw_rows, truncated) =
        capture
            .transitions(&channels, from..to, limit)
            .ok_or_else(|| {
                CliError::config(
                    "error.session.unknownChannel",
                    "one or more requested channels do not exist in this capture",
                    Some("Run `hsync-cli inspect <file>` to see available channels.".into()),
                )
            })?;

    let channel_summaries: Vec<hsync_session::ChannelSummary> = channels
        .iter()
        .map(|&index| hsync_session::ChannelSummary {
            index,
            name: names
                .get(&index)
                .cloned()
                .unwrap_or_else(|| index.to_string()),
        })
        .collect();

    let rows: Vec<TransitionView> = raw_rows
        .into_iter()
        .map(|row| TransitionView {
            at: Timestamp::of(row.sample, rate, trig),
            delta_samples: row.delta,
            delta_ns: row
                .delta
                .and_then(|d| (rate > 0).then_some(d as f64 * 1e9 / rate as f64)),
            levels: row.levels.into_iter().map(u8::from).collect(),
            changed: row.changed,
        })
        .collect();

    let out = TransitionsOutput {
        samplerate: rate,
        channels: channel_summaries,
        range_start: Timestamp::of(from, rate, trig),
        range_end: Timestamp::of(to, rate, trig),
        truncated,
        rows,
    };

    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }

    let ch_headers: Vec<String> = out
        .channels
        .iter()
        .map(|c| format!("D{}({})", c.index, c.name))
        .collect();
    outln!("Channels: {}", ch_headers.join(" "));
    outln!(
        "{:<10} {:<12} {:<10} {:<18} CHANGED",
        "SAMPLE",
        "TIME",
        "DELTA",
        "LEVELS"
    );
    for row in &out.rows {
        let time = format_samples_time(row.at.sample, rate);
        let delta = match (row.delta_samples, row.delta_ns) {
            (_, Some(ns)) => format!("+{}", format_ns_clean(ns)),
            (Some(s), None) => format!("+@{s}"),
            (None, None) => "init".into(),
        };
        let bits: String = row
            .levels
            .iter()
            .map(|&b| if b != 0 { '1' } else { '0' })
            .collect();
        let changed: Vec<String> = row.changed.iter().map(|c| format!("D{c}")).collect();
        outln!(
            "{:<10} {:<12} {:<10} {:<18} {}",
            row.at.sample,
            time,
            delta,
            bits,
            changed.join(",")
        );
    }
    if out.truncated {
        outln!("... (truncated at {limit} rows; narrow with --from/--to or increase --limit)");
    }
    Ok(())
}

pub fn run_wave(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["channels", "from", "to", "width"])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("wave requires <file>"))?;
    let width: usize = args.parsed("width", DEFAULT_WAVE_WIDTH)?;
    if !(16..=240).contains(&width) {
        return Err(CliError::usage("--width must be between 16 and 240"));
    }

    let mut workspace = Workspace::new();
    let summary = open_capture_file(&mut workspace, Path::new(file))?;
    let cap_arc = workspace.capture(summary.id)?;
    let capture = cap_arc.read();
    let names = channel_name_map(&summary);

    let rate = capture.samplerate();
    let len = capture.len();
    let trig = capture.trigger_sample();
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
    // A window narrower than --width columns would leave columns without samples (drawn as
    // gaps); show one column per sample instead.
    let width = width.min(usize::try_from(to - from).unwrap_or(usize::MAX));

    let channels = match args.value("channels") {
        Some(raw) => parse_channel_list(raw, &names)?,
        None => summary.channels.iter().map(|c| c.index).collect(),
    };

    let trigger_column = trig
        .filter(|&t| t >= from && t < to)
        .map(|t| (((t - from) as u128 * width as u128) / (to - from) as u128) as usize);

    let mut rows = Vec::new();
    for ch in channels {
        let Some(data) = capture.channel(ch) else {
            return Err(CliError::config(
                "error.session.unknownChannel",
                format!("capture has no channel D{ch}"),
                None,
            ));
        };
        let bins = data.bins(from, to, width);
        let waveform = render_bins(&bins);
        rows.push(WaveChannelRow {
            channel: ch,
            name: names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
            waveform,
        });
    }

    let out = WaveOutput {
        samplerate: rate,
        range_start: Timestamp::of(from, rate, trig),
        range_end: Timestamp::of(to, rate, trig),
        samples_per_col: (to - from) as f64 / width as f64,
        width,
        trigger_column,
        channels: rows,
    };

    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&out).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }

    let start_label = format_samples_time(from, rate);
    let end_label = format_samples_time(to, rate);
    let span_label = format_samples_time(to - from, rate);
    outln!(
        "Window: {start_label} .. {end_label} (span {span_label}, ~{:.2} samples/col)",
        out.samples_per_col
    );
    let pad = 14usize;
    if let Some(col) = out.trigger_column {
        let mut marker = vec![' '; width];
        if col < width {
            marker[col] = 'T';
        }
        let line: String = marker.into_iter().collect();
        outln!("{:<pad$} {line}", "trigger");
    }
    for row in &out.channels {
        let label = format!("D{} ({})", row.channel, row.name);
        let short: String = label.chars().take(pad).collect();
        outln!("{short:<pad$} {}", row.waveform);
    }
    outln!("legend: ▔=high  ▁=low  ╱=rise  ╲=fall  ▓=multi-edge");
    Ok(())
}

pub fn render_bins(bins: &[u8]) -> String {
    let mut out = String::with_capacity(bins.len() * 3);
    for &b in bins {
        let ch = if b & cell::EMPTY != 0 {
            ' '
        } else {
            let first = b & cell::FIRST_HIGH != 0;
            let last = b & cell::LAST_HIGH != 0;
            let trans = b & cell::TRANSITION != 0;
            match (first, last, trans) {
                (true, true, false) => '▔',
                (false, false, false) => '▁',
                (false, true, true) => '╱',
                (true, false, true) => '╲',
                (_, _, true) => '▓',
                (false, true, false) => '╱',
                (true, false, false) => '╲',
            }
        };
        out.push(ch);
    }
    out
}
