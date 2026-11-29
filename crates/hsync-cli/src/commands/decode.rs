//! `hsync-cli decode`: L1 stream summaries, L2 filtered rows, protocol-aware compact
//! transcripts and streaming NDJSON output over any capture file.

use std::collections::BTreeMap;
use std::path::Path;

use hsync_core::SampleIndex;
use hsync_session::{
    CaptureSummary, DecodeSet, DecodeState, EventFilter, EventRole, EventRow, FieldFilter, FieldOp,
    StreamSummary, Workspace,
};
use hsync_uiharu::Needle;
use serde::Serialize;

use crate::args::Args;
use crate::error::CliError;
use crate::open::{channel_name_map, open_capture_file};
use crate::pipeline::{load_graph_file, parse_decoder_spec};
use crate::transcript::{TranscriptLine, build_transcript, render_transcript_line};
use crate::units::{Timestamp, format_samples_time, parse_position, parse_scalar_value};

const DEFAULT_LIMIT: usize = 50;
const DEFAULT_ERROR_SAMPLES: usize = 10;
const TRANSCRIPT_PAGE_SIZE: u32 = 4_096;
const TRANSCRIPT_MAX_ROWS: usize = 100_000;

pub const FLAGS: &[&str] = &["errors-only", "all"];

pub const USAGE: &str = "\
hsync-cli decode <file> [options]

  Decodes a capture (.hsync, .dsl, .vcd, .fst, .ghw) using saved decoders or explicit
  --decoder / --graph pipelines. Defaults to L1 summary + bounded L2 compact transcript.

  Pipeline options:
      --decoder <spec>        Shorthand decoder chain (repeatable), e.g.:
                                'i2c(scl=0,sda=1)'
                                'spi(clk=0,cs=1,mosi=2,miso=3,mode=0) | spi-nor'
                                'uart(line=4,baud=115200)'
      --graph <file>          Full pipeline JSON file (repeatable)
      --ir <file>             Load custom uiharu DSL IR JSON module (repeatable)
      --save <out.hsync>      Save the capture with these decoders attached

  Filtering & views:
      --stream <name>         Restrict output to exposed stream name (repeatable)
      --from <pos>            Start time/sample (e.g. 10ms, t-100us, @5000)
      --to <pos>              End time/sample (e.g. 20ms, t+500us, end)
      --kind <kind>           Keep only events of this kind (repeatable)
      --role <role>           Keep only events of this role (repeatable: error, data, address, ...)
      --errors-only           Shorthand for --role error
      --where <expr>          Field filter (repeatable: address=0x50, value>=128, reason~=nack)
      --search <query>        Token/byte-sequence search (e.g. '0x4F 0x32' or 'nack')
      --view <mode>           Output view: summary | transcript (default) | rows | ndjson
      --offset <N>            Row offset for --view rows (default 0)
      --limit <N>             Max rows/lines to emit (default 50; ignored with --all on ndjson)
      --all                   Emit all matching events (for --view ndjson)
      --json                  Emit structured JSON
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Summary,
    Transcript,
    Rows,
    Ndjson,
}

/// Serializable summary of one decoded stream (L1).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSummaryReport {
    pub index: u32,
    pub name: String,
    pub kind: String,
    pub schema: String,
    pub total: u64,
    pub ended: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<Timestamp>,
    pub gaps: usize,
    pub by_kind: BTreeMap<String, u64>,
    pub by_role: BTreeMap<EventRole, u64>,
    pub error_count: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sample_errors: Vec<TimedEventRow>,
}

/// Serializable summary of one decoder pipeline (L1).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecoderSummaryReport {
    pub index: u32,
    pub label: String,
    pub kinds: Vec<String>,
    pub state: DecodeState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<CliError>,
    pub streams: Vec<StreamSummaryReport>,
}

/// An [`EventRow`] enriched with dual sample + physical time coordinates.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimedEventRow {
    pub index: u32,
    pub start: Timestamp,
    pub end: Timestamp,
    pub kind: String,
    pub role: EventRole,
    pub payload: serde_json::Value,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StreamDetailOutput {
    decoder: u32,
    stream: u32,
    name: String,
    kind: String,
    schema: String,
    summary: StreamSummaryReport,
    matched_events: u32,
    offset: u32,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    transcript: Option<Vec<TranscriptLine>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rows: Option<Vec<TimedEventRow>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DecodeOutput {
    samplerate: u64,
    sample_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<Timestamp>,
    decoders: Vec<DecoderSummaryReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    streams: Vec<StreamDetailOutput>,
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&[
        "decoder",
        "graph",
        "ir",
        "save",
        "stream",
        "from",
        "to",
        "kind",
        "role",
        "errors-only",
        "where",
        "search",
        "view",
        "offset",
        "limit",
        "all",
    ])?;
    let file = args
        .positional()
        .get(1)
        .ok_or_else(|| CliError::usage("decode requires <file>"))?;

    let view = match args.value("view").unwrap_or("transcript") {
        "summary" => ViewMode::Summary,
        "transcript" => ViewMode::Transcript,
        "rows" => ViewMode::Rows,
        "ndjson" => ViewMode::Ndjson,
        other => {
            return Err(CliError::usage(format!(
                "invalid --view '{other}' (expected summary, transcript, rows, or ndjson)"
            )));
        }
    };
    let offset: u32 = args.parsed("offset", 0u32)?;
    let limit: usize = args.parsed("limit", DEFAULT_LIMIT)?;

    let mut workspace = Workspace::new();
    for ir_path in args.values("ir") {
        workspace.load_module(Path::new(ir_path))?;
    }
    let mut summary = open_capture_file(&mut workspace, Path::new(file))?;
    let names = channel_name_map(&summary);
    let catalog = workspace.catalog();

    // Build explicit decoders if supplied; otherwise reuse decoders embedded in the file.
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

    if has_explicit || view == ViewMode::Ndjson {
        check_decoder_errors(&decoding)?;
    }

    if let Some(save_path) = args.value("save") {
        workspace.save(summary.id, Path::new(save_path), serde_json::json!({}))?;
    }

    let decoder_reports = collect_summaries(&decoding, &summary, DEFAULT_ERROR_SAMPLES);
    if decoder_reports.is_empty() {
        return Err(CliError::config(
            "cli.noDecoders",
            "capture has no saved decoders and none were passed",
            Some(
                "Pass --decoder 'i2c(scl=0,sda=1)' (or --graph <file>). Run `hsync-cli catalog` to browse protocols."
                    .into(),
            ),
        ));
    }

    let filter = build_event_filter(args, &summary)?;
    let stream_filters: Vec<String> = args
        .values("stream")
        .into_iter()
        .map(str::to_owned)
        .collect();
    let rate = summary.info.samplerate;
    let trig = summary.info.trigger_sample;

    if view == ViewMode::Ndjson {
        return emit_ndjson(
            &decoding,
            &decoder_reports,
            &stream_filters,
            &filter,
            rate,
            trig,
            offset,
            if args.flag("all") { usize::MAX } else { limit },
        );
    }

    let mut details = Vec::new();
    if view != ViewMode::Summary {
        for dec in &decoder_reports {
            for st in &dec.streams {
                if !stream_filters.is_empty()
                    && !stream_filters
                        .iter()
                        .any(|want| want.eq_ignore_ascii_case(&st.name))
                {
                    continue;
                }
                match view {
                    ViewMode::Rows => {
                        let Some(page) =
                            decoding.filter(dec.index, st.index, &filter, offset, limit as u32)
                        else {
                            continue;
                        };
                        let truncated =
                            (page.offset as usize + page.rows.len()) < page.total as usize;
                        let rows = page
                            .rows
                            .into_iter()
                            .map(|row| timed_row(row, rate, trig))
                            .collect();
                        details.push(StreamDetailOutput {
                            decoder: dec.index,
                            stream: st.index,
                            name: st.name.clone(),
                            kind: st.kind.clone(),
                            schema: st.schema.clone(),
                            summary: st.clone(),
                            matched_events: page.total,
                            offset: page.offset,
                            truncated,
                            transcript: None,
                            rows: Some(rows),
                        });
                    }
                    ViewMode::Transcript => {
                        let mut accum = Vec::new();
                        let mut cursor = offset;
                        let mut total_matched = 0u32;
                        let mut first_offset = offset;
                        let mut fetched_all = true;
                        let mut lines = Vec::new();
                        let mut lines_truncated = false;
                        loop {
                            let Some(page) = decoding.filter(
                                dec.index,
                                st.index,
                                &filter,
                                cursor,
                                TRANSCRIPT_PAGE_SIZE,
                            ) else {
                                break;
                            };
                            if accum.is_empty() {
                                first_offset = page.offset;
                            }
                            total_matched = page.total;
                            let got = page.rows.len();
                            accum.extend(page.rows);
                            cursor = cursor.saturating_add(got as u32);
                            fetched_all = cursor >= page.total || got == 0;
                            let (built, trunc) =
                                build_transcript(&st.schema, &accum, rate, trig, limit);
                            lines = built;
                            lines_truncated = trunc;
                            if lines_truncated || fetched_all || accum.len() >= TRANSCRIPT_MAX_ROWS
                            {
                                break;
                            }
                        }
                        details.push(StreamDetailOutput {
                            decoder: dec.index,
                            stream: st.index,
                            name: st.name.clone(),
                            kind: st.kind.clone(),
                            schema: st.schema.clone(),
                            summary: st.clone(),
                            matched_events: total_matched,
                            offset: first_offset,
                            truncated: lines_truncated || !fetched_all,
                            transcript: Some(lines),
                            rows: None,
                        });
                    }
                    ViewMode::Summary | ViewMode::Ndjson => {}
                }
            }
        }
    }

    let output = DecodeOutput {
        samplerate: rate,
        sample_count: summary.info.sample_count,
        trigger: trig.map(|s| Timestamp::of(s, rate, trig)),
        decoders: decoder_reports,
        streams: details,
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&output).map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }

    print_summaries(&output.decoders, rate);
    for st in &output.streams {
        println!(
            "\n--- stream '{}' ({}) [{} matched events] ---",
            st.name, st.schema, st.matched_events
        );
        if let Some(lines) = &st.transcript {
            for line in lines {
                println!("  {}", render_transcript_line(line, rate));
            }
            if st.truncated {
                println!(
                    "  ... (truncated at {} lines; use --limit, --from/--to, or --where to narrow)",
                    lines.len()
                );
            }
        }
        if let Some(rows) = &st.rows {
            for row in rows {
                let ts = format_samples_time(row.start.sample, rate);
                let err = if row.role == EventRole::Error {
                    " [ERROR]"
                } else {
                    ""
                };
                println!(
                    "  #{:<5} [{}] {:<14} {}{err}",
                    row.index, ts, row.kind, row.payload
                );
            }
            if st.truncated {
                println!(
                    "  ... (showing {} of {} matched events; pass --offset / --limit)",
                    rows.len(),
                    st.matched_events
                );
            }
        }
    }
    Ok(())
}

/// Collects L1 summaries for every decoder in `decoding`.
pub fn collect_summaries(
    decoding: &DecodeSet,
    capture_summary: &CaptureSummary,
    error_limit: usize,
) -> Vec<DecoderSummaryReport> {
    let rate = capture_summary.info.samplerate;
    let trig = capture_summary.info.trigger_sample;
    decoding
        .statuses()
        .into_iter()
        .map(|dec| {
            let streams = dec
                .streams
                .into_iter()
                .map(|st| {
                    let sum = decoding
                        .summary(dec.index, st.index, error_limit)
                        .unwrap_or(StreamSummary {
                            total: st.progress.events,
                            settled: st.progress.settled,
                            ended: st.progress.ended,
                            first_sample: None,
                            last_sample: None,
                            gaps: Vec::new(),
                            by_kind: BTreeMap::new(),
                            by_role: BTreeMap::new(),
                            error_count: 0,
                            sample_errors: Vec::new(),
                        });
                    StreamSummaryReport {
                        index: st.index,
                        name: st.name,
                        kind: st.kind,
                        schema: st.schema,
                        total: sum.total,
                        ended: sum.ended,
                        first: sum.first_sample.map(|s| Timestamp::of(s, rate, trig)),
                        last: sum.last_sample.map(|s| Timestamp::of(s, rate, trig)),
                        gaps: sum.gaps.len(),
                        by_kind: sum.by_kind,
                        by_role: sum.by_role,
                        error_count: sum.error_count,
                        sample_errors: sum
                            .sample_errors
                            .into_iter()
                            .map(|row| timed_row(row, rate, trig))
                            .collect(),
                    }
                })
                .collect();
            DecoderSummaryReport {
                index: dec.index,
                label: dec.label,
                kinds: dec.kinds,
                state: dec.state,
                error: dec.error.as_ref().map(CliError::from_ui_error),
                streams,
            }
        })
        .collect()
}

/// Prints L1 summaries cleanly for human output.
pub fn print_summaries(decoders: &[DecoderSummaryReport], samplerate: u64) {
    for dec in decoders {
        println!(
            "Decoder #{}: {} ({}) [{:?}]",
            dec.index,
            dec.label,
            dec.kinds.join(" -> "),
            dec.state
        );
        if let Some(err) = &dec.error {
            println!("  error: {}", err.message);
            if let Some(hint) = &err.hint {
                println!("  hint: {hint}");
            }
        }
        for st in &dec.streams {
            let span = match (&st.first, &st.last) {
                (Some(a), Some(b)) => format!(
                    "{}..{}",
                    format_samples_time(a.sample, samplerate),
                    format_samples_time(b.sample, samplerate)
                ),
                _ => "empty".into(),
            };
            let kinds: Vec<String> = st.by_kind.iter().map(|(k, c)| format!("{k}:{c}")).collect();
            println!(
                "  stream '{}' ({}): {} events, {} errors, span={} [{}]",
                st.name,
                st.schema,
                st.total,
                st.error_count,
                span,
                kinds.join(" ")
            );
            for err in st.sample_errors.iter().take(5) {
                println!(
                    "    ! error #{:<5} [{}] {} {}",
                    err.index,
                    format_samples_time(err.start.sample, samplerate),
                    err.kind,
                    err.payload
                );
            }
        }
    }
}

/// Returns an error if any decoder failed to initialize or failed during execution.
pub fn check_decoder_errors(decoding: &DecodeSet) -> Result<(), CliError> {
    for status in decoding.statuses() {
        if matches!(
            status.state,
            DecodeState::MissingChannels | DecodeState::Invalid | DecodeState::Failed
        ) {
            if let Some(ui_err) = &status.error {
                return Err(CliError::from_ui_error(ui_err));
            }
            return Err(CliError::config(
                "error.decode.invalid",
                format!("decoder #{} ({}) failed to start", status.index, status.label),
                Some("Run `hsync-cli catalog show <protocol>` to check required channels and options.".into()),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_ndjson(
    decoding: &DecodeSet,
    decoders: &[DecoderSummaryReport],
    stream_filters: &[String],
    filter: &EventFilter,
    rate: u64,
    trig: Option<SampleIndex>,
    offset: u32,
    limit: usize,
) -> Result<(), CliError> {
    let mut emitted = 0usize;
    let mut remaining_skip = offset;
    for dec in decoders {
        for st in &dec.streams {
            if emitted >= limit {
                return Ok(());
            }
            if !stream_filters.is_empty()
                && !stream_filters
                    .iter()
                    .any(|want| want.eq_ignore_ascii_case(&st.name))
            {
                continue;
            }
            let mut cursor = remaining_skip;
            let mut skipped_all_in_stream = false;
            while emitted < limit {
                let batch = (limit - emitted).min(1024) as u32;
                let Some(page) = decoding.filter(dec.index, st.index, filter, cursor, batch) else {
                    break;
                };
                if cursor >= page.total {
                    remaining_skip = cursor - page.total;
                    skipped_all_in_stream = true;
                    break;
                }
                remaining_skip = 0;
                if page.rows.is_empty() {
                    break;
                }
                let got = page.rows.len() as u32;
                for row in page.rows {
                    let line = serde_json::json!({
                        "decoder": dec.index,
                        "stream": st.name,
                        "schema": st.schema,
                        "index": row.index,
                        "start": Timestamp::of(row.start, rate, trig),
                        "end": Timestamp::of(row.end, rate, trig),
                        "kind": row.kind,
                        "role": row.role,
                        "event": row.payload,
                    });
                    println!("{line}");
                    emitted += 1;
                }
                cursor = cursor.saturating_add(got);
                if cursor >= page.total {
                    break;
                }
            }
            if !skipped_all_in_stream {
                remaining_skip = 0;
            }
        }
    }
    Ok(())
}

/// Converts an [`EventRow`] to a [`TimedEventRow`].
pub fn timed_row(row: EventRow, samplerate: u64, trigger: Option<SampleIndex>) -> TimedEventRow {
    TimedEventRow {
        index: row.index,
        start: Timestamp::of(row.start, samplerate, trigger),
        end: Timestamp::of(row.end, samplerate, trigger),
        kind: row.kind,
        role: row.role,
        payload: row.payload,
    }
}

fn build_event_filter(args: &Args, summary: &CaptureSummary) -> Result<EventFilter, CliError> {
    let rate = summary.info.samplerate;
    let len = summary.info.sample_count;
    let trig = summary.info.trigger_sample;

    let range = if args.value("from").is_some() || args.value("to").is_some() {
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
        Some(from..to)
    } else {
        None
    };

    let kinds: Vec<String> = args.values("kind").into_iter().map(str::to_owned).collect();
    let mut roles = Vec::new();
    if args.flag("errors-only") {
        roles.push(EventRole::Error);
    }
    for raw in args.values("role") {
        let role = parse_role(raw)?;
        if !roles.contains(&role) {
            roles.push(role);
        }
    }

    let needle = match args.value("search") {
        Some(q) => Some(
            Needle::parse(q).ok_or_else(|| CliError::usage("--search query cannot be empty"))?,
        ),
        None => None,
    };

    let mut fields = Vec::new();
    for expr in args.values("where") {
        fields.push(parse_where_expr(expr)?);
    }

    Ok(EventFilter {
        range,
        kinds,
        roles,
        needle,
        fields,
    })
}

pub fn parse_role(raw: &str) -> Result<EventRole, CliError> {
    match raw.trim().to_lowercase().as_str() {
        "framing" => Ok(EventRole::Framing),
        "address" => Ok(EventRole::Address),
        "command" => Ok(EventRole::Command),
        "control" => Ok(EventRole::Control),
        "data" => Ok(EventRole::Data),
        "check" => Ok(EventRole::Check),
        "handshake" => Ok(EventRole::Handshake),
        "line" => Ok(EventRole::Line),
        "error" => Ok(EventRole::Error),
        _ => Err(CliError::usage(format!(
            "unknown event role '{raw}' (expected framing, address, command, control, data, check, handshake, line, or error)"
        ))),
    }
}

/// Parses `--where` predicates: `field==val`, `field=val`, `field!=val`, `field>=val`,
/// `field<=val`, `field>val`, `field<val`, `field~=substring`.
pub fn parse_where_expr(expr: &str) -> Result<FieldFilter, CliError> {
    let ops = [
        ("~=", FieldOp::Contains),
        ("!=", FieldOp::Ne),
        (">=", FieldOp::Ge),
        ("<=", FieldOp::Le),
        ("==", FieldOp::Eq),
        ("=", FieldOp::Eq),
        (">", FieldOp::Gt),
        ("<", FieldOp::Lt),
    ];
    let mut best: Option<(usize, usize, FieldOp)> = None;
    for (token, op) in ops {
        if let Some(pos) = expr.find(token) {
            let replace = match best {
                None => true,
                Some((best_pos, best_len, _)) => {
                    pos < best_pos || (pos == best_pos && token.len() > best_len)
                }
            };
            if replace {
                best = Some((pos, token.len(), op));
            }
        }
    }
    if let Some((pos, len, op)) = best {
        let field = expr[..pos].trim();
        let raw_val = &expr[pos + len..];
        if field.is_empty() {
            return Err(CliError::usage(format!(
                "missing field name in --where '{expr}'"
            )));
        }
        return Ok(FieldFilter {
            field: field.to_owned(),
            op,
            value: parse_scalar_value(raw_val),
        });
    }
    Err(CliError::usage(format!(
        "invalid --where expression '{expr}' (use =, !=, >, >=, <, <=, or ~=)"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_where_expressions() {
        let f = parse_where_expr("address=0x50").expect("eq");
        assert_eq!(f.field, "address");
        assert_eq!(f.op, FieldOp::Eq);
        assert_eq!(f.value, serde_json::json!(0x50));

        let f = parse_where_expr("reason~=nack").expect("contains");
        assert_eq!(f.op, FieldOp::Contains);
        assert_eq!(f.value, serde_json::json!("nack"));

        // RHS containing another operator token must still split on the leftmost operator.
        let f = parse_where_expr("note=a!=b").expect("rhs op");
        assert_eq!(f.field, "note");
        assert_eq!(f.op, FieldOp::Eq);
        assert_eq!(f.value, serde_json::json!("a!=b"));

        let f = parse_where_expr("cond=x<=1").expect("rhs le");
        assert_eq!(f.field, "cond");
        assert_eq!(f.op, FieldOp::Eq);
        assert_eq!(f.value, serde_json::json!("x<=1"));
    }
}
