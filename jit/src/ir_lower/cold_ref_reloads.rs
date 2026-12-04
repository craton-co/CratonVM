// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Cold-helper register reloads and receiver-mirror helpers for `ir_lower`.

use super::*;

/// Ops whose lowering guarantees `RDX` is untouched on every fall-through path
/// (except `Op::Load` when [`Lowerer::emit_receiver_align_and_containment_at`]
/// runs, which clears `rdx_ref_mirror` explicitly).
pub(in crate::ir_lower) fn op_preserves_rdx_ref_mirror(op: &Op) -> bool {
    matches!(
        op,
        Op::Load(_)
            | Op::Const(_)
            | Op::Add
            | Op::Sub
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Neg
            | Op::I2L
            | Op::L2I
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Cmp(_)
            | Op::Guard { .. }
            | Op::Phi
            | Op::Start
            | Op::Proj(_)
            | Op::Merge
            | Op::Region
            | Op::Dead
            | Op::KeepAlive
    )
}

impl<'a> Lowerer<'a> {
    /// Collect `(reg, home_offset)` for every live, non-lazy, frame-homed
    /// `Ref` GPR in `IR_LOWER_LS_GPRS` (plus live `R8`/`R9` caller-saved values
    /// and `rdx_ref_mirror` when `include_caller_saved_r8_r9` is set).
    pub(in crate::ir_lower) fn collect_cold_gpr_reloads(
        &self,
        exclude_reg: Option<u8>,
        include_caller_saved_r8_r9: bool,
    ) -> Vec<(u8, i16)> {
        let mut reloads = Vec::new();
        let lazy_here = |owner: NodeId| {
            self.cur_def.is_some_and(|d| {
                self.lazy_ref_sites
                    .get(&d)
                    .is_some_and(|list| list.contains(&owner))
            })
        };
        if self.ref_residency_on {
            for &reg in IR_LOWER_LS_GPRS {
                if exclude_reg == Some(reg) {
                    continue;
                }
                let Some(owner) = self.gp_reg_owner.get(reg as usize).copied().flatten() else {
                    continue;
                };
                let Some(node) = self.graph.nodes.get(owner as usize) else {
                    continue;
                };
                if node.ty != IrType::Ref
                    || !self
                        .defined_nodes
                        .get(owner as usize)
                        .copied()
                        .unwrap_or(false)
                    || !self
                        .gp_reg_live
                        .get(owner as usize)
                        .copied()
                        .unwrap_or(false)
                    || self
                        .home_dropped
                        .get(owner as usize)
                        .copied()
                        .unwrap_or(false)
                    || self
                        .lazy_ref_home
                        .get(owner as usize)
                        .copied()
                        .unwrap_or(false)
                    || self.is_cold_spill_only(owner)
                    || lazy_here(owner)
                {
                    continue;
                }
                let Some(home) = self.home_offset_of(owner) else {
                    continue;
                };
                if let Ok(home16) = i16::try_from(home) {
                    if home16 > 0 {
                        reloads.push((reg, home16));
                    }
                }
            }
        }
        if include_caller_saved_r8_r9 {
            if self.ls_caller_saved_on {
                for reg in [R8, R9] {
                    if exclude_reg == Some(reg) || reloads.iter().any(|&(r, _)| r == reg) {
                        continue;
                    }
                    let Some(owner) = self.gp_reg_owner.get(reg as usize).copied().flatten() else {
                        continue;
                    };
                    let Some(node) = self.graph.nodes.get(owner as usize) else {
                        continue;
                    };
                    if !matches!(node.ty, IrType::Int | IrType::Long)
                        || !self
                            .defined_nodes
                            .get(owner as usize)
                            .copied()
                            .unwrap_or(false)
                        || !self
                            .gp_reg_live
                            .get(owner as usize)
                            .copied()
                            .unwrap_or(false)
                        || self
                            .home_dropped
                            .get(owner as usize)
                            .copied()
                            .unwrap_or(false)
                        || self.is_cold_spill_only(owner)
                        || lazy_here(owner)
                    {
                        continue;
                    }
                    let Some(home) = self.home_offset_of(owner) else {
                        continue;
                    };
                    if let Ok(home16) = i16::try_from(home) {
                        if home16 > 0 {
                            reloads.push((reg, home16));
                        }
                    }
                }
            }
            if let Some((base, off)) = self.rdx_ref_mirror {
                if exclude_reg != Some(RDX)
                    && !reloads.iter().any(|&(r, _)| r == RDX)
                    && !self.home_dropped.get(base as usize).copied().unwrap_or(false)
                    && !self.is_cold_spill_only(base)
                {
                    if let Ok(home16) = i16::try_from(off) {
                        if home16 > 0 {
                            reloads.push((RDX, home16));
                        }
                    }
                }
            }
        }
        reloads
    }

    /// Like `cold_ref_reloads_here`, plus live caller-saved `R8`/`R9` and `RDX`
    /// mirror reloads needed around deferred `Op::Load` cold helper tails.
    pub(in crate::ir_lower) fn collect_cold_getfield_reloads(
        &self,
        exclude_reg: Option<u8>,
        lazy_spills: &[(u8, i32)],
    ) -> (Vec<(u8, i32)>, u16) {
        let (mut cold_ref_reloads, kept_mask) =
            self.cold_ref_reloads_here(exclude_reg, lazy_spills);
        for (reg, home16) in self.collect_cold_gpr_reloads(exclude_reg, true) {
            if !IR_LOWER_LS_GPRS.contains(&reg)
                && !cold_ref_reloads.iter().any(|&(r, _)| r == reg)
                && !lazy_spills.iter().any(|&(r, _)| r == reg)
            {
                cold_ref_reloads.push((reg, i32::from(home16)));
            }
        }
        (cold_ref_reloads, kept_mask)
    }

    /// Emit raw `MOV reg, [rbp - home]` reloads on a cold helper return path.
    /// Preserves RAX and flags, and never participates in `home_reload_forwards`.
    pub(in crate::ir_lower) fn emit_cold_gpr_reloads(&mut self, reloads: &[(u8, i16)]) {
        for &(reg, home) in reloads {
            let mut prefix = 0x48u8;
            if reg >= 8 {
                prefix |= 0x04;
            }
            self.buf.emit_byte(prefix);
            self.buf.emit_byte(0x8B);
            self.emit_rbp_modrm_disp(reg, i32::from(home));
        }
    }

    /// Convenience helper for inline slow paths: collect and emit cold reloads now.
    pub(in crate::ir_lower) fn emit_cold_gpr_reloads_all(
        &mut self,
        include_caller_saved_r8_r9: bool,
    ) {
        let reloads = self.collect_cold_gpr_reloads(None, include_caller_saved_r8_r9);
        self.emit_cold_gpr_reloads(&reloads);
    }

    /// Invalidate only `R10` and `R11` caller-saved residency before an `Op::Load`,
    /// keeping `R8`/`R9` live across the inline fast path (cold helper paths
    /// reload live `R8`/`R9` owners via [`Self::collect_cold_gpr_reloads`]).
    pub(in crate::ir_lower) fn invalidate_caller_saved_r10_r11(&mut self) {
        if !self.ls_caller_saved_on {
            return;
        }
        for r in [R10, R11] {
            let owner = self.gp_reg_owner.get_mut(r as usize).and_then(Option::take);
            if let Some(owner) = owner {
                if let Some(cell) = self.gp_reg_live.get_mut(owner as usize) {
                    *cell = false;
                }
            }
        }
    }

    /// Load an array index into `reg`, handling fused `(x & mask)` nodes whose
    /// home store was elided by `plan_fused_index_ands`.
    pub(in crate::ir_lower) fn gp_load_index_to(&mut self, reg: u8, id: NodeId) {
        if let Some((x, mask)) = self.fused_index_and.get(id as usize).copied().flatten() {
            if self.graph.nodes.get(x as usize).is_some_and(|xn| xn.op == Op::Xor) {
                if let Some((h, s)) = self.fused_index_add.get(x as usize).copied().flatten() {
                    self.emit_spread_and_index(reg, h, s as u8, mask as NodeId, reg == RCX);
                    if reg == RCX {
                        self.note_rcx_written();
                        self.index_zx_at = Some(self.buf.pos());
                    }
                    return;
                }
            }
            self.gp_load_value(reg, x);
            if reg >= 8 {
                self.buf.emit_byte(0x41);
            }
            if let Ok(imm8) = i8::try_from(mask as i32) {
                self.buf.emit(&[0x83, 0xE0 | (reg & 7), imm8 as u8]);
            } else {
                self.buf.emit(&[0x81, 0xE0 | (reg & 7)]);
                self.buf.emit(&mask.to_le_bytes());
            }
            return;
        }
        if let Some((a, b)) = self.fused_index_reg_and.get(id as usize).copied().flatten() {
            match (self.resident_gpr(a), self.resident_gpr(b)) {
                (Some(ra), Some(rb)) => {
                    self.emit_reg_and32_to(reg, ra, rb);
                    return;
                }
                (None, Some(rb)) | (Some(rb), None) if reg != rb && rb != RAX => {
                    let carried = if self.resident_gpr(a).is_none() { a } else { b };
                    let is_carried = matches!(self.tail_carry, Some((p, ..)) if p == carried)
                        || matches!(self.live_carry, Some((p, _, RAX, _)) if p == carried);
                    if is_carried {
                        self.gp_load_value(RAX, carried);
                        self.emit_reg_and32_to(reg, RAX, rb);
                        return;
                    }
                    self.gp_load_index_to(reg, carried);
                    self.emit_reg_and32_to(reg, reg, rb);
                    return;
                }
                _ => {}
            }
        }
        self.gp_load_value(reg, id);
    }

    /// Load an array index into `reg` zero-extended to 64 bits via a 32-bit
    /// load/move when not carried. Returns `true` if `reg`'s high 32 bits are
    /// guaranteed zero after this call.
    pub(in crate::ir_lower) fn gp_load_index_32_to(&mut self, reg: u8, id: NodeId) -> bool {
        if let Some((x, mask)) = self.fused_index_and.get(id as usize).copied().flatten() {
            if self.graph.nodes.get(x as usize).is_some_and(|xn| xn.op == Op::Xor) {
                if let Some((h, s)) = self.fused_index_add.get(x as usize).copied().flatten() {
                    self.emit_spread_and_index(reg, h, s as u8, mask as NodeId, reg == RCX);
                    if reg == RCX {
                        self.note_rcx_written();
                        self.index_zx_at = Some(self.buf.pos());
                    }
                    return true;
                }
            }
            self.gp_load_value(reg, x);
            if reg >= 8 {
                self.buf.emit_byte(0x41);
            }
            if let Ok(imm8) = i8::try_from(mask as i32) {
                self.buf.emit(&[0x83, 0xE0 | (reg & 7), imm8 as u8]);
            } else {
                self.buf.emit(&[0x81, 0xE0 | (reg & 7)]);
                self.buf.emit(&mask.to_le_bytes());
            }
            return true;
        }
        if let Some((a, b)) = self.fused_index_reg_and.get(id as usize).copied().flatten() {
            match (self.resident_gpr(a), self.resident_gpr(b)) {
                (Some(ra), Some(rb)) => {
                    self.emit_reg_and32_to(reg, ra, rb);
                    return true;
                }
                (None, Some(rb)) | (Some(rb), None) if reg != rb && rb != RAX => {
                    let carried = if self.resident_gpr(a).is_none() { a } else { b };
                    let is_carried = matches!(self.tail_carry, Some((p, ..)) if p == carried)
                        || matches!(self.live_carry, Some((p, _, RAX, _)) if p == carried);
                    if is_carried {
                        self.gp_load_value(RAX, carried);
                        self.emit_reg_and32_to(reg, RAX, rb);
                        return true;
                    }
                    self.gp_load_index_to(reg, carried);
                    self.emit_reg_and32_to(reg, reg, rb);
                    return true;
                }
                _ => {}
            }
        }
        let carried = matches!(self.live_carry, Some((prod, ..)) if prod == id)
            || matches!(self.deferred_rcx, Some((prod, ..)) if prod == id)
            || matches!(self.tail_carry, Some((prod, ..)) if prod == id);
        if carried {
            self.gp_load_value(reg, id);
            return self.index_known_nonneg_i32_masked(id);
        }
        if self.const_imm_on {
            if let Some(Op::Const(val)) = self.graph.nodes.get(id as usize).map(|n| &n.op) {
                if reg >= 8 {
                    self.buf.emit_byte(0x41);
                }
                self.buf.emit_byte(0xB8 + (reg & 7));
                self.buf.emit(&(*val as u32).to_le_bytes());
                return true;
            }
        }
        match self.resident_gpr(id) {
            Some(src) => {
                if src == reg && self.index_known_nonneg_i32_masked(id) {
                    return true;
                }
                let rex = 0x40
                    | if src >= 8 { 0x04 } else { 0 }
                    | if reg >= 8 { 0x01 } else { 0 };
                if rex != 0x40 {
                    self.buf.emit_byte(rex);
                }
                self.buf
                    .emit(&[0x89, 0xC0 | ((src & 7) << 3) | (reg & 7)]);
            }
            None => {
                let off = self.slot_of(id);
                if reg >= 8 {
                    self.buf.emit_byte(0x44);
                }
                self.buf.emit_byte(0x8B);
                self.emit_rbp_modrm_disp(reg, off);
            }
        }
        true
    }

    /// True if `base` can safely use `RDX` as a block-local receiver mirror
    /// across multiple `Op::Load`s (no containment check will clobber `RDX`,
    /// `base` has a live home, and another node in this block reads `base`
    /// before `RDX` is clobbered). Returns `base`'s frame offset.
    pub(in crate::ir_lower) fn can_bind_rdx_ref_mirror(&self, base: NodeId) -> Option<i32> {
        if !(self.reg_alloc_on || self.operand_in_place_on)
            || self.mir_mode != MirMode::Off
            || self.carry_names(base)
            || self.tail_carry.is_some_and(|(p, _, _)| p == base)
        {
            return None;
        }
        let bnode = self.graph.nodes.get(base as usize)?;
        if bnode.ty != IrType::Ref
            || (!crate::x64::trusted_oop_receiver_getfield_enabled()
                && !self.receiver_already_guarded(base))
        {
            return None;
        }
        if let Some(off) = self.home_offset_of(base) {
            if self.rdx_ref_mirror == Some((base, off)) {
                return Some(off);
            }
        }
        if self
            .home_dropped
            .get(base as usize)
            .copied()
            .unwrap_or(true)
            || self
                .lazy_ref_home
                .get(base as usize)
                .copied()
                .unwrap_or(false)
            || self.is_cold_spill_only(base)
        {
            return None;
        }
        let off = self.home_offset_of(base)?;
        let cur = self.cur_def?;
        let block = self.schedule.blocks.get(self.cur_lower_block)?;
        let pos = block.nodes.iter().position(|&nid| nid == cur)?;
        let cur_is_guard_with_rax_mirror = self
            .graph
            .nodes
            .get(cur as usize)
            .is_some_and(|cn| matches!(cn.op, Op::Guard { .. }))
            && self.is_rax_home_mirror_at_pos(base);
        let mut later_uses = 0usize;
        let mut first_use_offset: Option<usize> = None;
        let mut first_use_is_non_volatile_load = false;
        for (idx, &later) in block.nodes[pos + 1..].iter().enumerate() {
            let Some(ln) = self.graph.nodes.get(later as usize) else {
                break;
            };
            if !op_preserves_rdx_ref_mirror(&ln.op) {
                break;
            }
            if ln.inputs.contains(&base) {
                later_uses += 1;
                if first_use_offset.is_none() {
                    first_use_offset = Some(idx);
                    first_use_is_non_volatile_load =
                        matches!(ln.op, Op::Load(_)) && !ln.is_volatile_access();
                }
            }
        }
        if cur_is_guard_with_rax_mirror
            && later_uses == 1
            && first_use_offset == Some(0)
            && first_use_is_non_volatile_load
        {
            return None;
        }
        (later_uses > 0).then_some(off)
    }

    fn tail_carry_ref_guard_producer_ok(&self, prod: NodeId) -> bool {
        let i = prod as usize;
        let Some(pn) = self.graph.nodes.get(i) else {
            return false;
        };
        if pn.ty != IrType::Ref
            || !self.ref_residency_on
            || pn.is_volatile_access()
            || !self.ref_node_never_runs_gc(prod)
            || cratonvm_types::narrow_oops_enabled()
            || crate::x64::zgc_read_barrier_blocks_inline_fields()
            || self.zgc_plain_read_barrier_active()
            || self.implicit_throw_plans.contains_key(&prod)
        {
            return false;
        }
        let op_ok = match pn.op {
            Op::Load(MemKind::Ref) => {
                !self.graph.no_keepalive_referent_loads.contains(&prod)
                    && pn.bytecode_pc.is_some_and(|pc| {
                        !self.graph.referent_load_pcs.contains(&pc)
                            && self.getfield_no_keepalive_bit(pc) == 0
                    })
            }
            Op::ArrayLoad(MemKind::Ref) => !crate::x64::zgc_ref_element_load_calls_helper(),
            _ => false,
        };
        op_ok
            && self.use_count.get(i).copied() == Some(1)
            && !self.home_dropped.get(i).copied().unwrap_or(false)
            && self.carry_of.get(i).copied().flatten().is_none()
            && !self.carry_deferred.get(i).copied().unwrap_or(false)
            && self.assigned_gpr(prod).is_none()
            && self.assigned_xmm(prod).is_none()
            && !self.ls_managed.get(i).copied().unwrap_or(false)
            && !self.phi_coalesced_src.get(i).copied().unwrap_or(false)
            && !self.deopt_named.get(i).copied().unwrap_or(true)
            && !self.deopt_named_reachable.get(i).copied().unwrap_or(true)
            && !self.elide_reach.get(i).copied().unwrap_or(true)
            && !self.elide_held.get(i).copied().unwrap_or(true)
            && !self.elide_excluded.get(i).copied().unwrap_or(true)
    }

    pub(in crate::ir_lower) fn tail_carry_guard_cmp_pair(
        &self,
        block_nodes: &[NodeId],
        w: usize,
        existing: &[(NodeId, NodeId)],
    ) -> Option<(NodeId, NodeId)> {
        if w < 2 {
            return None;
        }
        let cons = block_nodes[w];
        let cmp = block_nodes[w - 1];
        let prod = block_nodes[w - 2];
        let cons_node = self.graph.nodes.get(cons as usize)?;
        let cmp_node = self.graph.nodes.get(cmp as usize)?;
        if !matches!(cons_node.op, Op::Guard { .. })
            || cons_node.inputs.get(1) != Some(&cmp)
            || self.implicit_throw_plans.contains_key(&cons)
            || self.dead_home_clears.contains_key(&cons)
            || self.check_elision.guard_elided(cons)
            || self.guard_bounds_elided.contains(&cons)
            || crate::ir_lower::guard_const_true_cannot_trap(self.graph, cons_node)
            || self.guard_unsigned_lt.contains_key(&cons)
        {
            return None;
        }
        if !matches!(cmp_node.op, Op::Cmp(_))
            || cmp_node.inputs.len() != 2
            || cmp_node.inputs[0] != prod
            || self.use_count.get(cmp as usize).copied() != Some(1)
            || !self.fused_cmp.get(cmp as usize).copied().unwrap_or(false)
            || !self.opcost_node_emits_nothing_at_def(cmp)
            || self.dead_home_clears.contains_key(&cmp)
            || self.test_guard_cond.get(cmp as usize).copied().flatten().is_some()
            || self.fused_guard_exact_class_branch_info(cmp).is_some()
            || self.fused_guard_class_init_test(cmp).is_some()
        {
            return None;
        }
        let other = cmp_node.inputs[1];
        if other == prod
            || self.carry_names(other)
            || existing.iter().any(|&(p, _)| p == other)
        {
            return None;
        }
        if self.tail_carry_producer_ok(prod) || self.tail_carry_ref_guard_producer_ok(prod) {
            Some((prod, cons))
        } else {
            None
        }
    }

    fn rdx_unspilled_load_is_proven_inline(&self, uid: NodeId, ln: &Node) -> bool {
        let Op::Load(_) = ln.op else {
            return false;
        };
        if ln.is_volatile_access()
            || self.implicit_throw_plans.contains_key(&uid)
            || self.lazy_ref_sites.contains_key(&uid)
            || ln.input_opt(2).is_none()
            || self.graph.no_keepalive_referent_loads.contains(&uid)
        {
            return false;
        }
        let Some(pc) = ln.bytecode_pc else {
            return false;
        };
        let rpc = self.resume_bci(pc);
        if self.graph.referent_load_pcs.contains(&pc)
            || self.getfield_no_keepalive_bit(pc) != 0
            || !self
                .graph
                .proven_compact_withdrawn_pcs
                .as_ref()
                .is_some_and(|w| !w.contains(&pc) && !w.contains(&rpc))
        {
            return false;
        }
        let Some(fi_nid) = ln.input_opt(3) else {
            return false;
        };
        if !matches!(
            self.graph.nodes.get(fi_nid as usize).map(|n| &n.op),
            Some(Op::Const(v)) if i32::try_from(*v).is_ok()
        ) {
            return false;
        }
        let ref_node = ln.ty == IrType::Ref;
        let row = if self.graph.synthetic_field_access_pcs.contains(&pc) {
            self.graph
                .field_rows
                .get(&uid)
                .copied()
                .filter(|&(_, is_ref, _)| is_ref == ref_node)
                .or_else(|| {
                    let src = *self.graph.field_row_pcs.get(&uid)?;
                    (!self.graph.synthetic_field_access_pcs.contains(&src))
                        .then(|| self.compact_fields.get(&(src, ref_node)).copied())
                        .flatten()
                })
        } else {
            self.compact_fields.get(&(pc, ref_node)).copied()
        };
        let Some((_, c_is_ref, tag)) = row else {
            return false;
        };
        let ref_tag = matches!(tag, b'L' | b'[');
        if ref_tag != ref_node || c_is_ref != ref_tag {
            return false;
        }
        ref_node
            || matches!(
                (tag, ln.ty),
                (b'I' | b'Z' | b'B' | b'C' | b'S', IrType::Int)
                    | (b'J', IrType::Long)
                    | (b'D', IrType::Double)
                    | (b'F', IrType::Float)
            )
    }

    /// True if an unnamed block-local `Op::ArrayLoad(MemKind::Ref)` can load
    /// straight into `RDX` (`rdx_ref_mirror`) and drop its own home store,
    /// consumed in-block only by a compact-proving `Guard(ExactClassIs)` and
    /// inline `Op::Load`s with no slow path or reachable deopt naming it.
    pub(in crate::ir_lower) fn can_bind_unspilled_rdx_ref_array_load(&self, id: NodeId) -> bool {
        let bounds_always_live = (self.ref_store_gates.is_none()
            && self.g1_barrier_addr != 0
            && self.read_bounds_addr != 0)
            || self.gen_bounds_always_live();
        if self.mir_mode != MirMode::Off
            || !(self.reg_alloc_on || self.operand_in_place_on)
            || !self.elide_unnamed_homes_on
            || self.forced_chain_deopts
            || crate::x64::ir_ref_store_trace_enabled()
            || crate::x64::zgc_ref_element_load_calls_helper()
            || narrow_oops_enabled()
            || crate::x64::zgc_read_barrier_blocks_inline_fields()
            || self.zgc_plain_read_barrier_active()
            || self.fence_pending
            || !crate::x64::trusted_oop_receiver_getfield_enabled()
            || !crate::x64::guarded_inline_getfield_enabled()
            || crate::x64::inline_getfield_enabled()
            || self.getfield == 0
            || !bounds_always_live
            || !self.proven_fields_on
            || !self.layout_guard_deopt_on
            || !(self.epoch_proof_holds(self.cur_lower_block) || self.block_cse_layout_epoch_checked())
        {
            return false;
        }
        let idx = id as usize;
        if self.assigned_gpr(id).is_some()
            || self.carry_names(id)
            || self.carry_of.get(idx).copied().flatten().is_some()
            || self.tail_carry_of.get(idx).copied().flatten().is_some()
            || self.deopt_named.get(idx).copied().unwrap_or(true)
            || self.deopt_named_reachable.get(idx).copied().unwrap_or(true)
            || self.elide_reach.get(idx).copied().unwrap_or(true)
            || self.elide_held.get(idx).copied().unwrap_or(true)
            || self.elide_excluded.get(idx).copied().unwrap_or(true)
            || self.implicit_throw_plans.contains_key(&id)
        {
            return false;
        }
        let Some(block) = self.schedule.blocks.get(self.cur_lower_block) else {
            return false;
        };
        let Some(pos) = block.nodes.iter().position(|&nid| nid == id) else {
            return false;
        };
        let mut first_u: Option<usize> = None;
        let mut max_u: Option<usize> = None;
        let resolve_fused_guard_abs = |pred_id: NodeId| -> Option<usize> {
            let mut found: Option<usize> = None;
            for (gid_usize, gn) in self.graph.nodes.iter().enumerate() {
                if gn.op == Op::Dead || !gn.inputs.contains(&pred_id) {
                    continue;
                }
                let gid = gid_usize as NodeId;
                if matches!(gn.op, Op::Guard { .. }) {
                    let rel = block.nodes[pos + 1..].iter().position(|&nid| nid == gid)?;
                    let abs = pos + 1 + rel;
                    if found.replace(abs).is_some() {
                        return None;
                    }
                } else if matches!(gn.op, Op::Cmp(_)) && self.opcost_node_emits_nothing_at_def(gid) {
                    let _ = block.nodes[pos + 1..].iter().position(|&nid| nid == gid)?;
                    for (gg_usize, ggn) in self.graph.nodes.iter().enumerate() {
                        if ggn.op == Op::Dead || !ggn.inputs.contains(&gid) {
                            continue;
                        }
                        let ggid = gg_usize as NodeId;
                        if !matches!(ggn.op, Op::Guard { .. }) {
                            return None;
                        }
                        let rel = block.nodes[pos + 1..].iter().position(|&nid| nid == ggid)?;
                        let abs = pos + 1 + rel;
                        if found.replace(abs).is_some() {
                            return None;
                        }
                    }
                } else {
                    return None;
                }
            }
            found
        };
        for (uid_usize, un) in self.graph.nodes.iter().enumerate() {
            if un.op == Op::Dead {
                continue;
            }
            let reads_id = un
                .inputs
                .iter()
                .enumerate()
                .any(|(slot, &inp)| inp == id && !crate::ir::is_memory_token_slot(un, slot));
            if !reads_id {
                continue;
            }
            let uid = uid_usize as NodeId;
            let Some(rel) = block.nodes[pos + 1..].iter().position(|&nid| nid == uid) else {
                return false;
            };
            let abs = pos + 1 + rel;
            let eff_abs = if matches!(un.op, Op::ExactClassIs { .. } | Op::InstanceOf { .. })
                && self.opcost_node_emits_nothing_at_def(uid)
            {
                let Some(g_abs) = resolve_fused_guard_abs(uid) else {
                    return false;
                };
                g_abs
            } else {
                abs
            };
            first_u = Some(first_u.map_or(eff_abs, |m| m.min(eff_abs)));
            max_u = Some(max_u.map_or(eff_abs, |m| m.max(eff_abs)));
        }
        let (Some(first_u), Some(max_u)) = (first_u, max_u) else {
            return false;
        };
        if block.nodes[pos + 1..first_u]
            .iter()
            .any(|&mid| !self.opcost_node_emits_nothing_at_def(mid))
        {
            return false;
        }
        let first_uid = block.nodes[first_u];
        let Some(first_node) = self.graph.nodes.get(first_uid as usize) else {
            return false;
        };
        let Op::Guard { bci } = first_node.op else {
            return false;
        };
        if self.implicit_throw_plans.contains_key(&first_uid)
            || self.check_elision.guard_elided(first_uid)
        {
            return false;
        }
        let Some(cond_id) = first_node.input_opt(1) else {
            return false;
        };
        let Some((cid, recv, invert)) = self.fused_guard_exact_class_branch_info(cond_id) else {
            return false;
        };
        let gbci = self.resume_bci(bci);
        let trap_shape_ok = if self.pc_is_in_a_spliced_body(gbci) {
            self.proven_spliced_on && !self.sync_window_site_publishes_no_chain()
        } else {
            !self.sync_window_site_publishes_no_chain()
        };
        if invert
            || recv != id
            || cid == 0
            || cid >= 0x8000_0000
            || self.fused_exact_class_guard_proven(first_uid, Some((cid, recv, invert)))
            || !self
                .graph
                .proven_compact_withdrawn_pcs
                .as_ref()
                .is_some_and(|w| !w.contains(&gbci))
            || !trap_shape_ok
            || (self.value_known_non_null_at(id, self.cur_lower_block)
                && self.exact_class_if_non_null(id, self.cur_lower_block) == Some(cid))
        {
            return false;
        }
        block.nodes[pos + 1..=max_u].iter().enumerate().all(|(rel, &mid)| {
            let abs = pos + 1 + rel;
            if self.opcost_node_emits_nothing_at_def(mid) {
                return true;
            }
            let Some(mn) = self.graph.nodes.get(mid as usize) else {
                return false;
            };
            if !op_preserves_rdx_ref_mirror(&mn.op)
                || self.assigned_gpr(mid) == Some(RDX)
                || self.implicit_throw_plans.contains_key(&mid)
                || !self.ref_node_never_runs_gc(mid)
            {
                return false;
            }
            if abs > first_u && mn.inputs.contains(&id) {
                mn.input_opt(2) == Some(id) && self.rdx_unspilled_load_is_proven_inline(mid, mn)
            } else {
                true
            }
        })
    }

    pub(in crate::ir_lower) fn try_lower_unspilled_rdx_ref_array_load(
        &mut self,
        id: NodeId,
        base: u8,
        index: u8,
        slot: i32,
    ) -> bool {
        if !self.can_bind_unspilled_rdx_ref_array_load(id) {
            return false;
        }
        self.emit_plain_ref_array_elem_load_to(RDX, base, index);
        if let Some(cell) = self.home_dropped.get_mut(id as usize) {
            *cell = true;
        }
        self.rdx_ref_mirror = Some((id, slot));
        self.tail_carries_planned += 1;
        self.last_node_gc_free = true;
        true
    }

    /// Lower a checked array-load address in place with `index = RAX` (`AND EAX, mask_reg`)
    /// when `array` is resident in a non-`RAX` GPR and the index is a `fused_index_reg_and`
    /// combining a `RAX`-carried value with another non-`RAX` resident GPR.
    pub(in crate::ir_lower) fn try_bind_rax_fused_reg_and_index(
        &mut self,
        id: NodeId,
        node: &Node,
        bci: usize,
        allow_resident: bool,
        resident: Option<u8>,
    ) -> Option<(u8, u8)> {
        if !allow_resident
            || !matches!(node.op, Op::ArrayLoad(_))
            || (node.op == Op::ArrayLoad(MemKind::Ref)
                && crate::x64::zgc_ref_element_load_calls_helper())
        {
            return None;
        }
        let base_reg = resident.filter(|&r| r != RAX)?;
        let (a, b) = self
            .fused_index_reg_and
            .get(node.inputs[3] as usize)
            .copied()
            .flatten()?;
        let is_rax_carry = |nid: NodeId| {
            matches!(self.tail_carry, Some((p, ..)) if p == nid)
                || matches!(self.live_carry, Some((p, _, RAX, _)) if p == nid)
        };
        let (carried, mask_reg) = match (
            self.resident_gpr(a),
            self.resident_gpr(b),
            is_rax_carry(a),
            is_rax_carry(b),
        ) {
            (None, Some(rb), true, false) if rb != RAX => (a, rb),
            (Some(ra), None, false, true) if ra != RAX => (b, ra),
            _ => return None,
        };
        self.gp_load_value(RAX, carried);
        self.emit_reg_and32_to(RAX, RAX, mask_reg);
        self.rax_home_mirror = None;
        self.rax_reg_mirror = None;
        self.gp_reg_reads += 2;
        self.index_zx_at = Some(self.buf.pos());
        self.emit_array_null_bounds_guards_at(bci, id, base_reg, RAX);
        Some((base_reg, RAX))
    }

    /// True if an `Op::ArrayStore(MemKind::Ref)` reloads all live `Ref` GPRs on
    /// its helper fallback path (`jit_aastore` / `jit_aastore_type_check`).
    pub(in crate::ir_lower) fn ref_aastore_never_leaves_stale_ref_gprs(&self) -> bool {
        self.aastore != 0 && ir_aastore_enabled()
    }

    /// Keep the resident references the back edge's phi copies read from
    /// authoritative homes. The slow path reloads only after GC copy-back.
    pub(in crate::ir_lower) fn poll_ref_phi_reloads(
        &self,
        edge: Option<(usize, usize)>,
        slow_clears: &[i32],
    ) -> Vec<(u8, i16)> {
        match edge {
            Some((pred, succ)) => self.poll_ref_reloads(Some(pred), Some(succ), slow_clears),
            None => Vec::new(),
        }
    }

    pub(in crate::ir_lower) fn poll_ref_reloads(
        &self,
        back_edge_block: Option<usize>,
        mode_exit_to: Option<usize>,
        slow_clears: &[i32],
    ) -> Vec<(u8, i16)> {
        let Some(pred) = back_edge_block else {
            return Vec::new();
        };
        if !self.reg_alloc_on
            || !self.ref_residency_on
            || !self.phi_copy_regs_on
            || !self.reloc_emit_on
            || !Self::ir_gc_point_maps_enabled()
            || self.sp_id_slot_off <= 0
            || !ir_poll_slow_path_dead_home_clear_enabled()
        {
            return Vec::new();
        }
        let mut reloads = Vec::new();
        if self.poll_dead_ref_clear_site(pred).is_none() {
            if let Some(succ) = mode_exit_to {
                for copy in self.gather_phi_copies(pred, succ) {
                    let id = copy.src;
                    if (copy.dst == copy.src_slot
                        && !self.cold_spill_backedge_phis.contains(&(copy.phi, pred)))
                        || self.graph.nodes[id as usize].ty != IrType::Ref
                        || !self.defined_nodes[id as usize]
                        || self.home_dropped.get(id as usize).copied().unwrap_or(false)
                        || self.home_offset_of(id) != Some(copy.src_slot)
                        || slow_clears.contains(&copy.src_slot)
                    {
                        continue;
                    }
                    let Some(reg) = self.resident_gpr(id) else {
                        continue;
                    };
                    if !IR_LOWER_LS_GPRS.contains(&reg)
                        || self.gp_reg_owner[reg as usize] != Some(id)
                        || reloads.iter().any(|&(r, _)| r == reg)
                    {
                        continue;
                    }
                    if let Ok(home) = i16::try_from(copy.src_slot) {
                        reloads.push((reg, home));
                    }
                }
            }
        }
        self.extend_poll_invariant_ref_reloads(pred, slow_clears, &mut reloads);
        reloads
    }

    pub(in crate::ir_lower) fn emit_poll_ref_phi_reloads(
        &mut self,
        reloads: &[(u8, i16)],
        map: Option<&SafepointMapToken>,
    ) {
        if reloads.is_empty() {
            return;
        }
        let published = map
            .and_then(|token| self.oop_maps.get(token.index))
            .is_some_and(|entry| {
                reloads
                    .iter()
                    .all(|&(_, home)| entry.frame_slot_offsets.contains(&home))
            });
        if !published {
            self.latch_bailout(Bailout::new(BailoutReason::Internal(
                "IR poll phi reload is missing its authoritative reference home",
            )));
            return;
        }
        for &(reg, home) in reloads {
            self.load_reg_from_frame(reg, i32::from(home));
        }
    }

    pub(in crate::ir_lower) fn node_unnamed_publishes_safepoint(
        &self,
        nid: NodeId,
        nd: &Node,
        si: usize,
    ) -> bool {
        if self.post_call_splice_state_by_call.get(&nid) == Some(&si) {
            return true;
        }
        let guard_pc = match nd.op {
            Op::Guard { bci } if Some(bci) != nd.bytecode_pc => Some(bci),
            _ => None,
        };
        [nd.bytecode_pc, guard_pc].into_iter().flatten().any(|pc| {
            self.splice_state_first_by_pc.get(&pc) == Some(&si)
                || self.safepoint_first_by_bci.get(&pc) == Some(&si)
                || self.safepoint_first_by_bci.get(&self.resume_bci(pc)) == Some(&si)
        })
    }

    pub(in crate::ir_lower) fn push_node_trapping_safepoint_indices(
        &self,
        nid: NodeId,
        nd: &Node,
        out: &mut Vec<usize>,
    ) {
        let push_uniq = |out: &mut Vec<usize>, si: usize| {
            if !out.contains(&si) {
                out.push(si);
            }
        };
        let guard_pc = match nd.op {
            Op::Guard { bci } if Some(bci) != nd.bytecode_pc => Some(bci),
            _ => None,
        };
        if let Some(sj) = nd.frame_snapshot {
            let si = sj as usize;
            push_uniq(out, si);
            if !self.graph.sync_splice_windows.is_empty()
                || self
                    .graph
                    .safepoints
                    .get(si)
                    .is_some_and(|sp| sp.is_splice_state())
            {
                for pc in [nd.bytecode_pc, guard_pc].into_iter().flatten() {
                    if let Some(&flat) = self.safepoint_first_by_bci.get(&pc) {
                        push_uniq(out, flat);
                    }
                    if let Some(&flat) = self.safepoint_first_by_bci.get(&self.resume_bci(pc)) {
                        push_uniq(out, flat);
                    }
                }
            }
        } else {
            for pc in [nd.bytecode_pc, guard_pc].into_iter().flatten() {
                if let Some(&s) = self.splice_state_first_by_pc.get(&pc) {
                    push_uniq(out, s);
                }
                if let Some(&s) = self.safepoint_first_by_bci.get(&pc) {
                    push_uniq(out, s);
                }
                if let Some(&s) = self.safepoint_first_by_bci.get(&self.resume_bci(pc)) {
                    push_uniq(out, s);
                }
            }
        }
        if let Some(&s) = self.post_call_splice_state_by_call.get(&nid) {
            push_uniq(out, s);
        }
    }

    pub(in crate::ir_lower) fn collect_safepoint_trapping_users(
        &self,
    ) -> (Vec<Vec<(usize, NodeId)>>, std::collections::HashSet<usize>) {
        let mut sp_users: Vec<Vec<(usize, NodeId)>> = vec![Vec::new(); self.graph.safepoints.len()];
        let mut poll_header_bcis: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        let mut sis: Vec<usize> = Vec::with_capacity(4);
        for (b_idx, blk) in self.schedule.blocks.iter().enumerate() {
            if !self.schedule.dom.is_reachable(b_idx) {
                continue;
            }
            for &nid in blk.nodes.iter().chain(blk.terminator.iter()) {
                let Some(nd) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if self.node_cannot_deopt_here(nd) || self.self_call_reads_no_frame_state(nd) {
                    continue;
                };
                sis.clear();
                self.push_node_trapping_safepoint_indices(nid, nd, &mut sis);
                for &si in &sis {
                    if let Some(slot) = sp_users.get_mut(si) {
                        let entry = (b_idx, nid);
                        if !slot.contains(&entry) {
                            slot.push(entry);
                        }
                    }
                }
            }
            for &succ in &blk.successors {
                if succ <= b_idx {
                    if let Some(pc) = self
                        .schedule
                        .blocks
                        .get(succ)
                        .and_then(|h| self.graph.nodes.get(h.ctrl as usize))
                        .and_then(|n| n.bytecode_pc)
                    {
                        poll_header_bcis.insert(pc);
                        poll_header_bcis.insert(self.resume_bci(pc));
                    }
                    if let Some(pc) = blk
                        .terminator
                        .and_then(|t| self.graph.nodes.get(t as usize))
                        .and_then(|n| n.bytecode_pc)
                    {
                        poll_header_bcis.insert(pc);
                        poll_header_bcis.insert(self.resume_bci(pc));
                    }
                }
            }
        }
        (sp_users, poll_header_bcis)
    }

    /// Plan dead home-slot drops for unnamed `Op::Load(Int | Long)` values and
    /// cold-only spills (pad remat + lazy helper spill) for block-local
    /// `Op::Load` and fused-I2L `Op::Add` values whose homes are never read on
    /// the hot path.
    pub(in crate::ir_lower) fn is_cold_spill_only(&self, id: NodeId) -> bool {
        !self.test_and_remat.get(id as usize).copied().unwrap_or(false)
            && (self.cold_spill_nodes.contains(&id)
                || self
                    .extra_dead_add_remats
                    .values()
                    .any(|v| v.iter().any(|&(nid, imm, _)| nid == id && imm == 0)))
    }

    pub(in crate::ir_lower) fn plan_load_and_cold_spill_homes(&mut self) {
        if !self.elide_unnamed_homes_on
            || !self.reg_alloc_on
            || !self.publish_at_def_on
            || !self.phi_copy_regs_on
            || self.mir_mode != MirMode::Off
            || self.forced_chain_deopts
            || self.deopt_named_reachable.is_empty()
        {
            return;
        }
        let n = self.graph.nodes.len();
        if self.home_dropped.len() < n {
            self.home_dropped.resize(n, false);
        }
        let mut users: Vec<Vec<NodeId>> = vec![Vec::new(); n];
        for (uid, un) in self.graph.nodes.iter().enumerate() {
            if un.op == Op::Dead {
                continue;
            }
            for &inp in &un.inputs {
                if let Some(list) = users.get_mut(inp as usize) {
                    if !list.contains(&(uid as NodeId)) {
                        list.push(uid as NodeId);
                    }
                }
            }
        }
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let ref_cold_ok = self.ref_residency_on
            && self.proven_fields_on
            && crate::x64::zgc_colored_field_flip_bad_mask_cell().is_none()
            && crate::x64::zgc_colored_inline_load_barrier_base().is_none();

        for (b_idx, blk) in self.schedule.blocks.iter().enumerate() {
            if !self.schedule.dom.is_reachable(b_idx) {
                continue;
            }
            for (pos, &nid) in blk.nodes.iter().enumerate() {
                let id = nid as usize;
                let Some(node) = self.graph.nodes.get(id) else {
                    continue;
                };
                let ls_split_in_reg = self.ls_managed.get(id).copied().unwrap_or(false)
                    && (self.deopt_named_reachable.get(id).copied().unwrap_or(true)
                        || self
                            .ls_at
                            .iter()
                            .any(|ts| ts.iter().any(|t| t.node() == nid)));
                if self.home_dropped[id]
                    || self.lazy_ref_home.get(id).copied().unwrap_or(false)
                    || self.site_named.get(id).copied().unwrap_or(false)
                    || self.elide_excluded.get(id).copied().unwrap_or(true)
                    || ls_split_in_reg
                    || self.phi_coalesced_src.get(id).copied().unwrap_or(false)
                    || self.carry_of.get(id).copied().flatten().is_some()
                    || self.carry_deferred.get(id).copied().unwrap_or(false)
                    || self.test_and_remat.get(id).copied().unwrap_or(false)
                {
                    continue;
                }
                let Some(reg) = self.assigned_gpr(nid) else {
                    continue;
                };
                // Caller-saved residency keeps every load's R8-R11 home written: it
                // refills them from the home and forgets them at opaque nodes.
                // Pure `Op::Add` ending at a bounds-proven primitive ArrayStore
                // can still drop an unnamed R8-R11 home below.
                let caller_saved = !IR_LOWER_LS_GPRS.contains(&reg);
                if reg == RAX || reg == RCX {
                    continue;
                }
                // `integer_result_gpr` declines when `deferred_rcx` is live across the node.
                if pos > 0
                    && self
                        .carry_deferred
                        .get(blk.nodes[pos - 1] as usize)
                        .copied()
                        .unwrap_or(false)
                {
                    continue;
                }
                let is_load = matches!(node.op, Op::Load(_) | Op::ArrayLoad(_))
                    && !node.is_volatile_access()
                    && !node
                        .bytecode_pc
                        .is_some_and(|pc| self.graph.referent_load_pcs.contains(&pc));
                let is_add = node.op == Op::Add
                    && matches!(node.ty, IrType::Int | IrType::Long)
                    && node.inputs.len() == 2
                    && node.inputs.iter().all(|&inp| {
                        self.fused_i2l.get(inp as usize).copied().unwrap_or(false)
                            || (self.carry_of.get(inp as usize).copied().flatten().is_none()
                                && !self.carry_deferred.get(inp as usize).copied().unwrap_or(false))
                    });
                if (!is_load && !is_add) || (caller_saved && is_load) {
                    continue;
                }
                let mut max_upos: Option<usize> = None;
                let mut uses_in_blk = true;
                for &uid in &users[id] {
                    if let Some(upos) = blk.nodes[pos + 1..].iter().position(|&x| x == uid) {
                        let abs = pos + 1 + upos;
                        max_upos = Some(max_upos.map_or(abs, |m| m.max(abs)));
                    } else {
                        uses_in_blk = false;
                        break;
                    }
                }
                if !uses_in_blk {
                    continue;
                }
                let Some(max_u) = max_upos else {
                    continue;
                };
                // Part 1: unnamed block-local Op::Load/ArrayLoad or Op::Add drops home completely.
                let caller_saved = !IR_LOWER_LS_GPRS.contains(&reg);
                if (is_load || is_add)
                    && matches!(node.ty, IrType::Int | IrType::Long)
                    && !self.deopt_named_reachable[id]
                {
                    let safe_span =
                        blk.nodes[pos + 1..=max_u]
                            .iter()
                            .enumerate()
                            .all(|(rel, &later)| {
                                let abs = pos + 1 + rel;
                                let Some(ln) = self.graph.nodes.get(later as usize) else {
                                    return false;
                                };
                                let reuse_at_last = abs == max_u && op_cannot_deopt(&ln.op);
                                let transparent_cs = !caller_saved
                                    || (op_cannot_deopt(&ln.op) && ir_op_caller_saved_transparent(ln))
                                    || (abs == max_u
                                        && !is_load
                                        && is_add
                                        && matches!(
                                            ln.op,
                                            Op::ArrayStore(
                                                MemKind::Byte
                                                    | MemKind::Char
                                                    | MemKind::Short
                                                    | MemKind::Int
                                                    | MemKind::Long
                                            )
                                        )
                                        && !ln.is_volatile_access()
                                        && (self.guard_proven_array_bounds.contains(&later)
                                            || (self.check_elision.null_elided(later)
                                                && self.check_elision.bounds_elided(later))));
                                (reuse_at_last || self.assigned_gpr(later) != Some(reg))
                                    && transparent_cs
                            });
                    if safe_span {
                        self.home_dropped[id] = true;
                        continue;
                    }
                }
                if is_load
                    && node.ty == IrType::Ref
                    && self.ref_residency_on
                    && !caller_saved
                    && !self.deopt_named_reachable[id]
                    && !self.implicit_throw_plans.contains_key(&nid)
                {
                    let safe_ref_span =
                        blk.nodes[pos + 1..=max_u]
                            .iter()
                            .enumerate()
                            .all(|(rel, &later)| {
                                let abs = pos + 1 + rel;
                                let Some(ln) = self.graph.nodes.get(later as usize) else {
                                    return false;
                                };
                                let reuse_at_last = abs == max_u && op_cannot_deopt(&ln.op);
                                let gc_free = !matches!(
                                    ln.op,
                                    Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref)
                                ) && self.ref_node_never_runs_gc(later);
                                gc_free
                                    && (reuse_at_last || self.assigned_gpr(later) != Some(reg))
                            });
                    if safe_ref_span {
                        self.home_dropped[id] = true;
                        continue;
                    }
                }
                // Part 2: deopt-named block-local Op::Load or fused-I2L Op::Add -> cold-only spill.
                let ty_ok = match node.ty {
                    IrType::Int | IrType::Long => true,
                    IrType::Ref => is_load && ref_cold_ok && IR_LOWER_LS_GPRS.contains(&reg),
                    _ => false,
                };
                if !ty_ok || !matches!(self.planned_slot_off(nid), Ok(s) if s > 0) {
                    continue;
                }
                if !IR_LOWER_LS_GPRS.contains(&reg) {
                    continue;
                }
                let mut targets: Vec<(usize, NodeId)> = Vec::new();
                let mut ok = true;
                let mut any_named_sp = false;
                for (si, sp) in self.graph.safepoints.iter().enumerate() {
                    let names_v = sp
                        .locals
                        .iter()
                        .chain(sp.stack.iter())
                        .chain(sp.monitors.iter())
                        .copied()
                        .chain(sp.sb_virtual_nodes())
                        .any(|v| v == nid);
                    if !names_v {
                        continue;
                    }
                    if poll_header_bcis.contains(&sp.bci) {
                        ok = false;
                        break;
                    }
                    if sp_users[si].is_empty() {
                        continue;
                    }
                    any_named_sp = true;
                    for &(tb, d) in &sp_users[si] {
                        if tb != b_idx {
                            ok = false;
                            break;
                        }
                        let Some(rel) = blk.nodes[pos + 1..].iter().position(|&x| x == d) else {
                            ok = false;
                            break;
                        };
                        let dpos = pos + 1 + rel;
                        if !targets.iter().any(|&(_, prev)| prev == d) {
                            targets.push((dpos, d));
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                if !ok || !any_named_sp || targets.is_empty() {
                    continue;
                }
                let max_d = targets.iter().map(|&(dp, _)| dp).max().unwrap_or(pos);
                let max_span = max_u.max(max_d);
                let span_ok = blk.nodes[pos + 1..=max_span]
                    .iter()
                    .enumerate()
                    .all(|(rel, &later)| {
                        let abs = pos + 1 + rel;
                        let Some(ln) = self.graph.nodes.get(later as usize) else {
                            return false;
                        };
                        let last_reuses_same_base = abs == max_u
                            && abs >= max_d
                            && matches!(ln.op, Op::Load(_))
                            && !ln.is_volatile_access()
                            && !self.implicit_throw_plans.contains_key(&later)
                            && ln.inputs.get(2).copied() == Some(nid);
                        let reuse_at_last =
                            (abs == max_u && abs > max_d && op_cannot_deopt(&ln.op))
                                || last_reuses_same_base;
                        if !reuse_at_last && self.assigned_gpr(later) == Some(reg) {
                            return false;
                        }
                        if op_cannot_deopt(&ln.op) {
                            return true;
                        }
                        match ln.op {
                            Op::Guard { .. } => !self.implicit_throw_plans.contains_key(&later),
                            Op::Load(_) => {
                                !ln.is_volatile_access()
                                    && !self.implicit_throw_plans.contains_key(&later)
                                    && self.graph.catch_arm_sites.is_empty()
                                    && ln.bytecode_pc.is_some_and(|tbci| {
                                        !self.bci_is_protected(tbci)
                                            && !self.bci_is_protected(self.resume_bci(tbci))
                                    })
                            }
                            _ => false,
                        }
                    });
                if !span_ok {
                    continue;
                }
                let wide = node.ty != IrType::Int;
                self.cold_spill_nodes.insert(nid);
                for &(_, d) in &targets {
                    self.extra_dead_add_remats
                        .entry(d)
                        .or_default()
                        .push((nid, 0, wide));
                }
                for &later in &blk.nodes[pos + 1..=max_span] {
                    if self
                        .graph
                        .nodes
                        .get(later as usize)
                        .is_some_and(|ln| matches!(ln.op, Op::Load(_)))
                    {
                        let list = self.lazy_ref_sites.entry(later).or_default();
                        if !list.contains(&nid) {
                            list.push(nid);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "w5_barrier_spill_tests.rs"]
mod w5_barrier_spill_tests;
