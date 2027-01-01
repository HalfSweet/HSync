//! `hsync-cli catalog`: self-discovery of built-in and loaded uiharu protocol decoders,
//! configuration schemas, stackable downstream decoders and shorthand examples.

use std::path::Path;

use hsync_session::{CatalogEntry, CatalogFieldKind, CatalogQuantity, Workspace};
use serde::Serialize;
use uiharu_registry::Unit;

use crate::args::Args;
use crate::error::CliError;
use crate::pipeline::{stackable_downstream, upstream_providers};

pub const USAGE: &str = "\
hsync-cli catalog [list | show <protocol>] [options]

  list                      List available protocol decoders
  show <protocol>           Show ports, config schema, events, stackable protocols and examples

  Options:
      --category <cat>      Filter list by category: bus, line, device
      --search <text>       Filter list by substring match on name or summary
      --input <schema>      Filter list by input schema (e.g. logic.samples, spi.events, i2c.events)
      --ir <file>           Load a custom uiharu DSL IR JSON module (repeatable)
      --json                Emit structured JSON
";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSummaryItem {
    pub name: String,
    pub category: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub summary: Option<String>,
    pub custom: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogShowOutput {
    pub entry: CatalogEntry,
    pub upstream_providers: Vec<String>,
    pub stackable_downstream: Vec<String>,
    pub example: String,
}

/// Filters `catalog` by optional category, substring search and input schema.
pub fn filter_catalog(
    catalog: &[CatalogEntry],
    category: Option<&str>,
    search: Option<&str>,
    input_filter: Option<&str>,
) -> Vec<CatalogSummaryItem> {
    let category = category.map(str::to_lowercase);
    let search = search.map(str::to_lowercase);
    let input_filter = input_filter.map(str::to_lowercase);
    catalog
        .iter()
        .filter(|entry| {
            if let Some(cat) = &category
                && !entry.category.eq_ignore_ascii_case(cat)
            {
                return false;
            }
            if let Some(inp) = &input_filter
                && !entry
                    .inputs
                    .iter()
                    .any(|p| p.schema.to_lowercase().contains(inp))
            {
                return false;
            }
            if let Some(q) = &search {
                let summary = entry_summary(entry).unwrap_or_default().to_lowercase();
                if !entry.name.to_lowercase().contains(q) && !summary.contains(q) {
                    return false;
                }
            }
            true
        })
        .map(|entry| CatalogSummaryItem {
            name: entry.name.clone(),
            category: entry.category.clone(),
            inputs: entry.inputs.iter().map(|p| p.schema.clone()).collect(),
            outputs: entry.outputs.iter().map(|p| p.schema.clone()).collect(),
            summary: entry_summary(entry),
            custom: entry.module.is_some(),
        })
        .collect()
}

/// Builds detailed protocol schema, stackable neighbors and shorthand example for `name`.
pub fn inspect_protocol(
    catalog: &[CatalogEntry],
    name: &str,
) -> Result<CatalogShowOutput, CliError> {
    let entry = catalog
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| {
            CliError::config(
                "cli.unknownDecoder",
                format!("unknown protocol '{name}'"),
                Some(format!(
                    "Run `hsync-cli catalog --search {name}` to search available protocols."
                )),
            )
        })?;

    let input_schemas: Vec<&str> = entry
        .inputs
        .iter()
        .filter(|p| p.schema != "logic.samples")
        .map(|p| p.schema.as_str())
        .collect();
    let upstreams = if input_schemas.is_empty() {
        Vec::new()
    } else {
        upstream_providers(catalog, &input_schemas)
    };
    let downstreams = stackable_downstream(catalog, entry);
    let example = build_example(entry, &upstreams);

    Ok(CatalogShowOutput {
        entry: entry.clone(),
        upstream_providers: upstreams,
        stackable_downstream: downstreams,
        example,
    })
}

pub fn run(args: &Args, json: bool) -> Result<(), CliError> {
    args.only(&["category", "search", "input", "ir"])?;
    let mut workspace = Workspace::new();
    for path in args.values("ir") {
        workspace.load_module(Path::new(path))?;
    }
    let catalog = workspace.catalog();
    let pos = args.positional();

    match pos.get(1).map(String::as_str) {
        None | Some("list") => list_catalog(args, &catalog, json),
        Some("show") => {
            let name = pos
                .get(2)
                .ok_or_else(|| CliError::usage("catalog show requires <protocol>"))?;
            show_protocol(&catalog, name, json)
        }
        Some(other) => {
            // Allow `hsync-cli catalog i2c` as a convenient shorthand for `catalog show i2c`.
            if catalog.iter().any(|e| e.name.eq_ignore_ascii_case(other)) {
                show_protocol(&catalog, other, json)
            } else {
                Err(CliError::usage(format!(
                    "unknown catalog subcommand or protocol '{other}' (try `catalog list` or `catalog show <protocol>`)"
                )))
            }
        }
    }
}

fn entry_summary(entry: &CatalogEntry) -> Option<String> {
    entry.locales.as_ref().and_then(|locales| {
        locales
            .get("en-US")
            .or_else(|| locales.get("en"))
            .or_else(|| locales.values().next())
            .and_then(|loc| loc.summary.clone())
    })
}

fn list_catalog(args: &Args, catalog: &[CatalogEntry], json: bool) -> Result<(), CliError> {
    let items = filter_catalog(
        catalog,
        args.value("category"),
        args.value("search"),
        args.value("input"),
    );

    if json {
        outln!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "count": items.len(),
                "decoders": items,
            }))
            .map_err(|e| CliError::runtime(
                "cli.json",
                e.to_string(),
                false,
                None
            ))?
        );
        return Ok(());
    }

    outln!(
        "{:<20} {:<8} {:<18} {:<20} SUMMARY",
        "PROTOCOL",
        "CAT",
        "INPUTS",
        "OUTPUTS"
    );
    for item in &items {
        let inputs = item.inputs.join(",");
        let outputs = item.outputs.join(",");
        let summary = item.summary.as_deref().unwrap_or("");
        outln!(
            "{:<20} {:<8} {:<18} {:<20} {summary}",
            item.name,
            item.category,
            inputs,
            outputs
        );
    }
    outln!(
        "\n{} protocol(s). Run `hsync-cli catalog show <protocol>` for config fields and examples.",
        items.len()
    );
    Ok(())
}

fn show_protocol(catalog: &[CatalogEntry], name: &str, json: bool) -> Result<(), CliError> {
    let out = inspect_protocol(catalog, name)?;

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

    outln!("{} ({})", out.entry.name, out.entry.category);
    if let Some(summary) = entry_summary(&out.entry) {
        outln!("  {summary}");
    }
    outln!("  inputs:");
    for p in &out.entry.inputs {
        outln!("    {}: {}", p.port, p.schema);
    }
    outln!("  outputs:");
    for p in &out.entry.outputs {
        outln!("    {}: {}", p.port, p.schema);
    }
    if !out.entry.config.is_empty() {
        outln!("  config:");
        for field in &out.entry.config {
            let kind = match &field.kind {
                CatalogFieldKind::Channel => "channel".to_owned(),
                CatalogFieldKind::Channels { max } => match max {
                    Some(m) => format!("channels(max={m})"),
                    None => "channels".to_owned(),
                },
                CatalogFieldKind::Integer { min, max } => match (min, max) {
                    (Some(a), Some(b)) => format!("int({a}..={b})"),
                    (Some(a), None) => format!("int(>={a})"),
                    (None, Some(b)) => format!("int(<={b})"),
                    (None, None) => "int".to_owned(),
                },
                CatalogFieldKind::Enum { values } => format!("enum[{}]", values.join("|")),
                CatalogFieldKind::Bool => "bool".to_owned(),
                CatalogFieldKind::Text => "text".to_owned(),
            };
            let opt = if field.optional { ", optional" } else { "" };
            let unit = field
                .quantity
                .as_ref()
                .map(|quantity| format!(", unit={}", quantity_text(quantity)))
                .unwrap_or_default();
            outln!(
                "    {:<18} {:<26} default={}{unit}{opt}",
                field.name,
                kind,
                field.default
            );
        }
    }
    outln!("  events ({}):", out.entry.events.len());
    for ev in &out.entry.events {
        let fields: Vec<String> = ev
            .fields
            .iter()
            .map(|field| match &field.quantity {
                Some(quantity) => format!("{} ({})", field.name, quantity_text(quantity)),
                None => field.name.clone(),
            })
            .collect();
        outln!("    {:<18} fields=[{}]", ev.kind, fields.join(", "));
    }
    if !out.upstream_providers.is_empty() {
        outln!("  stacks on: {}", out.upstream_providers.join(", "));
    }
    if !out.stackable_downstream.is_empty() {
        outln!(
            "  stackable downstream: {}",
            out.stackable_downstream.join(", ")
        );
    }
    outln!("  example: {}", out.example);
    Ok(())
}

/// The unit of a raw number and its scale: `tick`, `V×10^-6`.
fn quantity_text(quantity: &CatalogQuantity) -> String {
    let unit = match &quantity.unit {
        Unit::Named(unit) => unit.name(),
        Unit::Symbol { symbol } => symbol,
    };
    match quantity.exponent {
        0 => unit.to_owned(),
        exponent => format!("{unit}×10^{exponent}"),
    }
}

fn build_example(entry: &CatalogEntry, upstreams: &[String]) -> String {
    let mut kv = Vec::new();
    let mut next_ch = 0u16;
    for field in &entry.config {
        match &field.kind {
            CatalogFieldKind::Channel if !field.optional => {
                kv.push(format!("{}={next_ch}", field.name));
                next_ch += 1;
            }
            CatalogFieldKind::Channels { .. } if !field.optional => {
                kv.push(format!("{}=[0,1,2,3]", field.name));
            }
            _ => {}
        }
    }
    let stage = if kv.is_empty() {
        entry.name.clone()
    } else {
        format!("{}({})", entry.name, kv.join(","))
    };
    if let Some(up) = upstreams.first() {
        format!("hsync-cli decode capture.hsync --decoder '{up}(...) | {stage}'")
    } else {
        format!("hsync-cli decode capture.hsync --decoder '{stage}'")
    }
}
