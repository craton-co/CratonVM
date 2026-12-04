// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Op-cost fast-path helpers:
//! - Kept `Ref` GP residency across deferred allocation and reference-store tails.
//! - Preheader `layout_replace_guard` hoisting for `Op::New` loops.
//! - Single-use `Ref` residency admission for direct `Store`/`ArrayStore`/`Load` readers.
//! - Streamlined fall-through ZGC `aastore` barrier with deferred cold helper tail.

use super::*;

/// Deferred cold helper tail for an inline `ArrayStore(MemKind::Ref)` site.
pub(in crate::ir_lower) struct DeferredAastoreTail {
    pub(in crate::ir_lower) to_helper: Vec<usize>,
    pub(in crate::ir_lower) cross_g1: Vec<usize>,
    pub(in crate::ir_lower) g1_post:
        Option<(usize, Option<(crate::ir_g1_edge_filter::G1EdgeFilterGeom, bool)>)>,
    pub(in crate::ir_lower) array: NodeId,
    pub(in crate::ir_lower) index: NodeId,
    pub(in crate::ir_lower) value: NodeId,
    pub(in crate::ir_lower) done: usize,
    pub(in crate::ir_lower) exit_bci: usize,
    pub(in crate::ir_lower) node_pc: Option<usize>,
    pub(in crate::ir_lower) site_bci: usize,
    pub(in crate::ir_lower) map: Option<SafepointMapToken>,
    pub(in crate::ir_lower) slow_map_bytes: Vec<u8>,
    pub(in crate::ir_lower) pending_shadow: Vec<i16>,
    pub(in crate::ir_lower) ensure_frame_block: bool,
    pub(in crate::ir_lower) lazy_spills: Vec<(u8, i32)>,
    pub(in crate::ir_lower) cold_ref_reloads: Vec<(u8, i32)>,
    pub(in crate::ir_lower) restore_zgc_announce: Option<(u32, i32, i32)>,
    pub(in crate::ir_lower) restore_r11: Option<u64>,
    pub(in crate::ir_lower) restore_g1_young_r11: Option<crate::ir_g1_edge_filter::G1YoungPtrPlan>,
    pub(in crate::ir_lower) rdx_spill_off: Option<i32>,
    pub(in crate::ir_lower) restore_gen_cursor_r9: Option<i32>,
}

/// Deferred cold clean-card write tail for `emit_ir_whole_heap_card_mark_sib_deferred`.
pub(in crate::ir_lower) struct DeferredCardTail {
    pub(in crate::ir_lower) clean: usize,
    pub(in crate::ir_lower) done: Option<usize>,
    pub(in crate::ir_lower) view_addr: usize,
    pub(in crate::ir_lower) card_shift: u8,
    pub(in crate::ir_lower) card_reg: u8,
    pub(in crate::ir_lower) old_proven: bool,
    pub(in crate::ir_lower) summary: bool,
    pub(in crate::ir_lower) lo: usize,
    pub(in crate::ir_lower) idx_in_rax: bool,
    pub(in crate::ir_lower) idx_in_rcx: bool,
    pub(in crate::ir_lower) null_check_reg: u8,
    pub(in crate::ir_lower) preserve_r8: bool,
    pub(in crate::ir_lower) preserve_r9: bool,
    pub(in crate::ir_lower) restore_gen_tlab_r10: Option<(u32, i32)>,
    pub(in crate::ir_lower) restore_gen_cursor_r9: Option<i32>,
}

/// Admit single-use `Ref` loads/allocations into GP registers when their sole
/// user in the same block consumes them via `gp_load_value` after loading
/// another operand into `RAX` (eliminating stack spill+reload round-trips).
pub(in crate::ir_lower) fn opcost_single_use_ref_candidate(
    graph: &Graph,
    schedule: &Schedule,
    id: usize,
    uses: u32,
) -> bool {
    if !(1..=2).contains(&uses)
        || narrow_oops_enabled()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return false;
    }
    let Some(node) = graph.nodes.get(id) else {
        return false;
    };
    if node.ty != IrType::Ref
        || !matches!(
            node.op,
            Op::ArrayLoad(MemKind::Ref)
                | Op::Load(MemKind::Ref)
                | Op::New { .. }
                | Op::NewArray { .. }
                | Op::CheckCast { .. }
        )
    {
        return false;
    }
    let nid = id as NodeId;
    for blk in &schedule.blocks {
        let Some(pos) = blk.nodes.iter().position(|&n| n == nid) else {
            continue;
        };
        let mut seen_uses = 0u32;
        for &later in &blk.nodes[pos + 1..] {
            let Some(ln) = graph.nodes.get(later as usize) else {
                continue;
            };
            if ln.inputs.contains(&nid) {
                let consumer_ok = matches!(
                    ln.op,
                    Op::Store(MemKind::Ref)
                        | Op::ArrayStore(MemKind::Ref)
                        | Op::Load(_)
                        | Op::ArrayLoad(_)
                        | Op::Cmp(_)
                        | Op::ExactClassIs { .. }
                        | Op::CheckCast { .. }
                        | Op::Guard { .. }
                );
                if !consumer_ok {
                    return false;
                }
                seen_uses += 1;
                if seen_uses == uses {
                    return true;
                }
                if !matches!(
                    ln.op,
                    Op::ArrayLoad(_) | Op::Load(_) | Op::Guard { .. } | Op::CheckCast { .. }
                ) && !ln.op.is_pure()
                {
                    return false;
                }
                continue;
            }
            if !matches!(
                ln.op,
                Op::ArrayLoad(_) | Op::Load(_) | Op::Guard { .. }
            ) && !ln.op.is_pure()
            {
                return false;
            }
        }
        return false;
    }
    false
}

impl Lowerer<'_> {
    /// Capture live `Ref` GP register state (`kept_mask`, `lazy_spills`,
    /// `cold_ref_reloads`) for a node whose fast path executes no GC and whose
    /// cold path runs a helper call.
    pub(in crate::ir_lower) fn collect_kept_ref_state(
        &mut self,
        exclude_reg: Option<u8>,
    ) -> (u16, Vec<(u8, i32)>, Vec<(u8, i32)>) {
        let lazy_spills = self.lazy_ref_pairs_here();
        let (cold_ref_reloads, kept_mask) =
            self.cold_ref_reloads_here(exclude_reg, &lazy_spills);
        (kept_mask, lazy_spills, cold_ref_reloads)
    }

    /// Record kept `Ref` residency after a node that cannot take a GC on its
    /// fast path (`lazy_spills` / `cold_ref_reloads` live in its cold path).
    pub(in crate::ir_lower) fn note_kept_ref_residency(&mut self, kept_mask: u16) {
        if self.ref_residency_on {
            self.pending_getfield_kept_ref_regs = Some(kept_mask);
        }
    }

    /// Store `RAX` into `slot` and publish the new reference into its assigned
    /// GP register (if any) without wiping kept `Ref` GP residency.
    pub(in crate::ir_lower) fn finish_kept_alloc_result(
        &mut self,
        id: NodeId,
        slot: i32,
        direct_result: Option<u8>,
        kept_mask: u16,
    ) {
        self.finish_kept_alloc_result_direct(id, slot, direct_result, kept_mask, false);
    }

    pub(in crate::ir_lower) fn finish_kept_alloc_result_direct(
        &mut self,
        _id: NodeId,
        slot: i32,
        direct_result: Option<u8>,
        kept_mask: u16,
        dst_already_loaded: bool,
    ) {
        if let Some(dst) = direct_result {
            self.rcx_twin.take();
            if !dst_already_loaded && dst != RAX {
                self.emit_mov_reg_reg64(dst, RAX);
            }
            self.publish_integer_result(dst, slot);
        } else {
            self.store_rax(slot);
        }
        self.note_kept_ref_residency(kept_mask);
    }

    /// Capture kept `Ref` state and push a `DeferredGenAllocTail` for `Op::New`
    /// / `Op::NewArray`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn push_kept_gen_alloc_tail(
        &mut self,
        id: NodeId,
        slot: i32,
        map: Option<SafepointMapToken>,
        slow: Vec<usize>,
        slow_map_bytes: Vec<u8>,
        ensure_frame_block: bool,
        kind: DeferredGenAllocKind,
    ) {
        self.push_kept_gen_alloc_tail_direct(
            id,
            slot,
            map,
            slow,
            slow_map_bytes,
            ensure_frame_block,
            kind,
            false,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn push_kept_gen_alloc_tail_direct(
        &mut self,
        id: NodeId,
        slot: i32,
        map: Option<SafepointMapToken>,
        slow: Vec<usize>,
        slow_map_bytes: Vec<u8>,
        ensure_frame_block: bool,
        kind: DeferredGenAllocKind,
        dst_already_loaded: bool,
        restore_gen_tlab_r10: Option<(u32, i32)>,
    ) {
        let direct_result = self.reference_result_gpr(slot);
        let (kept_mask, lazy_spills, cold_ref_reloads) =
            self.collect_kept_ref_state(direct_result);
        let exit_bci = self.note_deferred_cross_call_exit();
        let restore_gen_cursor_r9 = (restore_gen_tlab_r10.is_some()
            && self.gen_tlab_r9_free()
            && direct_result != Some(R9)
            && direct_result != Some(R10))
        .then_some(self.tlab_cursor_off);
        let pending_shadow = if slow_map_bytes.is_empty() {
            Vec::new()
        } else {
            std::mem::take(&mut self.pending_shadow)
        };
        self.deferred_gen_alloc_tails.push(DeferredGenAllocTail {
            map,
            slow,
            slow_map_bytes,
            pending_shadow,
            ensure_frame_block,
            kind,
            resume: self.buf.pos(),
            exit_bci,
            node_pc: self.cur_node_pc,
            site_bci: self.cur_bci,
            lazy_spills,
            cold_ref_reloads,
            direct_dst: dst_already_loaded.then_some(direct_result).flatten(),
            restore_gen_tlab_r10,
            restore_gen_cursor_r9,
        });
        self.finish_kept_alloc_result_direct(
            id,
            slot,
            direct_result,
            kept_mask,
            dst_already_loaded,
        );
        if restore_gen_tlab_r10.is_some() && direct_result != Some(R10) {
            self.block_cse_mark_gen_tlab_valid_r9(true, restore_gen_cursor_r9.is_some());
        } else {
            self.block_cse_clear_gen_tlab();
        }
    }

    /// Emit `layout_replace_guard(class_id)` once in a loop preheader for
    /// call-free loops dominated by `block_idx` containing `Op::New { class_id }`.
    pub(in crate::ir_lower) fn emit_preheader_new_layout_guards(
        &mut self,
        block_idx: usize,
        pre_bci: usize,
    ) {
        let nb = self.schedule.blocks.len();
        let mut class_ids: Vec<u32> = Vec::new();
        for b in 0..nb {
            if b == block_idx
                || !self.schedule.dom.is_reachable(b)
                || !self.schedule.dom.dominates(block_idx, b)
            {
                continue;
            }
            let blk = &self.schedule.blocks[b];
            if blk.nodes.iter().any(|&nid| {
                self.graph
                    .nodes
                    .get(nid as usize)
                    .is_some_and(|n| matches!(n.op, Op::Call { .. }))
            }) || !blk.nodes.iter().any(|&nid| {
                self.graph
                    .nodes
                    .get(nid as usize)
                    .is_some_and(|n| matches!(n.op, Op::New { .. }))
            }) || !self.epoch_proof_reaches(block_idx, b)
            {
                continue;
            }
            for &nid in &blk.nodes {
                if let Some(node) = self.graph.nodes.get(nid as usize) {
                    if let Op::New {
                        class_id,
                        num_fields,
                    } = node.op
                    {
                        if cratonvm_types::compact_tlab_total_size(class_id, num_fields).is_some()
                            && !class_ids.contains(&class_id)
                        {
                            class_ids.push(class_id);
                        }
                    }
                }
            }
        }
        for class_id in class_ids {
            if self.new_layout_proof_holds(class_id, block_idx) {
                continue;
            }
            let (count_addr, expected) = cratonvm_types::layout_replace_guard(class_id);
            let here = self.buf.as_ptr() as usize + self.buf.pos();
            if let Ok(disp) = i32::try_from((count_addr as i128) - (here as i128 + 10)) {
                self.buf.emit(&[0x81, 0x3D]); // CMP DWORD [RIP + disp32], imm32
                self.buf.emit(&disp.to_le_bytes());
            } else {
                self.emit_mov_reg_imm64(R11, count_addr as u64);
                self.buf.emit(&[0x41, 0x81, 0x3B]); // CMP DWORD [R11], imm32
            }
            self.buf.emit(&expected.to_le_bytes());
            self.emit_deopt_unless(0x84, pre_bci, DeoptReason::ClassLoading);
            self.new_layout_proven.push((class_id, block_idx));
        }
    }

    pub(in crate::ir_lower) fn new_layout_proof_holds(
        &self,
        class_id: u32,
        block: usize,
    ) -> bool {
        if !self.graph.catch_arm_sites.is_empty() && !self.proven_catch_arms_on {
            return false;
        }
        let dom = &self.schedule.dom;
        if !dom.is_reachable(block) {
            return false;
        }
        self.new_layout_proven.iter().any(|&(cid, b)| {
            cid == class_id
                && dom.is_reachable(b)
                && dom.dominates(b, block)
                && self.epoch_proof_reaches(b, block)
        })
    }

    /// Resolve the synthetic safepoint state of an unrolled ZGC poll fallback,
    /// reading live non-exclusive GP registers before falling back to frame homes.
    pub(in crate::ir_lower) fn resolve_zgc_unrolled_frame_state(
        &self,
        synth: &SafepointSnapshot,
    ) -> FrameState {
        let locals = synth
            .locals
            .iter()
            .map(|&n| {
                if let Some(node) = self.graph.nodes.get(n as usize) {
                    let primitive = matches!(node.ty, IrType::Int | IrType::Long);
                    if self.deopt_regs_base > 0 && primitive && !matches!(node.op, Op::Const(_)) {
                        if let Some(r) = self
                            .resident_gpr(n)
                            .filter(|&r| self.deopt_image_holds_gpr(r))
                        {
                            return if node.ty == IrType::Long {
                                FrameValue::RegisterLong(r)
                            } else {
                                FrameValue::Register(r)
                            };
                        }
                    }
                }
                self.frame_value_for(n)
            })
            .collect();
        FrameState {
            class_id: 0,
            method_key: String::new(),
            bci: synth.bci as u32,
            locals,
            stack: Vec::new(),
            monitors: Vec::new(),
            caller: None,
        }
    }

    /// True if `nid` cannot run GC on its fast path (and reloads any kept
    /// `Ref` GP registers on its slow/helper path).
    pub(in crate::ir_lower) fn node_preserves_kept_ref_residency(&self, nid: NodeId) -> bool {
        if self.ref_node_never_runs_gc(nid) {
            return true;
        }
        let Some(node) = self.graph.nodes.get(nid as usize) else {
            return false;
        };
        match node.op {
            Op::ArrayLoad(MemKind::Ref) => {
                crate::x64::zgc_colored_flip_bad_mask_cell().is_some()
                    && self.call_throw_plans.is_empty()
                    && self.graph.catch_arm_sites.is_empty()
                    && !self.tail_sink.cur
            }
            Op::InstanceOf { .. } | Op::CheckCast { .. } | Op::Call { .. } | Op::Load(_) => true,
            Op::Store(MemKind::Ref) => {
                let pc_has_row = node.bytecode_pc.is_some_and(|pc| {
                    if self.graph.synthetic_field_access_pcs.contains(&pc) {
                        self.synthetic_store_row.is_some()
                    } else {
                        self.compact_fields.contains_key(&(pc, true))
                    }
                });
                self.mir_mode == MirMode::Off
                    && !self.tail_sink.cur
                    && self.dead_ref_clear_site.is_none()
                    && !crate::x64::ir_ref_store_trace_enabled()
                    && !node.is_volatile_access()
                    && crate::x64::ir_gated_ref_store_enabled()
                    && crate::x64::inline_putfield_enabled()
                    && cratonvm_types::compact_ref_fields_enabled()
                    && !crate::x64::narrow_oops_block_inline_fields()
                    && (self.ref_store_gates.is_some() || self.g1_ref_store_available())
                    && pc_has_row
            }
            Op::ArrayStore(MemKind::Ref) => {
                !node.is_volatile_access()
                    && !self.tail_sink.cur
                    && self.dead_ref_clear_site.is_none()
                    && self.call_throw_plans.is_empty()
                    && node
                        .inputs
                        .get(2)
                        .zip(node.inputs.get(4))
                        .is_some_and(|(&arr, &val)| aastore_covariance_known_safe(self.graph, arr, val))
                    && (self.gated_ir_aastore_gates().is_some() || self.ir_g1_aastore_plan().is_some())
            }
            Op::New {
                class_id,
                num_fields,
            } => {
                if !self.reloc_emit_on
                    || !Self::ir_gc_point_maps_enabled()
                    || self.tail_sink.cur
                    || node.is_volatile_access()
                    || !ir_inline_tlab_enabled()
                    || (self.peek_tlab_thread_tls_disp() == 0 && self.shadow_thread_slot_off <= 0)
                    || self.tlab_cursor_off == self.tlab_end_off
                    || self.new_object == 0
                    || (self.alloc_site_armed(nid)
                        && (self.frame_block.is_empty() || !self.frame_block_shared))
                {
                    return false;
                }
                let lambda_proxy = self.graph.lambda_proxy_alloc_classes.contains(&class_id);
                if !(lambda_proxy || self.new_class_proven_initialized(class_id, node.bytecode_pc)) {
                    return false;
                }
                let post_init_noop = lambda_proxy
                    || self.tlab_announce_classes.contains(&class_id)
                    || (node
                        .bytecode_pc
                        .is_some_and(|pc| self.pc_is_in_a_spliced_body(pc))
                        && spliced_new_post_init_is_noop(class_id, num_fields));
                if !post_init_noop {
                    return false;
                }
                let total = cratonvm_types::compact_tlab_total_size(class_id, num_fields)
                    .or_else(|| {
                        num_fields
                            .checked_mul(cratonvm_types::SLOT_SIZE)
                            .and_then(|b| b.checked_add(cratonvm_types::HEADER_SIZE))
                    });
                let Some(t) = total else {
                    return false;
                };
                if t % 8 != 0 || i32::try_from(t).is_err() {
                    return false;
                }
                if cratonvm_types::jit_tlab_registration_required() {
                    self.zgc_alloc_tail_admitted()
                        && self.zgc_note_tlab_object != 0
                        && self.zgc_inline_arm_fast_join_admitted(self.zgc_note_tlab_object)
                } else {
                    self.gen_alloc_tail_admitted()
                }
            }
            Op::NewArray {
                element_type, ..
            } => {
                let target = if element_type != 0 {
                    self.newarray
                } else {
                    self.anewarray_object
                };
                if !self.reloc_emit_on
                    || !Self::ir_gc_point_maps_enabled()
                    || self.tail_sink.cur
                    || node.is_volatile_access()
                    || !ir_inline_tlab_enabled()
                    || (self.peek_tlab_thread_tls_disp() == 0 && self.shadow_thread_slot_off <= 0)
                    || self.tlab_cursor_off == self.tlab_end_off
                    || target == 0
                    || cratonvm_types::array_element_type_from_tag(element_type).is_none()
                    || (self.alloc_site_armed(nid)
                        && (self.frame_block.is_empty() || !self.frame_block_shared))
                {
                    return false;
                }
                let zgc = cratonvm_types::jit_tlab_registration_required();
                if zgc {
                    self.zgc_alloc_tail_admitted()
                        && self.zgc_note_tlab_object != 0
                        && crate::x64::zgc_inline_array_announce_enabled()
                        && self.zgc_inline_arm_fast_join_admitted(self.zgc_note_tlab_object)
                        && (element_type != 0 || crate::x64::inline_tlab_anewarray_enabled())
                } else {
                    super::ir_newarray_map_sink_enabled()
                        && self.gen_alloc_tail_admitted()
                        && (element_type != 0
                            || (crate::runtime_lowering::ir_inline_anewarray_any_gc_enabled()
                                && crate::x64::inline_tlab_anewarray_enabled()))
                }
            }
            _ => false,
        }
    }

    /// True when ZGC `ArrayStore(Ref)` can take the streamlined fall-through
    /// barrier with a deferred cold `jit_aastore` tail.
    pub(in crate::ir_lower) fn can_defer_zgc_aastore_fast(
        &self,
        array: NodeId,
        index: NodeId,
        value: NodeId,
    ) -> bool {
        self.zgc_fused_gate.is_some()
            && self.ref_store_post_skip_mask.is_none()
            && self.ir_inline_card_view().is_none()
            && self.ir_colored_aastore().is_none()
            && self.can_defer_any_aastore_fast(array, index, value)
    }

    pub(in crate::ir_lower) fn can_defer_any_aastore_fast(
        &self,
        array: NodeId,
        index: NodeId,
        value: NodeId,
    ) -> bool {
        self.aastore != 0
            && self.deferred_aastore_tails.len() < 1024
            && !self.tail_sink.cur
            && self.call_throw_plans.is_empty()
            && self.dead_ref_clear_site.is_none()
            && self.mir_mode == MirMode::Off
            && !crate::x64::ir_ref_store_trace_enabled()
            && !self.bci_is_protected(self.resume_bci(self.cur_bci))
            && self.cur_call_throw.is_none()
            && self.cur_catch_arm.is_none()
            && self.opcost_arg_deferrable(array)
            && self.opcost_arg_deferrable(index)
            && self.opcost_arg_deferrable(value)
    }

    pub(in crate::ir_lower) fn opcost_arg_deferrable(&self, id: NodeId) -> bool {
        if matches!(
            self.graph.nodes.get(id as usize).map(|n| &n.op),
            Some(Op::Const(_))
        ) || !self.home_dropped.get(id as usize).copied().unwrap_or(false)
            || self.pending_rdx_unspilled.is_some_and(|(nid, _)| nid == id)
            || self
                .assigned_gpr(id)
                .is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r))
        {
            return true;
        }
        if let Some((x, _mask)) = self.fused_index_and.get(id as usize).copied().flatten() {
            return self.opcost_arg_deferrable(x);
        }
        if let Some((a, b)) = self.fused_index_reg_and.get(id as usize).copied().flatten() {
            return self.opcost_arg_deferrable(a) && self.opcost_arg_deferrable(b);
        }
        if let Some((base, _imm)) = self.opcost_add_const_parts(id) {
            return !self.carry_names(id) && self.opcost_arg_deferrable(base);
        }
        false
    }

    pub(in crate::ir_lower) fn opcost_add_const_parts(&self, id: NodeId) -> Option<(NodeId, i32)> {
        let node = self.graph.nodes.get(id as usize)?;
        if node.op != Op::Add || node.ty != IrType::Int || node.inputs.len() != 2 {
            return None;
        }
        match (
            self.alu_imm32(node.inputs[1]),
            self.alu_imm32(node.inputs[0]),
        ) {
            (Some(imm), _) => Some((node.inputs[0], imm)),
            (None, Some(imm)) => Some((node.inputs[1], imm)),
            (None, None) => None,
        }
    }

    pub(in crate::ir_lower) fn emit_add_reg32_imm(&mut self, reg: u8, imm: i32) {
        if imm == 0 {
            return;
        }
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        if let Ok(imm8) = i8::try_from(imm) {
            self.buf.emit(&[0x83, 0xC0 | (reg & 7), imm8 as u8]);
        } else {
            self.buf.emit(&[0x81, 0xC0 | (reg & 7)]);
            self.buf.emit(&imm.to_le_bytes());
        }
    }

    pub(in crate::ir_lower) fn emit_and_reg32_imm(&mut self, reg: u8, mask: u32) {
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        if let Ok(imm8) = i8::try_from(mask as i32) {
            self.buf.emit(&[0x83, 0xE0 | (reg & 7), imm8 as u8]);
        } else {
            self.buf.emit(&[0x81, 0xE0 | (reg & 7)]);
            self.buf.emit(&mask.to_le_bytes());
        }
    }

    fn emit_alu32_rr(&mut self, opcode: u8, dst: u8, src: u8) {
        let rex = (if src >= 8 { 0x04 } else { 0 }) | (if dst >= 8 { 0x01 } else { 0 });
        if rex != 0 {
            self.buf.emit_byte(0x40 | rex);
        }
        self.buf
            .emit(&[opcode, 0xC0 | ((src & 7) << 3) | (dst & 7)]);
    }

    fn emit_alu32_rm_rbp(&mut self, opcode: u8, dst: u8, off: i32) {
        if dst >= 8 {
            self.buf.emit_byte(0x44);
        }
        self.buf.emit_byte(opcode);
        self.emit_rbp_modrm_disp(dst, off);
    }

    fn emit_shr_reg32_imm(&mut self, reg: u8, shift: u8) {
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        self.buf.emit(&[0xC1, 0xE8 | (reg & 7), shift]);
    }

    pub(in crate::ir_lower) fn emit_spread_and_index(
        &mut self,
        dst: u8,
        h: NodeId,
        shift: u8,
        mask_node: NodeId,
        dst_is_rcx: bool,
    ) {
        let pick_gpr = |this: &Self, nid: NodeId| {
            if dst_is_rcx {
                this.resident_gpr(nid).filter(|&r| r != dst)
            } else {
                this.assigned_gpr(nid)
                    .filter(|r| IR_LOWER_LS_GPRS.contains(r) && *r != dst)
            }
        };
        if let Some(Op::Const(v)) = self.graph.nodes.get(h as usize).map(|n| &n.op) {
            let spread = (*v as u32) ^ ((*v as u32) >> shift);
            self.emit_mov_reg_imm_smart(dst, i64::from(spread as i32));
        } else if let Some(hr) = pick_gpr(self, h) {
            if dst_is_rcx {
                self.gp_reg_reads += 1;
            }
            self.emit_alu32_rr(0x89, dst, hr);
            self.emit_shr_reg32_imm(dst, shift);
            self.emit_alu32_rr(0x31, dst, hr);
        } else {
            let off = self.slot_of(h);
            self.emit_alu32_rm_rbp(0x8B, dst, off);
            self.emit_shr_reg32_imm(dst, shift);
            self.emit_alu32_rm_rbp(0x33, dst, off);
        }
        if let Some(Op::Const(v)) = self.graph.nodes.get(mask_node as usize).map(|n| &n.op) {
            self.emit_and_reg32_imm(dst, *v as u32);
        } else if let Some(mr) = pick_gpr(self, mask_node) {
            if dst_is_rcx {
                self.gp_reg_reads += 1;
            }
            self.emit_alu32_rr(0x21, dst, mr);
        } else {
            let off = self.slot_of(mask_node);
            self.emit_alu32_rm_rbp(0x23, dst, off);
        }
    }

    /// Emit `RCX` index load for a `fused_index_and` entry `(x, mask)`,
    /// folding `Add(base, imm)` directly via `LEA ECX, [base_gpr + imm]`,
    /// or `(h ^ (h >>> s)) & mask` directly in `ECX`.
    pub(in crate::ir_lower) fn emit_fused_index_rcx(&mut self, x: NodeId, mask: u32) {
        if self.graph.nodes.get(x as usize).is_some_and(|xn| xn.op == Op::Xor) {
            if let Some((h, s)) = self.fused_index_add.get(x as usize).copied().flatten() {
                self.emit_spread_and_index(RCX, h, s as u8, mask as NodeId, true);
                self.note_rcx_written();
                self.rcx_fused_mask = None;
                self.index_zx_at = Some(self.buf.pos());
                return;
            }
        }
        let x_carried = self.carry_names(x)
            || matches!(self.tail_carry, Some((prod, ..)) if prod == x)
            || matches!(self.live_carry, Some((prod, ..)) if prod == x)
            || matches!(self.deferred_rcx, Some((prod, ..)) if prod == x);
        if !x_carried {
            if let Some((base, disp)) = self.opcost_add_const_parts(x) {
                if !self.carry_names(base) {
                    if let Some(base_gpr) = self.resident_gpr(base) {
                        if let Some((p_base, p_disp, p_mask)) = self.rcx_fused_mask {
                            if p_base == base && p_disp == disp && (mask & !p_mask) == 0 {
                                if mask != p_mask {
                                    self.emit_and_reg32_imm(RCX, mask);
                                    self.note_rcx_written();
                                }
                                self.rcx_fused_mask = Some((base, disp, mask));
                                self.index_zx_at = Some(self.buf.pos());
                                return;
                            }
                        }
                        let (bytes, len) = super::lea_reg_base_disp_bytes(RCX, base_gpr, disp, false);
                        self.buf.emit(&bytes[..len]);
                        self.gp_reg_reads += 1;
                        self.emit_and_reg32_imm(RCX, mask);
                        self.note_rcx_written();
                        self.rcx_fused_mask = Some((base, disp, mask));
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                    if self.test_and_remat.get(x as usize).copied().unwrap_or(false)
                        || self.home_dropped.get(x as usize).copied().unwrap_or(false)
                    {
                        self.gp_load_index_rcx(base);
                        self.emit_add_reg32_imm(RCX, disp);
                        self.emit_and_reg32_imm(RCX, mask);
                        self.note_rcx_written();
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                }
            } else if !self.carry_names(x) {
                if let Some((p_base, 0, p_mask)) = self.rcx_fused_mask {
                    if p_base == x && (mask & !p_mask) == 0 {
                        if mask != p_mask {
                            self.emit_and_reg32_imm(RCX, mask);
                            self.note_rcx_written();
                        }
                        self.rcx_fused_mask = Some((x, 0, mask));
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                }
            }
        }
        self.gp_load_index_rcx(x);
        self.emit_and_reg32_imm(RCX, mask);
        self.note_rcx_written();
        if !x_carried && !self.carry_names(x) {
            self.rcx_fused_mask = Some((x, 0, mask));
        }
        self.index_zx_at = Some(self.buf.pos());
    }

    pub(in crate::ir_lower) fn load_remat_int_or_fused_index(&mut self, reg: u8, id: NodeId) {
        if let Some((x, mask)) = self.fused_index_and.get(id as usize).copied().flatten() {
            if self.graph.nodes.get(x as usize).is_some_and(|xn| xn.op == Op::Xor) {
                if let Some((h, s)) = self.fused_index_add.get(x as usize).copied().flatten() {
                    self.emit_spread_and_index(reg, h, s as u8, mask as NodeId, false);
                    return;
                }
            }
            self.load_remat_int_or_fused_index(reg, x);
            self.emit_and_reg32_imm(reg, mask);
            return;
        }
        if let Some((a, b)) = self.fused_index_reg_and.get(id as usize).copied().flatten() {
            if let (Some(ra), Some(rb)) = (self.resident_gpr(a), self.resident_gpr(b)) {
                self.emit_reg_and32_to(reg, ra, rb);
                return;
            }
        }
        let add_unstored = self.test_and_remat.get(id as usize).copied().unwrap_or(false)
            || self.home_dropped.get(id as usize).copied().unwrap_or(false);
        if add_unstored
            && !self
                .assigned_gpr(id)
                .is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r))
        {
            if let Some((base, disp)) = self.opcost_add_const_parts(id) {
                self.load_remat_int_or_fused_index(reg, base);
                self.emit_add_reg32_imm(reg, disp);
                return;
            }
        }
        self.load_deferred_aastore_arg(reg, id);
    }

    /// Lower `ArrayStore(MemKind::Ref)` inline ZGC/G1/Serial barrier with
    /// kept `Ref` residency when covariance is already discharged.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn lower_ref_aastore_fast(
        &mut self,
        id: NodeId,
        array: NodeId,
        index: NodeId,
        value: NodeId,
        inline_gates: Option<(usize, usize, usize)>,
        g1_inline: Option<crate::x64::G1AastorePlan>,
        map: Option<SafepointMapToken>,
        map_on_helper_path: bool,
        covariance_discharged: bool,
        preserve_kept_refs: bool,
        already_loaded: bool,
    ) {
        let fresh_receiver = self.zgc_fresh_stores.contains(&id);
        if let Some(gates) = inline_gates {
            if map_on_helper_path
                && map.is_none()
                && covariance_discharged
                && preserve_kept_refs
            {
                if self.can_defer_zgc_aastore_fast(array, index, value) {
                    self.emit_zgc_aastore_deferred(gates, array, index, value, fresh_receiver);
                    return;
                }
                if self.zgc_fused_gate.is_none()
                    && self.ir_colored_aastore().is_none()
                    && self.can_defer_any_aastore_fast(array, index, value)
                {
                    let saved_gen_tlab = self.block_cse_snapshot_gen_tlab();
                    let cards_before = self.deferred_card_tails.len();
                    let tails_before = self.deferred_aastore_tails.len();
                    let pos_before = self.buf.as_ptr() as usize + self.buf.pos();
                    let mut to_helper: Vec<usize> = Vec::new();
                    let _ = self.emit_gated_ir_aastore_with(
                        gates,
                        array,
                        index,
                        value,
                        fresh_receiver,
                        already_loaded,
                        Some(&mut to_helper),
                    );
                    let pos_after = self.buf.as_ptr() as usize + self.buf.pos();
                    let gen_fresh_no_pre = fresh_receiver
                        && self.zgc_fused_gate.is_none()
                        && self.ref_store_post_skip_mask.is_some();
                    let value_is_null = matches!(
                        self.graph.nodes.get(value as usize).map(|n| &n.op),
                        Some(Op::Const(0))
                    );
                    let satb_preserved_r10 = gen_fresh_no_pre
                        || (super::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(
                            pos_before, gates.0,
                        )
                        .is_some()
                            && super::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(
                                pos_after, gates.0,
                            )
                            .is_some());
                    let post_preserved_r10 = gen_fresh_no_pre
                        || value_is_null
                        || self.deferred_card_tails.len() == cards_before + 1;
                    let can_reload =
                        self.peek_tlab_thread_tls_disp() != 0 || self.shadow_thread_slot_off > 0;
                    let needs_cold_reload =
                        !to_helper.is_empty() || self.deferred_card_tails.len() > cards_before;
                    let preserve_gen = saved_gen_tlab.0
                        && satb_preserved_r10
                        && post_preserved_r10
                        && (!needs_cold_reload || can_reload);
                    let (reload_r10, reload_r9) = if preserve_gen {
                        self.arm_gen_tlab_reloads_on_card_tails(cards_before, saved_gen_tlab)
                    } else {
                        (None, None)
                    };
                    self.bind_deferred_card_tails_to_here();
                    let done = self.buf.pos();
                    self.push_deferred_aastore_tail(
                        to_helper,
                        Vec::new(),
                        None,
                        array,
                        index,
                        value,
                        done,
                    );
                    if preserve_gen && self.deferred_aastore_tails.len() > tails_before {
                        if let Some(tail) = self.deferred_aastore_tails.last_mut() {
                            tail.restore_zgc_announce = reload_r10.map(|(d, s)| (d, s, -1));
                            tail.restore_gen_cursor_r9 = reload_r9;
                        }
                    }
                    self.block_cse_finish_gen_tlab_after_store(
                        saved_gen_tlab,
                        preserve_gen,
                        preserve_gen,
                    );
                    return;
                }
            }
        } else if let Some(plan) = g1_inline {
            if map_on_helper_path
                && map.is_none()
                && covariance_discharged
                && preserve_kept_refs
                && self.can_defer_any_aastore_fast(array, index, value)
            {
                self.emit_g1_aastore_deferred(plan, array, index, value);
                return;
            }
        }
        let inline_done: Vec<usize> = match (inline_gates, g1_inline) {
            (Some(gates), _) => self.emit_gated_ir_aastore(
                gates,
                array,
                index,
                value,
                fresh_receiver,
                already_loaded,
            ),
            (None, Some(plan)) => {
                self.emit_g1_ir_aastore(plan, array, index, value, already_loaded)
            }
            (None, None) => Vec::new(),
        };
        self.emit_ref_array_store_helper_fallback_kept(
            id,
            array,
            index,
            value,
            inline_done,
            map,
            map_on_helper_path,
            preserve_kept_refs,
        );
    }

    /// Streamlined ZGC `ArrayStore(Ref)` barrier:
    /// - Under Gen-ZGC (`post != 0`, `pre == 0`) with young holder (`age < floor`),
    ///   executes zero taken jumps and falls straight through past the store.
    /// - Outlines `jit_aastore` to `DeferredAastoreTail` with `cold_ref_reloads`.
    pub(in crate::ir_lower) fn emit_zgc_aastore_deferred(
        &mut self,
        gates: (usize, usize, usize),
        array: NodeId,
        index: NodeId,
        value: NodeId,
        fresh_receiver: bool,
    ) {
        let (pre, post, floor) = gates;
        let arr_reg = self.resident_gpr(array).unwrap_or(RAX);
        if arr_reg == RAX {
            self.gp_load_value(RAX, array);
        }
        let val_reg = self.resident_gpr(value).filter(|&r| r != RAX).unwrap_or(RDX);
        if val_reg == RDX {
            if self.pending_putfield_rdx.take() != Some(value) {
                self.gp_load_value(RDX, value);
            }
        } else {
            let _ = self.pending_putfield_rdx.take();
        }
        let mut to_helper: Vec<usize> = Vec::new();
        let mut inline_store: Vec<usize> = Vec::new();
        if !fresh_receiver {
            let value_is_null = matches!(
                self.graph.nodes.get(value as usize).map(|n| &n.op),
                Some(Op::Const(0))
            );
            let value_nonnull = self.opcost_value_known_nonnull(value);
            if !value_is_null {
                if let Some(word) = self.zgc_fused_gate {
                    inline_store.push(self.emit_zgc_fused_ref_store_gate(word));
                }
            }
            // SATB pre-gate: jump to deferred helper only when marking is active.
            to_helper.push(self.emit_ir_satb_pre_gate(pre, false));
            if !value_is_null {
                // Only check `post == 0` separately if no fused gate was emitted;
                // otherwise `zgc_fused_gate != 0` with `pre == 0` implies `post != 0`.
                if self.zgc_fused_gate.is_none() {
                    self.emit_ir_gate_byte_zero_cmp(post);
                    inline_store.push(self.emit_jcc_rel32(0x84)); // JE -> store
                }
                if !value_nonnull {
                    let rex = 0x48u8 | (u8::from(val_reg >= 8) * 5);
                    let rr = val_reg & 7;
                    self.buf.emit(&[rex, 0x85, 0xC0 | (rr << 3) | rr]); // TEST val_reg, val_reg
                    inline_store.push(self.emit_jcc_rel32(0x84)); // JZ -> store
                }
                if arr_reg >= 8 {
                    self.buf.emit_byte(0x41);
                }
                if (arr_reg & 7) == 4 {
                    self.buf.emit(&[0x0F, 0xB6, 0x8C, 0x24]); // MOVZX ECX, byte [arr_reg + disp32]
                } else {
                    self.buf.emit(&[0x0F, 0xB6, 0x88 | (arr_reg & 7)]);
                }
                self.buf
                    .emit(&(cratonvm_types::GC_FLAGS_BYTE_OFFSET as i32).to_le_bytes());
                self.note_rcx_written();
                self.emit_ir_cmp_cl_mem_byte(floor);
                to_helper.push(self.emit_jcc_rel32(0x83)); // JAE -> helper (old holder)
            }
        }
        for patch in inline_store {
            self.patch_rel32_to_here(patch);
        }
        self.emit_ref_aastore_index_rcx(index);
        self.emit_gpr_array_elem_store_at(
            MemKind::Long,
            arr_reg,
            RCX,
            ArrayStoreSource::Reg(val_reg),
        );
        let done = self.buf.pos();
        self.push_deferred_aastore_tail(to_helper, Vec::new(), None, array, index, value, done);
    }

    /// Streamlined G1 `ArrayStore(Ref)` barrier:
    /// - 2-insn SATB pre-check (`to_helper`),
    /// - store once inline (`array[index] = value`),
    /// - post-barrier screen: null skip (unless known non-null), region-aligned
    ///   XOR same-region skip, inline young-holder `region_type` skip,
    /// - deferred cold edge-filter + `jit_g1_post_write_barrier` and `jit_aastore` tails.
    fn has_later_same_array_store_for_r11(&self, cur_base_canon: NodeId) -> bool {
        let Some(cur) = self.cur_def else {
            return false;
        };
        let Some(blk) = self.schedule.blocks.get(self.cur_lower_block) else {
            return false;
        };
        let Some(pos) = blk.nodes.iter().position(|&nid| nid == cur) else {
            return false;
        };
        for &nid in &blk.nodes[pos + 1..] {
            if self.assigned_gpr(nid) == Some(R11) {
                return false;
            }
            let Some(gn) = self.graph.nodes.get(nid as usize) else {
                return false;
            };
            if matches!(gn.op, Op::ArrayStore(MemKind::Ref)) {
                return !gn.is_volatile_access()
                    && gn
                        .inputs
                        .get(2)
                        .is_some_and(|&b| self.field_proof_canon(b) == cur_base_canon);
            }
            if matches!(gn.op, Op::Store(MemKind::Ref)) {
                return false;
            }
            let inline_ref_load = matches!(gn.op, Op::ArrayLoad(MemKind::Ref))
                && !gn.is_volatile_access()
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !narrow_oops_enabled()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields();
            let preserves = !gn.is_volatile_access()
                && (inline_ref_load
                    || (op_cannot_deopt(&gn.op)
                        && super::block_cse::block_cse_op_preserves_r11(&gn.op)));
            if !preserves {
                return false;
            }
        }
        false
    }

    pub(in crate::ir_lower) fn emit_reload_tlab_thread_r10(
        &mut self,
        tls_disp: u32,
        thread_slot_off: i32,
    ) {
        if tls_disp != 0 {
            self.buf
                .emit_byte(crate::x64::inline_rbp_tls_segment_prefix());
            self.buf.emit(&[0x4C, 0x8B, 0x14, 0x25]); // MOV R10, <seg>:[disp32]
            self.buf.emit(&tls_disp.to_le_bytes());
        } else {
            self.buf.emit(&[0x4C, 0x8B, 0x95]); // MOV R10, [RBP + disp32]
            self.buf.emit(&(-thread_slot_off).to_le_bytes());
        }
    }

    pub(in crate::ir_lower) fn emit_reload_gen_cursor_r9(&mut self, cursor_off: i32) {
        // TEST R10, R10; JE +7; MOV R9, [R10 + disp32]
        self.buf.emit(&[0x4D, 0x85, 0xD2, 0x74, 0x07, 0x4D, 0x8B, 0x8A]);
        self.buf.emit(&cursor_off.to_le_bytes());
    }

    pub(in crate::ir_lower) fn emit_g1_aastore_deferred(
        &mut self,
        plan: crate::x64::G1AastorePlan,
        array: NodeId,
        index: NodeId,
        value: NodeId,
    ) {
        self.note_rcx_written();
        if self.pending_putfield_rdx.take() == Some(value) {
            self.gp_load_value(RAX, array);
        } else if array != value && self.assigned_gpr(array) != Some(RDX) {
            self.gp_load_value(RDX, value);
            self.gp_load_value(RAX, array);
        } else {
            self.gp_load_value(RAX, array);
            self.gp_load_value(RDX, value);
        }
        let mut to_helper: Vec<usize> = Vec::new();
        let satb_rip_ok = super::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(
            self.buf.as_ptr() as usize + self.buf.pos(),
            plan.pre,
        )
        .is_some();
        self.emit_ir_satb_pre_cmp(plan.pre, true);
        to_helper.push(self.emit_jcc_rel32(0x85)); // JNE -> helper
        self.emit_ref_aastore_index_rcx(index);
        self.emit_gpr_array_elem_store(MemKind::Long, ArrayStoreSource::Reg(RDX));
        let value_is_null = matches!(
            self.graph.nodes.get(value as usize).map(|n| &n.op),
            Some(Op::Const(0))
        );
        let base_canon = self.field_proof_canon(array);
        let reused_r11 = self.block_cse_g1_young_r11_matches(base_canon);
        let mut yp_used: Option<crate::ir_g1_edge_filter::G1YoungPtrPlan> = None;
        let mut cross_g1: Vec<usize> = Vec::new();
        let mut post_preserves_r10 = value_is_null;
        let g1_geom = if value_is_null {
            None
        } else {
            let geom = crate::ir_g1_edge_filter::g1_edge_filter_geom(&self.direct_helpers);
            let skip_null = self.opcost_value_known_nonnull(value);
            if let Some(ref g) = geom {
                let yp = crate::ir_g1_edge_filter::g1_young_ptr_plan(g);
                let hoist = reused_r11.is_none()
                    && yp.is_some()
                    && self.has_later_same_array_store_for_r11(base_canon);
                let screen = if let (Some(yp), true) = (yp, reused_r11.is_some() || hoist) {
                    yp_used = Some(yp);
                    post_preserves_r10 = true;
                    crate::ir_g1_edge_filter::g1_post_screen_bytes_young_cached(
                        g,
                        yp,
                        skip_null,
                        hoist,
                    )
                } else {
                    post_preserves_r10 = (g.arena_base & ((1usize << g.region_shift) - 1)) == 0;
                    crate::ir_g1_edge_filter::g1_post_screen_bytes(g, skip_null)
                };
                let at = self.buf.pos();
                self.buf.emit(&screen.bytes);
                for d in screen.done {
                    self.patch_rel32_to_here(at + d);
                }
                cross_g1.extend(screen.cross.into_iter().map(|c| at + c));
            } else {
                let mut plain_done: Vec<usize> = Vec::new();
                if !skip_null {
                    self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
                    plain_done.push(self.emit_jcc_rel32(0x84));
                }
                self.emit_mov_reg_imm64(R11, plan.table as u64);
                self.buf.emit(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
                self.buf.emit(&[0x4D, 0x2B, 0x93]); // SUB R10, [R11 + base]
                self.buf.emit(&G1B_ARENA_BASE.to_le_bytes());
                self.buf.emit(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
                self.buf.emit(&[0x49, 0x2B, 0x8B]); // SUB RCX, [R11 + base]
                self.buf.emit(&G1B_ARENA_BASE.to_le_bytes());
                self.buf.emit(&[0x4C, 0x31, 0xD1]); // XOR RCX, R10
                self.buf.emit(&[0x49, 0x23, 0x8B]); // AND RCX, [R11 + mask]
                self.buf.emit(&G1B_REGION_MASK.to_le_bytes());
                if let Some((bytes, skips)) = crate::x64::g1_young_holder_skip_bytes(R10, None, R11) {
                    plain_done.push(self.emit_jcc_rel32(0x84)); // JZ same-region
                    let at = self.buf.pos();
                    self.buf.emit(&bytes);
                    cross_g1.push(self.emit_jmp_rel32());
                    for s in skips {
                        self.patch_rel32_to_here(at + s);
                    }
                } else {
                    cross_g1.push(self.emit_jcc_rel32(0x85)); // JNZ cross-region
                }
                for d in plain_done {
                    self.patch_rel32_to_here(d);
                }
            }
            geom
        };
        let holder_old_proven = yp_used.is_some()
            || g1_geom
                .as_ref()
                .is_some_and(|g| crate::ir_g1_edge_filter::g1_owned_young(g).is_some());
        let done = self.buf.pos();
        let has_tail = !to_helper.is_empty() || !cross_g1.is_empty();
        self.push_deferred_aastore_tail(
            to_helper,
            cross_g1,
            Some((plan.post, g1_geom.map(|g| (g, holder_old_proven)))),
            array,
            index,
            value,
            done,
        );
        if let Some(yp) = yp_used {
            match reused_r11 {
                Some(Some(super::block_cse::R11TailRef::Aastore(prev_idx))) => {
                    if let Some(prev_tail) = self.deferred_aastore_tails.get_mut(prev_idx) {
                        prev_tail.restore_g1_young_r11 = Some(yp);
                    }
                    self.block_cse_keep_g1_young_r11();
                }
                Some(None | Some(super::block_cse::R11TailRef::Putfield(_))) => {
                    self.block_cse_keep_g1_young_r11();
                }
                None => {
                    self.block_cse_set_g1_young_r11(base_canon, None);
                }
            }
            if has_tail {
                let tail_idx = self.deferred_aastore_tails.len() - 1;
                self.block_cse_attach_r11_tail(super::block_cse::R11TailRef::Aastore(tail_idx));
            }
        }
        let tls_disp = self.peek_tlab_thread_tls_disp();
        let can_reload_r10 = tls_disp != 0 || self.shadow_thread_slot_off > 0;
        let cursor_r9_was_valid = self.block_cse_gen_tlab_cursor_r9_valid();
        if satb_rip_ok && post_preserves_r10 && can_reload_r10 {
            let (gen_valid, _) = self.block_cse_preserve_gen_tlab_on_g1_aastore();
            if gen_valid && has_tail {
                if let Some(tail) = self.deferred_aastore_tails.last_mut() {
                    tail.restore_zgc_announce = Some((tls_disp, self.shadow_thread_slot_off, -1));
                    tail.restore_gen_cursor_r9 = cursor_r9_was_valid.then_some(self.tlab_cursor_off);
                }
            }
        } else {
            self.block_cse_clear_gen_tlab();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn push_deferred_aastore_tail(
        &mut self,
        to_helper: Vec<usize>,
        cross_g1: Vec<usize>,
        g1_post: Option<(usize, Option<(crate::ir_g1_edge_filter::G1EdgeFilterGeom, bool)>)>,
        array: NodeId,
        index: NodeId,
        value: NodeId,
        done: usize,
    ) {
        let restore_zgc_announce = (g1_post.is_none()
            && self.zgc_note_tlab_object != 0
            && self.tlab_cursor_off != self.tlab_end_off
            && (self.peek_tlab_thread_tls_disp() != 0 || self.shadow_thread_slot_off > 0)
            && self.block_cse_preserve_zgc_announce_on_aastore())
        .then_some((
            self.peek_tlab_thread_tls_disp(),
            self.shadow_thread_slot_off,
            self.tlab_cursor_off,
        ));
        if g1_post.is_none() && restore_zgc_announce.is_none() {
            self.block_cse_clear_gen_tlab();
        }
        let rdx_spill_off = self
            .pending_rdx_unspilled
            .take()
            .filter(|&(nid, _)| nid == value)
            .map(|(_, s)| s);
        let (kept_mask, mut lazy_spills, cold_ref_reloads) = self.collect_kept_ref_state(None);
        if let Some(cur) = self.cur_def {
            if let Some(lazy_vals) = self.lazy_new_ref_sites.get(&cur).cloned() {
                for v in lazy_vals {
                    if let (Some(reg), Ok(off)) = (self.resident_gpr(v), self.planned_slot_off(v)) {
                        if !lazy_spills.iter().any(|&(r, _)| r == reg) {
                            lazy_spills.push((reg, off));
                        }
                    }
                }
            }
        }
        let has_helper = !to_helper.is_empty();
        if !to_helper.is_empty() || !cross_g1.is_empty() {
            let (map, slow_map_bytes, pending_shadow, ensure_frame_block, exit_bci) =
                if !to_helper.is_empty() {
                    let saved_cse = self.block_cse.get();
                    let map_start = self.buf.mark();
                    let maps_before = self.oop_maps.len();
                    self.emit_pending_call_clears();
                    self.defer_frame_block_ensure = true;
                    let map = self.emit_safepoint_map_if_enabled();
                    self.defer_frame_block_ensure = false;
                    let map_end = self.buf.pos();
                    let slow_map_bytes = self.buf.as_slice()[map_start.len..map_end].to_vec();
                    let pending_shadow = std::mem::take(&mut self.pending_shadow);
                    self.buf.rewind_to_mark(map_start);
                    self.block_cse.set(saved_cse);
                    let ensure_frame_block = self
                        .oop_maps
                        .get(maps_before)
                        .is_some_and(|m| !m.frame_slot_offsets.is_empty());
                    let exit_bci = self.note_deferred_cross_call_exit();
                    (map, slow_map_bytes, pending_shadow, ensure_frame_block, exit_bci)
                } else {
                    (None, Vec::new(), Vec::new(), false, 0)
                };
            let tail_idx = self.deferred_aastore_tails.len();
            self.deferred_aastore_tails.push(DeferredAastoreTail {
                to_helper,
                cross_g1,
                g1_post,
                array,
                index,
                value,
                done,
                exit_bci,
                node_pc: self.cur_node_pc,
                site_bci: self.cur_bci,
                map,
                slow_map_bytes,
                pending_shadow,
                ensure_frame_block,
                lazy_spills,
                cold_ref_reloads,
                restore_zgc_announce,
                restore_r11: None,
                restore_g1_young_r11: None,
                rdx_spill_off,
                restore_gen_cursor_r9: None,
            });
            if has_helper && g1_post.is_none() && self.zgc_fused_gate.is_none() {
                self.block_cse_attach_r11_tail(super::block_cse::R11TailRef::Aastore(tail_idx));
            }
        }
        self.note_kept_ref_residency(kept_mask);
        note_ir_aastore_lowered();
    }

    pub(in crate::ir_lower) fn emit_aastore_helper_call(
        &mut self,
        array: NodeId,
        index: NodeId,
        value: NodeId,
        map: &mut Option<SafepointMapToken>,
    ) {
        self.load_context(CALL_ARG_REGS[0]);
        self.gp_load_value(CALL_ARG_REGS[1], array);
        self.load_remat_int_or_fused_index(CALL_ARG_REGS[2], index);
        if !self.index_known_nonneg_i32_masked(index) {
            let r = CALL_ARG_REGS[2];
            if r >= 8 {
                self.buf.emit_byte(0x45);
            }
            self.buf.emit(&[0x89, 0xC0 | ((r & 7) << 3) | (r & 7)]);
        }
        self.gp_load_value(CALL_ARG_REGS[3], value);
        self.emit_mov_reg_imm64(RAX, self.aastore as u64);
        self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
        self.anchor_safepoint_return(map.as_mut(), self.buf.pos());
        self.note_inline_frame_return_site();
    }

    pub(in crate::ir_lower) fn emit_ref_array_store_helper_fallback_kept(
        &mut self,
        node_id: NodeId,
        array: NodeId,
        index: NodeId,
        value: NodeId,
        inline_done: Vec<usize>,
        mut map: Option<SafepointMapToken>,
        map_on_helper_path: bool,
        preserve_kept_refs: bool,
    ) {
        if !preserve_kept_refs || inline_done.is_empty() {
            if let Some((_, off)) = self.pending_rdx_unspilled.take() {
                self.store_abi_reg(RDX, off);
            }
            self.emit_ref_array_store_helper_fallback(
                node_id,
                array,
                index,
                value,
                inline_done,
                map,
                map_on_helper_path,
            );
            return;
        }
        let rdx_spill_off = self
            .pending_rdx_unspilled
            .take()
            .filter(|&(nid, _)| nid == value)
            .map(|(_, s)| s);
        if let Some(off) = rdx_spill_off {
            self.store_abi_reg(RDX, off);
        }
        let (kept_mask, mut lazy_spills, cold_ref_reloads) = self.collect_kept_ref_state(None);
        if let Some(cur) = self.cur_def {
            if let Some(lazy_vals) = self.lazy_new_ref_sites.get(&cur).cloned() {
                for v in lazy_vals {
                    if let (Some(reg), Ok(off)) = (self.resident_gpr(v), self.planned_slot_off(v)) {
                        if !lazy_spills.iter().any(|&(r, _)| r == reg) {
                            lazy_spills.push((reg, off));
                        }
                    }
                }
            }
        }
        self.emit_lazy_ref_spill_stores(&lazy_spills);
        if map_on_helper_path {
            map = self.emit_safepoint_map_if_enabled();
        }
        self.emit_aastore_helper_call(array, index, value, &mut map);
        if map_on_helper_path && map.is_some() {
            self.emit_shadow_reload();
        }
        self.emit_lazy_ref_reloads(&lazy_spills);
        self.emit_lazy_ref_reloads(&cold_ref_reloads);
        for done in inline_done {
            self.patch_rel32_to_here(done);
        }
        self.bind_deferred_card_tails_to_here();
        if !map_on_helper_path && map.is_some() {
            self.emit_shadow_reload();
        }
        self.note_kept_ref_residency(kept_mask);
        note_ir_aastore_lowered();
    }

    pub(in crate::ir_lower) fn opcost_value_known_nonnull(&self, id: NodeId) -> bool {
        let Some(n) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        matches!(
            n.op,
            Op::New { .. } | Op::NewArray { .. } | Op::ConstString { .. } | Op::ConstClass { .. }
        ) || self.check_elision.null_elided(id)
    }

    pub(in crate::ir_lower) fn emit_deferred_aastore_tails(&mut self) {
        let jmp_done = |lo: &mut Self, done: usize| -> bool {
            lo.buf.emit_byte(0xE9); // JMP rel32 -> done
            let p = lo.buf.pos();
            lo.buf.emit(&[0; 4]);
            let rel = done as i32 - (p as i32 + 4);
            Self::patch_or_bail(&mut lo.buf, p, rel)
        };
        for mut tail in std::mem::take(&mut self.deferred_aastore_tails) {
            if !tail.cross_g1.is_empty() {
                if let Some((post_fn, g1_geom)) = tail.g1_post {
                    for p in tail.cross_g1 {
                        self.patch_rel32_to_here(p);
                    }
                    if let Some(off) = tail.rdx_spill_off {
                        self.store_abi_reg(RDX, off);
                    }
                    if let Some((ref g, old_proven)) = g1_geom {
                        let at = self.buf.pos();
                        let here = self.buf.as_ptr() as usize + at;
                        let (bytes, misses, hit_preserves_r10) = if old_proven {
                            crate::ir_g1_edge_filter::g1_edge_filter_hit_bytes_rip_old_proven(
                                g, here,
                            )
                        } else {
                            let (bytes, misses) =
                                crate::ir_g1_edge_filter::g1_edge_filter_hit_bytes_rip(g, here);
                            (bytes, misses, false)
                        };
                        self.buf.emit(&bytes);
                        if !hit_preserves_r10 {
                            if let Some((tls_disp, thread_slot_off, _)) = tail.restore_zgc_announce {
                                self.emit_reload_tlab_thread_r10(tls_disp, thread_slot_off);
                            }
                        }
                        if !jmp_done(self, tail.done) {
                            return;
                        }
                        for m in misses {
                            self.patch_rel32_to_here(at + m);
                        }
                    }
                    self.emit_lazy_ref_spill_stores(&tail.lazy_spills);
                    self.load_context(CALL_ARG_REGS[0]);
                    self.load_deferred_aastore_arg(CALL_ARG_REGS[1], tail.array);
                    self.load_deferred_aastore_arg(CALL_ARG_REGS[2], tail.value);
                    cratonvm_jit_api::assert_helper_call_shape!(
                        "g1_post_write_barrier",
                        int_args = 3,
                        returns_value = false
                    );
                    self.emit_mov_reg_imm64(RAX, post_fn as u64);
                    self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
                    self.emit_lazy_ref_reloads(&tail.lazy_spills);
                    self.emit_lazy_ref_reloads(&tail.cold_ref_reloads);
                    if let Some(yp) = tail.restore_g1_young_r11 {
                        self.load_deferred_aastore_arg(RAX, tail.array);
                        self.buf.emit(&crate::ir_g1_edge_filter::g1_young_ptr_r11_bytes(yp));
                    }
                    if let Some((tls_disp, thread_slot_off, _)) = tail.restore_zgc_announce {
                        self.emit_reload_tlab_thread_r10(tls_disp, thread_slot_off);
                        if let Some(cursor_off) = tail.restore_gen_cursor_r9 {
                            self.emit_reload_gen_cursor_r9(cursor_off);
                        }
                    }
                    if !jmp_done(self, tail.done) {
                        return;
                    }
                }
            }
            if tail.to_helper.is_empty() {
                continue;
            }
            for p in tail.to_helper {
                self.patch_rel32_to_here(p);
            }
            if let Some(off) = tail.rdx_spill_off {
                self.store_abi_reg(RDX, off);
            }
            let saved = (
                self.cur_bci,
                self.cur_node_pc,
                self.cur_call_throw.take(),
                self.cur_catch_arm.take(),
            );
            self.cur_bci = tail.site_bci;
            self.cur_node_pc = tail.node_pc;
            self.emit_lazy_ref_spill_stores(&tail.lazy_spills);
            if !tail.slow_map_bytes.is_empty() {
                self.buf.emit(&tail.slow_map_bytes);
            }
            if tail.ensure_frame_block && self.frame_block_shared && !self.frame_block.is_empty() {
                self.emit_frame_block_ensure();
            }
            self.load_context(CALL_ARG_REGS[0]);
            self.load_deferred_aastore_arg(CALL_ARG_REGS[1], tail.array);
            self.load_remat_int_or_fused_index(CALL_ARG_REGS[2], tail.index);
            if !self.index_known_nonneg_i32_masked(tail.index) {
                let r = CALL_ARG_REGS[2];
                if r >= 8 {
                    self.buf.emit_byte(0x45);
                }
                self.buf.emit(&[0x89, 0xC0 | ((r & 7) << 3) | (r & 7)]);
            }
            self.load_deferred_aastore_arg(CALL_ARG_REGS[3], tail.value);
            self.emit_mov_reg_imm64(RAX, self.aastore as u64);
            self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
            let return_address = self.buf.pos();
            self.anchor_safepoint_return(tail.map.as_mut(), return_address);
            self.note_inline_frame_return_site_at(return_address);
            if tail.map.is_some() {
                self.pending_shadow = tail.pending_shadow;
                self.emit_shadow_reload();
            }
            self.emit_lazy_ref_reloads(&tail.lazy_spills);
            self.emit_lazy_ref_reloads(&tail.cold_ref_reloads);
            self.cur_bci = saved.0;
            self.cur_node_pc = saved.1;
            self.cur_call_throw = saved.2;
            self.cur_catch_arm = saved.3;
            if let Some((tls_disp, thread_slot_off, cursor_off)) = tail.restore_zgc_announce {
                if tail.g1_post.is_some() || cursor_off < 0 {
                    self.emit_reload_tlab_thread_r10(tls_disp, thread_slot_off);
                    if let Some(gen_cursor_off) = tail.restore_gen_cursor_r9 {
                        self.emit_reload_gen_cursor_r9(gen_cursor_off);
                    }
                } else {
                    self.emit_reload_zgc_announce_or_zero(tls_disp, thread_slot_off, cursor_off);
                }
            }
            if let Some(biased) = tail.restore_r11 {
                self.emit_mov_reg_imm64(R11, biased);
            }
            if let Some(yp) = tail.restore_g1_young_r11 {
                self.load_deferred_aastore_arg(RAX, tail.array);
                self.buf.emit(&crate::ir_g1_edge_filter::g1_young_ptr_r11_bytes(yp));
            }
            if !jmp_done(self, tail.done) {
                return;
            }
        }
        self.emit_deferred_card_tails();
    }

    pub(in crate::ir_lower) fn bind_deferred_card_tails_to_here(&mut self) {
        let here = self.buf.pos();
        for t in self.deferred_card_tails.iter_mut().rev() {
            if t.done.is_some() {
                break;
            }
            t.done = Some(here);
        }
    }

    pub(in crate::ir_lower) fn emit_whole_heap_card_clean_write(
        &mut self,
        view_addr: usize,
        card_shift: u8,
        card_reg: u8,
        old_proven: bool,
        summary: bool,
        lo: usize,
    ) {
        if summary {
            let summary_map = crate::x64::card_view_hull_summary_map(view_addr);
            self.buf.emit(&[0x4D, 0x89, 0xD0]); // MOV R8, R10
            if old_proven {
                self.emit_mov_reg_imm64(R9, (lo >> card_shift) as u64);
                self.buf.emit(&[0x4D, 0x29, 0xC8]); // SUB R8, R9
            }
            self.buf.emit(&[0x49, 0xC1, 0xE8, IR_CARD_SUMMARY_SHIFT]);
            self.emit_mov_reg_imm64(R9, summary_map as u64);
            self.buf
                .emit(&[0x43, 0xC6, 0x04, 0x01, crate::x64::CARD_DIRTY_BYTE]);
            self.emit_card_byte_cmp_or_store(card_reg, false, crate::x64::CARD_DIRTY_BYTE);
            self.buf
                .emit(&[0x43, 0xC6, 0x04, 0x01, crate::x64::CARD_DIRTY_BYTE]);
        } else {
            self.emit_card_byte_cmp_or_store(card_reg, false, crate::x64::CARD_DIRTY_BYTE);
        }
    }

    fn emit_test_reg64_self(&mut self, reg: u8) {
        let rex = 0x48 | if reg >= 8 { 0x05 } else { 0 };
        let r = reg & 7;
        self.buf.emit(&[rex, 0x85, 0xC0 | (r << 3) | r]);
    }

    pub(in crate::ir_lower) fn emit_card_byte_cmp_rcx(&mut self, card_reg: u8, imm8: u8) {
        if card_reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        let sib = 0x08 | (card_reg & 7);
        if (card_reg & 7) == 5 {
            self.buf.emit(&[0x80, 0x7C, sib, 0x00, imm8]);
        } else {
            self.buf.emit(&[0x80, 0x3C, sib, imm8]);
        }
    }

    pub(in crate::ir_lower) fn arm_gen_tlab_reloads_on_card_tails(
        &mut self,
        from: usize,
        saved_gen_tlab: (bool, bool, bool),
    ) -> (Option<(u32, i32)>, Option<i32>) {
        let tls_disp = self.peek_tlab_thread_tls_disp();
        let reload_r10 = (saved_gen_tlab.0 && (tls_disp != 0 || self.shadow_thread_slot_off > 0))
            .then_some((tls_disp, self.shadow_thread_slot_off));
        let reload_r9 = (reload_r10.is_some() && saved_gen_tlab.2).then_some(self.tlab_cursor_off);
        for t in &mut self.deferred_card_tails[from..] {
            t.restore_gen_tlab_r10 = reload_r10;
            t.restore_gen_cursor_r9 = reload_r9;
        }
        (reload_r10, reload_r9)
    }

    fn emit_deferred_card_clean_body(
        &mut self,
        tail: &DeferredCardTail,
        null_check_reg: Option<u8>,
    ) {
        self.patch_rel32_to_here(tail.clean);
        let mut null_skip: Option<usize> = None;
        if let Some(reg) = null_check_reg {
            self.emit_test_reg64_self(reg);
            null_skip = Some(self.emit_jcc_rel32(0x84)); // JZ -> done
        }
        let save_r8 = tail.summary && tail.preserve_r8;
        let save_r9 = tail.summary && tail.preserve_r9;
        if save_r8 {
            self.buf.emit(&[0x41, 0x50]); // PUSH R8
        }
        if save_r9 {
            self.buf.emit(&[0x41, 0x51]); // PUSH R9
        }
        if tail.card_reg != R11 {
            self.emit_mov_reg_reg64(R11, tail.card_reg);
        }
        if tail.idx_in_rax {
            self.buf.emit(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
        } else if tail.idx_in_rcx {
            self.buf.emit(&[0x49, 0x89, 0xCA]); // MOV R10, RCX
        }
        self.emit_whole_heap_card_clean_write(
            tail.view_addr,
            tail.card_shift,
            tail.card_reg,
            tail.old_proven,
            tail.summary,
            tail.lo,
        );
        if save_r9 {
            self.buf.emit(&[0x41, 0x59]); // POP R9
        }
        if save_r8 {
            self.buf.emit(&[0x41, 0x58]); // POP R8
        }
        if let Some((tls_disp, slot_off)) = tail.restore_gen_tlab_r10 {
            self.emit_reload_tlab_thread_r10(tls_disp, slot_off);
            if let Some(cursor_off) = tail.restore_gen_cursor_r9 {
                self.emit_reload_gen_cursor_r9(cursor_off);
            }
        }
        if let Some(ns) = null_skip {
            self.patch_rel32_to_here(ns);
        }
    }

    pub(in crate::ir_lower) fn emit_deferred_card_tails(&mut self) {
        for t in std::mem::take(&mut self.deferred_card_tails) {
            let Some(done) = t.done else {
                self.latch_bailout(Bailout::new(BailoutReason::Internal(
                    "ir_lower: unbound deferred card-mark tail",
                )));
                return;
            };
            let null_reg = t.old_proven.then_some(t.null_check_reg);
            self.emit_deferred_card_clean_body(&t, null_reg);
            self.buf.emit_byte(0xE9); // JMP rel32 -> done
            let p = self.buf.pos();
            self.buf.emit(&[0; 4]);
            let rel = done as i32 - (p as i32 + 4);
            if !Self::patch_or_bail(&mut self.buf, p, rel) {
                return;
            }
        }
    }

    /// Emit a compact whole-heap reference `putfield` directly from resident
    /// `base` and `value` registers without staging through `RAX`/`RDX`, when
    /// compactness and non-rejoining layout epoch already hold.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn try_emit_allocated_whole_heap_ref_putfield(
        &mut self,
        id: NodeId,
        bci: usize,
        node_pc: Option<usize>,
        base: NodeId,
        value: NodeId,
        field_index: i64,
        fresh_receiver: bool,
    ) -> bool {
        self.try_emit_allocated_whole_heap_ref_putfield_with_value_reg(
            id,
            bci,
            node_pc,
            base,
            value,
            field_index,
            fresh_receiver,
            false,
        )
    }

    /// Variant of [`Self::try_emit_allocated_whole_heap_ref_putfield`] that
    /// also accepts a single-use `value` already sitting in `RAX` via
    /// `rax_home_mirror` / `rax_reg_mirror` (`value_in_rax`), emitting
    /// `MOV [base_reg + cell_off], RAX` directly without staging through `RDX`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn try_emit_allocated_whole_heap_ref_putfield_with_value_reg(
        &mut self,
        id: NodeId,
        bci: usize,
        node_pc: Option<usize>,
        base: NodeId,
        value: NodeId,
        field_index: i64,
        fresh_receiver: bool,
        value_in_rax: bool,
    ) -> bool {
        if !crate::x64::ir_gated_ref_store_enabled()
            || !crate::x64::inline_putfield_enabled()
            || !cratonvm_types::compact_ref_fields_enabled()
            || !crate::x64::trusted_oop_receiver_getfield_enabled()
            || !crate::x64::jit_post_only_card_mark_enabled()
            || self.mir_mode != MirMode::Off
            || crate::x64::ir_ref_store_trace_enabled()
            || self.zgc_fused_gate.is_some()
            || crate::x64::narrow_oops_block_inline_fields()
            || crate::x64::zgc_colored_inline_store_base().is_some()
            || !self.proven_fields_on
            || self.pending_rdx_unspilled.is_some()
            || self.carry_names(base)
            || self.carry_names(value)
            || self
                .tail_carry
                .is_some_and(|(p, _, _)| p == base || p == value)
        {
            return false;
        }
        let Some(pc) = node_pc else {
            return false;
        };
        if self.graph.synthetic_field_access_pcs.contains(&pc) {
            return false;
        }
        let Some((c_off, true, type_tag)) = self.compact_fields.get(&(pc, true)).copied() else {
            return false;
        };
        if !matches!(type_tag, b'L' | b'[') {
            return false;
        }
        if !self
            .graph
            .nodes
            .get(base as usize)
            .is_some_and(|n| n.ty == IrType::Ref)
        {
            return false;
        }
        let Some((pre, _post, _floor)) = self.ref_store_gates else {
            return false;
        };
        let Some((view_addr, _, _, card_shift)) = self.ir_inline_card_view() else {
            return false;
        };
        if !crate::x64::card_view_whole_heap_form(view_addr)
            || crate::x64::card_view_hull_baked(view_addr).is_none()
            || !(ir_card_view_has_summary(view_addr)
                || crate::x64::jit_whole_heap_cond_card_mark_enabled())
            || !crate::x64::jit_whole_heap_card_mark_sib_enabled()
            || self.ref_store_post_skip_mask.is_none()
            || self.schedule.blocks.is_empty()
            || self.cur_def.is_none()
        {
            return false;
        }
        let Ok(base_slot) = self.slot_of_checked(base) else {
            return false;
        };
        let Ok(value_slot) = self.slot_of_checked(value) else {
            return false;
        };
        let value_is_null = matches!(
            self.graph.nodes.get(value as usize).map(|n| &n.op),
            Some(Op::Const(0))
        );
        if value_is_null && !(fresh_receiver && self.ref_store_post_skip_mask.is_some()) {
            return false;
        }
        let Some(base_reg) = self.resident_gpr(base) else {
            return false;
        };
        if base_reg == RAX
            || base_reg == RCX
            || base_reg == R10
            || base_reg == R11
            || IR_LS_CALLER_SAVED_GPRS.contains(&base_reg)
        {
            return false;
        }
        let r_needs_save = |r: u8, vr_opt: Option<u8>, single_user: bool| -> bool {
            self.gp_reg_owner
                .get(r as usize)
                .copied()
                .flatten()
                .is_some_and(|w| {
                    self.gp_reg_live.get(w as usize).copied().unwrap_or(false)
                        && (w != value || !single_user)
                })
                || (vr_opt == Some(r) && !single_user)
        };
        let summary_view = ir_card_view_has_summary(view_addr);
        let rax_mirror_ready = value_in_rax
            && self.publish_reload_elide_on
            && !self
                .publish_reload_excluded
                .get(value as usize)
                .copied()
                .unwrap_or(false)
            && (self
                .rax_home_mirror
                .is_some_and(|(src, _, _, end)| src == RAX && end == self.buf.pos())
                || self
                    .rax_reg_mirror
                    .is_some_and(|(n, _, end)| n == value && end == self.buf.pos()));
        let (preserve_r8, preserve_r9, val_reg, used_rax_mirror) = if value_is_null {
            let p_r8 = summary_view && r_needs_save(R8, None, true);
            let p_r9 = summary_view && r_needs_save(R9, None, true);
            (p_r8, p_r9, RAX, false)
        } else if let Some(vr) = self.resident_gpr(value) {
            if vr == base_reg || vr == RAX || vr == RCX || vr == R10 || vr == R11 {
                return false;
            }
            let (mut p_r8, mut p_r9) = (false, false);
            if summary_view {
                let single_user = self
                    .graph
                    .nodes
                    .iter()
                    .filter(|un| un.op != Op::Dead && un.inputs.contains(&value))
                    .count()
                    <= 1;
                p_r8 = r_needs_save(R8, Some(vr), single_user);
                p_r9 = r_needs_save(R9, Some(vr), single_user);
            }
            (p_r8, p_r9, vr, false)
        } else if rax_mirror_ready && base_reg != RAX {
            let (mut p_r8, mut p_r9) = (false, false);
            if summary_view {
                p_r8 = r_needs_save(R8, Some(RAX), true);
                p_r9 = r_needs_save(R9, Some(RAX), true);
            }
            (p_r8, p_r9, RAX, true)
        } else {
            return false;
        };
        let store_may_deopt = !store_receiver_cannot_be_null(self.graph, base);
        let epoch_non_rejoining = self.block_cse_layout_epoch_checked()
            || !self.field_layout_guard_rejoins(base, pc, store_may_deopt);
        if !epoch_non_rejoining {
            return false;
        }
        let compact_proven = matches!(
            self.proven_receiver_mode(base, pc, store_may_deopt),
            Some(ProvenReceiverMode::Proven)
        ) || self.opcost_compact_latch_proven_here(self.field_proof_block(), self.cur_def)
            || self.opcost_block_compact_checked(base);
        if !compact_proven {
            return false;
        }

        // All preconditions verified: emit non-rejoining null/epoch guards,
        // SATB pre-gate BEFORE the store, direct compact store, and card mark.
        let saved_gen_tlab = self.block_cse_snapshot_gen_tlab();
        if used_rax_mirror {
            self.publish_reload_elides.push((self.buf.pos(), value));
            if let Some(cell) = self.publish_reload_elided.get_mut(value as usize) {
                *cell = true;
            }
        }
        let pads_before = self.deopt_pads.len();
        self.emit_store_receiver_null_check_at(base, bci, id, base_reg);
        self.attach_add_pad_remats(id, pads_before);
        self.note_store_receiver_exact_class_compact_proven(base);
        if !self.block_cse_layout_epoch_checked() {
            let epoch = self.emit_field_layout_guard(base, pc, store_may_deopt);
            debug_assert!(epoch.is_none());
            if !epoch.is_none() {
                self.latch_bailout(Bailout::new(BailoutReason::Internal(
                    "ir_lower: allocated putfield unexpectedly emitted rejoining epoch guard",
                )));
                return true;
            }
            self.block_cse_mark_layout_epoch_checked();
        }
        self.gp_reg_reads += if value_is_null { 1 } else { 2 };

        let gen_fresh = fresh_receiver && self.ref_store_post_skip_mask.is_some();
        let mut to_helper: Vec<usize> = Vec::new();
        let mut checked_satb = false;
        let mut inherited_satb = false;
        if !gen_fresh {
            if self.block_cse_satb_pre_zero_checked() {
                inherited_satb = true;
            } else {
                let here = self.buf.as_ptr() as usize + self.buf.pos();
                if let Some(bytes) =
                    super::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(here, pre)
                {
                    self.buf.emit(&bytes);
                } else {
                    self.note_rcx_written();
                    self.rcx_twin.take();
                    self.emit_mov_reg_imm64(RCX, pre as u64);
                    self.buf.emit(&[0x80, 0x39, 0x00]); // CMP byte [RCX], 0
                }
                to_helper.push(self.emit_jcc_rel32(0x85)); // JNE -> helper
                checked_satb = true;
            }
        }

        let cell_off = c_off as i32;
        if value_is_null {
            self.emit_compact_prim_field_store_at(
                b'J',
                cell_off,
                base_reg,
                ArrayStoreSource::IntImm(0),
            );
        } else {
            self.emit_compact_prim_field_store_at(
                b'J',
                cell_off,
                base_reg,
                ArrayStoreSource::Reg(val_reg),
            );
        }

        let cards_before = self.deferred_card_tails.len();
        let mut post_preserved_r10 = gen_fresh || value_is_null;
        let mut card_done: Vec<usize> = Vec::new();
        if !gen_fresh && !value_is_null {
            crate::x64::note_post_only_card_site_in(view_addr);
            if let Some(mut tail) = self.emit_ir_whole_heap_card_mark_sib_check_at(
                view_addr,
                card_shift,
                None,
                &mut card_done,
                base_reg,
            ) {
                tail.null_check_reg = val_reg;
                tail.preserve_r8 = preserve_r8;
                tail.preserve_r9 = preserve_r9;
                self.deferred_card_tails.push(tail);
                post_preserved_r10 = true;
            } else {
                if val_reg != RDX {
                    self.emit_mov_reg_reg64(RDX, val_reg);
                }
                self.pending_putfield_rdx = None;
                self.emit_mov_reg_reg64(RAX, base_reg);
                self.emit_ir_whole_heap_card_mark(
                    view_addr,
                    card_shift,
                    None,
                    &mut to_helper,
                    &mut card_done,
                    true,
                );
            }
        }
        let can_reload =
            self.peek_tlab_thread_tls_disp() != 0 || self.shadow_thread_slot_off > 0;
        let needs_cold_reload =
            !to_helper.is_empty() || self.deferred_card_tails.len() > cards_before;
        let preserve_gen =
            saved_gen_tlab.0 && post_preserved_r10 && (!needs_cold_reload || can_reload);
        let (reload_r10, reload_r9) = if preserve_gen {
            self.arm_gen_tlab_reloads_on_card_tails(cards_before, saved_gen_tlab)
        } else {
            (None, None)
        };
        for p in card_done {
            self.patch_rel32_to_here(p);
        }
        self.bind_deferred_card_tails_to_here();
        let (kept_mask, mut lazy_spills, cold_ref_reloads) = self.collect_kept_ref_state(None);
        if !to_helper.is_empty() {
            let base_needs_spill = self.home_dropped.get(base as usize).copied().unwrap_or(false)
                || self.is_cold_spill_only(base);
            if base_needs_spill && !lazy_spills.iter().any(|&(_, off)| off == base_slot) {
                lazy_spills.push((base_reg, base_slot));
            }
            if !value_is_null && !used_rax_mirror {
                let val_needs_spill = self.home_dropped.get(value as usize).copied().unwrap_or(false)
                    || self.is_cold_spill_only(value);
                if val_needs_spill && !lazy_spills.iter().any(|&(_, off)| off == value_slot) {
                    lazy_spills.push((val_reg, value_slot));
                }
            }
            let tail_idx = self.deferred_putfield_tails.len();
            self.deferred_putfield_tails
                .push(DeferredPutfieldTail::Helper {
                    jumps: to_helper,
                    base_slot,
                    field_index,
                    value_slot,
                    done: self.buf.pos(),
                    lazy_spills,
                    cold_ref_reloads,
                    restore_r11: None,
                    rdx_spill_off: None,
                    restore_gen_tlab_r10: reload_r10,
                    restore_gen_cursor_r9: reload_r9,
                });
            self.block_cse_attach_r11_tail(super::block_cse::R11TailRef::Putfield(tail_idx));
        }
        self.note_kept_ref_residency(kept_mask);
        self.block_cse_set_satb_pre_zero_checked(!gen_fresh && (checked_satb || inherited_satb));
        self.block_cse_finish_gen_tlab_after_store(saved_gen_tlab, preserve_gen, preserve_gen);
        self.rax_home_mirror = None;
        self.rax_home_mirror_node = None;
        self.rax_reg_mirror = None;
        true
    }

    fn load_deferred_aastore_arg(&mut self, reg: u8, id: NodeId) {
        if let Some(Op::Const(v)) = self.graph.nodes.get(id as usize).map(|n| &n.op) {
            self.emit_mov_reg_imm_smart(reg, *v);
            return;
        }
        if self.home_dropped.get(id as usize).copied().unwrap_or(false) {
            if let Some(gpr) = self
                .assigned_gpr(id)
                .filter(|r| IR_LOWER_LS_GPRS.contains(r))
            {
                self.emit_mov_reg_reg64(reg, gpr);
                return;
            }
            if self
                .fused_index_and
                .get(id as usize)
                .copied()
                .flatten()
                .is_some()
                || self.opcost_add_const_parts(id).is_some()
            {
                self.load_remat_int_or_fused_index(reg, id);
                return;
            }
        }
        let slot = self.slot_of(id);
        self.load_reg_from_frame(reg, slot);
    }

    pub(in crate::ir_lower) fn can_carry_ref_array_load_in_rdx(&self, id: NodeId) -> bool {
        if self.mir_mode != MirMode::Off
            || crate::x64::ir_ref_store_trace_enabled()
            || crate::x64::zgc_ref_element_load_calls_helper()
            || narrow_oops_enabled()
            || self.fence_pending
            || self.carry_names(id)
            || self.resident_gpr(id).is_some()
            || self.assigned_gpr(id).is_some()
            || self.is_cold_spill_only(id)
            || self.use_count.get(id as usize).copied() != Some(1)
        {
            return false;
        }
        let Some(next_id) = self.cur_next_node else {
            return false;
        };
        if self
            .carry_of
            .get(id as usize)
            .copied()
            .flatten()
            .is_some_and(|(_, cons)| cons != next_id)
            || self
                .tail_carry_of
                .get(id as usize)
                .copied()
                .flatten()
                .is_some_and(|cons| cons != next_id)
        {
            return false;
        }
        let Some(next) = self.graph.nodes.get(next_id as usize) else {
            return false;
        };
        if self.implicit_throw_plans.contains_key(&next_id)
            || self.call_throw_plans.contains_key(&next_id)
            || !self.graph.catch_arm_sites.is_empty()
        {
            return false;
        }
        if self.deopt_named.get(id as usize).copied().unwrap_or(true) {
            let Some(next_bci) = next.bytecode_pc else {
                return false;
            };
            let next_rbci = self.resume_bci(next_bci);
            if self.bci_is_protected(next_bci) || self.bci_is_protected(next_rbci) {
                return false;
            }
            let same_bci_only = self.graph.safepoints.iter().all(|sp| {
                let names_id = sp
                    .locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .copied()
                    .chain(sp.sb_virtual_nodes())
                    .any(|v| v == id);
                !names_id || sp.bci == next_bci || sp.bci == next_rbci
            });
            if !same_bci_only {
                return false;
            }
        }
        match next.op {
            Op::Store(MemKind::Ref) => {
                if next.is_volatile_access() || next.bytecode_pc.is_none() || next.inputs.len() < 5
                {
                    return false;
                }
                let (base, value) = (next.inputs[2], next.inputs[4]);
                value == id
                    && base != id
                    && self
                        .graph
                        .nodes
                        .get(base as usize)
                        .is_some_and(|b| b.ty == IrType::Ref)
                    && self.assigned_gpr(base) != Some(RDX)
                    && crate::x64::trusted_oop_receiver_getfield_enabled()
                    && crate::x64::ir_gated_ref_store_enabled()
                    && crate::x64::inline_putfield_enabled()
                    && (self.ref_store_gates.is_some() || self.g1_ref_store_available())
                    && (self.ir_inline_card_view().is_none()
                        || (self.proven_fields_on
                            && next.bytecode_pc.is_some_and(|pc| {
                                self.opcost_compact_latch_proven_here(
                                    self.field_proof_block(),
                                    Some(next_id),
                                ) || self
                                    .exact_class_if_non_null(base, self.cur_lower_block)
                                    .is_some_and(|cid| {
                                        self.exact_class_compact_proven(cid, self.cur_lower_block)
                                    })
                                    || self
                                        .proven_receiver_mode(
                                            base,
                                            pc,
                                            !super::store_receiver_cannot_be_null(self.graph, base),
                                        )
                                        .is_some()
                            })
                            && self.ir_inline_card_view().is_some_and(|(v, ..)| {
                                crate::x64::card_view_whole_heap_form(v)
                                    && crate::x64::jit_post_only_card_mark_enabled()
                            })))
            }
            Op::ArrayStore(MemKind::Ref) => {
                if next.inputs.len() < 5 {
                    return false;
                }
                let (array, index, value) = (next.inputs[2], next.inputs[3], next.inputs[4]);
                let deferred_ok = (self.gated_ir_aastore_gates().is_some()
                    && (self.can_defer_zgc_aastore_fast(array, index, value)
                        || (self.zgc_fused_gate.is_none()
                            && self.ir_colored_aastore().is_none()
                            && self.can_defer_any_aastore_fast(array, index, value))))
                    || (self.gated_ir_aastore_gates().is_none()
                        && self.ir_g1_aastore_plan().is_some()
                        && self.can_defer_any_aastore_fast(array, index, value));
                value == id
                    && array != id
                    && index != id
                    && self.assigned_gpr(array) != Some(RDX)
                    && self.assigned_gpr(index) != Some(RDX)
                    && (self.aastore_type_check == 0
                        || super::aastore_covariance_known_safe(self.graph, array, value))
                    && deferred_ok
                    && self.ir_inline_card_view().is_none_or(|(v, ..)| {
                        crate::x64::card_view_whole_heap_form(v)
                            && crate::x64::jit_post_only_card_mark_enabled()
                    })
            }
            _ => false,
        }
    }
}

/// True when `id` is a single-use in-block masked array index `And(x, imm_mask)`
/// (or an `Add(iv, imm_const)` feeding only such `And`s) that linear scan
/// should leave unallocated so GPRs stay with the array/holder bases and IV.
pub(in crate::ir_lower) fn opcost_fused_index_refused(
    graph: &Graph,
    schedule: &crate::ir_schedule::Schedule,
    id: usize,
    uses: u32,
) -> bool {
    let Some(node) = graph.nodes.get(id) else {
        return false;
    };
    let is_fused_and_candidate = |nid: usize| -> bool {
        let Some(and_node) = graph.nodes.get(nid) else {
            return false;
        };
        if and_node.op != Op::And || and_node.ty != IrType::Int || and_node.inputs.len() != 2 {
            return false;
        }
        let users = graph.users_of(nid as NodeId);
        if users.len() != 1 {
            return false;
        }
        let uid = users[0];
        let Some(un) = graph.nodes.get(uid as usize) else {
            return false;
        };
        if !matches!(un.op, Op::ArrayLoad(_) | Op::ArrayStore(_))
            || un.inputs.get(3).copied() != Some(nid as NodeId)
        {
            return false;
        }
        if schedule.node_to_block.get(nid) != schedule.node_to_block.get(uid as usize) {
            return false;
        }
        let imm_nonneg_i32 = |cid: NodeId| {
            graph.nodes.get(cid as usize).is_some_and(|cn| {
                cn.ty == IrType::Int
                    && matches!(cn.op, Op::Const(v) if (0..=i64::from(i32::MAX)).contains(&v))
            })
        };
        imm_nonneg_i32(and_node.inputs[0]) || imm_nonneg_i32(and_node.inputs[1])
    };
    let is_spread_and_candidate = |nid: usize| -> bool {
        let Some(and_node) = graph.nodes.get(nid) else {
            return false;
        };
        if and_node.op != Op::And || and_node.ty != IrType::Int || and_node.inputs.len() != 2 {
            return false;
        }
        let users = graph.users_of(nid as NodeId);
        if users.len() != 1 {
            return false;
        }
        let uid = users[0];
        let Some(un) = graph.nodes.get(uid as usize) else {
            return false;
        };
        if !matches!(un.op, Op::ArrayLoad(_) | Op::ArrayStore(_))
            || un.inputs.get(3).copied() != Some(nid as NodeId)
            || schedule.node_to_block.get(nid) != schedule.node_to_block.get(uid as usize)
        {
            return false;
        }
        let matches_xor = |xid: NodeId| {
            if graph.users_of(xid).len() != 1
                || schedule.node_to_block.get(xid as usize) != schedule.node_to_block.get(nid)
            {
                return false;
            }
            let Some(xn) = graph.nodes.get(xid as usize) else {
                return false;
            };
            if xn.op != Op::Xor || xn.ty != IrType::Int || xn.inputs.len() != 2 {
                return false;
            }
            let is_ushr_of = |uid: NodeId, h: NodeId| {
                graph.users_of(uid).len() == 1
                    && schedule.node_to_block.get(uid as usize) == schedule.node_to_block.get(nid)
                    && graph.nodes.get(uid as usize).is_some_and(|sn| {
                        sn.op == Op::UShr
                            && sn.ty == IrType::Int
                            && sn.inputs.len() == 2
                            && sn.inputs[0] == h
                            && graph.nodes.get(sn.inputs[1] as usize).is_some_and(|kn| {
                                kn.ty == IrType::Int
                                    && matches!(kn.op, Op::Const(s) if (1..=31).contains(&s))
                            })
                    })
            };
            is_ushr_of(xn.inputs[1], xn.inputs[0]) || is_ushr_of(xn.inputs[0], xn.inputs[1])
        };
        matches_xor(and_node.inputs[0]) || matches_xor(and_node.inputs[1])
    };
    if uses == 1 && (is_fused_and_candidate(id) || is_spread_and_candidate(id)) {
        return true;
    }
    if uses >= 1 && node.op == Op::Add && node.ty == IrType::Int && node.inputs.len() == 2 {
        let imm_i32 = |cid: NodeId| {
            graph.nodes.get(cid as usize).is_some_and(|cn| {
                cn.ty == IrType::Int
                    && matches!(cn.op, Op::Const(v) if i32::try_from(v).is_ok())
            })
        };
        if imm_i32(node.inputs[0]) || imm_i32(node.inputs[1]) {
            let users = graph.users_of(id as NodeId);
            if !users.is_empty()
                && users.iter().all(|&u| {
                    schedule.node_to_block.get(id) == schedule.node_to_block.get(u as usize)
                        && (is_fused_and_candidate(u as usize)
                            || graph.nodes.get(u as usize).is_some_and(|un| {
                                matches!(un.op, Op::Store(MemKind::Int))
                                    && un.inputs.get(4) == Some(&(id as NodeId))
                            }))
                })
            {
                return true;
            }
        }
    }
    false
}
