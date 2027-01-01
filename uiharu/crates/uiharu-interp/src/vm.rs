// SPDX-License-Identifier: Apache-2.0

//! Flat `u64`-slot register virtual machine for [`uiharu_interp`].
//!
//! State (`Vec<u64>`) and the variable-length side [`Heap`] are borrowed once per synchronous
//! instruction burst and dropped before every `.await` suspension point, eliminating
//! per-instruction `RefCell` traffic and per-value `Rc` allocations. Backward jumps consume a
//! per-yield step budget so data-dependent loops in dynamically loaded IR cannot freeze the
//! host thread.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use uiharu_core::dsl::{
    BusIo, Cut, LogicDecoder, LogicIo, Read, ReadError, StreamDecoder, StreamIo, Timed,
    Transaction, mul_div, mul_div_ceil,
};
use uiharu_core::{ChannelMask, Levels, Provenance, Tick, TickRange};
use uiharu_ir::mir::{IntWidth, MirCmpOp};

use crate::event::DynEvent;
use crate::framer::DynFramer;
use crate::json;
use crate::layout::{FrameItem, Heap, LayoutId, LayoutTable, arith, saturating_sub};
use crate::node::{LogicDriver, StreamDriver};
use crate::program::{
    AccessStep, AwaitOp, BatchQuery, CompiledFormatPart, CopyOut, FuncId, PlaceRoot, Program,
    RegInstr, SimplePlace, SyncIntrinsic,
};

/// Maximum backward jumps permitted within a single synchronous burst between `.await` yields.
const MAX_SYNC_BACKJUMPS: u32 = 4_000_000;

/// What stops a function: a cut of the body, which the main loop closes, or an internal/budget
/// fault of the interpreter, which ends decoding.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Fault {
    Cut(Cut),
    Internal(String),
}

impl From<Cut> for Fault {
    fn from(cut: Cut) -> Self {
        Fault::Cut(cut)
    }
}

impl From<ReadError> for Fault {
    fn from(error: ReadError) -> Self {
        Fault::Cut(Cut::from(error))
    }
}

fn internal(message: impl Into<String>) -> Fault {
    Fault::Internal(message.into())
}

/// Shared fault sink where an interpreted decoder reports runtime faults (such as state
/// mutation inside `hold()` or exceeding the synchronous loop step budget).
#[derive(Clone, Debug, Default)]
pub struct FaultHandle(Rc<RefCell<Option<String>>>);

impl FaultHandle {
    /// The first fault reported, if any.
    pub fn get(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    /// Records `message` unless an earlier fault was already recorded.
    pub fn report(&self, message: String) {
        let mut fault = self.0.borrow_mut();
        if fault.is_none() {
            *fault = Some(message);
        }
    }
}

/// Runtime I/O context available to an execution.
pub(crate) enum Cx<'a, 'b> {
    None,
    Logic {
        decoder: &'a mut LogicDriver,
        io: &'a mut LogicIo<DynEvent>,
    },
    Stream {
        decoder: &'a mut StreamDriver,
        io: &'a mut StreamIo<DynEvent, DynEvent>,
    },
    Bus {
        io: &'a mut BusIo<DynEvent>,
        tx: Option<&'a mut Transaction<'b, DynEvent, DynFramer>>,
    },
}

#[derive(Clone)]
struct Frame {
    func: FuncId,
    pc: usize,
    base: usize,
    /// Where to copy the callee's return value in the caller's frame (`(caller_dst, slots)`).
    caller_ret: Option<(u32, u32)>,
    /// Mutable parameter copy-outs back into the caller's frame upon `Ret`.
    caller_outs: Box<[CopyOut]>,
}

enum BurstExit {
    Finished,
    Await(AwaitOp),
}

/// Decoder state and register execution engine.
pub(crate) struct Machine {
    pub(crate) program: Arc<Program>,
    state: RefCell<Vec<u64>>,
    heap: RefCell<Heap>,
    pub(crate) framer: Option<DynFramer>,
    fault: FaultHandle,
    faulted: Cell<bool>,
}

impl Machine {
    pub(crate) fn new(
        program: Arc<Program>,
        state: Vec<u64>,
        heap: Heap,
        framer: Option<DynFramer>,
        fault: FaultHandle,
    ) -> Self {
        Self {
            program,
            state: RefCell::new(state),
            heap: RefCell::new(heap),
            framer,
            fault,
            faulted: Cell::new(false),
        }
    }

    /// Creates a detached machine without decoder state for `validate`, `props` and `requires`.
    pub(crate) fn detached(program: Arc<Program>, heap: Heap) -> Self {
        Self::new(program, Vec::new(), heap, None, FaultHandle::default())
    }

    pub(crate) fn borrow_heap(&self) -> std::cell::Ref<'_, Heap> {
        self.heap.borrow()
    }

    pub(crate) fn into_heap(self) -> Heap {
        self.heap.into_inner()
    }

    pub(crate) fn write_state_slice(&self, offset: u32, values: &[u64]) {
        let start = offset as usize;
        let end = start + values.len();
        self.state.borrow_mut()[start..end].copy_from_slice(values);
    }

    pub(crate) fn record(&self, fault: Fault) {
        if let Fault::Internal(message) = fault {
            self.faulted.set(true);
            self.fault.report(message);
        }
    }

    /// Executes a synchronous function on flat `args` into `out`.
    pub(crate) fn execute_sync(
        &self,
        func: FuncId,
        args: &[u64],
        out: &mut [u64],
    ) -> Result<(), Fault> {
        let mut cx = Cx::None;
        let future = std::pin::pin!(self.execute(&mut cx, func, args, out));
        match future.poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(result) => result,
            Poll::Pending => Err(internal("a synchronous function waited")),
        }
    }

    /// Calls the synchronous `hold()` hook (`Option<u64>` -> `[is_some, tick]`).
    pub(crate) fn hold(&self) -> Option<u64> {
        let hook = self.program.hooks.hold?;
        let mut out = [0u64; 2];
        match self.execute_sync(hook, &[], &mut out) {
            Ok(()) => (out[0] != 0).then_some(out[1]),
            Err(fault) => {
                self.record(fault);
                None
            }
        }
    }

    /// Runs an async lifecycle hook with runtime I/O handles.
    pub(crate) async fn hook(
        &self,
        cx: &mut Cx<'_, '_>,
        func: Option<FuncId>,
        args: &[u64],
    ) -> Result<(), Cut> {
        let Some(func) = func else {
            return Ok(());
        };
        if self.faulted.get() {
            return Ok(());
        }
        let mut discard = [];
        match self.execute(cx, func, args, &mut discard).await {
            Ok(()) => Ok(()),
            Err(Fault::Cut(cut)) => Err(cut),
            Err(fault) => {
                self.record(fault);
                Ok(())
            }
        }
    }

    pub(crate) async fn execute(
        &self,
        cx: &mut Cx<'_, '_>,
        func: FuncId,
        args: &[u64],
        out: &mut [u64],
    ) -> Result<(), Fault> {
        let writable = !matches!(cx, Cx::None);
        let entry = self.program.function(func);
        let mut regs = vec![0u64; entry.frame_slots as usize];
        if !args.is_empty() {
            regs[..args.len()].copy_from_slice(args);
        }
        let mut frames: Vec<Frame> = Vec::new();
        let mut frame = Frame {
            func,
            pc: 0,
            base: 0,
            caller_ret: None,
            caller_outs: Box::new([]),
        };
        let mut fuel: u32 = MAX_SYNC_BACKJUMPS;

        loop {
            let exit = {
                let mut state = self.state.borrow_mut();
                let mut heap = self.heap.borrow_mut();
                self.run_burst(
                    cx,
                    writable,
                    &mut state,
                    &mut heap,
                    &mut regs,
                    &mut frames,
                    &mut frame,
                    &mut fuel,
                    out,
                )?
            };
            match exit {
                BurstExit::Finished => return Ok(()),
                BurstExit::Await(op) => {
                    if self.heap.borrow().should_collect() {
                        self.collect_garbage(&regs, &frames, &frame);
                    }
                    fuel = MAX_SYNC_BACKJUMPS;
                    self.perform_await(cx, op, &mut regs, frame.base).await?;
                }
            }
        }
    }

    fn collect_garbage(&self, regs: &[u64], frames: &[Frame], current: &Frame) {
        let state = self.state.borrow();
        let mut heap = self.heap.borrow_mut();
        let layouts = &self.program.layouts;
        let mut roots: Vec<(LayoutId, &[u64])> = Vec::new();
        for &(off, lid) in &self.program.state_gc_roots {
            let slots = layouts.get(lid).slots as usize;
            let start = off as usize;
            if let Some(sub) = state.get(start..start + slots) {
                roots.push((lid, sub));
            }
        }
        for f in frames.iter().chain(std::iter::once(current)) {
            let fn_obj = self.program.function(f.func);
            for &(off, lid) in &fn_obj.gc_roots {
                let slots = layouts.get(lid).slots as usize;
                let start = f.base + off as usize;
                if let Some(sub) = regs.get(start..start + slots) {
                    roots.push((lid, sub));
                }
            }
        }
        heap.collect(layouts, roots);
    }

    #[allow(clippy::too_many_arguments)]
    fn run_burst(
        &self,
        cx: &mut Cx<'_, '_>,
        writable: bool,
        state: &mut [u64],
        heap: &mut Heap,
        regs: &mut Vec<u64>,
        frames: &mut Vec<Frame>,
        frame: &mut Frame,
        fuel: &mut u32,
        top_out: &mut [u64],
    ) -> Result<BurstExit, Fault> {
        let program = &*self.program;
        let layouts = &program.layouts;

        loop {
            let function = program.function(frame.func);
            let cur_pc = frame.pc;
            let Some(instr) = function.code.get(cur_pc) else {
                return Err(internal(format!("{} ran off its code", function.name)));
            };
            frame.pc = cur_pc + 1;
            let base = frame.base;

            match instr {
                RegInstr::LoadImm { dst, value } => {
                    regs[base + *dst as usize] = *value;
                }
                RegInstr::Zero { dst, slots } => {
                    let s = base + *dst as usize;
                    regs[s..s + *slots as usize].fill(0);
                }
                RegInstr::LoadText { dst, text } => {
                    regs[base + *dst as usize] = heap.alloc_text(Arc::clone(text));
                }
                RegInstr::CopyReg {
                    dst,
                    src,
                    slots,
                    layout,
                } => {
                    let n = *slots as usize;
                    let s = base + *src as usize;
                    let d = base + *dst as usize;
                    if s != d && n > 0 {
                        regs.copy_within(s..s + n, d);
                        if let Some(lid) = layout {
                            heap.mark_shared(layouts, *lid, &regs[d..d + n]);
                        }
                    }
                }
                RegInstr::LoadState {
                    dst,
                    state_off,
                    slots,
                    layout,
                } => {
                    let n = *slots as usize;
                    let s = *state_off as usize;
                    let d = base + *dst as usize;
                    regs[d..d + n].copy_from_slice(&state[s..s + n]);
                    if let Some(lid) = layout {
                        heap.mark_shared(layouts, *lid, &regs[d..d + n]);
                    }
                }
                RegInstr::StoreState {
                    state_off,
                    src,
                    slots,
                    layout,
                } => {
                    if !writable {
                        return Err(internal("the decoder's state is changed outside its body"));
                    }
                    let n = *slots as usize;
                    let s = base + *src as usize;
                    let d = *state_off as usize;
                    state[d..d + n].copy_from_slice(&regs[s..s + n]);
                    if let Some(lid) = layout {
                        heap.mark_shared(layouts, *lid, &state[d..d + n]);
                    }
                }
                RegInstr::LoadPlace {
                    dst,
                    root,
                    root_slots,
                    steps,
                    leaf_slots,
                    leaf_layout,
                } => {
                    let idx_vals = gather_step_indices(regs, base, steps);
                    let src_slice: &[u64] = match root {
                        PlaceRoot::Reg(off) => {
                            let s = base + *off as usize;
                            &regs[s..s + *root_slots as usize]
                        }
                        PlaceRoot::State(off) => {
                            let s = *off as usize;
                            &state[s..s + *root_slots as usize]
                        }
                    };
                    let leaf = read_steps(heap, src_slice, steps, &idx_vals)?;
                    let d = base + *dst as usize;
                    let n = *leaf_slots as usize;
                    let temp_copy = leaf.to_vec();
                    regs[d..d + n].copy_from_slice(&temp_copy);
                    if let Some(lid) = leaf_layout {
                        heap.mark_shared(layouts, *lid, &regs[d..d + n]);
                    }
                }
                RegInstr::StorePlace {
                    root,
                    root_slots,
                    steps,
                    src,
                    leaf_slots,
                    leaf_layout,
                } => {
                    if matches!(root, PlaceRoot::State(_)) && !writable {
                        return Err(internal("the decoder's state is changed outside its body"));
                    }
                    let idx_vals = gather_step_indices(regs, base, steps);
                    let s = base + *src as usize;
                    let value = regs[s..s + *leaf_slots as usize].to_vec();
                    match root {
                        PlaceRoot::Reg(off) => {
                            let r = base + *off as usize;
                            write_steps(
                                layouts,
                                heap,
                                &mut regs[r..r + *root_slots as usize],
                                steps,
                                &idx_vals,
                                &value,
                                *leaf_layout,
                            )?;
                        }
                        PlaceRoot::State(off) => {
                            let r = *off as usize;
                            write_steps(
                                layouts,
                                heap,
                                &mut state[r..r + *root_slots as usize],
                                steps,
                                &idx_vals,
                                &value,
                                *leaf_layout,
                            )?;
                        }
                    }
                }
                RegInstr::FillSlots {
                    dst,
                    src,
                    item_slots,
                    count,
                    item_layout,
                } => {
                    if matches!(dst, PlaceRoot::State(_)) && !writable {
                        return Err(internal("the decoder's state is changed outside its body"));
                    }
                    let step = *item_slots as usize;
                    if step > 0 && *count > 0 {
                        let s = base + *src as usize;
                        let item = regs[s..s + step].to_vec();
                        let target = match dst {
                            PlaceRoot::Reg(off) => {
                                let d = base + *off as usize;
                                &mut regs[d..d + step * (*count as usize)]
                            }
                            PlaceRoot::State(off) => {
                                let d = *off as usize;
                                &mut state[d..d + step * (*count as usize)]
                            }
                        };
                        for i in 0..*count as usize {
                            let sub = &mut target[i * step..(i + 1) * step];
                            sub.copy_from_slice(&item);
                            if let Some(lid) = item_layout {
                                heap.mark_shared(layouts, *lid, sub);
                            }
                        }
                    }
                }
                RegInstr::IndexInline {
                    dst,
                    src,
                    idx_reg,
                    len,
                    item_slots,
                    item_layout,
                } => {
                    let idx = regs[base + *idx_reg as usize];
                    if idx >= u64::from(*len) {
                        return Err(internal(format!(
                            "index {idx} is out of range for length {len}"
                        )));
                    }
                    let step = *item_slots as usize;
                    if step > 0 {
                        let s = base + *src as usize + (idx as usize) * step;
                        let d = base + *dst as usize;
                        if s != d {
                            regs.copy_within(s..s + step, d);
                        }
                        if let Some(lid) = item_layout {
                            heap.mark_shared(layouts, *lid, &regs[d..d + step]);
                        }
                    }
                }
                RegInstr::MakeHeapArray {
                    dst,
                    src,
                    count,
                    item_slots,
                    item_layout,
                } => {
                    let total = (*count as usize) * (*item_slots as usize);
                    let data = if total == 0 {
                        Vec::new()
                    } else {
                        let s = base + *src as usize;
                        let slice = regs[s..s + total].to_vec();
                        if let Some(lid) = item_layout {
                            let step = *item_slots as usize;
                            for chunk in slice.chunks_exact(step) {
                                heap.mark_shared(layouts, *lid, chunk);
                            }
                        }
                        slice
                    };
                    regs[base + *dst as usize] = heap.alloc_array(*count, *item_slots, data);
                }
                RegInstr::IndexHeapArray {
                    dst,
                    arr_reg,
                    idx_reg,
                    item_slots,
                    item_layout,
                } => {
                    let h = regs[base + *arr_reg as usize];
                    let idx = regs[base + *idx_reg as usize];
                    let Some(arr) = heap.array(h) else {
                        return Err(internal("invalid array handle"));
                    };
                    if idx >= u64::from(arr.len) {
                        return Err(internal(format!(
                            "index {idx} is out of range for length {}",
                            arr.len
                        )));
                    }
                    let step = *item_slots as usize;
                    if step > 0 {
                        let start = (idx as usize) * step;
                        let item = arr.data[start..start + step].to_vec();
                        let d = base + *dst as usize;
                        regs[d..d + step].copy_from_slice(&item);
                        if let Some(lid) = item_layout {
                            heap.mark_shared(layouts, *lid, &regs[d..d + step]);
                        }
                    }
                }
                RegInstr::HeapArrayLen { dst, arr_reg } => {
                    let h = regs[base + *arr_reg as usize];
                    let len = heap.array(h).map_or(0, |a| u64::from(a.len));
                    regs[base + *dst as usize] = len;
                }
                RegInstr::Arith {
                    dst,
                    op,
                    width,
                    lhs,
                    rhs,
                } => {
                    let a = regs[base + *lhs as usize];
                    let b = regs[base + *rhs as usize];
                    regs[base + *dst as usize] = arith(*op, *width, a, b);
                }
                RegInstr::ArithImm {
                    dst,
                    op,
                    width,
                    lhs,
                    rhs,
                } => {
                    let a = regs[base + *lhs as usize];
                    regs[base + *dst as usize] = arith(*op, *width, a, *rhs);
                }
                RegInstr::UnaryNot { dst, src } => {
                    regs[base + *dst as usize] = u64::from(regs[base + *src as usize] == 0);
                }
                RegInstr::BitNot { dst, src, width } => {
                    regs[base + *dst as usize] = width.wrap(!regs[base + *src as usize]);
                }
                RegInstr::Narrow { dst, src, width } => {
                    regs[base + *dst as usize] = width.wrap(regs[base + *src as usize]);
                }
                RegInstr::CmpInt { dst, op, lhs, rhs } => {
                    let a = regs[base + *lhs as usize];
                    let b = regs[base + *rhs as usize];
                    regs[base + *dst as usize] = u64::from(compare(*op, a, b));
                }
                RegInstr::CmpSigned { dst, op, lhs, rhs } => {
                    let a = regs[base + *lhs as usize].cast_signed();
                    let b = regs[base + *rhs as usize].cast_signed();
                    regs[base + *dst as usize] = u64::from(compare(*op, a, b));
                }
                RegInstr::CmpEqVal {
                    dst,
                    eq,
                    lhs,
                    rhs,
                    slots,
                    layout,
                } => {
                    let n = *slots as usize;
                    let a = &regs[base + *lhs as usize..base + *lhs as usize + n];
                    let b = &regs[base + *rhs as usize..base + *rhs as usize + n];
                    let same = heap.values_equal(layouts, *layout, a, b);
                    regs[base + *dst as usize] = u64::from(if *eq { same } else { !same });
                }
                RegInstr::IsIn { dst, src, values } => {
                    let v = regs[base + *src as usize];
                    regs[base + *dst as usize] = u64::from(values.contains(&v));
                }
                RegInstr::Jump(target) => {
                    let tgt = *target as usize;
                    if tgt <= cur_pc {
                        consume_fuel(fuel)?;
                    }
                    frame.pc = tgt;
                }
                RegInstr::JumpIfFalse { cond, target } => {
                    if regs[base + *cond as usize] == 0 {
                        let tgt = *target as usize;
                        if tgt <= cur_pc {
                            consume_fuel(fuel)?;
                        }
                        frame.pc = tgt;
                    }
                }
                RegInstr::JumpIfTrue { cond, target } => {
                    if regs[base + *cond as usize] != 0 {
                        let tgt = *target as usize;
                        if tgt <= cur_pc {
                            consume_fuel(fuel)?;
                        }
                        frame.pc = tgt;
                    }
                }
                RegInstr::Required {
                    dst,
                    src,
                    inner_slots,
                    inner_layout,
                } => {
                    let s = base + *src as usize;
                    if regs[s] == 0 {
                        return Err(Fault::Cut(Cut::Missing));
                    }
                    let n = *inner_slots as usize;
                    if n > 0 {
                        let d = base + *dst as usize;
                        regs.copy_within(s + 1..s + 1 + n, d);
                        if let Some(lid) = inner_layout {
                            heap.mark_shared(layouts, *lid, &regs[d..d + n]);
                        }
                    }
                }
                RegInstr::Format { dst, parts } => {
                    let mut text = String::new();
                    for part in parts {
                        match part {
                            CompiledFormatPart::Literal(lit) => text.push_str(lit),
                            CompiledFormatPart::Plain { reg, slots, layout } => {
                                let s = base + *reg as usize;
                                json::format_plain(
                                    layouts,
                                    *layout,
                                    &regs[s..s + *slots as usize],
                                    heap,
                                    &mut text,
                                );
                            }
                            CompiledFormatPart::TextEnum { reg, enum_idx } => {
                                let tag = regs[base + *reg as usize] as usize;
                                if let Some(def) = program.types.enums.get(*enum_idx as usize)
                                    && let Some(name) = def.variants.get(tag)
                                {
                                    text.push_str(name);
                                }
                            }
                            CompiledFormatPart::NumericEnum { reg, enum_idx } => {
                                let tag = regs[base + *reg as usize] as usize;
                                if let Some(def) = program.types.enums.get(*enum_idx as usize)
                                    && let Some(nums) = &def.numbers
                                    && let Some(num) = nums.get(tag)
                                {
                                    let _ = write!(text, "{num}");
                                }
                            }
                        }
                    }
                    regs[base + *dst as usize] = heap.alloc_text(text.into());
                }
                RegInstr::Intrinsic(intr) => {
                    run_sync_intrinsic(cx, intr, regs, base)?;
                }
                RegInstr::NewBatch {
                    dst,
                    capacity,
                    item_slots,
                } => {
                    regs[base + *dst as usize] = heap.alloc_batch(*capacity, *item_slots);
                }
                RegInstr::BatchPush {
                    batch,
                    item_reg,
                    item_slots,
                    item_layout,
                    at_reg,
                } => {
                    let handle = read_simple_u64(*batch, writable, regs, base, state)?;
                    let item_start = base + *item_reg as usize;
                    let item_slice = regs[item_start..item_start + *item_slots as usize].to_vec();
                    if let Some(lid) = item_layout {
                        heap.mark_shared(layouts, *lid, &item_slice);
                    }
                    let at = read_provenance(regs, base + *at_reg as usize);
                    let (new_handle, b) = heap
                        .batch_mut(handle)
                        .ok_or_else(|| internal("invalid batch handle"))?;
                    b.push(&item_slice, at);
                    write_simple_u64(*batch, new_handle, regs, base, state);
                }
                RegInstr::BatchClear { batch } => {
                    let handle = read_simple_u64(*batch, writable, regs, base, state)?;
                    let (new_handle, b) = heap
                        .batch_mut(handle)
                        .ok_or_else(|| internal("invalid batch handle"))?;
                    b.clear();
                    write_simple_u64(*batch, new_handle, regs, base, state);
                }
                RegInstr::BatchTake {
                    dst,
                    batch,
                    item_slots,
                } => {
                    let handle = read_simple_u64(*batch, writable, regs, base, state)?;
                    let (new_handle, b) = heap
                        .batch_mut(handle)
                        .ok_or_else(|| internal("invalid batch handle"))?;
                    let (len, items_data, at) = b.take();
                    write_simple_u64(*batch, new_handle, regs, base, state);
                    let arr_handle = heap.alloc_array(len, *item_slots, items_data);
                    let d = base + *dst as usize;
                    regs[d] = arr_handle;
                    match at {
                        Some(prov) => {
                            regs[d + 1] = 1;
                            write_provenance(regs, d + 2, prov);
                        }
                        None => {
                            regs[d + 1..d + 5].fill(0);
                        }
                    }
                }
                RegInstr::BatchQuery {
                    dst,
                    batch_reg,
                    query,
                } => {
                    let handle = regs[base + *batch_reg as usize];
                    let b = heap
                        .batch(handle)
                        .ok_or_else(|| internal("invalid batch handle"))?;
                    let d = base + *dst as usize;
                    match query {
                        BatchQuery::Length => regs[d] = u64::from(b.len),
                        BatchQuery::Capacity => regs[d] = u64::from(b.capacity),
                        BatchQuery::IsEmpty => regs[d] = u64::from(b.is_empty()),
                        BatchQuery::IsFull => regs[d] = u64::from(b.is_full()),
                        BatchQuery::At => match b.at {
                            Some(prov) => {
                                regs[d] = 1;
                                write_provenance(regs, d + 1, prov);
                            }
                            None => regs[d..d + 4].fill(0),
                        },
                    }
                }
                RegInstr::Call {
                    func: callee_id,
                    args,
                    ret_dst,
                    copy_outs,
                } => {
                    let callee = program.function(*callee_id);
                    let new_base = regs.len();
                    regs.resize(new_base + callee.frame_slots as usize, 0);
                    for arg in args {
                        let n = arg.slots as usize;
                        let s = base + arg.caller_src as usize;
                        let d = new_base + arg.callee_off as usize;
                        regs.copy_within(s..s + n, d);
                        if let Some(lid) = arg.layout {
                            heap.mark_shared(layouts, lid, &regs[d..d + n]);
                        }
                    }
                    let mut pushed = Frame {
                        func: *callee_id,
                        pc: 0,
                        base: new_base,
                        caller_ret: *ret_dst,
                        caller_outs: copy_outs.clone(),
                    };
                    std::mem::swap(frame, &mut pushed);
                    frames.push(pushed);
                }
                RegInstr::Ret { src } => match frames.pop() {
                    Some(caller) => {
                        if let (Some((src_off, src_slots)), Some((dst_off, dst_slots))) =
                            (*src, frame.caller_ret)
                        {
                            let n = src_slots.min(dst_slots) as usize;
                            if n > 0 {
                                regs.copy_within(
                                    base + src_off as usize..base + src_off as usize + n,
                                    caller.base + dst_off as usize,
                                );
                            }
                        }
                        for co in &frame.caller_outs {
                            let n = co.slots as usize;
                            if n > 0 {
                                let s = base + co.callee_off as usize;
                                let d = caller.base + co.caller_dst as usize;
                                regs.copy_within(s..s + n, d);
                                if let Some(lid) = co.layout {
                                    heap.mark_shared(layouts, lid, &regs[d..d + n]);
                                }
                            }
                        }
                        regs.truncate(base);
                        *frame = caller;
                    }
                    None => {
                        if let Some((src_off, src_slots)) = *src {
                            let n = (src_slots as usize).min(top_out.len());
                            if n > 0 {
                                top_out[..n].copy_from_slice(
                                    &regs[base + src_off as usize..base + src_off as usize + n],
                                );
                            }
                        }
                        return Ok(BurstExit::Finished);
                    }
                },
                RegInstr::Await(op) => {
                    return Ok(BurstExit::Await(op.clone()));
                }
            }
        }
    }

    async fn perform_await(
        &self,
        cx: &mut Cx<'_, '_>,
        op: AwaitOp,
        regs: &mut [u64],
        base: usize,
    ) -> Result<(), Fault> {
        match op {
            AwaitOp::NextChange { dst, mask } => {
                let mask_val = ChannelMask(regs[base + mask as usize]);
                let Cx::Logic { decoder, io } = cx else {
                    return Err(internal("next-change without logic samples"));
                };
                let edge = decoder.next_change(io, mask_val).await?;
                if let Some(d_off) = dst {
                    let d = base + d_off as usize;
                    regs[d] = edge.tick;
                    regs[d + 1] = edge.changed.0;
                    regs[d + 2] = edge.levels.0;
                }
                Ok(())
            }
            AwaitOp::NextChangeBefore { dst, mask, until } => {
                let mask_val = ChannelMask(regs[base + mask as usize]);
                let until_val = regs[base + until as usize];
                let Cx::Logic { decoder, io } = cx else {
                    return Err(internal("next-change-before without logic samples"));
                };
                let timed = decoder.next_change_before(io, mask_val, until_val).await?;
                if let Some(d_off) = dst {
                    let d = base + d_off as usize;
                    match timed {
                        Timed::Edge {
                            tick,
                            changed,
                            levels,
                        } => {
                            regs[d] = 0;
                            regs[d + 1] = tick;
                            regs[d + 2] = changed.0;
                            regs[d + 3] = levels.0;
                        }
                        Timed::Quiet { tick } => {
                            regs[d] = 1;
                            regs[d + 1] = tick;
                            regs[d + 2] = 0;
                            regs[d + 3] = 0;
                        }
                    }
                }
                Ok(())
            }
            AwaitOp::Sample { dst } => {
                let Cx::Logic { decoder, io } = cx else {
                    return Err(internal("sample without logic samples"));
                };
                let levels = decoder.sample(io).await?;
                if let Some(d_off) = dst {
                    regs[base + d_off as usize] = levels.0;
                }
                Ok(())
            }
            AwaitOp::Next {
                dst,
                event_layout,
                event_slots,
            } => {
                let Cx::Stream { decoder, io } = cx else {
                    return Err(internal("next without a lower stream"));
                };
                let received = decoder.next(io).await?;
                if let Some(d_off) = dst {
                    let d = base + d_off as usize;
                    let ev_end = d + event_slots as usize;
                    let mut heap = self.heap.borrow_mut();
                    json::from_json(
                        &self.program.types,
                        &self.program.layouts,
                        event_layout,
                        &received.event.0,
                        &mut regs[d..ev_end],
                        &mut heap,
                    )
                    .map_err(|message| {
                        internal(format!(
                            "a lower event does not fit its contract: {message}"
                        ))
                    })?;
                    write_provenance(regs, ev_end, received.at);
                }
                Ok(())
            }
            AwaitOp::Item {
                dst,
                item_layout,
                item_slots,
            } => {
                let Cx::Bus { io, tx: Some(tx) } = cx else {
                    return Err(internal("a read of the frame outside a transaction"));
                };
                io.sink.hold(self.hold().map(Tick));
                let item = tx.item().await?;
                if let Some(d_off) = dst {
                    self.write_frame_item(
                        item,
                        item_layout,
                        item_slots as usize,
                        &mut regs[base + d_off as usize..],
                    );
                }
                Ok(())
            }
            AwaitOp::ItemOrEnd {
                dst,
                item_layout,
                item_slots,
            } => {
                let Cx::Bus { io, tx: Some(tx) } = cx else {
                    return Err(internal("a read of the frame outside a transaction"));
                };
                io.sink.hold(self.hold().map(Tick));
                let read = tx.item_or_end().await?;
                if let Some(d_off) = dst {
                    let d = base + d_off as usize;
                    let n = item_slots as usize;
                    match read {
                        Read::Item(item) => {
                            regs[d] = 1;
                            self.write_frame_item(item, item_layout, n, &mut regs[d + 1..]);
                        }
                        Read::End => {
                            regs[d..d + 1 + n].fill(0);
                        }
                    }
                }
                Ok(())
            }
            AwaitOp::Drain => {
                let Cx::Bus { io, tx: Some(tx) } = cx else {
                    return Err(internal("a read of the frame outside a transaction"));
                };
                io.sink.hold(self.hold().map(Tick));
                tx.drain().await?;
                Ok(())
            }
            AwaitOp::Emit {
                event_reg,
                event_slots,
                at_reg,
            } => {
                let at = match at_reg {
                    Some(r) => read_provenance(regs, base + r as usize),
                    None => match cx {
                        Cx::Bus { io, .. } => io.consumed(),
                        _ => {
                            return Err(internal(
                                "an event without provenance outside a bus decoder",
                            ));
                        }
                    },
                };
                let ev_start = base + event_reg as usize;
                let ev_end = ev_start + event_slots as usize;
                let payload = {
                    let heap = self.heap.borrow();
                    DynEvent(json::to_json(
                        &self.program.types,
                        &self.program.layouts,
                        self.program.event_layout,
                        &regs[ev_start..ev_end],
                        &heap,
                    ))
                };
                match cx {
                    Cx::Logic { io, .. } => io.out.emit(at, payload).await,
                    Cx::Stream { io, .. } => io.out.emit(at, payload).await,
                    Cx::Bus { io, .. } => io.out.emit(at, payload).await,
                    Cx::None => return Err(internal("an event emitted outside the body")),
                }
                Ok(())
            }
        }
    }

    fn write_frame_item(
        &self,
        item: FrameItem,
        item_layout: LayoutId,
        slots: usize,
        dst: &mut [u64],
    ) {
        if slots == 0 {
            return;
        }
        dst[..slots].copy_from_slice(&item.slots.as_slice()[..slots]);
        if let Some(detached) = item.heap {
            self.heap.borrow_mut().import_detached(
                &self.program.layouts,
                item_layout,
                &mut dst[..slots],
                &detached,
            );
        }
    }
}

fn compare<T: Ord>(op: MirCmpOp, a: T, b: T) -> bool {
    match op {
        MirCmpOp::Eq => a == b,
        MirCmpOp::Ne => a != b,
        MirCmpOp::Lt => a < b,
        MirCmpOp::Le => a <= b,
        MirCmpOp::Gt => a > b,
        MirCmpOp::Ge => a >= b,
    }
}

/// [`compare`] of two integers of `width` as the registers hold them.
fn compare_ints(width: IntWidth, op: MirCmpOp, a: u64, b: u64) -> bool {
    if width.signed() {
        compare(op, a.cast_signed(), b.cast_signed())
    } else {
        compare(op, a, b)
    }
}

fn consume_fuel(fuel: &mut u32) -> Result<(), Fault> {
    if *fuel == 0 {
        return Err(internal("loop exceeded step budget without yielding"));
    }
    *fuel -= 1;
    Ok(())
}

fn channel_of(n: u64) -> u8 {
    u8::try_from(n).unwrap_or(u8::MAX)
}

fn read_provenance(regs: &[u64], off: usize) -> Provenance {
    Provenance::over(
        TickRange::new(Tick(regs[off]), Tick(regs[off + 1])),
        Tick(regs[off + 2]),
    )
}

fn write_provenance(regs: &mut [u64], off: usize, prov: Provenance) {
    regs[off] = prov.span.start.0;
    regs[off + 1] = prov.span.end.0;
    regs[off + 2] = prov.settled.0;
}

fn read_simple_u64(
    place: SimplePlace,
    writable: bool,
    regs: &[u64],
    base: usize,
    state: &[u64],
) -> Result<u64, Fault> {
    match place.root {
        PlaceRoot::Reg(off) => Ok(regs[base + off as usize]),
        PlaceRoot::State(off) => {
            if !writable {
                return Err(internal("the decoder's state is changed outside its body"));
            }
            Ok(state[off as usize])
        }
    }
}

fn write_simple_u64(
    place: SimplePlace,
    value: u64,
    regs: &mut [u64],
    base: usize,
    state: &mut [u64],
) {
    match place.root {
        PlaceRoot::Reg(off) => regs[base + off as usize] = value,
        PlaceRoot::State(off) => state[off as usize] = value,
    }
}

fn run_sync_intrinsic(
    cx: &mut Cx<'_, '_>,
    intr: &SyncIntrinsic,
    regs: &mut [u64],
    base: usize,
) -> Result<(), Fault> {
    match intr {
        SyncIntrinsic::Min {
            dst,
            width,
            lhs,
            rhs,
        } => {
            let (a, b) = (regs[base + *lhs as usize], regs[base + *rhs as usize]);
            let op = MirCmpOp::Le;
            let first = compare_ints(*width, op, a, b);
            regs[base + *dst as usize] = if first { a } else { b };
        }
        SyncIntrinsic::Max {
            dst,
            width,
            lhs,
            rhs,
        } => {
            let (a, b) = (regs[base + *lhs as usize], regs[base + *rhs as usize]);
            let op = MirCmpOp::Ge;
            let first = compare_ints(*width, op, a, b);
            regs[base + *dst as usize] = if first { a } else { b };
        }
        SyncIntrinsic::SaturatingSub {
            dst,
            width,
            lhs,
            rhs,
        } => {
            let (a, b) = (regs[base + *lhs as usize], regs[base + *rhs as usize]);
            regs[base + *dst as usize] = saturating_sub(*width, a, b);
        }
        SyncIntrinsic::CountOnes { dst, src } => {
            regs[base + *dst as usize] = u64::from(regs[base + *src as usize].count_ones());
        }
        SyncIntrinsic::MulDiv { dst, a, b, c, ceil } => {
            let av = regs[base + *a as usize];
            let bv = regs[base + *b as usize];
            let cv = regs[base + *c as usize];
            regs[base + *dst as usize] = if *ceil {
                mul_div_ceil(av, bv, cv)
            } else {
                mul_div(av, bv, cv)
            };
        }
        SyncIntrinsic::At { dst, tick } => {
            let prov = Provenance::at(Tick(regs[base + *tick as usize]));
            write_provenance(regs, base + *dst as usize, prov);
        }
        SyncIntrinsic::One { dst, tick } => {
            let prov = Provenance::one(Tick(regs[base + *tick as usize]));
            write_provenance(regs, base + *dst as usize, prov);
        }
        SyncIntrinsic::Over {
            dst,
            start,
            end,
            settled,
        } => {
            let prov = Provenance::over(
                TickRange::new(
                    Tick(regs[base + *start as usize]),
                    Tick(regs[base + *end as usize]),
                ),
                Tick(regs[base + *settled as usize]),
            );
            write_provenance(regs, base + *dst as usize, prov);
        }
        SyncIntrinsic::Join { dst, lhs, rhs } => {
            let a = read_provenance(regs, base + *lhs as usize);
            let b = read_provenance(regs, base + *rhs as usize);
            write_provenance(regs, base + *dst as usize, a.join(b));
        }
        SyncIntrinsic::Mask { dst, args } => {
            let mut mask = ChannelMask::EMPTY;
            for &reg in args {
                let s = base + reg as usize;
                if regs[s] != 0 {
                    mask = mask.with(channel_of(regs[s + 1]));
                }
            }
            regs[base + *dst as usize] = mask.0;
        }
        SyncIntrinsic::MaskHas { dst, mask, ch } => {
            let m = ChannelMask(regs[base + *mask as usize]);
            let c = channel_of(regs[base + *ch as usize]);
            regs[base + *dst as usize] = u64::from(m.has(c));
        }
        SyncIntrinsic::MaskWith { dst, mask, ch } => {
            let m = ChannelMask(regs[base + *mask as usize]);
            let c = channel_of(regs[base + *ch as usize]);
            regs[base + *dst as usize] = m.with(c).0;
        }
        SyncIntrinsic::LevelsHigh { dst, levels, ch } => {
            let l = Levels(regs[base + *levels as usize]);
            let c = channel_of(regs[base + *ch as usize]);
            regs[base + *dst as usize] = u64::from(l.high(c));
        }
        SyncIntrinsic::Position { dst } => match cx {
            Cx::Logic { io, .. } => regs[base + *dst as usize] = io.signal.position().0,
            _ => return Err(internal("position without logic samples")),
        },
        SyncIntrinsic::Seek { tick } => {
            let t = regs[base + *tick as usize];
            match cx {
                Cx::Logic { io, .. } => io.signal.seek(Tick(t)),
                _ => return Err(internal("seek without logic samples")),
            }
        }
        SyncIntrinsic::Consumed { dst } => match cx {
            Cx::Bus { io, .. } => write_provenance(regs, base + *dst as usize, io.consumed()),
            _ => return Err(internal("consumed without a bus")),
        },
        SyncIntrinsic::TxId { dst } => match cx {
            Cx::Bus { tx: Some(tx), .. } => regs[base + *dst as usize] = tx.id(),
            _ => return Err(internal("the transaction's id outside its body")),
        },
        SyncIntrinsic::TxPartial { dst } => match cx {
            Cx::Bus { tx: Some(tx), .. } => {
                regs[base + *dst as usize] = u64::from(tx.is_partial());
            }
            _ => return Err(internal("the transaction's state outside its body")),
        },
    }
    Ok(())
}

fn gather_step_indices(regs: &[u64], base: usize, steps: &[AccessStep]) -> Vec<u64> {
    let mut out = Vec::new();
    for step in steps {
        match step {
            AccessStep::Slice { .. } => {}
            AccessStep::InlineIndex { idx_reg, .. }
            | AccessStep::HeapArrayIndex { idx_reg, .. } => {
                out.push(regs[base + *idx_reg as usize]);
            }
        }
    }
    out
}

fn read_steps<'a>(
    heap: &'a Heap,
    mut cur: &'a [u64],
    steps: &[AccessStep],
    indices: &[u64],
) -> Result<&'a [u64], Fault> {
    let mut idx_pos = 0;
    for step in steps {
        match step {
            AccessStep::Slice { offset, slots } => {
                let s = *offset as usize;
                let e = s + *slots as usize;
                cur = cur
                    .get(s..e)
                    .ok_or_else(|| internal("slice step out of bounds"))?;
            }
            AccessStep::InlineIndex {
                len, item_slots, ..
            } => {
                let idx = indices[idx_pos];
                idx_pos += 1;
                if idx >= u64::from(*len) {
                    return Err(internal(format!(
                        "index {idx} is out of range for length {len}"
                    )));
                }
                let s = (idx as usize) * (*item_slots as usize);
                let e = s + *item_slots as usize;
                cur = cur
                    .get(s..e)
                    .ok_or_else(|| internal("inline index out of bounds"))?;
            }
            AccessStep::HeapArrayIndex { item_slots, .. } => {
                let idx = indices[idx_pos];
                idx_pos += 1;
                let h = *cur
                    .first()
                    .ok_or_else(|| internal("missing array handle"))?;
                let arr = heap
                    .array(h)
                    .ok_or_else(|| internal("invalid array handle"))?;
                if idx >= u64::from(arr.len) {
                    return Err(internal(format!(
                        "index {idx} is out of range for length {}",
                        arr.len
                    )));
                }
                let s = (idx as usize) * (*item_slots as usize);
                let e = s + *item_slots as usize;
                cur = arr
                    .data
                    .get(s..e)
                    .ok_or_else(|| internal("heap array index out of bounds"))?;
            }
        }
    }
    Ok(cur)
}

fn write_steps(
    layouts: &LayoutTable,
    heap: &mut Heap,
    container: &mut [u64],
    steps: &[AccessStep],
    indices: &[u64],
    value: &[u64],
    leaf_layout: Option<LayoutId>,
) -> Result<(), Fault> {
    let Some((first, rest)) = steps.split_first() else {
        container.copy_from_slice(value);
        if let Some(lid) = leaf_layout {
            heap.mark_shared(layouts, lid, container);
        }
        return Ok(());
    };
    match first {
        AccessStep::Slice { offset, slots } => {
            let s = *offset as usize;
            let e = s + *slots as usize;
            let sub = container
                .get_mut(s..e)
                .ok_or_else(|| internal("slice step out of bounds"))?;
            write_steps(layouts, heap, sub, rest, indices, value, leaf_layout)
        }
        AccessStep::InlineIndex {
            len, item_slots, ..
        } => {
            let idx = indices[0];
            if idx >= u64::from(*len) {
                return Err(internal(format!(
                    "index {idx} is out of range for length {len}"
                )));
            }
            let s = (idx as usize) * (*item_slots as usize);
            let e = s + *item_slots as usize;
            let sub = container
                .get_mut(s..e)
                .ok_or_else(|| internal("inline index out of bounds"))?;
            write_steps(layouts, heap, sub, rest, &indices[1..], value, leaf_layout)
        }
        AccessStep::HeapArrayIndex {
            item_slots,
            item_layout,
            ..
        } => {
            let idx = indices[0];
            let handle = container[0];
            let step_size = *item_slots as usize;
            if rest.is_empty() {
                if let Some(lid) = leaf_layout {
                    heap.mark_shared(layouts, lid, value);
                }
                let (new_handle, arr) = heap
                    .array_mut(handle, layouts, *item_layout)
                    .ok_or_else(|| internal("invalid array handle"))?;
                if idx >= u64::from(arr.len) {
                    return Err(internal(format!(
                        "index {idx} is out of range for length {}",
                        arr.len
                    )));
                }
                let s = (idx as usize) * step_size;
                arr.data[s..s + step_size].copy_from_slice(value);
                container[0] = new_handle;
                Ok(())
            } else {
                let (new_handle, mut elem_copy) = {
                    let (new_handle, arr) = heap
                        .array_mut(handle, layouts, *item_layout)
                        .ok_or_else(|| internal("invalid array handle"))?;
                    if idx >= u64::from(arr.len) {
                        return Err(internal(format!(
                            "index {idx} is out of range for length {}",
                            arr.len
                        )));
                    }
                    let s = (idx as usize) * step_size;
                    (new_handle, arr.data[s..s + step_size].to_vec())
                };
                container[0] = new_handle;
                write_steps(
                    layouts,
                    heap,
                    &mut elem_copy,
                    rest,
                    &indices[1..],
                    value,
                    leaf_layout,
                )?;
                let (_, arr) = heap
                    .array_mut(new_handle, layouts, *item_layout)
                    .ok_or_else(|| internal("invalid array handle"))?;
                let s = (idx as usize) * step_size;
                arr.data[s..s + step_size].copy_from_slice(&elem_copy);
                Ok(())
            }
        }
    }
}
