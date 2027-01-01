// SPDX-License-Identifier: Apache-2.0

//! One IR module to one Rust module via [`uiharu_ir::mir`].

use std::fmt::Write;

use uiharu_ir::mir::{
    DecoderKind, MirConstValue, MirDecoder, MirFunction, MirModule, MirTy, PassMode, item_type_def,
};
use uiharu_ir::{Contract, Module, RequireKind, TypeKind};

use crate::GenError;
use crate::emit::{EmitEnv, Emitter};
use crate::names::{pascal, plain_literal, snake};
use crate::types::{Defs, emit_types, rust_ty};

/// The crate root listing the generated modules.
pub fn generate_lib(modules: &[String]) -> String {
    let mut out = String::from(
        "// SPDX-License-Identifier: Apache-2.0\n\n//! The protocol decoders generated from the decoder DSL (`uiharu/dsl/decoders/`) and the\n//! contracts of decoders written by hand (`uiharu/dsl/contracts/`), by `uiharu-codegen` from\n//! `uiharu/dsl/ir/`; do not edit. A module is one decoder — its contract's types, its\n//! configuration and its node — or one contract: its types alone.\n\n#![forbid(unsafe_code)]\n\n",
    );
    for module in modules {
        let _ = writeln!(out, "pub mod {module};");
    }
    out
}

/// Generates the Rust source of `module` by lowering to Typed ANF MIR first.
pub fn generate(module: &Module) -> Result<String, GenError> {
    let mir = uiharu_ir::mir::lower(module).map_err(|e| GenError::new(e.to_string()))?;
    let mut items = Vec::new();
    let contracts = module
        .contracts
        .iter()
        .chain(module.imports.iter().map(|import| &import.contract));
    let types: Vec<&uiharu_ir::TypeDef> = module
        .types
        .iter()
        .chain(module.imports.iter().flat_map(|import| import.types.iter()))
        .collect();
    for contract in contracts {
        let Some(framing) = &contract.framing else {
            continue;
        };
        let variants = types
            .iter()
            .find(|def| def.name == contract.event)
            .and_then(|def| match &def.kind {
                TypeKind::Union { variants } => Some(variants),
                _ => None,
            })
            .ok_or_else(|| GenError::new(format!("{} is not a union", contract.event)))?;
        items.push(item_type_def(&contract.event, variants, framing).map_err(GenError::new)?);
    }
    Generator::new(module, &mir, &items).generate()
}

struct Generator<'a> {
    module: &'a Module,
    mir: &'a MirModule,
    defs: Defs<'a>,
    items: &'a [uiharu_ir::TypeDef],
}

impl<'a> Generator<'a> {
    fn new(module: &'a Module, mir: &'a MirModule, items: &'a [uiharu_ir::TypeDef]) -> Self {
        let all_types = module
            .types
            .iter()
            .chain(module.imports.iter().flat_map(|import| import.types.iter()))
            .chain(items.iter());
        let defs = Defs::new(all_types, &mir.types);
        Self {
            module,
            mir,
            defs,
            items,
        }
    }

    fn decoder(&self) -> Result<&'a MirDecoder, GenError> {
        self.mir
            .decoder
            .as_ref()
            .ok_or_else(|| GenError::new("the module has no decoder"))
    }

    fn lower_event(&self) -> Option<String> {
        self.mir
            .decoder
            .as_ref()
            .and_then(|d| d.lower_event.clone())
    }

    fn io_type(&self) -> Result<String, GenError> {
        let dec = self.decoder()?;
        Ok(match dec.kind {
            DecoderKind::Logic => format!("LogicIo<{}>", dec.event_ty),
            DecoderKind::Stream => format!(
                "StreamIo<{}, {}>",
                dec.lower_event.as_deref().unwrap_or_default(),
                dec.event_ty
            ),
            DecoderKind::Bus => format!("BusIo<{}>", dec.event_ty),
        })
    }

    fn emit_env(&self) -> EmitEnv<'_> {
        EmitEnv {
            defs: &self.defs,
            state: self
                .mir
                .decoder
                .as_ref()
                .map_or(&[], |d| d.state.as_slice()),
            lower: self.lower_event(),
        }
    }

    fn generate(&self) -> Result<String, GenError> {
        let mut out = String::new();
        self.header(&mut out);
        self.imports(&mut out);
        for constant in &self.mir.consts {
            let value = match &constant.value {
                MirConstValue::Bool(b) => b.to_string(),
                MirConstValue::Int { value, width } => width.number(*value).to_string(),
                MirConstValue::Text(text) => plain_literal(text),
                MirConstValue::Enum {
                    enum_name,
                    variant_name,
                    ..
                } => format!(
                    "{enum_name}::{}",
                    self.defs.variant_name(enum_name, variant_name)
                ),
                MirConstValue::UnitVariant {
                    union_name,
                    variant_name,
                    ..
                } => format!(
                    "{union_name}::{}",
                    self.defs.variant_name(union_name, variant_name)
                ),
            };
            let _ = writeln!(
                out,
                "pub const {}: {} = {value};\n",
                constant.name,
                rust_ty(&constant.ty, None)
            );
        }
        let lower = self.lower_event();
        let config = self
            .mir
            .decoder
            .as_ref()
            .map_or("", |d| d.config_ty.as_str());
        out.push_str(&emit_types(
            &self.defs,
            &self.module.types,
            config,
            lower.as_deref(),
        ));
        for contract in &self.module.contracts {
            self.contract(&mut out, contract)?;
        }
        let env = self.emit_env();
        if self.mir.decoder.is_none() {
            for func in &self.mir.functions {
                out.push_str(&self.function(&env, func)?);
            }
            return Ok(out);
        }
        self.config(&mut out, &env)?;
        for func in &self.mir.functions {
            out.push_str(&self.function(&env, func)?);
        }
        self.node(&mut out)?;
        self.state(&mut out, &env)?;
        Ok(out)
    }

    fn header(&self, out: &mut String) {
        let (what, dir) = if self.mir.decoder.is_some() {
            ("decoder", "decoders")
        } else {
            ("contract", "contracts")
        };
        let _ = writeln!(
            out,
            "// SPDX-License-Identifier: Apache-2.0\n\n//! The `{}` {what}, generated by `uiharu-codegen` from `uiharu/dsl/ir/{}.json`; do not\n//! edit. The source is `uiharu/dsl/{dir}/{}.ts`.\n\n#![allow(\n    dead_code,\n    unused_imports,\n    unused_mut,\n    unused_variables,\n    unused_parens,\n    clippy::style,\n    clippy::complexity,\n    clippy::needless_return\n)]\n",
            self.module.name, self.module.name, self.module.name
        );
    }

    fn imports(&self, out: &mut String) {
        out.push_str("use std::sync::Arc;\n\nuse serde::{Deserialize, Serialize};\nuse uiharu_core::dsl::{\n    Batch, BusDecoder, BusIo, ConfigError, Cut, CutKind, Declared, Edge, Frame, Framed, Int,\n    LogicDecoder, LogicIo, Partial, Read, Received, StreamDecoder, StreamIo, Taken, Timed,\n    Transaction, mul_div, mul_div_ceil, required, run_bus, run_logic, run_stream,\n};\nuse uiharu_core::{\n    ChannelMask, EventSchema, InputRef, InputSpec, Io, Levels, LogicBlock, MAX_CHANNELS, Node,\n    NodeFuture, NodeId, NodeSpec, OutputRef, OutputSpec, Props, Provenance, Requires, SchemaId,\n    Tick, TickRange,\n};\n");
        for import in &self.module.imports {
            let mut names: Vec<String> = import.types.iter().map(|def| def.name.clone()).collect();
            if import.contract.framing.is_some() {
                names.push(format!("{}Item", import.contract.event));
            }
            if !names.is_empty() {
                let _ = writeln!(
                    out,
                    "use crate::{}::{{{}}};",
                    snake(&import.module),
                    names.join(", ")
                );
            }
        }
        out.push('\n');
    }

    fn contract(&self, out: &mut String, contract: &Contract) -> Result<(), GenError> {
        let _ = writeln!(
            out,
            "impl EventSchema for {} {{\n    const SCHEMA: SchemaId = SchemaId::new({}, {});\n}}\n",
            contract.event,
            plain_literal(&contract.schema.name),
            contract.schema.version
        );
        let Some(framing) = &contract.framing else {
            return Ok(());
        };
        let variants = match self.defs.get(&contract.event).map(|def| &def.kind) {
            Some(TypeKind::Union { variants }) => variants,
            _ => return Err(GenError::new(format!("{} is not a union", contract.event))),
        };
        let item_name = format!("{}Item", contract.event);
        let item = self
            .items
            .iter()
            .find(|def| def.name == item_name)
            .ok_or_else(|| GenError::new(format!("no item type for {}", contract.event)))?;
        let _ = writeln!(
            out,
            "/// One item of a frame of `{}`, as the cursor hands it out.",
            contract.schema.name
        );
        out.push_str(&emit_types(
            &self.defs,
            std::slice::from_ref(item),
            "",
            None,
        ));
        let begin_variant = variants
            .iter()
            .find(|variant| variant.name == framing.begin)
            .ok_or_else(|| GenError::new(format!("no variant {}", framing.begin)))?;
        let id_type = begin_variant
            .fields
            .iter()
            .find(|field| field.name == framing.id)
            .map(|field| MirTy::from_ir(&field.ty))
            .ok_or_else(|| {
                GenError::new(format!("{} has no field {}", framing.begin, framing.id))
            })?;
        let end_variant = variants
            .iter()
            .find(|variant| variant.name == framing.end)
            .ok_or_else(|| GenError::new(format!("no variant {}", framing.end)))?;
        let reason_field = end_variant
            .fields
            .iter()
            .find(|field| field.name == framing.reason)
            .ok_or_else(|| {
                GenError::new(format!("{} has no field {}", framing.end, framing.reason))
            })?;
        let reason_enum = match MirTy::from_ir(&reason_field.ty) {
            MirTy::Named(n) => n,
            _ => return Err(GenError::new("the reason is an enum")),
        };
        let _ = writeln!(
            out,
            "impl Framed for {} {{\n    type Id = {};\n    type Item = {item_name};\n\n    fn frame(&self) -> Frame<Self::Id, Self::Item> {{\n        match self {{",
            contract.event,
            rust_ty(&id_type, None)
        );
        let id = snake(&framing.id);
        let partial = framing.partial.as_deref().map(snake);
        let _ = writeln!(
            out,
            "            {}::{} {{ {id}, {} .. }} => Frame::Begin {{ id: *{id}, partial: {} }},",
            contract.event,
            self.defs.variant_name(&contract.event, &framing.begin),
            partial.as_ref().map_or(String::new(), |p| format!("{p},")),
            partial
                .as_ref()
                .map_or("false".to_owned(), |p| format!("*{p}"))
        );
        let single = framing.items.len() == 1;
        for kind in &framing.items {
            let variant = variants
                .iter()
                .find(|variant| &variant.name == kind)
                .ok_or_else(|| GenError::new(format!("no variant {kind}")))?;
            let fields: Vec<_> = variant
                .fields
                .iter()
                .filter(|field| field.name != framing.id)
                .collect();
            let binds: Vec<String> = fields.iter().map(|field| snake(&field.name)).collect();
            let inits: Vec<String> = fields
                .iter()
                .map(|field| {
                    let name = snake(&field.name);
                    if self.defs.is_copy(&MirTy::from_ir(&field.ty)) {
                        format!("{name}: *{name}")
                    } else {
                        format!("{name}: {name}.clone()")
                    }
                })
                .collect();
            let item = if single {
                format!("{item_name} {{ {} }}", inits.join(", "))
            } else if inits.is_empty() {
                format!("{item_name}::{}", self.defs.variant_name(&item_name, kind))
            } else {
                format!(
                    "{item_name}::{} {{ {} }}",
                    self.defs.variant_name(&item_name, kind),
                    inits.join(", ")
                )
            };
            let pattern = if binds.is_empty() {
                String::new()
            } else {
                format!(", {}", binds.join(", "))
            };
            let _ = writeln!(
                out,
                "            {}::{} {{ {id}{pattern} }} => Frame::Item {{ id: *{id}, item: {item} }},",
                contract.event,
                self.defs.variant_name(&contract.event, kind)
            );
        }
        let reason = snake(&framing.reason);
        let normal: Vec<String> = framing
            .normal
            .iter()
            .map(|value| {
                format!(
                    "{reason_enum}::{}",
                    self.defs.variant_name(&reason_enum, value)
                )
            })
            .collect();
        let _ = writeln!(
            out,
            "            {}::{} {{ {id}, {reason}, .. }} => Frame::End {{ id: *{id}, normal: matches!({reason}, {}) }},",
            contract.event,
            self.defs.variant_name(&contract.event, &framing.end),
            normal.join(" | ")
        );
        let others: Vec<&str> = variants
            .iter()
            .map(|variant| variant.name.as_str())
            .filter(|name| {
                *name != framing.begin
                    && *name != framing.end
                    && !framing.items.iter().any(|item| item == name)
            })
            .collect();
        if !others.is_empty() {
            return Err(GenError::new(format!(
                "{} has events outside its framing: {}",
                contract.event,
                others.join(", ")
            )));
        }
        out.push_str("        }\n    }\n");
        if let Some(unframed) = framing.unframed {
            let _ = writeln!(
                out,
                "\n    fn unframed() -> Option<Self::Id> {{\n        Some({unframed})\n    }}"
            );
        }
        out.push_str("}\n\n");
        Ok(())
    }

    fn config(&self, out: &mut String, env: &EmitEnv<'_>) -> Result<(), GenError> {
        let raw_config = &self
            .module
            .decoder
            .as_ref()
            .ok_or_else(|| GenError::new("the module has no decoder"))?
            .config;
        let dec = self.decoder()?;
        let fields = match self.defs.get(&dec.config_ty).map(|d| &d.kind) {
            Some(TypeKind::Record { fields }) => fields.as_slice(),
            _ => return Err(GenError::new(format!("{} is not a record", dec.config_ty))),
        };
        let defaults = raw_config
            .defaults
            .as_object()
            .ok_or_else(|| GenError::new("the defaults are an object"))?;
        let _ = writeln!(
            out,
            "impl Default for {} {{\n    fn default() -> Self {{\n        Self {{",
            dec.config_ty
        );
        for field in fields {
            let value = defaults
                .get(&field.name)
                .ok_or_else(|| GenError::new(format!("no default for {}", field.name)))?;
            let _ = writeln!(
                out,
                "            {}: {},",
                snake(&field.name),
                self.json_field_literal(value, field)?
            );
        }
        out.push_str("        }\n    }\n}\n\n");
        let _ = writeln!(out, "impl {} {{", dec.config_ty);
        out.push_str("    /// Checks the configuration.\n    pub fn validate(&self) -> Result<(), ConfigError> {\n");
        match &raw_config.validate {
            Some(function) => {
                let _ = writeln!(
                    out,
                    "        match {}(self) {{\n            Some(message) => Err(ConfigError(message)),\n            None => Ok(()),\n        }}",
                    snake(function)
                );
            }
            None => out.push_str("        Ok(())\n"),
        }
        out.push_str("    }\n\n");
        out.push_str("    /// What the decoder's output port declares.\n    pub fn props(&self) -> Props {\n        let config = self;\n        Props::new()");
        for prop in &dec.props {
            let code = Emitter::for_thunk(env, &prop.thunk, false).emit_thunk_expr(&prop.thunk);
            let _ = write!(
                out,
                "\n            .with({}, {})",
                plain_literal(&prop.key),
                self.prop_value(&code, &prop.thunk.ret)?
            );
        }
        out.push_str("\n    }\n\n");
        out.push_str("    /// What the decoder's input requires of the output it reads.\n    pub fn requires(&self) -> Requires {\n        let config = self;\n        Requires::new()");
        for require in &dec.requires {
            let values: Vec<(String, &MirTy)> = require
                .values
                .iter()
                .map(|thunk| {
                    let code = Emitter::for_thunk(env, thunk, false).emit_thunk_expr(thunk);
                    (code, &thunk.ret)
                })
                .collect();
            let key = plain_literal(&require.key);
            match require.kind {
                RequireKind::AtLeast | RequireKind::AtMost => {
                    let method = if require.kind == RequireKind::AtLeast {
                        "at_least"
                    } else {
                        "at_most"
                    };
                    let (code, ty) = values.first().ok_or_else(|| GenError::new("a bound"))?;
                    let _ = write!(out, "\n            .{method}({key}, {})", to_i64(code, ty)?);
                }
                RequireKind::Within => {
                    let (min, max) = (
                        values.first().ok_or_else(|| GenError::new("a bound"))?,
                        values.get(1).ok_or_else(|| GenError::new("a bound"))?,
                    );
                    let _ = write!(
                        out,
                        "\n            .within({key}, {}, {})",
                        to_i64(&min.0, min.1)?,
                        to_i64(&max.0, max.1)?
                    );
                }
                RequireKind::Equals => {
                    let (code, ty) = values.first().ok_or_else(|| GenError::new("a value"))?;
                    let _ = write!(
                        out,
                        "\n            .equals({key}, {})",
                        self.prop_value(code, ty)?
                    );
                }
                RequireKind::OneOf => {
                    let items: Vec<String> = values
                        .iter()
                        .map(|(code, ty)| self.prop_value(code, ty))
                        .collect::<Result<_, _>>()?;
                    let _ = write!(out, "\n            .one_of({key}, [{}])", items.join(", "));
                }
            }
        }
        out.push_str("\n    }\n}\n\n");
        Ok(())
    }

    fn prop_value(&self, code: &str, ty: &MirTy) -> Result<String, GenError> {
        match ty {
            MirTy::Bool => Ok(code.to_owned()),
            MirTy::IntLit => Ok(format!("({code} as i64)")),
            MirTy::Text => Ok(format!("{code}.as_str()")),
            MirTy::Named(name) if self.defs.is_enum(name) => Ok(format!("{code}.name()")),
            MirTy::Named(name) if self.defs.is_numeric_enum(name) => {
                Ok(format!("i64::try_from({code}.value()).unwrap_or(i64::MAX)"))
            }
            ty if ty.is_int() => to_i64(code, ty),
            other => Err(GenError::new(format!(
                "a {} is not a property value",
                other.describe()
            ))),
        }
    }

    fn json_field_literal(
        &self,
        value: &serde_json::Value,
        field: &uiharu_ir::Field,
    ) -> Result<String, GenError> {
        if field.json == Some(uiharu_ir::FieldJson::HexU64) {
            let number = value
                .as_u64()
                .or_else(|| {
                    value.as_str().and_then(|text| {
                        let digits = text
                            .strip_prefix("0x")
                            .or_else(|| text.strip_prefix("0X"))
                            .unwrap_or(text);
                        u64::from_str_radix(digits, 16).ok()
                    })
                })
                .ok_or_else(|| GenError::new(format!("{value} is not a hexadecimal u64")))?;
            return Ok(number.to_string());
        }
        self.json_literal(value, &MirTy::from_ir(&field.ty))
    }

    fn json_literal(&self, value: &serde_json::Value, ty: &MirTy) -> Result<String, GenError> {
        match (value, ty) {
            (serde_json::Value::Null, MirTy::Option(_)) => Ok("None".into()),
            (value, MirTy::Option(inner)) => {
                Ok(format!("Some({})", self.json_literal(value, inner)?))
            }
            (serde_json::Value::Bool(b), MirTy::Bool) => Ok(b.to_string()),
            (serde_json::Value::Number(n), MirTy::Int(w)) => {
                let number = n
                    .as_i128()
                    .ok_or_else(|| GenError::new(format!("{n} is not an integer")))?;
                if !w.fits(number) {
                    return Err(GenError::new(format!(
                        "{n} is out of range for {}",
                        w.name()
                    )));
                }
                Ok(number.to_string())
            }
            (serde_json::Value::String(text), MirTy::Named(name)) if self.defs.is_enum(name) => {
                let Some(TypeKind::Enum { variants }) = self.defs.get(name).map(|def| &def.kind)
                else {
                    unreachable!()
                };
                if !variants.iter().any(|variant| &variant.0 == text) {
                    return Err(GenError::new(format!("{name} has no variant {text}")));
                }
                Ok(format!("{name}::{}", self.defs.variant_name(name, text)))
            }
            (serde_json::Value::Number(number), MirTy::Named(name))
                if self.defs.is_numeric_enum(name) =>
            {
                let Some(TypeKind::NumericEnum { variants }) =
                    self.defs.get(name).map(|def| &def.kind)
                else {
                    unreachable!()
                };
                let variant = variants
                    .iter()
                    .find(|variant| Some(variant.value) == number.as_u64())
                    .ok_or_else(|| GenError::new(format!("{number} is not a value of {name}")))?;
                Ok(format!(
                    "{name}::{}",
                    self.defs.variant_name(name, &variant.name)
                ))
            }
            (value, MirTy::Named(name)) if self.defs.is_external_enum(name) => {
                let Some(TypeKind::ExternalEnum { variants }) =
                    self.defs.get(name).map(|def| &def.kind)
                else {
                    unreachable!()
                };
                let (kind, payload) = match value {
                    serde_json::Value::String(kind) => (kind, None),
                    serde_json::Value::Object(object) if object.len() == 1 => {
                        let (kind, payload) = object.iter().next().expect("one key");
                        (kind, Some(payload))
                    }
                    _ => {
                        return Err(GenError::new(format!(
                            "{value} is not an externally tagged {name}"
                        )));
                    }
                };
                let variant = variants
                    .iter()
                    .find(|variant| &variant.name == kind)
                    .ok_or_else(|| GenError::new(format!("{name} has no variant {kind}")))?;
                let rust = format!("{name}::{}", self.defs.variant_name(name, kind));
                match (&variant.payload, payload) {
                    (None, None | Some(serde_json::Value::Null)) => Ok(rust),
                    (Some(ty), Some(payload)) => Ok(format!(
                        "{rust}({})",
                        self.json_literal(payload, &MirTy::from_ir(ty))?
                    )),
                    _ => Err(GenError::new(format!(
                        "{value} has the wrong payload for {name}::{kind}"
                    ))),
                }
            }
            (serde_json::Value::String(text), MirTy::Text) => {
                Ok(format!("String::from({})", plain_literal(text)))
            }
            (serde_json::Value::Array(items), MirTy::Array(item, _)) => {
                let items: Vec<String> = items
                    .iter()
                    .map(|value| self.json_literal(value, item))
                    .collect::<Result<_, _>>()?;
                Ok(format!("vec![{}]", items.join(", ")))
            }
            (serde_json::Value::Array(items), MirTy::FixedArray(item, length)) => {
                if items.len() != *length as usize {
                    return Err(GenError::new(format!(
                        "a fixed array needs exactly {length} items"
                    )));
                }
                let items = items
                    .iter()
                    .map(|value| self.json_literal(value, item))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!("[{}]", items.join(", ")))
            }
            (serde_json::Value::Object(object), MirTy::Named(name)) => {
                let fields = match self.defs.get(name).map(|d| &d.kind) {
                    Some(TypeKind::Record { fields }) => fields.as_slice(),
                    _ => return Err(GenError::new(format!("{name} is not a record"))),
                };
                if object.len() != fields.len() {
                    return Err(GenError::new(format!(
                        "{name} has the wrong default fields"
                    )));
                }
                let fields = fields
                    .iter()
                    .map(|field| {
                        let value = object
                            .get(&field.name)
                            .or_else(|| object.get(&snake(&field.name)))
                            .ok_or_else(|| GenError::new(format!("{name} needs {}", field.name)))?;
                        Ok(format!(
                            "{}: {}",
                            snake(&field.name),
                            self.json_field_literal(value, field)?
                        ))
                    })
                    .collect::<Result<Vec<_>, GenError>>()?;
                Ok(format!("{name} {{ {} }}", fields.join(", ")))
            }
            (value, ty) => Err(GenError::new(format!("{value} is not a {}", ty.describe()))),
        }
    }

    fn function(&self, env: &EmitEnv<'_>, func: &MirFunction) -> Result<String, GenError> {
        let lower = self.lower_event();
        let mut params: Vec<String> = Vec::new();
        if func.is_method {
            params.push(if func.mutates {
                "&mut self".into()
            } else {
                "&self".into()
            });
            if func.is_async {
                params.push(format!("io: &mut {}", self.io_type()?));
            }
        }
        for param in &func.params {
            let name = snake(&func.locals[param.local.0 as usize].unique_name);
            let ty = if param.ty == MirTy::Cursor {
                format!(
                    "&mut Transaction<'_, {}>",
                    lower.clone().unwrap_or_default()
                )
            } else {
                match param.mode {
                    PassMode::ByMutRef => {
                        format!("&mut {}", rust_ty(&param.ty, lower.as_deref()))
                    }
                    PassMode::ByRef => format!("&{}", rust_ty(&param.ty, lower.as_deref())),
                    PassMode::ByValue => rust_ty(&param.ty, lower.as_deref()),
                }
            };
            params.push(format!("{name}: {ty}"));
        }
        let ret = match (&func.ret, func.is_async) {
            (MirTy::Unit, true) => " -> Result<(), Cut>".to_owned(),
            (ty, true) => format!(" -> Result<{}, Cut>", rust_ty(ty, lower.as_deref())),
            (MirTy::Unit, false) => String::new(),
            (ty, false) => format!(" -> {}", rust_ty(ty, lower.as_deref())),
        };
        let body = Emitter::for_function(env, func).emit_function(func);
        let is_async = if func.is_async { "async " } else { "" };
        let visibility = if func.is_method { "" } else { "pub " };
        Ok(format!(
            "{visibility}{is_async}fn {}({}){ret} {{\n{body}}}\n\n",
            snake(&func.name),
            params.join(", ")
        ))
    }

    fn node(&self, out: &mut String) -> Result<(), GenError> {
        let dec = self.decoder()?;
        let name = pascal(&self.module.name);
        let config = &dec.config_ty;
        let event = &dec.event_ty;
        let (input_ty, input_port) = match dec.kind {
            DecoderKind::Logic => ("Arc<LogicBlock>".to_owned(), "logic"),
            DecoderKind::Stream | DecoderKind::Bus => {
                (dec.lower_event.clone().unwrap_or_default(), "bus")
            }
        };
        let _ = writeln!(
            out,
            "/// The `{}` decoder node.\n#[derive(Clone, Debug, PartialEq, Eq)]\npub struct {name} {{\n    config: {config},\n}}\n\nimpl {name} {{\n    /// A decoder for `config`.\n    pub fn new(config: {config}) -> Result<Self, ConfigError> {{\n        config.validate()?;\n        Ok(Self {{ config }})\n    }}\n\n    /// The configuration.\n    pub fn config(&self) -> &{config} {{\n        &self.config\n    }}\n\n    /// The input of the decoder added as `node`.\n    pub fn input(node: NodeId) -> InputRef<{input_ty}> {{\n        InputRef::of_node(node, 0)\n    }}\n\n    /// The event output of the decoder added as `node`.\n    pub fn events(node: NodeId) -> OutputRef<{event}> {{\n        OutputRef::of_node(node, 0)\n    }}\n}}\n",
            self.module.name
        );
        let run = match dec.kind {
            DecoderKind::Logic => "run_logic(state, io.signal(0), io.output(0))",
            DecoderKind::Stream => "run_stream(state, io.input(0), io.output(0))",
            DecoderKind::Bus => "run_bus(state, io.input(0), io.output(0))",
        };
        let _ = writeln!(
            out,
            "impl Node for {name} {{\n    fn spec(&self) -> NodeSpec {{\n        NodeSpec {{\n            name: {}.into(),\n            inputs: vec![InputSpec::new::<{input_ty}>({}, self.config.requires())],\n            outputs: vec![OutputSpec::new::<{event}>(\"events\", self.config.props())],\n        }}\n    }}\n\n    fn start(self: Box<Self>, mut io: Io) -> NodeFuture {{\n        let rate = io.time_base().map_or(0, |base| base.rate_hz);\n        let state = State::new(self.config, rate);\n        Box::pin({run})\n    }}\n}}\n",
            plain_literal(&self.module.name),
            plain_literal(input_port)
        );
        Ok(())
    }

    fn state(&self, out: &mut String, env: &EmitEnv<'_>) -> Result<(), GenError> {
        let dec = self.decoder()?;
        let lower = self.lower_event();
        let config = &dec.config_ty;
        out.push_str("/// The decoder's state: its configuration, the source's rate and its fields.\nstruct State {\n");
        let _ = writeln!(out, "    config: {config},\n    rate: u64,");
        for field in &dec.state {
            let _ = writeln!(
                out,
                "    {}: {},",
                snake(&field.name),
                rust_ty(&field.ty, lower.as_deref())
            );
        }
        out.push_str("}\n\nimpl State {\n");
        let _ = writeln!(out, "    fn new(config: {config}, rate: u64) -> Self {{");
        let mut names = vec!["config".to_owned(), "rate".to_owned()];
        for field in &dec.state {
            let code = Emitter::for_thunk(env, &field.init, true).emit_thunk_expr(&field.init);
            let _ = writeln!(
                out,
                "        let {}: {} = {code};",
                snake(&field.name),
                rust_ty(&field.ty, lower.as_deref())
            );
            names.push(snake(&field.name));
        }
        let _ = writeln!(out, "        Self {{ {} }}\n    }}\n", names.join(", "));
        if !dec.methods.iter().any(|method| method.name == "hold") {
            out.push_str("    fn hold(&self) -> Option<u64> {\n        None\n    }\n\n");
        }
        for method in &dec.methods {
            let text = self.function(env, method)?;
            for line in text.lines() {
                if line.is_empty() {
                    out.push('\n');
                } else {
                    let _ = writeln!(out, "    {line}");
                }
            }
        }
        out.push_str("}\n\n");
        self.trait_impl(out)
    }

    fn trait_impl(&self, out: &mut String) -> Result<(), GenError> {
        let dec = self.decoder()?;
        let io = self.io_type()?;
        let event = &dec.event_ty;
        let has = |name: &str| dec.methods.iter().find(|m| m.name == name);
        let hook = |name: &str, rust_name: &str, params: &str, args: &str| -> String {
            match has(name) {
                Some(m) if m.is_async => format!(
                    "    async fn {rust_name}(&mut self, io: &mut {io}, {params}) {{\n        let _ = State::{rust_name}(self, io, {args}).await;\n    }}\n\n"
                ),
                Some(_) => format!(
                    "    async fn {rust_name}(&mut self, io: &mut {io}, {params}) {{\n        State::{rust_name}(self, {args});\n    }}\n\n"
                ),
                None => format!(
                    "    async fn {rust_name}(&mut self, _io: &mut {io}, _{params}) {{}}\n\n"
                ),
            }
        };
        let hooks = hook("onGap", "on_gap", "range: TickRange", "range")
            + &hook("onEnd", "on_end", "tick: u64", "tick")
            + &hook("onProgress", "on_progress", "tick: u64", "tick");
        match dec.kind {
            DecoderKind::Logic => {
                let _ = write!(
                    out,
                    "impl LogicDecoder for State {{\n    type Event = {event};\n\n    fn hold(&self) -> Option<u64> {{\n        State::hold(self)\n    }}\n\n    async fn run(&mut self, io: &mut {io}) -> Result<(), Cut> {{\n        State::run(self, io).await\n    }}\n\n{hooks}}}\n"
                );
            }
            DecoderKind::Stream => {
                let lower = dec.lower_event.clone().unwrap_or_default();
                let _ = write!(
                    out,
                    "impl StreamDecoder for State {{\n    type Lower = {lower};\n    type Event = {event};\n\n    fn hold(&self) -> Option<u64> {{\n        State::hold(self)\n    }}\n\n    async fn run(&mut self, io: &mut {io}) -> Result<(), Cut> {{\n        State::run(self, io).await\n    }}\n\n{hooks}}}\n"
                );
            }
            DecoderKind::Bus => {
                let lower = dec.lower_event.clone().unwrap_or_default();
                let recovery = dec
                    .recovery
                    .as_ref()
                    .ok_or_else(|| GenError::new("a bus decoder has a recovery"))?;
                let partial = match dec.partial {
                    uiharu_ir::Partial::Read => "Partial::Read",
                    uiharu_ir::Partial::Drain => "Partial::Drain",
                };
                let reason = &recovery.reason;
                let _ = write!(
                    out,
                    "impl BusDecoder for State {{\n    type Lower = {lower};\n    type Framer = Declared<{lower}>;\n    type Event = {event};\n\n    const PARTIAL: Partial = {partial};\n\n    fn framer(&self) -> Declared<{lower}> {{\n        Declared::new()\n    }}\n\n    fn hold(&self) -> Option<u64> {{\n        State::hold(self)\n    }}\n\n    async fn transaction(&mut self, io: &mut {io}, tx: &mut Transaction<'_, {lower}>) -> Result<(), Cut> {{\n        State::transaction(self, io, tx).await\n    }}\n\n    async fn recover(&mut self, io: &mut {io}, cut: CutKind, at: Provenance) {{\n        let reason = match cut {{\n            CutKind::Incomplete => {reason}::{},\n            CutKind::Truncated => {reason}::{},\n            CutKind::Missing => {reason}::{},\n            CutKind::Gap => {reason}::{},\n            CutKind::End => {reason}::{},\n        }};\n        let _ = State::recover(self, io, reason, at).await;\n    }}\n\n{hooks}}}\n",
                    self.defs.variant_name(reason, &recovery.incomplete),
                    self.defs.variant_name(reason, &recovery.truncated),
                    self.defs.variant_name(reason, &recovery.missing),
                    self.defs.variant_name(reason, &recovery.gap),
                    self.defs.variant_name(reason, &recovery.end)
                );
            }
        }
        Ok(())
    }
}

fn to_i64(code: &str, ty: &MirTy) -> Result<String, GenError> {
    match ty {
        MirTy::Int(uiharu_ir::mir::IntWidth::W64) => {
            Ok(format!("i64::try_from({code}).unwrap_or(i64::MAX)"))
        }
        MirTy::Int(uiharu_ir::mir::IntWidth::I64) => Ok(code.to_owned()),
        MirTy::Int(_) => Ok(format!("i64::from({code})")),
        MirTy::IntLit | MirTy::NegLit => Ok(format!("({code} as i64)")),
        other => Err(GenError::new(format!(
            "a {} is not an integer",
            other.describe()
        ))),
    }
}
