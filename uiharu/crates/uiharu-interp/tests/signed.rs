// SPDX-License-Identifier: Apache-2.0

//! Signed integers: for the same operands the generated Rust and the interpreter give what
//! two's complement arithmetic gives, here done on wider numbers and cut to the width
//! (`compiler/fixtures/backend-signed.ts`).

#[path = "fixtures/backend/generated/lib.rs"]
mod generated;
// Generated modules import their shared types through the crate root, as production does.
pub use generated::{backend_contracts, backend_forward, backend_probe, backend_signed};

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use backend_signed::{BackendSigned, SignedConfig};
use proptest::prelude::*;
use serde_json::{Value, json};
use uiharu_core::testing::Harness;
use uiharu_core::{
    GraphConfig, Levels, LogicBlock, LogicBlockBuilder, Node, Props, Tick, TimeBase,
};
use uiharu_interp::{Interpreter, Program};
use uiharu_ir::Module;

static PROGRAM: LazyLock<Arc<Program>> = LazyLock::new(|| {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/backend/ir/backend-signed.json");
    let contents =
        std::fs::read_to_string(&path).expect("run `pnpm dsl:generate` before Cargo tests");
    let module: Module = serde_json::from_str(&contents).expect("fixture parses");
    Arc::new(Program::load(&module).expect("fixture loads"))
});

/// One edge, at tick 4.
fn edge() -> LogicBlock {
    let mut builder = LogicBlockBuilder::new(Tick::ZERO, 1);
    builder.push_repeated(Levels(0), 4);
    builder.push_repeated(Levels(1), 4);
    builder.finish().expect("sample block")
}

fn config(a: i64, b: i64, shift: u64, bias: i8) -> Value {
    json!({ "a": a, "b": b, "shift": shift, "bias": bias })
}

fn generated_event(config: &Value) -> Value {
    let config: SignedConfig = serde_json::from_value(config.clone()).expect("config parses");
    let node = BackendSigned::new(config).expect("configures");
    let mut harness = Harness::build(
        1,
        TimeBase::new(1_000_000),
        GraphConfig::default(),
        |g, source| {
            let node = g.add(node);
            g.connect(source.samples, BackendSigned::input(node))?;
            Ok(BackendSigned::events(node))
        },
    )
    .expect("connects");
    harness.run_all(&edge());
    let events = harness.events();
    assert_eq!(events.len(), 1);
    serde_json::to_value(&events[0].payload).expect("serializes")
}

fn interpreted_event(config: &Value) -> Value {
    let node = Interpreter::new(Arc::clone(&PROGRAM), config).expect("configures");
    let mut harness = Harness::build(
        1,
        TimeBase::new(1_000_000),
        GraphConfig::default(),
        |g, source| {
            let node = g.add(node);
            g.connect(source.samples, Interpreter::logic_input(node))?;
            Ok(Interpreter::events(node))
        },
    )
    .expect("connects");
    harness.run_all(&edge());
    let events = harness.events();
    assert_eq!(events.len(), 1);
    events[0].payload.0.clone()
}

/// The low `bits` bits of `value` in two's complement.
fn signed(value: i128, bits: u32) -> i128 {
    let modulus = 1i128 << bits;
    let low = value.rem_euclid(modulus);
    if low >= modulus / 2 {
        low - modulus
    } else {
        low
    }
}

fn unsigned(value: i128, bits: u32) -> i128 {
    value.rem_euclid(1i128 << bits)
}

fn json(value: i128) -> Value {
    i64::try_from(value).map_or_else(
        |_| json!(u64::try_from(value).expect("64 bits")),
        |value| json!(value),
    )
}

/// What the fixture lists for two operands of `bits` bits.
fn results(a: i128, b: i128, shift: u64, bias: i8, bits: u32) -> Value {
    let (least, most) = (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1);
    let values = [
        signed(a + b, bits),
        signed(a - b, bits),
        signed(a * b, bits),
        if b == 0 { 0 } else { signed(a / b, bits) },
        if b == 0 { 0 } else { a % b },
        if shift < u64::from(bits) {
            signed(a * (1i128 << shift), bits)
        } else {
            0
        },
        a.div_euclid(1i128 << shift.min(64)),
        signed(-a, bits),
        -a - 1,
        a & b,
        a | b,
        a ^ b,
        a.min(b),
        a.max(b),
        (a - b).clamp(least, most),
        i128::from(bias),
    ];
    values.into_iter().map(json).collect()
}

fn expected(a: i64, b: i64, shift: u64, bias: i8) -> Value {
    let (a, b) = (i128::from(a), i128::from(b));
    let at = |bits| (signed(a, bits), signed(b, bits));
    let ((a8, b8), (a16, b16), (a32, b32)) = (at(8), at(16), at(32));
    let low = unsigned(a, 8);
    let limit = low & 7;
    let steps = limit + 3;
    let sum: i128 = (-limit..3).sum();
    json!({
        "kind": "signed",
        "narrow": results(a8, b8, shift, bias, 8),
        "short": results(a16, b16, shift, bias, 16),
        "word": results(a32, b32, shift, bias, 32),
        "long": results(a, b, shift, bias, 64),
        "order": [
            a8 < b8, a8 <= b8, a8 > b8, a8 >= b8, a8 == b8, a8 != b8,
            a < b, a <= b, a > b, a >= b, a == b, a != b,
            a16 < low, a8 < -5,
        ],
        "widened": json(a8),
        "bits8": json(low),
        "bits16": json(unsigned(a8, 16)),
        "bits32": json(unsigned(a16, 32)),
        "bits64": json(unsigned(a32, 64)),
        "reread": json(unsigned(a, 32)),
        "reading": json(signed(a, 12)),
        "negative": if a < 0 { json(a32) } else { Value::Null },
        "below": json(low - 300),
        "mixed": json(a8 * 10 + low),
        "sign": json(a.signum()),
        "counted": json(steps * 1000 + sum),
        "constant": json(signed(-40 - (1i128 << 63), 64)),
        "total": json(((-1 + a8 - low) * 3 / 2).div_euclid(2)),
    })
}

fn check(a: i64, b: i64, shift: u64, bias: i8) {
    let config = config(a, b, shift, bias);
    let expected = expected(a, b, shift, bias);
    assert_eq!(generated_event(&config), expected, "generated: {config}");
    assert_eq!(
        interpreted_event(&config),
        expected,
        "interpreted: {config}"
    );
}

#[test]
fn both_backends_do_twos_complement_arithmetic_at_the_edges() {
    let edges = [8, 16, 32, 64]
        .into_iter()
        .flat_map(|bits: u32| {
            let half = 1i128 << (bits - 1);
            [-half, -half + 1, half - 1]
        })
        .map(|value| i64::try_from(value).expect("64 bits"))
        .chain([-2, -1, 0, 1, 2, 255, 256])
        .collect::<Vec<_>>();
    for &a in &edges {
        for &b in &edges {
            check(a, b, 1, -7);
        }
        for shift in [0, 7, 8, 15, 16, 31, 32, 63, 64, 65, u64::MAX] {
            check(a, 3, shift, 7);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn both_backends_do_twos_complement_arithmetic(
        a in any::<i64>(),
        b in any::<i64>(),
        cut in 0u32..64,
        shift in 0u64..80,
        bias in -40i8..,
    ) {
        // Operands of every length: a random one is rarely short.
        check(a >> cut, b >> (63 - cut), shift, bias);
    }
}

#[test]
fn a_negative_number_is_configured_declared_and_printed() {
    for (bias, accepted) in [(-40, true), (-41, false), (127, true)] {
        let config = json!({ "bias": bias });
        let native = BackendSigned::new(serde_json::from_value(config.clone()).expect("parses"));
        let interpreted = Interpreter::new(Arc::clone(&PROGRAM), &config);
        if accepted {
            let props = Props::new().with("bias", bias);
            let native = native.expect("configures").spec();
            let interpreted = interpreted.expect("configures").spec();
            assert_eq!(native.outputs[0].props, props);
            assert_eq!(interpreted.outputs[0].props, props);
            assert_eq!(native.inputs[0].requires, interpreted.inputs[0].requires);
        } else {
            let message = "bias -41 is below -40 by 1";
            assert_eq!(native.expect_err("refused").to_string(), message);
            assert_eq!(interpreted.expect_err("refused").to_string(), message);
        }
    }
    for config in [
        json!({ "bias": -129 }),
        json!({ "bias": 128 }),
        json!({ "bias": -1.5 }),
        json!({ "shift": -1 }),
        json!({ "a": 9_223_372_036_854_775_808_u64 }),
    ] {
        assert!(serde_json::from_value::<SignedConfig>(config.clone()).is_err());
        assert!(
            Interpreter::new(Arc::clone(&PROGRAM), &config).is_err(),
            "{config}"
        );
    }
}
