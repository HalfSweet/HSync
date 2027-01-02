//! `hsync-cli diff`: before/after comparison of two captures at both the physical signal level
//! (activity, edges, duty cycle, frequency) and the decoded protocol stream level (counts,
//! errors and first transcript divergence).

use std::collections::BTreeMap;
use std::path::Path;

use hsync_capture::{ChannelActivity, ProfileOptions};
use hsync_core::ChannelIndex;
use hsync_session::{EventFilter, Workspace};
use serde::Serialize;

use crate::args::Args;
use crate::commands::decode::collect_summaries;
use crate::commands::inspect::{self, ChannelInspectView};
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::pipeline::{load_graph_file, parse_decoder_spec};
use crate::transcript::{Measured, TranscriptLine, build_transcript};
use crate::units::{format_freq_hz, parse_channel_list};

const DIFF_MAX_RAW_EVENTS: usize = 100_000;
const DIFF_LINE_LIMIT: usize = 25_000;

pub const USAGE: &str = "\
hsync-cli diff <before> <after> [options]

  Compares two captures (.hsync, .dsl, .vcd, .fst, .ghw) across per-channel signal metrics
  (activity, edges, duty cycle, frequency) and decoded protocol streams (counts, errors and
  first transcript divergence).

  Options:
      --channels <list>       Restrict signal comparison to these channels (default: all)
      --decoder <spec>        Attach explicit decoder shorthand to both captures (repeatable)
      --graph <file>          Attach decoder pipeline JSON file to both captures (repeatable)
      --ir <file>             Load custom uiharu DSL IR JSON module (repeatable)
      --stream <name>         Restrict decoded diff to this exposed stream (repeatable)
      --context <N>           Context lines around first divergence (default 2)
      --json                  Emit structured JSON
";

/// Per-channel signal difference between two captures.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelDiff {
    pub channel: ChannelIndex,
    pub name_before: Option<String>,
    pub name_after: Option<String>,
    pub activity_before: Option<ChannelActivity>,
    pub activity_after: Option<ChannelActivity>,
    pub rising_before: u64,
    pub rising_after: u64,
    pub falling_before: u64,
    pub falling_after: u64,
    pub edges_before: u64,
    pub edges_after: u64,
    pub edges_delta: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_level_before: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_level_after: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duty_before: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duty_after: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freq_before_hz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freq_after_hz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub freq_delta_percent: Option<f64>,
    pub changed: bool,
}

/// Exact point where two decoded transcripts first diverge.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Divergence {
    pub line_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<TranscriptLine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<TranscriptLine>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
}

/// Decoded stream comparison between two captures.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamDiff {
    pub stream: String,
    pub schema: String,
    pub events_before: u64,
    pub events_after: u64,
    pub errors_before: u64,
    pub errors_after: u64,
    pub transcript_lines_before: usize,
    pub transcript_lines_after: usize,
    /// Same totals and error counts, and no divergence in the transcript lines compared.
    pub identical: bool,
    /// Only the first transcript lines were compared (see `transcriptLinesBefore`/`After`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_divergence: Option<Divergence>,
}

/// Complete differential report across signal and protocol layers.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffReport {
    pub before_samplerate: u64,
    pub after_samplerate: u64,
    pub before_samples: u64,
    pub after_samples: u64,
    pub channels_changed: usize,
    pub streams_diverged: usize,
    pub identical: bool,
    /// Some stream was compared only in part (see [`StreamDiff::truncated`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub channels: Vec<ChannelDiff>,
    pub streams: Vec<StreamDiff>,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["channels", "decoder", "graph", "ir", "stream", "context"])?;
    let before_path = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("diff requires <before> and <after> capture files"))?;
    let after_path = args
        .positional()
        .get(2)
        .ok_or_else(|| CliError::usage("diff requires <before> and <after> capture files"))?;
    let context: usize = args.parsed("context", 2usize)?;

    let mut ws_before = Workspace::new();
    let mut ws_after = Workspace::new();
    for ir in args.values("ir") {
        ws_before.load_module(Path::new(ir))?;
        ws_after.load_module(Path::new(ir))?;
    }

    let sum_before = open_capture_file(&mut ws_before, Path::new(before_path))?;
    let sum_after = open_capture_file(&mut ws_after, Path::new(after_path))?;

    let specs = args.values("decoder");
    let graphs = args.values("graph");
    if !specs.is_empty() || !graphs.is_empty() {
        apply_decoders(&mut ws_before, sum_before.id, &specs, &graphs)?;
        apply_decoders(&mut ws_after, sum_after.id, &specs, &graphs)?;
    }

    let mut names = channel_name_map(&sum_before);
    for (ch, name) in channel_name_map(&sum_after) {
        names.entry(ch).or_insert(name);
    }
    let selected_channels = match args.value("channels") {
        Some(raw) => Some(parse_channel_list(raw, &names)?),
        None => None,
    };
    let stream_filters: Vec<String> = args
        .values("stream")
        .into_iter()
        .map(str::to_owned)
        .collect();

    let report = compute_diff(
        &ws_before,
        sum_before.id,
        &ws_after,
        sum_after.id,
        selected_channels.as_deref(),
        &stream_filters,
        context,
    )?;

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
        return Ok(());
    }

    print_human_diff(before_path, after_path, &report);
    Ok(())
}

/// Computes a full signal and decoded-stream diff between two loaded workspaces.
pub fn compute_diff(
    ws_before: &Workspace,
    id_before: u64,
    ws_after: &Workspace,
    id_after: u64,
    selected_channels: Option<&[ChannelIndex]>,
    stream_filters: &[String],
    context: usize,
) -> Result<DiffReport, CliError> {
    let sum_a = ws_before.summary().ok_or_else(|| {
        CliError::runtime(
            "error.session.noCapture",
            "before capture missing",
            false,
            None,
        )
    })?;
    let sum_b = ws_after.summary().ok_or_else(|| {
        CliError::runtime(
            "error.session.noCapture",
            "after capture missing",
            false,
            None,
        )
    })?;

    let cap_a = ws_before.capture(id_before)?;
    let cap_b = ws_after.capture(id_after)?;
    let guard_a = cap_a.read();
    let guard_b = cap_b.read();

    let insp_a = inspect::build_report(
        &guard_a,
        &sum_a,
        selected_channels,
        0..guard_a.len(),
        ProfileOptions::default(),
    );
    let insp_b = inspect::build_report(
        &guard_b,
        &sum_b,
        selected_channels,
        0..guard_b.len(),
        ProfileOptions::default(),
    );
    drop(guard_a);
    drop(guard_b);

    let map_a: BTreeMap<ChannelIndex, &ChannelInspectView> =
        insp_a.channels.iter().map(|c| (c.channel, c)).collect();
    let map_b: BTreeMap<ChannelIndex, &ChannelInspectView> =
        insp_b.channels.iter().map(|c| (c.channel, c)).collect();

    let mut all_ch: Vec<ChannelIndex> = map_a.keys().chain(map_b.keys()).copied().collect();
    all_ch.sort_unstable();
    all_ch.dedup();

    let mut channels = Vec::new();
    for ch in all_ch {
        let a = map_a.get(&ch).copied();
        let b = map_b.get(&ch).copied();
        let rising_a = a.map_or(0, |c| c.rising);
        let rising_b = b.map_or(0, |c| c.rising);
        let falling_a = a.map_or(0, |c| c.falling);
        let falling_b = b.map_or(0, |c| c.falling);
        let edges_a = rising_a + falling_a;
        let edges_b = rising_b + falling_b;
        let init_a = a.and_then(|c| c.initial_level);
        let init_b = b.and_then(|c| c.initial_level);
        let duty_a = a.and_then(|c| c.duty_cycle_high);
        let duty_b = b.and_then(|c| c.duty_cycle_high);
        let duty_changed = match (duty_a, duty_b) {
            (Some(da), Some(db)) => (db - da).abs() >= 0.01,
            (None, None) => false,
            _ => true,
        };
        let freq_a = a.and_then(|c| c.estimated_frequency_hz);
        let freq_b = b.and_then(|c| c.estimated_frequency_hz);
        let freq_delta_percent = match (freq_a, freq_b) {
            (Some(fa), Some(fb)) if fa > 0.0 => Some(((fb - fa) / fa) * 100.0),
            _ => None,
        };
        let act_a = a.map(|c| c.activity);
        let act_b = b.map(|c| c.activity);
        let changed = act_a != act_b
            || rising_a != rising_b
            || falling_a != falling_b
            || init_a != init_b
            || duty_changed
            || freq_delta_percent.is_some_and(|p| p.abs() >= 1.0);
        channels.push(ChannelDiff {
            channel: ch,
            name_before: a.map(|c| c.name.clone()),
            name_after: b.map(|c| c.name.clone()),
            activity_before: act_a,
            activity_after: act_b,
            rising_before: rising_a,
            rising_after: rising_b,
            falling_before: falling_a,
            falling_after: falling_b,
            edges_before: edges_a,
            edges_after: edges_b,
            edges_delta: edges_b as i64 - edges_a as i64,
            initial_level_before: init_a,
            initial_level_after: init_b,
            duty_before: duty_a,
            duty_after: duty_b,
            freq_before_hz: freq_a,
            freq_after_hz: freq_b,
            freq_delta_percent,
            changed,
        });
    }

    // Decoded streams comparison.
    let dec_a = ws_before.decoding(id_before)?;
    let dec_b = ws_after.decoding(id_after)?;
    dec_a.wait();
    dec_b.wait();

    let streams_a =
        extract_stream_transcripts(&dec_a, &ws_before.catalog(), &sum_a, stream_filters);
    let streams_b = extract_stream_transcripts(&dec_b, &ws_after.catalog(), &sum_b, stream_filters);

    let mut stream_names: Vec<String> = streams_a.keys().chain(streams_b.keys()).cloned().collect();
    stream_names.sort();
    stream_names.dedup();

    let streams: Vec<StreamDiff> = stream_names
        .into_iter()
        .map(|name| {
            let (a, b) = (streams_a.get(&name), streams_b.get(&name));
            diff_stream(name, a, b, context)
        })
        .collect();

    let channels_changed = channels.iter().filter(|c| c.changed).count();
    let streams_diverged = streams.iter().filter(|s| !s.identical).count();
    let identical = channels_changed == 0 && streams_diverged == 0;
    let truncated = streams.iter().any(|s| s.truncated);

    Ok(DiffReport {
        before_samplerate: sum_a.info.samplerate,
        after_samplerate: sum_b.info.samplerate,
        before_samples: sum_a.info.sample_count,
        after_samples: sum_b.info.sample_count,
        channels_changed,
        streams_diverged,
        identical,
        truncated,
        channels,
        streams,
    })
}

/// Compares stream `name` as decoded from the captures before (`a`) and after (`b`).
fn diff_stream(
    name: String,
    a: Option<&ExtractedStream>,
    b: Option<&ExtractedStream>,
    context: usize,
) -> StreamDiff {
    let schema = a.or(b).map(|s| s.schema.clone()).unwrap_or_default();
    let lines_a: &[TranscriptLine] = a.map_or(&[], |s| s.lines.as_slice());
    let lines_b: &[TranscriptLine] = b.map_or(&[], |s| s.lines.as_slice());

    let divergence = find_first_divergence(lines_a, lines_b, context);
    let truncated = a.is_some_and(|s| s.truncated) || b.is_some_and(|s| s.truncated);
    // A long stream is compared on its first lines only; equal totals and error counts
    // with no divergence there still count as identical, flagged `truncated`.
    let identical = a.is_some()
        && b.is_some()
        && divergence.is_none()
        && a.map_or(0, |s| s.total) == b.map_or(0, |s| s.total)
        && a.map_or(0, |s| s.errors) == b.map_or(0, |s| s.errors);

    StreamDiff {
        stream: name,
        schema,
        events_before: a.map_or(0, |s| s.total),
        events_after: b.map_or(0, |s| s.total),
        errors_before: a.map_or(0, |s| s.errors),
        errors_after: b.map_or(0, |s| s.errors),
        transcript_lines_before: lines_a.len(),
        transcript_lines_after: lines_b.len(),
        identical,
        truncated,
        first_divergence: divergence,
    }
}

struct ExtractedStream {
    schema: String,
    total: u64,
    errors: u64,
    lines: Vec<TranscriptLine>,
    truncated: bool,
}

fn extract_stream_transcripts(
    decoding: &hsync_session::DecodeSet,
    catalog: &[hsync_session::CatalogEntry],
    summary: &hsync_session::CaptureSummary,
    stream_filters: &[String],
) -> BTreeMap<String, ExtractedStream> {
    let mut out = BTreeMap::new();
    let rate = summary.info.samplerate;
    let trig = summary.info.trigger_sample;
    let filter = EventFilter::default();
    for dec in collect_summaries(decoding, summary, 0) {
        for st in dec.streams {
            if !stream_filters.is_empty()
                && !stream_filters
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(&st.name))
            {
                continue;
            }
            let key = if out.contains_key(&st.name) {
                format!("{}#{}", st.name, dec.index)
            } else {
                st.name.clone()
            };
            // One pass over the stream: paging through it rescanned it for every page.
            let mut rows = Vec::new();
            let mut raw_truncated = false;
            decoding.for_each_match(dec.index, st.index, &filter, 0, |row| {
                if rows.len() >= DIFF_MAX_RAW_EVENTS {
                    raw_truncated = true;
                    return false;
                }
                rows.push(row);
                true
            });
            let measured = Measured::of(catalog, &st.schema);
            let (lines, lines_truncated) =
                build_transcript(&st.schema, &measured, &rows, rate, trig, DIFF_LINE_LIMIT);
            out.insert(
                key,
                ExtractedStream {
                    schema: st.schema,
                    total: st.total,
                    errors: st.error_count,
                    lines,
                    truncated: raw_truncated || lines_truncated,
                },
            );
        }
    }
    out
}

fn find_first_divergence(
    a: &[TranscriptLine],
    b: &[TranscriptLine],
    context: usize,
) -> Option<Divergence> {
    let common = a.len().min(b.len());
    for i in 0..common {
        if a[i].text != b[i].text || a[i].error != b[i].error {
            let start = i.saturating_sub(context);
            let ctx = a[start..i].iter().map(|l| l.text.clone()).collect();
            return Some(Divergence {
                line_index: i,
                before: Some(a[i].clone()),
                after: Some(b[i].clone()),
                context_before: ctx,
            });
        }
    }
    if a.len() != b.len() {
        let start = common.saturating_sub(context);
        let ctx = a[start..common].iter().map(|l| l.text.clone()).collect();
        return Some(Divergence {
            line_index: common,
            before: a.get(common).cloned(),
            after: b.get(common).cloned(),
            context_before: ctx,
        });
    }
    None
}

fn apply_decoders(
    workspace: &mut Workspace,
    capture_id: u64,
    specs: &[&str],
    graphs: &[&str],
) -> Result<(), CliError> {
    let summary = workspace.summary().ok_or_else(|| {
        CliError::runtime("error.session.noCapture", "capture missing", false, None)
    })?;
    let names = channel_name_map(&summary);
    let catalog = workspace.catalog();
    let mut entries = Vec::new();
    for spec in specs {
        entries.push(parse_decoder_spec(spec, &catalog, &names)?);
    }
    for path in graphs {
        entries.push(load_graph_file(Path::new(path))?);
    }
    let values: Vec<serde_json::Value> = entries
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
    workspace.set_decoders(capture_id, serde_json::Value::Array(values))?;
    Ok(())
}

fn print_human_diff(before: &str, after: &str, report: &DiffReport) {
    outln!("Diff: {before} -> {after}");
    outln!(
        "  status: {} ({} channel(s) changed, {} stream(s) diverged)",
        if report.identical {
            "IDENTICAL"
        } else {
            "DIFFERENT"
        },
        report.channels_changed,
        report.streams_diverged
    );
    if report.truncated {
        outln!("  note: long streams were compared on their first transcript lines only");
    }
    let changed_ch: Vec<&ChannelDiff> = report.channels.iter().filter(|c| c.changed).collect();
    if !changed_ch.is_empty() {
        outln!("\nChanged channels:");
        for c in changed_ch {
            let name = c
                .name_after
                .as_deref()
                .or(c.name_before.as_deref())
                .unwrap_or("");
            let freq = match (c.freq_before_hz, c.freq_after_hz, c.freq_delta_percent) {
                (Some(a), Some(b), Some(pct)) => format!(
                    "  freq {} -> {} ({:+.2}%)",
                    format_freq_hz(a),
                    format_freq_hz(b),
                    pct
                ),
                _ => String::new(),
            };
            outln!(
                "  D{:<3} {:<10} edges {} -> {} ({:+}){freq}",
                c.channel,
                name,
                c.edges_before,
                c.edges_after,
                c.edges_delta
            );
        }
    }
    if !report.streams.is_empty() {
        outln!("\nDecoded streams:");
        for s in &report.streams {
            let status = if s.identical { "IDENTICAL" } else { "DIVERGED" };
            outln!(
                "  {:<14} ({}) {}: events {} -> {}, errors {} -> {}",
                s.stream,
                s.schema,
                status,
                s.events_before,
                s.events_after,
                s.errors_before,
                s.errors_after
            );
            if s.truncated {
                outln!(
                    "    partial: compared the first {} transcript line(s)",
                    s.transcript_lines_before.min(s.transcript_lines_after)
                );
            }
            if let Some(div) = &s.first_divergence {
                outln!(
                    "    first divergence at transcript line #{}:",
                    div.line_index
                );
                for ctx in &div.context_before {
                    outln!("      | {ctx}");
                }
                if let Some(b) = &div.before {
                    outln!("      - {}", b.text);
                }
                if let Some(a) = &div.after {
                    outln!("      + {}", a.text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hsync_capture::LogicCapture;
    use hsync_session::CaptureSource;

    use super::*;

    fn workspace_from_words(words: &[u64]) -> (Workspace, u64) {
        let mut cap = LogicCapture::new(1_000_000, [0]);
        cap.channel_mut(0).expect("ch 0").append_words(words);
        let mut ws = Workspace::new();
        let live = ws.begin_live(CaptureSource::Demo, cap, false, None);
        let id = live.summary.id;
        (ws, id)
    }

    #[test]
    fn channel_diff_detects_polarity_inversion_and_duty_change_with_equal_edges() {
        // 50% duty square wave vs its inverted twin: identical total edges and frequency,
        // different initial_level / rising vs falling counts.
        let (ws_a, id_a) = workspace_from_words(&[0xFFFF_0000_FFFF_0000; 8]);
        let (ws_b, id_b) = workspace_from_words(&[0x0000_FFFF_0000_FFFF; 8]);
        let inv = compute_diff(&ws_a, id_a, &ws_b, id_b, None, &[], 2).expect("diff");
        assert!(!inv.identical);
        assert_eq!(inv.channels_changed, 1);
        assert_eq!(inv.channels[0].edges_before, inv.channels[0].edges_after);
        assert_ne!(
            inv.channels[0].initial_level_before,
            inv.channels[0].initial_level_after
        );
        assert!(inv.channels[0].changed);

        // 25% duty vs 75% duty with identical rising/falling/total edges and initial_level.
        let (ws_25, id_25) = workspace_from_words(&[0xFF00_0000_FF00_0000; 8]);
        let (ws_75, id_75) = workspace_from_words(&[0xFFFF_FF00_FFFF_FF00; 8]);
        let duty = compute_diff(&ws_25, id_25, &ws_75, id_75, None, &[], 2).expect("diff");
        assert!(!duty.identical);
        assert_eq!(duty.channels_changed, 1);
        assert_eq!(
            duty.channels[0].rising_before,
            duty.channels[0].rising_after
        );
        assert_eq!(
            duty.channels[0].falling_before,
            duty.channels[0].falling_after
        );
        assert_eq!(
            duty.channels[0].initial_level_before,
            duty.channels[0].initial_level_after
        );
        assert!(duty.channels[0].changed);
    }

    fn extracted(lines: usize, total: u64, truncated: bool) -> ExtractedStream {
        let line = |i: usize| TranscriptLine {
            start: crate::units::Timestamp::of(i as u64, 1_000_000, None),
            end: crate::units::Timestamp::of(i as u64 + 1, 1_000_000, None),
            row_range: (i as u32, i as u32),
            error: false,
            text: format!("0x{i:02X}"),
        };
        ExtractedStream {
            schema: "uart.events".into(),
            total,
            errors: 0,
            lines: (0..lines).map(line).collect(),
            truncated,
        }
    }

    #[test]
    fn long_streams_equal_on_the_lines_compared_are_identical_but_flagged() {
        // Both streams hold more than the transcript limit: only the first lines compare.
        let a = extracted(DIFF_LINE_LIMIT, 30_000, true);
        let b = extracted(DIFF_LINE_LIMIT, 30_000, true);
        let same = diff_stream("uart".into(), Some(&a), Some(&b), 2);
        assert!(same.identical);
        assert!(same.truncated);
        assert!(same.first_divergence.is_none());

        // Different totals beyond the lines compared still diverge.
        let longer = extracted(DIFF_LINE_LIMIT, 30_001, true);
        let other = diff_stream("uart".into(), Some(&a), Some(&longer), 2);
        assert!(!other.identical);
        assert!(other.truncated);

        // So does a stream present on one side only.
        assert!(!diff_stream("uart".into(), Some(&a), None, 2).identical);
    }
}
