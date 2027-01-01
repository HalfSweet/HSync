// SPDX-License-Identifier: Apache-2.0

//! Thin mechanical Rust emitter over [`uiharu_ir::mir`].
//!
//! All integer widths, implicit widenings/truncations, option wrappings and `await`
//! linearizations have already been resolved by `uiharu_ir::mir::lower`. This pass formats
//! MIR statements and expressions directly into structured Rust without speculative type
//! probing or string-based `.await` hoisting.

use uiharu_ir::mir::{
    FormatDisplay, IntWidth, LocalId, MirArithOp, MirCallArg, MirCmpOp, MirExpr, MirExprKind,
    MirFormatPart, MirFunction, MirIntrinsic, MirLocal, MirLogicOp, MirOp, MirPattern,
    MirPatternValue, MirPlace, MirPlaceBase, MirProj, MirStateField, MirStmt, MirThunk, MirTy,
    PassMode,
};

use crate::names::{plain_literal, snake, string_literal};
use crate::types::{Defs, rust_ty};

/// Context shared across all function and thunk emitters in a module.
pub struct EmitEnv<'a> {
    pub defs: &'a Defs<'a>,
    pub state: &'a [MirStateField],
    pub lower: Option<String>,
}

/// Emitted expression paired with whether it currently evaluates to a reference (`&` / `&mut`).
struct Emitted {
    code: String,
    is_ref: bool,
}

impl Emitted {
    fn val(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            is_ref: false,
        }
    }

    fn deref(&self) -> String {
        if self.is_ref {
            format!("(*{})", self.code)
        } else {
            self.code.clone()
        }
    }
}

/// Emits one MIR function or thunk body.
pub struct Emitter<'a> {
    env: &'a EmitEnv<'a>,
    locals: &'a [MirLocal],
    in_new: bool,
    returns_result: bool,
    indent: usize,
}

impl<'a> Emitter<'a> {
    pub fn for_function(env: &'a EmitEnv<'a>, func: &'a MirFunction) -> Self {
        Self {
            env,
            locals: &func.locals,
            in_new: false,
            returns_result: func.is_async,
            indent: 1,
        }
    }

    pub fn for_thunk(env: &'a EmitEnv<'a>, thunk: &'a MirThunk, in_new: bool) -> Self {
        Self {
            env,
            locals: &thunk.locals,
            in_new,
            returns_result: false,
            indent: 1,
        }
    }

    pub fn emit_function(&mut self, func: &MirFunction) -> String {
        let mut out = String::new();
        self.emit_stmts(&mut out, &func.body);
        if func.is_async && can_fall_through(&func.body) {
            self.line(&mut out, "Ok(())");
        }
        out
    }

    pub fn emit_thunk_expr(&self, thunk: &MirThunk) -> String {
        self.emit_expr(&thunk.expr).deref()
    }

    fn local(&self, id: LocalId) -> &'a MirLocal {
        &self.locals[id.0 as usize]
    }

    fn local_ident(&self, id: LocalId) -> String {
        snake(&self.local(id).unique_name)
    }

    fn state_ident(&self, id: uiharu_ir::mir::StateId) -> String {
        let name = snake(&self.env.state[id.0 as usize].name);
        if self.in_new {
            name
        } else {
            format!("self.{name}")
        }
    }

    fn line(&self, out: &mut String, text: &str) {
        for _ in 0..self.indent {
            out.push_str("    ");
        }
        out.push_str(text);
        out.push('\n');
    }

    fn nested(&mut self, stmts: &[MirStmt]) -> String {
        self.indent += 1;
        let mut out = String::new();
        self.emit_stmts(&mut out, stmts);
        self.indent -= 1;
        out
    }

    fn emit_stmts(&mut self, out: &mut String, stmts: &[MirStmt]) {
        for stmt in stmts {
            self.emit_stmt(out, stmt);
        }
    }

    fn emit_stmt(&mut self, out: &mut String, stmt: &MirStmt) {
        match stmt {
            MirStmt::Let { id, value } => {
                let loc = self.local(*id);
                let mutability = if loc.mutable { "mut " } else { "" };
                let ty = rust_ty(&loc.ty, self.env.lower.as_deref());
                let code = self.emit_expr(value).deref();
                self.line(
                    out,
                    &format!("let {mutability}{}: {ty} = {code};", self.local_ident(*id)),
                );
            }
            MirStmt::LetUninit { id } => {
                let loc = self.local(*id);
                let ty = rust_ty(&loc.ty, self.env.lower.as_deref());
                self.line(out, &format!("let {}: {ty};", self.local_ident(*id)));
            }
            MirStmt::LetRef { id, place } => {
                let place_code = self.emit_place(place).code;
                self.line(
                    out,
                    &format!("let {} = &mut {place_code};", self.local_ident(*id)),
                );
            }
            MirStmt::Assign {
                target,
                op,
                width,
                value,
            } => {
                let place = self.emit_place(target);
                let rhs = self.emit_expr(value).deref();
                let assigned = match (op, width) {
                    (None, _) => rhs,
                    (Some(arith), Some(w)) => emit_arith(*arith, *w, &place.deref(), &rhs),
                    (Some(_), None) => unreachable!("compound assignment has resolved width"),
                };
                self.line(out, &format!("{} = {assigned};", place.code));
            }
            MirStmt::BatchPush { target, item, at } => {
                let p = self.emit_place(target).code;
                let item = self.emit_expr(item).deref();
                let at = self.emit_expr(at).deref();
                self.line(out, &format!("{p}.push({item}, {at});"));
            }
            MirStmt::BatchClear { target } => {
                let p = self.emit_place(target).code;
                self.line(out, &format!("{p}.clear();"));
            }
            MirStmt::BufSet { target, at, value } => {
                let p = self.emit_place(target).code;
                let at = self.emit_expr(at).deref();
                let val = self.emit_expr(value).deref();
                self.line(out, &format!("{p}[({at}) as usize] = {val};"));
            }
            MirStmt::BufFill { target, value } => {
                let p = self.emit_place(target).code;
                let val = self.emit_expr(value).deref();
                self.line(out, &format!("{p}.fill({val});"));
            }
            MirStmt::Await { dst, op } => {
                let op_code = self.emit_op(op);
                match dst {
                    Some(id) => {
                        let loc = self.local(*id);
                        let mutability = if loc.mutable { "mut " } else { "" };
                        let ty = rust_ty(&loc.ty, self.env.lower.as_deref());
                        self.line(
                            out,
                            &format!(
                                "let {mutability}{}: {ty} = {op_code};",
                                self.local_ident(*id)
                            ),
                        );
                    }
                    None => self.line(out, &format!("{op_code};")),
                }
            }
            MirStmt::If {
                cond,
                then,
                otherwise,
            } => {
                let c = self.emit_expr(cond).deref();
                let then_body = self.nested(then);
                self.line(out, &format!("if {c} {{"));
                out.push_str(&then_body);
                if otherwise.is_empty() {
                    self.line(out, "}");
                } else {
                    let else_body = self.nested(otherwise);
                    self.line(out, "} else {");
                    out.push_str(&else_body);
                    self.line(out, "}");
                }
            }
            MirStmt::IfSome {
                value,
                borrow_place,
                bind,
                then,
                otherwise,
            } => {
                let subject = match borrow_place {
                    Some(place) => format!("{}.as_mut()", self.emit_place(place).code),
                    None => self.emit_expr(value).code,
                };
                let bind_name = self.local_ident(*bind);
                let then_body = self.nested(then);
                self.line(out, &format!("if let Some({bind_name}) = {subject} {{"));
                out.push_str(&then_body);
                if otherwise.is_empty() {
                    self.line(out, "}");
                } else {
                    let else_body = self.nested(otherwise);
                    self.line(out, "} else {");
                    out.push_str(&else_body);
                    self.line(out, "}");
                }
            }
            MirStmt::LetSome {
                value,
                borrow_place,
                bind,
                otherwise,
            } => {
                let subject = match borrow_place {
                    Some(place) => format!("{}.as_mut()", self.emit_place(place).code),
                    None => self.emit_expr(value).code,
                };
                let bind_name = self.local_ident(*bind);
                let else_body = self.nested(otherwise);
                self.line(out, &format!("let Some({bind_name}) = {subject} else {{"));
                out.push_str(&else_body);
                self.line(out, "};");
            }
            MirStmt::Match {
                value,
                exhaustive,
                arms,
            } => {
                let val = self.emit_expr(value);
                let subject = if self.env.defs.is_copy(&value.ty) {
                    val.deref()
                } else {
                    format!("{}.clone()", val.code)
                };
                let union_name = match &value.ty {
                    MirTy::Named(n) => n.as_str(),
                    MirTy::Timed => "Timed",
                    _ => "",
                };
                self.line(out, &format!("match {subject} {{"));
                for arm in arms {
                    let pat = self.emit_pattern(&arm.pattern, union_name);
                    let arm_body = self.nested(&arm.body);
                    self.line(out, &format!("{pat} => {{"));
                    out.push_str(&arm_body);
                    self.line(out, "}");
                }
                if !*exhaustive {
                    self.line(out, "_ => {},");
                }
                self.line(out, "}");
            }
            MirStmt::Block { label, body } => {
                let inner = self.nested(body);
                self.line(out, &format!("{}{{", label_prefix(label)));
                out.push_str(&inner);
                self.line(out, "}");
            }
            MirStmt::Loop { label, body } => {
                let inner = self.nested(body);
                self.line(out, &format!("{}loop {{", label_prefix(label)));
                out.push_str(&inner);
                self.line(out, "}");
            }
            MirStmt::While { label, cond, body } => {
                let c = self.emit_expr(cond).deref();
                let inner = self.nested(body);
                self.line(out, &format!("{}while {c} {{", label_prefix(label)));
                out.push_str(&inner);
                self.line(out, "}");
            }
            MirStmt::ForRange {
                label,
                var,
                width: _,
                from,
                to,
                inclusive,
                body,
            } => {
                let from = self.emit_expr(from).deref();
                let to = self.emit_expr(to).deref();
                let dots = if *inclusive { "..=" } else { ".." };
                let var_name = self.local_ident(*var);
                let inner = self.nested(body);
                self.line(
                    out,
                    &format!(
                        "{}for {var_name} in {from}{dots}{to} {{",
                        label_prefix(label)
                    ),
                );
                out.push_str(&inner);
                self.line(out, "}");
            }
            MirStmt::ForEach {
                label,
                var,
                array,
                body,
                ..
            } => {
                let arr = self.emit_expr(array).code;
                let var_name = self.local_ident(*var);
                let inner = self.nested(body);
                self.line(
                    out,
                    &format!("{}for {var_name} in {arr} {{", label_prefix(label)),
                );
                out.push_str(&inner);
                self.line(out, "}");
            }
            MirStmt::Break { label } => {
                self.line(out, &format!("break{};", label_suffix(label)));
            }
            MirStmt::Continue { label } => {
                self.line(out, &format!("continue{};", label_suffix(label)));
            }
            MirStmt::Return { value } => {
                let code = value
                    .as_ref()
                    .map_or_else(|| "()".into(), |v| self.emit_expr(v).deref());
                if self.returns_result {
                    self.line(out, &format!("return Ok({code});"));
                } else if code == "()" {
                    self.line(out, "return;");
                } else {
                    self.line(out, &format!("return {code};"));
                }
            }
            MirStmt::Expr { expr } => {
                if matches!(expr.kind, MirExprKind::None) && expr.ty == MirTy::Unit {
                    return;
                }
                let code = self.emit_expr(expr).code;
                self.line(out, &format!("{code};"));
            }
        }
    }

    fn emit_pattern(&self, pattern: &MirPattern, union_name: &str) -> String {
        match pattern {
            MirPattern::Variant {
                variant_name,
                external,
                binds,
                ..
            } => {
                let rust_variant = self.env.defs.variant_name(union_name, variant_name);
                let has_fields = if union_name == "Timed" {
                    true
                } else {
                    self.env
                        .defs
                        .table
                        .variant(union_name, variant_name)
                        .is_some_and(|(_, v)| !v.fields.is_empty())
                };
                if !has_fields {
                    format!("{union_name}::{rust_variant}")
                } else if *external {
                    let payload = binds
                        .iter()
                        .find(|(_, f, _)| f == "value")
                        .map(|(_, _, id)| self.local_ident(*id))
                        .unwrap_or_else(|| "_".into());
                    format!("{union_name}::{rust_variant}({payload})")
                } else {
                    let mut parts: Vec<String> = binds
                        .iter()
                        .map(|(_, field, id)| pattern_field(field, &self.local_ident(*id)))
                        .collect();
                    parts.push("..".into());
                    format!("{union_name}::{rust_variant} {{ {} }}", parts.join(", "))
                }
            }
            MirPattern::Values(values) => values
                .iter()
                .map(|v| match v {
                    MirPatternValue::Bool(b) => b.to_string(),
                    MirPatternValue::Int { value, width } => width.number(*value).to_string(),
                    MirPatternValue::Enum {
                        enum_name,
                        variant_name,
                        ..
                    } => format!(
                        "{enum_name}::{}",
                        self.env.defs.variant_name(enum_name, variant_name)
                    ),
                })
                .collect::<Vec<_>>()
                .join(" | "),
            MirPattern::Default => "_".into(),
        }
    }

    fn emit_place(&self, place: &MirPlace) -> Emitted {
        let (mut code, mut is_ref) = match place.base {
            MirPlaceBase::Local(id) => (self.local_ident(id), self.local(id).is_ref),
            MirPlaceBase::State(id) => (self.state_ident(id), false),
        };
        let mut cur_ty = match place.base {
            MirPlaceBase::Local(id) => self.local(id).ty.clone(),
            MirPlaceBase::State(id) => self.env.state[id.0 as usize].ty.clone(),
        };
        for proj in &place.projections {
            match proj {
                MirProj::Field { name, ty, .. } => {
                    code = emit_field_access(&cur_ty, &code, name);
                    cur_ty = ty.clone();
                    is_ref = false;
                }
                MirProj::Index { at, item_ty } => {
                    let idx = self.emit_expr(at).deref();
                    code = format!("{code}[({idx}) as usize]");
                    cur_ty = item_ty.clone();
                    is_ref = false;
                }
            }
        }
        Emitted { code, is_ref }
    }

    fn emit_expr(&self, expr: &MirExpr) -> Emitted {
        match &expr.kind {
            MirExprKind::LitBool(b) => Emitted::val(b.to_string()),
            MirExprKind::LitInt { value, width } => Emitted::val(int_literal(*value, *width)),
            MirExprKind::LitText(text) => {
                Emitted::val(format!("String::from({})", plain_literal(text)))
            }
            MirExprKind::Const { name, .. } => Emitted::val(name.clone()),
            MirExprKind::Format { parts } => {
                let mut fmt = String::new();
                let mut args = Vec::new();
                for part in parts {
                    match part {
                        MirFormatPart::Text(text) => {
                            let lit = string_literal(text);
                            fmt.push_str(&lit[1..lit.len() - 1]);
                        }
                        MirFormatPart::Value { expr, display } => {
                            fmt.push_str("{}");
                            let val = self.emit_expr(expr).deref();
                            let code = match display {
                                FormatDisplay::NumericEnum(_) => format!("{val}.value()"),
                                FormatDisplay::TextEnum(_) => format!("{val}.name()"),
                                FormatDisplay::Plain => val,
                            };
                            args.push(code);
                        }
                    }
                }
                if args.is_empty() {
                    Emitted::val(format!("String::from(\"{fmt}\")"))
                } else {
                    Emitted::val(format!("format!(\"{fmt}\", {})", args.join(", ")))
                }
            }
            MirExprKind::None => Emitted::val("None"),
            MirExprKind::WrapSome(inner) => {
                Emitted::val(format!("Some({})", self.emit_expr(inner).deref()))
            }
            MirExprKind::OptionWiden { value, to, .. } => {
                let v = self.emit_expr(value).deref();
                Emitted::val(format!("{v}.map({}::from)", to.name()))
            }
            MirExprKind::IntWiden { value, to, .. } => {
                let v = self.emit_expr(value).deref();
                Emitted::val(format!("{}::from({v})", to.name()))
            }
            MirExprKind::IntTrunc { value, to, .. } => {
                let v = self.emit_expr(value).deref();
                Emitted::val(format!("({v} as {})", to.name()))
            }
            MirExprKind::Local(id) => Emitted {
                code: self.local_ident(*id),
                is_ref: self.local(*id).is_ref,
            },
            MirExprKind::Config => Emitted::val(if self.in_new {
                "config".to_owned()
            } else {
                "self.config".to_owned()
            }),
            MirExprKind::Rate => Emitted::val(if self.in_new {
                "rate".to_owned()
            } else {
                "self.rate".to_owned()
            }),
            MirExprKind::State(id) => Emitted::val(self.state_ident(*id)),
            MirExprKind::Field { of, name, .. } => {
                let base = self.emit_expr(of);
                Emitted::val(emit_field_access(&of.ty, &base.code, name))
            }
            MirExprKind::Index { of, at } | MirExprKind::BufGet { buf: of, at } => {
                let base = self.emit_expr(of).code;
                let idx = self.emit_expr(at).deref();
                Emitted::val(format!("{base}[({idx}) as usize]"))
            }
            MirExprKind::BufLength { length, .. } => Emitted::val(format!("{length}u32")),
            MirExprKind::UnaryNot(v) => Emitted::val(format!("(!{})", self.emit_expr(v).deref())),
            MirExprKind::BitNot { value, .. } => {
                Emitted::val(format!("(!{})", self.emit_expr(value).deref()))
            }
            MirExprKind::Arith {
                op,
                width,
                left,
                right,
            } => {
                let l = self.emit_expr(left).deref();
                let r = self.emit_expr(right).deref();
                Emitted::val(emit_arith(*op, *width, &l, &r))
            }
            MirExprKind::Cmp { op, left, right } => {
                let sym = match op {
                    MirCmpOp::Eq => "==",
                    MirCmpOp::Ne => "!=",
                    MirCmpOp::Lt => "<",
                    MirCmpOp::Le => "<=",
                    MirCmpOp::Gt => ">",
                    MirCmpOp::Ge => ">=",
                };
                let l = self.emit_expr(left).deref();
                let r = self.emit_expr(right).deref();
                Emitted::val(format!("({l} {sym} {r})"))
            }
            MirExprKind::Logic { op, left, right } => {
                let sym = match op {
                    MirLogicOp::And => "&&",
                    MirLogicOp::Or => "||",
                };
                let l = self.emit_expr(left).deref();
                let r = self.emit_expr(right).deref();
                Emitted::val(format!("({l} {sym} {r})"))
            }
            MirExprKind::Record { name, fields, .. } => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|(fname, fval)| {
                        format!("{}: {}", snake(fname), self.emit_expr(fval).deref())
                    })
                    .collect();
                Emitted::val(format!("{name} {{ {} }}", parts.join(", ")))
            }
            MirExprKind::Variant {
                union_name,
                variant_name,
                external,
                fields,
                ..
            } => {
                let rvar = self.env.defs.variant_name(union_name, variant_name);
                if fields.is_empty() {
                    Emitted::val(format!("{union_name}::{rvar}"))
                } else if *external {
                    let payload = self.emit_expr(&fields[0].1).deref();
                    Emitted::val(format!("{union_name}::{rvar}({payload})"))
                } else {
                    let parts: Vec<String> = fields
                        .iter()
                        .map(|(fname, fval)| {
                            format!("{}: {}", snake(fname), self.emit_expr(fval).deref())
                        })
                        .collect();
                    Emitted::val(format!("{union_name}::{rvar} {{ {} }}", parts.join(", ")))
                }
            }
            MirExprKind::Enum {
                enum_name,
                variant_name,
                ..
            } => Emitted::val(format!(
                "{enum_name}::{}",
                self.env.defs.variant_name(enum_name, variant_name)
            )),
            MirExprKind::Array { items, fixed, .. } => {
                let codes: Vec<String> = items.iter().map(|i| self.emit_expr(i).deref()).collect();
                if *fixed {
                    Emitted::val(format!("[{}]", codes.join(", ")))
                } else {
                    Emitted::val(format!("vec![{}]", codes.join(", ")))
                }
            }
            MirExprKind::FixedBufNew { length, fill, .. } => {
                let f = self.emit_expr(fill).deref();
                Emitted::val(format!("[{f}; {length}]"))
            }
            MirExprKind::BatchNew { .. } => Emitted::val("Batch::new()"),
            MirExprKind::Call { name, args, .. } => {
                let rendered = self.emit_call_args(args);
                Emitted::val(format!("{}({})", snake(name), rendered.join(", ")))
            }
            MirExprKind::Method { name, args, .. } => {
                let rendered = self.emit_call_args(args);
                Emitted::val(format!("self.{}({})", snake(name), rendered.join(", ")))
            }
            MirExprKind::BatchTake { target, .. } => {
                let p = self.emit_place(target).code;
                Emitted::val(format!("{p}.take()"))
            }
            MirExprKind::Intrinsic { kind, args } => self.emit_intrinsic(*kind, args),
            MirExprKind::Ternary {
                cond,
                then,
                otherwise,
            } => {
                let c = self.emit_expr(cond).deref();
                let t = self.emit_expr(then).deref();
                let e = self.emit_expr(otherwise).deref();
                Emitted::val(format!("if {c} {{ {t} }} else {{ {e} }}"))
            }
            MirExprKind::IfSome {
                value,
                bind,
                some,
                none,
            } => {
                let v = self.emit_expr(value).code;
                let bname = self.local_ident(*bind);
                let s = self.emit_expr(some).deref();
                let n = self.emit_expr(none).deref();
                Emitted::val(format!(
                    "if let Some({bname}) = {v} {{ {s} }} else {{ {n} }}"
                ))
            }
            MirExprKind::IfVariant {
                value,
                union_name,
                variant_name,
                external,
                binds,
                then,
                otherwise,
                ..
            } => {
                let v = self.emit_expr(value);
                let subject = if self.env.defs.is_copy(&value.ty) {
                    v.deref()
                } else {
                    format!("{}.clone()", v.code)
                };
                let uname = if union_name.is_empty() {
                    "Timed"
                } else {
                    union_name.as_str()
                };
                let pat = self.emit_pattern(
                    &MirPattern::Variant {
                        tag: 0,
                        variant_name: variant_name.clone(),
                        external: *external,
                        binds: binds.clone(),
                    },
                    uname,
                );
                let t = self.emit_expr(then).deref();
                let e = self.emit_expr(otherwise).deref();
                Emitted::val(format!("if let {pat} = {subject} {{ {t} }} else {{ {e} }}"))
            }
            MirExprKind::Required(inner) => {
                Emitted::val(format!("required({})?", self.emit_expr(inner).code))
            }
        }
    }

    fn emit_call_args(&self, args: &[MirCallArg]) -> Vec<String> {
        args.iter()
            .map(|arg| {
                let val = self.emit_expr(&arg.expr);
                match arg.mode {
                    PassMode::ByValue => {
                        if arg.expr.ty == MirTy::Cursor {
                            val.code
                        } else {
                            val.deref()
                        }
                    }
                    PassMode::ByRef => {
                        if val.is_ref {
                            format!("&*{}", val.code)
                        } else {
                            format!("&{}", val.code)
                        }
                    }
                    PassMode::ByMutRef => {
                        if val.is_ref {
                            val.code
                        } else {
                            format!("&mut {}", val.code)
                        }
                    }
                }
            })
            .collect()
    }

    fn emit_intrinsic(&self, kind: MirIntrinsic, args: &[MirExpr]) -> Emitted {
        let a = |i: usize| self.emit_expr(&args[i]).deref();
        let raw = |i: usize| self.emit_expr(&args[i]).code;
        Emitted::val(match kind {
            MirIntrinsic::Min(_) => format!("std::cmp::min({}, {})", a(0), a(1)),
            MirIntrinsic::Max(_) => format!("std::cmp::max({}, {})", a(0), a(1)),
            MirIntrinsic::SaturatingSub(_) => format!("Int::ssub({}, {})", a(0), a(1)),
            MirIntrinsic::CountOnes => format!("({}.count_ones() as u8)", a(0)),
            MirIntrinsic::FromBool => format!("u8::from({})", a(0)),
            MirIntrinsic::MulDiv => format!("mul_div({}, {}, {})", a(0), a(1), a(2)),
            MirIntrinsic::MulDivCeil => format!("mul_div_ceil({}, {}, {})", a(0), a(1), a(2)),
            MirIntrinsic::At => format!("Provenance::at(Tick({}))", a(0)),
            MirIntrinsic::One => format!("Provenance::one(Tick({}))", a(0)),
            MirIntrinsic::Over => format!(
                "Provenance::over(TickRange::new(Tick({}), Tick({})), Tick({}))",
                a(0),
                a(1),
                a(2)
            ),
            MirIntrinsic::Join => format!("{}.join({})", a(0), a(1)),
            MirIntrinsic::Mask => {
                let parts: Vec<String> = (0..args.len()).map(a).collect();
                format!("ChannelMask::of([{}])", parts.join(", "))
            }
            MirIntrinsic::MaskHas => format!("{}.has({})", a(0), a(1)),
            MirIntrinsic::MaskWith => format!("{}.with({})", a(0), a(1)),
            MirIntrinsic::LevelsHigh => format!("{}.high({})", a(0), a(1)),
            MirIntrinsic::MaxChannels => "MAX_CHANNELS".into(),
            MirIntrinsic::Position => "io.signal.position().0".into(),
            MirIntrinsic::Seek => format!("io.signal.seek(Tick({}))", a(0)),
            MirIntrinsic::BatchLength => format!("{}.len()", raw(0)),
            MirIntrinsic::BatchCapacity => format!("{}.capacity()", raw(0)),
            MirIntrinsic::BatchIsEmpty => format!("{}.is_empty()", raw(0)),
            MirIntrinsic::BatchIsFull => format!("{}.is_full()", raw(0)),
            MirIntrinsic::BatchAt => format!("{}.at()", raw(0)),
            MirIntrinsic::Consumed => "io.consumed()".into(),
            MirIntrinsic::TxId => format!("{}.id()", raw(0)),
            MirIntrinsic::TxPartial => format!("{}.is_partial()", raw(0)),
            MirIntrinsic::UnwrapOr => format!("{}.unwrap_or({})", raw(0), a(1)),
        })
    }

    fn emit_op(&self, op: &MirOp) -> String {
        match op {
            MirOp::NextChange { mask } => {
                let m = self.emit_expr(mask).deref();
                format!("self.next_change(io, {m}).await?")
            }
            MirOp::NextChangeBefore { mask, until } => {
                let m = self.emit_expr(mask).deref();
                let u = self.emit_expr(until).deref();
                format!("self.next_change_before(io, {m}, {u}).await?")
            }
            MirOp::Sample => "self.sample(io).await?".into(),
            MirOp::Next { .. } => "self.next(io).await?".into(),
            MirOp::Item { cursor, .. } => {
                let tx = self.local_ident(*cursor);
                format!("{{ io.sink.hold(self.hold().map(Tick)); {tx}.item().await? }}")
            }
            MirOp::ItemOrEnd { cursor, .. } => {
                let tx = self.local_ident(*cursor);
                format!(
                    "{{ io.sink.hold(self.hold().map(Tick)); match {tx}.item_or_end().await? {{ Read::Item(item) => Some(item), Read::End => None }} }}"
                )
            }
            MirOp::Drain { cursor } => {
                let tx = self.local_ident(*cursor);
                format!("{{ io.sink.hold(self.hold().map(Tick)); {tx}.drain().await? }}")
            }
            MirOp::Emit { event, at } => {
                let ev = self.emit_expr(event).deref();
                let at_code = match at {
                    Some(a) => self.emit_expr(a).deref(),
                    None => "io.consumed()".into(),
                };
                format!("io.out.emit({at_code}, {ev}).await")
            }
            MirOp::AsyncMethod { name, args, .. } => {
                let mut all = vec!["io".to_owned()];
                all.extend(self.emit_call_args(args));
                format!("self.{}({}).await?", snake(name), all.join(", "))
            }
        }
    }
}

fn emit_field_access(of_ty: &MirTy, base_code: &str, field: &str) -> String {
    let f = snake(field);
    match (of_ty, field) {
        (MirTy::Provenance, "settled") => format!("{base_code}.{f}.0"),
        (MirTy::Range, "start" | "end") => format!("{base_code}.{f}.0"),
        _ => format!("{base_code}.{f}"),
    }
}

/// A typed integer literal, in parentheses below zero so that a method can follow it.
fn int_literal(value: u64, width: IntWidth) -> String {
    let number = width.number(value);
    let literal = format!("{number}{}", width.name());
    if number < 0 {
        format!("({literal})")
    } else {
        literal
    }
}

fn emit_arith(op: MirArithOp, _width: IntWidth, l: &str, r: &str) -> String {
    match op {
        MirArithOp::Add => format!("Int::wadd({l}, {r})"),
        MirArithOp::Sub => format!("Int::wsub({l}, {r})"),
        MirArithOp::Mul => format!("Int::wmul({l}, {r})"),
        MirArithOp::Div => format!("Int::div0({l}, {r})"),
        MirArithOp::Rem => format!("Int::rem0({l}, {r})"),
        MirArithOp::Shl => format!("Int::shl({l}, {r})"),
        MirArithOp::Shr => format!("Int::shr({l}, {r})"),
        MirArithOp::BitAnd => format!("({l} & {r})"),
        MirArithOp::BitOr => format!("({l} | {r})"),
        MirArithOp::BitXor => format!("({l} ^ {r})"),
    }
}

fn pattern_field(field: &str, local: &str) -> String {
    let f = snake(field);
    if f == local {
        f
    } else {
        format!("{f}: {local}")
    }
}

fn label_prefix(label: &Option<String>) -> String {
    label
        .as_ref()
        .map_or_else(String::new, |l| format!("'{}: ", snake(l)))
}

fn label_suffix(label: &Option<String>) -> String {
    label
        .as_ref()
        .map_or_else(String::new, |l| format!(" '{}", snake(l)))
}

/// Exact structural fall-through analysis so `Ok(())` is appended if and only if control can
/// reach the end of an async function body.
fn can_fall_through(stmts: &[MirStmt]) -> bool {
    stmts.iter().all(stmt_can_fall_through)
}

fn stmt_can_fall_through(stmt: &MirStmt) -> bool {
    match stmt {
        MirStmt::Return { .. } | MirStmt::Break { .. } | MirStmt::Continue { .. } => false,
        MirStmt::If {
            then, otherwise, ..
        }
        | MirStmt::IfSome {
            then, otherwise, ..
        } => can_fall_through(then) || can_fall_through(otherwise),
        MirStmt::Match {
            exhaustive, arms, ..
        } => !*exhaustive || arms.iter().any(|arm| can_fall_through(&arm.body)),
        MirStmt::Block { label, body } => {
            can_fall_through(body)
                || label
                    .as_deref()
                    .is_some_and(|l| has_labelled_break(body, l))
        }
        MirStmt::Loop { label, body } => has_loop_break(body, label.as_deref(), false),
        _ => true,
    }
}

fn has_labelled_break(stmts: &[MirStmt], target: &str) -> bool {
    stmts.iter().any(|stmt| match stmt {
        MirStmt::Break { label: Some(l) } => l == target,
        MirStmt::If {
            then, otherwise, ..
        }
        | MirStmt::IfSome {
            then, otherwise, ..
        } => has_labelled_break(then, target) || has_labelled_break(otherwise, target),
        MirStmt::LetSome { otherwise, .. } => has_labelled_break(otherwise, target),
        MirStmt::Match { arms, .. } => arms.iter().any(|arm| has_labelled_break(&arm.body, target)),
        MirStmt::Block { label, body }
        | MirStmt::Loop { label, body }
        | MirStmt::While { label, body, .. }
        | MirStmt::ForRange { label, body, .. }
        | MirStmt::ForEach { label, body, .. } => {
            if label.as_deref() == Some(target) {
                false
            } else {
                has_labelled_break(body, target)
            }
        }
        _ => false,
    })
}

fn has_loop_break(stmts: &[MirStmt], target: Option<&str>, in_inner_loop: bool) -> bool {
    stmts.iter().any(|stmt| match stmt {
        MirStmt::Break { label: None } => !in_inner_loop,
        MirStmt::Break { label: Some(l) } => target == Some(l.as_str()),
        MirStmt::If {
            then, otherwise, ..
        }
        | MirStmt::IfSome {
            then, otherwise, ..
        } => {
            has_loop_break(then, target, in_inner_loop)
                || has_loop_break(otherwise, target, in_inner_loop)
        }
        MirStmt::LetSome { otherwise, .. } => has_loop_break(otherwise, target, in_inner_loop),
        MirStmt::Match { arms, .. } => arms
            .iter()
            .any(|arm| has_loop_break(&arm.body, target, in_inner_loop)),
        MirStmt::Block { body, .. } => has_loop_break(body, target, in_inner_loop),
        MirStmt::Loop { label, body }
        | MirStmt::While { label, body, .. }
        | MirStmt::ForRange { label, body, .. }
        | MirStmt::ForEach { label, body, .. } => {
            if label.is_some() && label.as_deref() == target {
                false
            } else {
                has_loop_break(body, target, true)
            }
        }
        _ => false,
    })
}
