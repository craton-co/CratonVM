// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Per-basic-block CSE helpers for layout-epoch checks, ZGC read-bounds /
//! barriered reference field loads, and `Op::Unbox` exact-class / compact proofs.
//!
//! State is strictly scoped to a single straight-line basic block during lowering
//! and conservatively invalidated on block changes, buffer rewinds, control joins,
//! calls/safepoints, memory writes, rejoining slow paths, and spill-slot reuse.

#[allow(unused_imports)]
use super::*;

const BLOCK_CSE_FIELD_CAP: usize = 8;

#[derive(Clone, Copy, Debug)]
struct FieldLoadEntry {
    node_id: NodeId,
    base_canon: NodeId,
    field_index: u32,
    node_ty: IrType,
    cell_off: i32,
    type_tag: u8,
    slot_color: Option<u32>,
    slot_valid: bool,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::ir_lower) struct DeferredUnboxLegacyTail {
    pub(in crate::ir_lower) patch: usize,
    pub(in crate::ir_lower) done: usize,
    pub(in crate::ir_lower) uop: crate::ir::UnboxOp,
    pub(in crate::ir_lower) legacy_off: i32,
    pub(in crate::ir_lower) base_reg: u8,
    pub(in crate::ir_lower) sign_ext_i2l: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ir_lower) enum R11TailRef {
    Putfield(usize),
    Aastore(usize),
}

const BLOCK_CSE_R11_TAIL_CAP: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ir_lower) struct BiasedCardR11Tails {
    indices: [R11TailRef; BLOCK_CSE_R11_TAIL_CAP],
    len: u8,
}

impl Default for BiasedCardR11Tails {
    fn default() -> Self {
        Self::EMPTY
    }
}

impl BiasedCardR11Tails {
    pub(in crate::ir_lower) const EMPTY: Self = Self {
        indices: [R11TailRef::Putfield(0); BLOCK_CSE_R11_TAIL_CAP],
        len: 0,
    };

    pub(in crate::ir_lower) fn from_opt(idx: Option<R11TailRef>) -> Self {
        match idx {
            Some(i) => {
                let mut indices = [R11TailRef::Putfield(0); BLOCK_CSE_R11_TAIL_CAP];
                indices[0] = i;
                Self { indices, len: 1 }
            }
            None => Self::EMPTY,
        }
    }

    pub(in crate::ir_lower) fn as_slice(&self) -> &[R11TailRef] {
        &self.indices[..self.len as usize]
    }

    fn push(&mut self, idx: R11TailRef) -> bool {
        if self.as_slice().contains(&idx) {
            return true;
        }
        let n = self.len as usize;
        if n >= BLOCK_CSE_R11_TAIL_CAP {
            return false;
        }
        self.indices[n] = idx;
        self.len += 1;
        true
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::ir_lower) struct BlockCseState {
    block_idx: usize,
    synced_idx: usize,
    sealed_prev: bool,
    last_buf_pos: usize,
    layout_epoch_checked: bool,
    read_bounds_live_checked: bool,
    zgc_unarmed_checked: bool,
    satb_pre_zero_checked: bool,
    pub(in crate::ir_lower) zgc_announce_valid: bool,
    pub(in crate::ir_lower) gen_tlab_thread_valid: bool,
    pub(in crate::ir_lower) gen_tlab_aligned: bool,
    pub(in crate::ir_lower) gen_tlab_cursor_r9: bool,
    compact_checked: [NodeId; BLOCK_CSE_FIELD_CAP],
    compact_checked_len: u8,
    biased_card_r11: Option<(u64, Option<NodeId>, BiasedCardR11Tails)>,
    g1_young_ptr_r11: Option<(NodeId, Option<R11TailRef>)>,
    field_loads: [Option<FieldLoadEntry>; BLOCK_CSE_FIELD_CAP],
    field_next: usize,
}

impl Default for BlockCseState {
    fn default() -> Self {
        Self {
            block_idx: usize::MAX,
            synced_idx: 0,
            sealed_prev: false,
            last_buf_pos: 0,
            layout_epoch_checked: false,
            read_bounds_live_checked: false,
            zgc_unarmed_checked: false,
            satb_pre_zero_checked: false,
            zgc_announce_valid: false,
            gen_tlab_thread_valid: false,
            gen_tlab_aligned: false,
            gen_tlab_cursor_r9: false,
            compact_checked: [NO_NODE; BLOCK_CSE_FIELD_CAP],
            compact_checked_len: 0,
            biased_card_r11: None,
            g1_young_ptr_r11: None,
            field_loads: [None; BLOCK_CSE_FIELD_CAP],
            field_next: 0,
        }
    }
}

impl BlockCseState {
    fn invalidate_all(&mut self) {
        self.layout_epoch_checked = false;
        self.read_bounds_live_checked = false;
        self.zgc_unarmed_checked = false;
        self.satb_pre_zero_checked = false;
        self.zgc_announce_valid = false;
        self.gen_tlab_thread_valid = false;
        self.gen_tlab_aligned = false;
        self.gen_tlab_cursor_r9 = false;
        self.compact_checked = [NO_NODE; BLOCK_CSE_FIELD_CAP];
        self.compact_checked_len = 0;
        self.biased_card_r11 = None;
        self.g1_young_ptr_r11 = None;
        self.field_loads = [None; BLOCK_CSE_FIELD_CAP];
        self.field_next = 0;
    }

    fn reset_for(&mut self, block_idx: usize, synced_idx: usize, buf_pos: usize) {
        self.block_idx = block_idx;
        self.synced_idx = synced_idx;
        self.sealed_prev = false;
        self.last_buf_pos = buf_pos;
        self.invalidate_all();
    }

    fn invalidate_slot_color(&mut self, color: u32) {
        for slot in &mut self.field_loads {
            if let Some(entry) = slot {
                if entry.slot_color == Some(color) {
                    entry.slot_valid = false;
                }
            }
        }
    }

    fn push_field_load(&mut self, entry: FieldLoadEntry) {
        // Avoid keeping duplicate entries for the same canonical load key.
        for slot in &mut self.field_loads {
            if let Some(existing) = slot {
                if existing.base_canon == entry.base_canon
                    && existing.field_index == entry.field_index
                    && existing.node_ty == entry.node_ty
                    && existing.cell_off == entry.cell_off
                    && existing.type_tag == entry.type_tag
                    && (entry.slot_valid || !existing.slot_valid)
                {
                    *slot = Some(entry);
                    return;
                }
            }
        }
        let idx = self.field_next % BLOCK_CSE_FIELD_CAP;
        self.field_loads[idx] = Some(entry);
        self.field_next = idx + 1;
    }
}

fn block_cse_op_preserves_state(op: &Op) -> bool {
    op_cannot_deopt(op)
        || matches!(
            op,
            Op::Guard { .. }
                | Op::ArrayLength
                | Op::ArrayLoad(
                    MemKind::Int
                        | MemKind::Long
                        | MemKind::Byte
                        | MemKind::Char
                        | MemKind::Short
                        | MemKind::Float
                        | MemKind::Double
                )
        )
        || matches!(op, Op::Unbox { op: uop, .. } if uop.is_load())
}

pub(in crate::ir_lower) fn block_cse_op_preserves_r11(op: &Op) -> bool {
    matches!(
        op,
        Op::Param(_)
            | Op::Const(_)
            | Op::ConstF(_)
            | Op::I2L
            | Op::L2I
            | Op::F2I
            | Op::F2L
            | Op::D2I
            | Op::D2L
            | Op::Neg
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Cmp(_)
            | Op::LCmp
            | Op::FCmp { .. }
            | Op::Store(MemKind::Ref)
            | Op::ArrayStore(MemKind::Ref)
            | Op::Guard { .. }
            | Op::KeepAlive
    )
}

fn block_cse_op_preserves_zgc_announce_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Param(_)
            | Op::Const(_)
            | Op::ConstF(_)
            | Op::I2L
            | Op::L2I
            | Op::Add
            | Op::Sub
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::ArrayLength
    )
}

fn block_cse_op_preserves_gen_tlab_op(n: &crate::ir::Node) -> bool {
    if block_cse_op_preserves_zgc_announce_op(&n.op) {
        return true;
    }
    match n.op {
        Op::Phi
        | Op::Merge
        | Op::Region
        | Op::Proj(_)
        | Op::Mul
        | Op::Neg
        | Op::Cmp(_)
        | Op::LCmp
        | Op::Guard { .. }
        | Op::KeepAlive => true,
        Op::ArrayLoad(k) => {
            !n.is_volatile_access()
                && (!matches!(k, MemKind::Ref)
                    || (!crate::x64::zgc_ref_element_load_calls_helper()
                        && !crate::x64::zgc_read_barrier_blocks_inline_fields()))
        }
        Op::ArrayStore(k) => {
            !n.is_volatile_access()
                && !matches!(k, MemKind::Ref)
                && crate::gpu_barrier::barrier_bytes().is_none()
        }
        _ => false,
    }
}

pub(in crate::ir_lower) fn node_exact_non_null_class(
    graph: &Graph,
    value: NodeId,
    depth: u8,
) -> Option<u32> {
    let node = graph.nodes.get(value as usize)?;
    match &node.op {
        Op::New { class_id, .. } => Some(*class_id),
        Op::IndyRootRef { slot_addr } => graph
            .const_ref_meta
            .get(slot_addr)
            .filter(|m| m.non_null)
            .and_then(|m| m.exact_class_id),
        Op::Const(raw) if *raw != 0 && node.ty == IrType::Ref => graph
            .const_ref_meta
            .get(&(*raw as usize))
            .filter(|m| m.non_null)
            .and_then(|m| m.exact_class_id),
        Op::LoadStatic {
            class_id,
            field_index,
            ..
        } => graph.const_ref_meta.values().find_map(|m| {
            (m.non_null && m.static_field == Some((*class_id, *field_index)))
                .then_some(m.exact_class_id)
                .flatten()
        }),
        Op::Phi if depth < 4 => {
            let mut exact: Option<u32> = None;
            let mut seen_any = false;
            for &inp in node.inputs.iter().skip(1) {
                if inp == value {
                    continue;
                }
                let cid = node_exact_non_null_class(graph, inp, depth + 1)?;
                seen_any = true;
                match exact {
                    None => exact = Some(cid),
                    Some(prev) if prev == cid => {}
                    Some(_) => return None,
                }
            }
            if seen_any {
                exact
            } else {
                None
            }
        }
        _ => None,
    }
}

impl<'a> Lowerer<'a> {
    fn block_cse_sync(&self, state: &mut BlockCseState) -> Option<(NodeId, usize)> {
        let cur_id = self.cur_def?;
        if self.mir_mode == MirMode::Verify {
            state.invalidate_all();
            return None;
        }
        let block = self.schedule.blocks.get(self.cur_lower_block)?;
        let cur_idx = block.nodes.iter().position(|&nid| nid == cur_id)?;
        let buf_pos = self.buf.pos();
        if state.block_idx != self.cur_lower_block
            || buf_pos < state.last_buf_pos
            || cur_idx < state.synced_idx
        {
            state.reset_for(self.cur_lower_block, cur_idx, buf_pos);
            return Some((cur_id, cur_idx));
        }
        if state.synced_idx < cur_idx {
            let start = if state.sealed_prev {
                state.synced_idx + 1
            } else {
                state.synced_idx
            };
            for &mid_id in &block.nodes[start..cur_idx] {
                let node_opt = self.graph.nodes.get(mid_id as usize);
                let inline_ref_load = node_opt.is_some_and(|n| {
                    matches!(n.op, Op::ArrayLoad(MemKind::Ref))
                        && !n.is_volatile_access()
                        && !crate::x64::zgc_ref_element_load_calls_helper()
                        && !narrow_oops_enabled()
                        && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                });
                let preserves =
                    inline_ref_load || node_opt.is_some_and(|n| block_cse_op_preserves_state(&n.op));
                let keep_zgc = state.zgc_announce_valid
                    && !matches!(self.assigned_gpr(mid_id), Some(R9 | R10))
                    && node_opt.is_some_and(|n| block_cse_op_preserves_zgc_announce_op(&n.op));
                let keep_gen_thread = state.gen_tlab_thread_valid
                    && self.assigned_gpr(mid_id) != Some(R10)
                    && node_opt.is_some_and(block_cse_op_preserves_gen_tlab_op);
                let keep_gen_aligned = keep_gen_thread && state.gen_tlab_aligned;
                let keep_gen_cursor_r9 = keep_gen_aligned
                    && state.gen_tlab_cursor_r9
                    && self.assigned_gpr(mid_id) != Some(R9);
                if !preserves {
                    state.invalidate_all();
                    state.zgc_announce_valid = keep_zgc;
                    state.gen_tlab_thread_valid = keep_gen_thread;
                    state.gen_tlab_aligned = keep_gen_aligned;
                    state.gen_tlab_cursor_r9 = keep_gen_cursor_r9;
                    if !keep_zgc && !keep_gen_thread {
                        break;
                    }
                    continue;
                }
                state.zgc_announce_valid = keep_zgc;
                state.gen_tlab_thread_valid = keep_gen_thread;
                state.gen_tlab_aligned = keep_gen_aligned;
                state.gen_tlab_cursor_r9 = keep_gen_cursor_r9;
                let r11_ok = (inline_ref_load
                    || node_opt.is_some_and(|n| block_cse_op_preserves_r11(&n.op)))
                    && self.assigned_gpr(mid_id) != Some(R11);
                if !r11_ok {
                    state.biased_card_r11 = None;
                }
                if !r11_ok
                    || node_opt.is_some_and(|n| {
                        matches!(n.op, Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref))
                    })
                {
                    state.g1_young_ptr_r11 = None;
                }
                if let Some(color) = self
                    .slot_plan
                    .node_color
                    .get(mid_id as usize)
                    .copied()
                    .flatten()
                {
                    state.invalidate_slot_color(color);
                }
            }
            state.sealed_prev = false;
            state.synced_idx = cur_idx;
        }
        state.last_buf_pos = buf_pos;
        Some((cur_id, cur_idx))
    }

    /// True when the current straight-line basic block already executed a
    /// non-rejoining layout-epoch check with no intervening safepoint or call.
    pub(in crate::ir_lower) fn block_cse_layout_epoch_checked(&self) -> bool {
        let mut state = self.block_cse.get();
        let ok = self.block_cse_sync(&mut state).is_some() && state.layout_epoch_checked;
        self.block_cse.set(state);
        ok
    }

    /// Record that the current node just passed a non-rejoining layout-epoch check.
    pub(in crate::ir_lower) fn block_cse_mark_layout_epoch_checked(&mut self) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            state.layout_epoch_checked = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// Return `Some(tails)` if `R11` already holds `biased` in this
    /// basic block with no intervening `R11` clobber (and matching `base_canon`
    /// when young-skip jumps could bypass `movabs`).
    pub(in crate::ir_lower) fn block_cse_biased_card_r11_matches(
        &self,
        biased: u64,
        base_canon: Option<NodeId>,
    ) -> Option<BiasedCardR11Tails> {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let matched = synced
            .then_some(state.biased_card_r11)
            .flatten()
            .and_then(|(val, prev_base, tails)| {
                let base_ok = match prev_base {
                    None => true,
                    Some(pb) => base_canon == Some(pb),
                };
                (val == biased && base_ok).then_some(tails)
            });
        self.block_cse.set(state);
        matched
    }

    pub(in crate::ir_lower) fn block_cse_set_biased_card_r11(
        &mut self,
        biased: u64,
        base_canon: Option<NodeId>,
        tail_ref: Option<R11TailRef>,
    ) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            let keep_satb_pre = state.satb_pre_zero_checked;
            state.invalidate_all();
            state.satb_pre_zero_checked = keep_satb_pre;
            state.biased_card_r11 =
                Some((biased, base_canon, BiasedCardR11Tails::from_opt(tail_ref)));
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_satb_pre_zero_checked(&self) -> bool {
        let mut state = self.block_cse.get();
        let ok = self.block_cse_sync(&mut state).is_some() && state.satb_pre_zero_checked;
        self.block_cse.set(state);
        ok
    }

    pub(in crate::ir_lower) fn block_cse_set_satb_pre_zero_checked(&mut self, checked: bool) {
        let mut state = self.block_cse.get();
        if let Some((cur_id, _)) = self.block_cse_sync(&mut state) {
            state.satb_pre_zero_checked = checked;
            self.block_cse_seal(&mut state, cur_id);
        } else {
            state.satb_pre_zero_checked = false;
        }
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_attach_r11_tail(&mut self, tail_ref: R11TailRef) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            if let Some((biased, base_canon, mut tails)) = state.biased_card_r11 {
                if tails.push(tail_ref) {
                    state.biased_card_r11 = Some((biased, base_canon, tails));
                } else {
                    state.biased_card_r11 = None;
                }
                state.last_buf_pos = self.buf.pos();
            }
            if let Some((base_canon, _)) = state.g1_young_ptr_r11 {
                state.g1_young_ptr_r11 = Some((base_canon, Some(tail_ref)));
                state.last_buf_pos = self.buf.pos();
            }
        }
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_g1_young_r11_matches(
        &self,
        base_canon: NodeId,
    ) -> Option<Option<R11TailRef>> {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let matched = synced
            .then_some(state.g1_young_ptr_r11)
            .flatten()
            .and_then(|(prev_base, tail)| (prev_base == base_canon).then_some(tail));
        self.block_cse.set(state);
        matched
    }

    pub(in crate::ir_lower) fn block_cse_set_g1_young_r11(
        &mut self,
        base_canon: NodeId,
        tail_ref: Option<R11TailRef>,
    ) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            let gen_thread = state.gen_tlab_thread_valid;
            let gen_aligned = state.gen_tlab_aligned;
            let gen_cursor_r9 = state.gen_tlab_cursor_r9;
            state.invalidate_all();
            state.g1_young_ptr_r11 = Some((base_canon, tail_ref));
            state.gen_tlab_thread_valid = gen_thread;
            state.gen_tlab_aligned = gen_aligned;
            state.gen_tlab_cursor_r9 = gen_cursor_r9;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_keep_g1_young_r11(&mut self) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            let preserved = state.g1_young_ptr_r11;
            let zgc = state.zgc_announce_valid;
            let gen_thread = state.gen_tlab_thread_valid;
            let gen_aligned = state.gen_tlab_aligned;
            let gen_cursor_r9 = state.gen_tlab_cursor_r9;
            state.invalidate_all();
            state.g1_young_ptr_r11 = preserved;
            state.zgc_announce_valid = zgc;
            state.gen_tlab_thread_valid = gen_thread;
            state.gen_tlab_aligned = gen_aligned;
            state.gen_tlab_cursor_r9 = gen_cursor_r9;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_invalidate_r11(&self) {
        let mut state = self.block_cse.get();
        if state.biased_card_r11.is_some() || state.g1_young_ptr_r11.is_some() {
            state.biased_card_r11 = None;
            state.g1_young_ptr_r11 = None;
            self.block_cse.set(state);
        }
    }

    pub(in crate::ir_lower) fn block_cse_keep_biased_card_r11(&mut self) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            let preserved = state.biased_card_r11;
            let zgc = state.zgc_announce_valid;
            let keep_satb_pre = state.satb_pre_zero_checked;
            state.invalidate_all();
            state.satb_pre_zero_checked = keep_satb_pre;
            state.biased_card_r11 = preserved;
            state.zgc_announce_valid = zgc;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// True when the current basic block already validated ZGC TLAB thread (`R10`)
    /// and announce (`R9`) with no intervening clobber or safepoint.
    pub(in crate::ir_lower) fn block_cse_zgc_announce_valid(&self) -> bool {
        let mut state = self.block_cse.get();
        let ok = self.block_cse_sync(&mut state).is_some() && state.zgc_announce_valid;
        self.block_cse.set(state);
        ok
    }

    /// Record that the current ZGC split allocation left `R10` (thread) and
    /// `R9` (validated non-null announce) live for subsequent allocations in this block.
    pub(in crate::ir_lower) fn block_cse_mark_zgc_announce_valid(&mut self) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            state.invalidate_all();
            state.zgc_announce_valid = true;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// Preserve an active `zgc_announce_valid` across a ZGC deferred `ArrayStore(Ref)`
    /// whose cold helper tail reloads `(R10, R9)` before resuming. Returns `true`
    /// when `zgc_announce_valid` was live entering this node.
    pub(in crate::ir_lower) fn block_cse_preserve_zgc_announce_on_aastore(&mut self) -> bool {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let was_valid = synced && state.zgc_announce_valid;
        let gen_thread = synced && state.gen_tlab_thread_valid;
        let gen_aligned = gen_thread && state.gen_tlab_aligned;
        let gen_cursor_r9 = gen_aligned && state.gen_tlab_cursor_r9;
        state.invalidate_all();
        if was_valid || gen_thread {
            state.zgc_announce_valid = was_valid;
            state.gen_tlab_thread_valid = gen_thread;
            state.gen_tlab_aligned = gen_aligned;
            state.gen_tlab_cursor_r9 = gen_cursor_r9;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
        was_valid
    }

    /// Step 3B: seed `gen_tlab_thread_valid` at an admitted loop block entry.
    pub(in crate::ir_lower) fn block_cse_seed_loop_header_gen_tlab(&self, block_idx: usize) {
        let mut state = self.block_cse.get();
        state.block_idx = block_idx;
        state.synced_idx = 0;
        state.sealed_prev = false;
        state.last_buf_pos = self.buf.pos();
        state.invalidate_all();
        state.gen_tlab_thread_valid = true;
        state.gen_tlab_aligned = false;
        self.block_cse.set(state);
    }

    pub(in crate::ir_lower) fn block_cse_gen_tlab_end_of_block(&self, block_idx: usize) -> bool {
        let Some(block) = self.schedule.blocks.get(block_idx) else {
            return false;
        };
        let state = self.block_cse.get();
        if state.block_idx != block_idx
            || !state.gen_tlab_thread_valid
            || self.buf.pos() < state.last_buf_pos
        {
            return false;
        }
        let start = if state.sealed_prev {
            state.synced_idx.saturating_add(1)
        } else {
            state.synced_idx
        };
        if start > block.nodes.len() {
            return false;
        }
        block.nodes[start..].iter().all(|&mid_id| {
            self.assigned_gpr(mid_id) != Some(R10)
                && self
                    .graph
                    .nodes
                    .get(mid_id as usize)
                    .is_some_and(block_cse_op_preserves_gen_tlab_op)
        })
    }

    pub(in crate::ir_lower) fn edge_copies_touch_r10(&self, pred: usize, succ: usize) -> bool {
        let merge_ctrl = self.schedule.blocks[succ].ctrl;
        if let Some(phis) = self.phis_by_merge.get(&merge_ctrl) {
            if phis.iter().any(|&phi| self.assigned_gpr(phi) == Some(R10)) {
                return true;
            }
        }
        self.ls_edge_copies.iter().any(|e| {
            e.pred == pred
                && e.succ == succ
                && e.copies.iter().any(|&(_, dst_reg, _)| dst_reg == R10)
        })
    }

    /// Step 3B: plan innermost Gen/G1 allocation loops whose preheader, header,
    /// body, and single back-edge latch can preserve the TLS thread pointer in
    /// `R10` across iterations.
    pub(in crate::ir_lower) fn plan_gen_tlab_loop_headers(&mut self) {
        self.gen_tlab_loop_headers.clear();
        self.gen_tlab_in_loop_blocks.clear();
        let nb = self.schedule.blocks.len();
        self.gen_tlab_block_out_valid = vec![false; nb];
        if cratonvm_types::jit_tlab_registration_required()
            || self.mir_mode == MirMode::Verify
            || !ir_inline_tlab_enabled()
            || !self.gen_alloc_tail_admitted()
            || !self.graph.catch_arm_sites.is_empty()
            || !Self::ir_gc_point_maps_enabled()
        {
            return;
        }
        let tls_disp = self.peek_tlab_thread_tls_disp();
        let slot_off = self.shadow_thread_slot_off;
        if tls_disp == 0 && slot_off <= 0 {
            return;
        }
        for header_b in 1..nb {
            if self.call_throw_entry_blocks.contains(&header_b)
                || !self.schedule.dom.dominates(0, header_b)
            {
                continue;
            }
            let hdr = &self.schedule.blocks[header_b];
            if hdr.predecessors.len() != 2 {
                continue;
            }
            let (p0, p1) = (hdr.predecessors[0], hdr.predecessors[1]);
            let (pre_b, latch_b) = if p0 < header_b && p1 >= header_b {
                (p0, p1)
            } else if p1 < header_b && p0 >= header_b {
                (p1, p0)
            } else {
                continue;
            };
            if !self.schedule.dom.dominates(header_b, latch_b) {
                continue;
            }
            let pre_blk = &self.schedule.blocks[pre_b];
            let latch_blk = &self.schedule.blocks[latch_b];
            if pre_blk.terminator.is_some()
                || pre_blk.successors.as_slice() != [header_b]
                || latch_blk.terminator.is_some()
                || latch_blk.successors.as_slice() != [header_b]
            {
                continue;
            }

            let mut in_loop = vec![false; nb];
            in_loop[header_b] = true;
            let mut work = Vec::new();
            if latch_b != header_b {
                in_loop[latch_b] = true;
                work.push(latch_b);
            }
            while let Some(b) = work.pop() {
                for &p in &self.schedule.blocks[b].predecessors {
                    if !in_loop[p] {
                        in_loop[p] = true;
                        work.push(p);
                    }
                }
            }

            let mut loop_blocks = Vec::new();
            let mut ok = true;
            for b in 0..nb {
                if !in_loop[b] {
                    continue;
                }
                if !self.schedule.dom.dominates(header_b, b) {
                    ok = false;
                    break;
                }
                let blk = &self.schedule.blocks[b];
                if b != header_b
                    && (self.call_throw_entry_blocks.contains(&b)
                        || blk.predecessors.iter().any(|&p| !in_loop[p]))
                {
                    ok = false;
                    break;
                }
                if b != latch_b && blk.successors.iter().any(|&s| in_loop[s] && s <= b) {
                    ok = false;
                    break;
                }
                if let Some(term) = blk.terminator {
                    if !matches!(self.graph.nodes[term as usize].op, Op::If) {
                        ok = false;
                        break;
                    }
                }
                loop_blocks.push(b);
            }
            if !ok
                || loop_blocks.iter().any(|&b| {
                    self.schedule.blocks[b]
                        .successors
                        .iter()
                        .any(|&s| in_loop[s] && self.edge_copies_touch_r10(b, s))
                })
            {
                continue;
            }

            let mut saw_alloc = false;
            'blocks: for &b in &loop_blocks {
                for &nid in &self.schedule.blocks[b].nodes {
                    if self.assigned_gpr(nid) == Some(R10)
                        || self
                            .cs_republish_after
                            .get(&nid)
                            .is_some_and(|vs| vs.iter().any(|&v| self.assigned_gpr(v) == Some(R10)))
                    {
                        ok = false;
                        break 'blocks;
                    }
                    let Some(n) = self.graph.nodes.get(nid as usize) else {
                        ok = false;
                        break 'blocks;
                    };
                    if matches!(n.op, Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. }) {
                        ok = false;
                        break 'blocks;
                    }
                    if matches!(n.op, Op::New { .. } | Op::NewArray { .. }) {
                        saw_alloc = true;
                        continue;
                    }
                    let op_ok = block_cse_op_preserves_gen_tlab_op(n)
                        || (!n.is_volatile_access()
                            && match n.op {
                                Op::Load(k) => !matches!(k, MemKind::Ref) || !narrow_oops_enabled(),
                                Op::Store(k) => {
                                    !matches!(k, MemKind::Ref)
                                        || self.g1_ref_store_available()
                                        || self.gen_ref_store_tlab_r10_safe()
                                }
                                Op::ArrayStore(MemKind::Ref) => {
                                    self.g1_ref_store_available()
                                        || self.gen_ref_store_tlab_r10_safe()
                                }
                                _ => false,
                            });
                    if !op_ok {
                        ok = false;
                        break 'blocks;
                    }
                }
            }
            if !ok || !saw_alloc {
                continue;
            }

            self.gen_tlab_loop_headers
                .insert(header_b, (pre_b, latch_b, tls_disp, slot_off));
            self.gen_tlab_in_loop_blocks.extend(loop_blocks);
        }
    }

    /// True when linear-scan register allocation never assigns `R9`, leaving
    /// `R9` free for straight-line Gen/G1 TLAB cursor forwarding.
    pub(in crate::ir_lower) fn gen_tlab_r9_free(&self) -> bool {
        !self.gp_reg_of.contains(&Some(R9))
    }

    /// True when Generational reference stores lower via SIB-deferred whole-heap
    /// card checks that avoid `R10` on the fast path and reload `R10` on cold tails.
    pub(in crate::ir_lower) fn gen_ref_store_tlab_r10_safe(&self) -> bool {
        self.mir_mode == MirMode::Off
            && !crate::x64::ir_ref_store_trace_enabled()
            && crate::x64::ir_gated_ref_store_enabled()
            && crate::x64::inline_putfield_enabled()
            && cratonvm_types::compact_ref_fields_enabled()
            && !crate::x64::narrow_oops_block_inline_fields()
            && crate::x64::zgc_colored_inline_store_base().is_none()
            && self.zgc_fused_gate.is_none()
            && self.ref_store_gates.is_some()
            && self.ref_store_post_skip_mask == Some(cratonvm_types::GC_FLAG_OLD_GEN)
            && self.ir_inline_card_view().is_some_and(|(v, ..)| {
                crate::x64::card_view_whole_heap_form(v)
                    && crate::x64::card_view_hull_baked(v).is_some()
                    && (ir_card_view_has_summary(v)
                        || crate::x64::jit_whole_heap_cond_card_mark_enabled())
                    && crate::x64::jit_whole_heap_card_mark_sib_enabled()
                    && crate::x64::jit_whole_heap_miss_young_skip_enabled()
                    && crate::x64::jit_post_only_card_mark_enabled()
            })
    }

    /// Snapshot `(gen_tlab_thread_valid, gen_tlab_aligned, gen_tlab_cursor_r9)`
    /// entering a reference store before internal CSE helpers invalidate state.
    pub(in crate::ir_lower) fn block_cse_snapshot_gen_tlab(&self) -> (bool, bool, bool) {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let thread_valid = synced && state.gen_tlab_thread_valid;
        let aligned = thread_valid && state.gen_tlab_aligned;
        let cursor_r9 = aligned && state.gen_tlab_cursor_r9;
        self.block_cse.set(state);
        (thread_valid, aligned, cursor_r9)
    }

    /// Seal or clear `gen_tlab_*` at the end of a reference store without
    /// disturbing `biased_card_r11`, `g1_young_ptr_r11`, or `satb_pre_zero_checked`.
    pub(in crate::ir_lower) fn block_cse_finish_gen_tlab_after_store(
        &mut self,
        saved: (bool, bool, bool),
        preserve_r10: bool,
        preserve_r9: bool,
    ) {
        let mut state = self.block_cse.get();
        if let Some((cur_id, _)) = self.block_cse_sync(&mut state) {
            if preserve_r10 && saved.0 {
                state.gen_tlab_thread_valid = true;
                state.gen_tlab_aligned = saved.1;
                state.gen_tlab_cursor_r9 = preserve_r9 && saved.1 && saved.2;
                self.block_cse_seal(&mut state, cur_id);
            } else {
                state.gen_tlab_thread_valid = false;
                state.gen_tlab_aligned = false;
                state.gen_tlab_cursor_r9 = false;
            }
        } else {
            state.gen_tlab_thread_valid = false;
            state.gen_tlab_aligned = false;
            state.gen_tlab_cursor_r9 = false;
        }
        self.block_cse.set(state);
    }

    /// Return `(gen_tlab_thread_valid, gen_tlab_aligned)` for the current node.
    pub(in crate::ir_lower) fn block_cse_gen_tlab_state(&self) -> (bool, bool) {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let out = if synced {
            (
                state.gen_tlab_thread_valid,
                state.gen_tlab_thread_valid && state.gen_tlab_aligned,
            )
        } else {
            (false, false)
        };
        self.block_cse.set(state);
        out
    }

    /// True when the current node inherits an aligned Gen/G1 TLAB cursor in `R9`.
    pub(in crate::ir_lower) fn block_cse_gen_tlab_cursor_r9_valid(&self) -> bool {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let ok = synced
            && state.gen_tlab_thread_valid
            && state.gen_tlab_aligned
            && state.gen_tlab_cursor_r9;
        self.block_cse.set(state);
        ok
    }

    /// Record that a Gen/G1 inline TLAB bump left `R10` holding the non-null
    /// thread pointer (and optionally an 8-byte-aligned TLAB cursor).
    pub(in crate::ir_lower) fn block_cse_mark_gen_tlab_valid(&mut self, aligned: bool) {
        self.block_cse_mark_gen_tlab_valid_r9(aligned, false);
    }

    /// Record Gen/G1 `R10` validity and optional `R9` TLAB-cursor forwarding.
    pub(in crate::ir_lower) fn block_cse_mark_gen_tlab_valid_r9(
        &mut self,
        aligned: bool,
        cursor_r9: bool,
    ) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            state.invalidate_all();
            state.gen_tlab_thread_valid = true;
            state.gen_tlab_aligned = aligned;
            state.gen_tlab_cursor_r9 = aligned && cursor_r9;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// Clear any cached Gen/G1 `R10` / TLAB-cursor proof.
    pub(in crate::ir_lower) fn block_cse_clear_gen_tlab(&mut self) {
        let mut state = self.block_cse.get();
        if state.gen_tlab_thread_valid || state.gen_tlab_aligned || state.gen_tlab_cursor_r9 {
            state.gen_tlab_thread_valid = false;
            state.gen_tlab_aligned = false;
            state.gen_tlab_cursor_r9 = false;
            self.block_cse.set(state);
        }
    }

    /// Invalidate cached GC thread/announce/barrier state when caller-saved `reg` is overwritten.
    pub(in crate::ir_lower) fn block_cse_invalidate_caller_saved_gpr(&mut self, reg: u8) {
        let mut state = self.block_cse.get();
        let mut dirty = false;
        if matches!(reg, R9 | R10) && (state.zgc_announce_valid || state.gen_tlab_cursor_r9) {
            state.zgc_announce_valid = false;
            state.gen_tlab_cursor_r9 = false;
            dirty = true;
        }
        if reg == R10 && (state.gen_tlab_thread_valid || state.gen_tlab_aligned) {
            state.gen_tlab_thread_valid = false;
            state.gen_tlab_aligned = false;
            dirty = true;
        }
        if reg == R11 && (state.biased_card_r11.is_some() || state.g1_young_ptr_r11.is_some()) {
            state.biased_card_r11 = None;
            state.g1_young_ptr_r11 = None;
            dirty = true;
        }
        if dirty {
            self.block_cse.set(state);
        }
    }

    /// Preserve `(gen_tlab_thread_valid, gen_tlab_aligned)` across a G1 deferred
    /// `ArrayStore(Ref)` whose fast path did not write `R10` and whose cold
    /// resume tails reload `R10`.
    pub(in crate::ir_lower) fn block_cse_preserve_gen_tlab_on_g1_aastore(&mut self) -> (bool, bool) {
        let mut state = self.block_cse.get();
        let synced = self.block_cse_sync(&mut state).is_some();
        let thread_valid = synced && state.gen_tlab_thread_valid;
        let aligned = thread_valid && state.gen_tlab_aligned;
        let cursor_r9 = aligned && state.gen_tlab_cursor_r9;
        let g1_r11 = synced.then_some(state.g1_young_ptr_r11).flatten();
        state.invalidate_all();
        state.g1_young_ptr_r11 = g1_r11;
        if thread_valid {
            state.gen_tlab_thread_valid = true;
            state.gen_tlab_aligned = aligned;
            state.gen_tlab_cursor_r9 = cursor_r9;
            state.sealed_prev = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
        (thread_valid, aligned)
    }

    /// True when the current basic block already passed a non-rejoining
    /// `JIT_READ_BOUNDS` liveness check with no intervening safepoint or call.
    pub(in crate::ir_lower) fn block_cse_read_bounds_live_checked(&self) -> bool {
        let mut state = self.block_cse.get();
        let ok = self.block_cse_sync(&mut state).is_some() && state.read_bounds_live_checked;
        self.block_cse.set(state);
        ok
    }

    /// Record that the current node passed a non-rejoining `JIT_READ_BOUNDS` guard.
    pub(in crate::ir_lower) fn block_cse_mark_read_bounds_live_checked(&mut self) {
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            state.read_bounds_live_checked = true;
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// True when the current straight-line basic block already passed a
    /// non-rejoining `ZGC_READ_BARRIER_ARMED == 0` guard with no intervening
    /// safepoint, call, store, or rejoining slow path.
    pub(in crate::ir_lower) fn block_cse_zgc_unarmed_checked(&self) -> bool {
        let mut state = self.block_cse.get();
        let ok = self.block_cse_sync(&mut state).is_some() && state.zgc_unarmed_checked;
        self.block_cse.set(state);
        ok
    }

    /// Record that the current node passed a non-rejoining ZGC unarmed guard.
    pub(in crate::ir_lower) fn block_cse_mark_zgc_unarmed_checked(&mut self) {
        let mut state = self.block_cse.get();
        if let Some((cur_id, _)) = self.block_cse_sync(&mut state) {
            state.zgc_unarmed_checked = true;
            self.block_cse_seal(&mut state, cur_id);
        }
        self.block_cse.set(state);
    }

    /// Mark `cur_id` processed so the next sync skips it. Its own home write is
    /// applied here, since that skip is the only other place it would be.
    fn block_cse_seal(&self, state: &mut BlockCseState, cur_id: NodeId) {
        if let Some(color) = self
            .slot_plan
            .node_color
            .get(cur_id as usize)
            .copied()
            .flatten()
        {
            state.invalidate_slot_color(color);
        }
        state.sealed_prev = true;
        state.last_buf_pos = self.buf.pos();
    }

    /// True when the current basic block already passed a non-rejoining
    /// `GC_FLAG_COMPACT` check on `base`'s canonical SSA node.
    pub(in crate::ir_lower) fn block_cse_compact_checked(&self, base: NodeId) -> bool {
        let base_canon = self.field_proof_canon(base);
        let mut state = self.block_cse.get();
        let len = usize::from(state.compact_checked_len).min(BLOCK_CSE_FIELD_CAP);
        let ok = self.block_cse_sync(&mut state).is_some()
            && state.compact_checked[..len].contains(&base_canon);
        self.block_cse.set(state);
        ok
    }

    /// Record that `base` passed a deopting/non-rejoining compact-header guard.
    pub(in crate::ir_lower) fn block_cse_mark_compact_checked(&mut self, base: NodeId) {
        let base_canon = self.field_proof_canon(base);
        let mut state = self.block_cse.get();
        if self.block_cse_sync(&mut state).is_some() {
            let len = usize::from(state.compact_checked_len).min(BLOCK_CSE_FIELD_CAP);
            if !state.compact_checked[..len].contains(&base_canon)
                && len < BLOCK_CSE_FIELD_CAP
            {
                state.compact_checked[len] = base_canon;
                state.compact_checked_len = (len + 1) as u8;
            }
            state.last_buf_pos = self.buf.pos();
        }
        self.block_cse.set(state);
    }

    /// Look up an already-loaded, ZGC-barriered field result in the same basic
    /// block when no intervening safepoint, call, store, or slot/register
    /// clobber could have invalidated it.
    pub(in crate::ir_lower) fn block_cse_find_field_load(
        &self,
        base: NodeId,
        field_index: u32,
        node_ty: IrType,
        cell_off: i32,
        type_tag: u8,
    ) -> Option<NodeId> {
        let base_canon = self.field_proof_canon(base);
        let mut state = self.block_cse.get();
        let found = (|| {
            let (cur_id, _) = self.block_cse_sync(&mut state)?;
            for slot in state.field_loads.iter().rev().flatten() {
                if slot.node_id == cur_id
                    || slot.base_canon != base_canon
                    || slot.field_index != field_index
                    || slot.node_ty != node_ty
                    || slot.cell_off != cell_off
                    || slot.type_tag != type_tag
                {
                    continue;
                }
                if self
                    .carry_of
                    .get(slot.node_id as usize)
                    .copied()
                    .flatten()
                    .is_some()
                    || self
                        .tail_carry_of
                        .get(slot.node_id as usize)
                        .copied()
                        .flatten()
                        .is_some()
                {
                    continue;
                }
                let gpr_live = self.resident_gpr(slot.node_id).is_some();
                let slot_live = slot.slot_valid
                    && !self
                        .home_dropped
                        .get(slot.node_id as usize)
                        .copied()
                        .unwrap_or(false)
                    && !self.is_cold_spill_only(slot.node_id)
                    && self
                        .defined_nodes
                        .get(slot.node_id as usize)
                        .copied()
                        .unwrap_or(false);
                if gpr_live || slot_live {
                    return Some(slot.node_id);
                }
            }
            None
        })();
        self.block_cse.set(state);
        found
    }

    /// Record a completed field load in the current basic block. When
    /// `had_slow_rejoin` is true, any older block-CSE proofs and entries are
    /// invalidated before inserting the freshly barriered current node.
    pub(in crate::ir_lower) fn block_cse_record_field_load(
        &mut self,
        base: NodeId,
        field_index: u32,
        node_ty: IrType,
        cell_off: i32,
        type_tag: u8,
        had_slow_rejoin: bool,
    ) {
        let base_canon = self.field_proof_canon(base);
        let mut state = self.block_cse.get();
        if let Some((cur_id, _)) = self.block_cse_sync(&mut state) {
            if had_slow_rejoin {
                state.invalidate_all();
            } else {
                // `Op::Load` is not in `block_cse_op_preserves_{gen_tlab_op,zgc_announce_op,r11}`,
                // so sealing it must drop those register proofs just as `block_cse_sync` would.
                state.zgc_announce_valid = false;
                state.gen_tlab_thread_valid = false;
                state.gen_tlab_aligned = false;
                state.gen_tlab_cursor_r9 = false;
                state.biased_card_r11 = None;
                state.g1_young_ptr_r11 = None;
            }
            let slot_color = self
                .slot_plan
                .node_color
                .get(cur_id as usize)
                .copied()
                .flatten();
            self.block_cse_seal(&mut state, cur_id);
            let slot_valid = !self
                .home_dropped
                .get(cur_id as usize)
                .copied()
                .unwrap_or(false)
                && !self.is_cold_spill_only(cur_id);
            state.push_field_load(FieldLoadEntry {
                node_id: cur_id,
                base_canon,
                field_index,
                node_ty,
                cell_off,
                type_tag,
                slot_color,
                slot_valid,
            });
        }
        self.block_cse.set(state);
    }

    /// True when `recv` is provably non-null with exact class `class_id` at
    /// this `Op::Unbox` site (same-block `unbox_class_proven`, dominating
    /// `ExactClassIs`, `Op::New { class_id }`, or uniform `Phi` thereof).
    pub(in crate::ir_lower) fn unbox_exact_class_proven(
        &self,
        recv: NodeId,
        class_id: u32,
    ) -> bool {
        if crate::ir::ir_unbox_guard_cse_enabled()
            && self.unbox_class_proven.contains(&(recv, class_id))
        {
            return true;
        }
        if self
            .field_proof_block()
            .is_some_and(|b| self.dominating_exact_class(recv, b) == Some(class_id))
        {
            return true;
        }
        let canon = self.field_proof_canon(recv);
        if (crate::ir::exact_if_nonnull_in_graph(self.graph, recv, 0) == Some(class_id)
            || (canon != recv
                && crate::ir::exact_if_nonnull_in_graph(self.graph, canon, 0) == Some(class_id)))
            && (self.receiver_already_non_null(recv)
                || self.block_guard_proves_non_null(recv)
                || self.cur_def.is_some_and(|d| self.check_elision.null_elided(d)))
        {
            return true;
        }
        node_exact_non_null_class(self.graph, recv, 0) == Some(class_id)
            || (canon != recv && node_exact_non_null_class(self.graph, canon, 0) == Some(class_id))
    }

    /// True when `layout_replace_epoch_guard` was already checked against the
    /// compile-baked epoch along all paths to this `Op::Unbox` (cross-block
    /// `epoch_proof_holds` or same-block `block_cse_layout_epoch_checked`).
    pub(in crate::ir_lower) fn unbox_layout_epoch_proven(&self) -> bool {
        (self.layout_guard_deopt_on
            && self
                .field_proof_block()
                .is_some_and(|b| self.epoch_proof_holds(b)))
            || self.block_cse_layout_epoch_checked()
    }

    /// True when `recv` in `Op::Unbox` is provably compact and its layout epoch
    /// has already been checked.
    pub(in crate::ir_lower) fn unbox_compact_proven(&self, recv: NodeId, class_id: u32) -> bool {
        if !self.unbox_layout_epoch_proven() {
            return false;
        }
        let fresh_compact = matches!(
            self.graph.nodes.get(recv as usize).map(|n| &n.op),
            Some(&Op::New { class_id: rcid, num_fields })
                if rcid == class_id
                    && cratonvm_types::compact_tlab_total_size(rcid, num_fields).is_some()
        );
        fresh_compact
            || self.opcost_class_compact_latch_proven(self.field_proof_block(), class_id)
            || (self.unbox_exact_class_proven(recv, class_id)
                && self.exact_class_is_plain_compact(class_id))
            || self
                .field_proof_block()
                .is_some_and(|b| self.field_proof_holds(&self.compact_proven, recv, b, true))
    }

    fn emit_unbox_mem_access(
        &mut self,
        uop: crate::ir::UnboxOp,
        base_reg: u8,
        disp: i32,
        sign_ext_i2l: bool,
    ) {
        let wide = uop.is_wide();
        let rex_w = 0x48 | if base_reg >= 8 { 0x01 } else { 0 };
        let rm = base_reg & 7;
        match (uop.is_load(), wide) {
            (true, true) => self.buf.emit(&[rex_w, 0x8B, 0x80 | rm]), // MOV RAX, [base + disp32]
            (true, false) if sign_ext_i2l => {
                self.buf.emit(&[rex_w, 0x63, 0x80 | rm]); // MOVSXD RAX, DWORD [base + disp32]
            }
            (true, false) => {
                if base_reg >= 8 {
                    self.buf.emit_byte(0x41);
                }
                self.buf.emit(&[0x8B, 0x80 | rm]); // MOV EAX, [base + disp32]
            }
            // LOCK XADD [base + disp32], RCX/ECX
            (false, true) => self.buf.emit(&[0xF0, rex_w, 0x0F, 0xC1, 0x88 | rm]),
            (false, false) => {
                self.buf.emit_byte(0xF0);
                if base_reg >= 8 {
                    self.buf.emit_byte(0x41);
                }
                self.buf.emit(&[0x0F, 0xC1, 0x88 | rm]);
            }
        }
        if rm == 4 {
            self.buf.emit_byte(0x24);
        }
        self.buf.emit(&disp.to_le_bytes());
    }

    /// Emit the delta staging, compact-vs-legacy dispatch (elided when
    /// `compact_proven`, or turned into a deopting compact speculation guard
    /// when `field_site_may_trap` admits it), and payload read/`LOCK XADD` for `Op::Unbox`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn emit_unbox_delta_and_field_access(
        &mut self,
        node: &Node,
        uop: crate::ir::UnboxOp,
        recv: NodeId,
        class_id: u32,
        compact_off: i32,
        legacy_off: i32,
        bci: usize,
        value_equivalent: bool,
    ) {
        self.emit_unbox_delta_and_field_access_at(
            node,
            uop,
            recv,
            class_id,
            compact_off,
            legacy_off,
            bci,
            value_equivalent,
            RAX,
        );
    }

    /// Variant of [`Self::emit_unbox_delta_and_field_access`] that reads from
    /// an arbitrary resident `base_reg` without overwriting it before reading.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn emit_unbox_delta_and_field_access_at(
        &mut self,
        node: &Node,
        uop: crate::ir::UnboxOp,
        recv: NodeId,
        class_id: u32,
        compact_off: i32,
        legacy_off: i32,
        bci: usize,
        value_equivalent: bool,
        base_reg: u8,
    ) {
        let compact_proven = self.unbox_compact_proven(recv, class_id);
        let speculate_compact = !compact_proven
            && self.proven_fields_on
            && uop.is_load()
            && !uop.is_ffm_element_read()
            && self
                .graph
                .proven_compact_withdrawn_pcs
                .as_ref()
                .is_some_and(|w| !w.contains(&bci))
            && self.field_site_may_trap(bci, true);
        if speculate_compact {
            self.emit_compact_receiver_trap_at(recv, bci, true, base_reg);
            if value_equivalent
                && !crate::osr_exit::guard_reason_is_exact(DeoptReason::SpeculationFailed)
            {
                self.classified_guard_exits += 1;
            }
        } else if !compact_proven {
            // TEST BYTE [base_reg + GC_FLAGS_BYTE_OFFSET], GC_FLAG_COMPACT
            if base_reg >= 8 {
                self.buf.emit_byte(0x41);
            }
            let rm = base_reg & 7;
            self.buf.emit(&[0xF6, 0x80 | rm]);
            if rm == 4 {
                self.buf.emit_byte(0x24);
            }
            self.buf
                .emit(&(cratonvm_types::GC_FLAGS_BYTE_OFFSET as i32).to_le_bytes());
            self.buf.emit(&[cratonvm_types::GC_FLAG_COMPACT]);
        }
        let compact_proven = compact_proven || speculate_compact;
        // RDX = delta, RCX = a copy of it, for the read-modify-write families
        // only. Loaded AFTER all deopting guards so neither deopt edge has a
        // live RCX to preserve (Windows `DEOPT_ARG0 == RCX`).
        let wide = uop.is_wide();
        let sign_ext_i2l = uop.is_load()
            && !wide
            && !uop.is_ffm_element_read()
            && node.ty == IrType::Int
            && !self.poison_int_high_on
            && self.cur_def.is_some_and(|id| self.has_i2l_consumer(id));
        if !uop.is_load() {
            match uop.delta_imm() {
                Some(imm) => {
                    if wide {
                        // MOV RDX, imm32 (sign-extended: +1 or -1).
                        self.buf.emit(&[0x48, 0xC7, 0xC2]);
                        self.buf.emit(&imm.to_le_bytes());
                    } else {
                        self.buf.emit(&[0xBA]); // MOV EDX, imm32
                        self.buf.emit(&imm.to_le_bytes());
                    }
                }
                None => {
                    self.gp_load_value(RDX, node.inputs[3]);
                }
            }
            if wide {
                self.buf.emit(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
            } else {
                self.buf.emit(&[0x89, 0xD1]); // MOV ECX, EDX
            }
        }

        if compact_proven {
            if uop.is_ffm_element_read() {
                self.emit_ffm_element_read_access(uop, compact_off, false, bci);
            } else {
                self.emit_unbox_mem_access(uop, base_reg, compact_off, sign_ext_i2l);
            }
            return;
        }

        let to_legacy = self.emit_jcc_rel32(0x84); // JZ -> legacy
        if uop.is_ffm_element_read() {
            self.emit_ffm_element_read_access(uop, compact_off, false, bci);
            let done = self.emit_jmp_rel32();
            self.patch_rel32_to_here(to_legacy);
            self.emit_ffm_element_read_access(uop, legacy_off, true, bci);
            self.patch_rel32_to_here(done);
        } else {
            self.emit_unbox_mem_access(uop, base_reg, compact_off, sign_ext_i2l);
            if self.deferred_unbox_legacy_tails.len() < 1024 {
                let done = self.buf.pos();
                self.deferred_unbox_legacy_tails
                    .push(DeferredUnboxLegacyTail {
                        patch: to_legacy,
                        done,
                        uop,
                        legacy_off,
                        base_reg,
                        sign_ext_i2l,
                    });
            } else {
                let done = self.emit_jmp_rel32();
                self.patch_rel32_to_here(to_legacy);
                self.emit_unbox_mem_access(uop, base_reg, legacy_off, sign_ext_i2l);
                self.patch_rel32_to_here(done);
            }
        }
    }

    /// Emit deferred legacy-layout field reads/adds for `Op::Unbox` after the
    /// hot body and jump back to each site's join (`tail.done`).
    pub(in crate::ir_lower) fn emit_deferred_unbox_legacy_tails(&mut self) {
        for tail in std::mem::take(&mut self.deferred_unbox_legacy_tails) {
            self.patch_rel32_to_here(tail.patch);
            self.emit_unbox_mem_access(tail.uop, tail.base_reg, tail.legacy_off, tail.sign_ext_i2l);
            self.buf.emit_byte(0xE9); // JMP rel32 -> done
            let p = self.buf.pos();
            self.buf.emit(&[0; 4]);
            let rel = tail.done as i32 - (p as i32 + 4);
            if !Self::patch_or_bail(&mut self.buf, p, rel) {
                return;
            }
        }
    }

    /// Lower `Op::Unbox(IntValue | LongValue)` with a direct `[base_reg + compact_off]`
    /// load when the receiver is exact-class, non-null, compact-proven, and live in
    /// a non-scratch GPR. Returns `true` when emitted cleanly (skipping `RAX` copy).
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn try_lower_proven_compact_unbox(
        &mut self,
        id: NodeId,
        node: &Node,
        uop: crate::ir::UnboxOp,
        class_id: u32,
        compact_off: i32,
        bci: usize,
        slot: i32,
    ) -> bool {
        let value_equivalent = matches!(
            uop,
            crate::ir::UnboxOp::IntValue | crate::ir::UnboxOp::LongValue
        );
        let recv = node.inputs[2];
        let class_proven = self.unbox_exact_class_proven(recv, class_id);
        let exact_if_non_null = self.unbox_exact_if_non_null(recv, class_id, class_proven);
        let non_null_proven = class_proven || self.receiver_already_non_null(recv);
        if !(value_equivalent
            && (class_proven || exact_if_non_null)
            && non_null_proven
            && self.unbox_compact_proven(recv, class_id)
            && !self.carry_names(recv))
        {
            return false;
        }
        let Some(base_reg) = self
            .resident_gpr(recv)
            .filter(|&r| !matches!(r, RAX | RCX | RDX | R10 | R11) && r != CALL_ARG_REGS[0])
        else {
            return false;
        };
        if crate::ir::ir_unbox_guard_cse_enabled() {
            self.note_fused_exact_class_guard_proven(recv, class_id);
        }
        if !self.unbox_layout_epoch_proven() && self.emit_layout_epoch_cmp() {
            self.emit_value_equivalent_deopt_unless(
                0x84, // JE continue
                bci,
                DeoptReason::ReceiverTypeChanged,
                true,
            );
            self.block_cse_mark_layout_epoch_checked();
        }
        self.note_exact_class_compact_proven(recv, class_id, self.cur_lower_block);
        let type_tag = if uop.is_wide() { b'J' } else { b'I' };
        if let Some(dst) = self.integer_result_gpr(node.ty, slot) {
            self.emit_compact_prim_field_load_to(type_tag, compact_off, dst, base_reg);
            self.publish_integer_result(dst, slot);
        } else {
            self.emit_compact_prim_field_load_to(type_tag, compact_off, RAX, base_reg);
            self.finish_unbox_result(id, uop, slot);
        }
        self.last_node_gc_free = true;
        true
    }
}
