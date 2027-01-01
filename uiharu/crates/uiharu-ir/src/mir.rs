// SPDX-License-Identifier: Apache-2.0

//! Canonical Typed ANF Mid-level IR (MIR) lowered from [`crate::Module`].
//!
//! Every module — whether consumed ahead of time by `uiharu-codegen` or loaded dynamically by
//! `uiharu-interp` — lowers through [`lower`] once:
//! - lexical identifiers resolve to [`LocalId`] and [`StateId`] indices, eliminating shadowing
//!   ambiguities;
//! - integer widths and type coercions (`IntWiden`, `IntTrunc`, `WrapSome`, `OptionWiden`) are
//!   resolved once in linear time without speculative code generation;
//! - every `await` and short-circuiting control flow over effectful expressions is linearized
//!   into A-Normal Form (`MirStmt::Await`, `MirStmt::If`, `MirStmt::Loop`), so `MirExpr` is
//!   purely synchronous.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::model::{
    Arm, BinaryOp, Category, Expr, Field, FieldJson, Framing, Function, Input, Literal, Module, Op,
    Partial, Pattern, RequireKind, SchemaRef, Stmt, Type, TypeDef, TypeKind, UnaryOp, UnionVariant,
    parse_hex_u64,
};

/// An error reported while typing and lowering a [`Module`] to MIR.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{path}: {message}")]
pub struct MirError {
    /// Logical path of the offending construct, such as `decoder.methods[0].body[1]`.
    pub path: String,
    /// Explanation of why the construct is ill-typed or unsupported.
    pub message: String,
}

impl MirError {
    fn new(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            message: message.into(),
        }
    }
}

/// A concrete integer type: a bit width, unsigned (`W…`) or signed in two's complement (`I…`).
///
/// MIR carries the value of every integer as 64 bits: zero-extended when the type is
/// unsigned, sign-extended when it is signed, so that widening changes nothing and a signed
/// value reads as an `i64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntWidth {
    W8,
    W16,
    W32,
    W64,
    I8,
    I16,
    I32,
    I64,
}

impl IntWidth {
    /// Every integer type, the unsigned ones first, each kind from the smallest up.
    pub const ALL: [IntWidth; 8] = [
        IntWidth::W8,
        IntWidth::W16,
        IntWidth::W32,
        IntWidth::W64,
        IntWidth::I8,
        IntWidth::I16,
        IntWidth::I32,
        IntWidth::I64,
    ];

    /// The type a DSL primitive names, if it is an integer's.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|ty| ty.name() == name)
    }

    /// Number of bits in this integer type.
    pub const fn bits(self) -> u32 {
        match self {
            IntWidth::W8 | IntWidth::I8 => 8,
            IntWidth::W16 | IntWidth::I16 => 16,
            IntWidth::W32 | IntWidth::I32 => 32,
            IntWidth::W64 | IntWidth::I64 => 64,
        }
    }

    /// Whether the type holds negative numbers.
    pub const fn signed(self) -> bool {
        matches!(
            self,
            IntWidth::I8 | IntWidth::I16 | IntWidth::I32 | IntWidth::I64
        )
    }

    /// The low `bits` bits of `value` as this type holds them: zero-extended when it is
    /// unsigned, sign-extended when it is signed.
    pub const fn wrap(self, value: u64) -> u64 {
        let unused = 64 - self.bits();
        if self.signed() {
            (((value << unused) as i64) >> unused) as u64
        } else {
            (value << unused) >> unused
        }
    }

    /// The smallest number of this type.
    pub const fn min(self) -> i128 {
        if self.signed() {
            -(1i128 << (self.bits() - 1))
        } else {
            0
        }
    }

    /// The largest number of this type.
    pub const fn max(self) -> i128 {
        if self.signed() {
            (1i128 << (self.bits() - 1)) - 1
        } else {
            (1i128 << self.bits()) - 1
        }
    }

    /// Whether the number `value` is one of this type's.
    pub const fn fits(self, value: i128) -> bool {
        self.min() <= value && value <= self.max()
    }

    /// Whether every number of `other` is one of this type's: what an implicit conversion
    /// needs.
    pub const fn holds(self, other: Self) -> bool {
        self.min() <= other.min() && other.max() <= self.max()
    }

    /// The smallest type that holds every number of both, if there is one.
    pub fn union(self, other: Self) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|ty| ty.holds(self) && ty.holds(other))
    }

    /// The number the 64 bits `value` stand for in this type.
    pub const fn number(self, value: u64) -> i128 {
        if self.signed() {
            value as i64 as i128
        } else {
            value as i128
        }
    }

    /// Canonical DSL and Rust primitive type name.
    pub const fn name(self) -> &'static str {
        match self {
            IntWidth::W8 => "u8",
            IntWidth::W16 => "u16",
            IntWidth::W32 => "u32",
            IntWidth::W64 => "u64",
            IntWidth::I8 => "i8",
            IntWidth::I16 => "i16",
            IntWidth::I32 => "i32",
            IntWidth::I64 => "i64",
        }
    }
}

/// Resolved type of every MIR local, field, parameter and expression.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirTy {
    Unit,
    Bool,
    Int(IntWidth),
    /// Internal-only type of an untyped integer literal during natural-width synthesis.
    /// Never appears in a lowered [`MirModule`].
    IntLit,
    /// Like [`MirTy::IntLit`], for a literal below zero: only a signed type takes it.
    NegLit,
    Text,
    Mask,
    Levels,
    Range,
    Provenance,
    Cursor,
    Option(Box<MirTy>),
    Array(Box<MirTy>, u32),
    FixedArray(Box<MirTy>, u32),
    FixedBuf(Box<MirTy>, u32),
    Batch(Box<MirTy>, u32),
    Named(String),
    Edge,
    Timed,
    Received(String),
    Taken(Box<MirTy>),
}

impl MirTy {
    /// Converts a declared IR [`Type`] into [`MirTy`].
    pub fn from_ir(ty: &Type) -> Self {
        match ty {
            Type::Name(name) => match name.as_str() {
                "bool" => MirTy::Bool,
                "text" => MirTy::Text,
                "mask" => MirTy::Mask,
                "levels" => MirTy::Levels,
                "range" => MirTy::Range,
                "provenance" => MirTy::Provenance,
                "cursor" => MirTy::Cursor,
                other => match IntWidth::from_name(other) {
                    Some(width) => MirTy::Int(width),
                    None => MirTy::Named(other.to_owned()),
                },
            },
            Type::Option { option } => MirTy::Option(Box::new(MirTy::from_ir(option))),
            Type::Array { array, bound } => MirTy::Array(Box::new(MirTy::from_ir(array)), *bound),
            Type::FixedArray {
                fixed_array,
                length,
            } => MirTy::FixedArray(Box::new(MirTy::from_ir(fixed_array)), *length),
            Type::FixedBuf { fixed_buf, length } => {
                MirTy::FixedBuf(Box::new(MirTy::from_ir(fixed_buf)), *length)
            }
            Type::Batch { batch, bound } => MirTy::Batch(Box::new(MirTy::from_ir(batch)), *bound),
        }
    }

    /// Concrete integer width, if this is a sized integer type.
    pub const fn width(&self) -> Option<IntWidth> {
        match self {
            MirTy::Int(w) => Some(*w),
            _ => None,
        }
    }

    /// Whether this is a sized integer or an untyped integer literal.
    pub const fn is_int(&self) -> bool {
        matches!(self, MirTy::Int(_)) || self.is_literal()
    }

    /// Whether this is an integer literal whose type is not settled yet.
    const fn is_literal(&self) -> bool {
        matches!(self, MirTy::IntLit | MirTy::NegLit)
    }

    /// Human-readable description for diagnostics.
    pub fn describe(&self) -> String {
        match self {
            MirTy::Unit => "nothing".into(),
            MirTy::Bool => "bool".into(),
            MirTy::Int(w) => w.name().into(),
            MirTy::IntLit => "an integer literal".into(),
            MirTy::NegLit => "a negative literal".into(),
            MirTy::Text => "text".into(),
            MirTy::Mask => "mask".into(),
            MirTy::Levels => "levels".into(),
            MirTy::Range => "range".into(),
            MirTy::Provenance => "provenance".into(),
            MirTy::Cursor => "cursor".into(),
            MirTy::Option(inner) => format!("option<{}>", inner.describe()),
            MirTy::Array(item, bound) => format!("array<{}, {bound}>", item.describe()),
            MirTy::FixedArray(item, len) => format!("fixed-array<{}, {len}>", item.describe()),
            MirTy::FixedBuf(item, len) => format!("fixed-buf<{}, {len}>", item.describe()),
            MirTy::Batch(item, bound) => format!("batch<{}, {bound}>", item.describe()),
            MirTy::Named(name) => name.clone(),
            MirTy::Edge => "edge".into(),
            MirTy::Timed => "edge or quiet".into(),
            MirTy::Received(event) => format!("received<{event}>"),
            MirTy::Taken(item) => format!("taken<{}>", item.describe()),
        }
    }
}

/// A field of a record or union variant in [`TypeTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDef {
    pub name: String,
    pub ty: MirTy,
    pub channel: bool,
    pub json: Option<FieldJson>,
}

/// A record declaration in [`TypeTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
}

/// An enum or numeric-enum declaration in [`TypeTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumDef {
    pub name: String,
    pub variants: Vec<String>,
    pub numbers: Option<Vec<u64>>,
}

/// A variant of a tagged union or external enum.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantDef {
    pub name: String,
    pub fields: Vec<FieldDef>,
}

/// A tagged union or external enum declaration in [`TypeTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnionDef {
    pub name: String,
    pub variants: Vec<VariantDef>,
    pub external: bool,
}

/// Index into one of [`TypeTable`]'s declaration lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeRef {
    Record(usize),
    Enum(usize),
    Union(usize),
}

/// Generated item type name for a framed contract whose event union is `event`.
pub fn item_type_name(event: &str) -> String {
    format!("{event}Item")
}

/// Synthesizes the `<Event>Item` [`TypeDef`] for a framed contract.
pub fn item_type_def(
    event: &str,
    variants: &[UnionVariant],
    framing: &Framing,
) -> Result<TypeDef, String> {
    let mut items = Vec::new();
    for kind in &framing.items {
        let variant = variants
            .iter()
            .find(|variant| &variant.name == kind)
            .ok_or_else(|| format!("{event} has no variant {kind}"))?;
        items.push(UnionVariant {
            name: kind.clone(),
            fields: variant
                .fields
                .iter()
                .filter(|field| field.name != framing.id)
                .cloned()
                .collect(),
        });
    }
    let kind = match items.as_slice() {
        [single] => TypeKind::Record {
            fields: single.fields.clone(),
        },
        _ => TypeKind::Union { variants: items },
    };
    Ok(TypeDef {
        name: item_type_name(event),
        kind,
    })
}

/// Unified table of all declared, imported and synthesized item types of a module.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeTable {
    pub records: Vec<RecordDef>,
    pub enums: Vec<EnumDef>,
    pub unions: Vec<UnionDef>,
    by_name: HashMap<String, TypeRef>,
}

fn fields_of(fields: &[Field]) -> Vec<FieldDef> {
    fields
        .iter()
        .map(|field| FieldDef {
            name: field.name.clone(),
            ty: MirTy::from_ir(&field.ty),
            channel: field.channel,
            json: field.json,
        })
        .collect()
}

impl TypeTable {
    /// Builds the complete type table of `module`, including `<Event>Item` types for framed
    /// contracts.
    pub fn from_module(module: &Module) -> Result<Self, String> {
        let declared: Vec<&TypeDef> = module
            .types
            .iter()
            .chain(module.imports.iter().flat_map(|import| import.types.iter()))
            .collect();
        let mut items = Vec::new();
        let contracts = module
            .contracts
            .iter()
            .chain(module.imports.iter().map(|import| &import.contract));
        for contract in contracts {
            let Some(framing) = &contract.framing else {
                continue;
            };
            let variants = declared
                .iter()
                .find(|def| def.name == contract.event)
                .and_then(|def| match &def.kind {
                    TypeKind::Union { variants } => Some(variants),
                    _ => None,
                })
                .ok_or_else(|| format!("{} is not a union", contract.event))?;
            items.push(item_type_def(&contract.event, variants, framing)?);
        }
        let mut table = Self::default();
        for def in declared.into_iter().chain(items.iter()) {
            table.add(def)?;
        }
        Ok(table)
    }

    fn add(&mut self, def: &TypeDef) -> Result<(), String> {
        let reference = match &def.kind {
            TypeKind::Record { fields } => {
                self.records.push(RecordDef {
                    name: def.name.clone(),
                    fields: fields_of(fields),
                });
                TypeRef::Record(self.records.len() - 1)
            }
            TypeKind::Enum { variants } => {
                self.enums.push(EnumDef {
                    name: def.name.clone(),
                    variants: variants.iter().map(|variant| variant.0.clone()).collect(),
                    numbers: None,
                });
                TypeRef::Enum(self.enums.len() - 1)
            }
            TypeKind::NumericEnum { variants } => {
                self.enums.push(EnumDef {
                    name: def.name.clone(),
                    variants: variants.iter().map(|v| v.name.clone()).collect(),
                    numbers: Some(variants.iter().map(|v| v.value).collect()),
                });
                TypeRef::Enum(self.enums.len() - 1)
            }
            TypeKind::Union { variants } => {
                self.unions.push(UnionDef {
                    name: def.name.clone(),
                    external: false,
                    variants: variants
                        .iter()
                        .map(|variant| VariantDef {
                            name: variant.name.clone(),
                            fields: fields_of(&variant.fields),
                        })
                        .collect(),
                });
                TypeRef::Union(self.unions.len() - 1)
            }
            TypeKind::ExternalEnum { variants } => {
                self.unions.push(UnionDef {
                    name: def.name.clone(),
                    external: true,
                    variants: variants
                        .iter()
                        .map(|variant| VariantDef {
                            name: variant.name.clone(),
                            fields: variant
                                .payload
                                .as_ref()
                                .map(|ty| {
                                    vec![FieldDef {
                                        name: "value".into(),
                                        ty: MirTy::from_ir(ty),
                                        channel: false,
                                        json: None,
                                    }]
                                })
                                .unwrap_or_default(),
                        })
                        .collect(),
                });
                TypeRef::Union(self.unions.len() - 1)
            }
        };
        if self.by_name.insert(def.name.clone(), reference).is_some() {
            return Err(format!("{} is declared twice", def.name));
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<TypeRef> {
        self.by_name.get(name).copied()
    }

    pub fn record(&self, name: &str) -> Option<(usize, &RecordDef)> {
        match self.get(name)? {
            TypeRef::Record(index) => Some((index, &self.records[index])),
            _ => None,
        }
    }

    pub fn enumeration(&self, name: &str) -> Option<(usize, &EnumDef)> {
        match self.get(name)? {
            TypeRef::Enum(index) => Some((index, &self.enums[index])),
            _ => None,
        }
    }

    pub fn union(&self, name: &str) -> Option<(usize, &UnionDef)> {
        match self.get(name)? {
            TypeRef::Union(index) => Some((index, &self.unions[index])),
            _ => None,
        }
    }

    pub fn enum_variant(&self, name: &str, variant: &str) -> Option<u16> {
        let (_, def) = self.enumeration(name)?;
        let index = def.variants.iter().position(|have| have == variant)?;
        u16::try_from(index).ok()
    }

    pub fn variant(&self, name: &str, variant: &str) -> Option<(u16, &VariantDef)> {
        let (_, def) = self.union(name)?;
        let index = def.variants.iter().position(|have| have.name == variant)?;
        Some((u16::try_from(index).ok()?, &def.variants[index]))
    }

    /// Whether values of `ty` are serializable contract/configuration data.
    pub fn is_data(&self, ty: &MirTy) -> bool {
        self.is_data_seen(ty, &mut HashSet::new())
    }

    fn is_data_seen(&self, ty: &MirTy, seen: &mut HashSet<String>) -> bool {
        match ty {
            MirTy::Bool
            | MirTy::Int(_)
            | MirTy::IntLit
            | MirTy::NegLit
            | MirTy::Text
            | MirTy::Unit => true,
            MirTy::Option(inner)
            | MirTy::Array(inner, _)
            | MirTy::FixedArray(inner, _)
            | MirTy::Taken(inner) => self.is_data_seen(inner, seen),
            MirTy::FixedBuf(..)
            | MirTy::Mask
            | MirTy::Levels
            | MirTy::Range
            | MirTy::Provenance
            | MirTy::Cursor
            | MirTy::Batch(..)
            | MirTy::Edge
            | MirTy::Timed
            | MirTy::Received(_) => false,
            MirTy::Named(name) => {
                if !seen.insert(name.clone()) {
                    return false;
                }
                let ok = match self.get(name) {
                    Some(TypeRef::Enum(_)) => true,
                    Some(TypeRef::Record(index)) => self.records[index]
                        .fields
                        .iter()
                        .all(|f| self.is_data_seen(&f.ty, seen)),
                    Some(TypeRef::Union(index)) => self.unions[index]
                        .variants
                        .iter()
                        .all(|v| v.fields.iter().all(|f| self.is_data_seen(&f.ty, seen))),
                    None => false,
                };
                seen.remove(name);
                ok
            }
        }
    }

    /// Whether values of `ty` implement `Copy` in generated Rust.
    pub fn is_copy(&self, ty: &MirTy) -> bool {
        self.is_copy_seen(ty, &mut HashSet::new())
    }

    fn is_copy_seen(&self, ty: &MirTy, seen: &mut HashSet<String>) -> bool {
        match ty {
            MirTy::Bool
            | MirTy::Int(_)
            | MirTy::IntLit
            | MirTy::NegLit
            | MirTy::Mask
            | MirTy::Levels
            | MirTy::Range
            | MirTy::Provenance
            | MirTy::Edge
            | MirTy::Timed
            | MirTy::Unit => true,
            MirTy::Option(inner) | MirTy::FixedArray(inner, _) | MirTy::FixedBuf(inner, _) => {
                self.is_copy_seen(inner, seen)
            }
            MirTy::Text
            | MirTy::Cursor
            | MirTy::Array(..)
            | MirTy::Batch(..)
            | MirTy::Received(_)
            | MirTy::Taken(_) => false,
            MirTy::Named(name) => {
                if !seen.insert(name.clone()) {
                    return false;
                }
                let ok = match self.get(name) {
                    Some(TypeRef::Enum(_)) => true,
                    Some(TypeRef::Record(index)) => self.records[index]
                        .fields
                        .iter()
                        .all(|f| self.is_copy_seen(&f.ty, seen)),
                    Some(TypeRef::Union(index)) => self.unions[index]
                        .variants
                        .iter()
                        .all(|v| v.fields.iter().all(|f| self.is_copy_seen(&f.ty, seen))),
                    None => false,
                };
                seen.remove(name);
                ok
            }
        }
    }
}

/// Built-in runtime record field resolution (`(field_index, field_ty)`).
pub fn builtin_field(ty: &MirTy, name: &str) -> Option<(u32, MirTy)> {
    match (ty, name) {
        (MirTy::Edge, "tick") => Some((0, MirTy::Int(IntWidth::W64))),
        (MirTy::Edge, "changed") => Some((1, MirTy::Mask)),
        (MirTy::Edge, "levels") => Some((2, MirTy::Levels)),
        (MirTy::Received(event), "event") => Some((0, MirTy::Named(event.clone()))),
        (MirTy::Received(_), "at") => Some((1, MirTy::Provenance)),
        (MirTy::Taken(item), "items") => Some((0, MirTy::Array(item.clone(), u32::MAX))),
        (MirTy::Taken(_), "at") => Some((1, MirTy::Option(Box::new(MirTy::Provenance)))),
        (MirTy::Provenance, "span") => Some((0, MirTy::Range)),
        (MirTy::Provenance, "settled") => Some((1, MirTy::Int(IntWidth::W64))),
        (MirTy::Range, "start") => Some((0, MirTy::Int(IntWidth::W64))),
        (MirTy::Range, "end") => Some((1, MirTy::Int(IntWidth::W64))),
        _ => None,
    }
}

/// Variants of the built-in `Timed` union (`next-change-before`).
pub fn timed_variant(name: &str) -> Option<(u16, Vec<FieldDef>)> {
    let field = |name: &str, ty: MirTy| FieldDef {
        name: name.to_owned(),
        ty,
        channel: false,
        json: None,
    };
    match name {
        "edge" => Some((
            0,
            vec![
                field("tick", MirTy::Int(IntWidth::W64)),
                field("changed", MirTy::Mask),
                field("levels", MirTy::Levels),
            ],
        )),
        "quiet" => Some((1, vec![field("tick", MirTy::Int(IntWidth::W64))])),
        _ => None,
    }
}

/// Unique local variable identifier within a [`MirFunction`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalId(pub u32);

/// Unique state field identifier within a [`MirDecoder`] (`0..state.len()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StateId(pub u32);

/// Decoder kind by input port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderKind {
    Logic,
    Stream,
    Bus,
}

/// A resolved module-level constant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirConst {
    pub name: String,
    pub ty: MirTy,
    pub value: MirConstValue,
}

/// Typed value of a module-level constant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirConstValue {
    Bool(bool),
    Int {
        value: u64,
        width: IntWidth,
    },
    Text(String),
    Enum {
        enum_name: String,
        tag: u16,
        variant_name: String,
    },
    UnitVariant {
        union_name: String,
        tag: u16,
        variant_name: String,
    },
}

/// Parameter passing convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassMode {
    ByValue,
    ByRef,
    ByMutRef,
}

/// Local variable metadata in a [`MirFunction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirLocal {
    /// Original source identifier (or `_tmp_N` for compiler-generated ANF temporaries).
    pub name: String,
    /// Disambiguated identifier guaranteed collision-free across the whole function.
    pub unique_name: String,
    pub ty: MirTy,
    pub mutable: bool,
    /// Whether this local is a reference (`&` / `&mut`) to a record or borrowed `self` field.
    pub is_ref: bool,
}

/// Function parameter metadata in [`MirFunction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirParam {
    pub local: LocalId,
    pub name: String,
    pub ty: MirTy,
    pub mutable: bool,
    pub mode: PassMode,
}

/// One lowered free function or decoder method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirFunction {
    pub name: String,
    pub params: Vec<MirParam>,
    pub locals: Vec<MirLocal>,
    pub ret: MirTy,
    pub is_method: bool,
    pub is_async: bool,
    /// Whether this method mutates decoder state (directly, via `let-ref`/`borrow`, or
    /// transitively through other methods), or is `async`.
    pub mutates: bool,
    pub body: Vec<MirStmt>,
}

/// A standalone pure expression thunk (used for state initializers, `props` and `requires`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirThunk {
    pub params: Vec<MirParam>,
    pub locals: Vec<MirLocal>,
    pub ret: MirTy,
    pub expr: MirExpr,
}

/// State field in [`MirDecoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirStateField {
    pub id: StateId,
    pub name: String,
    pub ty: MirTy,
    pub readonly: bool,
    pub init: MirThunk,
}

/// Property declaration in [`MirDecoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirProp {
    pub key: String,
    pub thunk: MirThunk,
}

/// Requirement declaration in [`MirDecoder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirRequire {
    pub key: String,
    pub kind: RequireKind,
    pub values: Vec<MirThunk>,
}

/// Lowered decoder metadata, state and methods.
#[derive(Clone, Debug, PartialEq)]
pub struct MirDecoder {
    pub name: String,
    pub category: Category,
    pub kind: DecoderKind,
    pub config_ty: String,
    pub validate_fn: Option<usize>,
    pub lower_schema: Option<SchemaRef>,
    pub lower_event: Option<String>,
    pub lower_framing: Option<Framing>,
    pub output_schema: SchemaRef,
    pub event_ty: String,
    pub partial: Partial,
    pub recovery: Option<crate::model::Recovery>,
    pub state: Vec<MirStateField>,
    pub props: Vec<MirProp>,
    pub requires: Vec<MirRequire>,
    pub methods: Vec<MirFunction>,
}

/// Complete lowered module ready for ahead-of-time Rust emission or dynamic VM compilation.
#[derive(Clone, Debug, PartialEq)]
pub struct MirModule {
    pub name: String,
    pub types: TypeTable,
    pub consts: Vec<MirConst>,
    pub functions: Vec<MirFunction>,
    pub decoder: Option<MirDecoder>,
}

/// Base storage of an assignable or borrowable place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirPlaceBase {
    Local(LocalId),
    State(StateId),
}

/// Projection step from a [`MirPlaceBase`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirProj {
    Field { index: u32, name: String, ty: MirTy },
    Index { at: MirExpr, item_ty: MirTy },
}

/// Resolved lvalue place with its final type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirPlace {
    pub base: MirPlaceBase,
    pub projections: Vec<MirProj>,
    pub ty: MirTy,
}

/// Integer arithmetic and bitwise operators (all operating at an explicit [`IntWidth`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirArithOp {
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
}

/// Comparison operators (both operands already aligned to identical [`MirTy`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirCmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Short-circuit boolean operators (both operands guaranteed await-free [`MirTy::Bool`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirLogicOp {
    And,
    Or,
}

/// Formatting mode for an interpolated value in [`MirExprKind::Format`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatDisplay {
    Plain,
    TextEnum(String),
    NumericEnum(String),
}

/// Segment of a formatted string message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirFormatPart {
    Text(String),
    Value {
        expr: MirExpr,
        display: FormatDisplay,
    },
}

/// Call argument paired with its passing convention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirCallArg {
    pub expr: MirExpr,
    pub mode: PassMode,
}

/// Pure/synchronous runtime intrinsics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirIntrinsic {
    Min(IntWidth),
    Max(IntWidth),
    SaturatingSub(IntWidth),
    CountOnes,
    FromBool,
    MulDiv,
    MulDivCeil,
    At,
    One,
    Over,
    Join,
    Mask,
    MaskHas,
    MaskWith,
    LevelsHigh,
    MaxChannels,
    Position,
    Seek,
    BatchLength,
    BatchCapacity,
    BatchIsEmpty,
    BatchIsFull,
    BatchAt,
    Consumed,
    TxId,
    TxPartial,
    UnwrapOr,
}

/// Pure synchronous typed expression. Contains no `Await`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirExpr {
    pub ty: MirTy,
    pub kind: MirExprKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirExprKind {
    LitBool(bool),
    LitInt {
        value: u64,
        width: IntWidth,
    },
    LitText(String),
    Const {
        index: usize,
        name: String,
    },
    Format {
        parts: Vec<MirFormatPart>,
    },
    None,
    WrapSome(Box<MirExpr>),
    OptionWiden {
        value: Box<MirExpr>,
        from: IntWidth,
        to: IntWidth,
    },
    IntWiden {
        value: Box<MirExpr>,
        from: IntWidth,
        to: IntWidth,
    },
    IntTrunc {
        value: Box<MirExpr>,
        from: IntWidth,
        to: IntWidth,
    },
    Local(LocalId),
    Config,
    Rate,
    State(StateId),
    Field {
        of: Box<MirExpr>,
        index: u32,
        name: String,
    },
    Index {
        of: Box<MirExpr>,
        at: Box<MirExpr>,
    },
    BufGet {
        buf: Box<MirExpr>,
        at: Box<MirExpr>,
    },
    BufLength {
        buf: Box<MirExpr>,
        length: u32,
    },
    UnaryNot(Box<MirExpr>),
    BitNot {
        value: Box<MirExpr>,
        width: IntWidth,
    },
    Arith {
        op: MirArithOp,
        width: IntWidth,
        left: Box<MirExpr>,
        right: Box<MirExpr>,
    },
    Cmp {
        op: MirCmpOp,
        left: Box<MirExpr>,
        right: Box<MirExpr>,
    },
    Logic {
        op: MirLogicOp,
        left: Box<MirExpr>,
        right: Box<MirExpr>,
    },
    Record {
        name: String,
        type_idx: usize,
        fields: Vec<(String, MirExpr)>,
    },
    Variant {
        union_name: String,
        union_idx: usize,
        tag: u16,
        variant_name: String,
        external: bool,
        fields: Vec<(String, MirExpr)>,
    },
    Enum {
        enum_name: String,
        enum_idx: usize,
        tag: u16,
        variant_name: String,
    },
    Array {
        items: Vec<MirExpr>,
        fixed: bool,
        item_ty: MirTy,
    },
    FixedBufNew {
        item_ty: MirTy,
        length: u32,
        fill: Box<MirExpr>,
    },
    BatchNew {
        item_ty: MirTy,
        bound: u32,
    },
    Call {
        func_idx: usize,
        name: String,
        args: Vec<MirCallArg>,
    },
    Method {
        method_idx: usize,
        name: String,
        args: Vec<MirCallArg>,
    },
    BatchTake {
        target: MirPlace,
        item_ty: MirTy,
    },
    Intrinsic {
        kind: MirIntrinsic,
        args: Vec<MirExpr>,
    },
    Ternary {
        cond: Box<MirExpr>,
        then: Box<MirExpr>,
        otherwise: Box<MirExpr>,
    },
    IfSome {
        value: Box<MirExpr>,
        bind: LocalId,
        some: Box<MirExpr>,
        none: Box<MirExpr>,
    },
    IfVariant {
        value: Box<MirExpr>,
        union_name: String,
        tag: u16,
        variant_name: String,
        external: bool,
        binds: Vec<(u32, String, LocalId)>,
        then: Box<MirExpr>,
        otherwise: Box<MirExpr>,
    },
    Required(Box<MirExpr>),
}

/// Awaited runtime operation or async method call (only appears in [`MirStmt::Await`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirOp {
    NextChange {
        mask: MirExpr,
    },
    NextChangeBefore {
        mask: MirExpr,
        until: MirExpr,
    },
    Sample,
    Next {
        lower_event: String,
    },
    Item {
        cursor: LocalId,
        item_ty: MirTy,
    },
    ItemOrEnd {
        cursor: LocalId,
        item_ty: MirTy,
    },
    Drain {
        cursor: LocalId,
    },
    Emit {
        event: MirExpr,
        at: Option<MirExpr>,
    },
    AsyncMethod {
        method_idx: usize,
        name: String,
        args: Vec<MirCallArg>,
        ret: MirTy,
    },
}

/// Match arm pattern in [`MirStmt::Match`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirPattern {
    Variant {
        tag: u16,
        variant_name: String,
        external: bool,
        binds: Vec<(u32, String, LocalId)>,
    },
    Values(Vec<MirPatternValue>),
    Default,
}

/// Scalar literal or enum variant in a [`MirPattern::Values`] arm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirPatternValue {
    Bool(bool),
    Int {
        value: u64,
        width: IntWidth,
    },
    Enum {
        enum_name: String,
        tag: u16,
        variant_name: String,
    },
}

/// Match arm in [`MirStmt::Match`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirArm {
    pub pattern: MirPattern,
    pub body: Vec<MirStmt>,
}

/// Lowered statement in ANF + structured control flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirStmt {
    Let {
        id: LocalId,
        value: MirExpr,
    },
    /// Declares an uninitialized local initialized on every branch of a following `If`/`Match`.
    LetUninit {
        id: LocalId,
    },
    LetRef {
        id: LocalId,
        place: MirPlace,
    },
    Assign {
        target: MirPlace,
        op: Option<MirArithOp>,
        width: Option<IntWidth>,
        value: MirExpr,
    },
    BatchPush {
        target: MirPlace,
        item: MirExpr,
        at: MirExpr,
    },
    BatchClear {
        target: MirPlace,
    },
    BufSet {
        target: MirPlace,
        at: MirExpr,
        value: MirExpr,
    },
    BufFill {
        target: MirPlace,
        value: MirExpr,
    },
    Await {
        dst: Option<LocalId>,
        op: MirOp,
    },
    If {
        cond: MirExpr,
        then: Vec<MirStmt>,
        otherwise: Vec<MirStmt>,
    },
    IfSome {
        value: MirExpr,
        borrow_place: Option<MirPlace>,
        bind: LocalId,
        then: Vec<MirStmt>,
        otherwise: Vec<MirStmt>,
    },
    LetSome {
        value: MirExpr,
        borrow_place: Option<MirPlace>,
        bind: LocalId,
        otherwise: Vec<MirStmt>,
    },
    Match {
        value: MirExpr,
        exhaustive: bool,
        arms: Vec<MirArm>,
    },
    Block {
        label: Option<String>,
        body: Vec<MirStmt>,
    },
    Loop {
        label: Option<String>,
        body: Vec<MirStmt>,
    },
    While {
        label: Option<String>,
        cond: MirExpr,
        body: Vec<MirStmt>,
    },
    ForRange {
        label: Option<String>,
        var: LocalId,
        width: IntWidth,
        from: MirExpr,
        to: MirExpr,
        inclusive: bool,
        body: Vec<MirStmt>,
    },
    ForEach {
        label: Option<String>,
        var: LocalId,
        item_ty: MirTy,
        array: MirExpr,
        body: Vec<MirStmt>,
    },
    Break {
        label: Option<String>,
    },
    Continue {
        label: Option<String>,
    },
    Return {
        value: Option<MirExpr>,
    },
    Expr {
        expr: MirExpr,
    },
}

// ============================================================================
// Lowering engine
// ============================================================================

#[derive(Clone, Debug)]
struct Sig {
    idx: usize,
    params: Vec<(String, MirTy, bool, PassMode)>,
    ret: MirTy,
    is_async: bool,
}

struct LowerEnv<'a> {
    types: &'a TypeTable,
    consts: Vec<MirConst>,
    const_by_name: HashMap<String, usize>,
    functions: HashMap<String, Sig>,
    methods: HashMap<String, Sig>,
    state: Vec<(String, MirTy, bool)>,
    state_by_name: HashMap<String, StateId>,
    config_ty: Option<String>,
    kind: DecoderKind,
    lower_event: Option<String>,
    event_ty: Option<String>,
}

#[derive(Clone)]
struct ControlEntry {
    label: Option<String>,
    is_loop: bool,
}

struct FnLowerer<'a, 'e> {
    env: &'a LowerEnv<'e>,
    locals: Vec<MirLocal>,
    used_names: HashSet<String>,
    scopes: Vec<HashMap<String, LocalId>>,
    synth_scopes: Vec<HashMap<String, MirTy>>,
    controls: Vec<ControlEntry>,
    in_method: bool,
    is_async: bool,
    visible_state_limit: usize,
    cursor_local: Option<LocalId>,
    ret: MirTy,
    path: String,
    temp_counter: u32,
    natural_cache: HashMap<usize, MirTy>,
}

/// Lowers a validated [`Module`] into canonical [`MirModule`].
pub fn lower(module: &Module) -> Result<MirModule, MirError> {
    let types = TypeTable::from_module(module).map_err(|msg| MirError::new("types", msg))?;

    let mut kind = DecoderKind::Logic;
    let mut config_ty = None;
    let mut lower_schema = None;
    let mut lower_event = None;
    let mut lower_framing = None;
    let mut output_schema = None;
    let mut event_ty = None;

    if let Some(decoder) = &module.decoder {
        if types.record(&decoder.config.ty).is_none() {
            return Err(MirError::new(
                "decoder.config",
                format!("{} is not a record", decoder.config.ty),
            ));
        }
        config_ty = Some(decoder.config.ty.clone());

        let (dk, in_schema) = match &decoder.input {
            Input::Logic => (DecoderKind::Logic, None),
            Input::Stream { schema } => (DecoderKind::Stream, Some(schema.clone())),
            Input::Bus { schema } => (DecoderKind::Bus, Some(schema.clone())),
        };
        kind = dk;
        if let Some(schema) = in_schema {
            let contract = module
                .imports
                .iter()
                .map(|imp| &imp.contract)
                .chain(module.contracts.iter())
                .find(|c| c.schema == schema)
                .ok_or_else(|| {
                    MirError::new("decoder.input", format!("{} is not imported", schema.name))
                })?;
            if dk == DecoderKind::Bus && contract.framing.is_none() {
                return Err(MirError::new(
                    "decoder.input",
                    "a bus input reads a framed contract",
                ));
            }
            lower_schema = Some(schema);
            lower_event = Some(contract.event.clone());
            lower_framing = contract.framing.clone();
        }
        let out_contract = module
            .imports
            .iter()
            .map(|imp| &imp.contract)
            .chain(module.contracts.iter())
            .find(|c| c.schema == decoder.output.schema)
            .ok_or_else(|| {
                MirError::new("decoder.output", "the output's contract is not in scope")
            })?;
        if !types.is_data(&MirTy::Named(out_contract.event.clone())) {
            return Err(MirError::new(
                "decoder.output",
                format!("{} carries values that are not data", out_contract.event),
            ));
        }
        output_schema = Some(decoder.output.schema.clone());
        event_ty = Some(out_contract.event.clone());
    }

    let mut consts = Vec::with_capacity(module.consts.len());
    let mut const_by_name = HashMap::new();
    for constant in &module.consts {
        let ty = MirTy::from_ir(&constant.ty);
        let cpath = format!("consts.{}", constant.name);
        let value = lower_const(&types, &cpath, &constant.value, &ty)?;
        const_by_name.insert(constant.name.clone(), consts.len());
        consts.push(MirConst {
            name: constant.name.clone(),
            ty,
            value,
        });
    }

    let mut state = Vec::new();
    let mut state_by_name = HashMap::new();
    if let Some(decoder) = &module.decoder {
        for (idx, field) in decoder.state.iter().enumerate() {
            let id = StateId(u32::try_from(idx).unwrap_or(u32::MAX));
            state_by_name.insert(field.name.clone(), id);
            state.push((
                field.name.clone(),
                MirTy::from_ir(&field.ty),
                field.readonly,
            ));
        }
    }

    let make_sig = |idx: usize, f: &Function| -> Sig {
        let params = f
            .params
            .iter()
            .map(|p| {
                let ty = MirTy::from_ir(&p.ty);
                let mode = if let MirTy::Named(name) = &ty
                    && types.record(name).is_some()
                {
                    if p.mutable {
                        PassMode::ByMutRef
                    } else {
                        PassMode::ByRef
                    }
                } else {
                    PassMode::ByValue
                };
                (p.name.clone(), ty, p.mutable, mode)
            })
            .collect();
        Sig {
            idx,
            params,
            ret: f.ret.as_ref().map_or(MirTy::Unit, MirTy::from_ir),
            is_async: f.is_async,
        }
    };

    let mut functions = HashMap::new();
    for (idx, f) in module.functions.iter().enumerate() {
        functions.insert(f.name.clone(), make_sig(idx, f));
    }
    let mut methods = HashMap::new();
    if let Some(decoder) = &module.decoder {
        for (idx, m) in decoder.methods.iter().enumerate() {
            methods.insert(m.name.clone(), make_sig(idx, m));
        }
    }

    let env = LowerEnv {
        types: &types,
        consts,
        const_by_name,
        functions,
        methods,
        state,
        state_by_name,
        config_ty,
        kind,
        lower_event,
        event_ty,
    };

    let mut mir_functions = Vec::with_capacity(module.functions.len());
    for (idx, f) in module.functions.iter().enumerate() {
        let sig = &env.functions[&f.name];
        let path = format!("functions[{idx}]");
        let lowered = FnLowerer::new(&env, &path, false, false, 0, sig.ret.clone())
            .lower_function(&f.name, sig, &f.body)?;
        mir_functions.push(lowered);
    }

    let mir_decoder = if let Some(decoder) = &module.decoder {
        let mut mir_state = Vec::with_capacity(decoder.state.len());
        for (idx, field) in decoder.state.iter().enumerate() {
            let ty = MirTy::from_ir(&field.ty);
            let path = format!("decoder.state[{idx}]");
            let thunk = FnLowerer::new(&env, &path, true, false, idx, ty.clone()).lower_thunk(
                &[],
                &field.init,
                Some(&ty),
            )?;
            mir_state.push(MirStateField {
                id: StateId(u32::try_from(idx).unwrap_or(u32::MAX)),
                name: field.name.clone(),
                ty,
                readonly: field.readonly,
                init: thunk,
            });
        }

        let cfg_param = [(
            "config".to_owned(),
            MirTy::Named(decoder.config.ty.clone()),
            PassMode::ByRef,
        )];
        let mut mir_props = Vec::with_capacity(decoder.props.len());
        for (idx, prop) in decoder.props.iter().enumerate() {
            let path = format!("decoder.props[{idx}]");
            let thunk = FnLowerer::new(&env, &path, false, false, 0, MirTy::Unit).lower_thunk(
                &cfg_param,
                &prop.value,
                None,
            )?;
            mir_props.push(MirProp {
                key: prop.key.clone(),
                thunk,
            });
        }

        let mut mir_requires = Vec::with_capacity(decoder.requires.len());
        for (idx, req) in decoder.requires.iter().enumerate() {
            let mut values = Vec::with_capacity(req.values.len());
            for (j, val) in req.values.iter().enumerate() {
                let path = format!("decoder.requires[{idx}].values[{j}]");
                let thunk = FnLowerer::new(&env, &path, false, false, 0, MirTy::Unit)
                    .lower_thunk(&cfg_param, val, None)?;
                values.push(thunk);
            }
            mir_requires.push(MirRequire {
                key: req.key.clone(),
                kind: req.requirement,
                values,
            });
        }

        let mut mir_methods = Vec::with_capacity(decoder.methods.len());
        for (idx, m) in decoder.methods.iter().enumerate() {
            let sig = &env.methods[&m.name];
            let path = format!("decoder.methods[{idx}]");
            let lowered = FnLowerer::new(
                &env,
                &path,
                true,
                sig.is_async,
                decoder.state.len(),
                sig.ret.clone(),
            )
            .lower_function(&m.name, sig, &m.body)?;
            mir_methods.push(lowered);
        }
        compute_method_mutability(&mut mir_methods);

        let validate_fn = match &decoder.config.validate {
            Some(vname) => Some(env.functions.get(vname).map(|s| s.idx).ok_or_else(|| {
                MirError::new(
                    "decoder.config.validate",
                    format!("{vname} is not a function"),
                )
            })?),
            None => None,
        };

        Some(MirDecoder {
            name: decoder.name.clone(),
            category: decoder.category,
            kind: env.kind,
            config_ty: decoder.config.ty.clone(),
            validate_fn,
            lower_schema,
            lower_event: env.lower_event.clone(),
            lower_framing,
            output_schema: output_schema.expect("checked"),
            event_ty: env.event_ty.clone().expect("checked"),
            partial: decoder.partial.unwrap_or(Partial::Drain),
            recovery: decoder.recovery.clone(),
            state: mir_state,
            props: mir_props,
            requires: mir_requires,
            methods: mir_methods,
        })
    } else {
        None
    };

    let consts = env.consts;
    Ok(MirModule {
        name: module.name.clone(),
        types,
        consts,
        functions: mir_functions,
        decoder: mir_decoder,
    })
}

fn lower_const(
    types: &TypeTable,
    path: &str,
    lit: &Literal,
    ty: &MirTy,
) -> Result<MirConstValue, MirError> {
    if let MirTy::Named(name) = ty {
        if let Some((_, def)) = types.enumeration(name) {
            let index = match (lit, &def.numbers) {
                (Literal::Int(number), Some(numbers)) => numbers.iter().position(|v| v == number),
                (Literal::Text(text), None) => def.variants.iter().position(|v| v == text),
                _ => None,
            }
            .ok_or_else(|| {
                MirError::new(path, format!("the constant is not a variant of {name}"))
            })?;
            let tag = u16::try_from(index)
                .map_err(|_| MirError::new(path, format!("too many variants in {name}")))?;
            return Ok(MirConstValue::Enum {
                enum_name: name.clone(),
                tag,
                variant_name: def.variants[index].clone(),
            });
        }
        if let Literal::Text(text) = lit
            && let Some((tag, variant)) = types.variant(name, text)
            && variant.fields.is_empty()
            && types.union(name).is_some_and(|(_, def)| def.external)
        {
            return Ok(MirConstValue::UnitVariant {
                union_name: name.clone(),
                tag,
                variant_name: text.clone(),
            });
        }
        return Err(MirError::new(
            path,
            format!("the constant is not a scalar value of {name}"),
        ));
    }
    match (lit, ty) {
        (Literal::Bool(b), MirTy::Bool) => Ok(MirConstValue::Bool(*b)),
        (Literal::Int(_) | Literal::Negative(_), MirTy::Int(w)) => {
            let value = lit.number().and_then(|n| literal_in(n, *w));
            Ok(MirConstValue::Int {
                value: value.ok_or_else(|| MirError::new(path, does_not_fit(lit, *w)))?,
                width: *w,
            })
        }
        (Literal::Text(hex), MirTy::Int(w)) => {
            let n = parse_hex_u64(hex).ok_or_else(|| {
                MirError::new(
                    path,
                    format!("{hex:?} is not a valid 64-bit hexadecimal literal"),
                )
            })?;
            // The 64 bits of the value, sign-extended below zero.
            if w.wrap(n) != n {
                return Err(MirError::new(path, does_not_fit(lit, *w)));
            }
            Ok(MirConstValue::Int {
                value: n,
                width: *w,
            })
        }
        (Literal::Text(s), MirTy::Text) => Ok(MirConstValue::Text(s.clone())),
        _ => Err(MirError::new(
            path,
            format!("constant does not match {}", ty.describe()),
        )),
    }
}

fn compute_method_mutability(methods: &mut [MirFunction]) {
    let mut mutating: HashSet<usize> = methods
        .iter()
        .enumerate()
        .filter(|(_, m)| m.is_async || stmts_write_self(&m.body))
        .map(|(i, _)| i)
        .collect();
    loop {
        let before = mutating.len();
        for (idx, method) in methods.iter().enumerate() {
            if !mutating.contains(&idx) && stmts_call_any(&method.body, &mutating) {
                mutating.insert(idx);
            }
        }
        if mutating.len() == before {
            break;
        }
    }
    for (idx, method) in methods.iter_mut().enumerate() {
        method.mutates = mutating.contains(&idx);
    }
}

fn place_is_state(place: &MirPlace) -> bool {
    matches!(place.base, MirPlaceBase::State(_))
}

fn stmts_write_self(stmts: &[MirStmt]) -> bool {
    fn in_expr(expr: &MirExpr) -> bool {
        match &expr.kind {
            MirExprKind::BatchTake { target, .. } => place_is_state(target),
            MirExprKind::Format { parts } => parts.iter().any(|p| match p {
                MirFormatPart::Text(_) => false,
                MirFormatPart::Value { expr, .. } => in_expr(expr),
            }),
            MirExprKind::WrapSome(v)
            | MirExprKind::OptionWiden { value: v, .. }
            | MirExprKind::IntWiden { value: v, .. }
            | MirExprKind::IntTrunc { value: v, .. }
            | MirExprKind::Field { of: v, .. }
            | MirExprKind::BufLength { buf: v, .. }
            | MirExprKind::UnaryNot(v)
            | MirExprKind::BitNot { value: v, .. }
            | MirExprKind::FixedBufNew { fill: v, .. }
            | MirExprKind::Required(v) => in_expr(v),
            MirExprKind::Index { of: a, at: b }
            | MirExprKind::BufGet { buf: a, at: b }
            | MirExprKind::Arith {
                left: a, right: b, ..
            }
            | MirExprKind::Cmp {
                left: a, right: b, ..
            }
            | MirExprKind::Logic {
                left: a, right: b, ..
            } => in_expr(a) || in_expr(b),
            MirExprKind::Record { fields, .. } | MirExprKind::Variant { fields, .. } => {
                fields.iter().any(|(_, e)| in_expr(e))
            }
            MirExprKind::Array { items, .. } | MirExprKind::Intrinsic { args: items, .. } => {
                items.iter().any(in_expr)
            }
            MirExprKind::Call { args, .. } | MirExprKind::Method { args, .. } => {
                args.iter().any(|a| in_expr(&a.expr))
            }
            MirExprKind::Ternary {
                cond,
                then,
                otherwise,
            } => in_expr(cond) || in_expr(then) || in_expr(otherwise),
            MirExprKind::IfSome {
                value, some, none, ..
            } => in_expr(value) || in_expr(some) || in_expr(none),
            MirExprKind::IfVariant {
                value,
                then,
                otherwise,
                ..
            } => in_expr(value) || in_expr(then) || in_expr(otherwise),
            _ => false,
        }
    }

    stmts.iter().any(|stmt| match stmt {
        MirStmt::Assign { target, value, .. } => place_is_state(target) || in_expr(value),
        MirStmt::LetRef { .. } => true,
        MirStmt::BatchPush {
            target, item, at, ..
        } => place_is_state(target) || in_expr(item) || in_expr(at),
        MirStmt::BatchClear { target } => place_is_state(target),
        MirStmt::BufSet {
            target, at, value, ..
        } => place_is_state(target) || in_expr(at) || in_expr(value),
        MirStmt::BufFill { target, value } => place_is_state(target) || in_expr(value),
        MirStmt::Let { value, .. } | MirStmt::Expr { expr: value } => in_expr(value),
        MirStmt::Return { value } => value.as_ref().is_some_and(in_expr),
        MirStmt::If {
            cond,
            then,
            otherwise,
        } => in_expr(cond) || stmts_write_self(then) || stmts_write_self(otherwise),
        MirStmt::IfSome {
            value,
            borrow_place,
            then,
            otherwise,
            ..
        } => {
            borrow_place.is_some()
                || in_expr(value)
                || stmts_write_self(then)
                || stmts_write_self(otherwise)
        }
        MirStmt::LetSome {
            value,
            borrow_place,
            otherwise,
            ..
        } => borrow_place.is_some() || in_expr(value) || stmts_write_self(otherwise),
        MirStmt::Match { value, arms, .. } => {
            in_expr(value) || arms.iter().any(|arm| stmts_write_self(&arm.body))
        }
        MirStmt::Block { body, .. } | MirStmt::Loop { body, .. } => stmts_write_self(body),
        MirStmt::While { cond, body, .. } => in_expr(cond) || stmts_write_self(body),
        MirStmt::ForRange { from, to, body, .. } => {
            in_expr(from) || in_expr(to) || stmts_write_self(body)
        }
        MirStmt::ForEach { array, body, .. } => in_expr(array) || stmts_write_self(body),
        MirStmt::Await { .. } => true,
        MirStmt::LetUninit { .. } | MirStmt::Break { .. } | MirStmt::Continue { .. } => false,
    })
}

fn stmts_call_any(stmts: &[MirStmt], targets: &HashSet<usize>) -> bool {
    fn in_expr(expr: &MirExpr, targets: &HashSet<usize>) -> bool {
        match &expr.kind {
            MirExprKind::Method {
                method_idx, args, ..
            } => targets.contains(method_idx) || args.iter().any(|a| in_expr(&a.expr, targets)),
            MirExprKind::Call { args, .. } => args.iter().any(|a| in_expr(&a.expr, targets)),
            MirExprKind::Format { parts } => parts.iter().any(|p| match p {
                MirFormatPart::Text(_) => false,
                MirFormatPart::Value { expr, .. } => in_expr(expr, targets),
            }),
            MirExprKind::WrapSome(v)
            | MirExprKind::OptionWiden { value: v, .. }
            | MirExprKind::IntWiden { value: v, .. }
            | MirExprKind::IntTrunc { value: v, .. }
            | MirExprKind::Field { of: v, .. }
            | MirExprKind::BufLength { buf: v, .. }
            | MirExprKind::UnaryNot(v)
            | MirExprKind::BitNot { value: v, .. }
            | MirExprKind::FixedBufNew { fill: v, .. }
            | MirExprKind::Required(v) => in_expr(v, targets),
            MirExprKind::Index { of: a, at: b }
            | MirExprKind::BufGet { buf: a, at: b }
            | MirExprKind::Arith {
                left: a, right: b, ..
            }
            | MirExprKind::Cmp {
                left: a, right: b, ..
            }
            | MirExprKind::Logic {
                left: a, right: b, ..
            } => in_expr(a, targets) || in_expr(b, targets),
            MirExprKind::Record { fields, .. } | MirExprKind::Variant { fields, .. } => {
                fields.iter().any(|(_, e)| in_expr(e, targets))
            }
            MirExprKind::Array { items, .. } | MirExprKind::Intrinsic { args: items, .. } => {
                items.iter().any(|e| in_expr(e, targets))
            }
            MirExprKind::Ternary {
                cond,
                then,
                otherwise,
            } => in_expr(cond, targets) || in_expr(then, targets) || in_expr(otherwise, targets),
            MirExprKind::IfSome {
                value, some, none, ..
            } => in_expr(value, targets) || in_expr(some, targets) || in_expr(none, targets),
            MirExprKind::IfVariant {
                value,
                then,
                otherwise,
                ..
            } => in_expr(value, targets) || in_expr(then, targets) || in_expr(otherwise, targets),
            _ => false,
        }
    }

    stmts.iter().any(|stmt| match stmt {
        MirStmt::Let { value, .. } | MirStmt::Expr { expr: value } => in_expr(value, targets),
        MirStmt::Assign { target, value, .. } => {
            target.projections.iter().any(|p| match p {
                MirProj::Index { at, .. } => in_expr(at, targets),
                MirProj::Field { .. } => false,
            }) || in_expr(value, targets)
        }
        MirStmt::BatchPush { item, at, .. } => in_expr(item, targets) || in_expr(at, targets),
        MirStmt::BufSet { at, value, .. } => in_expr(at, targets) || in_expr(value, targets),
        MirStmt::BufFill { value, .. } => in_expr(value, targets),
        MirStmt::Await { op, .. } => match op {
            MirOp::AsyncMethod {
                method_idx, args, ..
            } => targets.contains(method_idx) || args.iter().any(|a| in_expr(&a.expr, targets)),
            MirOp::NextChange { mask } => in_expr(mask, targets),
            MirOp::NextChangeBefore { mask, until } => {
                in_expr(mask, targets) || in_expr(until, targets)
            }
            MirOp::Emit { event, at } => {
                in_expr(event, targets) || at.as_ref().is_some_and(|a| in_expr(a, targets))
            }
            _ => false,
        },
        MirStmt::Return { value } => value.as_ref().is_some_and(|v| in_expr(v, targets)),
        MirStmt::If {
            cond,
            then,
            otherwise,
        } => {
            in_expr(cond, targets)
                || stmts_call_any(then, targets)
                || stmts_call_any(otherwise, targets)
        }
        MirStmt::IfSome {
            value,
            then,
            otherwise,
            ..
        } => {
            in_expr(value, targets)
                || stmts_call_any(then, targets)
                || stmts_call_any(otherwise, targets)
        }
        MirStmt::LetSome {
            value, otherwise, ..
        } => in_expr(value, targets) || stmts_call_any(otherwise, targets),
        MirStmt::Match { value, arms, .. } => {
            in_expr(value, targets) || arms.iter().any(|a| stmts_call_any(&a.body, targets))
        }
        MirStmt::Block { body, .. } | MirStmt::Loop { body, .. } => stmts_call_any(body, targets),
        MirStmt::While { cond, body, .. } => {
            in_expr(cond, targets) || stmts_call_any(body, targets)
        }
        MirStmt::ForRange { from, to, body, .. } => {
            in_expr(from, targets) || in_expr(to, targets) || stmts_call_any(body, targets)
        }
        MirStmt::ForEach { array, body, .. } => {
            in_expr(array, targets) || stmts_call_any(body, targets)
        }
        _ => false,
    })
}

impl<'a, 'e> FnLowerer<'a, 'e> {
    fn new(
        env: &'a LowerEnv<'e>,
        path: &str,
        in_method: bool,
        is_async: bool,
        visible_state_limit: usize,
        ret: MirTy,
    ) -> Self {
        Self {
            env,
            locals: Vec::new(),
            used_names: HashSet::new(),
            scopes: vec![HashMap::new()],
            synth_scopes: Vec::new(),
            controls: Vec::new(),
            in_method,
            is_async,
            visible_state_limit,
            cursor_local: None,
            ret,
            path: path.to_owned(),
            temp_counter: 0,
            natural_cache: HashMap::new(),
        }
    }

    fn err<T>(&self, message: impl Into<String>) -> Result<T, MirError> {
        Err(MirError::new(self.path.clone(), message))
    }

    fn with_path<T>(
        &mut self,
        suffix: &str,
        f: impl FnOnce(&mut Self) -> Result<T, MirError>,
    ) -> Result<T, MirError> {
        let saved = self.path.clone();
        self.path.push_str(suffix);
        let result = f(self);
        self.path = saved;
        result
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn alloc_local(&mut self, name: &str, ty: MirTy, mutable: bool, is_ref: bool) -> LocalId {
        let unique_name = if self.used_names.insert(name.to_owned()) {
            name.to_owned()
        } else {
            let mut n = 2u32;
            loop {
                let candidate = format!("{name}_{n}");
                if self.used_names.insert(candidate.clone()) {
                    break candidate;
                }
                n += 1;
            }
        };
        let id = LocalId(u32::try_from(self.locals.len()).unwrap_or(u32::MAX));
        self.locals.push(MirLocal {
            name: name.to_owned(),
            unique_name,
            ty,
            mutable,
            is_ref,
        });
        id
    }

    fn declare(&mut self, name: &str, ty: MirTy, mutable: bool, is_ref: bool) -> LocalId {
        let id = self.alloc_local(name, ty, mutable, is_ref);
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), id);
        }
        id
    }

    fn alloc_temp(&mut self, ty: MirTy, mutable: bool) -> LocalId {
        self.temp_counter += 1;
        let name = format!("_tmp_{}", self.temp_counter);
        self.alloc_local(&name, ty, mutable, false)
    }

    fn lookup(&self, name: &str) -> Option<LocalId> {
        self.scopes.iter().rev().find_map(|s| s.get(name).copied())
    }

    fn local_info(&self, id: LocalId) -> &MirLocal {
        &self.locals[id.0 as usize]
    }

    fn lower_function(
        mut self,
        name: &str,
        sig: &Sig,
        body: &[Stmt],
    ) -> Result<MirFunction, MirError> {
        let mut params = Vec::with_capacity(sig.params.len());
        for (pname, pty, mutable, mode) in &sig.params {
            let is_ref = *mode != PassMode::ByValue;
            let id = self.declare(pname, pty.clone(), *mutable, is_ref);
            if *pty == MirTy::Cursor {
                self.cursor_local = Some(id);
            }
            params.push(MirParam {
                local: id,
                name: pname.clone(),
                ty: pty.clone(),
                mutable: *mutable,
                mode: *mode,
            });
        }
        let body = self.with_path(".body", |this| this.lower_block(body))?;
        Ok(MirFunction {
            name: name.to_owned(),
            params,
            locals: self.locals,
            ret: self.ret,
            is_method: self.in_method,
            is_async: self.is_async,
            mutates: self.is_async,
            body,
        })
    }

    fn lower_thunk(
        mut self,
        params_spec: &[(String, MirTy, PassMode)],
        expr: &Expr,
        expected: Option<&MirTy>,
    ) -> Result<MirThunk, MirError> {
        let mut params = Vec::with_capacity(params_spec.len());
        for (pname, pty, mode) in params_spec {
            let is_ref = *mode != PassMode::ByValue;
            let id = self.declare(pname, pty.clone(), false, is_ref);
            params.push(MirParam {
                local: id,
                name: pname.clone(),
                ty: pty.clone(),
                mutable: false,
                mode: *mode,
            });
        }
        let mut stmts = Vec::new();
        let lowered = self.lower_expr(expr, expected, &mut stmts)?;
        if !stmts.is_empty() {
            return self.err("an initializer or port expression must be synchronous");
        }
        let expr = match expected {
            Some(want) => self.coerce(lowered, want)?,
            None => lowered,
        };
        let ret = expr.ty.clone();
        Ok(MirThunk {
            params,
            locals: self.locals,
            ret,
            expr,
        })
    }

    // Statements

    fn lower_block(&mut self, body: &[Stmt]) -> Result<Vec<MirStmt>, MirError> {
        self.push_scope();
        let mut out = Vec::with_capacity(body.len());
        for (idx, stmt) in body.iter().enumerate() {
            self.with_path(&format!("[{idx}]"), |this| this.lower_stmt(stmt, &mut out))?;
        }
        self.pop_scope();
        Ok(out)
    }

    fn lower_nested(&mut self, suffix: &str, body: &[Stmt]) -> Result<Vec<MirStmt>, MirError> {
        self.with_path(suffix, |this| this.lower_block(body))
    }

    fn lower_stmt(&mut self, stmt: &Stmt, out: &mut Vec<MirStmt>) -> Result<(), MirError> {
        match stmt {
            Stmt::Let {
                name,
                mutable,
                ty,
                value,
            } => {
                let declared = ty.as_ref().map(MirTy::from_ir);
                if let Expr::Await { op } = value {
                    let (mir_op, op_ty) = self.lower_op(op, out)?;
                    let final_ty = match &declared {
                        Some(want) => want.clone(),
                        None => op_ty.clone(),
                    };
                    if declared.is_none() || declared.as_ref() == Some(&op_ty) {
                        let id = self.declare(name, final_ty, *mutable, false);
                        out.push(MirStmt::Await {
                            dst: Some(id),
                            op: mir_op,
                        });
                    } else {
                        let raw = self.alloc_temp(op_ty.clone(), false);
                        out.push(MirStmt::Await {
                            dst: Some(raw),
                            op: mir_op,
                        });
                        let coerced = self.coerce(
                            MirExpr {
                                ty: op_ty,
                                kind: MirExprKind::Local(raw),
                            },
                            &final_ty,
                        )?;
                        let id = self.declare(name, final_ty, *mutable, false);
                        out.push(MirStmt::Let { id, value: coerced });
                    }
                    return Ok(());
                }
                let val = self.lower_expr(value, declared.as_ref(), out)?;
                let val = match declared {
                    Some(want) => self.coerce(val, &want)?,
                    None => {
                        if val.ty.is_literal() {
                            return self.err(format!("the width of {name} is unknown"));
                        }
                        val
                    }
                };
                let id = self.declare(name, val.ty.clone(), *mutable, false);
                out.push(MirStmt::Let { id, value: val });
            }
            Stmt::LetRef { name, place } => {
                let mir_place = self
                    .lower_place(place, false, out)?
                    .filter(place_is_state)
                    .ok_or_else(|| {
                        MirError::new(self.path.clone(), "a reference borrows a field of self")
                    })?;
                let id = self.declare(name, mir_place.ty.clone(), false, true);
                out.push(MirStmt::LetRef {
                    id,
                    place: mir_place,
                });
            }
            Stmt::Assign { target, op, value } => {
                let Some(mut place) = self.lower_place(target, true, out)? else {
                    return self.err("the target of an assignment is a local, a field or an item");
                };
                if op.is_some() {
                    // Bind non-trivial dynamic indices once so compound read-modify-write
                    // never evaluates an index expression twice.
                    for proj in &mut place.projections {
                        if let MirProj::Index { at, .. } = proj
                            && !matches!(
                                at.kind,
                                MirExprKind::LitInt { .. } | MirExprKind::Local(_)
                            )
                        {
                            let idx_tmp = self.alloc_temp(at.ty.clone(), false);
                            let idx_val = std::mem::replace(
                                at,
                                MirExpr {
                                    ty: MirTy::Int(IntWidth::W64),
                                    kind: MirExprKind::Local(idx_tmp),
                                },
                            );
                            out.push(MirStmt::Let {
                                id: idx_tmp,
                                value: idx_val,
                            });
                        }
                    }
                }
                match op {
                    None => {
                        let rhs = self.lower_expr(value, Some(&place.ty), out)?;
                        let rhs = self.coerce(rhs, &place.ty)?;
                        out.push(MirStmt::Assign {
                            target: place,
                            op: None,
                            width: None,
                            value: rhs,
                        });
                    }
                    Some(bop) => {
                        let Some(arith) = to_arith_op(*bop) else {
                            return self.err("a short-circuit operator in a compound assignment");
                        };
                        let Some(target_w) = place.ty.width() else {
                            return self.err(format!("arithmetic on {}", place.ty.describe()));
                        };
                        let rhs = if matches!(arith, MirArithOp::Shl | MirArithOp::Shr) {
                            let r = self.lower_expr(value, None, out)?;
                            if !r.ty.is_int() {
                                return self.err(format!("a shift by {}", r.ty.describe()));
                            }
                            let r = concrete_expr(r);
                            self.coerce(r, &MirTy::Int(IntWidth::W64))?
                        } else {
                            let r = self.lower_expr(value, Some(&place.ty), out)?;
                            self.coerce(r, &place.ty)?
                        };
                        out.push(MirStmt::Assign {
                            target: place,
                            op: Some(arith),
                            width: Some(target_w),
                            value: rhs,
                        });
                    }
                }
            }
            Stmt::If {
                cond,
                then,
                otherwise,
            } => {
                let cond = self.lower_expr(cond, Some(&MirTy::Bool), out)?;
                let cond = self.coerce(cond, &MirTy::Bool)?;
                let then = self.lower_nested(".then", then)?;
                let otherwise = self.lower_nested(".else", otherwise)?;
                out.push(MirStmt::If {
                    cond,
                    then,
                    otherwise,
                });
            }
            Stmt::IfSome {
                value,
                bind,
                borrow,
                then,
                otherwise,
            } => {
                let (val_expr, borrow_place, inner) = if *borrow {
                    let place = self
                        .lower_place(value, false, out)?
                        .filter(place_is_state)
                        .ok_or_else(|| {
                            MirError::new(self.path.clone(), "a borrow binds a field of self")
                        })?;
                    let inner = self.option_inner(&place.ty)?;
                    let val = self.lower_expr(value, None, out)?;
                    (val, Some(place), inner)
                } else {
                    let val = self.lower_expr(value, None, out)?;
                    let inner = self.option_inner(&val.ty)?;
                    (val, None, inner)
                };
                self.push_scope();
                let bind_id = self.declare(bind, inner, false, *borrow);
                let then = self.lower_nested(".then", then);
                self.pop_scope();
                let then = then?;
                let otherwise = self.lower_nested(".else", otherwise)?;
                out.push(MirStmt::IfSome {
                    value: val_expr,
                    borrow_place,
                    bind: bind_id,
                    then,
                    otherwise,
                });
            }
            Stmt::LetSome {
                bind,
                value,
                borrow,
                otherwise,
            } => {
                let (val_expr, borrow_place, inner) = if *borrow {
                    let place = self
                        .lower_place(value, false, out)?
                        .filter(place_is_state)
                        .ok_or_else(|| {
                            MirError::new(self.path.clone(), "a borrow binds a field of self")
                        })?;
                    let inner = self.option_inner(&place.ty)?;
                    let val = self.lower_expr(value, None, out)?;
                    (val, Some(place), inner)
                } else {
                    let val = self.lower_expr(value, None, out)?;
                    let inner = self.option_inner(&val.ty)?;
                    (val, None, inner)
                };
                let otherwise = self.lower_nested(".else", otherwise)?;
                let bind_id = self.declare(bind, inner, false, *borrow);
                out.push(MirStmt::LetSome {
                    value: val_expr,
                    borrow_place,
                    bind: bind_id,
                    otherwise,
                });
            }
            Stmt::Match { value, arms } => {
                let val = concrete_expr(self.lower_expr(value, None, out)?);
                let mut mir_arms = Vec::with_capacity(arms.len());
                for (index, arm) in arms.iter().enumerate() {
                    if matches!(arm.pattern, Pattern::Default)
                        && self.arms_exhaustive(&val.ty, &arms[..index])
                    {
                        continue;
                    }
                    self.push_scope();
                    let pat = match &arm.pattern {
                        Pattern::Variant { name, binds } => {
                            let (tag, external, fields) = self.variant_of(&val.ty, name)?;
                            let bound = self.bind_variant_fields(&fields, binds, name)?;
                            MirPattern::Variant {
                                tag,
                                variant_name: name.clone(),
                                external,
                                binds: bound,
                            }
                        }
                        Pattern::Values { values } => {
                            let mut pvals = Vec::with_capacity(values.len());
                            for v in values {
                                pvals.push(self.lower_pattern_value(v, &val.ty)?);
                            }
                            MirPattern::Values(pvals)
                        }
                        Pattern::Default => MirPattern::Default,
                    };
                    let arm_body = self.lower_nested(&format!(".arms[{index}].body"), &arm.body);
                    self.pop_scope();
                    mir_arms.push(MirArm {
                        pattern: pat,
                        body: arm_body?,
                    });
                }
                let exhaustive = self.arms_exhaustive(&val.ty, arms);
                out.push(MirStmt::Match {
                    value: val,
                    exhaustive,
                    arms: mir_arms,
                });
            }
            Stmt::Block { label, body } => {
                self.controls.push(ControlEntry {
                    label: label.clone(),
                    is_loop: false,
                });
                let res = self.lower_nested(".body", body);
                self.controls.pop();
                out.push(MirStmt::Block {
                    label: label.clone(),
                    body: res?,
                });
            }
            Stmt::Loop { label, body } => {
                // Backward compatibility: recognize the legacy synthetic single-iteration
                // switch-exit loop (`loop 'l { ...; break; }`) and canonicalize it to `Block`.
                let is_legacy_block = label.is_some()
                    && matches!(body.last(), Some(Stmt::Break { label: None }))
                    && !legacy_loop_jump(&body[..body.len() - 1], label.as_deref(), 0);
                if is_legacy_block {
                    self.controls.push(ControlEntry {
                        label: label.clone(),
                        is_loop: false,
                    });
                    let res = self.lower_nested(".body", &body[..body.len() - 1]);
                    self.controls.pop();
                    out.push(MirStmt::Block {
                        label: label.clone(),
                        body: res?,
                    });
                } else {
                    self.controls.push(ControlEntry {
                        label: label.clone(),
                        is_loop: true,
                    });
                    let res = self.lower_nested(".body", body);
                    self.controls.pop();
                    out.push(MirStmt::Loop {
                        label: label.clone(),
                        body: res?,
                    });
                }
            }
            Stmt::While { label, cond, body } => {
                if expr_awaits(cond) {
                    // ANF: keep `await` inside the loop so it executes on every iteration.
                    self.controls.push(ControlEntry {
                        label: label.clone(),
                        is_loop: true,
                    });
                    let mut loop_body = Vec::new();
                    let cond_res = self.lower_expr(cond, Some(&MirTy::Bool), &mut loop_body);
                    let body_res = cond_res.and_then(|c| {
                        let c = self.coerce(c, &MirTy::Bool)?;
                        loop_body.push(MirStmt::If {
                            cond: MirExpr {
                                ty: MirTy::Bool,
                                kind: MirExprKind::UnaryNot(Box::new(c)),
                            },
                            then: vec![MirStmt::Break { label: None }],
                            otherwise: Vec::new(),
                        });
                        let inner = self.lower_nested(".body", body)?;
                        loop_body.extend(inner);
                        Ok(loop_body)
                    });
                    self.controls.pop();
                    out.push(MirStmt::Loop {
                        label: label.clone(),
                        body: body_res?,
                    });
                } else {
                    let mut cond_stmts = Vec::new();
                    let c = self.lower_expr(cond, Some(&MirTy::Bool), &mut cond_stmts)?;
                    debug_assert!(cond_stmts.is_empty());
                    let c = self.coerce(c, &MirTy::Bool)?;
                    self.controls.push(ControlEntry {
                        label: label.clone(),
                        is_loop: true,
                    });
                    let res = self.lower_nested(".body", body);
                    self.controls.pop();
                    out.push(MirStmt::While {
                        label: label.clone(),
                        cond: c,
                        body: res?,
                    });
                }
            }
            Stmt::For {
                label,
                var,
                from,
                to,
                inclusive,
                body,
            } => {
                let f_nat = self.natural_type(from)?;
                let t_nat = self.natural_type(to)?;
                let Some(operands) = common_int(&f_nat, &t_nat) else {
                    return self.err(format!(
                        "a range from {} to {}",
                        a(&f_nat.describe()),
                        a(&t_nat.describe())
                    ));
                };
                let width_ty = concrete_int_ty(operands);
                let width = width_ty.width().unwrap_or(IntWidth::W64);
                let from_expr = self.lower_expr(from, Some(&width_ty), out)?;
                let from_expr = self.coerce(from_expr, &width_ty)?;
                let to_expr = self.lower_expr(to, Some(&width_ty), out)?;
                let to_expr = self.coerce(to_expr, &width_ty)?;
                self.push_scope();
                let var_id = self.declare(var, width_ty, false, false);
                self.controls.push(ControlEntry {
                    label: label.clone(),
                    is_loop: true,
                });
                let body_res = self.lower_nested(".body", body);
                self.controls.pop();
                self.pop_scope();
                out.push(MirStmt::ForRange {
                    label: label.clone(),
                    var: var_id,
                    width,
                    from: from_expr,
                    to: to_expr,
                    inclusive: *inclusive,
                    body: body_res?,
                });
            }
            Stmt::ForEach {
                label,
                var,
                array,
                body,
            } => {
                let context = if matches!(array, Expr::Array { .. }) {
                    match self.natural_type(array)? {
                        MirTy::Array(item, bound) => {
                            Some(MirTy::FixedArray(Box::new(concrete_inferred(*item)), bound))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                let arr_expr = self.lower_expr(array, context.as_ref(), out)?;
                let item_ty = match &arr_expr.ty {
                    MirTy::Array(item, _)
                    | MirTy::FixedArray(item, _)
                    | MirTy::FixedBuf(item, _) => (**item).clone(),
                    other => return self.err(format!("for-each over {}", other.describe())),
                };
                self.push_scope();
                let var_id = self.declare(var, item_ty.clone(), false, false);
                self.controls.push(ControlEntry {
                    label: label.clone(),
                    is_loop: true,
                });
                let body_res = self.lower_nested(".body", body);
                self.controls.pop();
                self.pop_scope();
                out.push(MirStmt::ForEach {
                    label: label.clone(),
                    var: var_id,
                    item_ty,
                    array: arr_expr,
                    body: body_res?,
                });
            }
            Stmt::Break { label } => {
                let ok = match label {
                    None => self.controls.iter().any(|c| c.is_loop),
                    Some(l) => self.controls.iter().any(|c| c.label.as_ref() == Some(l)),
                };
                if !ok {
                    return self.err("break outside a loop");
                }
                out.push(MirStmt::Break {
                    label: label.clone(),
                });
            }
            Stmt::Continue { label } => {
                let ok = match label {
                    None => self.controls.iter().any(|c| c.is_loop),
                    Some(l) => self
                        .controls
                        .iter()
                        .any(|c| c.is_loop && c.label.as_ref() == Some(l)),
                };
                if !ok {
                    return self.err("continue outside a loop");
                }
                out.push(MirStmt::Continue {
                    label: label.clone(),
                });
            }
            Stmt::Return { value } => {
                let ret = self.ret.clone();
                let val = match value {
                    Some(v) => {
                        let lowered = self.lower_expr(v, Some(&ret), out)?;
                        Some(self.coerce(lowered, &ret)?)
                    }
                    None => None,
                };
                out.push(MirStmt::Return { value: val });
            }
            Stmt::Expr { expr } => {
                if let Expr::Await { op } = expr {
                    let (mir_op, _) = self.lower_op(op, out)?;
                    out.push(MirStmt::Await {
                        dst: None,
                        op: mir_op,
                    });
                    return Ok(());
                }
                if let Expr::Intrinsic { name, args } = expr
                    && let Some(()) = self.try_lower_mutating_intrinsic(name, args, out)?
                {
                    return Ok(());
                }
                let lowered = self.lower_expr(expr, None, out)?;
                out.push(MirStmt::Expr { expr: lowered });
            }
        }
        Ok(())
    }

    fn try_lower_mutating_intrinsic(
        &mut self,
        name: &str,
        args: &[Expr],
        out: &mut Vec<MirStmt>,
    ) -> Result<Option<()>, MirError> {
        match name {
            "batch-push" => {
                let batch_expr = args.first().ok_or_else(|| {
                    MirError::new(self.path.clone(), "batch-push needs argument 0")
                })?;
                let place = self.lower_place(batch_expr, false, out)?.ok_or_else(|| {
                    MirError::new(self.path.clone(), "a batch is a field of the decoder")
                })?;
                let MirTy::Batch(item_ty, _) = &place.ty else {
                    return self.err(format!("batch-push on {}", place.ty.describe()));
                };
                let item_ty = (**item_ty).clone();
                let item_arg = args.get(1).ok_or_else(|| {
                    MirError::new(self.path.clone(), "batch-push needs argument 1")
                })?;
                let at_arg = args.get(2).ok_or_else(|| {
                    MirError::new(self.path.clone(), "batch-push needs argument 2")
                })?;
                let mut item = self.lower_expr(item_arg, Some(&item_ty), out)?;
                item = self.coerce(item, &item_ty)?;
                if expr_awaits(at_arg) {
                    item = self.materialize(item, out);
                }
                let at = self.lower_expr(at_arg, Some(&MirTy::Provenance), out)?;
                let at = self.coerce(at, &MirTy::Provenance)?;
                out.push(MirStmt::BatchPush {
                    target: place,
                    item,
                    at,
                });
                Ok(Some(()))
            }
            "batch-clear" => {
                let batch_expr = args.first().ok_or_else(|| {
                    MirError::new(self.path.clone(), "batch-clear needs argument 0")
                })?;
                let place = self.lower_place(batch_expr, false, out)?.ok_or_else(|| {
                    MirError::new(self.path.clone(), "a batch is a field of the decoder")
                })?;
                if !matches!(place.ty, MirTy::Batch(..)) {
                    return self.err(format!("batch-clear on {}", place.ty.describe()));
                }
                out.push(MirStmt::BatchClear { target: place });
                Ok(Some(()))
            }
            "buf-set" => {
                let buf_expr = args
                    .first()
                    .ok_or_else(|| MirError::new(self.path.clone(), "buf-set needs argument 0"))?;
                let place = self.lower_place(buf_expr, false, out)?.ok_or_else(|| {
                    MirError::new(self.path.clone(), "buf-set requires a buffer place")
                })?;
                let MirTy::FixedBuf(item_ty, _) = &place.ty else {
                    return self.err(format!("buf-set on {}", place.ty.describe()));
                };
                let item_ty = (**item_ty).clone();
                let idx_arg = args
                    .get(1)
                    .ok_or_else(|| MirError::new(self.path.clone(), "buf-set needs argument 1"))?;
                let val_arg = args
                    .get(2)
                    .ok_or_else(|| MirError::new(self.path.clone(), "buf-set needs argument 2"))?;
                let mut at = self.lower_expr(idx_arg, Some(&MirTy::Int(IntWidth::W64)), out)?;
                at = self.coerce(at, &MirTy::Int(IntWidth::W64))?;
                if expr_awaits(val_arg) {
                    at = self.materialize(at, out);
                }
                let val = self.lower_expr(val_arg, Some(&item_ty), out)?;
                let val = self.coerce(val, &item_ty)?;
                out.push(MirStmt::BufSet {
                    target: place,
                    at,
                    value: val,
                });
                Ok(Some(()))
            }
            "buf-fill" => {
                let buf_expr = args
                    .first()
                    .ok_or_else(|| MirError::new(self.path.clone(), "buf-fill needs argument 0"))?;
                let place = self.lower_place(buf_expr, false, out)?.ok_or_else(|| {
                    MirError::new(self.path.clone(), "buf-fill requires a buffer place")
                })?;
                let MirTy::FixedBuf(item_ty, _) = &place.ty else {
                    return self.err(format!("buf-fill on {}", place.ty.describe()));
                };
                let item_ty = (**item_ty).clone();
                let val_arg = args
                    .get(1)
                    .ok_or_else(|| MirError::new(self.path.clone(), "buf-fill needs argument 1"))?;
                let val = self.lower_expr(val_arg, Some(&item_ty), out)?;
                let val = self.coerce(val, &item_ty)?;
                out.push(MirStmt::BufFill {
                    target: place,
                    value: val,
                });
                Ok(Some(()))
            }
            _ => Ok(None),
        }
    }

    // Places

    fn lower_place(
        &mut self,
        expr: &Expr,
        allow_dynamic_index: bool,
        out: &mut Vec<MirStmt>,
    ) -> Result<Option<MirPlace>, MirError> {
        match expr {
            Expr::Local { name } => {
                let Some(id) = self.lookup(name) else {
                    return Ok(None);
                };
                let ty = self.local_info(id).ty.clone();
                Ok(Some(MirPlace {
                    base: MirPlaceBase::Local(id),
                    projections: Vec::new(),
                    ty,
                }))
            }
            Expr::SelfField { field } => {
                if !self.in_method {
                    return self.err("self is only in scope in a method");
                }
                if field == "config" || field == "rate" {
                    return Ok(None);
                }
                let Some(&id) = self.env.state_by_name.get(field) else {
                    return self.err(format!("the state has no field {field}"));
                };
                if (id.0 as usize) >= self.visible_state_limit {
                    return self.err(format!("field {field} is not initialized yet"));
                }
                let ty = self.env.state[id.0 as usize].1.clone();
                Ok(Some(MirPlace {
                    base: MirPlaceBase::State(id),
                    projections: Vec::new(),
                    ty,
                }))
            }
            Expr::Field { of, name } => {
                let Some(mut place) = self.lower_place(of, allow_dynamic_index, out)? else {
                    return Ok(None);
                };
                let (index, fty) = self.field_of(&place.ty, name)?;
                place.projections.push(MirProj::Field {
                    index,
                    name: name.clone(),
                    ty: fty.clone(),
                });
                place.ty = fty;
                Ok(Some(place))
            }
            Expr::Index { of, at } => {
                let Some(mut place) = self.lower_place(of, allow_dynamic_index, out)? else {
                    return Ok(None);
                };
                let item_ty = match &place.ty {
                    MirTy::Array(item, _)
                    | MirTy::FixedArray(item, _)
                    | MirTy::FixedBuf(item, _) => (**item).clone(),
                    other => return self.err(format!("index into {}", other.describe())),
                };
                let is_const = matches!(
                    &**at,
                    Expr::Lit {
                        value: Literal::Int(_)
                    }
                );
                if !is_const && !allow_dynamic_index {
                    return Ok(None);
                }
                let at_expr = self.lower_expr(at, Some(&MirTy::Int(IntWidth::W64)), out)?;
                let at_expr = self.coerce(at_expr, &MirTy::Int(IntWidth::W64))?;
                place.projections.push(MirProj::Index {
                    at: at_expr,
                    item_ty: item_ty.clone(),
                });
                place.ty = item_ty;
                Ok(Some(place))
            }
            _ => Ok(None),
        }
    }

    // Natural type synthesis (read-only, memoized O(N), zero codegen)

    fn natural_type(&mut self, expr: &Expr) -> Result<MirTy, MirError> {
        let key = std::ptr::from_ref(expr) as usize;
        if let Some(cached) = self.natural_cache.get(&key) {
            return Ok(cached.clone());
        }
        let ty = self.compute_natural_type(expr)?;
        self.natural_cache.insert(key, ty.clone());
        Ok(ty)
    }

    fn compute_natural_type(&mut self, expr: &Expr) -> Result<MirTy, MirError> {
        match expr {
            Expr::Lit {
                value: Literal::Int(_),
            } => Ok(MirTy::IntLit),
            Expr::Lit {
                value: Literal::Negative(_),
            } => Ok(MirTy::NegLit),
            Expr::U64 { value } => {
                if parse_hex_u64(value).is_none() {
                    return self.err(format!("{value:?} is not a hexadecimal u64 literal"));
                }
                Ok(MirTy::Int(IntWidth::W64))
            }
            Expr::Lit {
                value: Literal::Bool(_),
            } => Ok(MirTy::Bool),
            Expr::Lit {
                value: Literal::Text(_),
            }
            | Expr::Text { .. }
            | Expr::Format { .. } => Ok(MirTy::Text),
            Expr::None => Ok(MirTy::Option(Box::new(MirTy::Unit))),
            Expr::Local { name } => {
                if let Some(ty) = self
                    .synth_scopes
                    .iter()
                    .rev()
                    .find_map(|s| s.get(name).cloned())
                {
                    return Ok(ty);
                }
                if let Some(id) = self.lookup(name) {
                    return Ok(self.local_info(id).ty.clone());
                }
                if let Some(&idx) = self.env.const_by_name.get(name) {
                    return Ok(self.env.consts[idx].ty.clone());
                }
                self.err(format!("{name} is not in scope"))
            }
            Expr::SelfField { field } => {
                if !self.in_method {
                    return self.err("self is only in scope in a method");
                }
                match field.as_str() {
                    "rate" => Ok(MirTy::Int(IntWidth::W64)),
                    "config" => Ok(MirTy::Named(self.env.config_ty.clone().unwrap_or_default())),
                    other => {
                        let Some(&id) = self.env.state_by_name.get(other) else {
                            return self.err(format!("the state has no field {other}"));
                        };
                        Ok(self.env.state[id.0 as usize].1.clone())
                    }
                }
            }
            Expr::Field { of, name } => {
                let of_ty = self.natural_type(of)?;
                self.field_of(&of_ty, name).map(|(_, ty)| ty)
            }
            Expr::Index { of, .. } => match self.natural_type(of)? {
                MirTy::Array(item, _) | MirTy::FixedArray(item, _) | MirTy::FixedBuf(item, _) => {
                    Ok(*item)
                }
                other => self.err(format!("index into {}", other.describe())),
            },
            Expr::Tag { .. } => self.err("a tag is read through a match"),
            Expr::Unary { op, value } => match op {
                UnaryOp::Not => Ok(MirTy::Bool),
                UnaryOp::BitNot => {
                    let vty = self.natural_type(value)?;
                    if !vty.is_int() {
                        return self.err(format!("bitwise not of {}", vty.describe()));
                    }
                    Ok(vty)
                }
                UnaryOp::Neg => match self.natural_type(value)? {
                    MirTy::IntLit => Ok(MirTy::NegLit),
                    ty if ty.is_int() => Ok(ty),
                    other => self.err(format!("the negative of {}", a(&other.describe()))),
                },
            },
            Expr::Binary { op, left, right } => match op {
                BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge => Ok(MirTy::Bool),
                BinaryOp::Shl | BinaryOp::Shr => {
                    let lty = self.natural_type(left)?;
                    if !lty.is_int() {
                        return self.err(format!("arithmetic on {}", lty.describe()));
                    }
                    Ok(lty)
                }
                _ => {
                    let lty = self.natural_type(left)?;
                    let rty = self.natural_type(right)?;
                    common_int(&lty, &rty)
                        .ok_or_else(|| MirError::new(self.path.clone(), no_common_type(&lty, &rty)))
                }
            },
            Expr::Cast { value, to } => {
                let to_ty = MirTy::from_ir(to);
                let nat = self.natural_type(value)?;
                if to_ty.width().is_none() || !nat.is_int() {
                    return self.err("a cast requires integer types");
                }
                Ok(to_ty)
            }
            Expr::Record { ty, .. } | Expr::Variant { ty, .. } | Expr::Enum { ty, .. } => {
                Ok(MirTy::Named(ty.clone()))
            }
            Expr::Array { items } => {
                let mut item_tys = Vec::with_capacity(items.len());
                for item in items {
                    item_tys.push(self.natural_type(item)?);
                }
                let joined = item_tys
                    .into_iter()
                    .reduce(|a, b| join_types(&a, &b))
                    .unwrap_or(MirTy::Int(IntWidth::W64));
                let bound = u32::try_from(items.len()).unwrap_or(u32::MAX);
                Ok(MirTy::Array(Box::new(joined), bound))
            }
            Expr::Call { name, .. } => self
                .env
                .functions
                .get(name)
                .map(|s| s.ret.clone())
                .ok_or_else(|| {
                    MirError::new(self.path.clone(), format!("{name} is not a function"))
                }),
            Expr::Method { name, .. } => self
                .env
                .methods
                .get(name)
                .map(|s| s.ret.clone())
                .ok_or_else(|| MirError::new(self.path.clone(), format!("{name} is not a method"))),
            Expr::Intrinsic { name, args } => match name.as_str() {
                "min" | "max" | "saturating-sub" => {
                    let a = args.first().ok_or_else(|| {
                        MirError::new(self.path.clone(), format!("{name} needs argument 0"))
                    })?;
                    let b = args.get(1).ok_or_else(|| {
                        MirError::new(self.path.clone(), format!("{name} needs argument 1"))
                    })?;
                    let aty = self.natural_type(a)?;
                    let bty = self.natural_type(b)?;
                    common_int(&aty, &bty)
                        .ok_or_else(|| MirError::new(self.path.clone(), no_common_type(&aty, &bty)))
                }
                "count-ones" | "from-bool" | "max-channels" => Ok(MirTy::Int(IntWidth::W8)),
                "mul-div" | "mul-div-ceil" | "position" | "tx-id" => Ok(MirTy::Int(IntWidth::W64)),
                "at" | "one" | "over" | "join" | "consumed" => Ok(MirTy::Provenance),
                "mask" | "mask-with" => Ok(MirTy::Mask),
                "mask-has" | "levels-high" | "batch-is-empty" | "batch-is-full" | "tx-partial" => {
                    Ok(MirTy::Bool)
                }
                "seek" | "batch-clear" | "batch-push" | "buf-set" | "buf-fill" => Ok(MirTy::Unit),
                "batch-length" | "batch-capacity" | "buf-length" => Ok(MirTy::Int(IntWidth::W32)),
                "batch-at" => Ok(MirTy::Option(Box::new(MirTy::Provenance))),
                "batch-take" => {
                    let b = args.first().ok_or_else(|| {
                        MirError::new(self.path.clone(), "batch-take needs argument 0")
                    })?;
                    match self.natural_type(b)? {
                        MirTy::Batch(item, _) => Ok(MirTy::Taken(item)),
                        other => self.err(format!("batch-take on {}", other.describe())),
                    }
                }
                "buf-get" => {
                    let b = args.first().ok_or_else(|| {
                        MirError::new(self.path.clone(), "buf-get needs argument 0")
                    })?;
                    match self.natural_type(b)? {
                        MirTy::FixedBuf(item, _) => Ok(*item),
                        other => self.err(format!("buf-get on {}", other.describe())),
                    }
                }
                "batch" | "fixed-buf" => Ok(MirTy::Unit),
                "unwrap-or" => {
                    let a = args.first().ok_or_else(|| {
                        MirError::new(self.path.clone(), "unwrap-or needs argument 0")
                    })?;
                    let aty = self.natural_type(a)?;
                    self.option_inner(&aty)
                }
                other => self.err(format!("{other} is not an intrinsic")),
            },
            Expr::Ternary {
                then, otherwise, ..
            } => {
                let t = self.natural_type(then)?;
                let e = self.natural_type(otherwise)?;
                Ok(join_types(&t, &e))
            }
            Expr::IfSome {
                value,
                bind,
                some,
                none,
            } => {
                let vty = self.natural_type(value)?;
                let inner = self.option_inner(&vty)?;
                self.synth_scopes
                    .push(HashMap::from([(bind.clone(), inner)]));
                let sty = self.natural_type(some);
                self.synth_scopes.pop();
                let sty = sty?;
                let nty = self.natural_type(none)?;
                Ok(join_types(&sty, &nty))
            }
            Expr::IfVariant {
                value,
                variant,
                binds,
                then,
                otherwise,
            } => {
                let vty = self.natural_type(value)?;
                let (_, _, fields) = self.variant_of(&vty, variant)?;
                let mut frame = HashMap::with_capacity(binds.len());
                for (field, local_name) in binds {
                    let Some(fdef) = fields.iter().find(|f| &f.name == field) else {
                        return self.err(format!("{variant} has no field {field}"));
                    };
                    frame.insert(local_name.clone(), fdef.ty.clone());
                }
                self.synth_scopes.push(frame);
                let tty = self.natural_type(then);
                self.synth_scopes.pop();
                let tty = tty?;
                let oty = self.natural_type(otherwise)?;
                Ok(join_types(&tty, &oty))
            }
            Expr::Required { value } => {
                let vty = self.natural_type(value)?;
                self.option_inner(&vty)
            }
            Expr::Await { op } => match op {
                Op::NextChange { .. } => Ok(MirTy::Edge),
                Op::NextChangeBefore { .. } => Ok(MirTy::Timed),
                Op::Sample => Ok(MirTy::Levels),
                Op::Next => {
                    let lower = self.env.lower_event.clone().ok_or_else(|| {
                        MirError::new(self.path.clone(), "next needs a lower stream")
                    })?;
                    Ok(MirTy::Received(lower))
                }
                Op::Item => Ok(self.item_type()?),
                Op::ItemOrEnd => Ok(MirTy::Option(Box::new(self.item_type()?))),
                Op::Drain | Op::Emit { .. } => Ok(MirTy::Unit),
                Op::Method { name, .. } => self
                    .env
                    .methods
                    .get(name)
                    .map(|s| s.ret.clone())
                    .ok_or_else(|| {
                        MirError::new(self.path.clone(), format!("{name} is not a method"))
                    }),
            },
        }
    }

    // Top-down expression lowering with contextual width propagation and ANF linearization

    fn materialize(&mut self, expr: MirExpr, stmts: &mut Vec<MirStmt>) -> MirExpr {
        if matches!(
            expr.kind,
            MirExprKind::LitBool(_)
                | MirExprKind::LitInt { .. }
                | MirExprKind::LitText(_)
                | MirExprKind::Const { .. }
                | MirExprKind::None
        ) {
            return expr;
        }
        let ty = expr.ty.clone();
        let tmp = self.alloc_temp(ty.clone(), false);
        stmts.push(MirStmt::Let {
            id: tmp,
            value: expr,
        });
        MirExpr {
            ty,
            kind: MirExprKind::Local(tmp),
        }
    }

    fn lower_expr(
        &mut self,
        expr: &Expr,
        expected: Option<&MirTy>,
        stmts: &mut Vec<MirStmt>,
    ) -> Result<MirExpr, MirError> {
        match expr {
            Expr::Lit {
                value: value @ (Literal::Int(_) | Literal::Negative(_)),
            } => {
                let number = value.number().unwrap_or_default();
                if let Some(MirTy::Int(w)) = expected {
                    return self.literal(number, *w);
                }
                let (ty, width) = if number < 0 {
                    (MirTy::NegLit, IntWidth::I64)
                } else {
                    (MirTy::IntLit, IntWidth::W64)
                };
                Ok(MirExpr {
                    ty,
                    ..self.literal(number, width)?
                })
            }
            Expr::U64 { value } => {
                let n = parse_hex_u64(value).ok_or_else(|| {
                    MirError::new(
                        self.path.clone(),
                        format!("{value:?} is not a hexadecimal u64 literal"),
                    )
                })?;
                Ok(MirExpr {
                    ty: MirTy::Int(IntWidth::W64),
                    kind: MirExprKind::LitInt {
                        value: n,
                        width: IntWidth::W64,
                    },
                })
            }
            Expr::Lit {
                value: Literal::Bool(b),
            } => Ok(MirExpr {
                ty: MirTy::Bool,
                kind: MirExprKind::LitBool(*b),
            }),
            Expr::Lit {
                value: Literal::Text(s),
            }
            | Expr::Text { value: s } => Ok(MirExpr {
                ty: MirTy::Text,
                kind: MirExprKind::LitText(s.clone()),
            }),
            Expr::Format { parts } => {
                let mut mir_parts = Vec::with_capacity(parts.len());
                for (i, part) in parts.iter().enumerate() {
                    if let Expr::Text { value } = part {
                        mir_parts.push(MirFormatPart::Text(value.clone()));
                        continue;
                    }
                    let later_awaits = parts[i + 1..].iter().any(expr_awaits);
                    let mut val = concrete_expr(self.lower_expr(part, None, stmts)?);
                    if later_awaits {
                        val = self.materialize(val, stmts);
                    }
                    let display = match &val.ty {
                        MirTy::Named(name) => match self.env.types.enumeration(name) {
                            Some((_, def)) if def.numbers.is_some() => {
                                FormatDisplay::NumericEnum(name.clone())
                            }
                            Some(_) => FormatDisplay::TextEnum(name.clone()),
                            None => FormatDisplay::Plain,
                        },
                        _ => FormatDisplay::Plain,
                    };
                    mir_parts.push(MirFormatPart::Value { expr: val, display });
                }
                Ok(MirExpr {
                    ty: MirTy::Text,
                    kind: MirExprKind::Format { parts: mir_parts },
                })
            }
            Expr::None => {
                let ty = expected
                    .filter(|t| matches!(t, MirTy::Option(_)))
                    .cloned()
                    .unwrap_or_else(|| MirTy::Option(Box::new(MirTy::Unit)));
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::None,
                })
            }
            Expr::Local { name } => {
                if let Some(id) = self.lookup(name) {
                    return Ok(MirExpr {
                        ty: self.local_info(id).ty.clone(),
                        kind: MirExprKind::Local(id),
                    });
                }
                if let Some(&index) = self.env.const_by_name.get(name) {
                    return Ok(MirExpr {
                        ty: self.env.consts[index].ty.clone(),
                        kind: MirExprKind::Const {
                            index,
                            name: name.clone(),
                        },
                    });
                }
                self.err(format!("{name} is not in scope"))
            }
            Expr::SelfField { field } => {
                if !self.in_method {
                    return self.err("self is only in scope in a method");
                }
                match field.as_str() {
                    "rate" => Ok(MirExpr {
                        ty: MirTy::Int(IntWidth::W64),
                        kind: MirExprKind::Rate,
                    }),
                    "config" => Ok(MirExpr {
                        ty: MirTy::Named(self.env.config_ty.clone().unwrap_or_default()),
                        kind: MirExprKind::Config,
                    }),
                    other => {
                        let Some(&id) = self.env.state_by_name.get(other) else {
                            return self.err(format!("the state has no field {other}"));
                        };
                        if (id.0 as usize) >= self.visible_state_limit {
                            return self.err(format!("field {other} is not initialized yet"));
                        }
                        Ok(MirExpr {
                            ty: self.env.state[id.0 as usize].1.clone(),
                            kind: MirExprKind::State(id),
                        })
                    }
                }
            }
            Expr::Field { of, name } => {
                let of_expr = self.lower_expr(of, None, stmts)?;
                let (index, fty) = self.field_of(&of_expr.ty, name)?;
                Ok(MirExpr {
                    ty: fty,
                    kind: MirExprKind::Field {
                        of: Box::new(of_expr),
                        index,
                        name: name.clone(),
                    },
                })
            }
            Expr::Index { of, at } => {
                let mut of_expr = self.lower_expr(of, None, stmts)?;
                if expr_awaits(at) {
                    of_expr = self.materialize(of_expr, stmts);
                }
                let at_expr = self.lower_expr(at, Some(&MirTy::Int(IntWidth::W64)), stmts)?;
                let at_expr = self.coerce(at_expr, &MirTy::Int(IntWidth::W64))?;
                match &of_expr.ty {
                    MirTy::Array(item, _) | MirTy::FixedArray(item, _) => Ok(MirExpr {
                        ty: (**item).clone(),
                        kind: MirExprKind::Index {
                            of: Box::new(of_expr),
                            at: Box::new(at_expr),
                        },
                    }),
                    MirTy::FixedBuf(item, _) => Ok(MirExpr {
                        ty: (**item).clone(),
                        kind: MirExprKind::BufGet {
                            buf: Box::new(of_expr),
                            at: Box::new(at_expr),
                        },
                    }),
                    other => self.err(format!("index into {}", other.describe())),
                }
            }
            Expr::Tag { .. } => self.err("a tag is read through a match"),
            Expr::Unary { op, value } => match op {
                UnaryOp::Not => {
                    let val = self.lower_expr(value, Some(&MirTy::Bool), stmts)?;
                    let val = self.coerce(val, &MirTy::Bool)?;
                    Ok(MirExpr {
                        ty: MirTy::Bool,
                        kind: MirExprKind::UnaryNot(Box::new(val)),
                    })
                }
                UnaryOp::BitNot => {
                    let val = self.lower_expr(value, expected, stmts)?;
                    if !val.ty.is_int() {
                        return self.err(format!("bitwise not of {}", val.ty.describe()));
                    }
                    let target_ty = width_in(Some(val.ty.clone()), expected)
                        .map(concrete_int_ty)
                        .unwrap_or(MirTy::Int(IntWidth::W64));
                    let width = target_ty.width().unwrap_or(IntWidth::W64);
                    let val = self.coerce(val, &target_ty)?;
                    Ok(MirExpr {
                        ty: target_ty,
                        kind: MirExprKind::BitNot {
                            value: Box::new(val),
                            width,
                        },
                    })
                }
                UnaryOp::Neg => {
                    if let Expr::Lit {
                        value: literal @ Literal::Int(_),
                    } = &**value
                    {
                        let number = -literal.number().unwrap_or_default();
                        let width = expected.and_then(MirTy::width).unwrap_or(IntWidth::I64);
                        return self.literal(number, width);
                    }
                    let val = self.lower_expr(value, expected, stmts)?;
                    let operand = match &val.ty {
                        MirTy::IntLit => MirTy::NegLit,
                        ty if ty.is_int() => ty.clone(),
                        other => {
                            return self.err(format!("the negative of {}", a(&other.describe())));
                        }
                    };
                    let ty = width_in(Some(operand), expected)
                        .map(concrete_int_ty)
                        .unwrap_or(MirTy::Int(IntWidth::I64));
                    let width = ty.width().unwrap_or(IntWidth::I64);
                    if !width.signed() {
                        return self.err(format!(
                            "the negative of {}; cast it to a signed type",
                            a(width.name())
                        ));
                    }
                    let val = self.coerce(val, &ty)?;
                    Ok(MirExpr {
                        ty,
                        kind: MirExprKind::Arith {
                            op: MirArithOp::Sub,
                            width,
                            left: Box::new(self.literal(0, width)?),
                            right: Box::new(val),
                        },
                    })
                }
            },
            Expr::Binary { op, left, right } => {
                self.lower_binary(*op, left, right, expected, stmts)
            }
            Expr::Cast { value, to } => {
                let to_ty = MirTy::from_ir(to);
                let Some(to_w) = to_ty.width() else {
                    return self.err(format!("a cast to {}", to_ty.describe()));
                };
                if let Expr::Lit { value } = &**value
                    && let Some(number) = value.number()
                {
                    // A cast keeps the low bits of a literal too wide for the type.
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let value = to_w.wrap(number as u64);
                    return Ok(MirExpr {
                        ty: to_ty,
                        kind: MirExprKind::LitInt { value, width: to_w },
                    });
                }
                let nat = self.natural_type(value)?;
                if !nat.is_int() {
                    return self.err(format!("a cast of {}", nat.describe()));
                }
                let inner_ctx = width_in(Some(nat), Some(&to_ty));
                let val = concrete_expr(self.lower_expr(value, inner_ctx.as_ref(), stmts)?);
                let Some(from_w) = val.ty.width() else {
                    return self.err(format!("a cast of {}", val.ty.describe()));
                };
                if from_w == to_w {
                    return Ok(val);
                }
                Ok(MirExpr {
                    ty: to_ty,
                    kind: MirExprKind::IntTrunc {
                        value: Box::new(val),
                        from: from_w,
                        to: to_w,
                    },
                })
            }
            Expr::Record { ty, fields } => {
                let Some((type_idx, def)) = self.env.types.record(ty) else {
                    return self.err(format!("{ty} is not a record"));
                };
                let defs = def.fields.clone();
                let ordered_exprs: Vec<(&FieldDef, &Expr)> = defs
                    .iter()
                    .map(|f| {
                        fields.get(&f.name).map(|e| (f, e)).ok_or_else(|| {
                            MirError::new(self.path.clone(), format!("{ty} needs {}", f.name))
                        })
                    })
                    .collect::<Result<_, _>>()?;
                let mut lowered_fields = Vec::with_capacity(defs.len());
                for (i, (fdef, fexpr)) in ordered_exprs.iter().enumerate() {
                    let later_awaits = ordered_exprs[i + 1..].iter().any(|(_, e)| expr_awaits(e));
                    let mut val = self.lower_expr(fexpr, Some(&fdef.ty), stmts)?;
                    val = self.coerce(val, &fdef.ty)?;
                    if later_awaits {
                        val = self.materialize(val, stmts);
                    }
                    lowered_fields.push((fdef.name.clone(), val));
                }
                Ok(MirExpr {
                    ty: MirTy::Named(ty.clone()),
                    kind: MirExprKind::Record {
                        name: ty.clone(),
                        type_idx,
                        fields: lowered_fields,
                    },
                })
            }
            Expr::Variant { ty, kind, fields } => {
                let Some((union_idx, udef)) = self.env.types.union(ty) else {
                    return self.err(format!("{ty} has no variant {kind}"));
                };
                let external = udef.external;
                let Some((tag, vdef)) = self.env.types.variant(ty, kind) else {
                    return self.err(format!("{ty} has no variant {kind}"));
                };
                let defs = vdef.fields.clone();
                if defs.is_empty() && !fields.is_empty() {
                    return self.err(format!("{ty}::{kind} takes no fields"));
                }
                if external && !defs.is_empty() && fields.len() != 1 {
                    return self.err(format!("{ty}::{kind} needs exactly its value payload"));
                }
                let ordered_exprs: Vec<(&FieldDef, &Expr)> = defs
                    .iter()
                    .map(|f| {
                        fields.get(&f.name).map(|e| (f, e)).ok_or_else(|| {
                            MirError::new(
                                self.path.clone(),
                                format!("{ty}::{kind} needs {}", f.name),
                            )
                        })
                    })
                    .collect::<Result<_, _>>()?;
                let mut lowered_fields = Vec::with_capacity(defs.len());
                for (i, (fdef, fexpr)) in ordered_exprs.iter().enumerate() {
                    let later_awaits = ordered_exprs[i + 1..].iter().any(|(_, e)| expr_awaits(e));
                    let mut val = self.lower_expr(fexpr, Some(&fdef.ty), stmts)?;
                    val = self.coerce(val, &fdef.ty)?;
                    if later_awaits {
                        val = self.materialize(val, stmts);
                    }
                    lowered_fields.push((fdef.name.clone(), val));
                }
                Ok(MirExpr {
                    ty: MirTy::Named(ty.clone()),
                    kind: MirExprKind::Variant {
                        union_name: ty.clone(),
                        union_idx,
                        tag,
                        variant_name: kind.clone(),
                        external,
                        fields: lowered_fields,
                    },
                })
            }
            Expr::Enum { ty, value } => {
                let Some((enum_idx, _)) = self.env.types.enumeration(ty) else {
                    return self.err(format!("{ty} has no variant {value}"));
                };
                let Some(tag) = self.env.types.enum_variant(ty, value) else {
                    return self.err(format!("{ty} has no variant {value}"));
                };
                Ok(MirExpr {
                    ty: MirTy::Named(ty.clone()),
                    kind: MirExprKind::Enum {
                        enum_name: ty.clone(),
                        enum_idx,
                        tag,
                        variant_name: value.clone(),
                    },
                })
            }
            Expr::Array { items } => {
                let context = match expected {
                    Some(MirTy::Option(inner)) => Some(inner.as_ref()),
                    other => other,
                };
                if let Some(MirTy::FixedArray(_, len)) = context
                    && items.len() != *len as usize
                {
                    return self.err(format!(
                        "an array of {} items does not have the required length {len}",
                        items.len()
                    ));
                }
                let want_item = match context {
                    Some(MirTy::Array(item, _) | MirTy::FixedArray(item, _)) => {
                        Some((**item).clone())
                    }
                    _ => None,
                };
                let mut vals = Vec::with_capacity(items.len());
                for (i, item) in items.iter().enumerate() {
                    let later_awaits = items[i + 1..].iter().any(expr_awaits);
                    let mut v = self.lower_expr(item, want_item.as_ref(), stmts)?;
                    if later_awaits
                        && !v.ty.is_literal()
                        && v.ty != MirTy::Option(Box::new(MirTy::Unit))
                    {
                        v = self.materialize(v, stmts);
                    }
                    vals.push(v);
                }
                let item_ty = want_item.unwrap_or_else(|| {
                    vals.iter()
                        .map(|v| v.ty.clone())
                        .reduce(|a, b| join_types(&a, &b))
                        .unwrap_or(MirTy::Int(IntWidth::W64))
                });
                let item_ty = concrete_inferred(item_ty);
                let mut coerced_items = Vec::with_capacity(vals.len());
                for v in vals {
                    coerced_items.push(self.coerce(v, &item_ty)?);
                }
                let bound = u32::try_from(coerced_items.len()).unwrap_or(u32::MAX);
                let fixed = matches!(context, Some(MirTy::FixedArray(..)));
                let ty = if fixed {
                    MirTy::FixedArray(Box::new(item_ty.clone()), bound)
                } else {
                    MirTy::Array(Box::new(item_ty.clone()), bound)
                };
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Array {
                        items: coerced_items,
                        fixed,
                        item_ty,
                    },
                })
            }
            Expr::Call { name, args } => {
                let sig = self.env.functions.get(name).cloned().ok_or_else(|| {
                    MirError::new(self.path.clone(), format!("{name} is not a function"))
                })?;
                let call_args = self.lower_call_args(&sig, args, false, stmts)?;
                Ok(MirExpr {
                    ty: sig.ret,
                    kind: MirExprKind::Call {
                        func_idx: sig.idx,
                        name: name.clone(),
                        args: call_args,
                    },
                })
            }
            Expr::Method { name, args } => {
                if !self.in_method {
                    return self.err("a method is called on self, in a method");
                }
                let sig = self.env.methods.get(name).cloned().ok_or_else(|| {
                    MirError::new(self.path.clone(), format!("{name} is not a method"))
                })?;
                if sig.is_async {
                    return self.err(format!("{name} is async: await it"));
                }
                let any_awaits = args.iter().any(expr_awaits);
                let call_args = self.lower_call_args(&sig, args, any_awaits, stmts)?;
                Ok(MirExpr {
                    ty: sig.ret,
                    kind: MirExprKind::Method {
                        method_idx: sig.idx,
                        name: name.clone(),
                        args: call_args,
                    },
                })
            }
            Expr::Intrinsic { name, args } => self.lower_intrinsic(name, args, expected, stmts),
            Expr::Ternary {
                cond,
                then,
                otherwise,
            } => {
                let inferred = if expected.is_none() {
                    Some(concrete_inferred(self.natural_type(expr)?))
                } else {
                    None
                };
                let target_opt = expected.or(inferred.as_ref());
                let c = self.lower_expr(cond, Some(&MirTy::Bool), stmts)?;
                let c = self.coerce(c, &MirTy::Bool)?;
                if expr_awaits(then) || expr_awaits(otherwise) {
                    let mut then_stmts = Vec::new();
                    let t_val = self.lower_expr(then, target_opt, &mut then_stmts)?;
                    let mut else_stmts = Vec::new();
                    let e_val = self.lower_expr(
                        otherwise,
                        target_opt.or(Some(&t_val.ty)),
                        &mut else_stmts,
                    )?;
                    let ty = target_opt
                        .cloned()
                        .unwrap_or_else(|| join_types(&t_val.ty, &e_val.ty));
                    let t_val = self.coerce(t_val, &ty)?;
                    let e_val = self.coerce(e_val, &ty)?;
                    let dst = self.alloc_temp(ty.clone(), false);
                    then_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: t_val,
                    });
                    else_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: e_val,
                    });
                    stmts.push(MirStmt::LetUninit { id: dst });
                    stmts.push(MirStmt::If {
                        cond: c,
                        then: then_stmts,
                        otherwise: else_stmts,
                    });
                    return Ok(MirExpr {
                        ty,
                        kind: MirExprKind::Local(dst),
                    });
                }
                let t_val = self.lower_expr(then, target_opt, stmts)?;
                let e_val = self.lower_expr(otherwise, target_opt.or(Some(&t_val.ty)), stmts)?;
                let ty = target_opt
                    .cloned()
                    .unwrap_or_else(|| join_types(&t_val.ty, &e_val.ty));
                let t_val = self.coerce(t_val, &ty)?;
                let e_val = self.coerce(e_val, &ty)?;
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Ternary {
                        cond: Box::new(c),
                        then: Box::new(t_val),
                        otherwise: Box::new(e_val),
                    },
                })
            }
            Expr::IfSome {
                value,
                bind,
                some,
                none,
            } => {
                let inferred = if expected.is_none() {
                    Some(concrete_inferred(self.natural_type(expr)?))
                } else {
                    None
                };
                let target_opt = expected.or(inferred.as_ref());
                let val = self.lower_expr(value, None, stmts)?;
                let inner = self.option_inner(&val.ty)?;
                if expr_awaits(some) || expr_awaits(none) {
                    self.push_scope();
                    let bind_id = self.declare(bind, inner, false, false);
                    let mut some_stmts = Vec::new();
                    let s_res = self.lower_expr(some, target_opt, &mut some_stmts);
                    self.pop_scope();
                    let s_val = s_res?;
                    let mut none_stmts = Vec::new();
                    let n_val =
                        self.lower_expr(none, target_opt.or(Some(&s_val.ty)), &mut none_stmts)?;
                    let ty = target_opt
                        .cloned()
                        .unwrap_or_else(|| join_types(&s_val.ty, &n_val.ty));
                    let s_val = self.coerce(s_val, &ty)?;
                    let n_val = self.coerce(n_val, &ty)?;
                    let dst = self.alloc_temp(ty.clone(), false);
                    some_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: s_val,
                    });
                    none_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: n_val,
                    });
                    stmts.push(MirStmt::LetUninit { id: dst });
                    stmts.push(MirStmt::IfSome {
                        value: val,
                        borrow_place: None,
                        bind: bind_id,
                        then: some_stmts,
                        otherwise: none_stmts,
                    });
                    return Ok(MirExpr {
                        ty,
                        kind: MirExprKind::Local(dst),
                    });
                }
                self.push_scope();
                let bind_id = self.declare(bind, inner, false, false);
                let s_res = self.lower_expr(some, target_opt, stmts);
                self.pop_scope();
                let s_val = s_res?;
                let n_val = self.lower_expr(none, target_opt.or(Some(&s_val.ty)), stmts)?;
                let ty = target_opt
                    .cloned()
                    .unwrap_or_else(|| join_types(&s_val.ty, &n_val.ty));
                let s_val = self.coerce(s_val, &ty)?;
                let n_val = self.coerce(n_val, &ty)?;
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::IfSome {
                        value: Box::new(val),
                        bind: bind_id,
                        some: Box::new(s_val),
                        none: Box::new(n_val),
                    },
                })
            }
            Expr::IfVariant {
                value,
                variant,
                binds,
                then,
                otherwise,
            } => {
                let inferred = if expected.is_none() {
                    Some(concrete_inferred(self.natural_type(expr)?))
                } else {
                    None
                };
                let target_opt = expected.or(inferred.as_ref());
                let val = self.lower_expr(value, None, stmts)?;
                let union_name = match &val.ty {
                    MirTy::Named(n) => n.clone(),
                    MirTy::Timed => String::new(),
                    other => return self.err(format!("{} has no variants", other.describe())),
                };
                let (tag, external, fields) = self.variant_of(&val.ty, variant)?;
                if expr_awaits(then) || expr_awaits(otherwise) {
                    self.push_scope();
                    let bound = self.bind_variant_fields(&fields, binds, variant)?;
                    let mut then_stmts = Vec::new();
                    let t_res = self.lower_expr(then, target_opt, &mut then_stmts);
                    self.pop_scope();
                    let t_val = t_res?;
                    let mut else_stmts = Vec::new();
                    let o_val = self.lower_expr(
                        otherwise,
                        target_opt.or(Some(&t_val.ty)),
                        &mut else_stmts,
                    )?;
                    let ty = target_opt
                        .cloned()
                        .unwrap_or_else(|| join_types(&t_val.ty, &o_val.ty));
                    let t_val = self.coerce(t_val, &ty)?;
                    let o_val = self.coerce(o_val, &ty)?;
                    let dst = self.alloc_temp(ty.clone(), false);
                    then_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: t_val,
                    });
                    else_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: ty.clone(),
                        },
                        op: None,
                        width: None,
                        value: o_val,
                    });
                    stmts.push(MirStmt::LetUninit { id: dst });
                    stmts.push(MirStmt::Match {
                        value: val,
                        exhaustive: true,
                        arms: vec![
                            MirArm {
                                pattern: MirPattern::Variant {
                                    tag,
                                    variant_name: variant.clone(),
                                    external,
                                    binds: bound,
                                },
                                body: then_stmts,
                            },
                            MirArm {
                                pattern: MirPattern::Default,
                                body: else_stmts,
                            },
                        ],
                    });
                    return Ok(MirExpr {
                        ty,
                        kind: MirExprKind::Local(dst),
                    });
                }
                self.push_scope();
                let bound = self.bind_variant_fields(&fields, binds, variant)?;
                let t_res = self.lower_expr(then, target_opt, stmts);
                self.pop_scope();
                let t_val = t_res?;
                let o_val = self.lower_expr(otherwise, target_opt.or(Some(&t_val.ty)), stmts)?;
                let ty = target_opt
                    .cloned()
                    .unwrap_or_else(|| join_types(&t_val.ty, &o_val.ty));
                let t_val = self.coerce(t_val, &ty)?;
                let o_val = self.coerce(o_val, &ty)?;
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::IfVariant {
                        value: Box::new(val),
                        union_name,
                        tag,
                        variant_name: variant.clone(),
                        external,
                        binds: bound,
                        then: Box::new(t_val),
                        otherwise: Box::new(o_val),
                    },
                })
            }
            Expr::Required { value } => {
                if self.env.kind != DecoderKind::Bus {
                    return self.err("a required value (`!`) is for bus decoders");
                }
                let val = self.lower_expr(value, None, stmts)?;
                let inner = self.option_inner(&val.ty)?;
                Ok(MirExpr {
                    ty: inner,
                    kind: MirExprKind::Required(Box::new(val)),
                })
            }
            Expr::Await { op } => {
                let (mir_op, op_ty) = self.lower_op(op, stmts)?;
                let tmp = self.alloc_temp(op_ty.clone(), false);
                stmts.push(MirStmt::Await {
                    dst: Some(tmp),
                    op: mir_op,
                });
                Ok(MirExpr {
                    ty: op_ty,
                    kind: MirExprKind::Local(tmp),
                })
            }
        }
    }

    fn lower_binary(
        &mut self,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        expected: Option<&MirTy>,
        stmts: &mut Vec<MirStmt>,
    ) -> Result<MirExpr, MirError> {
        match op {
            BinaryOp::And | BinaryOp::Or => {
                let l = self.lower_expr(left, Some(&MirTy::Bool), stmts)?;
                let l = self.coerce(l, &MirTy::Bool)?;
                if expr_awaits(right) {
                    // ANF short-circuit lowering: `right`'s await only runs when `left` allows it.
                    let dst = self.alloc_temp(MirTy::Bool, true);
                    stmts.push(MirStmt::Let { id: dst, value: l });
                    let mut branch_stmts = Vec::new();
                    let r = self.lower_expr(right, Some(&MirTy::Bool), &mut branch_stmts)?;
                    let r = self.coerce(r, &MirTy::Bool)?;
                    branch_stmts.push(MirStmt::Assign {
                        target: MirPlace {
                            base: MirPlaceBase::Local(dst),
                            projections: Vec::new(),
                            ty: MirTy::Bool,
                        },
                        op: None,
                        width: None,
                        value: r,
                    });
                    let cond = MirExpr {
                        ty: MirTy::Bool,
                        kind: MirExprKind::Local(dst),
                    };
                    let cond = if op == BinaryOp::And {
                        cond
                    } else {
                        MirExpr {
                            ty: MirTy::Bool,
                            kind: MirExprKind::UnaryNot(Box::new(cond)),
                        }
                    };
                    stmts.push(MirStmt::If {
                        cond,
                        then: branch_stmts,
                        otherwise: Vec::new(),
                    });
                    return Ok(MirExpr {
                        ty: MirTy::Bool,
                        kind: MirExprKind::Local(dst),
                    });
                }
                let r = self.lower_expr(right, Some(&MirTy::Bool), stmts)?;
                let r = self.coerce(r, &MirTy::Bool)?;
                Ok(MirExpr {
                    ty: MirTy::Bool,
                    kind: MirExprKind::Logic {
                        op: if op == BinaryOp::And {
                            MirLogicOp::And
                        } else {
                            MirLogicOp::Or
                        },
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                })
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                let lty = self.natural_type(left)?;
                let rty = self.natural_type(right)?;
                let align_ty = if lty.is_int() && rty.is_int() {
                    let Some(operands) = common_int(&lty, &rty) else {
                        return self.err(format!(
                            "{} is compared with {}; cast one of them",
                            a(&lty.describe()),
                            a(&rty.describe())
                        ));
                    };
                    concrete_int_ty(operands)
                } else {
                    match (&lty, &rty) {
                        (MirTy::Option(_), _) => concrete_inferred(lty),
                        (_, MirTy::Option(_)) => concrete_inferred(rty),
                        (l, _) if !l.is_literal() => concrete_inferred(l.clone()),
                        (_, r) => concrete_inferred(r.clone()),
                    }
                };
                let mut l = self.lower_expr(left, Some(&align_ty), stmts)?;
                l = self.coerce(l, &align_ty)?;
                if expr_awaits(right) {
                    l = self.materialize(l, stmts);
                }
                let r = self.lower_expr(right, Some(&align_ty), stmts)?;
                let r = self.coerce(r, &align_ty)?;
                let cmp = match op {
                    BinaryOp::Eq => MirCmpOp::Eq,
                    BinaryOp::Ne => MirCmpOp::Ne,
                    BinaryOp::Lt => MirCmpOp::Lt,
                    BinaryOp::Le => MirCmpOp::Le,
                    BinaryOp::Gt => MirCmpOp::Gt,
                    _ => MirCmpOp::Ge,
                };
                Ok(MirExpr {
                    ty: MirTy::Bool,
                    kind: MirExprKind::Cmp {
                        op: cmp,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                })
            }
            BinaryOp::Shl | BinaryOp::Shr => {
                let lty = self.natural_type(left)?;
                if !lty.is_int() {
                    return self.err(format!("arithmetic on {}", lty.describe()));
                }
                let width_ty = width_in(Some(lty), expected.filter(|t| t.is_int()))
                    .map(concrete_int_ty)
                    .unwrap_or(MirTy::Int(IntWidth::W64));
                let width = width_ty.width().unwrap_or(IntWidth::W64);
                let mut l = self.lower_expr(left, Some(&width_ty), stmts)?;
                l = self.coerce(l, &width_ty)?;
                if expr_awaits(right) {
                    l = self.materialize(l, stmts);
                }
                let r = self.lower_expr(right, None, stmts)?;
                if !r.ty.is_int() {
                    return self.err(format!("a shift by {}", r.ty.describe()));
                }
                let r = self.coerce(concrete_expr(r), &MirTy::Int(IntWidth::W64))?;
                Ok(MirExpr {
                    ty: width_ty,
                    kind: MirExprKind::Arith {
                        op: if op == BinaryOp::Shl {
                            MirArithOp::Shl
                        } else {
                            MirArithOp::Shr
                        },
                        width,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                })
            }
            _ => {
                let lty = self.natural_type(left)?;
                let rty = self.natural_type(right)?;
                let Some(operands) = common_int(&lty, &rty) else {
                    return self.err(no_common_type(&lty, &rty));
                };
                let width_ty = width_in(Some(operands), expected.filter(|t| t.is_int()))
                    .map(concrete_int_ty)
                    .unwrap_or(MirTy::Int(IntWidth::W64));
                let width = width_ty.width().unwrap_or(IntWidth::W64);
                let mut l = self.lower_expr(left, Some(&width_ty), stmts)?;
                l = self.coerce(l, &width_ty)?;
                if expr_awaits(right) {
                    l = self.materialize(l, stmts);
                }
                let r = self.lower_expr(right, Some(&width_ty), stmts)?;
                let r = self.coerce(r, &width_ty)?;
                let arith = to_arith_op(op).expect("checked arithmetic op");
                Ok(MirExpr {
                    ty: width_ty,
                    kind: MirExprKind::Arith {
                        op: arith,
                        width,
                        left: Box::new(l),
                        right: Box::new(r),
                    },
                })
            }
        }
    }

    fn lower_call_args(
        &mut self,
        sig: &Sig,
        args: &[Expr],
        force_materialize: bool,
        stmts: &mut Vec<MirStmt>,
    ) -> Result<Vec<MirCallArg>, MirError> {
        if args.len() != sig.params.len() {
            return self.err("wrong number of arguments");
        }
        let mut out = Vec::with_capacity(args.len());
        for (i, (arg, (_, pty, _, mode))) in args.iter().zip(&sig.params).enumerate() {
            let later_awaits = args[i + 1..].iter().any(expr_awaits);
            let mut val = self.lower_expr(arg, Some(pty), stmts)?;
            if *pty != MirTy::Cursor {
                val = self.coerce(val, pty)?;
            }
            if (force_materialize || later_awaits)
                && *mode == PassMode::ByValue
                && *pty != MirTy::Cursor
            {
                val = self.materialize(val, stmts);
            }
            out.push(MirCallArg {
                expr: val,
                mode: *mode,
            });
        }
        Ok(out)
    }

    fn lower_intrinsic(
        &mut self,
        name: &str,
        args: &[Expr],
        expected: Option<&MirTy>,
        stmts: &mut Vec<MirStmt>,
    ) -> Result<MirExpr, MirError> {
        let get_arg = |idx: usize, path: &str| -> Result<&Expr, MirError> {
            args.get(idx).ok_or_else(|| {
                MirError::new(path.to_owned(), format!("{name} needs argument {idx}"))
            })
        };
        match name {
            "min" | "max" | "saturating-sub" => {
                let a_raw = get_arg(0, &self.path)?;
                let b_raw = get_arg(1, &self.path)?;
                let aty = self.natural_type(a_raw)?;
                let bty = self.natural_type(b_raw)?;
                let Some(operands) = common_int(&aty, &bty) else {
                    return self.err(no_common_type(&aty, &bty));
                };
                let width_ty = width_in(Some(operands), expected)
                    .map(concrete_int_ty)
                    .unwrap_or(MirTy::Int(IntWidth::W64));
                let width = width_ty.width().unwrap_or(IntWidth::W64);
                let mut a = self.lower_expr(a_raw, Some(&width_ty), stmts)?;
                a = self.coerce(a, &width_ty)?;
                if expr_awaits(b_raw) {
                    a = self.materialize(a, stmts);
                }
                let b = self.lower_expr(b_raw, Some(&width_ty), stmts)?;
                let b = self.coerce(b, &width_ty)?;
                let kind = match name {
                    "min" => MirIntrinsic::Min(width),
                    "max" => MirIntrinsic::Max(width),
                    _ => MirIntrinsic::SaturatingSub(width),
                };
                Ok(MirExpr {
                    ty: width_ty,
                    kind: MirExprKind::Intrinsic {
                        kind,
                        args: vec![a, b],
                    },
                })
            }
            "count-ones" => {
                let a = self.lower_expr(
                    get_arg(0, &self.path)?,
                    Some(&MirTy::Int(IntWidth::W64)),
                    stmts,
                )?;
                let a = self.coerce(a, &MirTy::Int(IntWidth::W64))?;
                Ok(MirExpr {
                    ty: MirTy::Int(IntWidth::W8),
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::CountOnes,
                        args: vec![a],
                    },
                })
            }
            "from-bool" => {
                let a = self.lower_expr(get_arg(0, &self.path)?, Some(&MirTy::Bool), stmts)?;
                let a = self.coerce(a, &MirTy::Bool)?;
                Ok(MirExpr {
                    ty: MirTy::Int(IntWidth::W8),
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::FromBool,
                        args: vec![a],
                    },
                })
            }
            "mul-div" | "mul-div-ceil" | "over" => {
                let mut lowered = Vec::with_capacity(3);
                for idx in 0..3 {
                    let raw = get_arg(idx, &self.path)?;
                    let later_awaits = args[idx + 1..3.min(args.len())].iter().any(expr_awaits);
                    let mut v = self.lower_expr(raw, Some(&MirTy::Int(IntWidth::W64)), stmts)?;
                    v = self.coerce(v, &MirTy::Int(IntWidth::W64))?;
                    if later_awaits {
                        v = self.materialize(v, stmts);
                    }
                    lowered.push(v);
                }
                let (kind, ty) = match name {
                    "mul-div" => (MirIntrinsic::MulDiv, MirTy::Int(IntWidth::W64)),
                    "mul-div-ceil" => (MirIntrinsic::MulDivCeil, MirTy::Int(IntWidth::W64)),
                    _ => (MirIntrinsic::Over, MirTy::Provenance),
                };
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Intrinsic {
                        kind,
                        args: lowered,
                    },
                })
            }
            "at" | "one" => {
                let t = self.lower_expr(
                    get_arg(0, &self.path)?,
                    Some(&MirTy::Int(IntWidth::W64)),
                    stmts,
                )?;
                let t = self.coerce(t, &MirTy::Int(IntWidth::W64))?;
                Ok(MirExpr {
                    ty: MirTy::Provenance,
                    kind: MirExprKind::Intrinsic {
                        kind: if name == "at" {
                            MirIntrinsic::At
                        } else {
                            MirIntrinsic::One
                        },
                        args: vec![t],
                    },
                })
            }
            "join" => {
                let a_raw = get_arg(0, &self.path)?;
                let b_raw = get_arg(1, &self.path)?;
                let mut a = self.lower_expr(a_raw, Some(&MirTy::Provenance), stmts)?;
                a = self.coerce(a, &MirTy::Provenance)?;
                if expr_awaits(b_raw) {
                    a = self.materialize(a, stmts);
                }
                let b = self.lower_expr(b_raw, Some(&MirTy::Provenance), stmts)?;
                let b = self.coerce(b, &MirTy::Provenance)?;
                Ok(MirExpr {
                    ty: MirTy::Provenance,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::Join,
                        args: vec![a, b],
                    },
                })
            }
            "mask" => {
                let opt_u8 = MirTy::Option(Box::new(MirTy::Int(IntWidth::W8)));
                let mut lowered = Vec::with_capacity(args.len());
                for (i, raw) in args.iter().enumerate() {
                    let later_awaits = args[i + 1..].iter().any(expr_awaits);
                    let mut v = self.lower_expr(raw, Some(&opt_u8), stmts)?;
                    v = self.coerce(v, &opt_u8)?;
                    if later_awaits {
                        v = self.materialize(v, stmts);
                    }
                    lowered.push(v);
                }
                Ok(MirExpr {
                    ty: MirTy::Mask,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::Mask,
                        args: lowered,
                    },
                })
            }
            "mask-has" | "mask-with" => {
                let m_raw = get_arg(0, &self.path)?;
                let c_raw = get_arg(1, &self.path)?;
                let mut m = self.lower_expr(m_raw, Some(&MirTy::Mask), stmts)?;
                m = self.coerce(m, &MirTy::Mask)?;
                if expr_awaits(c_raw) {
                    m = self.materialize(m, stmts);
                }
                let c = self.lower_expr(c_raw, Some(&MirTy::Int(IntWidth::W8)), stmts)?;
                let c = self.coerce(c, &MirTy::Int(IntWidth::W8))?;
                let (kind, ty) = if name == "mask-has" {
                    (MirIntrinsic::MaskHas, MirTy::Bool)
                } else {
                    (MirIntrinsic::MaskWith, MirTy::Mask)
                };
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Intrinsic {
                        kind,
                        args: vec![m, c],
                    },
                })
            }
            "levels-high" => {
                let l_raw = get_arg(0, &self.path)?;
                let c_raw = get_arg(1, &self.path)?;
                let mut l = self.lower_expr(l_raw, Some(&MirTy::Levels), stmts)?;
                l = self.coerce(l, &MirTy::Levels)?;
                if expr_awaits(c_raw) {
                    l = self.materialize(l, stmts);
                }
                let c = self.lower_expr(c_raw, Some(&MirTy::Int(IntWidth::W8)), stmts)?;
                let c = self.coerce(c, &MirTy::Int(IntWidth::W8))?;
                Ok(MirExpr {
                    ty: MirTy::Bool,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::LevelsHigh,
                        args: vec![l, c],
                    },
                })
            }
            "max-channels" => Ok(MirExpr {
                ty: MirTy::Int(IntWidth::W8),
                kind: MirExprKind::Intrinsic {
                    kind: MirIntrinsic::MaxChannels,
                    args: Vec::new(),
                },
            }),
            "position" => {
                if !self.is_async {
                    return self.err("position is used in an async method");
                }
                Ok(MirExpr {
                    ty: MirTy::Int(IntWidth::W64),
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::Position,
                        args: Vec::new(),
                    },
                })
            }
            "seek" => {
                if !self.is_async {
                    return self.err("seek is used in an async method");
                }
                let t = self.lower_expr(
                    get_arg(0, &self.path)?,
                    Some(&MirTy::Int(IntWidth::W64)),
                    stmts,
                )?;
                let t = self.coerce(t, &MirTy::Int(IntWidth::W64))?;
                Ok(MirExpr {
                    ty: MirTy::Unit,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::Seek,
                        args: vec![t],
                    },
                })
            }
            "batch" => {
                let Some(MirTy::Batch(item_ty, bound)) = expected else {
                    return self.err("a batch is a field with its capacity");
                };
                Ok(MirExpr {
                    ty: MirTy::Batch(item_ty.clone(), *bound),
                    kind: MirExprKind::BatchNew {
                        item_ty: (**item_ty).clone(),
                        bound: *bound,
                    },
                })
            }
            "batch-length" | "batch-capacity" | "batch-is-empty" | "batch-is-full" | "batch-at" => {
                let b = self.lower_expr(get_arg(0, &self.path)?, None, stmts)?;
                if !matches!(b.ty, MirTy::Batch(..)) {
                    return self.err(format!("{name} on {}", b.ty.describe()));
                }
                let (kind, ty) = match name {
                    "batch-length" => (MirIntrinsic::BatchLength, MirTy::Int(IntWidth::W32)),
                    "batch-capacity" => (MirIntrinsic::BatchCapacity, MirTy::Int(IntWidth::W32)),
                    "batch-is-empty" => (MirIntrinsic::BatchIsEmpty, MirTy::Bool),
                    "batch-is-full" => (MirIntrinsic::BatchIsFull, MirTy::Bool),
                    _ => (
                        MirIntrinsic::BatchAt,
                        MirTy::Option(Box::new(MirTy::Provenance)),
                    ),
                };
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Intrinsic {
                        kind,
                        args: vec![b],
                    },
                })
            }
            "batch-take" => {
                let b_raw = get_arg(0, &self.path)?;
                let place = self.lower_place(b_raw, false, stmts)?.ok_or_else(|| {
                    MirError::new(self.path.clone(), "a batch is a field of the decoder")
                })?;
                let MirTy::Batch(item_ty, _) = &place.ty else {
                    return self.err(format!("batch-take on {}", place.ty.describe()));
                };
                let item_ty = (**item_ty).clone();
                Ok(MirExpr {
                    ty: MirTy::Taken(Box::new(item_ty.clone())),
                    kind: MirExprKind::BatchTake {
                        target: place,
                        item_ty,
                    },
                })
            }
            "batch-push" | "batch-clear" => {
                let Some(()) = self.try_lower_mutating_intrinsic(name, args, stmts)? else {
                    unreachable!()
                };
                Ok(MirExpr {
                    ty: MirTy::Unit,
                    kind: MirExprKind::None,
                })
            }
            "fixed-buf" => {
                let Some(MirTy::FixedBuf(item_ty, length)) = expected else {
                    return self.err("a fixed buffer needs its declared FixedBuf<T, N> type");
                };
                let fill_raw = get_arg(1, &self.path)?;
                let fill = self.lower_expr(fill_raw, Some(item_ty), stmts)?;
                let fill = self.coerce(fill, item_ty)?;
                Ok(MirExpr {
                    ty: MirTy::FixedBuf(item_ty.clone(), *length),
                    kind: MirExprKind::FixedBufNew {
                        item_ty: (**item_ty).clone(),
                        length: *length,
                        fill: Box::new(fill),
                    },
                })
            }
            "buf-length" => {
                let b = self.lower_expr(get_arg(0, &self.path)?, None, stmts)?;
                let MirTy::FixedBuf(_, length) = b.ty else {
                    return self.err(format!("buf-length on {}", b.ty.describe()));
                };
                Ok(MirExpr {
                    ty: MirTy::Int(IntWidth::W32),
                    kind: MirExprKind::BufLength {
                        buf: Box::new(b),
                        length,
                    },
                })
            }
            "buf-get" => {
                let b_raw = get_arg(0, &self.path)?;
                let i_raw = get_arg(1, &self.path)?;
                let mut b = self.lower_expr(b_raw, None, stmts)?;
                if expr_awaits(i_raw) {
                    b = self.materialize(b, stmts);
                }
                let MirTy::FixedBuf(item_ty, _) = &b.ty else {
                    return self.err(format!("buf-get on {}", b.ty.describe()));
                };
                let item_ty = (**item_ty).clone();
                let at = self.lower_expr(i_raw, Some(&MirTy::Int(IntWidth::W64)), stmts)?;
                let at = self.coerce(at, &MirTy::Int(IntWidth::W64))?;
                Ok(MirExpr {
                    ty: item_ty,
                    kind: MirExprKind::BufGet {
                        buf: Box::new(b),
                        at: Box::new(at),
                    },
                })
            }
            "buf-set" | "buf-fill" => {
                let Some(()) = self.try_lower_mutating_intrinsic(name, args, stmts)? else {
                    unreachable!()
                };
                Ok(MirExpr {
                    ty: MirTy::Unit,
                    kind: MirExprKind::None,
                })
            }
            "consumed" => {
                if self.env.kind != DecoderKind::Bus {
                    return self.err("consumed is for bus decoders");
                }
                if !self.is_async {
                    return self.err("consumed is used in an async method");
                }
                Ok(MirExpr {
                    ty: MirTy::Provenance,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::Consumed,
                        args: Vec::new(),
                    },
                })
            }
            "tx-id" | "tx-partial" => {
                let tx = self.lower_expr(get_arg(0, &self.path)?, None, stmts)?;
                if tx.ty != MirTy::Cursor {
                    return self.err(format!("{name} takes the transaction cursor"));
                }
                let (kind, ty) = if name == "tx-id" {
                    (MirIntrinsic::TxId, MirTy::Int(IntWidth::W64))
                } else {
                    (MirIntrinsic::TxPartial, MirTy::Bool)
                };
                Ok(MirExpr {
                    ty,
                    kind: MirExprKind::Intrinsic {
                        kind,
                        args: vec![tx],
                    },
                })
            }
            "unwrap-or" => {
                let a_raw = get_arg(0, &self.path)?;
                let b_raw = get_arg(1, &self.path)?;
                let mut a = self.lower_expr(a_raw, None, stmts)?;
                if expr_awaits(b_raw) {
                    a = self.materialize(a, stmts);
                }
                let inner = self.option_inner(&a.ty)?;
                let inner = concrete_inferred(inner);
                let b = self.lower_expr(b_raw, Some(&inner), stmts)?;
                let b = self.coerce(b, &inner)?;
                Ok(MirExpr {
                    ty: inner,
                    kind: MirExprKind::Intrinsic {
                        kind: MirIntrinsic::UnwrapOr,
                        args: vec![a, b],
                    },
                })
            }
            other => self.err(format!("{other} is not an intrinsic")),
        }
    }

    fn lower_op(&mut self, op: &Op, stmts: &mut Vec<MirStmt>) -> Result<(MirOp, MirTy), MirError> {
        if !self.is_async {
            return self.err("an operation is awaited in an async method");
        }
        match op {
            Op::NextChange { mask } => {
                let m = self.lower_expr(mask, Some(&MirTy::Mask), stmts)?;
                let m = self.coerce(m, &MirTy::Mask)?;
                Ok((MirOp::NextChange { mask: m }, MirTy::Edge))
            }
            Op::NextChangeBefore { mask, until } => {
                let mut m = self.lower_expr(mask, Some(&MirTy::Mask), stmts)?;
                m = self.coerce(m, &MirTy::Mask)?;
                if expr_awaits(until) {
                    m = self.materialize(m, stmts);
                }
                let u = self.lower_expr(until, Some(&MirTy::Int(IntWidth::W64)), stmts)?;
                let u = self.coerce(u, &MirTy::Int(IntWidth::W64))?;
                Ok((MirOp::NextChangeBefore { mask: m, until: u }, MirTy::Timed))
            }
            Op::Sample => Ok((MirOp::Sample, MirTy::Levels)),
            Op::Next => {
                let lower =
                    self.env.lower_event.clone().ok_or_else(|| {
                        MirError::new(self.path.clone(), "next needs a lower stream")
                    })?;
                Ok((
                    MirOp::Next {
                        lower_event: lower.clone(),
                    },
                    MirTy::Received(lower),
                ))
            }
            Op::Item => {
                let cursor = self.cursor_local.ok_or_else(|| {
                    MirError::new(
                        self.path.clone(),
                        "a read of the frame needs the transaction cursor",
                    )
                })?;
                let item_ty = self.item_type()?;
                Ok((
                    MirOp::Item {
                        cursor,
                        item_ty: item_ty.clone(),
                    },
                    item_ty,
                ))
            }
            Op::ItemOrEnd => {
                let cursor = self.cursor_local.ok_or_else(|| {
                    MirError::new(
                        self.path.clone(),
                        "a read of the frame needs the transaction cursor",
                    )
                })?;
                let item_ty = self.item_type()?;
                Ok((
                    MirOp::ItemOrEnd {
                        cursor,
                        item_ty: item_ty.clone(),
                    },
                    MirTy::Option(Box::new(item_ty)),
                ))
            }
            Op::Drain => {
                let cursor = self.cursor_local.ok_or_else(|| {
                    MirError::new(
                        self.path.clone(),
                        "a read of the frame needs the transaction cursor",
                    )
                })?;
                Ok((MirOp::Drain { cursor }, MirTy::Unit))
            }
            Op::Emit { event, at } => {
                let want = MirTy::Named(self.env.event_ty.clone().unwrap_or_default());
                let mut ev = self.lower_expr(event, Some(&want), stmts)?;
                ev = self.coerce(ev, &want)?;
                let at_expr = match at {
                    Some(at_raw) => {
                        if expr_awaits(at_raw) {
                            ev = self.materialize(ev, stmts);
                        }
                        let a = self.lower_expr(at_raw, Some(&MirTy::Provenance), stmts)?;
                        Some(self.coerce(a, &MirTy::Provenance)?)
                    }
                    None => {
                        if self.env.kind != DecoderKind::Bus {
                            return self.err("an event without provenance is a bus decoder's");
                        }
                        None
                    }
                };
                Ok((
                    MirOp::Emit {
                        event: ev,
                        at: at_expr,
                    },
                    MirTy::Unit,
                ))
            }
            Op::Method { name, args } => {
                if !self.in_method {
                    return self.err("a method is called on self, in a method");
                }
                let sig = self.env.methods.get(name).cloned().ok_or_else(|| {
                    MirError::new(self.path.clone(), format!("{name} is not a method"))
                })?;
                if !sig.is_async {
                    return self.err(format!("{name} is synchronous: call it without await"));
                }
                let any_awaits = args.iter().any(expr_awaits);
                let call_args = self.lower_call_args(&sig, args, any_awaits, stmts)?;
                let ret = sig.ret.clone();
                Ok((
                    MirOp::AsyncMethod {
                        method_idx: sig.idx,
                        name: name.clone(),
                        args: call_args,
                        ret: ret.clone(),
                    },
                    ret,
                ))
            }
        }
    }

    // Coercions and helpers

    fn coerce(&self, expr: MirExpr, want: &MirTy) -> Result<MirExpr, MirError> {
        if &expr.ty == want {
            return Ok(expr);
        }
        match (&expr.ty, want) {
            (MirTy::IntLit | MirTy::NegLit, MirTy::Int(w)) => match expr.kind {
                MirExprKind::LitInt { value, width } => self.literal(width.number(value), *w),
                _ => {
                    let value = concrete_expr(expr);
                    Ok(MirExpr {
                        ty: MirTy::Int(*w),
                        kind: MirExprKind::IntTrunc {
                            from: value.ty.width().unwrap_or(IntWidth::W64),
                            value: Box::new(value),
                            to: *w,
                        },
                    })
                }
            },
            (MirTy::IntLit | MirTy::NegLit, MirTy::Option(inner)) if inner.is_int() => {
                let inner_concrete = concrete_int_ty((**inner).clone());
                let val = self.coerce(expr, &inner_concrete)?;
                Ok(MirExpr {
                    ty: MirTy::Option(Box::new(inner_concrete)),
                    kind: MirExprKind::WrapSome(Box::new(val)),
                })
            }
            (MirTy::Int(have_w), MirTy::Int(want_w)) => {
                if have_w == want_w {
                    Ok(expr)
                } else if want_w.holds(*have_w) {
                    let from = *have_w;
                    Ok(MirExpr {
                        ty: MirTy::Int(*want_w),
                        kind: MirExprKind::IntWiden {
                            value: Box::new(expr),
                            from,
                            to: *want_w,
                        },
                    })
                } else {
                    self.err(format!(
                        "{} does not fit {}",
                        a(have_w.name()),
                        a(want_w.name())
                    ))
                }
            }
            (MirTy::Option(inner), MirTy::Option(wanted)) => {
                if matches!(expr.kind, MirExprKind::None) || **inner == MirTy::Unit {
                    return Ok(MirExpr {
                        ty: want.clone(),
                        kind: expr.kind,
                    });
                }
                if let (MirTy::Int(hw), MirTy::Int(ww)) = (&**inner, &**wanted) {
                    if hw == ww {
                        return Ok(expr);
                    }
                    if ww.holds(*hw) {
                        let from = *hw;
                        return Ok(MirExpr {
                            ty: want.clone(),
                            kind: MirExprKind::OptionWiden {
                                value: Box::new(expr),
                                from,
                                to: *ww,
                            },
                        });
                    }
                    return self.err(format!(
                        "{} does not fit {}",
                        a(&expr.ty.describe()),
                        a(&want.describe())
                    ));
                }
                if inner == wanted {
                    Ok(expr)
                } else {
                    self.err(format!(
                        "{} does not fit {}",
                        a(&expr.ty.describe()),
                        a(&want.describe())
                    ))
                }
            }
            (have, MirTy::Option(inner))
                if have == &**inner
                    || (have.is_int() && inner.is_int())
                    || *have == MirTy::Unit =>
            {
                let inner_val = self.coerce(expr, inner)?;
                Ok(MirExpr {
                    ty: want.clone(),
                    kind: MirExprKind::WrapSome(Box::new(inner_val)),
                })
            }
            (MirTy::Array(item, _), MirTy::Array(wanted, _)) if item == wanted => Ok(MirExpr {
                ty: want.clone(),
                kind: expr.kind,
            }),
            (MirTy::Named(a), MirTy::Named(b)) if a == b => Ok(expr),
            (_, MirTy::Unit) => Ok(expr),
            (have, w) => self.err(format!(
                "{} is not {}",
                a(&have.describe()),
                a(&w.describe())
            )),
        }
    }

    /// The literal `number` as a value of `width`.
    fn literal(&self, number: i128, width: IntWidth) -> Result<MirExpr, MirError> {
        let Some(value) = literal_in(number, width) else {
            return self.err(format!("{number} does not fit {}", a(width.name())));
        };
        Ok(MirExpr {
            ty: MirTy::Int(width),
            kind: MirExprKind::LitInt { value, width },
        })
    }

    fn option_inner(&self, ty: &MirTy) -> Result<MirTy, MirError> {
        match ty {
            MirTy::Option(inner) => Ok((**inner).clone()),
            other => self.err(format!("{} is not an option", other.describe())),
        }
    }

    fn item_type(&self) -> Result<MirTy, MirError> {
        let lower = self.env.lower_event.clone().ok_or_else(|| {
            MirError::new(self.path.clone(), "a frame cursor needs a lower contract")
        })?;
        Ok(MirTy::Named(item_type_name(&lower)))
    }

    fn field_of(&self, ty: &MirTy, name: &str) -> Result<(u32, MirTy), MirError> {
        if let Some(found) = builtin_field(ty, name) {
            return Ok(found);
        }
        match ty {
            MirTy::Named(record) => {
                let Some((_, def)) = self.env.types.record(record) else {
                    return self.err(format!(
                        "{record} is not a record; read its kind in a match"
                    ));
                };
                let Some(index) = def.fields.iter().position(|f| f.name == name) else {
                    return self.err(format!("{record} has no field {name}"));
                };
                Ok((
                    u32::try_from(index).unwrap_or(u32::MAX),
                    def.fields[index].ty.clone(),
                ))
            }
            MirTy::Timed => self.err("an edge or quiet is read through a match"),
            other => self.err(format!("{} has no field {name}", other.describe())),
        }
    }

    fn variant_of(&self, ty: &MirTy, name: &str) -> Result<(u16, bool, Vec<FieldDef>), MirError> {
        match ty {
            MirTy::Named(union_name) => {
                let Some((_, udef)) = self.env.types.union(union_name) else {
                    return self.err(format!("{union_name} has no variants"));
                };
                let Some((tag, vdef)) = self.env.types.variant(union_name, name) else {
                    return self.err(format!("{union_name} has no variant {name}"));
                };
                Ok((tag, udef.external, vdef.fields.clone()))
            }
            MirTy::Timed => timed_variant(name)
                .map(|(tag, fields)| (tag, false, fields))
                .ok_or_else(|| {
                    MirError::new(
                        self.path.clone(),
                        format!("an edge or quiet has no variant {name}"),
                    )
                }),
            other => self.err(format!("{} has no variants", other.describe())),
        }
    }

    fn bind_variant_fields(
        &mut self,
        fields: &[FieldDef],
        binds: &BTreeMap<String, String>,
        variant: &str,
    ) -> Result<Vec<(u32, String, LocalId)>, MirError> {
        let mut out = Vec::with_capacity(binds.len());
        for (field, local_name) in binds {
            let Some(index) = fields.iter().position(|f| &f.name == field) else {
                return self.err(format!("{variant} has no field {field}"));
            };
            let fty = fields[index].ty.clone();
            let id = self.declare(local_name, fty, false, false);
            out.push((u32::try_from(index).unwrap_or(u32::MAX), field.clone(), id));
        }
        Ok(out)
    }

    fn lower_pattern_value(
        &self,
        value: &Literal,
        ty: &MirTy,
    ) -> Result<MirPatternValue, MirError> {
        match (value, ty) {
            (Literal::Int(number), MirTy::Named(enum_name)) => {
                let Some((_, def)) = self.env.types.enumeration(enum_name) else {
                    return self.err(format!("{enum_name} is not a numeric enum"));
                };
                let index = def
                    .numbers
                    .as_ref()
                    .and_then(|numbers| numbers.iter().position(|v| v == number))
                    .ok_or_else(|| {
                        MirError::new(
                            self.path.clone(),
                            format!("{enum_name} has no numeric variant {number}"),
                        )
                    })?;
                let tag = u16::try_from(index).unwrap_or(u16::MAX);
                Ok(MirPatternValue::Enum {
                    enum_name: enum_name.clone(),
                    tag,
                    variant_name: def.variants[index].clone(),
                })
            }
            (Literal::Text(name), MirTy::Named(enum_name)) => {
                let Some(tag) = self.env.types.enum_variant(enum_name, name) else {
                    return self.err(format!("{enum_name} has no variant {name}"));
                };
                Ok(MirPatternValue::Enum {
                    enum_name: enum_name.clone(),
                    tag,
                    variant_name: name.clone(),
                })
            }
            (Literal::Int(_) | Literal::Negative(_), MirTy::Int(width)) => {
                match value.number().and_then(|n| literal_in(n, *width)) {
                    Some(number) => Ok(MirPatternValue::Int {
                        value: number,
                        width: *width,
                    }),
                    None => self.err(does_not_fit(value, *width)),
                }
            }
            (Literal::Int(_) | Literal::Negative(_), other) => {
                self.err(format!("{} is matched with a number", a(&other.describe())))
            }
            (Literal::Bool(b), _) => Ok(MirPatternValue::Bool(*b)),
            (Literal::Text(text), other) => {
                self.err(format!("{text:?} is not a pattern of {}", other.describe()))
            }
        }
    }

    fn arms_exhaustive(&self, ty: &MirTy, arms: &[Arm]) -> bool {
        if arms
            .iter()
            .any(|arm| matches!(arm.pattern, Pattern::Default))
        {
            return true;
        }
        if *ty == MirTy::Bool {
            let values: Vec<_> = arms
                .iter()
                .flat_map(|arm| match &arm.pattern {
                    Pattern::Values { values } => values.as_slice(),
                    _ => &[],
                })
                .collect();
            return values.contains(&&Literal::Bool(true))
                && values.contains(&&Literal::Bool(false));
        }
        if *ty == MirTy::Timed {
            return ["edge", "quiet"].into_iter().all(|v| {
                arms.iter()
                    .any(|arm| matches!(&arm.pattern, Pattern::Variant { name, .. } if name == v))
            });
        }
        let MirTy::Named(name) = ty else {
            return false;
        };
        if let Some((_, edef)) = self.env.types.enumeration(name) {
            return edef.variants.iter().enumerate().all(|(i, vname)| {
                let number = edef.numbers.as_ref().and_then(|nums| nums.get(i).copied());
                arms.iter().any(|arm| match &arm.pattern {
                    Pattern::Values { values } => values.iter().any(|val| match val {
                        Literal::Text(t) => t == vname,
                        Literal::Int(n) => number == Some(*n),
                        _ => false,
                    }),
                    Pattern::Default => true,
                    _ => false,
                })
            });
        }
        if let Some((_, udef)) = self.env.types.union(name) {
            return udef.variants.iter().all(|v| {
                arms.iter().any(|arm| match &arm.pattern {
                    Pattern::Variant { name: matched, .. } => matched == &v.name,
                    Pattern::Values { values } => values
                        .iter()
                        .any(|val| matches!(val, Literal::Text(t) if t == &v.name)),
                    Pattern::Default => true,
                })
            });
        }
        false
    }
}

fn to_arith_op(op: BinaryOp) -> Option<MirArithOp> {
    match op {
        BinaryOp::Add => Some(MirArithOp::Add),
        BinaryOp::Sub => Some(MirArithOp::Sub),
        BinaryOp::Mul => Some(MirArithOp::Mul),
        BinaryOp::Div => Some(MirArithOp::Div),
        BinaryOp::Rem => Some(MirArithOp::Rem),
        BinaryOp::BitAnd => Some(MirArithOp::BitAnd),
        BinaryOp::BitOr => Some(MirArithOp::BitOr),
        BinaryOp::BitXor => Some(MirArithOp::BitXor),
        BinaryOp::Shl => Some(MirArithOp::Shl),
        BinaryOp::Shr => Some(MirArithOp::Shr),
        _ => None,
    }
}

/// `name` with its indefinite article, for diagnostics.
fn a(name: &str) -> String {
    if name.starts_with("an ") || name.starts_with("a ") || name == "nothing" {
        name.to_owned()
    } else if name.starts_with(['a', 'e', 'i', 'o', 'A', 'E', 'I', 'O']) {
        format!("an {name}")
    } else {
        format!("a {name}")
    }
}

/// The 64 bits a literal has in `width`, when it fits.
fn literal_in(number: i128, width: IntWidth) -> Option<u64> {
    let fits = width.fits(number);
    // The low 64 bits of a number that fits are its value's.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fits.then_some(number as u64)
}

fn does_not_fit(literal: &Literal, width: IntWidth) -> String {
    let text = match literal {
        Literal::Bool(value) => value.to_string(),
        Literal::Int(value) => value.to_string(),
        Literal::Negative(value) => value.to_string(),
        Literal::Text(value) => value.clone(),
    };
    format!("{text} does not fit {}", a(width.name()))
}

fn no_common_type(left: &MirTy, right: &MirTy) -> String {
    let advice = if left.is_int() && right.is_int() {
        "; cast one of them"
    } else {
        ""
    };
    format!(
        "arithmetic on {} and {}{advice}",
        a(&left.describe()),
        a(&right.describe())
    )
}

/// The type of an integer whose literals nothing settled: 64 bits, signed below zero.
fn concrete_int_ty(ty: MirTy) -> MirTy {
    match ty {
        MirTy::IntLit => MirTy::Int(IntWidth::W64),
        MirTy::NegLit => MirTy::Int(IntWidth::I64),
        other => other,
    }
}

fn concrete_inferred(ty: MirTy) -> MirTy {
    match ty {
        MirTy::Option(inner) => MirTy::Option(Box::new(concrete_inferred(*inner))),
        other => concrete_int_ty(other),
    }
}

fn concrete_expr(mut expr: MirExpr) -> MirExpr {
    expr.ty = concrete_int_ty(expr.ty);
    expr
}

/// The type two integers meet in: the smallest that holds every value of both. `u64` and a
/// signed type have none, nor have `u64` and a literal below zero.
fn common_int(a: &MirTy, b: &MirTy) -> Option<MirTy> {
    match (a, b) {
        (MirTy::Int(x), MirTy::Int(y)) => x.union(*y).map(MirTy::Int),
        (MirTy::Int(_), MirTy::IntLit) => Some(a.clone()),
        (MirTy::IntLit, MirTy::Int(_)) => Some(b.clone()),
        (MirTy::Int(x), MirTy::NegLit) | (MirTy::NegLit, MirTy::Int(x)) => {
            x.union(IntWidth::I8).map(MirTy::Int)
        }
        (MirTy::IntLit, MirTy::IntLit) => Some(MirTy::IntLit),
        (MirTy::IntLit | MirTy::NegLit, MirTy::IntLit | MirTy::NegLit) => Some(MirTy::NegLit),
        _ => None,
    }
}

/// The type arithmetic on `operands` is done in where `context` is expected: the context's,
/// when it holds every value of the operands.
fn width_in(operands: Option<MirTy>, context: Option<&MirTy>) -> Option<MirTy> {
    let context = context.filter(|ty| ty.is_int());
    match (operands, context) {
        (Some(operands), Some(context)) => {
            let widens = match (operands.width(), context.width()) {
                (Some(have), Some(want)) => want.holds(have),
                (None, _) => true,
                (Some(_), None) => false,
            };
            Some(if widens { context.clone() } else { operands })
        }
        (Some(operands), None) => Some(operands),
        (None, context) => context.cloned(),
    }
}

fn join_types(a: &MirTy, b: &MirTy) -> MirTy {
    if a == b {
        return a.clone();
    }
    if let Some(ty) = common_int(a, b) {
        return ty;
    }
    match (a, b) {
        (MirTy::Option(inner), other) if **inner == MirTy::Unit => {
            MirTy::Option(Box::new(other.clone()))
        }
        (other, MirTy::Option(inner)) if **inner == MirTy::Unit => {
            MirTy::Option(Box::new(other.clone()))
        }
        (MirTy::Option(_), _) => a.clone(),
        (_, MirTy::Option(_)) => b.clone(),
        _ => a.clone(),
    }
}

fn expr_awaits(expr: &Expr) -> bool {
    match expr {
        Expr::Await { .. } => true,
        Expr::Lit { .. }
        | Expr::U64 { .. }
        | Expr::Text { .. }
        | Expr::None
        | Expr::Local { .. }
        | Expr::SelfField { .. }
        | Expr::Enum { .. } => false,
        Expr::Format { parts } | Expr::Array { items: parts } => parts.iter().any(expr_awaits),
        Expr::Field { of, .. } | Expr::Tag { value: of } | Expr::Unary { value: of, .. } => {
            expr_awaits(of)
        }
        Expr::Cast { value, .. } | Expr::Required { value } => expr_awaits(value),
        Expr::Index { of, at } => expr_awaits(of) || expr_awaits(at),
        Expr::Binary { left, right, .. } => expr_awaits(left) || expr_awaits(right),
        Expr::Record { fields, .. } | Expr::Variant { fields, .. } => {
            fields.values().any(expr_awaits)
        }
        Expr::Call { args, .. } | Expr::Method { args, .. } | Expr::Intrinsic { args, .. } => {
            args.iter().any(expr_awaits)
        }
        Expr::Ternary {
            cond,
            then,
            otherwise,
        } => expr_awaits(cond) || expr_awaits(then) || expr_awaits(otherwise),
        Expr::IfSome {
            value, some, none, ..
        } => expr_awaits(value) || expr_awaits(some) || expr_awaits(none),
        Expr::IfVariant {
            value,
            then,
            otherwise,
            ..
        } => expr_awaits(value) || expr_awaits(then) || expr_awaits(otherwise),
    }
}

fn legacy_loop_jump(body: &[Stmt], target: Option<&str>, depth: usize) -> bool {
    body.iter().any(|stmt| match stmt {
        Stmt::Continue { label } => match label {
            Some(label) => Some(label.as_str()) == target,
            None => depth == 0,
        },
        Stmt::Break { label: None } => depth == 0,
        Stmt::If {
            then, otherwise, ..
        }
        | Stmt::IfSome {
            then, otherwise, ..
        } => legacy_loop_jump(then, target, depth) || legacy_loop_jump(otherwise, target, depth),
        Stmt::LetSome { otherwise, .. } => legacy_loop_jump(otherwise, target, depth),
        Stmt::Match { arms, .. } => arms
            .iter()
            .any(|arm| legacy_loop_jump(&arm.body, target, depth)),
        Stmt::Block { body, .. } => legacy_loop_jump(body, target, depth),
        Stmt::Loop { body, .. }
        | Stmt::While { body, .. }
        | Stmt::For { body, .. }
        | Stmt::ForEach { body, .. } => legacy_loop_jump(body, target, depth + 1),
        _ => false,
    })
}
