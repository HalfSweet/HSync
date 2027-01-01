// SPDX-License-Identifier: Apache-2.0

//! A module compiled into flat 3-address `u64`-slot register instructions, its layout table,
//! its ports and configuration, and the hook indices through which the runtime drives it.

use std::fmt;
use std::sync::Arc;

use serde_json::Value as Json;
use uiharu_core::SchemaId;
use uiharu_core::dsl::Partial;
use uiharu_ir::mir::{IntWidth, MirArithOp, MirCmpOp, TypeTable};
use uiharu_ir::{Category, Diagnostic, Module, RequireKind};

use crate::layout::{LayoutId, LayoutTable};

/// Why a module cannot be run.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// The module breaks the engine's rules; see [`uiharu_ir::validate`].
    #[error("the module breaks the engine's rules: {}", diagnostics(.0))]
    Invalid(Vec<Diagnostic>),
    /// A construct the interpreter does not run, or one the Rust backend would not emit
    /// either, with the path of the item it was found in.
    #[error("{path}: {message}")]
    Unsupported { path: String, message: String },
}

fn diagnostics(list: &[Diagnostic]) -> String {
    list.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

/// A function, method or thunk, by its index in [`Program::functions`].
pub type FuncId = u32;

/// The kind of decoder, by its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Logic samples, through the signal cursor.
    Logic,
    /// The events of an unframed lower stream.
    Stream,
    /// The frames of a framed lower stream, through its cursor.
    Bus,
}

/// Base storage of an lvalue place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceRoot {
    /// Frame-relative `u64` register offset.
    Reg(u32),
    /// Decoder-state `u64` slot offset.
    State(u32),
}

/// Static slice place with no dynamic indexing or heap indirection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimplePlace {
    pub root: PlaceRoot,
    pub slots: u32,
}

/// One projection step along a dynamic or heap-indexed place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessStep {
    /// Static inline slice offset (`offset`, `slots`) within a flat composite value.
    Slice { offset: u32, slots: u32 },
    /// Dynamic index read from `idx_reg` (`1` slot) into an inline `FixedArray` or `FixedBuf`.
    InlineIndex {
        idx_reg: u32,
        len: u32,
        item_slots: u32,
    },
    /// Dynamic index read from `idx_reg` (`1` slot) into a heap `Array` (`Bounded<T, N>`).
    HeapArrayIndex {
        idx_reg: u32,
        item_slots: u32,
        item_layout: Option<LayoutId>,
    },
}

/// A question asked of a batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchQuery {
    Length,
    Capacity,
    IsEmpty,
    IsFull,
    At,
}

/// Compiled segment of a formatted string message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompiledFormatPart {
    Literal(Arc<str>),
    Plain {
        reg: u32,
        slots: u32,
        layout: LayoutId,
    },
    TextEnum {
        reg: u32,
        enum_idx: u32,
    },
    NumericEnum {
        reg: u32,
        enum_idx: u32,
    },
}

/// Pure/synchronous runtime helper instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncIntrinsic {
    Min {
        dst: u32,
        width: IntWidth,
        lhs: u32,
        rhs: u32,
    },
    Max {
        dst: u32,
        width: IntWidth,
        lhs: u32,
        rhs: u32,
    },
    SaturatingSub {
        dst: u32,
        width: IntWidth,
        lhs: u32,
        rhs: u32,
    },
    CountOnes {
        dst: u32,
        src: u32,
    },
    MulDiv {
        dst: u32,
        a: u32,
        b: u32,
        c: u32,
        ceil: bool,
    },
    At {
        dst: u32,
        tick: u32,
    },
    One {
        dst: u32,
        tick: u32,
    },
    Over {
        dst: u32,
        start: u32,
        end: u32,
        settled: u32,
    },
    Join {
        dst: u32,
        lhs: u32,
        rhs: u32,
    },
    /// `args` are register offsets of `Option<u8>` (`2` slots each: `[is_some, ch]`).
    Mask {
        dst: u32,
        args: Box<[u32]>,
    },
    MaskHas {
        dst: u32,
        mask: u32,
        ch: u32,
    },
    MaskWith {
        dst: u32,
        mask: u32,
        ch: u32,
    },
    LevelsHigh {
        dst: u32,
        levels: u32,
        ch: u32,
    },
    Position {
        dst: u32,
    },
    Seek {
        tick: u32,
    },
    Consumed {
        dst: u32,
    },
    TxId {
        dst: u32,
    },
    TxPartial {
        dst: u32,
    },
}

/// Mutable parameter copy-out metadata (`callee_param_off` -> `caller_dst_off`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyOut {
    pub callee_off: u32,
    pub caller_dst: u32,
    pub slots: u32,
    pub layout: Option<LayoutId>,
}

/// Argument copy descriptor for a synchronous or async call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallArgCopy {
    pub caller_src: u32,
    pub callee_off: u32,
    pub slots: u32,
    pub layout: Option<LayoutId>,
}

/// Awaited runtime operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AwaitOp {
    NextChange {
        dst: Option<u32>,
        mask: u32,
    },
    NextChangeBefore {
        dst: Option<u32>,
        mask: u32,
        until: u32,
    },
    Sample {
        dst: Option<u32>,
    },
    Next {
        dst: Option<u32>,
        event_layout: LayoutId,
        event_slots: u32,
    },
    Item {
        dst: Option<u32>,
        item_layout: LayoutId,
        item_slots: u32,
    },
    ItemOrEnd {
        dst: Option<u32>,
        item_layout: LayoutId,
        item_slots: u32,
    },
    Drain,
    Emit {
        event_reg: u32,
        event_slots: u32,
        at_reg: Option<u32>,
    },
}

/// Flat 3-address register VM instruction operating on `u64` slots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegInstr {
    LoadImm {
        dst: u32,
        value: u64,
    },
    Zero {
        dst: u32,
        slots: u32,
    },
    LoadText {
        dst: u32,
        text: Arc<str>,
    },
    CopyReg {
        dst: u32,
        src: u32,
        slots: u32,
        layout: Option<LayoutId>,
    },
    LoadState {
        dst: u32,
        state_off: u32,
        slots: u32,
        layout: Option<LayoutId>,
    },
    StoreState {
        state_off: u32,
        src: u32,
        slots: u32,
        layout: Option<LayoutId>,
    },
    LoadPlace {
        dst: u32,
        root: PlaceRoot,
        root_slots: u32,
        steps: Box<[AccessStep]>,
        leaf_slots: u32,
        leaf_layout: Option<LayoutId>,
    },
    StorePlace {
        root: PlaceRoot,
        root_slots: u32,
        steps: Box<[AccessStep]>,
        src: u32,
        leaf_slots: u32,
        leaf_layout: Option<LayoutId>,
    },
    FillSlots {
        dst: PlaceRoot,
        src: u32,
        item_slots: u32,
        count: u32,
        item_layout: Option<LayoutId>,
    },
    IndexInline {
        dst: u32,
        src: u32,
        idx_reg: u32,
        len: u32,
        item_slots: u32,
        item_layout: Option<LayoutId>,
    },
    MakeHeapArray {
        dst: u32,
        src: u32,
        count: u32,
        item_slots: u32,
        item_layout: Option<LayoutId>,
    },
    IndexHeapArray {
        dst: u32,
        arr_reg: u32,
        idx_reg: u32,
        item_slots: u32,
        item_layout: Option<LayoutId>,
    },
    HeapArrayLen {
        dst: u32,
        arr_reg: u32,
    },
    Arith {
        dst: u32,
        op: MirArithOp,
        width: IntWidth,
        lhs: u32,
        rhs: u32,
    },
    ArithImm {
        dst: u32,
        op: MirArithOp,
        width: IntWidth,
        lhs: u32,
        rhs: u64,
    },
    UnaryNot {
        dst: u32,
        src: u32,
    },
    BitNot {
        dst: u32,
        src: u32,
        width: IntWidth,
    },
    Narrow {
        dst: u32,
        src: u32,
        width: IntWidth,
    },
    CmpInt {
        dst: u32,
        op: MirCmpOp,
        lhs: u32,
        rhs: u32,
    },
    /// [`RegInstr::CmpInt`] of two signed integers.
    CmpSigned {
        dst: u32,
        op: MirCmpOp,
        lhs: u32,
        rhs: u32,
    },
    CmpEqVal {
        dst: u32,
        eq: bool,
        lhs: u32,
        rhs: u32,
        slots: u32,
        layout: LayoutId,
    },
    IsIn {
        dst: u32,
        src: u32,
        values: Box<[u64]>,
    },
    Jump(u32),
    JumpIfFalse {
        cond: u32,
        target: u32,
    },
    JumpIfTrue {
        cond: u32,
        target: u32,
    },
    Required {
        dst: u32,
        src: u32,
        inner_slots: u32,
        inner_layout: Option<LayoutId>,
    },
    Format {
        dst: u32,
        parts: Box<[CompiledFormatPart]>,
    },
    Intrinsic(SyncIntrinsic),
    NewBatch {
        dst: u32,
        capacity: u32,
        item_slots: u32,
    },
    BatchPush {
        batch: SimplePlace,
        item_reg: u32,
        item_slots: u32,
        item_layout: Option<LayoutId>,
        at_reg: u32,
    },
    BatchClear {
        batch: SimplePlace,
    },
    BatchTake {
        dst: u32,
        batch: SimplePlace,
        item_slots: u32,
    },
    BatchQuery {
        dst: u32,
        batch_reg: u32,
        query: BatchQuery,
    },
    Call {
        func: FuncId,
        args: Box<[CallArgCopy]>,
        ret_dst: Option<(u32, u32)>,
        copy_outs: Box<[CopyOut]>,
    },
    Ret {
        src: Option<(u32, u32)>,
    },
    Await(AwaitOp),
}

/// A compiled function, method or initializer/port thunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub code: Vec<RegInstr>,
    /// Total `u64` register slots required by a frame of this function.
    pub frame_slots: u32,
    /// Slot count of the return value.
    pub ret_slots: u32,
    /// `(slot_offset, layout_id)` roots inside this frame that may hold [`crate::layout::Heap`]
    /// handles (empty for pure-`u64` functions).
    pub gc_roots: Vec<(u32, LayoutId)>,
    pub is_async: bool,
}

/// The hooks of a decoder, by compiled function index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hooks {
    pub run: Option<FuncId>,
    pub transaction: Option<FuncId>,
    pub recover: Option<FuncId>,
    pub hold: Option<FuncId>,
    pub on_gap: Option<FuncId>,
    pub on_end: Option<FuncId>,
    pub on_progress: Option<FuncId>,
}

/// A field of the decoder's state and the thunk computing its initial value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateField {
    pub name: String,
    pub offset: u32,
    pub slots: u32,
    pub layout: LayoutId,
    pub init: FuncId,
}

/// A property the output declares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prop {
    pub key: String,
    pub value: FuncId,
    pub layout: LayoutId,
    pub slots: u32,
}

/// A requirement on the lower stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Require {
    pub key: String,
    pub kind: RequireKind,
    pub values: Vec<(FuncId, LayoutId, u32)>,
}

/// How the lower stream of a bus decoder frames its traffic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramingData {
    pub begin: String,
    pub items: Vec<String>,
    pub end: String,
    pub id: String,
    pub partial: Option<String>,
    pub reason: String,
    pub normal: Vec<String>,
    pub unframed: Option<u64>,
    pub item_layout: LayoutId,
    pub item_slots: u32,
}

/// The input port of the decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Logic,
    Stream {
        schema: SchemaId,
        event_layout: LayoutId,
        event_slots: u32,
    },
    Bus {
        schema: SchemaId,
        framing: Box<FramingData>,
    },
}

/// The reasons `recover` gets for each cut, as variants of the reason enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub incomplete: u16,
    pub truncated: u16,
    pub missing: u16,
    pub gap: u16,
    pub end: u16,
}

/// A module, loaded: everything the interpreter needs to build and run its decoder.
pub struct Program {
    pub(crate) name: String,
    pub(crate) category: Category,
    pub(crate) kind: Kind,
    pub(crate) types: TypeTable,
    pub(crate) layouts: LayoutTable,
    pub(crate) functions: Vec<Function>,
    pub(crate) hooks: Hooks,
    pub(crate) config_ty: String,
    pub(crate) config_layout: LayoutId,
    pub(crate) config_slots: u32,
    pub(crate) rate_offset: u32,
    pub(crate) total_state_slots: u32,
    pub(crate) state_gc_roots: Vec<(u32, LayoutId)>,
    pub(crate) defaults: Json,
    pub(crate) validate: Option<FuncId>,
    pub(crate) state: Vec<StateField>,
    pub(crate) props: Vec<Prop>,
    pub(crate) requires: Vec<Require>,
    pub(crate) input: Input,
    pub(crate) output: SchemaId,
    pub(crate) event_ty: String,
    pub(crate) event_layout: LayoutId,
    pub(crate) partial: Partial,
    pub(crate) recovery: Option<Recovery>,
}

impl fmt::Debug for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Program")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("functions", &self.functions.len())
            .finish_non_exhaustive()
    }
}

impl Program {
    /// Loads `module`: checks it against the engine's rules, lowers it to Typed ANF MIR, and
    /// compiles it to flat register instructions.
    pub fn load(module: &Module) -> Result<Self, LoadError> {
        let diagnostics = uiharu_ir::validate(module);
        if !diagnostics.is_empty() {
            return Err(LoadError::Invalid(diagnostics));
        }
        crate::compile::load(module)
    }

    /// The module's name: the decoder's, as the registry names it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the catalog lists the decoder.
    pub fn category(&self) -> Category {
        self.category
    }

    /// What the decoder reads.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The schema of what the decoder reads; `None` for logic samples.
    pub fn input_schema(&self) -> Option<SchemaId> {
        match &self.input {
            Input::Logic => None,
            Input::Stream { schema, .. } | Input::Bus { schema, .. } => Some(*schema),
        }
    }

    /// The schema of the events the decoder emits.
    pub fn output_schema(&self) -> SchemaId {
        self.output
    }

    /// The `kind` tags of the events, in the order the contract declares them.
    pub fn event_kinds(&self) -> Vec<String> {
        self.types
            .union(&self.event_ty)
            .map(|(_, def)| def.variants.iter().map(|v| v.name.clone()).collect())
            .unwrap_or_default()
    }

    /// The default configuration, as JSON.
    pub fn defaults(&self) -> &Json {
        &self.defaults
    }

    /// The declared types.
    pub fn types(&self) -> &TypeTable {
        &self.types
    }

    /// The name of the configuration record.
    pub fn config_type(&self) -> &str {
        &self.config_ty
    }

    pub(crate) fn function(&self, id: FuncId) -> &Function {
        &self.functions[id as usize]
    }
}
