// SPDX-License-Identifier: Apache-2.0

//! Single-pass compiler from canonical [`uiharu_ir::mir::MirModule`] to flat 3-address
//! `u64`-slot register instructions ([`RegInstr`]).
//!
//! All lexical scoping, integer width inference, implicit coercions and `await` ANF
//! linearizations have already been performed once by `uiharu_ir::mir::lower`.

use std::collections::HashMap;
use std::sync::Arc;

use uiharu_core::SchemaId;
use uiharu_core::dsl::Partial;
use uiharu_ir::mir::{
    DecoderKind, FormatDisplay, IntWidth, LocalId, MirArithOp, MirCallArg, MirCmpOp, MirConst,
    MirConstValue, MirExpr, MirExprKind, MirFormatPart, MirFunction, MirIntrinsic, MirLocal,
    MirLogicOp, MirModule, MirOp, MirParam, MirPattern, MirPatternValue, MirPlace, MirPlaceBase,
    MirProj, MirStmt, MirThunk, MirTy, StateId, TypeTable, item_type_name, lower,
};
use uiharu_ir::{Module, Partial as IrPartial, SchemaRef};

use crate::intern::intern;
use crate::layout::{LayoutId, LayoutKind, LayoutTable};
use crate::program::{
    AccessStep, AwaitOp, BatchQuery, CallArgCopy, CompiledFormatPart, CopyOut, FramingData, FuncId,
    Function, Hooks, Input, Kind, LoadError, PlaceRoot, Program, Prop, Recovery, RegInstr, Require,
    SimplePlace, StateField, SyncIntrinsic,
};

fn unsupported(path: impl Into<String>, message: impl Into<String>) -> LoadError {
    LoadError::Unsupported {
        path: path.into(),
        message: message.into(),
    }
}

fn schema_id(schema: &SchemaRef) -> SchemaId {
    SchemaId::new(intern(&schema.name), schema.version)
}

#[derive(Clone, Debug)]
struct CalleeSig {
    func_id: FuncId,
    param_offsets: Vec<(u32, u32, Option<LayoutId>, bool)>,
    ret_slots: u32,
}

struct CompileEnv<'a> {
    types: &'a TypeTable,
    consts: &'a [MirConst],
    layouts: &'a mut LayoutTable,
    functions: Vec<CalleeSig>,
    methods: Vec<CalleeSig>,
    config_layout: LayoutId,
    config_slots: u32,
    rate_offset: u32,
    state_offsets: Vec<(u32, u32, LayoutId)>,
    event_slots: u32,
}

impl CompileEnv<'_> {
    fn layout(&mut self, ty: &MirTy) -> Result<LayoutId, LoadError> {
        self.layouts
            .intern(self.types, ty)
            .map_err(|msg| unsupported("types", msg))
    }

    fn handle_layout(
        &mut self,
        ty: &MirTy,
    ) -> Result<(LayoutId, u32, Option<LayoutId>), LoadError> {
        let lid = self.layout(ty)?;
        let info = self.layouts.get(lid);
        let opt = info.has_handles.then_some(lid);
        Ok((lid, info.slots, opt))
    }
}

/// Loads `module` (already validated by `uiharu_ir::validate`) into a [`Program`].
pub(crate) fn load(module: &Module) -> Result<Program, LoadError> {
    let mir: MirModule = lower(module).map_err(|err| LoadError::Unsupported {
        path: err.path,
        message: err.message,
    })?;
    let Some(mir_dec) = &mir.decoder else {
        return Err(unsupported("decoder", "the module declares no decoder"));
    };
    let raw_dec = module
        .decoder
        .as_ref()
        .ok_or_else(|| unsupported("decoder", "the module declares no decoder"))?;

    let defaults = raw_dec.config.defaults.clone();
    if let Some((_, record)) = mir.types.record(&mir_dec.config_ty) {
        let object = defaults
            .as_object()
            .ok_or_else(|| unsupported("decoder.config.defaults", "the defaults are an object"))?;
        for field in &record.fields {
            if !object.contains_key(&field.name) {
                return Err(unsupported(
                    "decoder.config.defaults",
                    format!("no default for {}", field.name),
                ));
            }
        }
    }

    let mut layouts =
        LayoutTable::from_types(&mir.types).map_err(|msg| unsupported("types", msg))?;

    let config_layout = layouts
        .named(&mir_dec.config_ty)
        .ok_or_else(|| unsupported("decoder.config", "unknown configuration type"))?;
    let config_info = layouts.get(config_layout);
    let config_slots = config_info.slots;
    let config_has_handles = config_info.has_handles;
    let rate_offset = config_slots;

    let mut state_gc_roots = Vec::new();
    if config_has_handles {
        state_gc_roots.push((0, config_layout));
    }

    let mut next_state_off = rate_offset + 1;
    let mut state_offsets = Vec::with_capacity(mir_dec.state.len());
    for field in &mir_dec.state {
        let lid = layouts
            .intern(&mir.types, &field.ty)
            .map_err(|msg| unsupported("decoder.state", msg))?;
        let info = layouts.get(lid);
        let slots = info.slots;
        if info.has_handles {
            state_gc_roots.push((next_state_off, lid));
        }
        state_offsets.push((next_state_off, slots, lid));
        next_state_off = next_state_off
            .checked_add(slots)
            .ok_or_else(|| unsupported("decoder.state", "state slot overflow"))?;
    }
    let total_state_slots = next_state_off;

    let event_layout = layouts
        .named(&mir_dec.event_ty)
        .ok_or_else(|| unsupported("decoder.output", "unknown event type"))?;
    let event_slots = layouts.get(event_layout).slots;

    let build_sig = |func_id: FuncId,
                     f: &MirFunction,
                     types: &TypeTable,
                     layouts: &mut LayoutTable|
     -> Result<CalleeSig, LoadError> {
        let mut next_off = 0u32;
        let mut local_offs = Vec::with_capacity(f.locals.len());
        for loc in &f.locals {
            let lid = layouts
                .intern(types, &loc.ty)
                .map_err(|msg| unsupported(&f.name, msg))?;
            let info = layouts.get(lid);
            let slots = info.slots;
            let hlid = info.has_handles.then_some(lid);
            local_offs.push((next_off, slots, hlid));
            next_off += slots;
        }
        let mut param_offsets = Vec::with_capacity(f.params.len());
        for p in &f.params {
            let (off, slots, hlid) = local_offs[p.local.0 as usize];
            param_offsets.push((off, slots, hlid, p.mutable));
        }
        let ret_lid = layouts
            .intern(types, &f.ret)
            .map_err(|msg| unsupported(&f.name, msg))?;
        let ret_slots = layouts.get(ret_lid).slots;
        Ok(CalleeSig {
            func_id,
            param_offsets,
            ret_slots,
        })
    };

    let mut func_sigs = Vec::with_capacity(mir.functions.len());
    for (idx, f) in mir.functions.iter().enumerate() {
        let id = u32::try_from(idx).unwrap_or(u32::MAX);
        func_sigs.push(build_sig(id, f, &mir.types, &mut layouts)?);
    }
    let method_base = mir.functions.len();
    let mut method_sigs = Vec::with_capacity(mir_dec.methods.len());
    for (idx, m) in mir_dec.methods.iter().enumerate() {
        let id = u32::try_from(method_base + idx).unwrap_or(u32::MAX);
        method_sigs.push(build_sig(id, m, &mir.types, &mut layouts)?);
    }

    let mut compiled = Vec::with_capacity(
        mir.functions.len() + mir_dec.methods.len() + mir_dec.state.len() + mir_dec.props.len() + 4,
    );

    let mut state_fields = Vec::with_capacity(mir_dec.state.len());
    let mut props = Vec::with_capacity(mir_dec.props.len());
    let mut requires = Vec::with_capacity(mir_dec.requires.len());

    {
        let mut env = CompileEnv {
            types: &mir.types,
            consts: &mir.consts,
            layouts: &mut layouts,
            functions: func_sigs,
            methods: method_sigs,
            config_layout,
            config_slots,
            rate_offset,
            state_offsets,
            event_slots,
        };

        for f in &mir.functions {
            compiled.push(FuncCompiler::compile_function(&mut env, f)?);
        }
        for m in &mir_dec.methods {
            compiled.push(FuncCompiler::compile_function(&mut env, m)?);
        }
        for (idx, field) in mir_dec.state.iter().enumerate() {
            let (offset, slots, layout) = env.state_offsets[idx];
            let fn_obj = FuncCompiler::compile_thunk(
                &mut env,
                &format!("init {}", field.name),
                &field.init,
            )?;
            let init = u32::try_from(compiled.len()).unwrap_or(u32::MAX);
            compiled.push(fn_obj);
            state_fields.push(StateField {
                name: field.name.clone(),
                offset,
                slots,
                layout,
                init,
            });
        }
        for prop in &mir_dec.props {
            let layout = env.layout(&prop.thunk.ret)?;
            let slots = env.layouts.get(layout).slots;
            let fn_obj =
                FuncCompiler::compile_thunk(&mut env, &format!("prop {}", prop.key), &prop.thunk)?;
            let value = u32::try_from(compiled.len()).unwrap_or(u32::MAX);
            compiled.push(fn_obj);
            props.push(Prop {
                key: prop.key.clone(),
                value,
                layout,
                slots,
            });
        }
        for req in &mir_dec.requires {
            let mut values = Vec::with_capacity(req.values.len());
            for thunk in &req.values {
                let layout = env.layout(&thunk.ret)?;
                let slots = env.layouts.get(layout).slots;
                let fn_obj =
                    FuncCompiler::compile_thunk(&mut env, &format!("require {}", req.key), thunk)?;
                let id = u32::try_from(compiled.len()).unwrap_or(u32::MAX);
                compiled.push(fn_obj);
                values.push((id, layout, slots));
            }
            requires.push(Require {
                key: req.key.clone(),
                kind: req.kind,
                values,
            });
        }
    }

    let kind = match mir_dec.kind {
        DecoderKind::Logic => Kind::Logic,
        DecoderKind::Stream => Kind::Stream,
        DecoderKind::Bus => Kind::Bus,
    };

    let input = match kind {
        Kind::Logic => Input::Logic,
        Kind::Stream => {
            let schema = mir_dec
                .lower_schema
                .as_ref()
                .ok_or_else(|| unsupported("decoder.input", "the lower contract is missing"))?;
            let lower_ev = mir_dec
                .lower_event
                .as_ref()
                .ok_or_else(|| unsupported("decoder.input", "the lower contract is missing"))?;
            let ev_lid = layouts
                .named(lower_ev)
                .ok_or_else(|| unsupported("decoder.input", "unknown lower event type"))?;
            let ev_slots = layouts.get(ev_lid).slots;
            Input::Stream {
                schema: schema_id(schema),
                event_layout: ev_lid,
                event_slots: ev_slots,
            }
        }
        Kind::Bus => {
            let schema = mir_dec
                .lower_schema
                .as_ref()
                .ok_or_else(|| unsupported("decoder.input", "the lower contract is missing"))?;
            let lower_ev = mir_dec
                .lower_event
                .as_ref()
                .ok_or_else(|| unsupported("decoder.input", "the lower contract is missing"))?;
            let framing = mir_dec.lower_framing.as_ref().ok_or_else(|| {
                unsupported("decoder.input", "a bus input reads a framed contract")
            })?;
            let item_name = item_type_name(lower_ev);
            let item_layout = layouts
                .named(&item_name)
                .ok_or_else(|| unsupported("decoder.input", "missing framed item type"))?;
            let item_slots = layouts.get(item_layout).slots;
            Input::Bus {
                schema: schema_id(schema),
                framing: Box::new(FramingData {
                    begin: framing.begin.clone(),
                    items: framing.items.clone(),
                    end: framing.end.clone(),
                    id: framing.id.clone(),
                    partial: framing.partial.clone(),
                    reason: framing.reason.clone(),
                    normal: framing.normal.clone(),
                    unframed: framing.unframed,
                    item_layout,
                    item_slots,
                }),
            }
        }
    };

    let find_method = |name: &str| -> Option<FuncId> {
        mir_dec
            .methods
            .iter()
            .position(|m| m.name == name)
            .map(|idx| u32::try_from(method_base + idx).unwrap_or(u32::MAX))
    };
    let hooks = Hooks {
        run: find_method("run"),
        transaction: find_method("transaction"),
        recover: find_method("recover"),
        hold: find_method("hold"),
        on_gap: find_method("onGap"),
        on_end: find_method("onEnd"),
        on_progress: find_method("onProgress"),
    };

    let recovery = match &mir_dec.recovery {
        Some(rec) => {
            let variant = |name: &str| {
                mir.types.enum_variant(&rec.reason, name).ok_or_else(|| {
                    unsupported(
                        "decoder.recovery",
                        format!("{name} is not a {}", rec.reason),
                    )
                })
            };
            Some(Recovery {
                incomplete: variant(&rec.incomplete)?,
                truncated: variant(&rec.truncated)?,
                missing: variant(&rec.missing)?,
                gap: variant(&rec.gap)?,
                end: variant(&rec.end)?,
            })
        }
        None => None,
    };

    Ok(Program {
        name: mir.name,
        category: mir_dec.category,
        kind,
        types: mir.types,
        layouts,
        functions: compiled,
        hooks,
        config_ty: mir_dec.config_ty.clone(),
        config_layout,
        config_slots,
        rate_offset,
        total_state_slots,
        state_gc_roots,
        defaults,
        validate: mir_dec
            .validate_fn
            .map(|idx| u32::try_from(idx).unwrap_or(u32::MAX)),
        state: state_fields,
        props,
        requires,
        input,
        output: schema_id(&mir_dec.output_schema),
        event_ty: mir_dec.event_ty.clone(),
        event_layout,
        partial: match mir_dec.partial {
            IrPartial::Read => Partial::Read,
            IrPartial::Drain => Partial::Drain,
        },
        recovery,
    })
}

#[derive(Clone, Debug)]
enum Alias {
    Place(MirPlace),
    OptionPayload(MirPlace),
}

#[derive(Clone, Debug)]
enum ResolvedPlace {
    Static {
        root: PlaceRoot,
        slots: u32,
        layout: LayoutId,
        handle_layout: Option<LayoutId>,
    },
    Dynamic {
        root: PlaceRoot,
        root_slots: u32,
        steps: Vec<AccessStep>,
        leaf_slots: u32,
        leaf_layout: LayoutId,
        leaf_handle_layout: Option<LayoutId>,
    },
}

struct ControlCx {
    label: Option<String>,
    is_loop: bool,
    continue_target: Option<u32>,
    continues: Vec<usize>,
    breaks: Vec<usize>,
}

struct FuncCompiler<'a, 'e> {
    env: &'a mut CompileEnv<'e>,
    local_slots: Vec<(u32, u32, LayoutId, Option<LayoutId>)>,
    aliases: HashMap<LocalId, Alias>,
    next_slot: u32,
    gc_roots: Vec<(u32, LayoutId)>,
    temp_pools: Vec<(LayoutId, Vec<u32>, usize)>,
    controls: Vec<ControlCx>,
    code: Vec<RegInstr>,
    ret_slots: u32,
}

impl<'a, 'e> FuncCompiler<'a, 'e> {
    fn new(
        env: &'a mut CompileEnv<'e>,
        locals: &[MirLocal],
        _params: &[MirParam],
        ret: &MirTy,
    ) -> Result<Self, LoadError> {
        let mut next_slot = 0u32;
        let mut local_slots = Vec::with_capacity(locals.len());
        let mut gc_roots = Vec::new();
        for loc in locals {
            let (lid, slots, hlid) = env.handle_layout(&loc.ty)?;
            if hlid.is_some() {
                gc_roots.push((next_slot, lid));
            }
            local_slots.push((next_slot, slots, lid, hlid));
            next_slot += slots;
        }
        let ret_lid = env.layout(ret)?;
        let ret_slots = env.layouts.get(ret_lid).slots;
        Ok(Self {
            env,
            local_slots,
            aliases: HashMap::new(),
            next_slot,
            gc_roots,
            temp_pools: Vec::new(),
            controls: Vec::new(),
            code: Vec::new(),
            ret_slots,
        })
    }

    fn compile_function(
        env: &'a mut CompileEnv<'e>,
        f: &MirFunction,
    ) -> Result<Function, LoadError> {
        let mut c = Self::new(env, &f.locals, &f.params, &f.ret)?;
        c.compile_stmts(&f.body)?;
        if !matches!(c.code.last(), Some(RegInstr::Ret { .. })) {
            let src = if c.ret_slots > 0 {
                let z = c.alloc_pinned(c.env.layouts.u64_id);
                if c.ret_slots > 1 {
                    let extra = c.alloc_raw(c.ret_slots - 1);
                    let _ = extra;
                }
                c.emit(RegInstr::Zero {
                    dst: z,
                    slots: c.ret_slots,
                });
                Some((z, c.ret_slots))
            } else {
                None
            };
            c.emit(RegInstr::Ret { src });
        }
        Ok(Function {
            name: f.name.clone(),
            code: c.code,
            frame_slots: c.next_slot,
            ret_slots: c.ret_slots,
            gc_roots: c.gc_roots,
            is_async: f.is_async,
        })
    }

    fn compile_thunk(
        env: &'a mut CompileEnv<'e>,
        name: &str,
        thunk: &MirThunk,
    ) -> Result<Function, LoadError> {
        let mut c = Self::new(env, &thunk.locals, &thunk.params, &thunk.ret)?;
        let ret_lid = c.env.layout(&thunk.ret)?;
        let src = if c.ret_slots > 0 {
            let dst = c.alloc_pinned(ret_lid);
            c.eval_top_into(&thunk.expr, dst)?;
            Some((dst, c.ret_slots))
        } else {
            c.eval_top_discard(&thunk.expr)?;
            None
        };
        c.emit(RegInstr::Ret { src });
        Ok(Function {
            name: name.to_owned(),
            code: c.code,
            frame_slots: c.next_slot,
            ret_slots: c.ret_slots,
            gc_roots: c.gc_roots,
            is_async: false,
        })
    }

    fn alloc_raw(&mut self, slots: u32) -> u32 {
        let off = self.next_slot;
        self.next_slot += slots;
        off
    }

    /// Allocates a register range pinned for the rest of the function/block (never pooled).
    fn alloc_pinned(&mut self, lid: LayoutId) -> u32 {
        let info = self.env.layouts.get(lid);
        let slots = info.slots;
        let has_handles = info.has_handles;
        let off = self.alloc_raw(slots);
        if has_handles {
            self.gc_roots.push((off, lid));
        }
        off
    }

    /// Allocates an ephemeral typed register from the statement/expression temp pool.
    fn alloc_temp(&mut self, lid: LayoutId) -> u32 {
        if let Some(idx) = self.temp_pools.iter().position(|(id, _, _)| *id == lid) {
            let (_, regs, cursor) = &mut self.temp_pools[idx];
            if *cursor < regs.len() {
                let reg = regs[*cursor];
                *cursor += 1;
                return reg;
            }
        } else {
            self.temp_pools.push((lid, Vec::new(), 0));
        }
        let reg = self.alloc_pinned(lid);
        let idx = self
            .temp_pools
            .iter()
            .position(|(id, _, _)| *id == lid)
            .expect("pool exists");
        self.temp_pools[idx].1.push(reg);
        self.temp_pools[idx].2 += 1;
        reg
    }

    fn temp_mark(&self) -> Vec<(LayoutId, usize)> {
        self.temp_pools
            .iter()
            .map(|(lid, _, cur)| (*lid, *cur))
            .collect()
    }

    fn restore_temps(&mut self, mark: &[(LayoutId, usize)]) {
        for (lid, _, cur) in &mut self.temp_pools {
            *cur = mark
                .iter()
                .find(|(m_lid, _)| m_lid == lid)
                .map_or(0, |(_, c)| *c);
        }
    }

    fn emit(&mut self, instr: RegInstr) -> usize {
        let idx = self.code.len();
        self.code.push(instr);
        idx
    }

    fn here(&self) -> u32 {
        u32::try_from(self.code.len()).unwrap_or(u32::MAX)
    }

    fn patch_jump(&mut self, at: usize, target: u32) {
        match &mut self.code[at] {
            RegInstr::Jump(dst) => *dst = target,
            RegInstr::JumpIfFalse { target: dst, .. }
            | RegInstr::JumpIfTrue { target: dst, .. } => *dst = target,
            _ => unreachable!("attempted to patch non-jump instruction"),
        }
    }

    fn copy_between(
        &mut self,
        dst: PlaceRoot,
        src: PlaceRoot,
        slots: u32,
        handle_layout: Option<LayoutId>,
    ) {
        if slots == 0 || dst == src {
            return;
        }
        match (dst, src) {
            (PlaceRoot::Reg(d), PlaceRoot::Reg(s)) => {
                self.emit(RegInstr::CopyReg {
                    dst: d,
                    src: s,
                    slots,
                    layout: handle_layout,
                });
            }
            (PlaceRoot::Reg(d), PlaceRoot::State(s)) => {
                self.emit(RegInstr::LoadState {
                    dst: d,
                    state_off: s,
                    slots,
                    layout: handle_layout,
                });
            }
            (PlaceRoot::State(d), PlaceRoot::Reg(s)) => {
                self.emit(RegInstr::StoreState {
                    state_off: d,
                    src: s,
                    slots,
                    layout: handle_layout,
                });
            }
            (PlaceRoot::State(d), PlaceRoot::State(s)) => {
                let tmp = self.alloc_raw(slots);
                if let Some(lid) = handle_layout {
                    self.gc_roots.push((tmp, lid));
                }
                self.emit(RegInstr::LoadState {
                    dst: tmp,
                    state_off: s,
                    slots,
                    layout: handle_layout,
                });
                self.emit(RegInstr::StoreState {
                    state_off: d,
                    src: tmp,
                    slots,
                    layout: handle_layout,
                });
            }
        }
    }

    // ========================================================================
    // Statements
    // ========================================================================

    fn compile_stmts(&mut self, stmts: &[MirStmt]) -> Result<(), LoadError> {
        for stmt in stmts {
            self.compile_stmt(stmt)?;
        }
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &MirStmt) -> Result<(), LoadError> {
        match stmt {
            MirStmt::Let { id, value } => {
                let (dst, slots, _, _) = self.local_slots[id.0 as usize];
                if slots > 0 {
                    self.eval_top_into(value, dst)?;
                } else {
                    self.eval_top_discard(value)?;
                }
            }
            MirStmt::LetUninit { .. } => {}
            MirStmt::LetRef { id, place } => {
                self.aliases.insert(*id, Alias::Place(place.clone()));
            }
            MirStmt::Assign {
                target,
                op,
                width,
                value,
            } => {
                let mark = self.temp_mark();
                let resolved = self.resolve_place(target)?;
                match (resolved, op) {
                    (
                        ResolvedPlace::Static {
                            root,
                            slots,
                            layout,
                            handle_layout,
                        },
                        None,
                    ) => {
                        if slots == 0 {
                            self.eval_expr_discard(value)?;
                        } else {
                            match root {
                                PlaceRoot::Reg(dst) => {
                                    // Evaluate into a temp when composite rhs could read `dst`.
                                    if slots > 1 || expr_may_alias_reg(value) {
                                        let tmp = self.alloc_temp(layout);
                                        self.eval_expr_into(value, tmp)?;
                                        self.copy_between(
                                            PlaceRoot::Reg(dst),
                                            PlaceRoot::Reg(tmp),
                                            slots,
                                            handle_layout,
                                        );
                                    } else {
                                        self.eval_expr_into(value, dst)?;
                                    }
                                }
                                PlaceRoot::State(state_off) => {
                                    let src = self.eval_expr_reg(value)?;
                                    self.emit(RegInstr::StoreState {
                                        state_off,
                                        src,
                                        slots,
                                        layout: handle_layout,
                                    });
                                }
                            }
                        }
                    }
                    (ResolvedPlace::Static { root, layout, .. }, Some(arith_op)) => {
                        let w = width.unwrap_or(IntWidth::W64);
                        match root {
                            PlaceRoot::Reg(dst) => {
                                self.emit_arith_rhs(*arith_op, w, dst, dst, value)?;
                            }
                            PlaceRoot::State(state_off) => {
                                let tmp = self.alloc_temp(layout);
                                self.emit(RegInstr::LoadState {
                                    dst: tmp,
                                    state_off,
                                    slots: 1,
                                    layout: None,
                                });
                                self.emit_arith_rhs(*arith_op, w, tmp, tmp, value)?;
                                self.emit(RegInstr::StoreState {
                                    state_off,
                                    src: tmp,
                                    slots: 1,
                                    layout: None,
                                });
                            }
                        }
                    }
                    (
                        ResolvedPlace::Dynamic {
                            root,
                            root_slots,
                            steps,
                            leaf_slots,
                            leaf_layout,
                            leaf_handle_layout,
                        },
                        None,
                    ) => {
                        let src = self.eval_expr_reg(value)?;
                        self.emit(RegInstr::StorePlace {
                            root,
                            root_slots,
                            steps: steps.into_boxed_slice(),
                            src,
                            leaf_slots,
                            leaf_layout: leaf_handle_layout,
                        });
                        let _ = leaf_layout;
                    }
                    (
                        ResolvedPlace::Dynamic {
                            root,
                            root_slots,
                            steps,
                            leaf_slots,
                            leaf_layout,
                            leaf_handle_layout,
                        },
                        Some(arith_op),
                    ) => {
                        let w = width.unwrap_or(IntWidth::W64);
                        let tmp = self.alloc_temp(leaf_layout);
                        let steps_box = steps.into_boxed_slice();
                        self.emit(RegInstr::LoadPlace {
                            dst: tmp,
                            root,
                            root_slots,
                            steps: steps_box.clone(),
                            leaf_slots,
                            leaf_layout: leaf_handle_layout,
                        });
                        self.emit_arith_rhs(*arith_op, w, tmp, tmp, value)?;
                        self.emit(RegInstr::StorePlace {
                            root,
                            root_slots,
                            steps: steps_box,
                            src: tmp,
                            leaf_slots,
                            leaf_layout: leaf_handle_layout,
                        });
                    }
                }
                self.restore_temps(&mark);
            }
            MirStmt::BatchPush { target, item, at } => {
                let mark = self.temp_mark();
                let batch = self.resolve_simple_place(target)?;
                let (_, item_slots, item_hlid) = self.env.handle_layout(&item.ty)?;
                let item_reg = self.eval_expr_reg(item)?;
                let at_reg = self.eval_expr_reg(at)?;
                self.emit(RegInstr::BatchPush {
                    batch,
                    item_reg,
                    item_slots,
                    item_layout: item_hlid,
                    at_reg,
                });
                self.restore_temps(&mark);
            }
            MirStmt::BatchClear { target } => {
                let mark = self.temp_mark();
                let batch = self.resolve_simple_place(target)?;
                self.emit(RegInstr::BatchClear { batch });
                self.restore_temps(&mark);
            }
            MirStmt::BufSet { target, at, value } => {
                let mark = self.temp_mark();
                let MirTy::FixedBuf(item_ty, len) = &target.ty else {
                    return Err(unsupported("buf-set", "target is not a fixed-buf"));
                };
                let (_, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                let idx_reg = self.eval_expr_reg(at)?;
                let src = self.eval_expr_reg(value)?;
                let base = self.resolve_place(target)?;
                let (root, root_slots, mut steps) = match base {
                    ResolvedPlace::Static { root, slots, .. } => (root, slots, Vec::new()),
                    ResolvedPlace::Dynamic {
                        root,
                        root_slots,
                        steps,
                        ..
                    } => (root, root_slots, steps),
                };
                steps.push(AccessStep::InlineIndex {
                    idx_reg,
                    len: *len,
                    item_slots,
                });
                self.emit(RegInstr::StorePlace {
                    root,
                    root_slots,
                    steps: steps.into_boxed_slice(),
                    src,
                    leaf_slots: item_slots,
                    leaf_layout: item_hlid,
                });
                self.restore_temps(&mark);
            }
            MirStmt::BufFill { target, value } => {
                let mark = self.temp_mark();
                let MirTy::FixedBuf(item_ty, len) = &target.ty else {
                    return Err(unsupported("buf-fill", "target is not a fixed-buf"));
                };
                let (_, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                let src = self.eval_expr_reg(value)?;
                match self.resolve_place(target)? {
                    ResolvedPlace::Static { root, .. } => {
                        self.emit(RegInstr::FillSlots {
                            dst: root,
                            src,
                            item_slots,
                            count: *len,
                            item_layout: item_hlid,
                        });
                    }
                    ResolvedPlace::Dynamic {
                        root,
                        root_slots,
                        steps,
                        leaf_slots,
                        leaf_handle_layout,
                        ..
                    } => {
                        let buf_lid = self.env.layout(&target.ty)?;
                        let tmp_buf = self.alloc_temp(buf_lid);
                        self.emit(RegInstr::FillSlots {
                            dst: PlaceRoot::Reg(tmp_buf),
                            src,
                            item_slots,
                            count: *len,
                            item_layout: item_hlid,
                        });
                        self.emit(RegInstr::StorePlace {
                            root,
                            root_slots,
                            steps: steps.into_boxed_slice(),
                            src: tmp_buf,
                            leaf_slots,
                            leaf_layout: leaf_handle_layout,
                        });
                    }
                }
                self.restore_temps(&mark);
            }
            MirStmt::Await { dst, op } => {
                let dst_reg = dst.map(|id| self.local_slots[id.0 as usize].0);
                self.compile_await(dst_reg, op)?;
            }
            MirStmt::If {
                cond,
                then,
                otherwise,
            } => {
                let to_else = self.emit_cond_jump_false(cond)?;
                self.compile_stmts(then)?;
                if otherwise.is_empty() {
                    let end = self.here();
                    self.patch_jump(to_else, end);
                } else {
                    let to_end = self.emit(RegInstr::Jump(0));
                    let else_pc = self.here();
                    self.patch_jump(to_else, else_pc);
                    self.compile_stmts(otherwise)?;
                    let end_pc = self.here();
                    self.patch_jump(to_end, end_pc);
                }
            }
            MirStmt::IfSome {
                value,
                borrow_place,
                bind,
                then,
                otherwise,
            } => {
                if let Some(place) = borrow_place {
                    let cond_reg = self.load_option_tag_of_place(place)?;
                    let to_else = self.emit(RegInstr::JumpIfFalse {
                        cond: cond_reg,
                        target: 0,
                    });
                    self.aliases
                        .insert(*bind, Alias::OptionPayload(place.clone()));
                    self.compile_stmts(then)?;
                    self.aliases.remove(bind);
                    if otherwise.is_empty() {
                        let end = self.here();
                        self.patch_jump(to_else, end);
                    } else {
                        let to_end = self.emit(RegInstr::Jump(0));
                        let else_pc = self.here();
                        self.patch_jump(to_else, else_pc);
                        self.compile_stmts(otherwise)?;
                        let end_pc = self.here();
                        self.patch_jump(to_end, end_pc);
                    }
                } else {
                    let opt_lid = self.env.layout(&value.ty)?;
                    let opt_reg = self.alloc_pinned(opt_lid);
                    self.eval_top_into(value, opt_reg)?;
                    let to_else = self.emit(RegInstr::JumpIfFalse {
                        cond: opt_reg,
                        target: 0,
                    });
                    let (bind_dst, bind_slots, _, bind_hlid) = self.local_slots[bind.0 as usize];
                    self.copy_between(
                        PlaceRoot::Reg(bind_dst),
                        PlaceRoot::Reg(opt_reg + 1),
                        bind_slots,
                        bind_hlid,
                    );
                    self.compile_stmts(then)?;
                    if otherwise.is_empty() {
                        let end = self.here();
                        self.patch_jump(to_else, end);
                    } else {
                        let to_end = self.emit(RegInstr::Jump(0));
                        let else_pc = self.here();
                        self.patch_jump(to_else, else_pc);
                        self.compile_stmts(otherwise)?;
                        let end_pc = self.here();
                        self.patch_jump(to_end, end_pc);
                    }
                }
            }
            MirStmt::LetSome {
                value,
                borrow_place,
                bind,
                otherwise,
            } => {
                if let Some(place) = borrow_place {
                    let cond_reg = self.load_option_tag_of_place(place)?;
                    let to_ok = self.emit(RegInstr::JumpIfTrue {
                        cond: cond_reg,
                        target: 0,
                    });
                    self.compile_stmts(otherwise)?;
                    let ok_pc = self.here();
                    self.patch_jump(to_ok, ok_pc);
                    self.aliases
                        .insert(*bind, Alias::OptionPayload(place.clone()));
                } else {
                    let opt_lid = self.env.layout(&value.ty)?;
                    let opt_reg = self.alloc_pinned(opt_lid);
                    self.eval_top_into(value, opt_reg)?;
                    let to_ok = self.emit(RegInstr::JumpIfTrue {
                        cond: opt_reg,
                        target: 0,
                    });
                    self.compile_stmts(otherwise)?;
                    let ok_pc = self.here();
                    self.patch_jump(to_ok, ok_pc);
                    let (bind_dst, bind_slots, _, bind_hlid) = self.local_slots[bind.0 as usize];
                    self.copy_between(
                        PlaceRoot::Reg(bind_dst),
                        PlaceRoot::Reg(opt_reg + 1),
                        bind_slots,
                        bind_hlid,
                    );
                }
            }
            MirStmt::Match { value, arms, .. } => {
                let val_lid = self.env.layout(&value.ty)?;
                let val_reg = self.alloc_pinned(val_lid);
                self.eval_top_into(value, val_reg)?;
                let mut end_jumps = Vec::with_capacity(arms.len());
                for arm in arms {
                    let skip_arm = match &arm.pattern {
                        MirPattern::Default => None,
                        MirPattern::Variant { tag, .. } => {
                            let cond = self.alloc_pinned(self.env.layouts.u64_id);
                            let tag_reg = self.alloc_pinned(self.env.layouts.u64_id);
                            self.emit(RegInstr::LoadImm {
                                dst: tag_reg,
                                value: u64::from(*tag),
                            });
                            self.emit(RegInstr::CmpInt {
                                dst: cond,
                                op: MirCmpOp::Eq,
                                lhs: val_reg,
                                rhs: tag_reg,
                            });
                            Some(self.emit(RegInstr::JumpIfFalse { cond, target: 0 }))
                        }
                        MirPattern::Values(vals) => {
                            let u64s: Vec<u64> = vals
                                .iter()
                                .map(|pv| match pv {
                                    MirPatternValue::Bool(b) => u64::from(*b),
                                    MirPatternValue::Int { value, .. } => *value,
                                    MirPatternValue::Enum { tag, .. } => u64::from(*tag),
                                })
                                .collect();
                            let cond = self.alloc_pinned(self.env.layouts.u64_id);
                            if let [single] = u64s.as_slice() {
                                let rhs = self.alloc_pinned(self.env.layouts.u64_id);
                                self.emit(RegInstr::LoadImm {
                                    dst: rhs,
                                    value: *single,
                                });
                                self.emit(RegInstr::CmpInt {
                                    dst: cond,
                                    op: MirCmpOp::Eq,
                                    lhs: val_reg,
                                    rhs,
                                });
                            } else {
                                self.emit(RegInstr::IsIn {
                                    dst: cond,
                                    src: val_reg,
                                    values: u64s.into_boxed_slice(),
                                });
                            }
                            Some(self.emit(RegInstr::JumpIfFalse { cond, target: 0 }))
                        }
                    };

                    if let MirPattern::Variant { tag, binds, .. } = &arm.pattern {
                        self.bind_variant_fields(val_lid, val_reg, *tag, binds)?;
                    }
                    self.compile_stmts(&arm.body)?;
                    end_jumps.push(self.emit(RegInstr::Jump(0)));
                    if let Some(skip) = skip_arm {
                        let next_pc = self.here();
                        self.patch_jump(skip, next_pc);
                    }
                }
                let end_pc = self.here();
                for jmp in end_jumps {
                    self.patch_jump(jmp, end_pc);
                }
            }
            MirStmt::Block { label, body } => {
                self.controls.push(ControlCx {
                    label: label.clone(),
                    is_loop: false,
                    continue_target: None,
                    continues: Vec::new(),
                    breaks: Vec::new(),
                });
                self.compile_stmts(body)?;
                let cx = self.controls.pop().expect("block control");
                let end_pc = self.here();
                for brk in cx.breaks {
                    self.patch_jump(brk, end_pc);
                }
            }
            MirStmt::Loop { label, body } => {
                let start_pc = self.here();
                self.controls.push(ControlCx {
                    label: label.clone(),
                    is_loop: true,
                    continue_target: Some(start_pc),
                    continues: Vec::new(),
                    breaks: Vec::new(),
                });
                self.compile_stmts(body)?;
                self.emit(RegInstr::Jump(start_pc));
                let cx = self.controls.pop().expect("loop control");
                let end_pc = self.here();
                for brk in cx.breaks {
                    self.patch_jump(brk, end_pc);
                }
            }
            MirStmt::While { label, cond, body } => {
                let start_pc = self.here();
                let to_end = self.emit_cond_jump_false(cond)?;
                self.controls.push(ControlCx {
                    label: label.clone(),
                    is_loop: true,
                    continue_target: Some(start_pc),
                    continues: Vec::new(),
                    breaks: Vec::new(),
                });
                self.compile_stmts(body)?;
                self.emit(RegInstr::Jump(start_pc));
                let cx = self.controls.pop().expect("while control");
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
                for brk in cx.breaks {
                    self.patch_jump(brk, end_pc);
                }
            }
            MirStmt::ForRange {
                label,
                var,
                width,
                from,
                to,
                inclusive,
                body,
            } => {
                let (var_reg, _, _, _) = self.local_slots[var.0 as usize];
                self.eval_top_into(from, var_reg)?;
                let end_reg = self.alloc_pinned(self.env.layouts.u64_id);
                self.eval_top_into(to, end_reg)?;
                let cond_reg = self.alloc_pinned(self.env.layouts.u64_id);

                if *inclusive {
                    self.emit(compare(*width, cond_reg, MirCmpOp::Le, var_reg, end_reg));
                    let skip_all = self.emit(RegInstr::JumpIfFalse {
                        cond: cond_reg,
                        target: 0,
                    });
                    let body_pc = self.here();
                    self.controls.push(ControlCx {
                        label: label.clone(),
                        is_loop: true,
                        continue_target: None,
                        continues: Vec::new(),
                        breaks: Vec::new(),
                    });
                    self.compile_stmts(body)?;
                    let mut cx = self.controls.pop().expect("for control");
                    let step_pc = self.here();
                    for cont in cx.continues.drain(..) {
                        self.patch_jump(cont, step_pc);
                    }
                    self.emit(compare(*width, cond_reg, MirCmpOp::Ge, var_reg, end_reg));
                    let done_jmp = self.emit(RegInstr::JumpIfTrue {
                        cond: cond_reg,
                        target: 0,
                    });
                    self.emit(RegInstr::ArithImm {
                        dst: var_reg,
                        op: MirArithOp::Add,
                        width: IntWidth::W64,
                        lhs: var_reg,
                        rhs: 1,
                    });
                    self.emit(RegInstr::Jump(body_pc));
                    let end_pc = self.here();
                    self.patch_jump(skip_all, end_pc);
                    self.patch_jump(done_jmp, end_pc);
                    for brk in cx.breaks {
                        self.patch_jump(brk, end_pc);
                    }
                } else {
                    let check_pc = self.here();
                    self.emit(compare(*width, cond_reg, MirCmpOp::Lt, var_reg, end_reg));
                    let to_end = self.emit(RegInstr::JumpIfFalse {
                        cond: cond_reg,
                        target: 0,
                    });
                    self.controls.push(ControlCx {
                        label: label.clone(),
                        is_loop: true,
                        continue_target: None,
                        continues: Vec::new(),
                        breaks: Vec::new(),
                    });
                    self.compile_stmts(body)?;
                    let mut cx = self.controls.pop().expect("for control");
                    let step_pc = self.here();
                    for cont in cx.continues.drain(..) {
                        self.patch_jump(cont, step_pc);
                    }
                    self.emit(RegInstr::ArithImm {
                        dst: var_reg,
                        op: MirArithOp::Add,
                        width: IntWidth::W64,
                        lhs: var_reg,
                        rhs: 1,
                    });
                    self.emit(RegInstr::Jump(check_pc));
                    let end_pc = self.here();
                    self.patch_jump(to_end, end_pc);
                    for brk in cx.breaks {
                        self.patch_jump(brk, end_pc);
                    }
                }
            }
            MirStmt::ForEach {
                label,
                var,
                item_ty,
                array,
                body,
            } => {
                let arr_lid = self.env.layout(&array.ty)?;
                let arr_reg = self.alloc_pinned(arr_lid);
                self.eval_top_into(array, arr_reg)?;

                let (_, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                let (var_reg, _, _, _) = self.local_slots[var.0 as usize];
                let idx_reg = self.alloc_pinned(self.env.layouts.u64_id);
                let len_reg = self.alloc_pinned(self.env.layouts.u64_id);
                let cond_reg = self.alloc_pinned(self.env.layouts.u64_id);

                self.emit(RegInstr::LoadImm {
                    dst: idx_reg,
                    value: 0,
                });
                let fixed_len = match &array.ty {
                    MirTy::FixedArray(_, len) | MirTy::FixedBuf(_, len) => Some(*len),
                    _ => None,
                };
                match fixed_len {
                    Some(len) => {
                        self.emit(RegInstr::LoadImm {
                            dst: len_reg,
                            value: u64::from(len),
                        });
                    }
                    None => {
                        self.emit(RegInstr::HeapArrayLen {
                            dst: len_reg,
                            arr_reg,
                        });
                    }
                }

                let check_pc = self.here();
                self.emit(RegInstr::CmpInt {
                    dst: cond_reg,
                    op: MirCmpOp::Lt,
                    lhs: idx_reg,
                    rhs: len_reg,
                });
                let to_end = self.emit(RegInstr::JumpIfFalse {
                    cond: cond_reg,
                    target: 0,
                });
                match fixed_len {
                    Some(len) => {
                        self.emit(RegInstr::IndexInline {
                            dst: var_reg,
                            src: arr_reg,
                            idx_reg,
                            len,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    }
                    None => {
                        self.emit(RegInstr::IndexHeapArray {
                            dst: var_reg,
                            arr_reg,
                            idx_reg,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    }
                }
                self.controls.push(ControlCx {
                    label: label.clone(),
                    is_loop: true,
                    continue_target: None,
                    continues: Vec::new(),
                    breaks: Vec::new(),
                });
                self.compile_stmts(body)?;
                let mut cx = self.controls.pop().expect("for-each control");
                let step_pc = self.here();
                for cont in cx.continues.drain(..) {
                    self.patch_jump(cont, step_pc);
                }
                self.emit(RegInstr::ArithImm {
                    dst: idx_reg,
                    op: MirArithOp::Add,
                    width: IntWidth::W64,
                    lhs: idx_reg,
                    rhs: 1,
                });
                self.emit(RegInstr::Jump(check_pc));
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
                for brk in cx.breaks {
                    self.patch_jump(brk, end_pc);
                }
            }
            MirStmt::Break { label } => {
                let jmp = self.emit(RegInstr::Jump(0));
                let cx = match label {
                    None => self.controls.iter_mut().rev().find(|c| c.is_loop),
                    Some(l) => self
                        .controls
                        .iter_mut()
                        .rev()
                        .find(|c| c.label.as_ref() == Some(l)),
                }
                .ok_or_else(|| unsupported("break", "break outside target"))?;
                cx.breaks.push(jmp);
            }
            MirStmt::Continue { label } => {
                let (target, cx_idx) = {
                    let found = self
                        .controls
                        .iter()
                        .enumerate()
                        .rev()
                        .find(|(_, c)| {
                            c.is_loop
                                && match label {
                                    None => true,
                                    Some(l) => c.label.as_ref() == Some(l),
                                }
                        })
                        .ok_or_else(|| unsupported("continue", "continue outside loop"))?;
                    (found.1.continue_target, found.0)
                };
                match target {
                    Some(pc) => {
                        self.emit(RegInstr::Jump(pc));
                    }
                    None => {
                        let jmp = self.emit(RegInstr::Jump(0));
                        self.controls[cx_idx].continues.push(jmp);
                    }
                }
            }
            MirStmt::Return { value } => {
                let src = match value {
                    Some(expr) if self.ret_slots > 0 => {
                        let mark = self.temp_mark();
                        let reg = self.eval_expr_reg(expr)?;
                        self.restore_temps(&mark);
                        Some((reg, self.ret_slots))
                    }
                    Some(expr) => {
                        self.eval_top_discard(expr)?;
                        None
                    }
                    None => None,
                };
                self.emit(RegInstr::Ret { src });
            }
            MirStmt::Expr { expr } => {
                self.eval_top_discard(expr)?;
            }
        }
        Ok(())
    }

    fn bind_variant_fields(
        &mut self,
        val_lid: LayoutId,
        val_reg: u32,
        tag: u16,
        binds: &[(u32, String, LocalId)],
    ) -> Result<(), LoadError> {
        let kind = self.env.layouts.get(val_lid).kind.clone();
        match kind {
            LayoutKind::Timed => {
                for (field_idx, _, bind_id) in binds {
                    let (dst, slots, _, _) = self.local_slots[bind_id.0 as usize];
                    self.copy_between(
                        PlaceRoot::Reg(dst),
                        PlaceRoot::Reg(val_reg + 1 + *field_idx),
                        slots,
                        None,
                    );
                }
            }
            LayoutKind::Union { variants, .. } => {
                let variant = variants
                    .get(usize::from(tag))
                    .ok_or_else(|| unsupported("match", "unknown variant tag"))?;
                for (field_idx, _, bind_id) in binds {
                    let f = variant
                        .fields
                        .get(*field_idx as usize)
                        .ok_or_else(|| unsupported("match", "unknown variant field"))?;
                    let (dst, slots, _, hlid) = self.local_slots[bind_id.0 as usize];
                    self.copy_between(
                        PlaceRoot::Reg(dst),
                        PlaceRoot::Reg(val_reg + 1 + f.offset),
                        slots,
                        hlid,
                    );
                }
            }
            _ => return Err(unsupported("match", "variant pattern on non-union")),
        }
        Ok(())
    }

    fn load_option_tag_of_place(&mut self, place: &MirPlace) -> Result<u32, LoadError> {
        let dst = self.alloc_pinned(self.env.layouts.u64_id);
        match self.resolve_place(place)? {
            ResolvedPlace::Static { root, .. } => {
                self.copy_between(PlaceRoot::Reg(dst), root, 1, None);
            }
            ResolvedPlace::Dynamic {
                root,
                root_slots,
                mut steps,
                ..
            } => {
                steps.push(AccessStep::Slice {
                    offset: 0,
                    slots: 1,
                });
                self.emit(RegInstr::LoadPlace {
                    dst,
                    root,
                    root_slots,
                    steps: steps.into_boxed_slice(),
                    leaf_slots: 1,
                    leaf_layout: None,
                });
            }
        }
        Ok(dst)
    }

    fn compile_await(&mut self, dst: Option<u32>, op: &MirOp) -> Result<(), LoadError> {
        let mark = self.temp_mark();
        match op {
            MirOp::NextChange { mask } => {
                let mask_reg = self.eval_expr_reg(mask)?;
                self.emit(RegInstr::Await(AwaitOp::NextChange {
                    dst,
                    mask: mask_reg,
                }));
            }
            MirOp::NextChangeBefore { mask, until } => {
                let mask_reg = self.eval_expr_reg(mask)?;
                let until_reg = self.eval_expr_reg(until)?;
                self.emit(RegInstr::Await(AwaitOp::NextChangeBefore {
                    dst,
                    mask: mask_reg,
                    until: until_reg,
                }));
            }
            MirOp::Sample => {
                self.emit(RegInstr::Await(AwaitOp::Sample { dst }));
            }
            MirOp::Next { lower_event } => {
                let ev_lid = self
                    .env
                    .layouts
                    .named(lower_event)
                    .ok_or_else(|| unsupported("next", "unknown lower event"))?;
                let ev_slots = self.env.layouts.get(ev_lid).slots;
                self.emit(RegInstr::Await(AwaitOp::Next {
                    dst,
                    event_layout: ev_lid,
                    event_slots: ev_slots,
                }));
            }
            MirOp::Item { item_ty, .. } => {
                let (item_layout, item_slots, _) = self.env.handle_layout(item_ty)?;
                self.emit(RegInstr::Await(AwaitOp::Item {
                    dst,
                    item_layout,
                    item_slots,
                }));
            }
            MirOp::ItemOrEnd { item_ty, .. } => {
                let (item_layout, item_slots, _) = self.env.handle_layout(item_ty)?;
                self.emit(RegInstr::Await(AwaitOp::ItemOrEnd {
                    dst,
                    item_layout,
                    item_slots,
                }));
            }
            MirOp::Drain { .. } => {
                self.emit(RegInstr::Await(AwaitOp::Drain));
            }
            MirOp::Emit { event, at } => {
                let event_reg = self.eval_expr_reg(event)?;
                let at_reg = match at {
                    Some(at_expr) => Some(self.eval_expr_reg(at_expr)?),
                    None => None,
                };
                self.emit(RegInstr::Await(AwaitOp::Emit {
                    event_reg,
                    event_slots: self.env.event_slots,
                    at_reg,
                }));
            }
            MirOp::AsyncMethod {
                method_idx, args, ..
            } => {
                let sig = self.env.methods[*method_idx].clone();
                self.compile_call(&sig, args, dst)?;
            }
        }
        self.restore_temps(&mark);
        Ok(())
    }

    // ========================================================================
    // Places
    // ========================================================================

    fn resolve_simple_place(&mut self, place: &MirPlace) -> Result<SimplePlace, LoadError> {
        match self.resolve_place(place)? {
            ResolvedPlace::Static { root, slots, .. } => Ok(SimplePlace { root, slots }),
            ResolvedPlace::Dynamic { .. } => Err(unsupported(
                "batch",
                "a batch cannot reside behind a dynamically indexed array",
            )),
        }
    }

    fn resolve_place(&mut self, place: &MirPlace) -> Result<ResolvedPlace, LoadError> {
        let (mut root, mut cur_slots, mut cur_lid) = match place.base {
            MirPlaceBase::Local(id) => {
                if let Some(alias) = self.aliases.get(&id).cloned() {
                    match alias {
                        Alias::Place(aliased) => {
                            let base = self.resolve_place(&aliased)?;
                            return self.project_from(base, &place.projections);
                        }
                        Alias::OptionPayload(opt_place) => {
                            let base = self.resolve_place(&opt_place)?;
                            let inner_ty = match &opt_place.ty {
                                MirTy::Option(inner) => (**inner).clone(),
                                _ => {
                                    return Err(unsupported(
                                        "borrow",
                                        "option payload borrow on non-option",
                                    ));
                                }
                            };
                            let (inner_lid, inner_slots, inner_hlid) =
                                self.env.handle_layout(&inner_ty)?;
                            let payload_base = match base {
                                ResolvedPlace::Static {
                                    root: PlaceRoot::State(off),
                                    ..
                                } => ResolvedPlace::Static {
                                    root: PlaceRoot::State(off + 1),
                                    slots: inner_slots,
                                    layout: inner_lid,
                                    handle_layout: inner_hlid,
                                },
                                ResolvedPlace::Static {
                                    root: PlaceRoot::Reg(off),
                                    ..
                                } => ResolvedPlace::Static {
                                    root: PlaceRoot::Reg(off + 1),
                                    slots: inner_slots,
                                    layout: inner_lid,
                                    handle_layout: inner_hlid,
                                },
                                ResolvedPlace::Dynamic {
                                    root,
                                    root_slots,
                                    mut steps,
                                    ..
                                } => {
                                    steps.push(AccessStep::Slice {
                                        offset: 1,
                                        slots: inner_slots,
                                    });
                                    ResolvedPlace::Dynamic {
                                        root,
                                        root_slots,
                                        steps,
                                        leaf_slots: inner_slots,
                                        leaf_layout: inner_lid,
                                        leaf_handle_layout: inner_hlid,
                                    }
                                }
                            };
                            return self.project_from(payload_base, &place.projections);
                        }
                    }
                }
                let (off, slots, lid, _) = self.local_slots[id.0 as usize];
                (PlaceRoot::Reg(off), slots, lid)
            }
            MirPlaceBase::State(StateId(idx)) => {
                let (off, slots, lid) = self.env.state_offsets[idx as usize];
                (PlaceRoot::State(off), slots, lid)
            }
        };

        let hlid = self.env.layouts.get(cur_lid).has_handles.then_some(cur_lid);
        let initial = ResolvedPlace::Static {
            root,
            slots: cur_slots,
            layout: cur_lid,
            handle_layout: hlid,
        };
        let _ = (&mut root, &mut cur_slots, &mut cur_lid);
        self.project_from(initial, &place.projections)
    }

    fn project_from(
        &mut self,
        mut cur: ResolvedPlace,
        projections: &[MirProj],
    ) -> Result<ResolvedPlace, LoadError> {
        for proj in projections {
            match proj {
                MirProj::Field { index, ty, .. } => {
                    let cur_lid = match &cur {
                        ResolvedPlace::Static { layout, .. } => *layout,
                        ResolvedPlace::Dynamic { leaf_layout, .. } => *leaf_layout,
                    };
                    let (f_off, f_slots, _) = self
                        .env
                        .layouts
                        .field_slice(cur_lid, *index)
                        .ok_or_else(|| unsupported("field", "unknown field projection"))?;
                    let (f_lid, _, f_hlid) = self.env.handle_layout(ty)?;
                    cur = match cur {
                        ResolvedPlace::Static { root, .. } => ResolvedPlace::Static {
                            root: offset_root(root, f_off),
                            slots: f_slots,
                            layout: f_lid,
                            handle_layout: f_hlid,
                        },
                        ResolvedPlace::Dynamic {
                            root,
                            root_slots,
                            mut steps,
                            ..
                        } => {
                            steps.push(AccessStep::Slice {
                                offset: f_off,
                                slots: f_slots,
                            });
                            ResolvedPlace::Dynamic {
                                root,
                                root_slots,
                                steps,
                                leaf_slots: f_slots,
                                leaf_layout: f_lid,
                                leaf_handle_layout: f_hlid,
                            }
                        }
                    };
                }
                MirProj::Index { at, item_ty } => {
                    let cur_lid = match &cur {
                        ResolvedPlace::Static { layout, .. } => *layout,
                        ResolvedPlace::Dynamic { leaf_layout, .. } => *leaf_layout,
                    };
                    let kind = self.env.layouts.get(cur_lid).kind.clone();
                    let (item_lid, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                    match kind {
                        LayoutKind::FixedArray { len, .. } | LayoutKind::FixedBuf { len, .. } => {
                            if let MirExprKind::LitInt { value: n, .. } = at.kind
                                && n < u64::from(len)
                            {
                                let elem_off = (n as u32) * item_slots;
                                cur = match cur {
                                    ResolvedPlace::Static { root, .. } => ResolvedPlace::Static {
                                        root: offset_root(root, elem_off),
                                        slots: item_slots,
                                        layout: item_lid,
                                        handle_layout: item_hlid,
                                    },
                                    ResolvedPlace::Dynamic {
                                        root,
                                        root_slots,
                                        mut steps,
                                        ..
                                    } => {
                                        steps.push(AccessStep::Slice {
                                            offset: elem_off,
                                            slots: item_slots,
                                        });
                                        ResolvedPlace::Dynamic {
                                            root,
                                            root_slots,
                                            steps,
                                            leaf_slots: item_slots,
                                            leaf_layout: item_lid,
                                            leaf_handle_layout: item_hlid,
                                        }
                                    }
                                };
                            } else {
                                let idx_reg = self.eval_expr_reg(at)?;
                                let (root, root_slots, mut steps) = into_dynamic(cur);
                                steps.push(AccessStep::InlineIndex {
                                    idx_reg,
                                    len,
                                    item_slots,
                                });
                                cur = ResolvedPlace::Dynamic {
                                    root,
                                    root_slots,
                                    steps,
                                    leaf_slots: item_slots,
                                    leaf_layout: item_lid,
                                    leaf_handle_layout: item_hlid,
                                };
                            }
                        }
                        LayoutKind::Array { .. } => {
                            let idx_reg = self.eval_expr_reg(at)?;
                            let (root, root_slots, mut steps) = into_dynamic(cur);
                            steps.push(AccessStep::HeapArrayIndex {
                                idx_reg,
                                item_slots,
                                item_layout: item_hlid,
                            });
                            cur = ResolvedPlace::Dynamic {
                                root,
                                root_slots,
                                steps,
                                leaf_slots: item_slots,
                                leaf_layout: item_lid,
                                leaf_handle_layout: item_hlid,
                            };
                        }
                        _ => return Err(unsupported("index", "indexed place is not an array")),
                    }
                }
            }
        }
        Ok(cur)
    }

    // ========================================================================
    // Expressions
    // ========================================================================

    fn eval_top_into(&mut self, expr: &MirExpr, dst: u32) -> Result<(), LoadError> {
        let mark = self.temp_mark();
        self.eval_expr_into(expr, dst)?;
        self.restore_temps(&mark);
        Ok(())
    }

    fn eval_top_discard(&mut self, expr: &MirExpr) -> Result<(), LoadError> {
        let mark = self.temp_mark();
        self.eval_expr_discard(expr)?;
        self.restore_temps(&mark);
        Ok(())
    }

    fn emit_cond_jump_false(&mut self, cond: &MirExpr) -> Result<usize, LoadError> {
        let mark = self.temp_mark();
        let c = self.eval_expr_reg(cond)?;
        let jmp = self.emit(RegInstr::JumpIfFalse { cond: c, target: 0 });
        self.restore_temps(&mark);
        Ok(jmp)
    }

    fn eval_expr_discard(&mut self, expr: &MirExpr) -> Result<(), LoadError> {
        let (lid, slots, _) = self.env.handle_layout(&expr.ty)?;
        if slots == 0 {
            self.eval_expr_into(expr, 0)
        } else {
            let tmp = self.alloc_temp(lid);
            self.eval_expr_into(expr, tmp)
        }
    }

    /// Returns a register holding the evaluated result of `expr`, avoiding copies when `expr`
    /// is already a non-aliased local register or `IntWiden`/`OptionWiden`.
    fn eval_expr_reg(&mut self, expr: &MirExpr) -> Result<u32, LoadError> {
        match &expr.kind {
            MirExprKind::Local(id) if !self.aliases.contains_key(id) => {
                return Ok(self.local_slots[id.0 as usize].0);
            }
            MirExprKind::IntWiden { value, .. } | MirExprKind::OptionWiden { value, .. } => {
                return self.eval_expr_reg(value);
            }
            _ => {}
        }
        // Direct static field projection on a non-aliased local register: zero-copy slice!
        if let Some((PlaceRoot::Reg(off), _, _)) = self.try_static_read_slice(expr)? {
            return Ok(off);
        }
        let lid = self.env.layout(&expr.ty)?;
        let dst = self.alloc_temp(lid);
        self.eval_expr_into(expr, dst)?;
        Ok(dst)
    }

    /// If `expr` is a static chain of field/literal-fixed-index projections over a local,
    /// `self.config`, `self.rate` or `self.<field>`, returns its exact `(PlaceRoot, slots, hlid)`
    /// so we copy ONLY the requested leaf slice instead of the enclosing record!
    fn try_static_read_slice(
        &mut self,
        expr: &MirExpr,
    ) -> Result<Option<(PlaceRoot, u32, Option<LayoutId>)>, LoadError> {
        match &expr.kind {
            MirExprKind::Local(id) => {
                if let Some(alias) = self.aliases.get(id).cloned() {
                    let place = match alias {
                        Alias::Place(p) => self.resolve_place(&p)?,
                        Alias::OptionPayload(opt_p) => {
                            let inner = match &opt_p.ty {
                                MirTy::Option(i) => (**i).clone(),
                                _ => return Ok(None),
                            };
                            let (_, islots, ihlid) = self.env.handle_layout(&inner)?;
                            match self.resolve_place(&opt_p)? {
                                ResolvedPlace::Static { root, .. } => {
                                    return Ok(Some((offset_root(root, 1), islots, ihlid)));
                                }
                                ResolvedPlace::Dynamic { .. } => return Ok(None),
                            }
                        }
                    };
                    return match place {
                        ResolvedPlace::Static {
                            root,
                            slots,
                            handle_layout,
                            ..
                        } => Ok(Some((root, slots, handle_layout))),
                        ResolvedPlace::Dynamic { .. } => Ok(None),
                    };
                }
                let (off, slots, _, hlid) = self.local_slots[id.0 as usize];
                Ok(Some((PlaceRoot::Reg(off), slots, hlid)))
            }
            MirExprKind::Config => {
                let lid = self.env.config_layout;
                let hlid = self.env.layouts.get(lid).has_handles.then_some(lid);
                Ok(Some((PlaceRoot::State(0), self.env.config_slots, hlid)))
            }
            MirExprKind::Rate => Ok(Some((PlaceRoot::State(self.env.rate_offset), 1, None))),
            MirExprKind::State(StateId(idx)) => {
                let (off, slots, lid) = self.env.state_offsets[*idx as usize];
                let hlid = self.env.layouts.get(lid).has_handles.then_some(lid);
                Ok(Some((PlaceRoot::State(off), slots, hlid)))
            }
            MirExprKind::Field { of, index, .. } => {
                let Some((base_root, _, _)) = self.try_static_read_slice(of)? else {
                    return Ok(None);
                };
                let of_lid = self.env.layout(&of.ty)?;
                let Some((f_off, f_slots, _)) = self.env.layouts.field_slice(of_lid, *index) else {
                    return Ok(None);
                };
                let (_, _, hlid) = self.env.handle_layout(&expr.ty)?;
                Ok(Some((offset_root(base_root, f_off), f_slots, hlid)))
            }
            MirExprKind::Index { of, at } | MirExprKind::BufGet { buf: of, at } => {
                let MirExprKind::LitInt { value: n, .. } = at.kind else {
                    return Ok(None);
                };
                let len = match &of.ty {
                    MirTy::FixedArray(_, l) | MirTy::FixedBuf(_, l) => *l,
                    _ => return Ok(None),
                };
                if n >= u64::from(len) {
                    return Ok(None);
                }
                let Some((base_root, _, _)) = self.try_static_read_slice(of)? else {
                    return Ok(None);
                };
                let (_, item_slots, hlid) = self.env.handle_layout(&expr.ty)?;
                let elem_off = (n as u32) * item_slots;
                Ok(Some((offset_root(base_root, elem_off), item_slots, hlid)))
            }
            _ => Ok(None),
        }
    }

    fn eval_expr_into(&mut self, expr: &MirExpr, dst: u32) -> Result<(), LoadError> {
        if let Some((src_root, slots, hlid)) = self.try_static_read_slice(expr)? {
            self.copy_between(PlaceRoot::Reg(dst), src_root, slots, hlid);
            return Ok(());
        }

        match &expr.kind {
            MirExprKind::LitBool(b) => {
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: u64::from(*b),
                });
            }
            MirExprKind::LitInt { value, width } => {
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: width.wrap(*value),
                });
            }
            MirExprKind::LitText(text) => {
                self.emit(RegInstr::LoadText {
                    dst,
                    text: Arc::from(text.as_str()),
                });
            }
            MirExprKind::Const { index, .. } => {
                let c = &self.env.consts[*index];
                let (_, slots, _) = self.env.handle_layout(&c.ty)?;
                match &c.value {
                    MirConstValue::Bool(b) => {
                        self.emit(RegInstr::LoadImm {
                            dst,
                            value: u64::from(*b),
                        });
                    }
                    MirConstValue::Int { value, width } => {
                        self.emit(RegInstr::LoadImm {
                            dst,
                            value: width.wrap(*value),
                        });
                    }
                    MirConstValue::Text(s) => {
                        self.emit(RegInstr::LoadText {
                            dst,
                            text: Arc::from(s.as_str()),
                        });
                    }
                    MirConstValue::Enum { tag, .. } => {
                        self.emit(RegInstr::LoadImm {
                            dst,
                            value: u64::from(*tag),
                        });
                    }
                    MirConstValue::UnitVariant { tag, .. } => {
                        self.emit(RegInstr::Zero { dst, slots });
                        self.emit(RegInstr::LoadImm {
                            dst,
                            value: u64::from(*tag),
                        });
                    }
                }
            }
            MirExprKind::Format { parts } => {
                let mut compiled = Vec::with_capacity(parts.len());
                for part in parts {
                    match part {
                        MirFormatPart::Text(s) => {
                            if !s.is_empty() {
                                compiled.push(CompiledFormatPart::Literal(Arc::from(s.as_str())));
                            }
                        }
                        MirFormatPart::Value { expr, display } => {
                            let reg = self.eval_expr_reg(expr)?;
                            match display {
                                FormatDisplay::Plain => {
                                    let (lid, slots, _) = self.env.handle_layout(&expr.ty)?;
                                    compiled.push(CompiledFormatPart::Plain {
                                        reg,
                                        slots,
                                        layout: lid,
                                    });
                                }
                                FormatDisplay::TextEnum(name) => {
                                    let (idx, _) = self
                                        .env
                                        .types
                                        .enumeration(name)
                                        .ok_or_else(|| unsupported("format", "unknown enum"))?;
                                    compiled.push(CompiledFormatPart::TextEnum {
                                        reg,
                                        enum_idx: u32::try_from(idx).unwrap_or(u32::MAX),
                                    });
                                }
                                FormatDisplay::NumericEnum(name) => {
                                    let (idx, _) = self
                                        .env
                                        .types
                                        .enumeration(name)
                                        .ok_or_else(|| unsupported("format", "unknown enum"))?;
                                    compiled.push(CompiledFormatPart::NumericEnum {
                                        reg,
                                        enum_idx: u32::try_from(idx).unwrap_or(u32::MAX),
                                    });
                                }
                            }
                        }
                    }
                }
                self.emit(RegInstr::Format {
                    dst,
                    parts: compiled.into_boxed_slice(),
                });
            }
            MirExprKind::None => {
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                self.emit(RegInstr::Zero { dst, slots });
            }
            MirExprKind::WrapSome(inner) => {
                self.emit(RegInstr::LoadImm { dst, value: 1 });
                let (_, inner_slots, _) = self.env.handle_layout(&inner.ty)?;
                if inner_slots > 0 {
                    self.eval_expr_into(inner, dst + 1)?;
                } else {
                    self.eval_expr_discard(inner)?;
                }
            }
            MirExprKind::OptionWiden { value, .. } | MirExprKind::IntWiden { value, .. } => {
                self.eval_expr_into(value, dst)?;
            }
            MirExprKind::IntTrunc { value, to, .. } => {
                let src = self.eval_expr_reg(value)?;
                self.emit(RegInstr::Narrow {
                    dst,
                    src,
                    width: *to,
                });
            }
            MirExprKind::Local(id) => {
                // Only reached when `id` is an alias over a dynamic place.
                let Some(Alias::Place(place)) = self.aliases.get(id).cloned() else {
                    return Err(unsupported("local", "unresolved alias"));
                };
                let ResolvedPlace::Dynamic {
                    root,
                    root_slots,
                    steps,
                    leaf_slots,
                    leaf_handle_layout,
                    ..
                } = self.resolve_place(&place)?
                else {
                    unreachable!("static aliases handled by try_static_read_slice");
                };
                self.emit(RegInstr::LoadPlace {
                    dst,
                    root,
                    root_slots,
                    steps: steps.into_boxed_slice(),
                    leaf_slots,
                    leaf_layout: leaf_handle_layout,
                });
            }
            MirExprKind::Config | MirExprKind::Rate | MirExprKind::State(_) => {
                unreachable!("handled by try_static_read_slice");
            }
            MirExprKind::Field { of, index, .. } => {
                let of_lid = self.env.layout(&of.ty)?;
                let (f_off, f_slots, _) = self
                    .env
                    .layouts
                    .field_slice(of_lid, *index)
                    .ok_or_else(|| unsupported("field", "unknown field"))?;
                let (_, _, hlid) = self.env.handle_layout(&expr.ty)?;
                let base_reg = self.eval_expr_reg(of)?;
                self.copy_between(
                    PlaceRoot::Reg(dst),
                    PlaceRoot::Reg(base_reg + f_off),
                    f_slots,
                    hlid,
                );
            }
            MirExprKind::Index { of, at } => {
                let idx_reg = self.eval_expr_reg(at)?;
                let (_, item_slots, item_hlid) = self.env.handle_layout(&expr.ty)?;
                match &of.ty {
                    MirTy::FixedArray(_, len) | MirTy::FixedBuf(_, len) => {
                        let arr_reg = self.eval_expr_reg(of)?;
                        self.emit(RegInstr::IndexInline {
                            dst,
                            src: arr_reg,
                            idx_reg,
                            len: *len,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    }
                    MirTy::Array(..) => {
                        let arr_reg = self.eval_expr_reg(of)?;
                        self.emit(RegInstr::IndexHeapArray {
                            dst,
                            arr_reg,
                            idx_reg,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    }
                    _ => return Err(unsupported("index", "indexed value is not an array")),
                }
            }
            MirExprKind::BufGet { buf, at } => {
                let MirTy::FixedBuf(_, len) = &buf.ty else {
                    return Err(unsupported("buf-get", "not a fixed-buf"));
                };
                let idx_reg = self.eval_expr_reg(at)?;
                let (_, item_slots, item_hlid) = self.env.handle_layout(&expr.ty)?;
                let buf_reg = self.eval_expr_reg(buf)?;
                self.emit(RegInstr::IndexInline {
                    dst,
                    src: buf_reg,
                    idx_reg,
                    len: *len,
                    item_slots,
                    item_layout: item_hlid,
                });
            }
            MirExprKind::BufLength { buf, length } => {
                self.eval_expr_discard(buf)?;
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: u64::from(*length),
                });
            }
            MirExprKind::UnaryNot(inner) => {
                let src = self.eval_expr_reg(inner)?;
                self.emit(RegInstr::UnaryNot { dst, src });
            }
            MirExprKind::BitNot { value, width } => {
                let src = self.eval_expr_reg(value)?;
                self.emit(RegInstr::BitNot {
                    dst,
                    src,
                    width: *width,
                });
            }
            MirExprKind::Arith {
                op,
                width,
                left,
                right,
            } => {
                let lhs = self.eval_expr_reg(left)?;
                self.emit_arith_rhs(*op, *width, dst, lhs, right)?;
            }
            MirExprKind::Cmp { op, left, right } => {
                let (lid, slots, hlid) = self.env.handle_layout(&left.ty)?;
                let lhs = self.eval_expr_reg(left)?;
                let rhs = self.eval_expr_reg(right)?;
                if slots == 1 && hlid.is_none() {
                    let width = left.ty.width().unwrap_or(IntWidth::W64);
                    self.emit(compare(width, dst, *op, lhs, rhs));
                } else {
                    let eq = match op {
                        MirCmpOp::Eq => true,
                        MirCmpOp::Ne => false,
                        _ => return Err(unsupported("cmp", "ordering comparison on composite")),
                    };
                    self.emit(RegInstr::CmpEqVal {
                        dst,
                        eq,
                        lhs,
                        rhs,
                        slots,
                        layout: lid,
                    });
                }
            }
            MirExprKind::Logic { op, left, right } => {
                self.eval_expr_into(left, dst)?;
                let short = match op {
                    MirLogicOp::And => self.emit(RegInstr::JumpIfFalse {
                        cond: dst,
                        target: 0,
                    }),
                    MirLogicOp::Or => self.emit(RegInstr::JumpIfTrue {
                        cond: dst,
                        target: 0,
                    }),
                };
                self.eval_expr_into(right, dst)?;
                let end = self.here();
                self.patch_jump(short, end);
            }
            MirExprKind::Record { fields, .. } => {
                let rec_lid = self.env.layout(&expr.ty)?;
                let field_layouts = match &self.env.layouts.get(rec_lid).kind {
                    LayoutKind::Record { fields, .. } => fields.clone(),
                    _ => return Err(unsupported("record", "not a record layout")),
                };
                for ((_, f_expr), f_lay) in fields.iter().zip(&field_layouts) {
                    if f_lay.slots > 0 {
                        self.eval_expr_into(f_expr, dst + f_lay.offset)?;
                    } else {
                        self.eval_expr_discard(f_expr)?;
                    }
                }
            }
            MirExprKind::Variant { tag, fields, .. } => {
                let union_lid = self.env.layout(&expr.ty)?;
                let (total_slots, v_fields) = {
                    let info = self.env.layouts.get(union_lid);
                    let LayoutKind::Union { variants, .. } = &info.kind else {
                        return Err(unsupported("variant", "not a union layout"));
                    };
                    let v = variants
                        .get(usize::from(*tag))
                        .ok_or_else(|| unsupported("variant", "unknown variant tag"))?;
                    (info.slots, v.fields.clone())
                };
                self.emit(RegInstr::Zero {
                    dst,
                    slots: total_slots,
                });
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: u64::from(*tag),
                });
                for ((_, f_expr), f_lay) in fields.iter().zip(&v_fields) {
                    if f_lay.slots > 0 {
                        self.eval_expr_into(f_expr, dst + 1 + f_lay.offset)?;
                    } else {
                        self.eval_expr_discard(f_expr)?;
                    }
                }
            }
            MirExprKind::Enum { tag, .. } => {
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: u64::from(*tag),
                });
            }
            MirExprKind::Array {
                items,
                fixed,
                item_ty,
            } => {
                let (item_lid, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                if *fixed {
                    for (i, item) in items.iter().enumerate() {
                        let off = u32::try_from(i).unwrap_or(0) * item_slots;
                        if item_slots > 0 {
                            self.eval_expr_into(item, dst + off)?;
                        } else {
                            self.eval_expr_discard(item)?;
                        }
                    }
                } else {
                    let count = u32::try_from(items.len()).unwrap_or(0);
                    if count == 0 || item_slots == 0 {
                        for item in items {
                            self.eval_expr_discard(item)?;
                        }
                        self.emit(RegInstr::MakeHeapArray {
                            dst,
                            src: 0,
                            count,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    } else {
                        let fixed_ty = MirTy::FixedArray(Box::new(item_ty.clone()), count);
                        let staging_lid = self.env.layout(&fixed_ty)?;
                        let staging = self.alloc_temp(staging_lid);
                        let _ = item_lid;
                        for (i, item) in items.iter().enumerate() {
                            let off = u32::try_from(i).unwrap_or(0) * item_slots;
                            self.eval_expr_into(item, staging + off)?;
                        }
                        self.emit(RegInstr::MakeHeapArray {
                            dst,
                            src: staging,
                            count,
                            item_slots,
                            item_layout: item_hlid,
                        });
                    }
                }
            }
            MirExprKind::FixedBufNew {
                item_ty,
                length,
                fill,
            } => {
                let (_, item_slots, item_hlid) = self.env.handle_layout(item_ty)?;
                let fill_reg = self.eval_expr_reg(fill)?;
                self.emit(RegInstr::FillSlots {
                    dst: PlaceRoot::Reg(dst),
                    src: fill_reg,
                    item_slots,
                    count: *length,
                    item_layout: item_hlid,
                });
            }
            MirExprKind::BatchNew { item_ty, bound } => {
                let (_, item_slots, _) = self.env.handle_layout(item_ty)?;
                self.emit(RegInstr::NewBatch {
                    dst,
                    capacity: *bound,
                    item_slots,
                });
            }
            MirExprKind::Call { func_idx, args, .. } => {
                let sig = self.env.functions[*func_idx].clone();
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                self.compile_call(&sig, args, (slots > 0).then_some(dst))?;
            }
            MirExprKind::Method {
                method_idx, args, ..
            } => {
                let sig = self.env.methods[*method_idx].clone();
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                self.compile_call(&sig, args, (slots > 0).then_some(dst))?;
            }
            MirExprKind::BatchTake { target, item_ty } => {
                let batch = self.resolve_simple_place(target)?;
                let (_, item_slots, _) = self.env.handle_layout(item_ty)?;
                self.emit(RegInstr::BatchTake {
                    dst,
                    batch,
                    item_slots,
                });
            }
            MirExprKind::Intrinsic { kind, args } => {
                self.compile_intrinsic(*kind, args, dst)?;
            }
            MirExprKind::Ternary {
                cond,
                then,
                otherwise,
            } => {
                let cond_reg = self.eval_expr_reg(cond)?;
                let to_else = self.emit(RegInstr::JumpIfFalse {
                    cond: cond_reg,
                    target: 0,
                });
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                if slots > 0 {
                    self.eval_expr_into(then, dst)?;
                } else {
                    self.eval_expr_discard(then)?;
                }
                let to_end = self.emit(RegInstr::Jump(0));
                let else_pc = self.here();
                self.patch_jump(to_else, else_pc);
                if slots > 0 {
                    self.eval_expr_into(otherwise, dst)?;
                } else {
                    self.eval_expr_discard(otherwise)?;
                }
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
            }
            MirExprKind::IfSome {
                value,
                bind,
                some,
                none,
            } => {
                let opt_reg = self.eval_expr_reg(value)?;
                let to_none = self.emit(RegInstr::JumpIfFalse {
                    cond: opt_reg,
                    target: 0,
                });
                let (bind_dst, bind_slots, _, bind_hlid) = self.local_slots[bind.0 as usize];
                self.copy_between(
                    PlaceRoot::Reg(bind_dst),
                    PlaceRoot::Reg(opt_reg + 1),
                    bind_slots,
                    bind_hlid,
                );
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                if slots > 0 {
                    self.eval_expr_into(some, dst)?;
                } else {
                    self.eval_expr_discard(some)?;
                }
                let to_end = self.emit(RegInstr::Jump(0));
                let none_pc = self.here();
                self.patch_jump(to_none, none_pc);
                if slots > 0 {
                    self.eval_expr_into(none, dst)?;
                } else {
                    self.eval_expr_discard(none)?;
                }
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
            }
            MirExprKind::IfVariant {
                value,
                tag,
                binds,
                then,
                otherwise,
                ..
            } => {
                let val_lid = self.env.layout(&value.ty)?;
                let val_reg = self.eval_expr_reg(value)?;
                let tag_reg = self.alloc_temp(self.env.layouts.u64_id);
                let cond_reg = self.alloc_temp(self.env.layouts.u64_id);
                self.emit(RegInstr::LoadImm {
                    dst: tag_reg,
                    value: u64::from(*tag),
                });
                self.emit(RegInstr::CmpInt {
                    dst: cond_reg,
                    op: MirCmpOp::Eq,
                    lhs: val_reg,
                    rhs: tag_reg,
                });
                let to_else = self.emit(RegInstr::JumpIfFalse {
                    cond: cond_reg,
                    target: 0,
                });
                self.bind_variant_fields(val_lid, val_reg, *tag, binds)?;
                let (_, slots, _) = self.env.handle_layout(&expr.ty)?;
                if slots > 0 {
                    self.eval_expr_into(then, dst)?;
                } else {
                    self.eval_expr_discard(then)?;
                }
                let to_end = self.emit(RegInstr::Jump(0));
                let else_pc = self.here();
                self.patch_jump(to_else, else_pc);
                if slots > 0 {
                    self.eval_expr_into(otherwise, dst)?;
                } else {
                    self.eval_expr_discard(otherwise)?;
                }
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
            }
            MirExprKind::Required(inner) => {
                let opt_reg = self.eval_expr_reg(inner)?;
                let (_, inner_slots, inner_hlid) = self.env.handle_layout(&expr.ty)?;
                self.emit(RegInstr::Required {
                    dst,
                    src: opt_reg,
                    inner_slots,
                    inner_layout: inner_hlid,
                });
            }
        }
        Ok(())
    }

    fn emit_arith_rhs(
        &mut self,
        op: MirArithOp,
        width: IntWidth,
        dst: u32,
        lhs: u32,
        right: &MirExpr,
    ) -> Result<(), LoadError> {
        if let MirExprKind::LitInt { value, .. } = right.kind {
            self.emit(RegInstr::ArithImm {
                dst,
                op,
                width,
                lhs,
                rhs: value,
            });
        } else {
            let rhs = self.eval_expr_reg(right)?;
            self.emit(RegInstr::Arith {
                dst,
                op,
                width,
                lhs,
                rhs,
            });
        }
        Ok(())
    }

    fn compile_call(
        &mut self,
        sig: &CalleeSig,
        args: &[MirCallArg],
        dst: Option<u32>,
    ) -> Result<(), LoadError> {
        let mut arg_copies = Vec::with_capacity(args.len());
        let mut copy_outs = Vec::new();
        let mut writebacks: Vec<(ResolvedPlace, u32)> = Vec::new();

        for (arg, &(callee_off, slots, hlid, mutable)) in args.iter().zip(&sig.param_offsets) {
            if slots == 0 {
                self.eval_expr_discard(&arg.expr)?;
                continue;
            }
            let caller_src = self.eval_expr_reg(&arg.expr)?;
            arg_copies.push(CallArgCopy {
                caller_src,
                callee_off,
                slots,
                layout: hlid,
            });

            if mutable && let Some(place) = self.try_expr_as_place(&arg.expr)? {
                let arg_lid = self.env.layout(&arg.expr.ty)?;
                let staging = self.alloc_temp(arg_lid);
                copy_outs.push(CopyOut {
                    callee_off,
                    caller_dst: staging,
                    slots,
                    layout: hlid,
                });
                writebacks.push((place, staging));
            }
        }

        let ret_dst = dst
            .filter(|_| sig.ret_slots > 0)
            .map(|d| (d, sig.ret_slots));
        self.emit(RegInstr::Call {
            func: sig.func_id,
            args: arg_copies.into_boxed_slice(),
            ret_dst,
            copy_outs: copy_outs.into_boxed_slice(),
        });

        for (place, staging) in writebacks {
            match place {
                ResolvedPlace::Static {
                    root,
                    slots,
                    handle_layout,
                    ..
                } => {
                    self.copy_between(root, PlaceRoot::Reg(staging), slots, handle_layout);
                }
                ResolvedPlace::Dynamic {
                    root,
                    root_slots,
                    steps,
                    leaf_slots,
                    leaf_handle_layout,
                    ..
                } => {
                    self.emit(RegInstr::StorePlace {
                        root,
                        root_slots,
                        steps: steps.into_boxed_slice(),
                        src: staging,
                        leaf_slots,
                        leaf_layout: leaf_handle_layout,
                    });
                }
            }
        }
        Ok(())
    }

    fn try_expr_as_place(&mut self, expr: &MirExpr) -> Result<Option<ResolvedPlace>, LoadError> {
        let Some(mir_place) = expr_to_mir_place(expr) else {
            return Ok(None);
        };
        self.resolve_place(&mir_place).map(Some)
    }

    fn compile_intrinsic(
        &mut self,
        kind: MirIntrinsic,
        args: &[MirExpr],
        dst: u32,
    ) -> Result<(), LoadError> {
        match kind {
            MirIntrinsic::Min(width) => {
                let lhs = self.eval_expr_reg(&args[0])?;
                let rhs = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Min {
                    dst,
                    width,
                    lhs,
                    rhs,
                }));
            }
            MirIntrinsic::Max(width) => {
                let lhs = self.eval_expr_reg(&args[0])?;
                let rhs = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Max {
                    dst,
                    width,
                    lhs,
                    rhs,
                }));
            }
            MirIntrinsic::SaturatingSub(width) => {
                let lhs = self.eval_expr_reg(&args[0])?;
                let rhs = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::SaturatingSub {
                    dst,
                    width,
                    lhs,
                    rhs,
                }));
            }
            MirIntrinsic::CountOnes => {
                let src = self.eval_expr_reg(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::CountOnes { dst, src }));
            }
            MirIntrinsic::FromBool => {
                // `bool` already occupies 1 slot with value 0 or 1.
                self.eval_expr_into(&args[0], dst)?;
            }
            MirIntrinsic::MulDiv | MirIntrinsic::MulDivCeil => {
                let a = self.eval_expr_reg(&args[0])?;
                let b = self.eval_expr_reg(&args[1])?;
                let c = self.eval_expr_reg(&args[2])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::MulDiv {
                    dst,
                    a,
                    b,
                    c,
                    ceil: kind == MirIntrinsic::MulDivCeil,
                }));
            }
            MirIntrinsic::At => {
                let tick = self.eval_expr_reg(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::At { dst, tick }));
            }
            MirIntrinsic::One => {
                let tick = self.eval_expr_reg(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::One { dst, tick }));
            }
            MirIntrinsic::Over => {
                let start = self.eval_expr_reg(&args[0])?;
                let end = self.eval_expr_reg(&args[1])?;
                let settled = self.eval_expr_reg(&args[2])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Over {
                    dst,
                    start,
                    end,
                    settled,
                }));
            }
            MirIntrinsic::Join => {
                let lhs = self.eval_expr_reg(&args[0])?;
                let rhs = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Join { dst, lhs, rhs }));
            }
            MirIntrinsic::Mask => {
                let mut regs = Vec::with_capacity(args.len());
                for arg in args {
                    regs.push(self.eval_expr_reg(arg)?);
                }
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Mask {
                    dst,
                    args: regs.into_boxed_slice(),
                }));
            }
            MirIntrinsic::MaskHas => {
                let mask = self.eval_expr_reg(&args[0])?;
                let ch = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::MaskHas {
                    dst,
                    mask,
                    ch,
                }));
            }
            MirIntrinsic::MaskWith => {
                let mask = self.eval_expr_reg(&args[0])?;
                let ch = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::MaskWith {
                    dst,
                    mask,
                    ch,
                }));
            }
            MirIntrinsic::LevelsHigh => {
                let levels = self.eval_expr_reg(&args[0])?;
                let ch = self.eval_expr_reg(&args[1])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::LevelsHigh {
                    dst,
                    levels,
                    ch,
                }));
            }
            MirIntrinsic::MaxChannels => {
                self.emit(RegInstr::LoadImm {
                    dst,
                    value: u64::from(uiharu_core::MAX_CHANNELS),
                });
            }
            MirIntrinsic::Position => {
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Position { dst }));
            }
            MirIntrinsic::Seek => {
                let tick = self.eval_expr_reg(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Seek { tick }));
            }
            MirIntrinsic::BatchLength
            | MirIntrinsic::BatchCapacity
            | MirIntrinsic::BatchIsEmpty
            | MirIntrinsic::BatchIsFull
            | MirIntrinsic::BatchAt => {
                let batch_reg = self.eval_expr_reg(&args[0])?;
                let query = match kind {
                    MirIntrinsic::BatchLength => BatchQuery::Length,
                    MirIntrinsic::BatchCapacity => BatchQuery::Capacity,
                    MirIntrinsic::BatchIsEmpty => BatchQuery::IsEmpty,
                    MirIntrinsic::BatchIsFull => BatchQuery::IsFull,
                    _ => BatchQuery::At,
                };
                self.emit(RegInstr::BatchQuery {
                    dst,
                    batch_reg,
                    query,
                });
            }
            MirIntrinsic::Consumed => {
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::Consumed { dst }));
            }
            MirIntrinsic::TxId => {
                self.eval_expr_discard(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::TxId { dst }));
            }
            MirIntrinsic::TxPartial => {
                self.eval_expr_discard(&args[0])?;
                self.emit(RegInstr::Intrinsic(SyncIntrinsic::TxPartial { dst }));
            }
            MirIntrinsic::UnwrapOr => {
                let opt_reg = self.eval_expr_reg(&args[0])?;
                let (_, inner_slots, inner_hlid) = self.env.handle_layout(&args[1].ty)?;
                let to_default = self.emit(RegInstr::JumpIfFalse {
                    cond: opt_reg,
                    target: 0,
                });
                self.copy_between(
                    PlaceRoot::Reg(dst),
                    PlaceRoot::Reg(opt_reg + 1),
                    inner_slots,
                    inner_hlid,
                );
                let to_end = self.emit(RegInstr::Jump(0));
                let def_pc = self.here();
                self.patch_jump(to_default, def_pc);
                if inner_slots > 0 {
                    self.eval_expr_into(&args[1], dst)?;
                } else {
                    self.eval_expr_discard(&args[1])?;
                }
                let end_pc = self.here();
                self.patch_jump(to_end, end_pc);
            }
        }
        Ok(())
    }
}

/// The comparison of two integers of `width`.
fn compare(width: IntWidth, dst: u32, op: MirCmpOp, lhs: u32, rhs: u32) -> RegInstr {
    if width.signed() {
        RegInstr::CmpSigned { dst, op, lhs, rhs }
    } else {
        RegInstr::CmpInt { dst, op, lhs, rhs }
    }
}

fn offset_root(root: PlaceRoot, delta: u32) -> PlaceRoot {
    match root {
        PlaceRoot::Reg(off) => PlaceRoot::Reg(off + delta),
        PlaceRoot::State(off) => PlaceRoot::State(off + delta),
    }
}

fn into_dynamic(place: ResolvedPlace) -> (PlaceRoot, u32, Vec<AccessStep>) {
    match place {
        ResolvedPlace::Static { root, slots, .. } => (root, slots, Vec::new()),
        ResolvedPlace::Dynamic {
            root,
            root_slots,
            steps,
            ..
        } => (root, root_slots, steps),
    }
}

fn expr_may_alias_reg(expr: &MirExpr) -> bool {
    !matches!(
        expr.kind,
        MirExprKind::LitBool(_)
            | MirExprKind::LitInt { .. }
            | MirExprKind::LitText(_)
            | MirExprKind::Const { .. }
            | MirExprKind::None
            | MirExprKind::Enum { .. }
    )
}

fn expr_to_mir_place(expr: &MirExpr) -> Option<MirPlace> {
    match &expr.kind {
        MirExprKind::Local(id) => Some(MirPlace {
            base: MirPlaceBase::Local(*id),
            projections: Vec::new(),
            ty: expr.ty.clone(),
        }),
        MirExprKind::State(id) => Some(MirPlace {
            base: MirPlaceBase::State(*id),
            projections: Vec::new(),
            ty: expr.ty.clone(),
        }),
        MirExprKind::Field { of, index, name } => {
            let mut p = expr_to_mir_place(of)?;
            p.projections.push(MirProj::Field {
                index: *index,
                name: name.clone(),
                ty: expr.ty.clone(),
            });
            p.ty = expr.ty.clone();
            Some(p)
        }
        MirExprKind::Index { of, at } => {
            let mut p = expr_to_mir_place(of)?;
            p.projections.push(MirProj::Index {
                at: (**at).clone(),
                item_ty: expr.ty.clone(),
            });
            p.ty = expr.ty.clone();
            Some(p)
        }
        _ => None,
    }
}
