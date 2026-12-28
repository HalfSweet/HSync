//! `hsync-cli measure`: precision pulse, edge-count, glitch and cross-channel timing analysis.

use std::collections::BTreeMap;
use std::path::Path;

use hsync_capture::EdgeKind;
use hsync_core::{ChannelIndex, SampleIndex};
use hsync_session::Workspace;
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::units::{
    Timestamp, format_freq_hz, format_ns_clean, format_samples_time, parse_channel_list,
    parse_edge_kind, parse_position, parse_span_samples, parse_span_samples_floor, resolve_channel,
};

const DEFAULT_LIMIT: usize = 50;

pub const FLAGS: &[&str] = &["edges"];

pub const USAGE: &str = "\
hsync-cli measure <file> <mode> [options]

  Precision timing measurements over a capture (.hsync, .dsl, .vcd, .fst, .ghw).
  Specify one mode:

      --pulse <ch>@<pos>          Measure pulse width, period, frequency and duty cycle at <pos>
                                  (a pulse cut off by the capture start or end is marked
                                  truncated and has no period)
      --edges                     Count rising/falling edges over --from..--to for --channels
      --glitches <ch>             Find pulses on <ch> with width <= --max-width <dur|samples>
      --delta <chA:edge..chB:edge>
                                  Measure cross-channel delay from chA edge to next chB edge
                                  (e.g. CS:fall..CLK:rise or D0:rise..D1:fall)

  Shared options:
      --channels <list>           Channels for --edges (default: all)
      --from <pos>                Start time/sample (default: 0)
      --to <pos>                  End time/sample (default: end)
      --max-width <span>          Max pulse width for --glitches (e.g. 200ns or @5)
      --max-delta <span>          Max delay window for --delta (e.g. 10us)
      --limit <N>                 Max hits returned for --glitches/--delta (default 50)
      --json                      Emit structured JSON
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PulseOutput {
    channel: ChannelIndex,
    name: String,
    high: bool,
    start: Timestamp,
    end: Timestamp,
    /// Whether `start` is an edge rather than the start of the capture.
    start_is_edge: bool,
    /// Whether `end` is an edge rather than the end of the capture.
    end_is_edge: bool,
    /// The capture's start or end cuts the pulse off, so its width is a lower bound.
    truncated: bool,
    width_samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    width_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    period_samples: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    period_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    frequency_hz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duty_cycle: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EdgeRowOut {
    channel: ChannelIndex,
    name: String,
    rising: u64,
    falling: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GlitchRowOut {
    start: Timestamp,
    end: Timestamp,
    width_samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    width_ns: Option<f64>,
    high: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeltaHitOut {
    from: Timestamp,
    to: Timestamp,
    delta_samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta_ns: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeltaOutput {
    from_channel: ChannelIndex,
    from_edge: EdgeKind,
    to_channel: ChannelIndex,
    to_edge: EdgeKind,
    count: u64,
    min_samples: Option<u64>,
    median_samples: Option<u64>,
    p95_samples: Option<u64>,
    max_samples: Option<u64>,
    mean_samples: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    min_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    p95_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mean_ns: Option<f64>,
    truncated: bool,
    hits: Vec<DeltaHitOut>,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&[
        "pulse",
        "edges",
        "glitches",
        "delta",
        "channels",
        "from",
        "to",
        "max-width",
        "max-delta",
        "limit",
    ])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("measure requires <file>"))?;

    let modes = usize::from(args.value("pulse").is_some())
        + usize::from(args.flag("edges"))
        + usize::from(args.value("glitches").is_some())
        + usize::from(args.value("delta").is_some());
    if modes != 1 {
        return Err(CliError::usage(
            "measure requires exactly one of --pulse, --edges, --glitches, or --delta",
        ));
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
    if from > to {
        return Err(CliError::usage("--from must not exceed --to"));
    }
    let limit: usize = args.parsed("limit", DEFAULT_LIMIT)?;

    if let Some(spec) = args.value("pulse") {
        let (ch_str, pos_str) = spec.split_once('@').ok_or_else(|| {
            CliError::usage(format!(
                "invalid --pulse '{spec}': expected CH@POS (e.g. D0@1.5ms or SCL@1200)"
            ))
        })?;
        let ch = resolve_channel(ch_str, &names)?;
        let pos = if pos_str.trim().eq_ignore_ascii_case("end") && len > 0 {
            len - 1
        } else {
            parse_position(pos_str, rate, len, trig)?
        };
        let info = hsync_session::pulse(&capture, ch, pos)?
            .ok_or_else(|| CliError::usage("position lies outside the capture"))?;
        let width = info.end - info.start;
        // A pulse cut off by the capture start has no known start, so no period either;
        // `next_end` is already `None` when the end or the following run is cut off.
        let period = info
            .next_end
            .filter(|_| info.start_is_edge)
            .map(|next| next - info.start);
        let to_ns = |s: SampleIndex| (rate > 0).then_some(s as f64 * 1e9 / rate as f64);
        let out = PulseOutput {
            channel: ch,
            name: names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
            high: info.high,
            start: Timestamp::of(info.start, rate, trig),
            end: Timestamp::of(info.end, rate, trig),
            start_is_edge: info.start_is_edge,
            end_is_edge: info.end_is_edge,
            truncated: !info.start_is_edge || !info.end_is_edge,
            width_samples: width,
            width_ns: to_ns(width),
            period_samples: period,
            period_ns: period.and_then(to_ns),
            frequency_hz: period
                .filter(|&p| p > 0 && rate > 0)
                .map(|p| rate as f64 / p as f64),
            duty_cycle: period.filter(|&p| p > 0).map(|p| width as f64 / p as f64),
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
        } else {
            let cut = match (out.start_is_edge, out.end_is_edge) {
                (true, true) => "",
                (false, true) => "  [truncated by capture start]",
                (true, false) => "  [truncated by capture end]",
                (false, false) => "  [spans the whole capture]",
            };
            outln!(
                "Pulse on D{} ({}): level={} width={}{} ({} samples){cut}",
                out.channel,
                out.name,
                if out.high { "high(1)" } else { "low(0)" },
                if out.truncated { ">=" } else { "" },
                format_samples_time(out.width_samples, rate),
                out.width_samples
            );
            if let Some(p) = out.period_samples {
                let freq = out
                    .frequency_hz
                    .map(format_freq_hz)
                    .unwrap_or_else(|| "-".into());
                let duty = out
                    .duty_cycle
                    .map(|d| format!("{:.1}%", d * 100.0))
                    .unwrap_or_else(|| "-".into());
                outln!(
                    "  period={} ({p} samples)  freq={freq}  duty={duty}",
                    format_samples_time(p, rate)
                );
            }
        }
        return Ok(());
    }

    if args.flag("edges") {
        let channels = match args.value("channels") {
            Some(raw) => parse_channel_list(raw, &names)?,
            None => summary.channels.iter().map(|c| c.index).collect(),
        };
        let rows: Vec<EdgeRowOut> = if from >= to {
            for &ch in &channels {
                if capture.channel(ch).is_none() {
                    return Err(CliError::config(
                        "error.session.unknownChannel",
                        format!("capture has no channel D{ch}"),
                        None,
                    ));
                }
            }
            channels
                .into_iter()
                .map(|ch| EdgeRowOut {
                    channel: ch,
                    name: names.get(&ch).cloned().unwrap_or_else(|| ch.to_string()),
                    rising: 0,
                    falling: 0,
                })
                .collect()
        } else {
            let counts = hsync_session::edges(&capture, from, to.saturating_sub(1), &channels)?;
            counts
                .into_iter()
                .map(|e| EdgeRowOut {
                    channel: e.channel,
                    name: names
                        .get(&e.channel)
                        .cloned()
                        .unwrap_or_else(|| e.channel.to_string()),
                    rising: e.rising,
                    falling: e.falling,
                })
                .collect()
        };
        if json {
            outln!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "samplerate": rate,
                    "rangeStart": Timestamp::of(from, rate, trig),
                    "rangeEnd": Timestamp::of(to, rate, trig),
                    "channels": rows,
                }))
                .map_err(|e| CliError::runtime(
                    "cli.json",
                    e.to_string(),
                    false,
                    None
                ))?
            );
        } else {
            outln!(
                "Edges in {}..{}:",
                format_samples_time(from, rate),
                format_samples_time(to, rate)
            );
            for r in &rows {
                outln!(
                    "  D{:<3} {:<12} rising={:<8} falling={:<8} total={}",
                    r.channel,
                    r.name,
                    r.rising,
                    r.falling,
                    r.rising + r.falling
                );
            }
        }
        return Ok(());
    }

    if let Some(ch_str) = args.value("glitches") {
        let max_raw = args.value("max-width").ok_or_else(|| {
            CliError::usage("--glitches requires --max-width <dur|samples> (e.g. 200ns or @4)")
        })?;
        let ch = resolve_channel(ch_str, &names)?;
        let max_width = parse_span_samples_floor(max_raw, rate)?;
        let data = capture.channel(ch).ok_or_else(|| {
            CliError::config(
                "error.session.unknownChannel",
                format!("capture has no channel D{ch}"),
                None,
            )
        })?;
        let (hits, truncated) = data.find_glitches(from..to, max_width, limit);
        let rows: Vec<GlitchRowOut> = hits
            .into_iter()
            .map(|h| GlitchRowOut {
                start: Timestamp::of(h.start, rate, trig),
                end: Timestamp::of(h.end, rate, trig),
                width_samples: h.width,
                width_ns: (rate > 0).then_some(h.width as f64 * 1e9 / rate as f64),
                high: h.high,
            })
            .collect();
        if json {
            outln!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "channel": ch,
                    "maxWidthSamples": max_width,
                    "count": rows.len(),
                    "truncated": truncated,
                    "glitches": rows,
                }))
                .map_err(|e| CliError::runtime(
                    "cli.json",
                    e.to_string(),
                    false,
                    None
                ))?
            );
        } else {
            outln!(
                "Glitches on D{ch} (width <= {} / {max_width} samples): {} found{}",
                format_samples_time(max_width, rate),
                rows.len(),
                if truncated { " (truncated)" } else { "" }
            );
            for g in &rows {
                outln!(
                    "  [{}] level={} width={} ({} samples)",
                    format_samples_time(g.start.sample, rate),
                    if g.high { "1" } else { "0" },
                    format_samples_time(g.width_samples, rate),
                    g.width_samples
                );
            }
        }
        return Ok(());
    }

    if let Some(delta_spec) = args.value("delta") {
        let (ch_a, edge_a, ch_b, edge_b) = parse_delta_spec(delta_spec, &names)?;
        let max_delta = match args.value("max-delta") {
            Some(raw) => Some(parse_span_samples(raw, rate)?),
            None => None,
        };
        let stats = capture
            .measure_edge_deltas((ch_a, edge_a), (ch_b, edge_b), from..to, max_delta, limit)
            .ok_or_else(|| {
                CliError::config(
                    "error.session.unknownChannel",
                    "one of the channels in --delta does not exist in this capture",
                    None,
                )
            })?;
        let to_ns = |s: SampleIndex| (rate > 0).then_some(s as f64 * 1e9 / rate as f64);
        let out = DeltaOutput {
            from_channel: ch_a,
            from_edge: edge_a,
            to_channel: ch_b,
            to_edge: edge_b,
            count: stats.count,
            min_samples: stats.min,
            median_samples: stats.median,
            p95_samples: stats.p95,
            max_samples: stats.max,
            mean_samples: stats.mean,
            min_ns: stats.min.and_then(to_ns),
            median_ns: stats.median.and_then(to_ns),
            p95_ns: stats.p95.and_then(to_ns),
            max_ns: stats.max.and_then(to_ns),
            mean_ns: stats
                .mean
                .and_then(|m| (rate > 0).then_some(m * 1e9 / rate as f64)),
            truncated: stats.truncated,
            hits: stats
                .hits
                .into_iter()
                .map(|h| DeltaHitOut {
                    from: Timestamp::of(h.from_sample, rate, trig),
                    to: Timestamp::of(h.to_sample, rate, trig),
                    delta_samples: h.delta,
                    delta_ns: to_ns(h.delta),
                })
                .collect(),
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
        } else {
            outln!(
                "Edge delta D{}:{:?} -> D{}:{:?} ({} pairs)",
                ch_a,
                edge_a,
                ch_b,
                edge_b,
                out.count
            );
            if let (Some(min), Some(med), Some(p95), Some(max)) = (
                out.min_samples,
                out.median_samples,
                out.p95_samples,
                out.max_samples,
            ) {
                outln!(
                    "  min={}  median={}  p95={}  max={}",
                    format_samples_time(min, rate),
                    format_samples_time(med, rate),
                    format_samples_time(p95, rate),
                    format_samples_time(max, rate)
                );
            }
            for hit in out.hits.iter().take(20) {
                let d_str = hit
                    .delta_ns
                    .map(format_ns_clean)
                    .unwrap_or_else(|| format!("@{}", hit.delta_samples));
                outln!(
                    "  [{} -> {}] delta={d_str} ({} samples)",
                    format_samples_time(hit.from.sample, rate),
                    format_samples_time(hit.to.sample, rate),
                    hit.delta_samples
                );
            }
        }
    }
    Ok(())
}

pub fn parse_delta_spec(
    raw: &str,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<(ChannelIndex, EdgeKind, ChannelIndex, EdgeKind), CliError> {
    let (left, right) = raw.split_once("..").ok_or_else(|| {
        CliError::usage(format!(
            "invalid --delta '{raw}': expected CH_A:EDGE..CH_B:EDGE (e.g. CS:fall..CLK:rise)"
        ))
    })?;
    let parse_side = |side: &str| -> Result<(ChannelIndex, EdgeKind), CliError> {
        let (ch_str, edge_str) = side.split_once(':').ok_or_else(|| {
            CliError::usage(format!(
                "invalid --delta endpoint '{side}': expected CH:rise|fall|edge"
            ))
        })?;
        Ok((resolve_channel(ch_str, names)?, parse_edge_kind(edge_str)?))
    };
    let (ch_a, edge_a) = parse_side(left)?;
    let (ch_b, edge_b) = parse_side(right)?;
    Ok((ch_a, edge_a, ch_b, edge_b))
}
