// SPDX-License-Identifier: Apache-2.0

//! Type formatting and Rust `struct`/`enum` emission from [`uiharu_ir::mir`].

use std::collections::BTreeMap;
use std::fmt::Write;

use uiharu_ir::mir::{MirTy, TypeTable};
use uiharu_ir::{FieldJson, TypeDef, TypeKind};

use crate::names::{plain_literal, snake, variant_name};

/// Renders `ty` as its generated Rust type; `lower` names the lower event type for cursors.
pub fn rust_ty(ty: &MirTy, lower: Option<&str>) -> String {
    match ty {
        MirTy::Bool => "bool".into(),
        MirTy::Int(w) => w.name().into(),
        MirTy::IntLit => "u64".into(),
        MirTy::NegLit => "i64".into(),
        MirTy::Text => "String".into(),
        MirTy::Mask => "ChannelMask".into(),
        MirTy::Levels => "Levels".into(),
        MirTy::Range => "TickRange".into(),
        MirTy::Provenance => "Provenance".into(),
        MirTy::Cursor => format!("Transaction<'_, {}>", lower.unwrap_or("()")),
        MirTy::Option(inner) => format!("Option<{}>", rust_ty(inner, lower)),
        MirTy::Array(item, _) => format!("Vec<{}>", rust_ty(item, lower)),
        MirTy::FixedArray(item, len) | MirTy::FixedBuf(item, len) => {
            format!("[{}; {len}]", rust_ty(item, lower))
        }
        MirTy::Batch(item, bound) => format!("Batch<{}, {bound}>", rust_ty(item, lower)),
        MirTy::Named(name) => name.clone(),
        MirTy::Edge => "Edge".into(),
        MirTy::Timed => "Timed".into(),
        MirTy::Received(event) => format!("Received<{event}>"),
        MirTy::Taken(item) => format!("Taken<{}>", rust_ty(item, lower)),
        MirTy::Unit => "()".into(),
    }
}

/// Lookup wrapper over the module's raw [`TypeDef`]s paired with its MIR [`TypeTable`].
pub struct Defs<'a> {
    pub defs: BTreeMap<String, &'a TypeDef>,
    pub table: &'a TypeTable,
}

impl<'a> Defs<'a> {
    pub fn new(defs: impl IntoIterator<Item = &'a TypeDef>, table: &'a TypeTable) -> Self {
        Self {
            defs: defs.into_iter().map(|d| (d.name.clone(), d)).collect(),
            table,
        }
    }

    pub fn get(&self, name: &str) -> Option<&'a TypeDef> {
        self.defs.get(name).copied()
    }

    /// Legal, collision-free Rust variant identifier for wire variant `name` of `ty`.
    pub fn variant_name(&self, ty: &str, name: &str) -> String {
        if ty.is_empty() || ty == "Timed" {
            return match name {
                "edge" => "Edge".into(),
                "quiet" => "Quiet".into(),
                other => variant_name(other, [other]),
            };
        }
        let names: Vec<&str> = match self.get(ty).map(|def| &def.kind) {
            Some(TypeKind::Enum { variants }) => variants.iter().map(|v| v.0.as_str()).collect(),
            Some(TypeKind::NumericEnum { variants }) => {
                variants.iter().map(|v| v.name.as_str()).collect()
            }
            Some(TypeKind::ExternalEnum { variants }) => {
                variants.iter().map(|v| v.name.as_str()).collect()
            }
            Some(TypeKind::Union { variants }) => {
                variants.iter().map(|v| v.name.as_str()).collect()
            }
            _ => Vec::new(),
        };
        variant_name(name, names)
    }

    pub fn is_enum(&self, name: &str) -> bool {
        matches!(self.get(name).map(|d| &d.kind), Some(TypeKind::Enum { .. }))
    }

    pub fn is_numeric_enum(&self, name: &str) -> bool {
        matches!(
            self.get(name).map(|d| &d.kind),
            Some(TypeKind::NumericEnum { .. })
        )
    }

    pub fn is_external_enum(&self, name: &str) -> bool {
        matches!(
            self.get(name).map(|d| &d.kind),
            Some(TypeKind::ExternalEnum { .. })
        )
    }

    pub fn is_copy(&self, ty: &MirTy) -> bool {
        self.table.is_copy(ty)
    }

    pub fn is_data(&self, ty: &MirTy) -> bool {
        self.table.is_data(ty)
    }
}

/// Emits Rust `struct` and `enum` declarations for `types`.
pub fn emit_types(defs: &Defs<'_>, types: &[TypeDef], config: &str, lower: Option<&str>) -> String {
    let mut out = String::new();
    for def in types {
        match &def.kind {
            TypeKind::Record { fields } => {
                let copy = fields.iter().all(|f| defs.is_copy(&MirTy::from_ir(&f.ty)));
                let data = fields.iter().all(|f| defs.is_data(&MirTy::from_ir(&f.ty)));
                let mut derives = vec!["Clone"];
                if copy {
                    derives.push("Copy");
                }
                derives.extend(["Debug", "PartialEq", "Eq"]);
                if data {
                    derives.extend(["Serialize", "Deserialize"]);
                }
                let _ = writeln!(out, "#[derive({})]", derives.join(", "));
                if def.name == config {
                    out.push_str("#[serde(default, deny_unknown_fields)]\n");
                }
                let _ = writeln!(out, "pub struct {} {{", def.name);
                for field in fields {
                    if field.json == Some(FieldJson::HexU64) {
                        out.push_str("    #[serde(with = \"uiharu_core::hex_u64\")]\n");
                    }
                    let _ = writeln!(
                        out,
                        "    pub {}: {},",
                        snake(&field.name),
                        rust_ty(&MirTy::from_ir(&field.ty), lower)
                    );
                }
                out.push_str("}\n\n");
            }
            TypeKind::Enum { variants } => {
                out.push_str(
                    "#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]\n",
                );
                let _ = writeln!(out, "pub enum {} {{", def.name);
                for variant in variants {
                    let _ = writeln!(out, "    #[serde(rename = {})]", plain_literal(&variant.0));
                    let _ = writeln!(out, "    {},", defs.variant_name(&def.name, &variant.0));
                }
                out.push_str("}\n\n");
                let _ = writeln!(out, "impl {} {{", def.name);
                out.push_str("    /// The name the contract spells the value with.\n");
                out.push_str(
                    "    pub const fn name(self) -> &'static str {\n        match self {\n",
                );
                for variant in variants {
                    let _ = writeln!(
                        out,
                        "            {}::{} => {},",
                        def.name,
                        defs.variant_name(&def.name, &variant.0),
                        plain_literal(&variant.0)
                    );
                }
                out.push_str("        }\n    }\n}\n\n");
            }
            TypeKind::Union { variants } => {
                let copy = variants.iter().all(|v| {
                    v.fields
                        .iter()
                        .all(|f| defs.is_copy(&MirTy::from_ir(&f.ty)))
                });
                let derives = if copy {
                    "Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize"
                } else {
                    "Clone, Debug, PartialEq, Eq, Serialize, Deserialize"
                };
                let _ = writeln!(out, "#[derive({derives})]");
                out.push_str("#[serde(tag = \"kind\", rename_all_fields = \"camelCase\")]\n");
                let _ = writeln!(out, "pub enum {} {{", def.name);
                for variant in variants {
                    let _ = writeln!(
                        out,
                        "    #[serde(rename = {})]",
                        plain_literal(&variant.name)
                    );
                    if variant.fields.is_empty() {
                        let _ =
                            writeln!(out, "    {},", defs.variant_name(&def.name, &variant.name));
                    } else {
                        let _ = writeln!(
                            out,
                            "    {} {{",
                            defs.variant_name(&def.name, &variant.name)
                        );
                        for field in &variant.fields {
                            if field.json == Some(FieldJson::HexU64) {
                                out.push_str("        #[serde(with = \"uiharu_core::hex_u64\")]\n");
                            }
                            let _ = writeln!(
                                out,
                                "        {}: {},",
                                snake(&field.name),
                                rust_ty(&MirTy::from_ir(&field.ty), lower)
                            );
                        }
                        out.push_str("    },\n");
                    }
                }
                out.push_str("}\n\n");
            }
            TypeKind::NumericEnum { variants } => {
                out.push_str("#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\n");
                let _ = writeln!(out, "pub enum {} {{", def.name);
                for variant in variants {
                    let _ = writeln!(out, "    {},", defs.variant_name(&def.name, &variant.name));
                }
                out.push_str("}\n\n");
                let _ = writeln!(out, "impl {} {{", def.name);
                out.push_str("    /// The number the contract spells the value with.\n    pub const fn value(self) -> u64 {\n        match self {\n");
                for variant in variants {
                    let _ = writeln!(
                        out,
                        "            Self::{} => {},",
                        defs.variant_name(&def.name, &variant.name),
                        variant.value
                    );
                }
                out.push_str("        }\n    }\n}\n\n");
                let _ = writeln!(
                    out,
                    "impl Serialize for {} {{\n    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {{\n        serializer.serialize_u64(self.value())\n    }}\n}}\n",
                    def.name
                );
                let _ = writeln!(
                    out,
                    "impl<'de> Deserialize<'de> for {} {{\n    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {{\n        match u64::deserialize(deserializer)? {{",
                    def.name
                );
                for variant in variants {
                    let _ = writeln!(
                        out,
                        "            {} => Ok(Self::{}),",
                        variant.value,
                        defs.variant_name(&def.name, &variant.name)
                    );
                }
                out.push_str("            value => Err(serde::de::Error::custom(format!(\"unknown numeric enum value {value}\"))),\n        }\n    }\n}\n\n");
            }
            TypeKind::ExternalEnum { variants } => {
                let copy = variants.iter().all(|variant| {
                    variant
                        .payload
                        .as_ref()
                        .is_none_or(|ty| defs.is_copy(&MirTy::from_ir(ty)))
                });
                let data = variants.iter().all(|variant| {
                    variant
                        .payload
                        .as_ref()
                        .is_none_or(|ty| defs.is_data(&MirTy::from_ir(ty)))
                });
                let mut derives = vec!["Clone"];
                if copy {
                    derives.push("Copy");
                }
                derives.extend(["Debug", "PartialEq", "Eq"]);
                if data {
                    derives.extend(["Serialize", "Deserialize"]);
                }
                let _ = writeln!(
                    out,
                    "#[derive({})]\npub enum {} {{",
                    derives.join(", "),
                    def.name
                );
                for variant in variants {
                    if data {
                        let _ = writeln!(
                            out,
                            "    #[serde(rename = {})]",
                            plain_literal(&variant.name)
                        );
                    }
                    let name = defs.variant_name(&def.name, &variant.name);
                    match &variant.payload {
                        Some(ty) => {
                            let _ = writeln!(
                                out,
                                "    {name}({}),",
                                rust_ty(&MirTy::from_ir(ty), lower)
                            );
                        }
                        None => {
                            let _ = writeln!(out, "    {name},");
                        }
                    }
                }
                out.push_str("}\n\n");
            }
        }
    }
    out
}
