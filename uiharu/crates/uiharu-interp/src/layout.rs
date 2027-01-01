// SPDX-License-Identifier: Apache-2.0

//! Flat `u64`-slot memory layout and copy-on-write side heap for [`uiharu_interp`].
//!
//! Every [`MirTy`] resolves once at load time to a fixed-size [`TypeLayout`] measured in
//! `u64` slots:
//! - scalars (`bool`, `u8..u64`, `mask`, `levels`, `enum`) take 1 slot;
//! - `range` takes 2 slots (`[start, end]`);
//! - `provenance` (`[start, end, settled]`) and `edge` (`[tick, changed, levels]`) take 3 slots;
//! - `timed` (`[tag, tick, changed, levels]`) takes 4 slots;
//! - `option<T>` takes `1 + slots(T)` (`[is_some, ..payload]`);
//! - `fixed-array<T, N>` and `fixed-buf<T, N>` take `N * slots(T)` inline;
//! - `record` takes the sum of its fields' slots at static offsets;
//! - `union` takes `1 + max(variant_slots)` (`[tag, ..payload]`, zero-padded);
//! - `text`, `array<T, N>` (`Bounded<T, N>`) and `batch<T, N>` take 1 slot holding a handle
//!   into [`Heap`], where variable-length buffers live with copy-on-write sharing and
//!   mark-and-sweep reclamation.

use std::collections::HashMap;
use std::sync::Arc;

use uiharu_core::Provenance;
use uiharu_ir::FieldJson;
use uiharu_ir::mir::{IntWidth, MirArithOp, MirTy, TypeRef, TypeTable};

use crate::json::snake;

/// Maximum flat `u64` slots a single type may occupy inline, guarding against adversarial
/// dynamically loaded IR declaring huge fixed arrays.
const MAX_TYPE_SLOTS: u32 = 65_536;

/// Heap allocation interval between mark-and-sweep garbage collections.
const GC_ALLOC_THRESHOLD: usize = 4_096;

/// Index of a [`TypeLayout`] in [`LayoutTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LayoutId(pub u32);

/// Resolved flat slot offset and wire metadata of a record or variant field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldLayout {
    pub name: String,
    pub wire_struct: String,
    pub wire_variant: String,
    pub offset: u32,
    pub slots: u32,
    pub layout: LayoutId,
    pub json: Option<FieldJson>,
}

/// Resolved flat slot layout of a union variant's payload (excluding the leading tag slot).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantLayout {
    pub name: String,
    pub tag: u16,
    pub fields: Vec<FieldLayout>,
    pub payload_slots: u32,
}

/// Structural shape of a [`TypeLayout`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutKind {
    Unit,
    Bool,
    Int(IntWidth),
    Mask,
    Levels,
    Text,
    Range,
    Provenance,
    Edge,
    Timed,
    Enum {
        enum_idx: usize,
    },
    Option {
        inner: LayoutId,
        inner_slots: u32,
    },
    FixedArray {
        item: LayoutId,
        item_slots: u32,
        len: u32,
    },
    FixedBuf {
        item: LayoutId,
        item_slots: u32,
        len: u32,
    },
    Array {
        item: LayoutId,
        item_slots: u32,
        bound: u32,
    },
    Batch {
        item: LayoutId,
        item_slots: u32,
        bound: u32,
    },
    Record {
        record_idx: usize,
        fields: Vec<FieldLayout>,
    },
    Union {
        union_idx: usize,
        external: bool,
        variants: Vec<VariantLayout>,
    },
    Received {
        event: LayoutId,
        event_slots: u32,
    },
    Taken {
        items_array: LayoutId,
        opt_prov: LayoutId,
        item: LayoutId,
        item_slots: u32,
    },
}

/// Flat `u64`-slot layout of one [`MirTy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeLayout {
    pub ty: MirTy,
    pub slots: u32,
    /// Whether any slot inside values of this type (or nested active variants) holds a
    /// [`Heap`] handle (`Text`, `Array` or `Batch`).
    pub has_handles: bool,
    pub kind: LayoutKind,
}

/// Interned table of [`TypeLayout`]s for a loaded module.
#[derive(Clone, Debug)]
pub struct LayoutTable {
    layouts: Vec<TypeLayout>,
    by_name: HashMap<String, LayoutId>,
    pub u64_id: LayoutId,
    pub mask_id: LayoutId,
    pub levels_id: LayoutId,
    pub range_id: LayoutId,
    pub prov_id: LayoutId,
}

impl LayoutTable {
    /// Creates a layout table with built-in primitives and pre-populates every declared type
    /// in `types`.
    pub fn from_types(types: &TypeTable) -> Result<Self, String> {
        let mut table = Self {
            layouts: Vec::new(),
            by_name: HashMap::new(),
            u64_id: LayoutId(0),
            mask_id: LayoutId(0),
            levels_id: LayoutId(0),
            range_id: LayoutId(0),
            prov_id: LayoutId(0),
        };
        table.u64_id = table.intern(types, &MirTy::Int(IntWidth::W64))?;
        table.mask_id = table.intern(types, &MirTy::Mask)?;
        table.levels_id = table.intern(types, &MirTy::Levels)?;
        table.range_id = table.intern(types, &MirTy::Range)?;
        table.prov_id = table.intern(types, &MirTy::Provenance)?;
        for def in &types.enums {
            table.intern(types, &MirTy::Named(def.name.clone()))?;
        }
        for def in &types.records {
            table.intern(types, &MirTy::Named(def.name.clone()))?;
        }
        for def in &types.unions {
            table.intern(types, &MirTy::Named(def.name.clone()))?;
        }
        Ok(table)
    }

    /// Looks up a declared named type's [`LayoutId`].
    pub fn named(&self, name: &str) -> Option<LayoutId> {
        self.by_name.get(name).copied()
    }

    /// Borrows a layout by id.
    pub fn get(&self, id: LayoutId) -> &TypeLayout {
        &self.layouts[id.0 as usize]
    }

    /// Resolves and interns the [`TypeLayout`] of `ty`.
    pub fn intern(&mut self, types: &TypeTable, ty: &MirTy) -> Result<LayoutId, String> {
        if let MirTy::Named(name) = ty
            && let Some(id) = self.by_name.get(name).copied()
        {
            return Ok(id);
        }
        if let Some((idx, _)) = self
            .layouts
            .iter()
            .enumerate()
            .find(|(_, entry)| &entry.ty == ty)
        {
            return Ok(LayoutId(u32::try_from(idx).unwrap_or(u32::MAX)));
        }

        let (slots, has_handles, kind) = match ty {
            MirTy::Unit | MirTy::Cursor => (0, false, LayoutKind::Unit),
            MirTy::Bool => (1, false, LayoutKind::Bool),
            MirTy::Int(w) => (1, false, LayoutKind::Int(*w)),
            MirTy::IntLit => (1, false, LayoutKind::Int(IntWidth::W64)),
            MirTy::NegLit => (1, false, LayoutKind::Int(IntWidth::I64)),
            MirTy::Mask => (1, false, LayoutKind::Mask),
            MirTy::Levels => (1, false, LayoutKind::Levels),
            MirTy::Text => (1, true, LayoutKind::Text),
            MirTy::Range => (2, false, LayoutKind::Range),
            MirTy::Provenance => (3, false, LayoutKind::Provenance),
            MirTy::Edge => (3, false, LayoutKind::Edge),
            MirTy::Timed => (4, false, LayoutKind::Timed),
            MirTy::Option(inner_ty) => {
                let inner = self.intern(types, inner_ty)?;
                let inner_info = self.get(inner);
                let inner_slots = inner_info.slots;
                let has_handles = inner_info.has_handles;
                let total = add_slots(1, inner_slots, ty)?;
                (
                    total,
                    has_handles,
                    LayoutKind::Option { inner, inner_slots },
                )
            }
            MirTy::FixedArray(item_ty, len) => {
                let item = self.intern(types, item_ty)?;
                let item_info = self.get(item);
                let item_slots = item_info.slots;
                let has_handles = item_info.has_handles && *len > 0;
                let total = mul_slots(item_slots, *len, ty)?;
                (
                    total,
                    has_handles,
                    LayoutKind::FixedArray {
                        item,
                        item_slots,
                        len: *len,
                    },
                )
            }
            MirTy::FixedBuf(item_ty, len) => {
                let item = self.intern(types, item_ty)?;
                let item_info = self.get(item);
                let item_slots = item_info.slots;
                let has_handles = item_info.has_handles && *len > 0;
                let total = mul_slots(item_slots, *len, ty)?;
                (
                    total,
                    has_handles,
                    LayoutKind::FixedBuf {
                        item,
                        item_slots,
                        len: *len,
                    },
                )
            }
            MirTy::Array(item_ty, bound) => {
                let item = self.intern(types, item_ty)?;
                let item_slots = self.get(item).slots;
                (
                    1,
                    true,
                    LayoutKind::Array {
                        item,
                        item_slots,
                        bound: *bound,
                    },
                )
            }
            MirTy::Batch(item_ty, bound) => {
                let item = self.intern(types, item_ty)?;
                let item_slots = self.get(item).slots;
                (
                    1,
                    true,
                    LayoutKind::Batch {
                        item,
                        item_slots,
                        bound: *bound,
                    },
                )
            }
            MirTy::Received(event_name) => {
                let event = self.intern(types, &MirTy::Named(event_name.clone()))?;
                let event_info = self.get(event);
                let event_slots = event_info.slots;
                let has_handles = event_info.has_handles;
                let total = add_slots(event_slots, 3, ty)?;
                (
                    total,
                    has_handles,
                    LayoutKind::Received { event, event_slots },
                )
            }
            MirTy::Taken(item_ty) => {
                let item = self.intern(types, item_ty)?;
                let item_slots = self.get(item).slots;
                let items_array = self.intern(
                    types,
                    &MirTy::Array(Box::new((**item_ty).clone()), u32::MAX),
                )?;
                let opt_prov = self.intern(types, &MirTy::Option(Box::new(MirTy::Provenance)))?;
                (
                    5,
                    true,
                    LayoutKind::Taken {
                        items_array,
                        opt_prov,
                        item,
                        item_slots,
                    },
                )
            }
            MirTy::Named(name) => match types.get(name) {
                Some(TypeRef::Enum(enum_idx)) => (1, false, LayoutKind::Enum { enum_idx }),
                Some(TypeRef::Record(record_idx)) => {
                    let def = &types.records[record_idx];
                    let mut offset = 0u32;
                    let mut has_handles = false;
                    let mut fields = Vec::with_capacity(def.fields.len());
                    for field in &def.fields {
                        let layout = self.intern(types, &field.ty)?;
                        let info = self.get(layout);
                        let fslots = info.slots;
                        has_handles |= info.has_handles;
                        fields.push(FieldLayout {
                            name: field.name.clone(),
                            wire_struct: snake(&field.name),
                            wire_variant: field.name.clone(),
                            offset,
                            slots: fslots,
                            layout,
                            json: field.json,
                        });
                        offset = add_slots(offset, fslots, ty)?;
                    }
                    (
                        offset,
                        has_handles,
                        LayoutKind::Record { record_idx, fields },
                    )
                }
                Some(TypeRef::Union(union_idx)) => {
                    let def = &types.unions[union_idx];
                    let mut max_payload = 0u32;
                    let mut has_handles = false;
                    let mut variants = Vec::with_capacity(def.variants.len());
                    for (v_idx, v_def) in def.variants.iter().enumerate() {
                        let mut offset = 0u32;
                        let mut fields = Vec::with_capacity(v_def.fields.len());
                        for field in &v_def.fields {
                            let layout = self.intern(types, &field.ty)?;
                            let info = self.get(layout);
                            let fslots = info.slots;
                            has_handles |= info.has_handles;
                            fields.push(FieldLayout {
                                name: field.name.clone(),
                                wire_struct: snake(&field.name),
                                wire_variant: field.name.clone(),
                                offset,
                                slots: fslots,
                                layout,
                                json: field.json,
                            });
                            offset = add_slots(offset, fslots, ty)?;
                        }
                        max_payload = max_payload.max(offset);
                        variants.push(VariantLayout {
                            name: v_def.name.clone(),
                            tag: u16::try_from(v_idx).unwrap_or(u16::MAX),
                            fields,
                            payload_slots: offset,
                        });
                    }
                    let total = add_slots(1, max_payload, ty)?;
                    (
                        total,
                        has_handles,
                        LayoutKind::Union {
                            union_idx,
                            external: def.external,
                            variants,
                        },
                    )
                }
                None => return Err(format!("{name} is not a type")),
            },
        };

        let id = LayoutId(u32::try_from(self.layouts.len()).unwrap_or(u32::MAX));
        self.layouts.push(TypeLayout {
            ty: ty.clone(),
            slots,
            has_handles,
            kind,
        });
        if let MirTy::Named(name) = ty {
            self.by_name.insert(name.clone(), id);
        }
        Ok(id)
    }

    /// Static `(offset, slots, field_layout)` of `field_index` inside a record-like type.
    pub fn field_slice(&self, id: LayoutId, field_index: u32) -> Option<(u32, u32, LayoutId)> {
        match &self.get(id).kind {
            LayoutKind::Record { fields, .. } => {
                let f = fields.get(field_index as usize)?;
                Some((f.offset, f.slots, f.layout))
            }
            LayoutKind::Edge => match field_index {
                0 => Some((0, 1, self.u64_id)),
                1 => Some((1, 1, self.mask_id)),
                2 => Some((2, 1, self.levels_id)),
                _ => None,
            },
            LayoutKind::Range => match field_index {
                0 | 1 => Some((field_index, 1, self.u64_id)),
                _ => None,
            },
            LayoutKind::Provenance => match field_index {
                0 => Some((0, 2, self.range_id)),
                1 => Some((2, 1, self.u64_id)),
                _ => None,
            },
            LayoutKind::Received { event, event_slots } => match field_index {
                0 => Some((0, *event_slots, *event)),
                1 => Some((*event_slots, 3, self.prov_id)),
                _ => None,
            },
            LayoutKind::Taken {
                items_array,
                opt_prov,
                ..
            } => match field_index {
                0 => Some((0, 1, *items_array)),
                1 => Some((1, 4, *opt_prov)),
                _ => None,
            },
            _ => None,
        }
    }
}

fn add_slots(a: u32, b: u32, ty: &MirTy) -> Result<u32, String> {
    let sum = a
        .checked_add(b)
        .filter(|&s| s <= MAX_TYPE_SLOTS)
        .ok_or_else(|| format!("{} exceeds maximum flat slot size", ty.describe()))?;
    Ok(sum)
}

fn mul_slots(a: u32, b: u32, ty: &MirTy) -> Result<u32, String> {
    let prod = a
        .checked_mul(b)
        .filter(|&s| s <= MAX_TYPE_SLOTS)
        .ok_or_else(|| format!("{} exceeds maximum flat slot size", ty.describe()))?;
    Ok(prod)
}

/// `a op b` at `width`, with the DSL's integer arithmetic (`uiharu_core::dsl::Int`): `+`, `-`
/// and `*` wrap at `width`, division and remainder by zero yield zero, and shifts by `width`
/// or more leave none of the bits. A signed value is held sign-extended, as [`IntWidth::wrap`]
/// yields it; the right operand of a shift is unsigned.
pub fn arith(op: MirArithOp, width: IntWidth, a: u64, b: u64) -> u64 {
    if width.signed() && matches!(op, MirArithOp::Div | MirArithOp::Rem | MirArithOp::Shr) {
        return signed_arith(op, width, a.cast_signed(), b);
    }
    match op {
        MirArithOp::Add => width.wrap(a.wrapping_add(b)),
        MirArithOp::Sub => width.wrap(a.wrapping_sub(b)),
        MirArithOp::Mul => width.wrap(a.wrapping_mul(b)),
        MirArithOp::Div => a.checked_div(b).unwrap_or(0),
        MirArithOp::Rem => a.checked_rem(b).unwrap_or(0),
        MirArithOp::BitAnd => a & b,
        MirArithOp::BitOr => a | b,
        MirArithOp::BitXor => a ^ b,
        MirArithOp::Shl => {
            if b >= u64::from(width.bits()) {
                0
            } else {
                width.wrap(a << b)
            }
        }
        MirArithOp::Shr => {
            if b >= u64::from(width.bits()) {
                0
            } else {
                a >> b
            }
        }
    }
}

/// The operations of [`arith`] that read the sign: division truncates toward zero, the
/// remainder takes the dividend's sign, and a right shift repeats it.
fn signed_arith(op: MirArithOp, width: IntWidth, a: i64, b: u64) -> u64 {
    let divisor = b.cast_signed();
    let result = match op {
        MirArithOp::Shr => a >> b.min(63),
        _ if divisor == 0 => 0,
        MirArithOp::Div => a.wrapping_div(divisor),
        _ => a.wrapping_rem(divisor),
    };
    width.wrap(result.cast_unsigned())
}

/// `a - b` in `width`, or the nearest number of it when that is not one.
pub fn saturating_sub(width: IntWidth, a: u64, b: u64) -> u64 {
    if !width.signed() {
        return a.saturating_sub(b);
    }
    let difference = width.number(a) - width.number(b);
    // What is left in range is its low 64 bits.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
        difference.clamp(width.min(), width.max()) as u64
    }
}

/// Variable-length bounded array stored in [`Heap`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatArray {
    /// True once more than one register/state slot may reference this handle, triggering
    /// copy-on-write on mutation.
    pub shared: bool,
    pub len: u32,
    pub item_slots: u32,
    pub data: Vec<u64>,
}

/// Bounded batch accumulator stored in [`Heap`].
#[derive(Clone, Debug, PartialEq)]
pub struct FlatBatch {
    pub shared: bool,
    pub capacity: u32,
    pub item_slots: u32,
    pub len: u32,
    pub data: Vec<u64>,
    pub at: Option<Provenance>,
}

impl FlatBatch {
    pub fn new(capacity: u32, item_slots: u32) -> Self {
        Self {
            shared: false,
            capacity,
            item_slots,
            len: 0,
            data: Vec::new(),
            at: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_full(&self) -> bool {
        self.len >= self.capacity
    }

    pub fn push(&mut self, item: &[u64], at: Provenance) {
        if self.is_full() {
            return;
        }
        self.at = Some(self.at.map_or(at, |have| have.join(at)));
        self.data.extend_from_slice(item);
        self.len += 1;
    }

    pub fn take(&mut self) -> (u32, Vec<u64>, Option<Provenance>) {
        let len = self.len;
        self.len = 0;
        (len, std::mem::take(&mut self.data), self.at.take())
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.data.clear();
        self.at = None;
    }
}

/// Side heap holding variable-length objects (`Text`, `Bounded` arrays and `Batch`es)
/// referenced by `u64` handles from flat register/state slots.
///
/// Handle `0` in every slab is permanently reserved for the empty/null sentinel so zeroed
/// slots are always valid handles.
#[derive(Clone, Debug)]
pub struct Heap {
    texts: Vec<Option<Arc<str>>>,
    arrays: Vec<Option<FlatArray>>,
    batches: Vec<Option<FlatBatch>>,
    free_texts: Vec<u64>,
    free_arrays: Vec<u64>,
    free_batches: Vec<u64>,
    allocs_since_gc: usize,
}

impl Default for Heap {
    fn default() -> Self {
        Self::new()
    }
}

impl Heap {
    pub fn new() -> Self {
        Self {
            texts: vec![Some(Arc::from(""))],
            arrays: vec![Some(FlatArray {
                shared: true,
                len: 0,
                item_slots: 0,
                data: Vec::new(),
            })],
            batches: vec![Some(FlatBatch {
                shared: true,
                capacity: 0,
                item_slots: 0,
                len: 0,
                data: Vec::new(),
                at: None,
            })],
            free_texts: Vec::new(),
            free_arrays: Vec::new(),
            free_batches: Vec::new(),
            allocs_since_gc: 0,
        }
    }

    pub fn should_collect(&self) -> bool {
        self.allocs_since_gc >= GC_ALLOC_THRESHOLD
    }

    pub fn alloc_text(&mut self, text: Arc<str>) -> u64 {
        if text.is_empty() {
            return 0;
        }
        self.allocs_since_gc += 1;
        if let Some(id) = self.free_texts.pop() {
            self.texts[id as usize] = Some(text);
            id
        } else {
            let id = self.texts.len() as u64;
            self.texts.push(Some(text));
            id
        }
    }

    pub fn text(&self, handle: u64) -> &str {
        self.texts
            .get(handle as usize)
            .and_then(Option::as_deref)
            .unwrap_or("")
    }

    pub fn alloc_array(&mut self, len: u32, item_slots: u32, data: Vec<u64>) -> u64 {
        if len == 0 && data.is_empty() {
            return 0;
        }
        self.allocs_since_gc += 1;
        let entry = FlatArray {
            shared: false,
            len,
            item_slots,
            data,
        };
        if let Some(id) = self.free_arrays.pop() {
            self.arrays[id as usize] = Some(entry);
            id
        } else {
            let id = self.arrays.len() as u64;
            self.arrays.push(Some(entry));
            id
        }
    }

    pub fn array(&self, handle: u64) -> Option<&FlatArray> {
        self.arrays.get(handle as usize).and_then(Option::as_ref)
    }

    /// Returns a uniquely owned array handle for in-place mutation, cloning on write only if
    /// `handle` is `0` or marked `shared`.
    pub fn array_mut(
        &mut self,
        handle: u64,
        layouts: &LayoutTable,
        item_layout: Option<LayoutId>,
    ) -> Option<(u64, &mut FlatArray)> {
        let arr_ref = self.arrays.get(handle as usize).and_then(Option::as_ref)?;
        let needs_clone = handle == 0 || arr_ref.shared;
        let target = if needs_clone {
            let cloned = self.arrays[handle as usize].as_ref()?.clone();
            if let Some(lid) = item_layout {
                let islots = cloned.item_slots as usize;
                if islots > 0 {
                    for chunk in cloned.data.chunks_exact(islots) {
                        self.mark_shared(layouts, lid, chunk);
                    }
                }
            }
            self.alloc_array(cloned.len, cloned.item_slots, cloned.data)
        } else {
            handle
        };
        let arr = self.arrays[target as usize].as_mut()?;
        arr.shared = false;
        Some((target, arr))
    }

    pub fn alloc_batch(&mut self, capacity: u32, item_slots: u32) -> u64 {
        self.allocs_since_gc += 1;
        let entry = FlatBatch::new(capacity, item_slots);
        if let Some(id) = self.free_batches.pop() {
            self.batches[id as usize] = Some(entry);
            id
        } else {
            let id = self.batches.len() as u64;
            self.batches.push(Some(entry));
            id
        }
    }

    pub fn batch(&self, handle: u64) -> Option<&FlatBatch> {
        self.batches.get(handle as usize).and_then(Option::as_ref)
    }

    /// Returns a uniquely owned batch handle for in-place mutation, cloning on write only if
    /// `handle` is `0` or marked `shared`.
    pub fn batch_mut(&mut self, handle: u64) -> Option<(u64, &mut FlatBatch)> {
        let batch_ref = self.batches.get(handle as usize).and_then(Option::as_ref)?;
        let needs_clone = handle == 0 || batch_ref.shared;
        let target = if needs_clone {
            let mut cloned = self.batches[handle as usize].as_ref()?.clone();
            cloned.shared = false;
            self.allocs_since_gc += 1;
            if let Some(id) = self.free_batches.pop() {
                self.batches[id as usize] = Some(cloned);
                id
            } else {
                let id = self.batches.len() as u64;
                self.batches.push(Some(cloned));
                id
            }
        } else {
            handle
        };
        let batch = self.batches[target as usize].as_mut()?;
        batch.shared = false;
        Some((target, batch))
    }

    /// Marks any mutable heap handles (`Array`, `Batch`) inside `slice` of `layout_id` as
    /// shared so subsequent writes perform copy-on-write, preserving DSL value semantics.
    pub fn mark_shared(&mut self, layouts: &LayoutTable, layout_id: LayoutId, slice: &[u64]) {
        let layout = layouts.get(layout_id);
        if !layout.has_handles {
            return;
        }
        match &layout.kind {
            LayoutKind::Array { .. } => {
                if let Some(&h) = slice.first()
                    && h != 0
                    && let Some(Some(arr)) = self.arrays.get_mut(h as usize)
                {
                    arr.shared = true;
                }
            }
            LayoutKind::Batch { .. } => {
                if let Some(&h) = slice.first()
                    && h != 0
                    && let Some(Some(b)) = self.batches.get_mut(h as usize)
                {
                    b.shared = true;
                }
            }
            LayoutKind::Option { inner, inner_slots } => {
                if slice.first().copied().unwrap_or(0) != 0 {
                    let end = 1 + *inner_slots as usize;
                    if let Some(sub) = slice.get(1..end) {
                        self.mark_shared(layouts, *inner, sub);
                    }
                }
            }
            LayoutKind::FixedArray {
                item,
                item_slots,
                len,
            }
            | LayoutKind::FixedBuf {
                item,
                item_slots,
                len,
            } => {
                let step = *item_slots as usize;
                if step > 0 {
                    for i in 0..*len as usize {
                        if let Some(sub) = slice.get(i * step..(i + 1) * step) {
                            self.mark_shared(layouts, *item, sub);
                        }
                    }
                }
            }
            LayoutKind::Record { fields, .. } => {
                for f in fields {
                    if layouts.get(f.layout).has_handles {
                        let start = f.offset as usize;
                        let end = start + f.slots as usize;
                        if let Some(sub) = slice.get(start..end) {
                            self.mark_shared(layouts, f.layout, sub);
                        }
                    }
                }
            }
            LayoutKind::Union { variants, .. } => {
                let tag = slice.first().copied().unwrap_or(0) as usize;
                if let Some(v) = variants.get(tag) {
                    for f in &v.fields {
                        if layouts.get(f.layout).has_handles {
                            let start = 1 + f.offset as usize;
                            let end = start + f.slots as usize;
                            if let Some(sub) = slice.get(start..end) {
                                self.mark_shared(layouts, f.layout, sub);
                            }
                        }
                    }
                }
            }
            LayoutKind::Received { event, event_slots } => {
                if let Some(sub) = slice.get(..*event_slots as usize) {
                    self.mark_shared(layouts, *event, sub);
                }
            }
            LayoutKind::Taken { items_array, .. } => {
                if let Some(sub) = slice.get(..1) {
                    self.mark_shared(layouts, *items_array, sub);
                }
            }
            _ => {}
        }
    }

    /// Reclaims unreachable heap objects and refreshes exact `shared` reference counts.
    pub fn collect<'a>(
        &mut self,
        layouts: &LayoutTable,
        roots: impl IntoIterator<Item = (LayoutId, &'a [u64])>,
    ) {
        self.allocs_since_gc = 0;
        let mut text_counts = vec![0u32; self.texts.len()];
        let mut array_counts = vec![0u32; self.arrays.len()];
        let mut batch_counts = vec![0u32; self.batches.len()];
        text_counts[0] = 1;
        array_counts[0] = 2;
        batch_counts[0] = 2;

        for (lid, slice) in roots {
            self.trace_value(
                layouts,
                lid,
                slice,
                &mut text_counts,
                &mut array_counts,
                &mut batch_counts,
            );
        }

        for (idx, (slot, &count)) in self.texts.iter_mut().zip(&text_counts).enumerate().skip(1) {
            if count == 0 && slot.take().is_some() {
                self.free_texts.push(idx as u64);
            }
        }
        for (idx, (slot, &count)) in self
            .arrays
            .iter_mut()
            .zip(&array_counts)
            .enumerate()
            .skip(1)
        {
            if count == 0 {
                if slot.take().is_some() {
                    self.free_arrays.push(idx as u64);
                }
            } else if let Some(arr) = slot.as_mut() {
                arr.shared = count > 1;
            }
        }
        for (idx, (slot, &count)) in self
            .batches
            .iter_mut()
            .zip(&batch_counts)
            .enumerate()
            .skip(1)
        {
            if count == 0 {
                if slot.take().is_some() {
                    self.free_batches.push(idx as u64);
                }
            } else if let Some(batch) = slot.as_mut() {
                batch.shared = count > 1;
            }
        }
    }

    fn trace_value(
        &self,
        layouts: &LayoutTable,
        layout_id: LayoutId,
        slice: &[u64],
        text_counts: &mut [u32],
        array_counts: &mut [u32],
        batch_counts: &mut [u32],
    ) {
        let layout = layouts.get(layout_id);
        if !layout.has_handles {
            return;
        }
        match &layout.kind {
            LayoutKind::Text => {
                if let Some(&h) = slice.first()
                    && let Some(c) = text_counts.get_mut(h as usize)
                {
                    *c = c.saturating_add(1);
                }
            }
            LayoutKind::Array {
                item, item_slots, ..
            } => {
                if let Some(&h) = slice.first()
                    && h != 0
                    && let Some(c) = array_counts.get_mut(h as usize)
                {
                    let first_visit = *c == 0;
                    *c = c.saturating_add(1);
                    if first_visit
                        && layouts.get(*item).has_handles
                        && *item_slots > 0
                        && let Some(Some(arr)) = self.arrays.get(h as usize)
                    {
                        let step = *item_slots as usize;
                        for i in 0..arr.len as usize {
                            if let Some(sub) = arr.data.get(i * step..(i + 1) * step) {
                                self.trace_value(
                                    layouts,
                                    *item,
                                    sub,
                                    text_counts,
                                    array_counts,
                                    batch_counts,
                                );
                            }
                        }
                    }
                }
            }
            LayoutKind::Batch {
                item, item_slots, ..
            } => {
                if let Some(&h) = slice.first()
                    && h != 0
                    && let Some(c) = batch_counts.get_mut(h as usize)
                {
                    let first_visit = *c == 0;
                    *c = c.saturating_add(1);
                    if first_visit
                        && layouts.get(*item).has_handles
                        && *item_slots > 0
                        && let Some(Some(batch)) = self.batches.get(h as usize)
                    {
                        let step = *item_slots as usize;
                        for i in 0..batch.len as usize {
                            if let Some(sub) = batch.data.get(i * step..(i + 1) * step) {
                                self.trace_value(
                                    layouts,
                                    *item,
                                    sub,
                                    text_counts,
                                    array_counts,
                                    batch_counts,
                                );
                            }
                        }
                    }
                }
            }
            LayoutKind::Option { inner, inner_slots } => {
                if slice.first().copied().unwrap_or(0) != 0 {
                    let end = 1 + *inner_slots as usize;
                    if let Some(sub) = slice.get(1..end) {
                        self.trace_value(
                            layouts,
                            *inner,
                            sub,
                            text_counts,
                            array_counts,
                            batch_counts,
                        );
                    }
                }
            }
            LayoutKind::FixedArray {
                item,
                item_slots,
                len,
            }
            | LayoutKind::FixedBuf {
                item,
                item_slots,
                len,
            } => {
                let step = *item_slots as usize;
                if step > 0 {
                    for i in 0..*len as usize {
                        if let Some(sub) = slice.get(i * step..(i + 1) * step) {
                            self.trace_value(
                                layouts,
                                *item,
                                sub,
                                text_counts,
                                array_counts,
                                batch_counts,
                            );
                        }
                    }
                }
            }
            LayoutKind::Record { fields, .. } => {
                for f in fields {
                    if layouts.get(f.layout).has_handles {
                        let start = f.offset as usize;
                        let end = start + f.slots as usize;
                        if let Some(sub) = slice.get(start..end) {
                            self.trace_value(
                                layouts,
                                f.layout,
                                sub,
                                text_counts,
                                array_counts,
                                batch_counts,
                            );
                        }
                    }
                }
            }
            LayoutKind::Union { variants, .. } => {
                let tag = slice.first().copied().unwrap_or(0) as usize;
                if let Some(v) = variants.get(tag) {
                    for f in &v.fields {
                        if layouts.get(f.layout).has_handles {
                            let start = 1 + f.offset as usize;
                            let end = start + f.slots as usize;
                            if let Some(sub) = slice.get(start..end) {
                                self.trace_value(
                                    layouts,
                                    f.layout,
                                    sub,
                                    text_counts,
                                    array_counts,
                                    batch_counts,
                                );
                            }
                        }
                    }
                }
            }
            LayoutKind::Received { event, event_slots } => {
                if let Some(sub) = slice.get(..*event_slots as usize) {
                    self.trace_value(
                        layouts,
                        *event,
                        sub,
                        text_counts,
                        array_counts,
                        batch_counts,
                    );
                }
            }
            LayoutKind::Taken { items_array, .. } => {
                if let Some(sub) = slice.get(..1) {
                    self.trace_value(
                        layouts,
                        *items_array,
                        sub,
                        text_counts,
                        array_counts,
                        batch_counts,
                    );
                }
            }
            _ => {}
        }
    }

    /// Deep structural equality of two flat slot slices of `layout_id`.
    pub fn values_equal(
        &self,
        layouts: &LayoutTable,
        layout_id: LayoutId,
        a: &[u64],
        b: &[u64],
    ) -> bool {
        let layout = layouts.get(layout_id);
        if !layout.has_handles {
            return a == b;
        }
        match &layout.kind {
            LayoutKind::Text => self.text(a[0]) == self.text(b[0]),
            LayoutKind::Array {
                item, item_slots, ..
            } => {
                if a[0] == b[0] {
                    return true;
                }
                let (Some(la), Some(lb)) = (self.array(a[0]), self.array(b[0])) else {
                    return false;
                };
                if la.len != lb.len {
                    return false;
                }
                if !layouts.get(*item).has_handles {
                    let n = (la.len * *item_slots) as usize;
                    return la.data.get(..n) == lb.data.get(..n);
                }
                let step = *item_slots as usize;
                if step == 0 {
                    return true;
                }
                (0..la.len as usize).all(|i| {
                    self.values_equal(
                        layouts,
                        *item,
                        &la.data[i * step..(i + 1) * step],
                        &lb.data[i * step..(i + 1) * step],
                    )
                })
            }
            LayoutKind::Option { inner, inner_slots } => {
                if a[0] != b[0] {
                    return false;
                }
                if a[0] == 0 {
                    return true;
                }
                let end = 1 + *inner_slots as usize;
                self.values_equal(layouts, *inner, &a[1..end], &b[1..end])
            }
            LayoutKind::FixedArray {
                item,
                item_slots,
                len,
            }
            | LayoutKind::FixedBuf {
                item,
                item_slots,
                len,
            } => {
                let step = *item_slots as usize;
                if step == 0 {
                    return true;
                }
                (0..*len as usize).all(|i| {
                    self.values_equal(
                        layouts,
                        *item,
                        &a[i * step..(i + 1) * step],
                        &b[i * step..(i + 1) * step],
                    )
                })
            }
            LayoutKind::Record { fields, .. } => fields.iter().all(|f| {
                let start = f.offset as usize;
                let end = start + f.slots as usize;
                self.values_equal(layouts, f.layout, &a[start..end], &b[start..end])
            }),
            LayoutKind::Union { variants, .. } => {
                if a[0] != b[0] {
                    return false;
                }
                let Some(v) = variants.get(a[0] as usize) else {
                    return true;
                };
                v.fields.iter().all(|f| {
                    let start = 1 + f.offset as usize;
                    let end = start + f.slots as usize;
                    self.values_equal(layouts, f.layout, &a[start..end], &b[start..end])
                })
            }
            LayoutKind::Received { event, event_slots } => {
                let mid = *event_slots as usize;
                a[mid..mid + 3] == b[mid..mid + 3]
                    && self.values_equal(layouts, *event, &a[..mid], &b[..mid])
            }
            LayoutKind::Taken { items_array, .. } => {
                a[1..5] == b[1..5] && self.values_equal(layouts, *items_array, &a[..1], &b[..1])
            }
            _ => a == b,
        }
    }

    /// Imports a detached value (produced by [`crate::DynFramer`] outside the VM) into `self`,
    /// remapping any detached `Text` or `Array` handles in `slots` in place.
    pub fn import_detached(
        &mut self,
        layouts: &LayoutTable,
        layout_id: LayoutId,
        slots: &mut [u64],
        src: &Heap,
    ) {
        let layout = layouts.get(layout_id);
        if !layout.has_handles {
            return;
        }
        match &layout.kind {
            LayoutKind::Text => {
                let h = slots[0];
                if h != 0 {
                    let text: Arc<str> = src.text(h).into();
                    slots[0] = self.alloc_text(text);
                }
            }
            LayoutKind::Array {
                item, item_slots, ..
            } => {
                let h = slots[0];
                if h != 0
                    && let Some(arr) = src.array(h)
                {
                    let mut data = arr.data.clone();
                    let step = *item_slots as usize;
                    if layouts.get(*item).has_handles && step > 0 {
                        for i in 0..arr.len as usize {
                            if let Some(sub) = data.get_mut(i * step..(i + 1) * step) {
                                self.import_detached(layouts, *item, sub, src);
                            }
                        }
                    }
                    slots[0] = self.alloc_array(arr.len, arr.item_slots, data);
                }
            }
            LayoutKind::Option { inner, inner_slots } => {
                if slots.first().copied().unwrap_or(0) != 0 {
                    let end = 1 + *inner_slots as usize;
                    if let Some(sub) = slots.get_mut(1..end) {
                        self.import_detached(layouts, *inner, sub, src);
                    }
                }
            }
            LayoutKind::FixedArray {
                item,
                item_slots,
                len,
            }
            | LayoutKind::FixedBuf {
                item,
                item_slots,
                len,
            } => {
                let step = *item_slots as usize;
                if step > 0 {
                    for i in 0..*len as usize {
                        if let Some(sub) = slots.get_mut(i * step..(i + 1) * step) {
                            self.import_detached(layouts, *item, sub, src);
                        }
                    }
                }
            }
            LayoutKind::Record { fields, .. } => {
                for f in fields {
                    if layouts.get(f.layout).has_handles {
                        let start = f.offset as usize;
                        let end = start + f.slots as usize;
                        if let Some(sub) = slots.get_mut(start..end) {
                            self.import_detached(layouts, f.layout, sub, src);
                        }
                    }
                }
            }
            LayoutKind::Union { variants, .. } => {
                let tag = slots.first().copied().unwrap_or(0) as usize;
                if let Some(v) = variants.get(tag) {
                    for f in &v.fields {
                        if layouts.get(f.layout).has_handles {
                            let start = 1 + f.offset as usize;
                            let end = start + f.slots as usize;
                            if let Some(sub) = slots.get_mut(start..end) {
                                self.import_detached(layouts, f.layout, sub, src);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Inline buffer for small framed bus items (`<= 8` `u64` slots require zero heap allocation).
#[derive(Clone, Debug)]
pub enum SmallSlots {
    Inline { buf: [u64; 8], len: u8 },
    Boxed(Box<[u64]>),
}

impl SmallSlots {
    pub fn zeroed(slots: usize) -> Self {
        if slots <= 8 {
            Self::Inline {
                buf: [0; 8],
                len: slots as u8,
            }
        } else {
            Self::Boxed(vec![0; slots].into_boxed_slice())
        }
    }

    pub fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Boxed(b) => b,
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline { buf, len } => &mut buf[..usize::from(*len)],
            Self::Boxed(b) => b,
        }
    }
}

/// Framed bus item yielded by [`crate::DynFramer`].
#[derive(Clone, Debug)]
pub struct FrameItem {
    pub(crate) slots: SmallSlots,
    pub(crate) heap: Option<Box<Heap>>,
}

impl FrameItem {
    pub fn unit() -> Self {
        Self {
            slots: SmallSlots::zeroed(0),
            heap: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uiharu_core::{Tick, TickRange};

    #[test]
    fn integers_wrap_at_their_width_and_divide_by_zero_to_zero() {
        assert_eq!(arith(MirArithOp::Add, IntWidth::W8, 250, 10), 4);
        assert_eq!(
            arith(MirArithOp::Sub, IntWidth::W16, 3, 5),
            u64::from(u16::MAX) - 1
        );
        assert_eq!(arith(MirArithOp::Mul, IntWidth::W32, 0x8000_0000, 2), 0);
        assert_eq!(arith(MirArithOp::Div, IntWidth::W64, 7, 0), 0);
        assert_eq!(arith(MirArithOp::Rem, IntWidth::W64, 7, 0), 0);
        assert_eq!(arith(MirArithOp::Div, IntWidth::W64, 7, 2), 3);
        assert_eq!(arith(MirArithOp::Shl, IntWidth::W8, 0x80, 1), 0);
        assert_eq!(arith(MirArithOp::Shl, IntWidth::W8, 1, 8), 0);
        assert_eq!(arith(MirArithOp::Shl, IntWidth::W16, 1, 8), 0x100);
        assert_eq!(arith(MirArithOp::Shr, IntWidth::W16, 0x100, 8), 1);
        assert_eq!(arith(MirArithOp::Shr, IntWidth::W64, 1, 64), 0);
        assert_eq!(arith(MirArithOp::Sub, IntWidth::W64, 0, 1), u64::MAX);
        assert!(IntWidth::W8.fits(255));
        assert!(!IntWidth::W8.fits(256));
        assert!(IntWidth::W64.fits(i128::from(u64::MAX)));
    }

    #[test]
    fn signed_integers_are_held_sign_extended() {
        let slot = i64::cast_unsigned;
        assert_eq!(IntWidth::I8.wrap(0x80), slot(-128));
        assert_eq!(IntWidth::I16.wrap(slot(-1)), slot(-1));
        assert_eq!(IntWidth::W16.wrap(slot(-1)), 0xFFFF);
        let op = |op, width, a, b| arith(op, width, slot(a), slot(b)).cast_signed();
        assert_eq!(op(MirArithOp::Add, IntWidth::I8, 127, 1), -128);
        assert_eq!(op(MirArithOp::Div, IntWidth::I16, -7, 2), -3);
        assert_eq!(op(MirArithOp::Rem, IntWidth::I16, -7, 2), -1);
        assert_eq!(op(MirArithOp::Div, IntWidth::I16, -7, 0), 0);
        assert_eq!(op(MirArithOp::Div, IntWidth::I8, -128, -1), -128);
        assert_eq!(op(MirArithOp::Div, IntWidth::I64, i64::MIN, -1), i64::MIN);
        assert_eq!(op(MirArithOp::Shr, IntWidth::I8, -128, 3), -16);
        assert_eq!(op(MirArithOp::Shr, IntWidth::I8, -1, 200), -1);
        assert_eq!(op(MirArithOp::Shl, IntWidth::I8, -1, 7), -128);
        assert_eq!(op(MirArithOp::Shl, IntWidth::I8, -1, 8), 0);
        let sub = |width, a, b| saturating_sub(width, slot(a), slot(b)).cast_signed();
        assert_eq!(sub(IntWidth::I8, -100, 100), -128);
        assert_eq!(sub(IntWidth::I64, i64::MAX, -1), i64::MAX);
        assert_eq!(sub(IntWidth::W8, 1, 2), 0);
    }

    #[test]
    fn a_type_holds_the_types_whose_numbers_are_all_its_own() {
        let held = |name: &str| -> Vec<&str> {
            let width = IntWidth::from_name(name).expect("an integer type");
            let all = IntWidth::ALL.into_iter();
            all.filter(|other| width.holds(*other))
                .map(IntWidth::name)
                .collect()
        };
        assert_eq!(held("u16"), ["u8", "u16"]);
        assert_eq!(held("i8"), ["i8"]);
        assert_eq!(held("i32"), ["u8", "u16", "i8", "i16", "i32"]);
        assert_eq!(held("u64"), ["u8", "u16", "u32", "u64"]);
        assert_eq!(held("i64"), ["u8", "u16", "u32", "i8", "i16", "i32", "i64"]);
    }

    #[test]
    fn batches_join_provenance_and_hand_everything_out() {
        let mut batch = FlatBatch::new(2, 1);
        assert!(batch.is_empty());
        batch.push(
            &[1],
            Provenance::over(TickRange::new(Tick(10), Tick(20)), Tick(19)),
        );
        batch.push(
            &[2],
            Provenance::over(TickRange::new(Tick(20), Tick(30)), Tick(29)),
        );
        assert!(batch.is_full());
        batch.push(&[3], Provenance::at(Tick(40)));
        assert_eq!(batch.len, 2, "a full batch takes nothing");
        assert_eq!(
            batch.at.map(|at| at.span),
            Some(TickRange::new(Tick(10), Tick(30)))
        );
        let (len, items, at) = batch.take();
        assert_eq!(len, 2);
        assert_eq!(items, vec![1, 2]);
        assert_eq!(at.map(|at| at.settled), Some(Tick(29)));
        assert!(batch.is_empty());
        assert_eq!(batch.take().2, None);
    }
}
