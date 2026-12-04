// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Fused lowering of collection/boxing hot paths:
//! * `Op::CheckCast(final Box) + Op::Unbox(IntValue | LongValue)`
//! * `Op::Guard(ExactClassIs(Box)) + Op::Unbox(IntValue | LongValue)`
//! * `Op::Guard(ExactClassIs(C)) + Op::Load(MemKind::Int | MemKind::Long | MemKind::Ref)`

use super::*;

#[derive(Clone, Copy)]
pub(in crate::ir_lower) struct DeferredBoxUnboxAfterCast {
    pub(in crate::ir_lower) compact_off: i32,
    pub(in crate::ir_lower) legacy_off: i32,
    pub(in crate::ir_lower) type_tag: u8,
    pub(in crate::ir_lower) dst: u8,
}

pub(in crate::ir_lower) struct DeferredLegacyGuardTail {
    pub(in crate::ir_lower) slow: Vec<usize>,
    pub(in crate::ir_lower) base_reg: u8,
    pub(in crate::ir_lower) class_id: u32,
    pub(in crate::ir_lower) guard_point_ptr: u64,
    pub(in crate::ir_lower) field_index: Option<i32>,
    pub(in crate::ir_lower) legacy_off: i32,
    pub(in crate::ir_lower) type_tag: u8,
    pub(in crate::ir_lower) dst: u8,
    pub(in crate::ir_lower) resume: usize,
}

#[derive(Clone, Copy)]
pub(in crate::ir_lower) enum FusedBoxCollectionKind {
    CheckCastUnbox {
        cast_id: NodeId,
        obj: NodeId,
        cid: u32,
        name_ptr: usize,
        name_len: usize,
        result_forwarded: bool,
        uop: crate::ir::UnboxOp,
        compact_off: i32,
        legacy_off: i32,
        type_tag: u8,
    },
    GuardUnbox {
        guard_id: NodeId,
        cond_id: NodeId,
        guard_bci: usize,
        obj: NodeId,
        cid: u32,
        uop: crate::ir::UnboxOp,
        compact_off: i32,
        legacy_off: i32,
        type_tag: u8,
    },
    GuardLoad {
        guard_id: NodeId,
        cond_id: NodeId,
        guard_bci: usize,
        obj: NodeId,
        cid: u32,
        field_index: i32,
        compact_off: i32,
        legacy_off: i32,
        type_tag: u8,
    },
}

pub(in crate::ir_lower) struct BlockBoxCollectionPlan {
    pub(in crate::ir_lower) consumed_firsts: Vec<NodeId>,
    pub(in crate::ir_lower) fusions: HashMap<NodeId, FusedBoxCollectionKind>,
}

impl BlockBoxCollectionPlan {
    pub(in crate::ir_lower) fn is_empty(&self) -> bool {
        self.consumed_firsts.is_empty() && self.fusions.is_empty()
    }
}

impl<'a> Lowerer<'a> {
    pub(in crate::ir_lower) fn sync_cur_node_meta(&mut self, id: NodeId) {
        self.tail_sink.cur = false;
        self.cur_node_pc = self.graph.nodes[id as usize].bytecode_pc;
        self.note_row_census_node();
        if let Some(pc) = self.cur_node_pc {
            self.cur_bci = self.graph.reported_call_bci(id, pc);
            self.note_bci_anchor(id, pc);
        }
        self.cur_node_frame = self.graph.nodes[id as usize].frame_snapshot;
        if let Some(si) = self.cur_node_frame {
            let here = self.buf.pos();
            self.snapshot_native
                .entry(si)
                .and_modify(|e| {
                    if here < *e {
                        *e = here;
                    }
                })
                .or_insert(here);
        }
    }

    fn emit_cmp_mem32_zero_imm32(&mut self, base: u8, imm: u32) {
        if base >= 8 {
            self.buf.emit_byte(0x41); // REX.B
        }
        self.buf.emit_byte(0x81);
        match base & 7 {
            4 => self.buf.emit(&[0x3C, 0x24]),       // [rsp/r12]
            5 => self.buf.emit(&[0x7D, 0x00]),       // [rbp/r13 + 0]
            low => self.buf.emit_byte(0x38 | low),   // [reg]
        }
        self.buf.emit(&imm.to_le_bytes());
    }

    fn emit_test_mem8_imm(&mut self, base: u8, disp: i64, imm: u8) {
        let disp8 = disp as i8;
        if base >= 8 {
            self.buf.emit_byte(0x41); // REX.B
        }
        self.buf.emit_byte(0xF6);
        match base & 7 {
            4 => self.buf.emit(&[0x44, 0x24, disp8 as u8]),       // [rsp/r12 + disp8]
            low => self.buf.emit(&[0x40 | low, disp8 as u8]),     // [reg + disp8]
        }
        self.buf.emit_byte(imm);
    }

    fn first_id_solely_used_by_or_forwarded(
        &self,
        block_idx: usize,
        first_id: NodeId,
        second_id: NodeId,
    ) -> bool {
        if self.graph.checkcast_value_forwarded.contains(&first_id) {
            return true;
        }
        let in_safepoint = self
            .graph
            .safepoints
            .iter()
            .any(|s| s.stack.contains(&first_id) || s.locals.contains(&first_id));
        if in_safepoint {
            return false;
        }
        let mut used_outside_second = false;
        for (id, n) in self.graph.nodes.iter().enumerate() {
            let nid = id as NodeId;
            if n.op == Op::Dead || nid == second_id {
                continue;
            }
            for (slot, &inp) in n.inputs.iter().enumerate() {
                if inp == first_id && !crate::ir::is_memory_token_slot(n, slot) {
                    used_outside_second = true;
                    break;
                }
            }
            if used_outside_second {
                break;
            }
        }
        if used_outside_second {
            return false;
        }
        // Only check our own block if no other block reads it (already checked globally above).
        let _ = block_idx;
        true
    }

    fn resolve_inline_load_for_guard_fusion(
        &self,
        load_id: NodeId,
        obj: NodeId,
    ) -> Option<(i32, i32, i32, u8)> {
        let node = self.graph.nodes.get(load_id as usize)?;
        let Op::Load(kind) = node.op else {
            return None;
        };
        let is_ref_load = kind == MemKind::Ref;
        if !matches!(kind, MemKind::Int | MemKind::Long | MemKind::Ref)
            || node.is_volatile_access()
            || self.implicit_throw_plans.contains_key(&load_id)
            || self.getfield == 0
            || cratonvm_types::narrow_oops_enabled()
            || node.input_opt(2) != Some(obj)
            || self.graph.tl_trusted_loads.contains(&load_id)
            || !self.graph.nodes.get(obj as usize).is_some_and(|n| n.ty == IrType::Ref)
        {
            return None;
        }
        let pc = node.bytecode_pc?;
        if is_ref_load
            && (crate::x64::zgc_read_barrier_blocks_inline_fields()
                || self.zgc_fused_gate.is_some()
                || self.graph.referent_load_pcs.contains(&pc)
                || self.graph.no_keepalive_referent_loads.contains(&load_id))
        {
            return None;
        }
        let field_index = node
            .input_opt(3)
            .and_then(|x| self.graph.nodes.get(x as usize))
            .and_then(|n| match n.op {
                Op::Const(v) => i32::try_from(v).ok(),
                _ => None,
            })
            .filter(|&i| i >= 0)?;
        let raw_mode = crate::x64::inline_getfield_enabled();
        let armed_primitive = !is_ref_load
            && crate::x64::zgc_inline_field_loads_gated()
            && !raw_mode
            && crate::x64::guarded_inline_getfield_enabled()
            && crate::x64::zgc_armed_inline_primitive_fields_enabled()
            && crate::x64::trusted_oop_receiver_getfield_enabled();
        let bounds_always_live = (self.ref_store_gates.is_none()
            && self.g1_barrier_addr != 0
            && self.read_bounds_addr != 0)
            || self.gen_bounds_always_live();
        let guarded = crate::x64::guarded_inline_getfield_enabled()
            && if is_ref_load {
                bounds_always_live
            } else {
                self.read_bounds_addr != 0 || armed_primitive
            };
        if !raw_mode && !guarded {
            return None;
        }
        if !raw_mode && !crate::x64::trusted_oop_receiver_getfield_enabled() {
            return None;
        }
        if is_ref_load && !bounds_always_live && !raw_mode {
            return None;
        }
        let row = if self.graph.synthetic_field_access_pcs.contains(&pc) {
            self.graph
                .field_rows
                .get(&load_id)
                .copied()
                .filter(|&(_, is_ref, _)| is_ref == is_ref_load)
                .or_else(|| {
                    let src = *self.graph.field_row_pcs.get(&load_id)?;
                    if self.graph.synthetic_field_access_pcs.contains(&src) {
                        return None;
                    }
                    self.compact_fields.get(&(src, is_ref_load)).copied()
                })
        } else {
            self.compact_fields.get(&(pc, is_ref_load)).copied()
        };
        let (c_off, is_ref, type_tag) = row?;
        if is_ref != is_ref_load {
            return None;
        }
        if is_ref_load {
            if !matches!(type_tag, b'L' | b'[') {
                return None;
            }
        } else if !matches!(type_tag, b'I' | b'J') {
            return None;
        }
        let compact_off = i32::try_from(c_off).ok()?;
        if self
            .block_cse_find_field_load(obj, field_index as u32, node.ty, compact_off, type_tag)
            .is_some()
        {
            return None;
        }
        let legacy_off = if is_ref_load {
            legacy_cell_disp(field_index as usize)
        } else {
            let payload = if type_tag == b'J' {
                FIELD_CELL_PAYLOAD64_OFFSET as i32
            } else {
                FIELD_CELL_PAYLOAD32_OFFSET as i32
            };
            (HEADER_SIZE as i32)
                .checked_add(field_index.checked_mul(SLOT_SIZE as i32)?)?
                .checked_add(payload)?
        };
        Some((field_index, compact_off, legacy_off, type_tag))
    }

    pub(in crate::ir_lower) fn plan_opcost_box_collections_block(
        &self,
        block_idx: usize,
    ) -> BlockBoxCollectionPlan {
        let mut plan = BlockBoxCollectionPlan {
            consumed_firsts: Vec::new(),
            fusions: HashMap::new(),
        };
        let Some(block) = self.schedule.blocks.get(block_idx) else {
            return plan;
        };
        if self.tail_sink.cur || self.mir_mode != MirMode::Off {
            return plan;
        }
        let nodes = &block.nodes;
        let mut i = 0usize;
        while i + 1 < nodes.len() {
            let first_id = nodes[i];
            let first_node = &self.graph.nodes[first_id as usize];
            let is_checkcast_outline = matches!(first_node.op, Op::CheckCast { .. })
                && self.checkcast_site_may_outline(first_id);
            if (!is_checkcast_outline
                && (self.dead_home_clears.contains_key(&first_id)
                    || self.dead_ref_clear_site_for(first_id).is_some()))
                || self.call_throw_plans.contains_key(&first_id)
                || self.catch_arm_wire(block_idx, i, first_id).is_some()
                || self.call_site_may_take_inline_prefix(first_id)
                || self.alloc_site_armed(first_id)
            {
                i += 1;
                continue;
            }
            // Locate the first non-pure node after `first_id`.
            let mut j = i + 1;
            while j < nodes.len() && op_cannot_deopt(&self.graph.nodes[nodes[j] as usize].op) {
                j += 1;
            }
            if j >= nodes.len() {
                break;
            }
            let second_id = nodes[j];
            let second_node = &self.graph.nodes[second_id as usize];
            let second_allow_carry = matches!(
                second_node.op,
                Op::Unbox {
                    op: crate::ir::UnboxOp::IntValue,
                    ..
                }
            ) && self
                .carry_of
                .get(second_id as usize)
                .copied()
                .flatten()
                .is_some_and(|(r, _)| r == RAX)
                && self
                    .tail_carry_of
                    .get(second_id as usize)
                    .copied()
                    .flatten()
                    .is_none();
            if self.dead_home_clears.contains_key(&second_id)
                || self.call_throw_plans.contains_key(&second_id)
                || self.dead_ref_clear_site_for(second_id).is_some()
                || self.catch_arm_wire(block_idx, j, second_id).is_some()
                || self.call_site_may_take_inline_prefix(second_id)
                || self.alloc_site_armed(second_id)
                || (self.carry_names_producer(second_id) && !second_allow_carry)
                || self.carry_names_producer(first_id)
            {
                i += 1;
                continue;
            }

            let mut matched: Option<FusedBoxCollectionKind> = None;
            match first_node.op {
                Op::CheckCast { name_ptr, name_len }
                    if self.reloc_emit_on
                        && Self::ir_gc_point_maps_enabled()
                        && self.deferred_checkcast_tails.len() < 1024
                        && self.checkcast != 0
                        && name_ptr != 0
                        && name_len != 0
                        && !self.lazy_ref_sites.contains_key(&first_id)
                        && !self.lazy_ref_sites.contains_key(&second_id)
                        && self
                            .poll_fp_reloads
                            .get(&(TYPECHECK_FP_RELOAD_KEY | first_id as usize))
                            .is_none_or(|v| v.is_empty())
                        && self.gp_reg_of.get(first_id as usize).copied().flatten().is_none() =>
                {
                    if let Some(obj) = first_node.input_opt(2) {
                        let is_null_const = self
                            .graph
                            .nodes
                            .get(obj as usize)
                            .is_some_and(|n| matches!(n.op, Op::Const(0)));
                        // SAFETY: `Op::CheckCast` carries VM-lifetime constant-pool bytes.
                        let first_ch = unsafe { *(name_ptr as *const u8) };
                        if !is_null_const
                            && first_ch != b'['
                            && !self.home_dropped.get(obj as usize).copied().unwrap_or(false)
                            && !self.is_cold_spill_only(obj)
                        {
                            let result_forwarded = self.first_id_solely_used_by_or_forwarded(
                                block_idx,
                                first_id,
                                second_id,
                            );
                            if let Some(cid) = crate::typecheck_target_for_site(name_ptr as *const u8)
                            {
                                if cid != 0
                                    && (crate::typecheck_target_is_final_class(
                                        name_ptr as *const u8,
                                    ) || self.cha_leaf_classes.contains(&cid))
                                {
                                    if let Op::Unbox {
                                        op: uop @ (crate::ir::UnboxOp::IntValue
                                            | crate::ir::UnboxOp::LongValue),
                                        class_id: u_cid,
                                    } = second_node.op
                                    {
                                        let recv = second_node.input_opt(2).unwrap_or(NO_NODE);
                                        let expects = recv == first_id
                                            || (self.graph.checkcast_value_forwarded.contains(&first_id)
                                                && recv == obj);
                                        if expects && u_cid == cid {
                                            if let Some((compact_off, legacy_off)) =
                                                crate::ir::unbox_offsets(uop, u_cid)
                                            {
                                                let tag = if uop == crate::ir::UnboxOp::LongValue {
                                                    b'J'
                                                } else {
                                                    b'I'
                                                };
                                                matched = Some(
                                                    FusedBoxCollectionKind::CheckCastUnbox {
                                                        cast_id: first_id,
                                                        obj,
                                                        cid,
                                                        name_ptr,
                                                        name_len,
                                                        result_forwarded,
                                                        uop,
                                                        compact_off,
                                                        legacy_off,
                                                        type_tag: tag,
                                                    },
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Op::Guard { bci: guard_bci }
                    if self.deferred_legacy_guard_tails.len() < 1024
                        && !self.implicit_throw_plans.contains_key(&first_id) =>
                {
                    if let Some(cond_id) = first_node.input_opt(1) {
                        if let Some((cid, obj)) = self.fused_guard_exact_class_info(cond_id) {
                            let fused_ok = self
                                .fused_cmp
                                .get(cond_id as usize)
                                .copied()
                                .unwrap_or(false);
                            let not_null_const = !self
                                .graph
                                .nodes
                                .get(obj as usize)
                                .is_some_and(|n| matches!(n.op, Op::Const(0)));
                            if fused_ok && obj != NO_NODE && not_null_const {
                                match second_node.op {
                                    Op::Unbox {
                                        op: uop @ (crate::ir::UnboxOp::IntValue
                                            | crate::ir::UnboxOp::LongValue),
                                        class_id: u_cid,
                                    } if u_cid == cid && second_node.input_opt(2) == Some(obj) => {
                                        if let Some((compact_off, legacy_off)) =
                                            crate::ir::unbox_offsets(uop, u_cid)
                                        {
                                            let tag = if uop == crate::ir::UnboxOp::LongValue {
                                                b'J'
                                            } else {
                                                b'I'
                                            };
                                            matched = Some(FusedBoxCollectionKind::GuardUnbox {
                                                guard_id: first_id,
                                                cond_id,
                                                guard_bci,
                                                obj,
                                                cid,
                                                uop,
                                                compact_off,
                                                legacy_off,
                                                type_tag: tag,
                                            });
                                        }
                                    }
                                    Op::Load(MemKind::Int | MemKind::Long | MemKind::Ref) => {
                                        if let Some((field_index, compact_off, legacy_off, tag)) =
                                            self.resolve_inline_load_for_guard_fusion(
                                                second_id, obj,
                                            )
                                        {
                                            matched = Some(FusedBoxCollectionKind::GuardLoad {
                                                guard_id: first_id,
                                                cond_id,
                                                guard_bci,
                                                obj,
                                                cid,
                                                field_index,
                                                compact_off,
                                                legacy_off,
                                                type_tag: tag,
                                            });
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                _ => {}
            }

            if let Some(kind) = matched {
                let first_obj = match kind {
                    FusedBoxCollectionKind::CheckCastUnbox { obj, .. }
                    | FusedBoxCollectionKind::GuardUnbox { obj, .. }
                    | FusedBoxCollectionKind::GuardLoad { obj, .. } => obj,
                };
                let color = |nid: NodeId| {
                    self.slot_plan
                        .node_color
                        .get(nid as usize)
                        .copied()
                        .flatten()
                };
                let obj_color = color(first_obj);
                let obj_slot = self.planned_slot_off(first_obj).ok();
                let obj_gpr = self.assigned_gpr(first_obj);
                let has_remat = |nid: NodeId| {
                    self.test_guard_cond
                        .get(nid as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|(n, _, _)| n != NO_NODE)
                        || self.extra_dead_add_remats.contains_key(&nid)
                };
                let window_ok = !has_remat(first_id)
                    && !has_remat(second_id)
                    && !(j > i + 1 && (self.carry_names(first_obj) || !self.ls_at.is_empty()))
                    && nodes[i + 1..j].iter().all(|&mid| {
                        let mn = &self.graph.nodes[mid as usize];
                        let reads_first = mn.inputs.contains(&first_id);
                        let clobbers_obj = (obj_color.is_some() && color(mid) == obj_color)
                            || (obj_slot.is_some()
                                && self.planned_slot_off(mid).ok() == obj_slot)
                            || (obj_gpr.is_some() && self.assigned_gpr(mid) == obj_gpr);
                        !reads_first && !clobbers_obj
                    });
                if window_ok {
                    plan.consumed_firsts.push(first_id);
                    plan.fusions.insert(second_id, kind);
                    i = j + 1;
                    continue;
                }
            }
            i += 1;
        }
        plan
    }

    fn build_guard_deopt_point_for_exact_class(
        &mut self,
        guard_id: NodeId,
        cond_id: NodeId,
        raw_bci: usize,
    ) -> (u64, bool, DeoptReason) {
        let exact_guard = self.op_guard_is_exact(guard_id, raw_bci);
        let bci = self.resume_bci(raw_bci);
        let chain = self.splice_chain_for_site(raw_bci);
        let is_chain_point = chain.is_some();
        if !is_chain_point {
            self.refuse_flat_at_chain_only_pc(raw_bci);
        }
        let (point_bci, frame_state) = match chain {
            Some(chain) => (chain.bci, chain),
            None => (bci as u32, self.resolve_frame_state_for_site(bci)),
        };
        if is_chain_point || !self.cur_node_frame_is_at(bci) {
            self.note_flat_transfer(bci, "op_guard", false);
        }
        self.latch_if_site_frame_undefined(is_chain_point, raw_bci, bci);
        let chain_predicate_kind = self
            .graph
            .chain_predicate_guards
            .iter()
            .find(|&&(g, _)| g == guard_id)
            .and_then(|&(_, k)| crate::deopt::PredicateKind::from_u8(k));
        let reason = if is_chain_point && self.graph.class_loading_trap_pcs.contains(&raw_bci) {
            DeoptReason::ClassLoading
        } else if (!is_chain_point
            && bci == raw_bci
            && self.graph.unstable_if_trap_pcs.contains(&raw_bci))
            || (is_chain_point
                && chain_predicate_kind == Some(crate::deopt::PredicateKind::UnstableIf))
        {
            DeoptReason::UnstableIf
        } else {
            DeoptReason::UncommonTrap
        };
        let speculation_id = match self
            .graph
            .predicate_guard_kinds
            .iter()
            .find(|&&(g, _)| g == guard_id)
            .and_then(|&(_, k)| crate::deopt::PredicateKind::from_u8(k))
        {
            Some(kind)
                if !is_chain_point
                    && bci == raw_bci
                    && reason == DeoptReason::UncommonTrap =>
            {
                crate::deopt::predicate_speculation_id(bci as u32, kind)
            }
            _ => crate::deopt::speculation_id(bci as u32, reason),
        };
        let speculation_id = match chain_predicate_kind {
            Some(kind)
                if is_chain_point
                    && matches!(reason, DeoptReason::UncommonTrap | DeoptReason::UnstableIf)
                    && !frame_state.method_key.is_empty() =>
            {
                crate::deopt::chain_predicate_speculation_id(
                    &frame_state.method_key,
                    point_bci,
                    kind,
                )
            }
            _ => speculation_id,
        };
        let point = Box::new(DeoptimizationPoint {
            native_offset: self.buf.pos() as u32,
            bci: point_bci,
            reason,
            action: DeoptAction::Reinterpret,
            speculation_id,
            frame_state,
            semantics: ResumeSemantics::for_reason(reason),
        });
        let point_ptr = point.as_ref() as *const DeoptimizationPoint as u64;
        self.deopt_boxes.push(point);
        if !is_chain_point && bci == raw_bci && !self.graph.trap_causes.is_empty() {
            if let Some(cause) = self.graph.trap_cause_at(raw_bci) {
                if crate::ir::trap_cause_on_point_enabled() {
                    self.trap_cause_points.push((point_ptr, cause.code()));
                }
            }
        }
        if exact_guard {
            self.classified_guard_exits += 1;
        }
        let _ = cond_id;
        (point_ptr, is_chain_point, reason)
    }

    pub(in crate::ir_lower) fn lower_fused_box_collection_node(
        &mut self,
        second_id: NodeId,
        kind: FusedBoxCollectionKind,
    ) {
        let prev_def = self.cur_def.replace(second_id);
        match kind {
            FusedBoxCollectionKind::CheckCastUnbox {
                cast_id,
                obj,
                cid,
                name_ptr,
                name_len,
                result_forwarded,
                uop,
                compact_off,
                legacy_off,
                type_tag,
            } => {
                // Capture CheckCast safepoint metadata while `cur_*` matches `cast_id`.
                self.sync_cur_node_meta(cast_id);
                let sp_live_hi = self.spill_high_water;
                let prev_clear_site = self.dead_ref_clear_site;
                let prev_clear_args = self.dead_ref_clear_site_args;
                self.dead_ref_clear_site = self.dead_ref_clear_site_for(cast_id);
                self.dead_ref_clear_site_args = usize::MAX;
                let was_cast_defined =
                    std::mem::replace(&mut self.defined_nodes[cast_id as usize], false);
                let saved_pending_shadow = std::mem::take(&mut self.pending_shadow);
                let map_start = self.buf.mark();
                self.defer_frame_block_ensure = true;
                if self.dead_ref_clear_stores && self.dead_ref_clear_site.is_some() {
                    self.emit_dead_arg_stage_clears();
                }
                if let Some(offs) = self.dead_home_clears.get(&cast_id).cloned() {
                    self.emit_dead_home_clear_batch(&offs);
                }
                let map = self.emit_safepoint_map(sp_live_hi);
                self.defer_frame_block_ensure = false;
                let map_end = self.buf.pos();
                let slow_map_bytes = self.buf.as_slice()[map_start.len..map_end].to_vec();
                self.buf.rewind_to_mark(map_start);
                self.defined_nodes[cast_id as usize] = was_cast_defined;
                self.dead_ref_clear_site = prev_clear_site;
                self.dead_ref_clear_site_args = prev_clear_args;
                let slow_pending_shadow =
                    std::mem::replace(&mut self.pending_shadow, saved_pending_shadow);
                let ensure_frame_block = !self.frame_block.is_empty() && map.is_some();
                let cast_bci = self.cur_bci;
                let cast_pc = self.cur_node_pc;
                let cast_frame = self.cur_node_frame;
                let (tc_mask, mut ref_reloads) = self.typecheck_kept_ref_reloads(cast_id);
                let obj_slot = self.slot_of_checked(obj).unwrap_or(0);
                let lazy_pairs = self.lazy_ref_pairs_here();
                let obj_is_lazy = lazy_pairs.iter().any(|&(_, h)| h == obj_slot);
                let (cold_reloads, cold_mask) = self.cold_ref_reloads_here(None, &lazy_pairs);
                for (reg, home) in cold_reloads.into_iter().chain(lazy_pairs) {
                    if !ref_reloads.iter().any(|&(r, _)| r == reg) {
                        ref_reloads.push((reg, home));
                    }
                }

                // Switch metadata to `second_id` (`Op::Unbox`) for fast path & NPE.
                self.sync_cur_node_meta(second_id);
                let unbox_bci = self
                    .graph
                    .nodes
                    .get(second_id as usize)
                    .and_then(|n| n.bytecode_pc)
                    .unwrap_or(0);
                let second_node = &self.graph.nodes[second_id as usize];
                let second_ty = second_node.ty;
                let carry_cons = matches!(
                    second_node.op,
                    Op::Unbox {
                        op: crate::ir::UnboxOp::IntValue,
                        ..
                    }
                ) && self
                    .tail_carry_of
                    .get(second_id as usize)
                    .copied()
                    .flatten()
                    .is_none();
                let carry_cons = carry_cons
                    .then(|| {
                        self.carry_of
                            .get(second_id as usize)
                            .copied()
                            .flatten()
                            .and_then(|(r, c)| (r == RAX).then_some(c))
                    })
                    .flatten();
                let slot = self.alloc_slot(second_id);
                let dst = if carry_cons.is_some() {
                    RAX
                } else {
                    self.integer_result_gpr(second_ty, slot).unwrap_or(RAX)
                };
                let base_reg = self.bind_field_receiver(IrType::Ref, obj);
                if obj_is_lazy && obj_slot > 0 {
                    self.gp_store_value(obj, obj_slot, base_reg);
                }
                let cast_slot = if result_forwarded {
                    0
                } else {
                    let s = self.alloc_slot(cast_id);
                    self.gp_store_value(cast_id, s, base_reg);
                    self.defined_nodes[cast_id as usize] = true;
                    s
                };
                let non_null = self.check_elision.null_elided(cast_id)
                    || self.receiver_already_non_null(obj)
                    || self.block_guard_proves_non_null(obj);
                if !non_null {
                    self.emit_field_receiver_test(base_reg);
                    self.emit_deopt_unless(0x85, unbox_bci, DeoptReason::NullCheck);
                }
                crate::CHECKCAST_INLINE_SITES_IR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut slow_patches = Vec::with_capacity(2);
                let compact_proven = self.unbox_compact_proven(obj, cid);
                if !compact_proven {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::GC_FLAGS_BYTE_OFFSET as i64,
                        cratonvm_types::GC_FLAG_COMPACT,
                    );
                    slow_patches.push(self.emit_jcc_rel32(0x84)); // JZ -> cold tail
                } else {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as i64,
                        cratonvm_types::KIND_TAG_BYTE_MASK,
                    );
                    slow_patches.push(self.emit_jcc_rel32(0x85)); // JNZ -> cold tail
                }
                self.emit_cmp_mem32_zero_imm32(base_reg, cid);
                slow_patches.push(self.emit_jcc_rel32(0x85)); // JNE -> cold tail
                if !self.unbox_layout_epoch_proven() && self.emit_layout_epoch_cmp() {
                    self.emit_deopt_unless(0x84, unbox_bci, DeoptReason::ReceiverTypeChanged);
                    self.block_cse_mark_layout_epoch_checked();
                }
                self.emit_compact_prim_field_load_to(type_tag, compact_off, dst, base_reg);
                let resume = self.buf.pos();
                let second_dropped = self
                    .home_dropped
                    .get(second_id as usize)
                    .copied()
                    .unwrap_or(false);
                if !(carry_cons.is_some() && second_dropped) {
                    self.publish_integer_result(dst, slot);
                }
                if let Some(cons) = carry_cons {
                    self.live_carry = Some((second_id, cons, RAX, self.buf.pos()));
                }

                self.note_receiver_non_null(obj);
                if !self.checkcast_null_or_exact_proven.contains(&(cast_id, cid)) {
                    self.checkcast_null_or_exact_proven.push((cast_id, cid));
                }
                if !self.checkcast_null_or_exact_proven.contains(&(obj, cid)) {
                    self.checkcast_null_or_exact_proven.push((obj, cid));
                }
                if crate::ir::ir_unbox_guard_cse_enabled() {
                    if !self.unbox_class_proven.contains(&(cast_id, cid)) {
                        self.unbox_class_proven.push((cast_id, cid));
                    }
                    if !self.unbox_class_proven.contains(&(obj, cid)) {
                        self.unbox_class_proven.push((obj, cid));
                    }
                }
                self.pending_getfield_kept_ref_regs = Some(cold_mask | tc_mask);
                self.deferred_checkcast_tails.push(DeferredCheckCastTail {
                    slow: slow_patches,
                    slow_map_bytes,
                    ensure_frame_block,
                    map,
                    pending_shadow: slow_pending_shadow,
                    slot: cast_slot,
                    result_forwarded,
                    obj_slot,
                    name_ptr,
                    name_len: if cid != 0 && self.checkcast_with_target != 0 {
                        (((cid as u64) << 32) | (name_len as u64)) as usize
                    } else {
                        name_len
                    },
                    helper: if cid != 0 && self.checkcast_with_target != 0 {
                        self.checkcast_with_target
                    } else {
                        self.checkcast
                    },
                    resume,
                    exit_bci: self.resume_bci(cast_bci),
                    node_pc: cast_pc,
                    site_bci: cast_bci,
                    site_frame: cast_frame,
                    ref_reloads,
                    box_unbox: Some(DeferredBoxUnboxAfterCast {
                        compact_off,
                        legacy_off,
                        type_tag,
                        dst,
                    }),
                });
                let _ = uop;
            }
            FusedBoxCollectionKind::GuardUnbox {
                guard_id,
                cond_id,
                guard_bci,
                obj,
                cid,
                uop: _,
                compact_off,
                legacy_off,
                type_tag,
            } => {
                self.sync_cur_node_meta(guard_id);
                let (point_ptr, is_chain_point, reason) =
                    self.build_guard_deopt_point_for_exact_class(guard_id, cond_id, guard_bci);
                let never_passes =
                    self.guard_is_failure_only(cond_id, self.resume_bci(guard_bci), guard_bci);

                self.sync_cur_node_meta(second_id);
                let unbox_bci = self
                    .graph
                    .nodes
                    .get(second_id as usize)
                    .and_then(|n| n.bytecode_pc)
                    .unwrap_or(guard_bci);
                let second_node = &self.graph.nodes[second_id as usize];
                let second_ty = second_node.ty;
                let carry_cons = matches!(
                    second_node.op,
                    Op::Unbox {
                        op: crate::ir::UnboxOp::IntValue,
                        ..
                    }
                ) && self
                    .tail_carry_of
                    .get(second_id as usize)
                    .copied()
                    .flatten()
                    .is_none();
                let carry_cons = carry_cons
                    .then(|| {
                        self.carry_of
                            .get(second_id as usize)
                            .copied()
                            .flatten()
                            .and_then(|(r, c)| (r == RAX).then_some(c))
                    })
                    .flatten();
                let slot = self.alloc_slot(second_id);
                let dst = if carry_cons.is_some() {
                    RAX
                } else {
                    self.integer_result_gpr(second_ty, slot).unwrap_or(RAX)
                };
                let base_reg = self.bind_field_receiver(IrType::Ref, obj);
                if !self.receiver_already_non_null(obj) {
                    self.emit_field_receiver_test(base_reg);
                    self.emit_deopt_jcc_to_pad(0x84, point_ptr);
                }
                let compact_proven = self.unbox_compact_proven(obj, cid);
                let mut legacy_slow = Vec::new();
                if !compact_proven {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::GC_FLAGS_BYTE_OFFSET as i64,
                        cratonvm_types::GC_FLAG_COMPACT,
                    );
                    legacy_slow.push(self.emit_jcc_rel32(0x84)); // JZ -> legacy tail
                } else {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as i64,
                        cratonvm_types::KIND_TAG_BYTE_MASK,
                    );
                    self.emit_deopt_jcc_to_pad(0x85, point_ptr);
                }
                self.emit_cmp_mem32_zero_imm32(base_reg, cid);
                self.emit_deopt_jcc_to_pad(0x85, point_ptr);
                self.emit_forced_guard_deopt(point_ptr, is_chain_point, never_passes, reason);
                if !self.unbox_layout_epoch_proven() && self.emit_layout_epoch_cmp() {
                    self.emit_deopt_unless(0x84, unbox_bci, DeoptReason::ReceiverTypeChanged);
                    self.block_cse_mark_layout_epoch_checked();
                }
                self.emit_compact_prim_field_load_to(type_tag, compact_off, dst, base_reg);
                let resume = self.buf.pos();
                let second_dropped = self
                    .home_dropped
                    .get(second_id as usize)
                    .copied()
                    .unwrap_or(false);
                if !(carry_cons.is_some() && second_dropped) {
                    self.publish_integer_result(dst, slot);
                }
                if let Some(cons) = carry_cons {
                    self.live_carry = Some((second_id, cons, RAX, self.buf.pos()));
                }

                self.note_fused_exact_class_guard_proven(obj, cid);
                self.pending_getfield_kept_ref_regs = Some(!0u16);
                if !legacy_slow.is_empty() {
                    self.deferred_legacy_guard_tails
                        .push(DeferredLegacyGuardTail {
                            slow: legacy_slow,
                            base_reg,
                            class_id: cid,
                            guard_point_ptr: point_ptr,
                            field_index: None,
                            legacy_off,
                            type_tag,
                            dst,
                            resume,
                        });
                }
            }
            FusedBoxCollectionKind::GuardLoad {
                guard_id,
                cond_id,
                guard_bci,
                obj,
                cid,
                field_index,
                compact_off,
                legacy_off,
                type_tag,
            } => {
                self.sync_cur_node_meta(guard_id);
                let (point_ptr, is_chain_point, reason) =
                    self.build_guard_deopt_point_for_exact_class(guard_id, cond_id, guard_bci);
                let never_passes =
                    self.guard_is_failure_only(cond_id, self.resume_bci(guard_bci), guard_bci);

                self.sync_cur_node_meta(second_id);
                let load_bci = self
                    .graph
                    .nodes
                    .get(second_id as usize)
                    .and_then(|n| n.bytecode_pc)
                    .unwrap_or(guard_bci);
                let second_ty = self.graph.nodes[second_id as usize].ty;
                let is_ref = matches!(type_tag, b'L' | b'[');
                let slot = self.alloc_slot(second_id);
                let base_reg = self.bind_field_receiver(IrType::Ref, obj);
                let direct_result = if is_ref {
                    self.ref_residency_on
                        .then(|| self.reference_result_gpr(slot))
                        .flatten()
                        .filter(|&d| d != base_reg && self.assigned_gpr(obj) != Some(d))
                } else {
                    self.integer_result_gpr(second_ty, slot)
                        .filter(|&d| d != base_reg && self.assigned_gpr(obj) != Some(d))
                };
                let dst = direct_result.unwrap_or(RAX);
                if !self.receiver_already_non_null(obj) {
                    self.emit_field_receiver_test(base_reg);
                    self.emit_deopt_jcc_to_pad(0x84, point_ptr);
                }
                let compact_proven = self.unbox_compact_proven(obj, cid)
                    || (self.unbox_layout_epoch_proven()
                        && self.opcost_compact_latch_proven_here(
                            self.field_proof_block(),
                            Some(second_id),
                        ));
                let legacy_patch = if !compact_proven {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::GC_FLAGS_BYTE_OFFSET as i64,
                        cratonvm_types::GC_FLAG_COMPACT,
                    );
                    Some(self.emit_jcc_rel32(0x84)) // JZ -> legacy tail
                } else {
                    self.emit_test_mem8_imm(
                        base_reg,
                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as i64,
                        cratonvm_types::KIND_TAG_BYTE_MASK,
                    );
                    self.emit_deopt_jcc_to_pad(0x85, point_ptr);
                    None
                };
                self.emit_cmp_mem32_zero_imm32(base_reg, cid);
                self.emit_deopt_jcc_to_pad(0x85, point_ptr);
                self.emit_forced_guard_deopt(point_ptr, is_chain_point, never_passes, reason);
                if !self.unbox_layout_epoch_proven() && !self.block_cse_layout_epoch_checked() {
                    if self.emit_layout_epoch_cmp() {
                        self.emit_deopt_unless(0x84, load_bci, DeoptReason::ReceiverTypeChanged);
                        self.block_cse_mark_layout_epoch_checked();
                    }
                }
                if is_ref {
                    let mut no_slow = Vec::new();
                    let _ = self.emit_compact_reference_field_load(
                        base_reg,
                        compact_off,
                        None,
                        &mut no_slow,
                        dst,
                    );
                    debug_assert!(no_slow.is_empty());
                } else {
                    self.emit_compact_prim_field_load_to(type_tag, compact_off, dst, base_reg);
                }
                let resume = self.buf.pos();
                if let Some(d) = direct_result {
                    self.publish_integer_result(d, slot);
                    if is_ref && !self.cur_def_home_dropped() {
                        self.ref_def_home_stores += 1;
                    }
                } else {
                    self.store_rax(slot);
                }

                self.note_fused_exact_class_guard_proven_opt(obj, cid, compact_proven);
                self.block_cse_record_field_load(
                    obj,
                    field_index as u32,
                    second_ty,
                    compact_off,
                    type_tag,
                    false,
                );
                self.pending_getfield_kept_ref_regs = Some(!0u16);
                if let Some(patch) = legacy_patch {
                    self.deferred_legacy_guard_tails
                        .push(DeferredLegacyGuardTail {
                            slow: vec![patch],
                            base_reg,
                            class_id: cid,
                            guard_point_ptr: point_ptr,
                            field_index: Some(field_index),
                            legacy_off,
                            type_tag,
                            dst,
                            resume,
                        });
                }
            }
        }
        self.cur_def = prev_def;
    }

    pub(in crate::ir_lower) fn emit_deferred_box_unbox_tail_read(
        &mut self,
        bu: DeferredBoxUnboxAfterCast,
    ) {
        self.emit_test_mem8_imm(
            RAX,
            cratonvm_types::GC_FLAGS_BYTE_OFFSET as i64,
            cratonvm_types::GC_FLAG_COMPACT,
        );
        let to_legacy = self.emit_jcc_rel32(0x84);
        self.emit_compact_prim_field_load_to(bu.type_tag, bu.compact_off, bu.dst, RAX);
        let to_done = self.emit_jmp_rel32();
        self.patch_rel32_to_here(to_legacy);
        self.emit_compact_prim_field_load_to(bu.type_tag, bu.legacy_off, bu.dst, RAX);
        self.patch_rel32_to_here(to_done);
    }

    pub(in crate::ir_lower) fn emit_deferred_legacy_guard_tails(&mut self) {
        let tails = std::mem::take(&mut self.deferred_legacy_guard_tails);
        for tail in tails {
            for p in tail.slow {
                self.patch_rel32_to_here(p);
            }
            self.emit_test_mem8_imm(
                tail.base_reg,
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as i64,
                cratonvm_types::KIND_TAG_BYTE_MASK,
            );
            self.emit_deopt_jcc_to_pad(0x85, tail.guard_point_ptr);
            self.emit_cmp_mem32_zero_imm32(tail.base_reg, tail.class_id);
            self.emit_deopt_jcc_to_pad(0x85, tail.guard_point_ptr);
            if let Some(fidx) = tail.field_index {
                self.emit_legacy_slot_count_check(tail.base_reg, fidx);
                self.emit_deopt_jcc_to_pad(0x86, tail.guard_point_ptr);
            }
            if matches!(tail.type_tag, b'L' | b'[') {
                use crate::x64::isel::{Mem, Op as MachineOp, Operand, Req, Ty};
                self.emit_field_instruction(Req::new(
                    MachineOp::Cmp,
                    Ty::I32,
                    Operand::Mem(Mem::base_disp32(
                        tail.base_reg,
                        i64::from(tail.legacy_off)
                            + cratonvm_types::FIELD_CELL_TAG_OFFSET as i64,
                    )),
                    Operand::Imm(cratonvm_types::FIELD_CELL_TAG_OBJECT as i64),
                ));
                self.emit_deopt_jcc_to_pad(0x85, tail.guard_point_ptr);
                self.emit_compact_prim_field_load_to(
                    b'J',
                    tail.legacy_off + cratonvm_types::FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    tail.dst,
                    tail.base_reg,
                );
            } else {
                self.emit_compact_prim_field_load_to(
                    tail.type_tag,
                    tail.legacy_off,
                    tail.dst,
                    tail.base_reg,
                );
            }
            let jmp = self.emit_jmp_rel32();
            self.patch_rel32_to_target(jmp, tail.resume);
        }
    }
}
