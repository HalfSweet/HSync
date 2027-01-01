// SPDX-License-Identifier: Apache-2.0

//! Direct flat `u64`-slot `<->` JSON conversion matching the contracts' serde wire format:
//! tagged unions carry `"kind"` and declared field names, records carry snake-case field
//! names, external enums use strings or single-key objects, numeric enums use their numeric
//! wire values, and options use `null` for `None`.

use std::fmt::Write as _;

use serde_json::{Map, Value as Json};
use uiharu_core::PropValue;
use uiharu_ir::FieldJson;
use uiharu_ir::mir::{IntWidth, MirTy, TypeRef, TypeTable};

use crate::layout::{FieldLayout, Heap, LayoutId, LayoutKind, LayoutTable};
use crate::program::Program;

/// `camelCase` to `snake_case`: the wire name serde gives a record's field.
pub fn snake(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let chars: Vec<char> = name.chars().collect();
    for (index, &c) in chars.iter().enumerate() {
        if c == '-' || c == ' ' {
            out.push('_');
        } else if c.is_ascii_uppercase() {
            let prev_lower = index > 0 && chars[index - 1].is_ascii_lowercase();
            let prev_digit = index > 0 && chars[index - 1].is_ascii_digit();
            let next_lower = chars.get(index + 1).is_some_and(|n| n.is_ascii_lowercase());
            let prev_upper = index > 0 && chars[index - 1].is_ascii_uppercase();
            if index > 0 && (prev_lower || prev_digit || (prev_upper && next_lower)) {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keys {
    Struct,
    Variant,
}

fn wire_key(field: &FieldLayout, keys: Keys) -> &str {
    match keys {
        Keys::Struct => &field.wire_struct,
        Keys::Variant => &field.wire_variant,
    }
}

/// `names` as serde lists what it expected: `a`, `a` or `b`, one of `a`, `b`, `c`.
pub(crate) fn expected_list(names: &[String], what: &str) -> String {
    match names {
        [] => format!("there are no {what}"),
        [one] => format!("`{one}`"),
        [a, b] => format!("`{a}` or `{b}`"),
        many => format!(
            "one of {}",
            many.iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn describe_json(json: &Json) -> String {
    match json {
        Json::Null => "null".into(),
        Json::Bool(b) => format!("boolean `{b}`"),
        Json::Number(n) => {
            if n.is_f64() {
                format!("floating point `{n}`")
            } else {
                format!("integer `{n}`")
            }
        }
        Json::String(s) => format!("string {s:?}"),
        Json::Array(_) => "sequence".into(),
        Json::Object(_) => "map".into(),
    }
}

fn invalid_type(json: &Json, expected: &str) -> String {
    format!("invalid type: {}, expected {expected}", describe_json(json))
}

fn field_to_json(
    types: &TypeTable,
    layouts: &LayoutTable,
    field: &FieldLayout,
    slots: &[u64],
    heap: &Heap,
) -> Json {
    if matches!(field.json, Some(FieldJson::HexU64))
        && matches!(layouts.get(field.layout).kind, LayoutKind::Int(_))
    {
        return Json::String(format!("0x{:x}", slots[0]));
    }
    to_json(types, layouts, field.layout, slots, heap)
}

fn field_from_json(
    types: &TypeTable,
    layouts: &LayoutTable,
    field: &FieldLayout,
    json: &Json,
    dst: &mut [u64],
    heap: &mut Heap,
) -> Result<(), String> {
    if matches!(field.json, Some(FieldJson::HexU64)) {
        let value = uiharu_core::hex_u64::deserialize(json).map_err(|error| error.to_string())?;
        dst[0] = value;
        return Ok(());
    }
    from_json(types, layouts, field.layout, json, dst, heap)
}

/// Serializes flat `slots` of `layout_id` directly to JSON.
pub(crate) fn to_json(
    types: &TypeTable,
    layouts: &LayoutTable,
    layout_id: LayoutId,
    slots: &[u64],
    heap: &Heap,
) -> Json {
    match &layouts.get(layout_id).kind {
        LayoutKind::Option { inner, inner_slots } => {
            if slots[0] == 0 {
                Json::Null
            } else {
                to_json(
                    types,
                    layouts,
                    *inner,
                    &slots[1..1 + *inner_slots as usize],
                    heap,
                )
            }
        }
        LayoutKind::Bool => Json::Bool(slots[0] != 0),
        LayoutKind::Int(width) if width.signed() => Json::from(slots[0].cast_signed()),
        LayoutKind::Int(_) => Json::from(slots[0]),
        LayoutKind::Text => Json::String(heap.text(slots[0]).to_owned()),
        LayoutKind::Array {
            item, item_slots, ..
        } => {
            let Some(arr) = heap.array(slots[0]) else {
                return Json::Array(Vec::new());
            };
            let len = arr.len as usize;
            let step = *item_slots as usize;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                let sub = if step == 0 {
                    &[][..]
                } else {
                    &arr.data[i * step..(i + 1) * step]
                };
                out.push(to_json(types, layouts, *item, sub, heap));
            }
            Json::Array(out)
        }
        LayoutKind::FixedArray {
            item,
            item_slots,
            len,
        } => {
            let len = *len as usize;
            let step = *item_slots as usize;
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                let sub = if step == 0 {
                    &[][..]
                } else {
                    &slots[i * step..(i + 1) * step]
                };
                out.push(to_json(types, layouts, *item, sub, heap));
            }
            Json::Array(out)
        }
        LayoutKind::Enum { enum_idx } => {
            let def = &types.enums[*enum_idx];
            let index = slots[0] as usize;
            match &def.numbers {
                Some(numbers) => numbers
                    .get(index)
                    .map_or(Json::Null, |value| Json::from(*value)),
                None => def
                    .variants
                    .get(index)
                    .cloned()
                    .map_or(Json::Null, Json::String),
            }
        }
        LayoutKind::Record { fields, .. } => {
            let mut object = Map::with_capacity(fields.len());
            for field in fields {
                let start = field.offset as usize;
                let end = start + field.slots as usize;
                object.insert(
                    field.wire_struct.clone(),
                    field_to_json(types, layouts, field, &slots[start..end], heap),
                );
            }
            Json::Object(object)
        }
        LayoutKind::Union {
            external, variants, ..
        } => {
            let Some(variant) = variants.get(slots[0] as usize) else {
                return Json::Null;
            };
            if *external {
                return match variant.fields.first() {
                    Some(field) => {
                        let start = 1 + field.offset as usize;
                        let end = start + field.slots as usize;
                        let mut object = Map::with_capacity(1);
                        object.insert(
                            variant.name.clone(),
                            field_to_json(types, layouts, field, &slots[start..end], heap),
                        );
                        Json::Object(object)
                    }
                    None => Json::String(variant.name.clone()),
                };
            }
            let mut object = Map::with_capacity(1 + variant.fields.len());
            object.insert("kind".into(), Json::String(variant.name.clone()));
            for field in &variant.fields {
                let start = 1 + field.offset as usize;
                let end = start + field.slots as usize;
                object.insert(
                    field.wire_variant.clone(),
                    field_to_json(types, layouts, field, &slots[start..end], heap),
                );
            }
            Json::Object(object)
        }
        _ => Json::Null,
    }
}

fn fields_from_object(
    types: &TypeTable,
    layouts: &LayoutTable,
    fields: &[FieldLayout],
    object: &Map<String, Json>,
    keys: Keys,
    dst: &mut [u64],
    heap: &mut Heap,
) -> Result<(), String> {
    for field in fields {
        let name = wire_key(field, keys);
        let start = field.offset as usize;
        let end = start + field.slots as usize;
        match object.get(name) {
            Some(json) => field_from_json(types, layouts, field, json, &mut dst[start..end], heap)?,
            None if matches!(layouts.get(field.layout).kind, LayoutKind::Option { .. }) => {
                dst[start..end].fill(0);
            }
            None => return Err(format!("missing field `{name}`")),
        }
    }
    Ok(())
}

/// Deserializes `json` of `layout_id` directly into `dst`.
pub(crate) fn from_json(
    types: &TypeTable,
    layouts: &LayoutTable,
    layout_id: LayoutId,
    json: &Json,
    dst: &mut [u64],
    heap: &mut Heap,
) -> Result<(), String> {
    let info = layouts.get(layout_id);
    match &info.kind {
        LayoutKind::Option { inner, inner_slots } => {
            if json.is_null() {
                dst[..1 + *inner_slots as usize].fill(0);
                Ok(())
            } else {
                dst[0] = 1;
                from_json(
                    types,
                    layouts,
                    *inner,
                    json,
                    &mut dst[1..1 + *inner_slots as usize],
                    heap,
                )
            }
        }
        LayoutKind::Bool => {
            let b = json
                .as_bool()
                .ok_or_else(|| invalid_type(json, "a boolean"))?;
            dst[0] = u64::from(b);
            Ok(())
        }
        LayoutKind::Int(width) => {
            let n = json
                .as_number()
                .and_then(serde_json::Number::as_i128)
                .ok_or_else(|| invalid_type(json, width.name()))?;
            if !width.fits(n) {
                return Err(format!(
                    "invalid value: integer `{n}`, expected {}",
                    width.name()
                ));
            }
            // A number that fits is its low 64 bits, sign-extended when it is negative.
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            {
                dst[0] = n as u64;
            }
            Ok(())
        }
        LayoutKind::Text => {
            let text = json
                .as_str()
                .ok_or_else(|| invalid_type(json, "a string"))?;
            dst[0] = heap.alloc_text(text.into());
            Ok(())
        }
        LayoutKind::Array {
            item, item_slots, ..
        } => {
            let items = json
                .as_array()
                .ok_or_else(|| invalid_type(json, "a sequence"))?;
            let step = *item_slots as usize;
            let mut data = vec![0u64; items.len() * step];
            for (i, elem) in items.iter().enumerate() {
                let sub = if step == 0 {
                    &mut [][..]
                } else {
                    &mut data[i * step..(i + 1) * step]
                };
                from_json(types, layouts, *item, elem, sub, heap)?;
            }
            let len = u32::try_from(items.len()).unwrap_or(u32::MAX);
            dst[0] = heap.alloc_array(len, *item_slots, data);
            Ok(())
        }
        LayoutKind::FixedArray {
            item,
            item_slots,
            len,
        } => {
            let items = json
                .as_array()
                .ok_or_else(|| invalid_type(json, "a sequence"))?;
            if items.len() != *len as usize {
                return Err(format!(
                    "invalid length {}, expected exactly {len} items",
                    items.len()
                ));
            }
            let step = *item_slots as usize;
            for (i, elem) in items.iter().enumerate() {
                let sub = if step == 0 {
                    &mut [][..]
                } else {
                    &mut dst[i * step..(i + 1) * step]
                };
                from_json(types, layouts, *item, elem, sub, heap)?;
            }
            Ok(())
        }
        LayoutKind::Enum { enum_idx } => {
            let def = &types.enums[*enum_idx];
            if let Some(numbers) = &def.numbers {
                let number = json
                    .as_u64()
                    .ok_or_else(|| invalid_type(json, "a numeric enum value"))?;
                let variant = numbers
                    .iter()
                    .position(|value| *value == number)
                    .ok_or_else(|| format!("unknown numeric variant `{number}` of {}", def.name))?;
                let tag = u16::try_from(variant)
                    .map_err(|_| format!("too many variants in {}", def.name))?;
                dst[0] = u64::from(tag);
                return Ok(());
            }
            let text = json
                .as_str()
                .ok_or_else(|| invalid_type(json, "a string"))?;
            let variant = def
                .variants
                .iter()
                .position(|variant| variant == text)
                .ok_or_else(|| {
                    format!(
                        "unknown variant `{text}`, expected {}",
                        expected_list(&def.variants, "variants")
                    )
                })?;
            dst[0] = u64::from(u16::try_from(variant).unwrap_or(u16::MAX));
            Ok(())
        }
        LayoutKind::Record {
            record_idx, fields, ..
        } => {
            let name = &types.records[*record_idx].name;
            let object = json
                .as_object()
                .ok_or_else(|| invalid_type(json, &format!("struct {name}")))?;
            fields_from_object(types, layouts, fields, object, Keys::Struct, dst, heap)
        }
        LayoutKind::Union {
            union_idx,
            external,
            variants,
        } => {
            let name = &types.unions[*union_idx].name;
            dst[..info.slots as usize].fill(0);
            if *external {
                let (kind, payload) = match json {
                    Json::String(kind) => (kind.as_str(), None),
                    Json::Object(object) if object.len() == 1 => {
                        let (kind, value) = object.iter().next().expect("one entry was checked");
                        (kind.as_str(), Some(value))
                    }
                    _ => {
                        return Err(invalid_type(
                            json,
                            "an enum string or a single-key enum object",
                        ));
                    }
                };
                let tag = variants
                    .iter()
                    .position(|variant| variant.name == kind)
                    .ok_or_else(|| format!("unknown variant `{kind}` of {name}"))?;
                let tag_u16 =
                    u16::try_from(tag).map_err(|_| format!("too many variants in {name}"))?;
                dst[0] = u64::from(tag_u16);
                match (variants[tag].fields.first(), payload) {
                    (None, None | Some(Json::Null)) => Ok(()),
                    (Some(field), Some(json)) => {
                        let start = 1 + field.offset as usize;
                        let end = start + field.slots as usize;
                        field_from_json(types, layouts, field, json, &mut dst[start..end], heap)
                    }
                    (Some(_), None) => Err(format!("variant `{kind}` needs its payload")),
                    (None, Some(_)) => Err(format!("unit variant `{kind}` has no payload")),
                }
            } else {
                let object = json
                    .as_object()
                    .ok_or_else(|| invalid_type(json, &format!("enum {name}")))?;
                let kind = object
                    .get("kind")
                    .and_then(Json::as_str)
                    .ok_or_else(|| "missing field `kind`".to_owned())?;
                let tag = variants
                    .iter()
                    .position(|variant| variant.name == kind)
                    .ok_or_else(|| {
                        let names: Vec<String> = variants.iter().map(|v| v.name.clone()).collect();
                        format!(
                            "unknown variant `{kind}`, expected {}",
                            expected_list(&names, "variants")
                        )
                    })?;
                dst[0] = u64::from(u16::try_from(tag).unwrap_or(u16::MAX));
                fields_from_object(
                    types,
                    layouts,
                    &variants[tag].fields,
                    object,
                    Keys::Variant,
                    &mut dst[1..],
                    heap,
                )
            }
        }
        _ => Err(format!("{} is not data", info.ty.describe())),
    }
}

/// Reads the item of a framed event directly into `dst`.
pub(crate) fn item_from_event(
    types: &TypeTable,
    layouts: &LayoutTable,
    item_layout: LayoutId,
    event: &Json,
    dst: &mut [u64],
    heap: &mut Heap,
) -> Result<(), String> {
    match &layouts.get(item_layout).kind {
        LayoutKind::Record { fields, .. } => {
            let object = event
                .as_object()
                .ok_or_else(|| invalid_type(event, "an event"))?;
            fields_from_object(types, layouts, fields, object, Keys::Variant, dst, heap)
        }
        LayoutKind::Union { .. } => from_json(types, layouts, item_layout, event, dst, heap),
        _ => Err(format!(
            "{} is not an item type",
            layouts.get(item_layout).ty.describe()
        )),
    }
}

/// Source defaults use declared field names; user JSON uses the contract's wire names.
/// Normalize only the former, recursively, before applying the same wire validation.
fn default_json(types: &TypeTable, ty: &MirTy, json: &Json) -> Json {
    match ty {
        MirTy::Option(inner) if !json.is_null() => default_json(types, inner, json),
        MirTy::Array(item, _) | MirTy::FixedArray(item, _) => json.as_array().map_or_else(
            || json.clone(),
            |items| {
                Json::Array(
                    items
                        .iter()
                        .map(|value| default_json(types, item, value))
                        .collect(),
                )
            },
        ),
        MirTy::Named(name) => match (types.get(name), json.as_object()) {
            (Some(TypeRef::Record(index)), Some(object)) => {
                let mut normalized = object.clone();
                for field in &types.records[index].fields {
                    let wire = snake(&field.name);
                    if let Some(value) = object.get(&field.name).or_else(|| object.get(&wire)) {
                        normalized.remove(&field.name);
                        normalized.insert(wire, default_json(types, &field.ty, value));
                    }
                }
                Json::Object(normalized)
            }
            (Some(TypeRef::Union(index)), Some(object)) => {
                let def = &types.unions[index];
                let mut normalized = object.clone();
                if def.external {
                    if object.len() == 1
                        && let Some((kind, value)) = object.iter().next()
                        && let Some(field) = def
                            .variants
                            .iter()
                            .find(|variant| variant.name == *kind)
                            .and_then(|variant| variant.fields.first())
                    {
                        normalized.insert(kind.clone(), default_json(types, &field.ty, value));
                    }
                } else if let Some(kind) = object.get("kind").and_then(Json::as_str)
                    && let Some(variant) = def.variants.iter().find(|variant| variant.name == kind)
                {
                    for field in &variant.fields {
                        if let Some(value) = object.get(&field.name) {
                            normalized
                                .insert(field.name.clone(), default_json(types, &field.ty, value));
                        }
                    }
                }
                Json::Object(normalized)
            }
            _ => json.clone(),
        },
        _ => json.clone(),
    }
}

/// Parses the configuration of `program` from `given` (filling missing fields from defaults)
/// into flat `u64` slots and an initial side [`Heap`].
pub(crate) fn config_from_json(
    program: &Program,
    given: &Json,
) -> Result<(Vec<u64>, Heap), String> {
    let types = &program.types;
    let layouts = &program.layouts;
    let LayoutKind::Record {
        record_idx, fields, ..
    } = &layouts.get(program.config_layout).kind
    else {
        return Err("the configuration is not a record".to_owned());
    };
    let record_def = &types.records[*record_idx];
    let empty = Map::new();
    let given = match given {
        Json::Null => &empty,
        Json::Object(object) => object,
        other => return Err(invalid_type(other, &format!("struct {}", record_def.name))),
    };
    let names: Vec<String> = fields.iter().map(|f| f.wire_struct.clone()).collect();
    for key in given.keys() {
        if !names.contains(key) {
            return Err(format!(
                "unknown field `{key}`, expected {}",
                expected_list(&names, "fields")
            ));
        }
    }
    let defaults = program.defaults().as_object();
    let mut slots = vec![0u64; program.config_slots as usize];
    let mut heap = Heap::new();
    for (field, ir_field) in fields.iter().zip(&record_def.fields) {
        let start = field.offset as usize;
        let end = start + field.slots as usize;
        if let Some(json) = given.get(&field.wire_struct) {
            field_from_json(
                types,
                layouts,
                field,
                json,
                &mut slots[start..end],
                &mut heap,
            )?;
        } else {
            let raw_default = defaults
                .and_then(|d| d.get(&field.name))
                .unwrap_or(&Json::Null);
            let normalized = default_json(types, &ir_field.ty, raw_default);
            field_from_json(
                types,
                layouts,
                field,
                &normalized,
                &mut slots[start..end],
                &mut heap,
            )?;
        }
    }
    Ok((slots, heap))
}

/// The number in `slot` as a property or a bound takes it: an `i64`, the largest when it is
/// larger.
fn saturated(width: IntWidth, slot: u64) -> i64 {
    i64::try_from(width.number(slot)).unwrap_or(i64::MAX)
}

/// Converts a flat value of `layout_id` into a [`PropValue`].
pub(crate) fn prop_value(
    types: &TypeTable,
    layouts: &LayoutTable,
    layout_id: LayoutId,
    slots: &[u64],
    heap: &Heap,
) -> Result<PropValue, String> {
    let info = layouts.get(layout_id);
    match &info.kind {
        LayoutKind::Bool => Ok(PropValue::Bool(slots[0] != 0)),
        LayoutKind::Int(width) => Ok(PropValue::Int(saturated(*width, slots[0]))),
        LayoutKind::Text => Ok(PropValue::Text(heap.text(slots[0]).to_owned())),
        LayoutKind::Enum { enum_idx } => {
            let def = &types.enums[*enum_idx];
            let index = slots[0] as usize;
            if let Some(numbers) = &def.numbers {
                numbers
                    .get(index)
                    .map(|value| PropValue::Int(i64::try_from(*value).unwrap_or(i64::MAX)))
                    .ok_or_else(|| format!("{} has no variant at {index}", def.name))
            } else {
                def.variants
                    .get(index)
                    .map(|name| PropValue::Text(name.clone()))
                    .ok_or_else(|| format!("{} has no variant at {index}", def.name))
            }
        }
        _ => Err(format!("a {} is not a property value", info.ty.describe())),
    }
}

/// Extracts an integer property bound from flat slots.
pub(crate) fn bound(
    layouts: &LayoutTable,
    layout_id: LayoutId,
    slots: &[u64],
) -> Result<i64, String> {
    match &layouts.get(layout_id).kind {
        LayoutKind::Int(width) => Ok(saturated(*width, slots[0])),
        _ => Err(format!(
            "{} is not an integer",
            layouts.get(layout_id).ty.describe()
        )),
    }
}

/// Appends the plain formatted text of `slots` (of `layout_id`) to `out`.
pub(crate) fn format_plain(
    layouts: &LayoutTable,
    layout_id: LayoutId,
    slots: &[u64],
    heap: &Heap,
    out: &mut String,
) {
    match &layouts.get(layout_id).kind {
        LayoutKind::Bool => {
            out.push_str(if slots[0] != 0 { "true" } else { "false" });
        }
        LayoutKind::Int(width) => {
            let _ = write!(out, "{}", width.number(slots[0]));
        }
        LayoutKind::Text => {
            out.push_str(heap.text(slots[0]));
        }
        LayoutKind::Option { inner, inner_slots } => {
            if slots[0] == 0 {
                out.push_str("none");
            } else {
                format_plain(
                    layouts,
                    *inner,
                    &slots[1..1 + *inner_slots as usize],
                    heap,
                    out,
                );
            }
        }
        _ => {
            let _ = write!(out, "{slots:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use uiharu_ir::mir::IntWidth;

    use super::*;

    fn contract_tables() -> (TypeTable, LayoutTable) {
        let module: uiharu_ir::Module = serde_json::from_value(serde_json::json!({
            "ir": 1, "name": "native-contract-types", "types": [
                { "name": "Clause", "type": "numeric-enum", "variants": [
                    { "name": "c22", "value": 22 }, { "name": "c45", "value": 45 }
                ] },
                { "name": "Ack", "type": "external-enum", "variants": [
                    { "name": "ok" }, { "name": "wait" }, { "name": "fault" },
                    { "name": "other", "payload": "u8" }
                ] },
                { "name": "Reading", "type": "record", "fields": [
                    { "name": "romId", "type": "u64", "json": "hex-u64" },
                    { "name": "bytes", "type": { "fixedArray": "u8", "length": 5 } },
                    { "name": "clause", "type": "Clause" },
                    { "name": "ack", "type": "Ack" }
                ] }
            ]
        }))
        .expect("the native contract shapes parse");
        let types = TypeTable::from_module(&module).expect("the contract types resolve");
        let layouts = LayoutTable::from_types(&types).expect("the layouts build");
        (types, layouts)
    }

    #[test]
    fn native_contract_shapes_round_trip_without_changing_wire_values() {
        let (types, layouts) = contract_tables();
        let reading_lid = layouts.named("Reading").expect("Reading layout");
        let reading_slots = layouts.get(reading_lid).slots as usize;
        let wire = serde_json::json!({
            "rom_id": "0xffffffffffffffff", "bytes": [1, 2, 3, 4, 5],
            "clause": 45, "ack": { "other": 7 }
        });
        let mut buf = vec![0u64; reading_slots];
        let mut heap = Heap::new();
        from_json(&types, &layouts, reading_lid, &wire, &mut buf, &mut heap)
            .expect("all exact native shapes decode");
        assert_eq!(to_json(&types, &layouts, reading_lid, &buf, &heap), wire);

        let ack_lid = layouts.named("Ack").expect("Ack layout");
        let ack_slots = layouts.get(ack_lid).slots as usize;
        for ack in [
            serde_json::json!("ok"),
            serde_json::json!("wait"),
            serde_json::json!("fault"),
        ] {
            let mut ack_buf = vec![0u64; ack_slots];
            from_json(&types, &layouts, ack_lid, &ack, &mut ack_buf, &mut heap)
                .expect("unit variant");
            assert_eq!(to_json(&types, &layouts, ack_lid, &ack_buf, &heap), ack);
        }
    }

    #[test]
    fn fixed_arrays_reject_short_long_and_invalid_elements() {
        let (types, mut layouts) = contract_tables();
        let lid = layouts
            .intern(
                &types,
                &MirTy::FixedArray(Box::new(MirTy::Int(IntWidth::W8)), 5),
            )
            .expect("layout");
        let mut buf = [0u64; 5];
        let mut heap = Heap::new();
        for wire in [
            serde_json::json!([]),
            serde_json::json!([1, 2, 3, 4]),
            serde_json::json!([1, 2, 3, 4, 5, 6]),
            serde_json::json!([1, 2, 3, 4, 256]),
        ] {
            assert!(
                from_json(&types, &layouts, lid, &wire, &mut buf, &mut heap).is_err(),
                "accepted {wire}"
            );
        }
    }

    #[test]
    fn source_defaults_normalize_record_names_without_changing_user_wire_json() {
        let (types, layouts) = contract_tables();
        let lid = layouts.named("Reading").expect("Reading");
        let ty = MirTy::Named("Reading".into());
        let mut buf = vec![0u64; layouts.get(lid).slots as usize];
        let mut heap = Heap::new();
        let source = serde_json::json!({ "romId": "0xff", "bytes": [1, 2, 3, 4, 5], "clause": 22, "ack": "ok" });
        assert!(
            from_json(&types, &layouts, lid, &source, &mut buf, &mut heap).is_err(),
            "a user record must use its wire keys"
        );
        let normalized = default_json(&types, &ty, &source);
        from_json(&types, &layouts, lid, &normalized, &mut buf, &mut heap)
            .expect("source defaults use declared keys");
        assert_eq!(
            to_json(&types, &layouts, lid, &buf, &heap),
            serde_json::json!({ "rom_id": "0xff", "bytes": [1, 2, 3, 4, 5], "clause": 22, "ack": "ok" })
        );
    }

    #[test]
    fn numeric_and_external_enums_reject_invalid_wire_values() {
        let (types, layouts) = contract_tables();
        let clause_lid = layouts.named("Clause").expect("Clause");
        let ack_lid = layouts.named("Ack").expect("Ack");
        let mut buf = [0u64; 4];
        let mut heap = Heap::new();
        for wire in [
            serde_json::json!(23),
            serde_json::json!("c22"),
            serde_json::json!(22.5),
            serde_json::json!(-1),
        ] {
            assert!(
                from_json(
                    &types,
                    &layouts,
                    clause_lid,
                    &wire,
                    &mut buf[..1],
                    &mut heap
                )
                .is_err(),
                "accepted {wire}"
            );
        }
        for wire in [
            serde_json::json!("other"),
            serde_json::json!({ "other": 256 }),
            serde_json::json!({ "other": 7, "ok": null }),
            serde_json::json!({}),
            serde_json::json!({ "unknown": 7 }),
            serde_json::json!({ "ok": 7 }),
        ] {
            assert!(
                from_json(&types, &layouts, ack_lid, &wire, &mut buf[..2], &mut heap).is_err(),
                "accepted {wire}"
            );
        }
    }

    #[test]
    fn hex_fields_follow_the_native_serializer_without_relaxing_plain_integers() {
        #[derive(serde::Deserialize, serde::Serialize)]
        struct Native {
            #[serde(with = "uiharu_core::hex_u64")]
            rom_id: u64,
        }
        let (types, mut layouts) = contract_tables();
        let reading_lid = layouts.named("Reading").expect("Reading");
        let field = match &layouts.get(reading_lid).kind {
            LayoutKind::Record { fields, .. } => fields[0].clone(),
            _ => unreachable!(),
        };
        let u64_lid = layouts
            .intern(&types, &MirTy::Int(IntWidth::W64))
            .expect("u64");
        let mut buf = [0u64; 1];
        let mut heap = Heap::new();
        for wire in [
            serde_json::json!(0),
            serde_json::json!(u64::MAX),
            serde_json::json!("FF"),
            serde_json::json!("0XfF"),
            serde_json::json!("0xffffffffffffffff"),
        ] {
            let native: Native = serde_json::from_value(serde_json::json!({ "rom_id": wire }))
                .expect("native accepts");
            field_from_json(&types, &layouts, &field, &wire, &mut buf, &mut heap)
                .expect("interpreter accepts");
            assert_eq!(buf[0], native.rom_id);
            assert_eq!(
                field_to_json(&types, &layouts, &field, &buf, &heap),
                serde_json::to_value(native).expect("native encodes")["rom_id"]
            );
        }
        for wire in [
            serde_json::json!("0x10000000000000000"),
            serde_json::json!("0xzz"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            Json::Null,
        ] {
            assert!(
                field_from_json(&types, &layouts, &field, &wire, &mut buf, &mut heap).is_err(),
                "accepted {wire}"
            );
        }
        assert!(
            from_json(
                &types,
                &layouts,
                u64_lid,
                &serde_json::json!("0xff"),
                &mut buf,
                &mut heap
            )
            .is_err()
        );
    }

    #[test]
    fn names_convert_as_serde_names_fields() {
        assert_eq!(snake("periodTicks"), "period_ticks");
        assert_eq!(snake("wordBits"), "word_bits");
        assert_eq!(snake("csActiveLow"), "cs_active_low");
        assert_eq!(snake("line"), "line");
        assert_eq!(expected_list(&["a".into()], "fields"), "`a`");
        assert_eq!(
            expected_list(&["a".into(), "b".into()], "fields"),
            "`a` or `b`"
        );
        assert_eq!(
            expected_list(&["a".into(), "b".into(), "c".into()], "fields"),
            "one of `a`, `b`, `c`"
        );
        assert_eq!(expected_list(&[], "fields"), "there are no fields");
    }

    #[test]
    fn json_types_are_described_as_serde_describes_them() {
        assert_eq!(
            invalid_type(&Json::from(1.5), "u8"),
            "invalid type: floating point `1.5`, expected u8"
        );
        assert_eq!(
            invalid_type(&Json::from("x"), "u8"),
            "invalid type: string \"x\", expected u8"
        );
        assert_eq!(describe_json(&Json::Null), "null");
        assert_eq!(describe_json(&Json::Array(vec![])), "sequence");
    }
}
