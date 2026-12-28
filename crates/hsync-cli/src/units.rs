//! Parsing and formatting of frequencies, durations, byte limits, channel lists, trigger
//! specifications and dual-coordinate timestamps (sample index + physical time).

use std::collections::BTreeMap;
use std::time::Duration;

use hsync_capture::EdgeKind;
use hsync_core::{ChannelIndex, SampleIndex, TriggerCondition};
use serde::Serialize;

use crate::error::CliError;

/// Dual-coordinate timestamp emitted in JSON responses so agents never need to compute
/// `sample / samplerate` by hand.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Timestamp {
    pub sample: SampleIndex,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_ns: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_trigger_ns: Option<f64>,
}

impl Timestamp {
    /// Builds a timestamp from `sample`, `samplerate` (0 for external clock) and optional
    /// `trigger_sample`.
    pub fn of(sample: SampleIndex, samplerate: u64, trigger_sample: Option<SampleIndex>) -> Self {
        let time_ns = (samplerate > 0).then_some(sample as f64 * 1e9 / samplerate as f64);
        let rel_trigger_ns = (samplerate > 0)
            .then_some(trigger_sample)
            .flatten()
            .map(|trig| (sample as f64 - trig as f64) * 1e9 / samplerate as f64);
        Self {
            sample,
            time_ns,
            rel_trigger_ns,
        }
    }
}

/// Formats a duration in samples as SI time (or `@<N>` when `samplerate == 0`).
pub fn format_samples_time(samples: SampleIndex, samplerate: u64) -> String {
    if samplerate == 0 {
        format!("@{samples}")
    } else {
        let ns = samples as f64 * 1e9 / samplerate as f64;
        format_ns_clean(ns)
    }
}

/// Formats a signed nanosecond value cleanly (e.g. `12.5ms`, `-250us`, `40ns`).
pub fn format_ns_clean(ns: f64) -> String {
    let abs = ns.abs();
    if abs == 0.0 {
        "0ns".into()
    } else if abs >= 1e9 {
        trim_unit(ns / 1e9, "s")
    } else if abs >= 1e6 {
        trim_unit(ns / 1e6, "ms")
    } else if abs >= 1e3 {
        trim_unit(ns / 1e3, "us")
    } else {
        trim_unit(ns, "ns")
    }
}

/// Formats a frequency in Hz cleanly (`Hz`, `kHz`, `MHz`, `GHz`).
pub fn format_freq_hz(hz: f64) -> String {
    let abs = hz.abs();
    if abs >= 1e9 {
        trim_unit(hz / 1e9, "GHz")
    } else if abs >= 1e6 {
        trim_unit(hz / 1e6, "MHz")
    } else if abs >= 1e3 {
        trim_unit(hz / 1e3, "kHz")
    } else {
        trim_unit(hz, "Hz")
    }
}

/// Formats a byte count cleanly (`B`, `KiB`, `MiB`, `GiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        trim_unit(b / GIB, "GiB")
    } else if b >= MIB {
        trim_unit(b / MIB, "MiB")
    } else if b >= KIB {
        trim_unit(b / KIB, "KiB")
    } else {
        format!("{bytes}B")
    }
}

fn trim_unit(value: f64, unit: &str) -> String {
    let text = format!("{value:.3}");
    let trimmed = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text.as_str()
    };
    format!("{trimmed}{unit}")
}

fn f64_to_u64(value: f64, raw: &str, label: &str) -> Result<u64, CliError> {
    if !value.is_finite() || value < 0.0 || value > u64::MAX as f64 {
        return Err(CliError::usage(format!("{label} '{raw}' is out of range")));
    }
    Ok(value as u64)
}

/// Parses a frequency string such as `25MHz`, `100kHz`, `400k`, `1.4GHz`, or `25000000`.
pub fn parse_frequency_hz(raw: &str) -> Result<u64, CliError> {
    let s = raw.trim().replace('_', "");
    let lower = s.to_lowercase();
    let (num, mult) = if let Some(v) = lower.strip_suffix("ghz") {
        (v, 1e9)
    } else if let Some(v) = lower.strip_suffix('g') {
        (v, 1e9)
    } else if let Some(v) = lower.strip_suffix("mhz") {
        (v, 1e6)
    } else if let Some(v) = lower.strip_suffix('m') {
        (v, 1e6)
    } else if let Some(v) = lower.strip_suffix("khz") {
        (v, 1e3)
    } else if let Some(v) = lower.strip_suffix('k') {
        (v, 1e3)
    } else if let Some(v) = lower.strip_suffix("hz") {
        (v, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let parsed: f64 = num
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid frequency '{raw}' (e.g. 25MHz, 100kHz)")))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(CliError::usage(format!(
            "frequency '{raw}' must be a positive number"
        )));
    }
    f64_to_u64((parsed * mult).round(), raw, "frequency")
}

/// Parses a sample count string with optional SI suffixes (`10M`, `250k`, `1_000_000`).
pub fn parse_count(raw: &str) -> Result<u64, CliError> {
    let s = raw.trim().replace('_', "");
    let lower = s.to_lowercase();
    let (num, mult) = if let Some(v) = lower.strip_suffix('g') {
        (v, 1e9)
    } else if let Some(v) = lower.strip_suffix('m') {
        (v, 1e6)
    } else if let Some(v) = lower.strip_suffix('k') {
        (v, 1e3)
    } else {
        (lower.as_str(), 1.0)
    };
    let parsed: f64 = num
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid count '{raw}' (e.g. 1000000, 10M, 250k)")))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(CliError::usage(format!(
            "count '{raw}' must be non-negative"
        )));
    }
    f64_to_u64((parsed * mult).round(), raw, "count")
}

/// Parses a positive duration string such as `50ns`, `250us`, `250µs`, `100ms`, `2.5s`.
pub fn parse_duration_ns(raw: &str) -> Result<f64, CliError> {
    let s = raw.trim().replace('_', "");
    let lower = s.to_lowercase();
    let (num, mult) = if let Some(v) = lower.strip_suffix("ns") {
        (v, 1.0)
    } else if let Some(v) = lower.strip_suffix("us") {
        (v, 1e3)
    } else if let Some(v) = s.strip_suffix("µs").or_else(|| s.strip_suffix("μs")) {
        (v, 1e3)
    } else if let Some(v) = lower.strip_suffix("ms") {
        (v, 1e6)
    } else if let Some(v) = lower.strip_suffix('s') {
        (v, 1e9)
    } else {
        return Err(CliError::usage(format!(
            "invalid duration '{raw}': include a unit (ns, us, ms, s)"
        )));
    };
    let parsed: f64 = num
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid duration '{raw}'")))?;
    if !parsed.is_finite() || parsed < 0.0 {
        return Err(CliError::usage(format!(
            "duration '{raw}' must be a non-negative number"
        )));
    }
    let total = parsed * mult;
    if !total.is_finite() {
        return Err(CliError::usage(format!("duration '{raw}' is out of range")));
    }
    Ok(total)
}

/// Parses a wall-clock [`Duration`] (e.g. `10s`, `500ms`, `250us`).
pub fn parse_duration(raw: &str) -> Result<Duration, CliError> {
    let ns = parse_duration_ns(raw)?;
    Duration::try_from_secs_f64(ns / 1e9)
        .map_err(|_| CliError::usage(format!("duration '{raw}' is out of range")))
}

/// Parses a memory size limit (`512M`, `2G`, `256MiB`, `100MB`, or raw bytes).
pub fn parse_bytes(raw: &str) -> Result<u64, CliError> {
    let s = raw.trim().replace('_', "");
    let lower = s.to_lowercase();
    let (num, mult) = if let Some(v) = lower.strip_suffix("gib") {
        (v, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(v) = lower.strip_suffix("gb").or_else(|| lower.strip_suffix('g')) {
        (v, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(v) = lower.strip_suffix("mib") {
        (v, 1024.0 * 1024.0)
    } else if let Some(v) = lower.strip_suffix("mb").or_else(|| lower.strip_suffix('m')) {
        (v, 1024.0 * 1024.0)
    } else if let Some(v) = lower.strip_suffix("kib") {
        (v, 1024.0)
    } else if let Some(v) = lower.strip_suffix("kb").or_else(|| lower.strip_suffix('k')) {
        (v, 1024.0)
    } else if let Some(v) = lower.strip_suffix('b') {
        (v, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let parsed: f64 = num
        .trim()
        .parse()
        .map_err(|_| CliError::usage(format!("invalid byte size '{raw}' (e.g. 512M, 2G)")))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(CliError::usage(format!(
            "byte size '{raw}' must be positive"
        )));
    }
    f64_to_u64((parsed * mult).round(), raw, "byte size")
}

fn has_time_suffix(s: &str) -> bool {
    let lower = s.to_lowercase();
    lower.ends_with("ns")
        || lower.ends_with("us")
        || s.ends_with("µs")
        || s.ends_with("μs")
        || lower.ends_with("ms")
        || lower.ends_with('s')
}

/// Parses a sample span expressed either as a duration (`500ns`, `10us`) or a sample count (`@20`, `20`, `10k`).
pub fn parse_span_samples(raw: &str, samplerate: u64) -> Result<SampleIndex, CliError> {
    parse_span_samples_inner(raw, samplerate, false)
}

/// Like [`parse_span_samples`], but floors fractional durations so upper-bound checks
/// (such as glitch width `<= max_width`) never round up to flag wider pulses.
pub fn parse_span_samples_floor(raw: &str, samplerate: u64) -> Result<SampleIndex, CliError> {
    parse_span_samples_inner(raw, samplerate, true)
}

fn parse_span_samples_inner(
    raw: &str,
    samplerate: u64,
    floor: bool,
) -> Result<SampleIndex, CliError> {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('@') {
        return parse_count(rest);
    }
    if has_time_suffix(s) {
        let ns = parse_duration_ns(s)?;
        if samplerate == 0 {
            return Err(CliError::usage(format!(
                "time duration '{raw}' requires a non-zero capture sample rate; use @<samples> instead"
            )));
        }
        let exact = (ns * samplerate as f64) / 1e9;
        let scaled = if floor { exact.floor() } else { exact.round() };
        return f64_to_u64(scaled, raw, "sample span");
    }
    parse_count(s)
}

/// Parses a sample position inside a capture:
/// - `@12000` or `12000` (sample index)
/// - `end` (`len`)
/// - `12.5ms`, `500us`, `40ns`, `0.1s` (absolute time from sample 0)
/// - `t`, `t+500us`, `t-100us`, `t+@200`, `t-@50` (relative to `trigger_sample`)
pub fn parse_position(
    raw: &str,
    samplerate: u64,
    len: SampleIndex,
    trigger: Option<SampleIndex>,
) -> Result<SampleIndex, CliError> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("end") {
        return Ok(len);
    }
    if s.eq_ignore_ascii_case("start") {
        return Ok(0);
    }
    if s.eq_ignore_ascii_case("t") || s.eq_ignore_ascii_case("trigger") {
        return trigger.ok_or_else(|| {
            CliError::usage("trigger-relative position used on a capture without a trigger")
        });
    }
    if let Some(rest) = s.strip_prefix("t+").or_else(|| s.strip_prefix("T+")) {
        let base = trigger.ok_or_else(|| {
            CliError::usage("trigger-relative position used on a capture without a trigger")
        })?;
        let offset = parse_span_samples(rest, samplerate)?;
        return Ok(base.saturating_add(offset).min(len));
    }
    if let Some(rest) = s.strip_prefix("t-").or_else(|| s.strip_prefix("T-")) {
        let base = trigger.ok_or_else(|| {
            CliError::usage("trigger-relative position used on a capture without a trigger")
        })?;
        let offset = parse_span_samples(rest, samplerate)?;
        return Ok(base.saturating_sub(offset));
    }
    Ok(parse_span_samples(s, samplerate)?.min(len))
}

/// Resolves a single channel token (`0`, `D0`, `d3`, or a named channel like `SCL`) to its index.
pub fn resolve_channel(
    token: &str,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<ChannelIndex, CliError> {
    let s = token.trim();
    if let Ok(index) = s.parse::<ChannelIndex>() {
        return Ok(index);
    }
    if let Some(rest) = s.strip_prefix('D').or_else(|| s.strip_prefix('d'))
        && let Ok(index) = rest.parse::<ChannelIndex>()
    {
        return Ok(index);
    }
    for (&index, name) in names {
        if name.eq_ignore_ascii_case(s) {
            return Ok(index);
        }
    }
    Err(CliError::usage(format!(
        "unknown channel '{token}' (use index like 0, D0, or a named channel)"
    )))
}

/// Parses a comma-separated channel list with optional ranges (`0-7`, `D0-D3,D6`, `SCL,SDA`).
pub fn parse_channel_list(
    raw: &str,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<Vec<ChannelIndex>, CliError> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start, end)) = part.split_once('-') {
            // Only treat as range if both endpoints look like numeric/D-prefixed indices.
            let a = resolve_numeric_channel(start);
            let b = resolve_numeric_channel(end);
            if let (Ok(a), Ok(b)) = (a, b) {
                let (lo, hi) = (a.min(b), a.max(b));
                for ch in lo..=hi {
                    if !out.contains(&ch) {
                        out.push(ch);
                    }
                }
                continue;
            }
        }
        let ch = resolve_channel(part, names)?;
        if !out.contains(&ch) {
            out.push(ch);
        }
    }
    if out.is_empty() {
        return Err(CliError::usage(format!("empty channel list '{raw}'")));
    }
    Ok(out)
}

fn resolve_numeric_channel(token: &str) -> Result<ChannelIndex, CliError> {
    let s = token.trim();
    if let Ok(index) = s.parse::<ChannelIndex>() {
        return Ok(index);
    }
    if let Some(rest) = s.strip_prefix('D').or_else(|| s.strip_prefix('d'))
        && let Ok(index) = rest.parse::<ChannelIndex>()
    {
        return Ok(index);
    }
    Err(CliError::usage(format!("invalid channel index '{token}'")))
}

/// Parses a trigger condition word or DSView character (`R`/`rise`, `F`/`fall`, `C`/`both`/`edge`,
/// `1`/`high`, `0`/`low`, `X`/`none`).
pub fn parse_trigger_condition(raw: &str) -> Result<TriggerCondition, CliError> {
    match raw.trim().to_lowercase().as_str() {
        "r" | "rise" | "rising" => Ok(TriggerCondition::Rise),
        "f" | "fall" | "falling" => Ok(TriggerCondition::Fall),
        "c" | "both" | "edge" | "any" => Ok(TriggerCondition::Both),
        "1" | "h" | "high" => Ok(TriggerCondition::High),
        "0" | "l" | "low" => Ok(TriggerCondition::Low),
        "x" | "none" => Ok(TriggerCondition::None),
        _ => Err(CliError::usage(format!(
            "invalid trigger condition '{raw}' (expected R/rise, F/fall, C/both, 1/high, 0/low)"
        ))),
    }
}

/// Parses a trigger specification string such as `D0=R,D1=1` or `0=fall 3=high`.
pub fn parse_trigger_spec(
    raw: &str,
    names: &BTreeMap<ChannelIndex, String>,
) -> Result<Vec<(ChannelIndex, TriggerCondition)>, CliError> {
    let mut triggers = Vec::new();
    for item in raw.split([',', ' ']) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (ch_str, cond_str) = item.split_once('=').ok_or_else(|| {
            CliError::usage(format!(
                "invalid trigger item '{item}': expected CH=COND (e.g. D0=R,D1=1)"
            ))
        })?;
        let ch = resolve_channel(ch_str, names)?;
        let cond = parse_trigger_condition(cond_str)?;
        if cond != TriggerCondition::None {
            triggers.push((ch, cond));
        }
    }
    Ok(triggers)
}

/// Parses an edge direction (`rise`/`R`, `fall`/`F`, `both`/`edge`/`C`).
pub fn parse_edge_kind(raw: &str) -> Result<EdgeKind, CliError> {
    match raw.trim().to_lowercase().as_str() {
        "r" | "rise" | "rising" => Ok(EdgeKind::Rise),
        "f" | "fall" | "falling" => Ok(EdgeKind::Fall),
        "c" | "both" | "edge" | "any" => Ok(EdgeKind::Both),
        _ => Err(CliError::usage(format!(
            "invalid edge kind '{raw}' (expected rise, fall, or edge)"
        ))),
    }
}

/// Parses a JSON-like scalar value for CLI expressions (supports `0x..` hex, `0b..` binary,
/// integers, floats, booleans, `null`, or falls back to string).
pub fn parse_scalar_value(raw: &str) -> serde_json::Value {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
        && let Ok(n) = u64::from_str_radix(&hex.replace('_', ""), 16)
    {
        return serde_json::Value::from(n);
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B"))
        && let Ok(n) = u64::from_str_radix(&bin.replace('_', ""), 2)
    {
        return serde_json::Value::from(n);
    }
    if s.eq_ignore_ascii_case("true") {
        return serde_json::Value::Bool(true);
    }
    if s.eq_ignore_ascii_case("false") {
        return serde_json::Value::Bool(false);
    }
    if s.eq_ignore_ascii_case("null") {
        return serde_json::Value::Null;
    }
    if let Ok(n) = s.parse::<i64>() {
        return serde_json::Value::from(n);
    }
    if let Ok(n) = s.parse::<u64>() {
        return serde_json::Value::from(n);
    }
    if let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return serde_json::json!(f);
    }
    let unquoted = s
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
        .unwrap_or(s);
    serde_json::Value::String(unquoted.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frequencies_durations_and_positions() {
        assert_eq!(parse_frequency_hz("25MHz").expect("25M"), 25_000_000);
        assert_eq!(parse_frequency_hz("400k").expect("400k"), 400_000);
        assert_eq!(parse_frequency_hz("1.4GHz").expect("1.4G"), 1_400_000_000);
        assert_eq!(parse_duration_ns("250us").expect("us"), 250_000.0);
        assert_eq!(parse_duration_ns("1.5ms").expect("ms"), 1_500_000.0);
        assert_eq!(parse_bytes("512M").expect("512M"), 512 * 1024 * 1024);

        let pos = parse_position("t+10us", 1_000_000, 1000, Some(100)).expect("t+10us");
        assert_eq!(pos, 110);
        let pos = parse_position("t-25us", 1_000_000, 1000, Some(100)).expect("t-25us");
        assert_eq!(pos, 75);
        let pos = parse_position("@42", 1_000_000, 1000, None).expect("@42");
        assert_eq!(pos, 42);

        // SI sample counts without '@' must parse as counts, not time durations.
        assert_eq!(parse_span_samples("10k", 1_000_000).expect("10k"), 10_000);
        assert_eq!(parse_span_samples("1M", 1_000_000).expect("1M"), 1_000_000);
        // Floor helper must not round sub-sample durations up to 1 sample.
        assert_eq!(
            parse_span_samples_floor("500ns", 1_000_000).expect("500ns floor"),
            0
        );
        assert_eq!(
            parse_span_samples_floor("1500ns", 1_000_000).expect("1500ns floor"),
            1
        );
        // Huge durations must return Err instead of panicking.
        assert!(parse_duration("1e25s").is_err());
        assert!(parse_duration("1e305ms").is_err());
    }

    #[test]
    fn parses_channel_lists_and_triggers_with_names() {
        let mut names = BTreeMap::new();
        names.insert(0, "SCL".into());
        names.insert(1, "SDA".into());
        assert_eq!(
            parse_channel_list("D0-D2,SDA,5", &names).expect("channels"),
            vec![0, 1, 2, 5]
        );
        assert_eq!(
            parse_trigger_spec("SCL=R,SDA=0", &names).expect("trigger"),
            vec![(0, TriggerCondition::Rise), (1, TriggerCondition::Low)]
        );
    }
}
