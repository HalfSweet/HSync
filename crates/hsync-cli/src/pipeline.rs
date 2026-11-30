//! Decoder pipeline shorthand parser, JSON graph loader and automatic port wiring.
//!
//! Accepts concise pipeline expressions such as:
//! - `i2c(scl=0,sda=1)`
//! - `i2c(scl=SCL,sda=SDA) | eeprom24xx(address_bytes=2)`
//! - `spi(clk=0,cs=1,mosi=2,miso=3,mode=0) | spi-nor`
//! - `uart(line=4,baud=115200)`
//! - Raw `DecoderEntry` JSON object (`{ "nodes": ... }`)

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use hsync_core::ChannelIndex;
use hsync_session::{CatalogEntry, CatalogField, CatalogFieldKind, DecoderEntry};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use uiharu_registry::{Connection, NodeDescription};

use crate::error::CliError;
use crate::units::{parse_channel_list, parse_frequency_hz, resolve_channel};

/// Parses a `--decoder` argument (either shorthand chain or inline JSON) into a [`DecoderEntry`].
pub fn parse_decoder_spec(
    spec: &str,
    catalog: &[CatalogEntry],
    channel_names: &BTreeMap<ChannelIndex, String>,
) -> Result<DecoderEntry, CliError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("empty --decoder specification"));
    }
    if trimmed.starts_with('{') {
        let value: Value = serde_json::from_str(trimmed)
            .map_err(|err| CliError::usage(format!("invalid decoder JSON: {err}")))?;
        return entry_from_value(&value);
    }

    let stages = split_outside_brackets(trimmed, '|');
    if stages.is_empty() {
        return Err(CliError::usage("empty --decoder specification"));
    }

    let mut nodes: IndexMap<String, NodeDescription> = IndexMap::new();
    let mut connections: Vec<Connection> = Vec::new();
    let mut expose: IndexMap<String, String> = IndexMap::new();
    let mut built_stages: Vec<(String, &CatalogEntry)> = Vec::new();
    let mut label_parts: Vec<String> = Vec::new();

    for (stage_idx, raw_stage) in stages.iter().enumerate() {
        let (kind_name, raw_args) = parse_stage_call(raw_stage)?;
        let entry = find_catalog_entry(catalog, kind_name)?;
        let config = parse_stage_config(entry, raw_args, channel_names)?;

        // Generate a unique node name inside the pipeline (`spi`, `spi-nor`, or `spi_2`).
        let mut node_name = entry.name.clone();
        if nodes.contains_key(&node_name) {
            node_name = format!("{}_{}", entry.name, stage_idx + 1);
        }

        if stage_idx == 0 {
            let logic_in = entry
                .inputs
                .iter()
                .find(|port| port.schema == "logic.samples")
                .ok_or_else(|| {
                    let expected: Vec<&str> =
                        entry.inputs.iter().map(|p| p.schema.as_str()).collect();
                    let providers = upstream_providers(catalog, &expected);
                    let hint = if providers.is_empty() {
                        format!(
                            "`{}` expects input schema(s) [{}], not raw logic samples; pipe a bus decoder before it.",
                            entry.name,
                            expected.join(", ")
                        )
                    } else {
                        format!(
                            "`{}` expects [{}]; stack it after one of: {}",
                            entry.name,
                            expected.join(", "),
                            providers.join(", ")
                        )
                    };
                    CliError::config(
                        "cli.decoderNeedsUpstream",
                        format!("decoder '{}' cannot read raw logic samples directly", entry.name),
                        Some(hint),
                    )
                })?;
            connections.push(Connection {
                from: "source".into(),
                to: format!("{node_name}.{}", logic_in.port),
            });
        } else {
            // Wire every input of this stage from the nearest compatible upstream stage (or source).
            for input in &entry.inputs {
                if input.schema == "logic.samples" {
                    connections.push(Connection {
                        from: "source".into(),
                        to: format!("{node_name}.{}", input.port),
                    });
                    continue;
                }
                let matched = built_stages.iter().rev().find_map(|(up_name, up_entry)| {
                    up_entry
                        .outputs
                        .iter()
                        .find(|out| out.schema == input.schema)
                        .map(|out| format!("{up_name}.{}", out.port))
                });
                let Some(from_port) = matched else {
                    let up_schemas: Vec<String> = built_stages
                        .iter()
                        .flat_map(|(n, e)| {
                            e.outputs
                                .iter()
                                .map(move |o| format!("{n}.{} ({})", o.port, o.schema))
                        })
                        .collect();
                    return Err(CliError::config(
                        "cli.incompatibleStack",
                        format!(
                            "cannot connect '{}' input '{}' (expects '{}') to upstream outputs [{}]",
                            entry.name,
                            input.port,
                            input.schema,
                            up_schemas.join(", ")
                        ),
                        Some(format!(
                            "Run `hsync-cli catalog show {}` to see compatible upstream decoders.",
                            entry.name
                        )),
                    ));
                };
                connections.push(Connection {
                    from: from_port,
                    to: format!("{node_name}.{}", input.port),
                });
            }
        }

        for output in &entry.outputs {
            let stream_name = if entry.outputs.len() == 1 {
                node_name.clone()
            } else {
                format!("{node_name}.{}", output.port)
            };
            expose.insert(stream_name, format!("{node_name}.{}", output.port));
        }

        nodes.insert(
            node_name.clone(),
            NodeDescription {
                kind: entry.name.clone(),
                config: Value::Object(config),
            },
        );
        label_parts.push(entry.name.clone());
        built_stages.push((node_name, entry));
    }

    Ok(DecoderEntry {
        nodes,
        connections,
        expose,
        label: Some(label_parts.join(" -> ")),
        show: Value::Null,
        import: Value::Null,
    })
}

/// Loads a `--graph <file.json>` file as a [`DecoderEntry`]. Accepts either a full uiharu
/// `Description` (ignoring its `source` field) or an HSync `DecoderEntry`.
pub fn load_graph_file(path: &Path) -> Result<DecoderEntry, CliError> {
    let text = fs::read_to_string(path).map_err(|err| {
        CliError::runtime(
            "error.file.io",
            format!("cannot read graph file {}: {err}", path.display()),
            false,
            None,
        )
    })?;
    let value: Value = serde_json::from_str(&text).map_err(|err| {
        CliError::usage(format!(
            "invalid JSON in graph file {}: {err}",
            path.display()
        ))
    })?;
    entry_from_value(&value)
}

fn entry_from_value(value: &Value) -> Result<DecoderEntry, CliError> {
    let mut obj = value
        .as_object()
        .cloned()
        .ok_or_else(|| CliError::usage("decoder JSON must be an object with 'nodes'"))?;
    // Allow full uiharu pipeline files that include top-level `source`, `queue`, or `budget`.
    obj.remove("source");
    obj.remove("queue");
    obj.remove("budget");
    serde_json::from_value(Value::Object(obj))
        .map_err(|err| CliError::usage(format!("invalid decoder pipeline structure: {err}")))
}

/// Lists names of decoders in `catalog` whose input schema accepts any output of `entry`.
pub fn stackable_downstream(catalog: &[CatalogEntry], entry: &CatalogEntry) -> Vec<String> {
    let outputs: Vec<&str> = entry.outputs.iter().map(|o| o.schema.as_str()).collect();
    let mut names: Vec<String> = catalog
        .iter()
        .filter(|candidate| {
            candidate.name != entry.name
                && candidate
                    .inputs
                    .iter()
                    .any(|input| outputs.contains(&input.schema.as_str()))
        })
        .map(|c| c.name.clone())
        .collect();
    names.sort();
    names
}

/// Lists names of decoders in `catalog` that produce any of `schemas`.
pub fn upstream_providers(catalog: &[CatalogEntry], schemas: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = catalog
        .iter()
        .filter(|candidate| {
            candidate
                .outputs
                .iter()
                .any(|output| schemas.contains(&output.schema.as_str()))
        })
        .map(|c| c.name.clone())
        .collect();
    names.sort();
    names
}

fn find_catalog_entry<'a>(
    catalog: &'a [CatalogEntry],
    name: &str,
) -> Result<&'a CatalogEntry, CliError> {
    if let Some(found) = catalog.iter().find(|e| e.name.eq_ignore_ascii_case(name)) {
        return Ok(found);
    }
    let lower = name.to_lowercase();
    let suggestions: Vec<&str> = catalog
        .iter()
        .filter(|e| {
            e.name.to_lowercase().contains(&lower) || lower.contains(&e.name.to_lowercase())
        })
        .take(5)
        .map(|e| e.name.as_str())
        .collect();
    let hint = if suggestions.is_empty() {
        "Run `hsync-cli catalog` to list all available protocol decoders.".to_owned()
    } else {
        format!(
            "Did you mean: {}? Run `hsync-cli catalog --search {name}` for details.",
            suggestions.join(", ")
        )
    };
    Err(CliError::config(
        "cli.unknownDecoder",
        format!("unknown protocol decoder '{name}'"),
        Some(hint),
    ))
}

fn parse_stage_call(stage: &str) -> Result<(&str, Option<&str>), CliError> {
    let trimmed = stage.trim();
    if trimmed.is_empty() {
        return Err(CliError::usage("empty decoder stage in pipeline"));
    }
    if let Some(open) = trimmed.find('(') {
        if !trimmed.ends_with(')') {
            return Err(CliError::usage(format!(
                "missing closing ')' in decoder stage '{trimmed}'"
            )));
        }
        let name = trimmed[..open].trim();
        let inner = trimmed[open + 1..trimmed.len() - 1].trim();
        if name.is_empty() {
            return Err(CliError::usage(format!(
                "missing decoder name before '(' in '{trimmed}'"
            )));
        }
        Ok((name, (!inner.is_empty()).then_some(inner)))
    } else {
        Ok((trimmed, None))
    }
}

fn parse_stage_config(
    entry: &CatalogEntry,
    raw_args: Option<&str>,
    channel_names: &BTreeMap<ChannelIndex, String>,
) -> Result<Map<String, Value>, CliError> {
    let mut map = Map::new();
    let Some(args) = raw_args else {
        return Ok(map);
    };
    for pair in split_outside_brackets(args, ',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (key, raw_val) = pair.split_once('=').ok_or_else(|| {
            CliError::usage(format!(
                "invalid parameter '{pair}' for '{}': expected key=value",
                entry.name
            ))
        })?;
        let key = key.trim();
        let raw_val = raw_val.trim();
        let field = entry.config.iter().find(|f| f.name == key).ok_or_else(|| {
            let valid: Vec<&str> = entry.config.iter().map(|f| f.name.as_str()).collect();
            CliError::config(
                "cli.unknownDecoderOption",
                format!("decoder '{}' has no option '{key}'", entry.name),
                Some(format!(
                    "Valid options for '{}': {}",
                    entry.name,
                    if valid.is_empty() {
                        "(none)".to_owned()
                    } else {
                        valid.join(", ")
                    }
                )),
            )
        })?;
        let value = coerce_field_value(entry.name.as_str(), field, raw_val, channel_names)?;
        map.insert(field.name.clone(), value);
    }
    Ok(map)
}

fn is_optional_none(raw: &str) -> bool {
    raw.eq_ignore_ascii_case("none") || raw == "-"
}

fn coerce_field_value(
    decoder: &str,
    field: &CatalogField,
    raw: &str,
    channel_names: &BTreeMap<ChannelIndex, String>,
) -> Result<Value, CliError> {
    if field.optional && raw.eq_ignore_ascii_case("null") {
        return Ok(Value::Null);
    }
    match &field.kind {
        CatalogFieldKind::Channel => match resolve_channel(raw, channel_names) {
            Ok(ch) => Ok(Value::from(ch)),
            Err(_) if field.optional && is_optional_none(raw) => Ok(Value::Null),
            Err(err) => Err(err),
        },
        CatalogFieldKind::Channels { max } => {
            if field.optional && is_optional_none(raw) {
                return Ok(Value::Null);
            }
            let inner = raw
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(raw)
                .trim();
            if inner.is_empty() && field.optional {
                return Ok(Value::Array(Vec::new()));
            }
            let channels = parse_channel_list(inner, channel_names)?;
            if let Some(limit) = max
                && channels.len() > usize::from(*limit)
            {
                return Err(CliError::usage(format!(
                    "{decoder}.{}: at most {limit} channels allowed, got {}",
                    field.name,
                    channels.len()
                )));
            }
            Ok(Value::Array(
                channels.into_iter().map(Value::from).collect(),
            ))
        }
        CatalogFieldKind::Integer { min, max } => {
            if field.optional && is_optional_none(raw) {
                return Ok(Value::Null);
            }
            let parsed = parse_int_value(raw).ok_or_else(|| {
                CliError::usage(format!(
                    "{decoder}.{}: expected integer, got '{raw}'",
                    field.name
                ))
            })?;
            if let Some(lo) = min
                && parsed < *lo
            {
                return Err(CliError::usage(format!(
                    "{decoder}.{}: {parsed} is below minimum {lo}",
                    field.name
                )));
            }
            if let Some(hi) = max
                && parsed > *hi
            {
                return Err(CliError::usage(format!(
                    "{decoder}.{}: {parsed} exceeds maximum {hi}",
                    field.name
                )));
            }
            Ok(Value::from(parsed))
        }
        CatalogFieldKind::Bool => {
            if field.optional && is_optional_none(raw) {
                return Ok(Value::Null);
            }
            match raw.to_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => Ok(Value::Bool(true)),
                "false" | "0" | "no" | "off" => Ok(Value::Bool(false)),
                _ => Err(CliError::usage(format!(
                    "{decoder}.{}: expected boolean (true/false), got '{raw}'",
                    field.name
                ))),
            }
        }
        CatalogFieldKind::Enum { values } => {
            let unquoted = strip_quotes(raw);
            if let Some(matched) = values.iter().find(|v| v.eq_ignore_ascii_case(unquoted)) {
                Ok(Value::String(matched.clone()))
            } else if field.optional && is_optional_none(raw) {
                Ok(Value::Null)
            } else {
                Err(CliError::config(
                    "cli.invalidDecoderOption",
                    format!("{decoder}.{}: invalid value '{raw}'", field.name),
                    Some(format!("Allowed values: {}", values.join(", "))),
                ))
            }
        }
        CatalogFieldKind::Text => Ok(Value::String(strip_quotes(raw).to_owned())),
    }
}

fn parse_int_value(raw: &str) -> Option<i64> {
    let s = raw.trim().replace('_', "");
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        return i64::from_str_radix(bin, 2).ok();
    }
    if let Ok(v) = s.parse::<i64>() {
        return Some(v);
    }
    // Allow shorthand bitrates/frequencies like `115200`, `1M`, `500k`, `2MHz`.
    parse_frequency_hz(&s)
        .ok()
        .and_then(|v| i64::try_from(v).ok())
}

fn strip_quotes(s: &str) -> &str {
    s.strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .or_else(|| s.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
        .unwrap_or(s)
}

fn split_outside_brackets(input: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut in_quote: Option<char> = None;
    let mut start = 0usize;

    for (idx, ch) in input.char_indices() {
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            c if c == sep && depth_paren == 0 && depth_bracket == 0 => {
                parts.push(&input[start..idx]);
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stacked_shorthand_with_named_channels() {
        let catalog = hsync_session::catalog();
        let mut names = BTreeMap::new();
        names.insert(0, "CLK".into());
        names.insert(1, "CS".into());
        names.insert(2, "MOSI".into());
        names.insert(3, "MISO".into());

        let entry = parse_decoder_spec(
            "spi(clk=CLK,cs=CS,mosi=MOSI,miso=MISO,mode=0) | spi-nor",
            &catalog,
            &names,
        )
        .expect("parses stacked spi-nor");

        assert_eq!(entry.kinds(), vec!["spi", "spi-nor"]);
        assert_eq!(entry.connections.len(), 2);
        assert_eq!(entry.expose.len(), 2);
        let desc = entry.description(4, 25_000_000);
        uiharu_registry::build(&desc).expect("builds cleanly in uiharu");
    }

    #[test]
    fn rejects_device_decoder_without_bus_decoder() {
        let catalog = hsync_session::catalog();
        let err = parse_decoder_spec("spi-nor", &catalog, &BTreeMap::new())
            .expect_err("needs spi upstream");
        assert_eq!(err.code, "cli.decoderNeedsUpstream");
        assert!(err.hint.as_deref().is_some_and(|h| h.contains("spi")));
    }
}
