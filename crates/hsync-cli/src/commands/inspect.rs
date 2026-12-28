//! `hsync-cli inspect`: L0 signal triage and per-channel profiling with activity bursts,
//! pulse/frequency estimates and heuristic protocol hints.

use std::ops::Range;
use std::path::Path;

use hsync_capture::{
    ChannelActivity, DEFAULT_MAX_BURSTS, LogicCapture, ProfileOptions, PulseDistribution,
};
use hsync_core::{ChannelIndex, SampleIndex};
use hsync_session::{CaptureSummary, Workspace};
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::units::{
    Timestamp, format_freq_hz, format_samples_time, parse_channel_list, parse_position,
    parse_span_samples,
};

const STANDARD_BAUDS: &[u64] = &[
    1_200, 2_400, 4_800, 9_600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800, 921_600,
    1_000_000, 1_500_000, 2_000_000, 3_000_000,
];

pub const USAGE: &str = "\
hsync-cli inspect <file> [options]

  Produces a compact L0 signal profile of a capture (.hsync, .dsl, .vcd, .fst, .ghw):
  channel activity (constant low/high vs active), edge counts, duty cycle, pulse width
  statistics, estimated frequencies/baud rates, activity burst intervals and analog ranges.

  Options:
      --channels <list>       Channels to inspect (default: all)
      --from <pos>            Start position (sample, @N, 10ms, t-100us)
      --to <pos>              End position (sample, @N, 20ms, t+500us, end)
      --burst-gap <span>      Idle gap threshold splitting bursts (e.g. 100us or @2000; default: auto)
      --max-bursts <N>        Maximum activity bursts per channel (default 32)
      --json                  Emit structured JSON
";

/// Burst interval with dual sample/time coordinates.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BurstView {
    pub start: Timestamp,
    pub end: Timestamp,
    pub edges: u64,
}

/// Complete L0 profile of one logic channel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInspectView {
    pub channel: ChannelIndex,
    pub name: String,
    pub activity: ChannelActivity,
    pub initial_level: Option<bool>,
    pub final_level: Option<bool>,
    pub rising: u64,
    pub falling: u64,
    pub duty_cycle_high: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_edge: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_edge: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high_pulses: Option<PulseDistribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low_pulses: Option<PulseDistribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub periods: Option<PulseDistribution>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_frequency_hz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_min_bit_hz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_baud: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bursts: Vec<BurstView>,
    pub bursts_truncated: bool,
}

/// Complete L0 profile of one analog channel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogInspectView {
    pub channel: ChannelIndex,
    pub name: String,
    pub sample_count: u64,
    pub min_volts: f32,
    pub max_volts: f32,
    pub mean_volts: f64,
}

/// Top-level L0 signal inspection report.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InspectReport {
    pub samplerate: u64,
    pub sample_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Timestamp>,
    pub range_start: Timestamp,
    pub range_end: Timestamp,
    pub saved_decoders: Vec<String>,
    pub channels: Vec<ChannelInspectView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub analog: Vec<AnalogInspectView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["channels", "from", "to", "burst-gap", "max-bursts"])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("inspect requires <file>"))?;

    let mut workspace = Workspace::new();
    let summary = open_capture_file(&mut workspace, Path::new(file))?;
    let cap_arc = workspace.capture(summary.id)?;
    let capture = cap_arc.read();
    let names = channel_name_map(&summary);

    let len = capture.len();
    let rate = capture.samplerate();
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
    let selected = match args.value("channels") {
        Some(raw) => {
            let parsed = parse_channel_list(raw, &names)?;
            for &ch in &parsed {
                if !summary.channels.iter().any(|c| c.index == ch) {
                    return Err(CliError::config(
                        "error.session.unknownChannel",
                        format!("capture has no channel D{ch}"),
                        Some("Run `hsync-cli inspect <file>` without --channels to list available channels.".into()),
                    ));
                }
            }
            Some(parsed)
        }
        None => None,
    };
    let burst_gap = match args.value("burst-gap") {
        Some(raw) => Some(parse_span_samples(raw, rate)?),
        None => None,
    };
    let max_bursts: usize = args.parsed("max-bursts", DEFAULT_MAX_BURSTS)?;

    let report = build_report(
        &capture,
        &summary,
        selected.as_deref(),
        from..to,
        ProfileOptions {
            burst_gap,
            max_bursts,
            ..ProfileOptions::default()
        },
    );

    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
    } else {
        print_human_report(&report);
    }
    Ok(())
}

/// Builds an [`InspectReport`] over `range` for `selected` (or all) channels of `capture`.
pub fn build_report(
    capture: &LogicCapture,
    summary: &CaptureSummary,
    selected: Option<&[ChannelIndex]>,
    range: Range<SampleIndex>,
    options: ProfileOptions,
) -> InspectReport {
    let rate = capture.samplerate();
    let trig = capture.trigger_sample();
    let names = channel_name_map(summary);

    let channel_indices: Vec<ChannelIndex> = match selected {
        Some(list) => list.to_vec(),
        None => summary.channels.iter().map(|c| c.index).collect(),
    };

    let mut channels = Vec::new();
    for ch in channel_indices {
        let Some(profile) = capture.profile_channel(ch, range.clone(), options) else {
            continue;
        };
        let name = names.get(&ch).cloned().unwrap_or_else(|| ch.to_string());
        let suggested_baud = profile.estimated_min_bit_hz.and_then(nearest_standard_baud);
        let bursts = profile
            .bursts
            .into_iter()
            .map(|b| BurstView {
                start: Timestamp::of(b.start, rate, trig),
                end: Timestamp::of(b.end, rate, trig),
                edges: b.edges,
            })
            .collect();
        channels.push(ChannelInspectView {
            channel: ch,
            name,
            activity: profile.activity,
            initial_level: profile.initial_level,
            final_level: profile.final_level,
            rising: profile.rising,
            falling: profile.falling,
            duty_cycle_high: profile.duty_cycle_high,
            first_edge: profile.first_edge.map(|s| Timestamp::of(s, rate, trig)),
            last_edge: profile.last_edge.map(|s| Timestamp::of(s, rate, trig)),
            high_pulses: profile.high_pulses,
            low_pulses: profile.low_pulses,
            periods: profile.periods,
            estimated_frequency_hz: profile.estimated_frequency_hz,
            estimated_min_bit_hz: profile.estimated_min_bit_hz,
            suggested_baud,
            bursts,
            bursts_truncated: profile.bursts_truncated,
        });
    }

    let mut analog = Vec::new();
    for a in &summary.analog {
        if let Some(p) = capture.profile_analog(a.index, range.clone()) {
            analog.push(AnalogInspectView {
                channel: a.index,
                name: a.name.clone(),
                sample_count: p.sample_count,
                min_volts: p.min_volts,
                max_volts: p.max_volts,
                mean_volts: p.mean_volts,
            });
        }
    }

    let saved_decoders: Vec<String> = summary
        .decoders
        .as_ref()
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            hsync_session::DecoderEntry::parse(entry)
                .ok()
                .map(|d| d.kinds().join(" -> "))
        })
        .collect();

    let hints = build_hints(&channels, &saved_decoders);

    InspectReport {
        samplerate: rate,
        sample_count: capture.len(),
        duration_ns: (rate > 0).then_some(capture.len() as f64 * 1e9 / rate as f64),
        trigger: trig.map(|s| Timestamp::of(s, rate, trig)),
        range_start: Timestamp::of(range.start, rate, trig),
        range_end: Timestamp::of(range.end, rate, trig),
        saved_decoders,
        channels,
        analog,
        hints,
    }
}

/// Prints a concise, token-efficient human summary of an [`InspectReport`].
pub fn print_human_report(report: &InspectReport) {
    outln!(
        "Capture: {} samples ({}) @ {}",
        report.sample_count,
        format_samples_time(report.sample_count, report.samplerate),
        if report.samplerate > 0 {
            format_freq_hz(report.samplerate as f64)
        } else {
            "external clock".into()
        }
    );
    if let Some(trig) = &report.trigger {
        outln!(
            "  trigger: sample {} ({})",
            trig.sample,
            format_samples_time(trig.sample, report.samplerate)
        );
    }
    if !report.saved_decoders.is_empty() {
        outln!("  saved decoders: {}", report.saved_decoders.join(", "));
    }
    outln!(
        "\n{:<4} {:<12} {:<10} {:>8} {:>8} {:>6}  DETAILS",
        "CH",
        "NAME",
        "STATE",
        "RISING",
        "FALLING",
        "HIGH%"
    );
    for ch in &report.channels {
        let state = match ch.activity {
            ChannelActivity::Empty => "empty",
            ChannelActivity::ConstantLow => "low(0)",
            ChannelActivity::ConstantHigh => "high(1)",
            ChannelActivity::Active => "active",
        };
        let duty = ch
            .duty_cycle_high
            .map(|d| format!("{:5.1}%", d * 100.0))
            .unwrap_or_else(|| "   -  ".into());
        let mut details = Vec::new();
        if let Some(freq) = ch.estimated_frequency_hz {
            details.push(format!("f~{}", format_freq_hz(freq)));
        }
        if let Some(baud) = ch.suggested_baud {
            details.push(format!("baud~{baud}"));
        } else if let Some(bit_hz) = ch.estimated_min_bit_hz {
            details.push(format!("minbit~{}", format_freq_hz(bit_hz)));
        }
        if !ch.bursts.is_empty() {
            let first = &ch.bursts[0];
            let range_str = format!(
                "{}..{}",
                format_samples_time(first.start.sample, report.samplerate),
                format_samples_time(first.end.sample, report.samplerate)
            );
            if ch.bursts.len() == 1 && !ch.bursts_truncated {
                details.push(format!("burst=[{range_str}]"));
            } else {
                let plus = if ch.bursts_truncated { "+" } else { "" };
                details.push(format!(
                    "bursts={}{plus} first=[{range_str}]",
                    ch.bursts.len()
                ));
            }
        }
        outln!(
            "D{:<3} {:<12} {:<10} {:>8} {:>8} {:>6}  {}",
            ch.channel,
            ch.name,
            state,
            ch.rising,
            ch.falling,
            duty,
            details.join(", ")
        );
    }
    if !report.analog.is_empty() {
        outln!("\nAnalog channels:");
        for a in &report.analog {
            outln!(
                "  {:<8} min={:.3}V  max={:.3}V  mean={:.3}V  ({} samples)",
                a.name,
                a.min_volts,
                a.max_volts,
                a.mean_volts,
                a.sample_count
            );
        }
    }
    if !report.hints.is_empty() {
        outln!("\nHints:");
        for hint in &report.hints {
            outln!("  * {hint}");
        }
    }
}

fn nearest_standard_baud(bit_hz: f64) -> Option<u64> {
    STANDARD_BAUDS.iter().copied().find(|&baud| {
        let ratio = (bit_hz - baud as f64).abs() / baud as f64;
        ratio <= 0.06
    })
}

fn build_hints(channels: &[ChannelInspectView], saved_decoders: &[String]) -> Vec<String> {
    let mut hints = Vec::new();
    let active: Vec<&ChannelInspectView> = channels
        .iter()
        .filter(|c| c.activity == ChannelActivity::Active)
        .collect();
    if active.is_empty() && !channels.is_empty() {
        hints.push(
            "No logic transitions detected in any inspected channel; check probe connections, ground lead, threshold voltage, or trigger window."
                .into(),
        );
        return hints;
    }

    for ch in &active {
        if let (Some(hi), Some(lo), Some(periods), Some(freq)) = (
            &ch.high_pulses,
            &ch.low_pulses,
            &ch.periods,
            ch.estimated_frequency_hz,
        ) {
            let ratio = hi.median as f64 / lo.median.max(1) as f64;
            let low_jitter = periods.p5 > 0 && periods.p95 <= periods.p5.saturating_mul(2);
            if (0.7..=1.4).contains(&ratio) && low_jitter && ch.rising >= 20 {
                hints.push(format!(
                    "D{} ({}) looks like a clock line (~{}, {} rising edges).",
                    ch.channel,
                    ch.name,
                    format_freq_hz(freq),
                    ch.rising
                ));
            }
        }
        if let Some(baud) = ch.suggested_baud
            && ch.initial_level == Some(true)
            && ch.duty_cycle_high.is_some_and(|d| d > 0.3)
        {
            hints.push(format!(
                "D{} ({}) is idle-high with short pulse width matching ~{baud} baud (possible UART/async serial).",
                ch.channel, ch.name
            ));
        }
    }

    if !saved_decoders.is_empty() {
        hints.push(format!(
            "Capture already includes saved decoder(s) [{}]; run `hsync-cli decode <file>` to inspect them directly.",
            saved_decoders.join(", ")
        ));
    }
    hints
}
