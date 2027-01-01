// SPDX-License-Identifier: Apache-2.0

//! The data model of the IR, as `serde` reads and writes it. Every item here has a JSON form;
//! `docs/dsl.md` §4 describes them together.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::mir::IntWidth;

/// One decoder with everything it needs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    /// The IR version: [`crate::IR_VERSION`], or an older one still read.
    pub ir: u32,
    /// The module's name: the decoder's, as the registry names it.
    pub name: String,
    /// The types declared here: records, enums and unions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeDef>,
    /// The contracts declared here: the schema of what the decoder emits.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<Contract>,
    /// The contracts read, copied from the modules that declare them with the types they need.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub imports: Vec<Import>,
    /// Named constants.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consts: Vec<Const>,
    /// Free functions: pure, synchronous, without access to the decoder's state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<Function>,
    /// The decoder; none for a module that only declares contracts, for decoders written by
    /// hand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder: Option<Decoder>,
}

/// A contract another module declares, as this one reads it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    /// The module that declares it.
    pub module: String,
    /// The types the contract's events are made of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeDef>,
    /// The contract.
    pub contract: Contract,
}

/// A named type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypeDef {
    pub name: String,
    #[serde(flatten)]
    pub kind: TypeKind,
}

/// What a named type is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TypeKind {
    /// A struct: fields by name.
    Record { fields: Vec<Field> },
    /// A set of names, written as text in events and configurations.
    Enum { variants: Vec<EnumVariant> },
    /// A named set of unsigned integers, serialized as JSON numbers.
    NumericEnum { variants: Vec<NumericEnumVariant> },
    /// Serde's externally tagged enum: a unit name or a one-key payload object.
    ExternalEnum { variants: Vec<ExternalEnumVariant> },
    /// A tagged union: variants with fields, tagged by `kind`.
    Union { variants: Vec<UnionVariant> },
}

/// A variant of an enum: its name as events and configurations spell it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EnumVariant(pub String);

/// A numeric enum's logical name and unsigned wire value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NumericEnumVariant {
    pub name: String,
    pub value: u64,
}

/// An externally tagged enum variant; no payload means a unit variant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExternalEnumVariant {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Type>,
}

/// A variant of a union.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnionVariant {
    /// The `kind` tag.
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<Field>,
}

/// A field of a record or a union variant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    /// Whether the field is a channel of the source (a configuration field the interface
    /// offers as one).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub channel: bool,
    /// A wire representation for this field, independent of its in-memory type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<FieldJson>,
    /// What the field's number measures or counts; none for a word the bus carried, and in a
    /// module of IR version 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<Quantity>,
}

/// What a number is: the integer × 10^`exponent` × `unit`. It says what the number means,
/// never how it looks: a prefix, a percent sign and the digits are the interface's choice.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quantity {
    pub unit: Unit,
    /// The power of ten of one step of the integer, −18 to 18.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exponent: i8,
}

fn is_zero(exponent: &i8) -> bool {
    *exponent == 0
}

impl Quantity {
    /// The largest exponent, either way: what a `u64` can span.
    pub const MAX_EXPONENT: i8 = 18;

    /// What is wrong with the quantity, if anything is.
    pub fn problem(&self) -> Option<String> {
        if self.exponent.unsigned_abs() > Self::MAX_EXPONENT.unsigned_abs() {
            return Some(format!(
                "the exponent {} is not within -{max} to {max}",
                self.exponent,
                max = Self::MAX_EXPONENT
            ));
        }
        match &self.unit {
            Unit::Named(unit @ (NamedUnit::Tick | NamedUnit::Count | NamedUnit::Id))
                if self.exponent != 0 =>
            {
                Some(format!("{} has no exponent", unit.name()))
            }
            Unit::Symbol { symbol } => {
                if NamedUnit::ALL.iter().any(|unit| unit.name() == symbol) {
                    Some(format!("{symbol:?} is a unit of its own, not a symbol"))
                } else if !(1..=8).contains(&symbol.chars().count())
                    || symbol.chars().any(|c| c.is_whitespace() || c.is_control())
                {
                    Some(format!(
                        "the symbol {symbol:?} is not 1 to 8 characters without spaces"
                    ))
                } else {
                    None
                }
            }
            Unit::Named(_) => None,
        }
    }
}

/// The unit of a quantity.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Unit {
    /// A unit an interface knows how to show.
    Named(NamedUnit),
    /// Any other unit, by the symbol it is written with.
    Symbol { symbol: String },
}

/// The units with a name of their own. A new one is a new version of the IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NamedUnit {
    /// Time.
    #[serde(rename = "s")]
    Second,
    /// Frequency.
    #[serde(rename = "Hz")]
    Hertz,
    /// Voltage.
    #[serde(rename = "V")]
    Volt,
    /// Current.
    #[serde(rename = "A")]
    Ampere,
    /// Power.
    #[serde(rename = "W")]
    Watt,
    /// Temperature.
    #[serde(rename = "°C")]
    Celsius,
    /// A share of a whole or a quotient of like quantities, which has no unit.
    #[serde(rename = "ratio")]
    Ratio,
    /// A length of time in ticks of the source's clock.
    #[serde(rename = "tick")]
    Tick,
    /// How many, or how far along.
    #[serde(rename = "count")]
    Count,
    /// A number the decoder gives to what belongs together.
    #[serde(rename = "id")]
    Id,
}

impl NamedUnit {
    /// Every named unit.
    pub const ALL: [Self; 10] = [
        Self::Second,
        Self::Hertz,
        Self::Volt,
        Self::Ampere,
        Self::Watt,
        Self::Celsius,
        Self::Ratio,
        Self::Tick,
        Self::Count,
        Self::Id,
    ];

    /// The unit as the IR spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Second => "s",
            Self::Hertz => "Hz",
            Self::Volt => "V",
            Self::Ampere => "A",
            Self::Watt => "W",
            Self::Celsius => "°C",
            Self::Ratio => "ratio",
            Self::Tick => "tick",
            Self::Count => "count",
            Self::Id => "id",
        }
    }
}

/// A field's non-default JSON representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FieldJson {
    /// A hexadecimal string with a `0x` prefix for a `u64` field; numbers also deserialize.
    HexU64,
}

/// A type: a primitive or a declared type by name, an option, a bounded array or a batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Type {
    /// A primitive (`bool`, `u8`, `u16`, `u32`, `u64`, `text`, `mask`, `levels`, `range`,
    /// `provenance`, `cursor`) or a declared type.
    Name(String),
    /// A value that may be missing.
    Option { option: Box<Type> },
    /// At most `bound` items.
    Array { array: Box<Type>, bound: u32 },
    /// Exactly `length` items, represented by a Rust array.
    FixedArray {
        #[serde(rename = "fixedArray")]
        fixed_array: Box<Type>,
        length: u32,
    },
    /// A mutable fixed-length buffer of `length` items in decoder state or locals.
    FixedBuf {
        #[serde(rename = "fixedBuf")]
        fixed_buf: Box<Type>,
        length: u32,
    },
    /// A batch of at most `bound` items with the provenance of what it holds.
    Batch { batch: Box<Type>, bound: u32 },
}

impl Type {
    /// The primitive type names.
    pub const PRIMITIVES: [&'static str; 15] = [
        "bool",
        "u8",
        "u16",
        "u32",
        "u64",
        "i8",
        "i16",
        "i32",
        "i64",
        "text",
        "mask",
        "levels",
        "range",
        "provenance",
        "cursor",
    ];

    /// The type named `name`.
    pub fn named(name: &str) -> Self {
        Type::Name(name.to_owned())
    }

    /// An optional `inner`.
    pub fn option(inner: Type) -> Self {
        Type::Option {
            option: Box::new(inner),
        }
    }

    /// Whether this is the primitive `name`.
    pub fn is(&self, name: &str) -> bool {
        matches!(self, Type::Name(have) if have == name)
    }

    /// The integer type this names, if it is one.
    pub fn integer(&self) -> Option<IntWidth> {
        match self {
            Type::Name(name) => IntWidth::from_name(name),
            _ => None,
        }
    }

    /// Whether the name is a primitive type's.
    pub fn is_primitive_name(name: &str) -> bool {
        Self::PRIMITIVES.contains(&name)
    }
}

/// A contract: a schema and the union type of its events, framed or not.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub schema: SchemaRef,
    /// The union type of the events.
    pub event: String,
    /// How the stream frames its traffic, if it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub framing: Option<Framing>,
    /// The role of each kind of event, by kind; empty in a module that predates roles.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<String, EventRole>,
}

/// What an event is to someone reading the bus, whatever the protocol, so that an interface
/// can show events of the same role alike: the role of a kind of event, never how it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// Where a transaction, frame or scan begins or ends: STARTs, STOPs, scan boundaries.
    Framing,
    /// Whom the traffic is for: an I²C address, a CAN identifier, a USB token.
    Address,
    /// What is asked: an opcode, an SWD request, a USB SETUP request.
    Command,
    /// What a frame says of itself: a CAN control field, a USB PD header.
    Control,
    /// What the traffic carries.
    Data,
    /// A check over the traffic: a CRC, a checksum.
    Check,
    /// The other side's answer: an acknowledge, a handshake, a response.
    Handshake,
    /// A condition of the line itself: a line reset, a break, a bus reset, a suspend.
    Line,
    /// Something the decoder reports as wrong.
    Error,
}

/// The role of a kind of event, and the field values that make one of its events an error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct EventRole {
    pub role: Role,
    /// Conditions on the event's fields, as the contract serializes them: an event whose
    /// fields have every value of any one condition is an error, such as a character whose
    /// parity is wrong.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_when: Vec<BTreeMap<String, serde_json::Value>>,
}

impl EventRole {
    /// The role `event`, a serialized event of the kind, has: [`Role::Error`] when it meets
    /// a condition of `error_when`, else the kind's.
    pub fn of(&self, event: &serde_json::Value) -> Role {
        if Self::meets(&self.error_when, event) {
            Role::Error
        } else {
            self.role
        }
    }

    /// Whether `event` has every field value of one of `conditions`.
    pub fn meets(
        conditions: &[BTreeMap<String, serde_json::Value>],
        event: &serde_json::Value,
    ) -> bool {
        conditions.iter().any(|condition| {
            condition
                .iter()
                .all(|(field, value)| event.get(field) == Some(value))
        })
    }
}

/// The name and version of a schema.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaRef {
    pub name: String,
    pub version: u32,
}

/// How a framed contract frames its traffic: the event kinds that begin a frame, carry its
/// items and end it, the field naming the frame on all of them, the `begin` field saying the
/// frame was under way, the `end` field saying why it ended and its values for a normal end.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Framing {
    pub begin: String,
    /// The kinds of event that carry a frame's items: one, and the cursor hands out its
    /// fields; several, and it hands out their union, tagged by kind.
    pub items: Vec<String>,
    pub end: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<String>,
    pub reason: String,
    /// The values of `reason` for a normal end.
    pub normal: Vec<String>,
    /// The id of the one frame of a bus without a framing line, which never begins or ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unframed: Option<u64>,
}

/// A named constant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Const {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    pub value: Literal,
}

/// A literal value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Literal {
    Bool(bool),
    Int(u64),
    /// An integer below zero, which reading a module never yields as [`Literal::Int`].
    Negative(i64),
    Text(String),
}

impl Literal {
    /// The number of an integer literal.
    pub fn number(&self) -> Option<i128> {
        match self {
            Literal::Int(number) => Some(i128::from(*number)),
            Literal::Negative(number) => Some(i128::from(*number)),
            Literal::Bool(_) | Literal::Text(_) => None,
        }
    }
}

/// A function or a method: a method has the decoder's state as `self`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Function {
    pub name: String,
    /// Whether the body awaits: only methods may.
    #[serde(default, rename = "async", skip_serializing_if = "std::ops::Not::not")]
    pub is_async: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<Param>,
    /// What it returns; nothing when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ret: Option<Type>,
    pub body: Vec<Stmt>,
}

/// A parameter. Records are passed by reference, everything else by value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    /// Whether the function writes through the parameter (a record it changes, or passes on
    /// to a function that does): a mutable reference in Rust.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mutable: bool,
}

/// The decoder: its ports, configuration, state, methods and hooks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Decoder {
    pub name: String,
    pub category: Category,
    pub config: Config,
    pub input: Input,
    /// What the input requires of the output it reads, evaluated with `config` in scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<RequireSpec>,
    pub output: Output,
    /// What the output declares, evaluated with `config` in scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub props: Vec<PropSpec>,
    /// What an interface shows for the decoder, by language tag (`en-US`, `zh-CN`…).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub locales: BTreeMap<String, Locale>,
    /// What a bus decoder does with a frame whose beginning was not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial: Option<Partial>,
    /// How a bus decoder's cut-off body is closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
    /// The fields of the decoder's state, initialized in order with `config` and `rate` in
    /// scope.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<StateField>,
    /// The methods, among them the hooks by name: `run` (logic and stream decoders),
    /// `transaction` and `recover` (bus decoders), and the optional `hold`, `onGap`, `onEnd`
    /// and `onProgress`.
    pub methods: Vec<Function>,
}

/// What an interface shows for the decoder in one language: its name, a one-line summary and
/// the labels of its configuration fields, their enumerated values, its event kinds and their
/// fields, by the names the module declares. What is left out shows as the identifier.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Locale {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The configuration fields.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    /// The values of the enumerated configuration fields, by field.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub values: BTreeMap<String, BTreeMap<String, String>>,
    /// The kinds of event the decoder emits.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub events: BTreeMap<String, String>,
    /// The fields of its events, whichever kind carries them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub event_fields: BTreeMap<String, String>,
}

/// Where the catalog lists a decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Bus,
    Device,
    Line,
}

/// The decoder's configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The record type.
    #[serde(rename = "type")]
    pub ty: String,
    /// The defaults, as JSON.
    pub defaults: serde_json::Value,
    /// The free function that checks a configuration: `(config) -> option<text>`, the message
    /// of the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validate: Option<String>,
}

/// The decoder's input port: what it reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Input {
    /// Logic samples, through the signal cursor.
    Logic,
    /// The events of an unframed lower stream.
    Stream { schema: SchemaRef },
    /// The frames of a framed lower stream, through its cursor.
    Bus { schema: SchemaRef },
}

/// A requirement on a property of the output the input reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequireSpec {
    pub key: String,
    pub requirement: RequireKind,
    /// One value for `equals`, `at-least` and `at-most`, two for `within`, any number for
    /// `one-of`.
    pub values: Vec<Expr>,
}

/// The kinds of requirement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequireKind {
    Equals,
    OneOf,
    AtLeast,
    AtMost,
    Within,
}

/// The decoder's output port.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub schema: SchemaRef,
}

/// A property the output declares.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropSpec {
    pub key: String,
    pub value: Expr,
}

/// What a bus decoder does with a frame whose beginning was not seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Partial {
    /// Drain it without running the body.
    Drain,
    /// Run the body on it.
    Read,
}

/// How a cut-off body is closed: the reason `recover` gets for each cut, as variants of the
/// reason enum.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    /// The enum type of the reasons.
    pub reason: String,
    pub incomplete: String,
    pub truncated: String,
    pub missing: String,
    pub gap: String,
    pub end: String,
}

/// A field of the decoder's state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateField {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: Type,
    pub init: Expr,
    /// Whether the field never changes after initialization.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub readonly: bool,
}

/// A statement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "stmt", rename_all = "kebab-case")]
pub enum Stmt {
    /// A local bound to a value; a copy, for records.
    Let {
        name: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mutable: bool,
        #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
        ty: Option<Type>,
        value: Expr,
    },
    /// A local that borrows a field of `self` (a record, or an option of one already known to
    /// be present): while it is in scope, no method of `self` may be called.
    LetRef {
        name: String,
        place: Expr,
    },
    /// An assignment, compound with `op`.
    Assign {
        target: Expr,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        op: Option<BinaryOp>,
        value: Expr,
    },
    If {
        cond: Expr,
        then: Vec<Stmt>,
        #[serde(default, rename = "else", skip_serializing_if = "Vec::is_empty")]
        otherwise: Vec<Stmt>,
    },
    /// `if (value !== undefined)`, with the value bound to `bind` in `then`. When the value is
    /// a record field of `self` that `then` writes through, `borrow` says the binding borrows
    /// it: no method of `self` may be called in `then`.
    IfSome {
        value: Expr,
        bind: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        borrow: bool,
        then: Vec<Stmt>,
        #[serde(default, rename = "else", skip_serializing_if = "Vec::is_empty")]
        otherwise: Vec<Stmt>,
    },
    /// Binds `bind` to the value, or runs `else`, which leaves the block (return, break,
    /// continue). `borrow` as for [`Stmt::IfSome`], for the rest of the block.
    LetSome {
        bind: String,
        value: Expr,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        borrow: bool,
        #[serde(rename = "else")]
        otherwise: Vec<Stmt>,
    },
    Match {
        value: Expr,
        arms: Vec<Arm>,
    },
    /// A structured block, optionally labelled as an early `break` target.
    Block {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        body: Vec<Stmt>,
    },
    Loop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        body: Vec<Stmt>,
    },
    While {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        cond: Expr,
        body: Vec<Stmt>,
    },
    /// `var` over the range `from..to` (or `from..=to` when `inclusive` is true).
    For {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        var: String,
        from: Expr,
        to: Expr,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        inclusive: bool,
        body: Vec<Stmt>,
    },
    /// `var` over the items of a bounded array.
    ForEach {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        var: String,
        array: Expr,
        body: Vec<Stmt>,
    },
    Break {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Continue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Return {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Expr>,
    },
    /// An expression for its effect: an awaited operation, a call.
    Expr {
        expr: Expr,
    },
}

/// An arm of a match.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arm {
    pub pattern: Pattern,
    pub body: Vec<Stmt>,
}

/// What an arm matches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "pattern", rename_all = "kebab-case")]
pub enum Pattern {
    /// One variant of a union, its fields bound to locals.
    Variant {
        name: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        binds: BTreeMap<String, String>,
    },
    /// Any of these values: enum variant names, integers or booleans.
    Values { values: Vec<Literal> },
    /// Anything else.
    Default,
}

/// An expression.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "expr", rename_all = "kebab-case")]
pub enum Expr {
    /// An integer or a boolean.
    Lit {
        value: Literal,
    },
    /// A lossless 64-bit unsigned integer literal encoded as a `"0x..."` hexadecimal string.
    U64 {
        value: String,
    },
    /// Text, only in messages.
    Text {
        value: String,
    },
    /// Text with values in it, only in messages.
    Format {
        parts: Vec<Expr>,
    },
    /// The missing value of an option.
    None,
    /// A local or a parameter.
    Local {
        name: String,
    },
    /// A field of the decoder's state: the declared fields, `config` and `rate`.
    #[serde(rename = "self")]
    SelfField {
        field: String,
    },
    /// A field of a record or of a variant whose kind is known.
    Field {
        of: Box<Expr>,
        name: String,
    },
    /// An item of an array.
    Index {
        of: Box<Expr>,
        at: Box<Expr>,
    },
    /// The `kind` of a union value, compared with variant names.
    Tag {
        value: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        value: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// Truncation to a narrower width.
    Cast {
        value: Box<Expr>,
        to: Type,
    },
    /// A record value.
    Record {
        #[serde(rename = "type")]
        ty: String,
        fields: BTreeMap<String, Expr>,
    },
    /// A union value.
    Variant {
        #[serde(rename = "type")]
        ty: String,
        kind: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        fields: BTreeMap<String, Expr>,
    },
    /// An enum value.
    Enum {
        #[serde(rename = "type")]
        ty: String,
        value: String,
    },
    /// An array of these items, bounded by their number.
    Array {
        items: Vec<Expr>,
    },
    /// A free function.
    Call {
        name: String,
        args: Vec<Expr>,
    },
    /// A synchronous method of `self`.
    Method {
        name: String,
        args: Vec<Expr>,
    },
    /// A runtime helper: `min`, `max`, `saturating-sub`, `count-ones`, `from-bool`, `mul-div`,
    /// `mul-div-ceil`, `at`, `one`, `over`, `join`, `mask`, `mask-has`, `mask-with`,
    /// `levels-high`, `max-channels`, `position`, `seek`, `batch`, `batch-length`,
    /// `batch-is-empty`, `batch-is-full`, `batch-at`, `batch-push`, `batch-take`,
    /// `batch-clear`, `consumed`, `tx-id`, `tx-partial`, `unwrap-or`.
    Intrinsic {
        name: String,
        args: Vec<Expr>,
    },
    /// `cond ? then : else`.
    Ternary {
        cond: Box<Expr>,
        then: Box<Expr>,
        #[serde(rename = "else")]
        otherwise: Box<Expr>,
    },
    /// `some` with the value bound to `bind` when it is present, `none` otherwise.
    IfSome {
        value: Box<Expr>,
        bind: String,
        some: Box<Expr>,
        none: Box<Expr>,
    },
    /// `then` with the variant's fields bound when the value is that variant, `else`
    /// otherwise.
    IfVariant {
        value: Box<Expr>,
        variant: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        binds: BTreeMap<String, String>,
        then: Box<Expr>,
        #[serde(rename = "else")]
        otherwise: Box<Expr>,
    },
    /// The value of an option a bus decoder's body requires (`!`): a missing one cuts the
    /// body, which the recovery closes as `missing`.
    Required {
        value: Box<Expr>,
    },
    /// A runtime operation, awaited.
    Await {
        op: Op,
    },
}

/// A unary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnaryOp {
    /// Logical not.
    Not,
    /// Bitwise not, at the operand's width.
    BitNot,
    /// The negative of a signed integer, wrapping: that of the smallest number is itself.
    Neg,
}

/// A binary operator. Arithmetic is done in the smallest type that holds the values of both
/// operands and wraps there; a shift keeps the left operand's type, and a right shift of a signed one repeats its sign;
/// division truncates toward zero, and by zero it yields zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// Short-circuit and.
    And,
    /// Short-circuit or.
    Or,
}

/// A runtime operation: the only things a body waits for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Op {
    /// The next edge on the watched channels (logic).
    NextChange { mask: Box<Expr> },
    /// The next edge before a deadline, or the deadline (logic).
    NextChangeBefore { mask: Box<Expr>, until: Box<Expr> },
    /// The levels at the cursor (logic).
    Sample,
    /// The next event of the lower stream (stream).
    Next,
    /// The next item of the frame (bus).
    Item,
    /// The next item of the frame or its normal end (bus).
    ItemOrEnd,
    /// The rest of the frame (bus).
    Drain,
    /// An event; `at` may be left out in a bus decoder, where it is what was consumed.
    Emit {
        event: Box<Expr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Box<Expr>>,
    },
    /// An asynchronous method of `self`.
    Method { name: String, args: Vec<Expr> },
}

/// Parses a `"0x..."` or `"0X..."` hexadecimal 64-bit unsigned integer literal.
pub fn parse_hex_u64(text: &str) -> Option<u64> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    if digits.is_empty() {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}
