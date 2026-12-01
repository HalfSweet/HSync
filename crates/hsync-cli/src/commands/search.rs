//! `hsync-cli search`: search raw level/edge patterns (`--pattern`) or decoded protocol events
//! (`--query`) across a capture.

use std::collections::BTreeMap;
use std::path::Path;

use hsync_core::{ChannelIndex, SampleIndex};
use hsync_session::{EventFilter, PatternCondition, PatternLevel, SessionError, Workspace};
use hsync_uiharu::Needle;
use serde::Serialize;

use crate::args::Args;
use crate::commands::decode::check_decoder_errors;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::pipeline::{load_graph_file, parse_decoder_spec};
use crate::units::{Timestamp, format_samples_time, parse_position, resolve_channel};

const DEFAULT_LIMIT: usize = 50;

pub const FLAGS: &[&str] = &["reverse"];

pub const USAGE: &str = "\
hsync-cli search <file> (--pattern <spec> | --query <text>) [options]

  Finds level/edge patterns in raw samples or matching events across decoded streams.

  Modes (choose one):
      --pattern <spec>        Raw logic pattern (e.g. 'D0=R D1=1' or 'CS=F,CLK=0')
      --query <text>          Decoded event search (e.g. '0x4F 0x32' or 'address 0x50')

  Options:
      --from <pos>            Start time/sample (default: 0)
      --to <pos>              End time/sample (default: end)
      --reverse               Search backwards from --to to --from (for --pattern)
      --decoder <spec>        Attach decoder shorthand for --query (repeatable)
      --graph <file>          Attach decoder graph JSON for --query (repeatable)
      --ir <file>             Load custom uiharu DSL IR JSON module (repeatable)
      --limit <N>             Maximum hits returned (default 50)
      --json                  Emit structured JSON
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DecodedHitOut {
    decoder: u32,
    stream: u32,
    row: u32,
    start: Timestamp,
    end: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    payload: Option<serde_json::Value>,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&[
        "pattern", "query", "from", "to", "reverse", "decoder", "graph", "ir", "limit",
    ])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("search requires <file>"))?;
    let limit: usize = args.parsed("limit", DEFAULT_LIMIT)?;

    match (args.value("pattern"), args.value("query")) {
        (Some(pattern), None) => search_pattern(file, pattern, args, limit, json),
        (None, Some(query)) => search_decoded(file, query, args, limit, json),
        _ => Err(CliError::usage(
            "search requires exactly one of --pattern or --query",
        )),
    }
}

fn search_pattern(
    file: &str,
    raw_pattern: &str,
    args: &Args,
    limit: usize,
    json: bool,
) -> Result<(), CliError> {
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

    let conditions = parse_pattern(raw_pattern, &names)?;
    // `find_pattern` finds nothing on a missing channel; report the typo instead of 0 hits.
    if let Some(missing) = conditions
        .iter()
        .find(|c| capture.channel(c.channel).is_none())
    {
        return Err(SessionError::UnknownChannel(missing.channel).into());
    }
    let reverse = args.flag("reverse");
    let mut hits: Vec<SampleIndex> = Vec::new();
    let mut truncated = false;

    if from < to && len > 0 {
        if reverse {
            let mut cursor = to.min(len).saturating_sub(1);
            while let Some(hit) = capture.find_pattern(&conditions, cursor, false) {
                if hit < from {
                    break;
                }
                if hits.len() >= limit {
                    truncated = true;
                    break;
                }
                hits.push(hit);
                if hit == 0 {
                    break;
                }
                cursor = hit - 1;
            }
        } else {
            let mut cursor = from;
            while cursor < to {
                let Some(hit) = capture.find_pattern(&conditions, cursor, true) else {
                    break;
                };
                if hit >= to {
                    break;
                }
                if hits.len() >= limit {
                    truncated = true;
                    break;
                }
                hits.push(hit);
                cursor = hit.saturating_add(1);
            }
        }
    }

    let timed: Vec<Timestamp> = hits.iter().map(|&s| Timestamp::of(s, rate, trig)).collect();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "pattern": raw_pattern,
                "count": timed.len(),
                "truncated": truncated,
                "hits": timed,
            }))
            .map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
    } else {
        println!(
            "Pattern '{raw_pattern}': {} hit(s){}",
            timed.len(),
            if truncated { " (truncated)" } else { "" }
        );
        for t in &timed {
            println!(
                "  sample {:<10} ({})",
                t.sample,
                format_samples_time(t.sample, rate)
            );
        }
    }
    Ok(())
}

fn search_decoded(
    file: &str,
    query: &str,
    args: &Args,
    limit: usize,
    json: bool,
) -> Result<(), CliError> {
    if args.flag("reverse") {
        return Err(CliError::usage(
            "--reverse is only supported with --pattern, not --query",
        ));
    }
    let mut workspace = Workspace::new();
    for ir in args.values("ir") {
        workspace.load_module(Path::new(ir))?;
    }
    let mut summary = open_capture_file(&mut workspace, Path::new(file))?;
    let names = channel_name_map(&summary);
    let catalog = workspace.catalog();

    let explicit_specs = args.values("decoder");
    let explicit_graphs = args.values("graph");
    let has_explicit = !explicit_specs.is_empty() || !explicit_graphs.is_empty();
    if has_explicit {
        let mut entries = Vec::new();
        for spec in explicit_specs {
            entries.push(parse_decoder_spec(spec, &catalog, &names)?);
        }
        for path in explicit_graphs {
            entries.push(load_graph_file(Path::new(path))?);
        }
        let values: Vec<serde_json::Value> = entries
            .iter()
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| CliError::runtime("cli.json", e.to_string(), false, None))?;
        summary = workspace.set_decoders(summary.id, serde_json::Value::Array(values))?;
    }

    let decoding = workspace.decoding(summary.id)?;
    decoding.wait();
    if has_explicit {
        check_decoder_errors(&decoding)?;
    }
    let statuses = decoding.statuses();
    if statuses.is_empty() {
        return Err(CliError::config(
            "cli.noDecoders",
            "capture has no decoders to search",
            Some("Pass --decoder '...' alongside --query.".into()),
        ));
    }

    let rate = summary.info.samplerate;
    let len = summary.info.sample_count;
    let trig = summary.info.trigger_sample;
    let (hits, truncated) = if args.value("from").is_some() || args.value("to").is_some() {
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
        let needle =
            Needle::parse(query).ok_or_else(|| CliError::usage("--query cannot be blank"))?;
        let filter = EventFilter {
            range: Some(from..to),
            needle: Some(needle),
            ..EventFilter::default()
        };
        let mut all_hits = Vec::new();
        let mut any_truncated = false;
        let fetch = limit.saturating_add(1).min(u32::MAX as usize) as u32;
        for dec in statuses {
            for st in dec.streams {
                if let Some(page) = decoding.filter(dec.index, st.index, &filter, 0, fetch) {
                    if page.total as usize > page.rows.len() {
                        any_truncated = true;
                    }
                    for row in page.rows {
                        all_hits.push(DecodedHitOut {
                            decoder: dec.index,
                            stream: st.index,
                            row: row.index,
                            start: Timestamp::of(row.start, rate, trig),
                            end: Timestamp::of(row.end, rate, trig),
                            kind: Some(row.kind),
                            payload: Some(row.payload),
                        });
                    }
                }
            }
        }
        all_hits.sort_by_key(|h| (h.start.sample, h.decoder, h.stream, h.row));
        let trunc = any_truncated || all_hits.len() > limit;
        all_hits.truncate(limit);
        (all_hits, trunc)
    } else {
        let result = decoding
            .search(query)
            .ok_or_else(|| CliError::usage("--query cannot be blank"))?;
        let truncated = result.truncated || result.hits.len() > limit;
        let hits: Vec<DecodedHitOut> = result
            .hits
            .into_iter()
            .take(limit)
            .map(|hit| {
                let row = decoding
                    .stream(hit.decoder, hit.stream, None, false, hit.row, 1)
                    .and_then(|page| page.rows.into_iter().next());
                DecodedHitOut {
                    decoder: hit.decoder,
                    stream: hit.stream,
                    row: hit.row,
                    start: Timestamp::of(hit.start, rate, trig),
                    end: Timestamp::of(hit.end, rate, trig),
                    kind: row.as_ref().map(|r| r.kind.clone()),
                    payload: row.map(|r| r.payload),
                }
            })
            .collect();
        (hits, truncated)
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "query": query,
                "count": hits.len(),
                "truncated": truncated,
                "hits": hits,
            }))
            .map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
    } else {
        println!(
            "Search '{query}': {} hit(s){}",
            hits.len(),
            if truncated { " (truncated)" } else { "" }
        );
        for h in &hits {
            println!(
                "  dec#{} st#{} row#{:<5} [{}] {} {}",
                h.decoder,
                h.stream,
                h.row,
                format_samples_time(h.start.sample, rate),
                h.kind.as_deref().unwrap_or(""),
                h.payload
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

fn parse_pattern(
    raw: &str,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<Vec<PatternCondition>, CliError> {
    let mut out = Vec::new();
    for item in raw.split([',', ' ']) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (ch_str, level_str) = item.split_once('=').ok_or_else(|| {
            CliError::usage(format!(
                "invalid pattern term '{item}': expected CH=0|1|R|F|C (e.g. D0=R D1=1)"
            ))
        })?;
        let channel = resolve_channel(ch_str, names)?;
        let level = match level_str.trim().to_lowercase().as_str() {
            "0" | "l" | "low" => PatternLevel::Low,
            "1" | "h" | "high" => PatternLevel::High,
            "r" | "rise" | "rising" => PatternLevel::Rising,
            "f" | "fall" | "falling" => PatternLevel::Falling,
            "c" | "e" | "edge" | "both" => PatternLevel::Edge,
            _ => {
                return Err(CliError::usage(format!(
                    "invalid pattern level '{level_str}' (expected 0, 1, R, F, or C)"
                )));
            }
        };
        out.push(PatternCondition { channel, level });
    }
    if out.is_empty() {
        return Err(CliError::usage("--pattern cannot be empty"));
    }
    Ok(out)
}
