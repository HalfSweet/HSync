// SPDX-License-Identifier: Apache-2.0

//! Native payload representations remain explicit and checked in the IR.

use serde_json::{Value, json};
use uiharu_ir::{Module, validate};

fn module() -> Value {
    json!({
        "ir": 1, "name": "native-shapes",
        "types": [
            {"name": "Clause", "type": "numeric-enum", "variants": [
                {"name": "c22", "value": 22}, {"name": "c45", "value": 45}]},
            {"name": "Address", "type": "external-enum", "variants": [
                {"name": "broadcast"}, {"name": "device", "payload": "u16"}]},
            {"name": "Event", "type": "union", "variants": [{"name": "data", "fields": [
                {"name": "bytes", "type": {"fixedArray": "u8", "length": 4}},
                {"name": "rom", "type": "u64", "json": "hex-u64"},
                {"name": "clause", "type": "Clause"}, {"name": "address", "type": "Address"}]}]}
        ],
        "contracts": [{"schema": {"name": "native.events", "version": 1}, "event": "Event"}],
        "functions": [{"name": "device", "params": [], "ret": "Address", "body": [
            {"stmt": "return", "value": {"expr": "variant", "type": "Address", "kind": "device",
                "fields": {"value": {"expr": "lit", "value": 7}}}}]}]
    })
}

fn diagnostics(value: Value) -> Vec<String> {
    let module: Module = serde_json::from_value(value).expect("the module parses");
    validate(&module).iter().map(ToString::to_string).collect()
}

#[test]
fn native_payload_representations_round_trip_and_validate() {
    let original = module();
    let module: Module = serde_json::from_value(original.clone()).expect("the module parses");
    assert_eq!(validate(&module), Vec::new());
    let encoded = serde_json::to_value(module).expect("the module serializes");
    assert_eq!(encoded["types"], original["types"]);
}

#[test]
fn fixed_arrays_stay_within_the_native_serde_length_capability() {
    for length in [0, 33] {
        let mut value = module();
        value["types"][2]["variants"][0]["fields"][0]["type"]["length"] = json!(length);
        let messages = diagnostics(value);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("native array lengths supported by serde")),
            "{messages:?}"
        );
    }
}

#[test]
fn roles_match_numeric_enum_wire_values_and_hex_field_strings() {
    let mut value = module();
    value["contracts"][0]["roles"] = json!({ "data": { "role": "data", "errorWhen": [
        {"clause": 22}, {"rom": "0xffffffffffffffff"}
    ] }});
    assert_eq!(diagnostics(value.clone()), Vec::<String>::new());
    value["contracts"][0]["roles"]["data"]["errorWhen"][0]["clause"] = json!("c22");
    let messages = diagnostics(value);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("clause is never")),
        "{messages:?}"
    );
}

#[test]
fn numeric_enum_wire_values_and_logical_names_are_unique() {
    for replacement in [
        json!({"name": "other", "value": 22}),
        json!({"name": "c22", "value": 45}),
    ] {
        let mut value = module();
        value["types"][0]["variants"][1] = replacement;
        let messages = diagnostics(value);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("declared twice")),
            "{messages:?}"
        );
    }
}

#[test]
fn hex_serialization_only_marks_u64_fields() {
    let mut value = module();
    value["types"][2]["variants"][0]["fields"][1]["type"] = json!("u32");
    let messages = diagnostics(value);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("hex-u64 requires a u64 field")),
        "{messages:?}"
    );
}

#[test]
fn external_enum_constructors_require_the_single_payload_field() {
    for fields in [json!({}), json!({"other": {"expr": "lit", "value": 7}})] {
        let mut value = module();
        value["functions"][0]["body"][0]["value"]["fields"] = fields;
        let messages = diagnostics(value);
        assert!(
            messages
                .iter()
                .any(|message| message.contains("requires exactly the value payload")),
            "{messages:?}"
        );
    }
    let mut value = module();
    value["functions"][0]["body"][0]["value"]["kind"] = json!("broadcast");
    let messages = diagnostics(value);
    assert!(
        messages
            .iter()
            .any(|message| message.contains("unit variant takes no payload")),
        "{messages:?}"
    );
}

#[test]
fn recursive_records_and_unions_are_rejected_without_infinite_recursion() {
    let mut direct = module();
    direct["types"].as_array_mut().expect("types").push(json!({
        "name": "Node",
        "type": "record",
        "fields": [{ "name": "next", "type": { "option": "Node" } }]
    }));
    let messages = diagnostics(direct);
    assert!(
        messages.iter().any(|m| m.contains("recursive")),
        "{messages:?}"
    );

    let mut mutual = module();
    let types = mutual["types"].as_array_mut().expect("types");
    types.push(json!({
        "name": "Left",
        "type": "record",
        "fields": [{ "name": "right", "type": "Right" }]
    }));
    types.push(json!({
        "name": "Right",
        "type": "union",
        "variants": [{ "name": "branch", "fields": [{ "name": "left", "type": "Left" }] }]
    }));
    let messages = diagnostics(mutual);
    assert!(
        messages.iter().any(|m| m.contains("recursive")),
        "{messages:?}"
    );
}

#[test]
fn dead_branches_and_unreachable_awaits_do_not_satisfy_loop_progress() {
    let base_decoder = |loop_body: Value| {
        json!({
            "ir": 1,
            "name": "spin-check",
            "types": [
                { "name": "Cfg", "type": "record", "fields": [] },
                { "name": "Ev", "type": "union", "variants": [{ "name": "tick", "fields": [] }] }
            ],
            "contracts": [{ "schema": { "name": "spin.events", "version": 1 }, "event": "Ev" }],
            "decoder": {
                "name": "spin-check",
                "category": "line",
                "config": { "type": "Cfg", "defaults": {} },
                "input": { "kind": "logic" },
                "output": { "schema": { "name": "spin.events", "version": 1 } },
                "methods": [{
                    "name": "run",
                    "async": true,
                    "body": [{ "stmt": "loop", "body": loop_body }]
                }]
            }
        })
    };

    let false_break = base_decoder(json!([
        {
            "stmt": "if",
            "cond": { "expr": "lit", "value": false },
            "then": [{ "stmt": "break" }]
        }
    ]));
    let messages = diagnostics(false_break);
    assert!(
        messages
            .iter()
            .any(|m| m.contains("a loop waits, breaks or returns")),
        "{messages:?}"
    );

    let dead_await = base_decoder(json!([
        { "stmt": "continue" },
        { "stmt": "expr", "expr": { "expr": "await", "op": { "op": "sample" } } }
    ]));
    let messages = diagnostics(dead_await);
    assert!(
        messages
            .iter()
            .any(|m| m.contains("a loop waits, breaks or returns")),
        "{messages:?}"
    );
}

#[test]
fn block_breaks_u64_hex_literals_and_fixed_buf_validate() {
    let valid = json!({
        "ir": 1,
        "name": "new-constructs",
        "types": [
            { "name": "Cfg", "type": "record", "fields": [] },
            { "name": "Ev", "type": "union", "variants": [{ "name": "tick", "fields": [{ "name": "v", "type": "u64" }] }] }
        ],
        "contracts": [{ "schema": { "name": "nc.events", "version": 1 }, "event": "Ev" }],
        "consts": [{ "name": "HIGH", "type": "u64", "value": "0xffffffffffffffff" }],
        "functions": [{
            "name": "calc",
            "params": [{ "name": "x", "type": "u64" }],
            "ret": "u64",
            "body": [
                {
                    "stmt": "block",
                    "label": "sw",
                    "body": [
                        {
                            "stmt": "if",
                            "cond": { "expr": "binary", "op": "eq", "left": { "expr": "local", "name": "x" }, "right": { "expr": "u64", "value": "0x8000000000000001" } },
                            "then": [{ "stmt": "break", "label": "sw" }]
                        }
                    ]
                },
                { "stmt": "return", "value": { "expr": "local", "name": "HIGH" } }
            ]
        }],
        "decoder": {
            "name": "new-constructs",
            "category": "line",
            "config": { "type": "Cfg", "defaults": {} },
            "input": { "kind": "logic" },
            "output": { "schema": { "name": "nc.events", "version": 1 } },
            "state": [{
                "name": "buf",
                "type": { "fixedBuf": "u8", "length": 8 },
                "init": { "expr": "intrinsic", "name": "fixed-buf", "args": [{ "expr": "lit", "value": 8 }, { "expr": "lit", "value": 0 }] }
            }],
            "methods": [{
                "name": "run",
                "async": true,
                "body": [{ "stmt": "loop", "body": [
                    { "stmt": "expr", "expr": { "expr": "await", "op": { "op": "sample" } } }
                ] }]
            }]
        }
    });
    assert_eq!(diagnostics(valid.clone()), Vec::<String>::new());

    let mut bad_continue = valid;
    bad_continue["functions"][0]["body"][0]["body"][0]["then"][0] =
        json!({ "stmt": "continue", "label": "sw" });
    let messages = diagnostics(bad_continue);
    assert!(
        messages.iter().any(|m| m.contains("outside a loop")),
        "{messages:?}"
    );
}
