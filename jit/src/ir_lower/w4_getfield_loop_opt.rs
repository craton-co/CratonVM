#[allow(unused_imports)]
use super::*;

use std::collections::HashSet;

impl<'a> Lowerer<'a> {
    /// Admit kept `Op::Phi(Ref)` in callee-saved linear-scan GPRs to direct
    /// edge-copy staging so latch copies avoid bouncing through `RAX`.
    pub(in crate::ir_lower) fn w4_stages_kept_phi(&self, phi: NodeId) -> bool {
        self.reg_alloc_stages_kept_phi(phi) || self.w4_stages_kept_ref_phi(phi)
    }

    pub(in crate::ir_lower) fn w4_stages_kept_ref_phi(&self, phi: NodeId) -> bool {
        self.reg_alloc_on
            && self.ref_residency_on
            && self.phi_copy_regs_on
            && ir_phi_copy_direct_enabled()
            && self
                .graph
                .nodes
                .get(phi as usize)
                .is_some_and(|n| n.op == Op::Phi && n.ty == IrType::Ref)
            && self
                .assigned_gpr(phi)
                .is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r))
            && !self.ls_managed.get(phi as usize).copied().unwrap_or(false)
    }

    /// A `DeferredGetfieldTail` whose only edge is `implicit_nn_site` (never
    /// jumping back into `done` and only trapping to throw NPE on `null`)
    /// never executes a safepoint and returns to the hot loop body.
    pub(in crate::ir_lower) fn w4_deferred_getfield_tails_never_rejoin(
        &self,
        deferred_before_getfield: usize,
    ) -> bool {
        self.deferred_getfield_tails
            .get(deferred_before_getfield..)
            .is_some_and(|tails| {
                tails
                    .iter()
                    .all(|t| t.legacy_patch.is_none() && t.slow.is_empty() && t.implicit_nn_site.is_some())
            })
    }

    /// Extended call-free/GC-free check for reference residency: includes
    /// `Op::StrCharDecode`, which only tests `coder` and loads from `byte[]`.
    pub(in crate::ir_lower) fn w4_ref_node_never_runs_gc(&self, node_id: NodeId) -> bool {
        if self.ref_node_never_runs_gc(node_id) {
            return true;
        }
        self.graph
            .nodes
            .get(node_id as usize)
            .is_some_and(|n| matches!(n.op, Op::StrCharDecode))
    }

    pub(in crate::ir_lower) fn w4_node_lowered_without_gc(
        &self,
        node_id: NodeId,
        start_pos: usize,
        deferred_before: (usize, usize, usize),
    ) -> bool {
        if self.w4_ref_node_never_runs_gc(node_id) {
            return true;
        }
        self.graph.nodes.get(node_id as usize).is_some_and(|n| {
            matches!(n.op, Op::Load(_) | Op::CheckCast { .. } | Op::InstanceOf { .. })
        }) && self.w4_deferred_getfield_tails_never_rejoin(deferred_before.0)
            && self.deferred_checkcast_tails.len() == deferred_before.1
            && self.deferred_putfield_tails.len() == deferred_before.2
            && !self.implicit_throw_plans.contains_key(&node_id)
            && self
                .buf
                .as_slice()
                .get(start_pos..self.buf.pos())
                .is_some_and(|code| !code_has_unhooked_call(code, start_pos, &[]))
    }

    /// Identify whether `block_idx` is a natural loop header (OSR, non-OSR
    /// `full/ir`, multi-predecessor conditional preheader, or nested inner
    /// loop) whose entire body never invokes GC or deopting calls.
    pub(in crate::ir_lower) fn w4_gc_free_loop_blocks(&self, block_idx: usize) -> Option<Vec<bool>> {
        let nb = self.schedule.blocks.len();
        if block_idx == 0
            || block_idx >= nb
            || !self.schedule.dom.is_reachable(block_idx)
            || self.call_throw_entry_blocks.contains(&block_idx)
        {
            return None;
        }
        let hdr = self.schedule.blocks.get(block_idx)?;
        let mut has_fwd_entry = false;
        let mut in_loop = vec![false; nb];
        let mut work = Vec::new();
        for &p in &hdr.predecessors {
            if p >= nb {
                return None;
            }
            if p < block_idx {
                if self.call_throw_entry_blocks.contains(&p)
                    || self.schedule.dom.dominates(block_idx, p)
                {
                    return None;
                }
                has_fwd_entry = true;
            } else if self.schedule.dom.dominates(block_idx, p) {
                if self.poll_dead_ref_clear_site(p).is_some() {
                    return None;
                }
                if !in_loop[p] {
                    in_loop[p] = true;
                    work.push(p);
                }
            } else {
                return None;
            }
        }
        if !has_fwd_entry || work.is_empty() {
            return None;
        }
        in_loop[block_idx] = true;
        while let Some(b) = work.pop() {
            if b == block_idx {
                continue;
            }
            for &p in &self.schedule.blocks.get(b)?.predecessors {
                if p < nb && self.schedule.dom.dominates(block_idx, p) && !in_loop[p] {
                    in_loop[p] = true;
                    work.push(p);
                }
            }
        }
        for (b, &member) in in_loop.iter().enumerate() {
            if !member {
                continue;
            }
            let blk = self.schedule.blocks.get(b)?;
            for &nid in &blk.nodes {
                if !self.w4_ref_node_never_runs_gc(nid) {
                    return None;
                }
            }
            if let Some(tid) = blk.terminator {
                if let Some(tn) = self.graph.nodes.get(tid as usize) {
                    if !op_cannot_deopt(&tn.op) {
                        return None;
                    }
                }
            }
        }
        Some(in_loop)
    }

    pub(in crate::ir_lower) fn w4_reg_busy_for_invariant_in_loop(
        &self,
        in_loop: &[bool],
        preheader_blk: usize,
        owner: NodeId,
        reg: u8,
    ) -> bool {
        if !self.ls_at.is_empty() {
            for (id, &managed) in self.ls_managed.iter().enumerate() {
                if managed && self.ls_split_registers(id as NodeId, true).contains(&reg) {
                    return true;
                }
            }
        }
        let nb = self.schedule.blocks.len();
        self.gp_reg_of.iter().enumerate().any(|(id, &assigned)| {
            if id == owner as usize || assigned != Some(reg) {
                return false;
            }
            if self.ls_managed.get(id).copied().unwrap_or(false) {
                return true;
            }
            let nid = id as NodeId;
            let in_or_pre = self
                .schedule
                .node_to_block
                .get(id)
                .copied()
                .is_some_and(|b| b < nb && (in_loop.get(b).copied().unwrap_or(false) || b == preheader_blk));
            in_or_pre || self.node_used_in_blocks(nid, in_loop)
        })
    }

    fn w4_ref_invariant_hoist_allowed(&self) -> bool {
        self.ref_residency_on
            && self.phi_copy_regs_on
            && self.reg_alloc_on
            && self.reloc_emit_on
            && Self::ir_gc_point_maps_enabled()
            && self.sp_id_slot_off > 0
            && ir_poll_slow_path_dead_home_clear_enabled()
    }

    /// Collect `(hdr_blk, in_loop)` for every reachable GC-free loop header
    /// directly entered by `block_idx` along a forward edge (`hdr > block_idx`).
    fn w4_collect_preheader_targets(&self, block_idx: usize) -> Vec<(usize, Vec<bool>)> {
        let Some(blk) = self.schedule.blocks.get(block_idx) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &succ in &blk.successors {
            if succ > block_idx && !out.iter().any(|(h, _)| *h == succ) {
                if let Some(in_loop) = self.w4_gc_free_loop_blocks(succ) {
                    out.push((succ, in_loop));
                }
            }
        }
        out
    }

    /// Hoist loop-invariant `Ref`s into callee-saved GPRs at the end of a
    /// fallthrough or conditional/multi-target preheader block before entering
    /// a GC-free loop header, recording exact verified `(pred_blk, hdr_blk)`
    /// `(NodeId, reg)` pairs on `self.w4_preheader_hoisted_refs`.
    pub(in crate::ir_lower) fn w4_emit_preheader_ref_invariant_hoists(&mut self, block_idx: usize) {
        if !self.w4_ref_invariant_hoist_allowed() {
            return;
        }
        let targets = self.w4_collect_preheader_targets(block_idx);
        if targets.is_empty() {
            return;
        }
        let mut to_load: Vec<(NodeId, u8, i32)> = Vec::new();
        let mut verified_pairs: Vec<(usize, Vec<(NodeId, u8)>)> = Vec::new();
        for (hdr, in_loop) in &targets {
            let mut verified_for_hdr: Vec<(NodeId, u8)> = Vec::new();
            for (id, &r_opt) in self.gp_reg_of.iter().enumerate() {
                let Some(reg) = r_opt else {
                    continue;
                };
                if !IR_LOWER_LS_GPRS.contains(&reg) {
                    continue;
                }
                let nid = id as NodeId;
                if !self
                    .graph
                    .nodes
                    .get(id)
                    .is_some_and(|n| n.ty == IrType::Ref)
                    || !self.defined_nodes.get(id).copied().unwrap_or(false)
                    || self.home_dropped.get(id).copied().unwrap_or(false)
                {
                    continue;
                }
                let Some(def_blk) = self.schedule.node_to_block.get(id).copied() else {
                    continue;
                };
                if def_blk >= *hdr || !self.schedule.dom.dominates(def_blk, block_idx) {
                    continue;
                }
                if self.w4_reg_busy_for_invariant_in_loop(in_loop, block_idx, nid, reg)
                    || !self.node_used_in_blocks(nid, in_loop)
                {
                    continue;
                }
                let reg_owner = self.gp_reg_owner.get(reg as usize).copied().flatten();
                let already_live =
                    self.gp_reg_live.get(id).copied().unwrap_or(false) && reg_owner == Some(nid);
                if already_live {
                    if !to_load
                        .iter()
                        .any(|&(prev_id, prev_r, _)| prev_r == reg && prev_id != nid)
                        && !verified_for_hdr.contains(&(nid, reg))
                    {
                        verified_for_hdr.push((nid, reg));
                    }
                    continue;
                }
                if self.gp_reg_live.get(id).copied().unwrap_or(false)
                    || reg_owner.is_some_and(|o| o != nid)
                {
                    continue;
                }
                if let Some(&(prev_id, _, _)) = to_load.iter().find(|&&(_, prev_r, _)| prev_r == reg)
                {
                    if prev_id == nid && !verified_for_hdr.contains(&(nid, reg)) {
                        verified_for_hdr.push((nid, reg));
                    }
                    continue;
                }
                if let Some(off) = self.home_offset_of(nid) {
                    to_load.push((nid, reg, off));
                    verified_for_hdr.push((nid, reg));
                }
            }
            verified_pairs.push((*hdr, verified_for_hdr));
        }
        for (nid, reg, off) in to_load {
            self.load_reg_from_frame(reg, off);
            self.mark_gp_reg_live(nid);
        }
        for (hdr, pairs) in verified_pairs {
            self.w4_preheader_hoisted_refs
                .insert((block_idx, hdr), pairs);
        }
    }

    /// Compute the mask of `IR_LOWER_LS_GPRS` registers holding loop-invariant
    /// `Ref`s at entry to a GC-free loop header `block_idx`, and re-mark owners
    /// whose forward preheaders all recorded `(nid, reg)` at exit to `block_idx`.
    pub(in crate::ir_lower) fn w4_preserved_loop_refs_at_header(&mut self, block_idx: usize) -> u16 {
        let Some(in_loop) = self.w4_gc_free_loop_blocks(block_idx) else {
            return 0;
        };
        let Some(hdr) = self.schedule.blocks.get(block_idx) else {
            return 0;
        };
        let fwd_preds: Vec<usize> = hdr
            .predecessors
            .iter()
            .copied()
            .filter(|&p| p < block_idx)
            .collect();
        if fwd_preds.is_empty() {
            return 0;
        }
        let mut kept = 0u16;
        let adjacent_single_pred = fwd_preds.as_slice() == [block_idx - 1];
        if adjacent_single_pred {
            for slot in 0..self.gp_reg_owner.len() {
                let reg = slot as u8;
                if !IR_LOWER_LS_GPRS.contains(&reg) {
                    continue;
                }
                let Some(owner) = self.gp_reg_owner[slot] else {
                    continue;
                };
                let ok = self
                    .graph
                    .nodes
                    .get(owner as usize)
                    .is_some_and(|n| n.ty == IrType::Ref)
                    && self.defined_nodes.get(owner as usize).copied().unwrap_or(false)
                    && !self.home_dropped.get(owner as usize).copied().unwrap_or(false)
                    && !self.is_cold_spill_only(owner)
                    && self.gp_reg_live.get(owner as usize).copied().unwrap_or(false)
                    && self
                        .schedule
                        .node_to_block
                        .get(owner as usize)
                        .copied()
                        .is_some_and(|db| db < block_idx && self.schedule.dom.dominates(db, block_idx))
                    && self.node_used_in_blocks(owner, &in_loop)
                    && !self.w4_reg_busy_for_invariant_in_loop(&in_loop, block_idx - 1, owner, reg);
                if ok {
                    kept |= 1u16 << slot;
                }
            }
            return kept;
        }
        if !self.w4_ref_invariant_hoist_allowed() {
            return 0;
        }
        let Some(first_pairs) = self
            .w4_preheader_hoisted_refs
            .get(&(fwd_preds[0], block_idx))
            .cloned()
        else {
            return 0;
        };
        let mut to_mark: Vec<NodeId> = Vec::new();
        for (nid, reg) in first_pairs {
            if !IR_LOWER_LS_GPRS.contains(&reg) || (kept & (1u16 << reg)) != 0 {
                continue;
            }
            let all_recorded = fwd_preds[1..].iter().all(|&p| {
                self.w4_preheader_hoisted_refs
                    .get(&(p, block_idx))
                    .is_some_and(|pairs| pairs.contains(&(nid, reg)))
            });
            if all_recorded {
                kept |= 1u16 << reg;
                to_mark.push(nid);
            }
        }
        for nid in to_mark {
            self.mark_gp_reg_live(nid);
        }
        kept
    }

    pub(in crate::ir_lower) fn w4_prepare_block(&mut self, block_idx: usize) {
        self.w4_plan_dead_add_pad_remats_for_block(block_idx);
        self.w4_drop_non_rejoining_chain_homes_for_block(block_idx);
    }

    pub(in crate::ir_lower) fn w4_attach_add_pad_remats_if_unattached(
        &mut self,
        deopt_id: NodeId,
        pads_before: usize,
    ) {
        if pads_before >= self.deopt_pads.len() {
            return;
        }
        self.attach_add_pad_remats(deopt_id, pads_before);
    }

    /// Block-local dead `Add(iv, imm)` -> cold `PadRemat` planner covering
    /// unrolled loops whose shared `bytecode_pc` / `frame_snapshot` across scalar
    /// drain copies or register-resident `iv` colors bypassed `plan_dead_add_pad_remats`.
    pub(in crate::ir_lower) fn w4_plan_dead_add_pad_remats_for_block(&mut self, block_idx: usize) {
        if self.forced_chain_deopts || self.use_count.is_empty() {
            return;
        }
        let Some(block) = self.schedule.blocks.get(block_idx) else {
            return;
        };
        let block_nodes = block.nodes.clone();
        let term = block.terminator;
        let nb = self.schedule.blocks.len();
        let flag = |v: &[bool], id: NodeId| v.get(id as usize).copied().unwrap_or(false);
        let color = |id: NodeId| {
            self.slot_plan
                .node_color
                .get(id as usize)
                .copied()
                .flatten()
        };
        let mut add_plan: Vec<(NodeId, Vec<NodeId>, i32, bool)> = Vec::new();
        for (apos, &a) in block_nodes.iter().enumerate() {
            let Some(an) = self.graph.nodes.get(a as usize) else {
                continue;
            };
            if an.op != Op::Add
                || !matches!(an.ty, IrType::Int | IrType::Long)
                || an.inputs.len() != 2
                || self.use_count.get(a as usize).copied() != Some(0)
                || !flag(&self.deopt_named, a)
                || flag(&self.test_and_remat, a)
                || flag(&self.fused_test_and, a)
                || flag(&self.ls_managed, a)
                || flag(&self.home_dropped, a)
                || self.phi_coalesced_src.get(a as usize).copied().unwrap_or(false)
                || self.assigned_xmm(a).is_some()
                || self.planned_slot_off(a).is_err()
                || self.carry_names(a)
                || self.carry_of.get(a as usize).copied().flatten().is_some()
            {
                continue;
            }
            let (x, imm) = match (self.alu_imm32(an.inputs[1]), self.alu_imm32(an.inputs[0])) {
                (Some(imm), _) => (an.inputs[0], imm),
                (None, Some(imm)) => (an.inputs[1], imm),
                (None, None) => continue,
            };
            if x == NO_NODE
                || self.value_flow.is_absorbed(x)
                || self.is_dropped_const(x)
                || flag(&self.ls_managed, x)
                || self.carry_names(x)
                || self.carry_of.get(x as usize).copied().flatten().is_some()
                || !self
                    .graph
                    .nodes
                    .get(x as usize)
                    .is_some_and(|xn| xn.ty == an.ty)
            {
                continue;
            }
            let x_in_saved_gpr = self
                .assigned_gpr(x)
                .is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r));
            let x_in_frame = !flag(&self.home_dropped, x)
                && !self.is_cold_spill_only(x)
                && self.planned_slot_off(x).is_ok();
            if !x_in_frame && !x_in_saved_gpr {
                continue;
            }
            let mut sp_entries: Vec<(usize, usize)> = Vec::new();
            for (si, sp) in self.graph.safepoints.iter().enumerate() {
                let names_a = sp
                    .locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .copied()
                    .chain(sp.sb_virtual_nodes())
                    .any(|v| v == a);
                if names_a {
                    sp_entries.push((si, sp.bci));
                }
            }
            if sp_entries.is_empty() {
                continue;
            }
            // Reject if any other block or earlier/terminator node can trap using
            // these snapshots or bcis.
            let leaked_outside = (0..nb).any(|b| {
                if b == block_idx {
                    return false;
                }
                let Some(blk) = self.schedule.blocks.get(b) else {
                    return true;
                };
                let b_dom = self.schedule.dom.dominates(block_idx, b);
                blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    let Some(dn) = self.graph.nodes.get(nid as usize) else {
                        return false;
                    };
                    if self.node_cannot_deopt_here(dn) {
                        return false;
                    }
                    sp_entries.iter().any(|&(si, _)| {
                        dn.frame_snapshot == Some(si as u32)
                            || (b_dom
                                && dn.frame_snapshot.is_none()
                                && self.node_unnamed_publishes_safepoint(nid, dn, si))
                    })
                })
            });
            if leaked_outside {
                continue;
            }
            let earlier_or_term_match = block_nodes[..=apos]
                .iter()
                .chain(term.iter())
                .any(|&nid| {
                    let Some(dn) = self.graph.nodes.get(nid as usize) else {
                        return false;
                    };
                    !self.node_cannot_deopt_here(dn)
                        && sp_entries.iter().any(|&(si, _)| {
                            dn.frame_snapshot == Some(si as u32)
                                || (dn.frame_snapshot.is_none()
                                    && self.node_unnamed_publishes_safepoint(nid, dn, si))
                        })
                });
            if earlier_or_term_match {
                continue;
            }
            let mut max_dpos = None;
            let mut targets: Vec<NodeId> = Vec::new();
            let mut all_matched_ok = true;
            for &(si, _) in &sp_entries {
                let mut found_here = false;
                for (off, &d) in block_nodes[apos + 1..].iter().enumerate() {
                    let Some(dn) = self.graph.nodes.get(d as usize) else {
                        continue;
                    };
                    if self.node_cannot_deopt_here(dn) {
                        continue;
                    };
                    let matches_sp = dn.frame_snapshot == Some(si as u32)
                        || (dn.frame_snapshot.is_none()
                            && self.node_unnamed_publishes_safepoint(d, dn, si));
                    if !matches_sp {
                        continue;
                    }
                    if !self.w4_deopt_node_admits_pad_remat(d, dn) {
                        all_matched_ok = false;
                        break;
                    }
                    found_here = true;
                    let dpos = apos + 1 + off;
                    max_dpos = Some(max_dpos.map_or(dpos, |m: usize| m.max(dpos)));
                    if !targets.contains(&d) {
                        targets.push(d);
                    }
                }
                if !all_matched_ok || !found_here {
                    all_matched_ok = false;
                    break;
                }
            }
            let Some(max_dpos) = max_dpos else {
                continue;
            };
            if !all_matched_ok || targets.is_empty() {
                continue;
            }
            let (x_color, x_gp) = (color(x), self.assigned_gpr(x));
            let clobbered = block_nodes[apos + 1..=max_dpos].iter().any(|&later| {
                let r = self.assigned_gpr(later);
                let gpr_clash = x_gp.is_some() && r == x_gp;
                let frame_clash = !x_in_saved_gpr && x_color.is_some() && color(later) == x_color;
                gpr_clash || frame_clash
            });
            if clobbered {
                continue;
            }
            add_plan.push((a, targets, imm, an.ty == IrType::Long));
        }
        for (a, targets, imm, wide) in add_plan {
            if let Some(cell) = self.test_and_remat.get_mut(a as usize) {
                *cell = true;
            }
            if let Some(cell) = self.gp_reg_of.get_mut(a as usize) {
                *cell = None;
            }
            for d in targets {
                if let Some(cell) = self.test_guard_cond.get_mut(d as usize) {
                    if cell.is_none() {
                        *cell = Some((a, imm, wide));
                    } else {
                        self.extra_dead_add_remats
                            .entry(d)
                            .or_default()
                            .push((a, imm, wide));
                    }
                }
            }
        }
    }

    fn w4_deopt_node_admits_pad_remat(&self, d: NodeId, dn: &Node) -> bool {
        let Some(tbci) = dn.bytecode_pc else {
            return false;
        };
        match dn.op {
            Op::Guard { .. } => {
                !self.implicit_throw_plans.contains_key(&d)
                    && dn.inputs.get(1).is_none_or(|&c| {
                        self.test_guard_cond
                            .get(c as usize)
                            .copied()
                            .flatten()
                            .is_none()
                    })
            }
            Op::Load(_) | Op::Store(_) => {
                !dn.is_volatile_access()
                    && !self.implicit_throw_plans.contains_key(&d)
                    && dn.inputs.get(2).is_some_and(|&base| {
                        self.check_elision.null_elided(d)
                            || self.receiver_already_non_null(base)
                            || (self.graph.catch_arm_sites.is_empty()
                                && !u32::try_from(tbci).is_ok_and(|tb| {
                                    self.graph.call_throw_sites.iter().any(|s| s.bci == tb)
                                }))
                    })
            }
            _ => false,
        }
    }

    fn w4_node_is_non_rejoining_getfield(
        &self,
        d: NodeId,
        dn: &Node,
        zgc_unarmed_safe: bool,
        block_idx: usize,
        block_nodes: &[NodeId],
        d_pos: usize,
    ) -> bool {
        let Op::Load(_) = dn.op else {
            return false;
        };
        let Some(pc) = dn.bytecode_pc else {
            return false;
        };
        let Some(&base) = dn.inputs.get(2) else {
            return false;
        };
        let ref_node = dn.ty == IrType::Ref;
        let bounds_always_live = (self.ref_store_gates.is_none()
            && self.g1_barrier_addr != 0
            && self.read_bounds_addr != 0)
            || self.gen_bounds_always_live()
            || (self.zgc_fused_gate.is_some()
                && (zgc_unarmed_safe || !crate::x64::zgc_inline_field_loads_gated()));
        if ref_node && !bounds_always_live {
            return false;
        }
        let colored_base = ref_node
            && !zgc_unarmed_safe
            && crate::x64::zgc_colored_inline_field_load_base().is_some();
        if colored_base
            || !self.proven_fields_on
            || !self.layout_guard_deopt_on
            || dn.is_volatile_access()
            || self.graph.no_keepalive_referent_loads.contains(&d)
            || cratonvm_types::narrow_oop::narrow_oops_enabled()
            || crate::x64::inline_getfield_enabled()
            || !crate::x64::guarded_inline_getfield_enabled()
            || !crate::x64::trusted_oop_receiver_getfield_enabled()
            || !crate::implicit_null::active()
            || !self.implicit_throw_plans.is_empty()
            || !self.graph.catch_arm_sites.is_empty()
            || u32::try_from(pc)
                .is_ok_and(|tb| self.graph.call_throw_sites.iter().any(|s| s.bci == tb))
            || self
                .graph
                .nodes
                .get(base as usize)
                .is_none_or(|bn| bn.ty != IrType::Ref)
        {
            return false;
        }
        let not_withdrawn = self
            .graph
            .proven_compact_withdrawn_pcs
            .as_ref()
            .is_none_or(|w| !w.contains(&pc));
        if !not_withdrawn || self.graph.method_self_lock.is_some() {
            return false;
        }
        let own = dn.frame_snapshot.filter(|&si| {
            self.graph
                .safepoints
                .get(si as usize)
                .is_some_and(|sp| sp.bci == pc)
        });
        let lone = match self.layout_guard_lone_sites.as_ref() {
            Some(sites) => sites.contains(&(pc, own)),
            None => self.layout_guard_lone_pcs.contains(&pc),
        };
        let trap_ok = if self.pc_is_in_a_spliced_body(pc) {
            self.proven_spliced_on
                && !self.sync_window_site_publishes_no_chain()
                && dn.frame_snapshot.is_some_and(|si| {
                    self.graph
                        .safepoints
                        .get(si as usize)
                        .is_some_and(|sp| sp.is_splice_state() && sp.bci == pc)
                })
        } else {
            let order_ok = lone || self.field_site_no_preceding_side_effects(pc, own);
            let sp_idx = own
                .map(|si| si as usize)
                .or_else(|| self.safepoint_first_by_bci.get(&pc).copied());
            let sp_ok = sp_idx
                .and_then(|si| self.graph.safepoints.get(si))
                .is_none_or(|sp| {
                    sp.locals
                        .iter()
                        .chain(sp.stack.iter())
                        .chain(sp.monitors.iter())
                        .all(|&v| {
                            if v == NO_NODE {
                                return true;
                            }
                            let vi = v as usize;
                            let flag = |flags: &[bool]| flags.get(vi).copied().unwrap_or(false);
                            if flag(&self.fused_lcmp)
                                || flag(&self.fused_fcmp)
                                || flag(&self.fused_cmp_unnamed)
                                || flag(&self.fused_test_and)
                            {
                                return false;
                            }
                            let Some(vn) = self.graph.nodes.get(vi) else {
                                return false;
                            };
                            if matches!(vn.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                                return true;
                            }
                            if self.assigned_gpr(v).is_none() && self.planned_slot_off(v).is_err() {
                                return false;
                            }
                            let Some(vb) = self.schedule.node_to_block.get(vi).copied() else {
                                return false;
                            };
                            if vb == block_idx {
                                block_nodes[..d_pos].contains(&v)
                            } else {
                                self.schedule.dom.dominates(vb, block_idx)
                            }
                        })
                });
            order_ok && sp_ok
        };
        if !trap_ok {
            return false;
        }
        let has_compact_row = self.graph.field_rows.contains_key(&d)
            || self.compact_fields.contains_key(&(pc, ref_node))
            || self
                .graph
                .field_row_pcs
                .get(&d)
                .is_some_and(|src| {
                    !self.graph.synthetic_field_access_pcs.contains(src)
                        && self.compact_fields.contains_key(&(*src, ref_node))
                });
        has_compact_row
    }

    /// Drop intermediate `Int`/`Long` `Add`/`Sub` home stores in callee-saved
    /// GPRs when all safepoints naming them lie in the same block at pure
    /// `Guard`s or non-rejoining compact `getfield` sites after the def.
    pub(in crate::ir_lower) fn w4_drop_non_rejoining_chain_homes_for_block(
        &mut self,
        block_idx: usize,
    ) {
        if !self.elide_unnamed_homes_on
            || self.mir_mode != MirMode::Off
            || !self.phi_copy_regs_on
            || !self.reg_alloc_on
            || !ir_publish_at_def_enabled()
            || !ir_deopt_regs_enabled()
            || !ir_skip_live_republish_enabled()
            || self.deopt_image_never_read()
        {
            return;
        }
        let Some(sl) = self.site_live.as_ref() else {
            return;
        };
        let Some(block) = self.schedule.blocks.get(block_idx) else {
            return;
        };
        if !schedule_block_cfg_has_cycle(self.schedule) {
            return;
        }
        let block_nodes = block.nodes.clone();
        let nb = self.schedule.blocks.len();
        let mut poisoned = [false; 16];
        for (id, &managed) in self.ls_managed.iter().enumerate() {
            if managed {
                for reg in self.ls_split_registers(id as NodeId, true) {
                    if let Some(cell) = poisoned.get_mut(reg as usize) {
                        *cell = true;
                    }
                }
            }
        }
        let mut recipe_blocked: HashSet<NodeId> = loop_carried_recipe_values(self.sr_map)
            .into_iter()
            .collect();
        for v in promoted_pending_deopt_named(self.graph, self.schedule) {
            recipe_blocked.insert(v);
        }
        let mut drop_nodes: Vec<NodeId> = Vec::new();
        let mut clear_spill_bcis: Vec<usize> = Vec::new();
        for (pos, &s) in block_nodes.iter().enumerate() {
            let sid = s as usize;
            let Some(sn) = self.graph.nodes.get(sid) else {
                continue;
            };
            if !matches!(sn.op, Op::Add | Op::Sub)
                || !matches!(sn.ty, IrType::Int | IrType::Long)
                || !self.reg_alloc_home_is_one_store(sn)
                || !sl.facts.contains_key(&s)
                || self.home_dropped.get(sid).copied().unwrap_or(true)
                || self.is_cold_spill_only(s)
                || self.ls_managed.get(sid).copied().unwrap_or(false)
                || self.elide_excluded.get(sid).copied().unwrap_or(true)
                || self.test_and_remat.get(sid).copied().unwrap_or(false)
                || self.fused_test_and.get(sid).copied().unwrap_or(false)
                || recipe_blocked.contains(&s)
            {
                continue;
            }
            let Some(reg) = self.assigned_gpr(s) else {
                continue;
            };
            if !IR_LOWER_LS_GPRS.contains(&reg)
                || IR_LS_CALLER_SAVED_GPRS.contains(&reg)
                || reg == DEOPT_ARG0
                || poisoned.get(reg as usize).copied().unwrap_or(true)
                || !self.deopt_image_holds_gpr(reg)
            {
                continue;
            }
            // Require every graph use of `s` to stay in `block_idx` after `s`
            // (or in the single-pred fallthrough body block `block_idx + 1`
            // before any overwrite of `reg`, e.g. sunk loop-tail accumulation).
            let node_uses_s = |u: NodeId| {
                self.graph
                    .nodes
                    .get(u as usize)
                    .is_some_and(|un| un.op != Op::Dead && un.inputs.contains(&s))
            };
            let self_phi_uses_s = block_nodes.iter().any(|&u| {
                self.graph
                    .nodes
                    .get(u as usize)
                    .is_some_and(|un| un.op == Op::Phi && un.inputs.contains(&s))
            });
            let mut outside_blocks: Vec<usize> = Vec::new();
            for b in 0..nb {
                if b == block_idx {
                    continue;
                }
                if self.schedule.blocks.get(b).is_some_and(|blk| {
                    blk.nodes
                        .iter()
                        .chain(blk.terminator.iter())
                        .any(|&u| node_uses_s(u))
                }) {
                    outside_blocks.push(b);
                }
            }
            let fallthrough_ok = if outside_blocks.is_empty() {
                true
            } else if outside_blocks.as_slice() == [block_idx + 1] {
                let next_blk = block_idx + 1;
                let nblk = &self.schedule.blocks[next_blk];
                let phi_clobbers_reg = block.successors.iter().any(|&succ| {
                    self.schedule.blocks.get(succ).is_some_and(|sblk| {
                        sblk.nodes.iter().any(|&phi| {
                            self.graph
                                .nodes
                                .get(phi as usize)
                                .is_some_and(|pn| pn.op == Op::Phi)
                                && self.assigned_gpr(phi) == Some(reg)
                        })
                    })
                });
                let last_u = nblk.nodes.iter().rposition(|&u| node_uses_s(u));
                nblk.predecessors.as_slice() == [block_idx]
                    && nblk.terminator.is_none_or(|t| !node_uses_s(t))
                    && !nblk.nodes.iter().any(|&u| {
                        self.graph
                            .nodes
                            .get(u as usize)
                            .is_some_and(|un| un.op == Op::Phi)
                    })
                    && block.successors.iter().all(|&succ| succ > block_idx)
                    && !phi_clobbers_reg
                    && !self.ls_edge_copies.iter().any(|e| {
                        (e.pred == block_idx || e.succ == next_blk)
                            && e.copies.iter().any(|&(_, r, gp)| gp && r == reg)
                    })
                    && !block_nodes[pos + 1..]
                        .iter()
                        .any(|&w| self.assigned_gpr(w) == Some(reg))
                    && last_u.is_some_and(|lu| {
                        !nblk.nodes[..lu]
                            .iter()
                            .any(|&w| self.assigned_gpr(w) == Some(reg))
                    })
            } else {
                false
            };
            if self_phi_uses_s || block.terminator.is_some_and(node_uses_s) || !fallthrough_ok {
                continue;
            }
            let mut sp_entries: Vec<(usize, usize)> = Vec::new();
            for (si, sp) in self.graph.safepoints.iter().enumerate() {
                let names_s = sp
                    .locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .copied()
                    .chain(sp.sb_virtual_nodes())
                    .any(|v| v == s);
                if names_s {
                    sp_entries.push((si, sp.bci));
                }
            }
            if sp_entries.is_empty() {
                continue;
            }
            let leaked_outside = (0..nb).any(|b| {
                if b == block_idx {
                    return false;
                }
                let Some(blk) = self.schedule.blocks.get(b) else {
                    return true;
                };
                let b_dom = self.schedule.dom.dominates(block_idx, b);
                blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    let Some(dn) = self.graph.nodes.get(nid as usize) else {
                        return false;
                    };
                    if self.node_cannot_deopt_here(dn) {
                        return false;
                    }
                    sp_entries.iter().any(|&(si, _)| {
                        dn.frame_snapshot == Some(si as u32)
                            || (b_dom
                                && dn.frame_snapshot.is_none()
                                && self.node_unnamed_publishes_safepoint(nid, dn, si))
                    })
                })
            });
            if leaked_outside {
                continue;
            }
            let earlier_or_term_match = block_nodes[..=pos]
                .iter()
                .chain(block.terminator.iter())
                .any(|&nid| {
                    let Some(dn) = self.graph.nodes.get(nid as usize) else {
                        return false;
                    };
                    !self.node_cannot_deopt_here(dn)
                        && sp_entries.iter().any(|&(si, _)| {
                            dn.frame_snapshot == Some(si as u32)
                                || (dn.frame_snapshot.is_none()
                                    && self.node_unnamed_publishes_safepoint(nid, dn, si))
                        })
                });
            if earlier_or_term_match {
                continue;
            }
            let mut sites_ok = true;
            let mut bcis_for_s: Vec<usize> = Vec::new();
            for &(si, bci) in &sp_entries {
                if self
                    .site_spill_named
                    .get(&bci)
                    .is_some_and(|vs| vs.contains(&s))
                {
                    sites_ok = false;
                    break;
                }
                let outside_has_bci = (0..nb).any(|b| {
                    b != block_idx
                        && self.schedule.blocks.get(b).is_some_and(|blk| {
                            blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                                self.graph.nodes.get(nid as usize).is_some_and(|dn| {
                                    dn.bytecode_pc == Some(bci) && !self.node_cannot_deopt_here(dn)
                                })
                            })
                        })
                }) || block.terminator.iter().any(|&nid| {
                    self.graph.nodes.get(nid as usize).is_some_and(|dn| {
                        dn.bytecode_pc == Some(bci) && !self.node_cannot_deopt_here(dn)
                    })
                });
                let mut matched_after = false;
                for (rel_idx, &d) in block_nodes[pos + 1..].iter().enumerate() {
                    let Some(dn) = self.graph.nodes.get(d as usize) else {
                        continue;
                    };
                    if self.node_cannot_deopt_here(dn) {
                        continue;
                    };
                    let matches_sp = dn.frame_snapshot == Some(si as u32)
                        || (dn.frame_snapshot.is_none()
                            && self.node_unnamed_publishes_safepoint(d, dn, si));
                    if !matches_sp {
                        continue;
                    }
                    let zgc_unarmed_safe = self
                        .zgc_unarmed_safe_blocks
                        .get(block_idx)
                        .copied()
                        .unwrap_or(false);
                    let d_pos = pos + 1 + rel_idx;
                    let array_load_ok = matches!(dn.op, Op::ArrayLoad(k) if !dn.is_volatile_access()
                        && !self.implicit_throw_plans.contains_key(&d)
                        && (!matches!(k, MemKind::Ref)
                            || (!cratonvm_types::narrow_oop::narrow_oops_enabled()
                                && !crate::x64::zgc_ref_element_load_calls_helper()
                                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                                && !self.zgc_plain_read_barrier_active())));
                    let checkcast_ok = matches!(dn.op, Op::CheckCast { .. })
                        && self.graph.catch_arm_sites.is_empty()
                        && !self.implicit_throw_plans.contains_key(&d)
                        && !self.bci_is_protected(bci)
                        && !self.bci_is_protected(self.resume_bci(bci))
                        && dn.bytecode_pc.is_none_or(|dpc| {
                            !self.bci_is_protected(dpc) && !self.bci_is_protected(self.resume_bci(dpc))
                        });
                    let unbox_ok = matches!(
                        dn.op,
                        Op::Unbox { op, .. }
                            if op.is_load()
                                && !op.is_ffm_element_read()
                                && !matches!(op, crate::ir::UnboxOp::FieldRef(_))
                    ) && !self.implicit_throw_plans.contains_key(&d)
                        && (dn.inputs.get(2).and_then(|&inp| self.graph.nodes.get(inp as usize)).is_none_or(|n| !matches!(n.op, Op::CheckCast { .. }))
                            || (self.graph.catch_arm_sites.is_empty()
                                && !self.bci_is_protected(bci)
                                && !self.bci_is_protected(self.resume_bci(bci))));
                    let node_ok = (matches!(dn.op, Op::Guard { .. })
                        && !self.implicit_throw_plans.contains_key(&d))
                        || array_load_ok
                        || checkcast_ok
                        || unbox_ok
                        || self.w4_node_is_non_rejoining_getfield(
                            d,
                            dn,
                            zgc_unarmed_safe,
                            block_idx,
                            &block_nodes,
                            d_pos,
                        );
                    if !node_ok || !self.site_live_at(s, d, false) {
                        sites_ok = false;
                        break;
                    }
                    matched_after = true;
                }
                if !sites_ok || !matched_after {
                    sites_ok = false;
                    break;
                }
                if !outside_has_bci && !bcis_for_s.contains(&bci) {
                    bcis_for_s.push(bci);
                }
            }
            if sites_ok {
                drop_nodes.push(s);
                for bci in bcis_for_s {
                    if !clear_spill_bcis.contains(&bci) {
                        clear_spill_bcis.push(bci);
                    }
                }
            }
        }
        for bci in clear_spill_bcis {
            self.site_spill_bcis.remove(&bci);
        }
        if !drop_nodes.is_empty() && self.w4_site_only_named.len() < self.graph.nodes.len() {
            self.w4_site_only_named.resize(self.graph.nodes.len(), false);
        }
        for s in drop_nodes {
            if let Some(cell) = self.home_dropped.get_mut(s as usize) {
                *cell = true;
            }
            if let Some(cell) = self.site_named.get_mut(s as usize) {
                *cell = true;
            }
            if let Some(cell) = self.w4_site_only_named.get_mut(s as usize) {
                *cell = true;
            }
            self.site_named_count += 1;
        }
    }

    /// Mirror `bind_field_receiver`'s exact GPR-residency eligibility check.
    pub(in crate::ir_lower) fn field_receiver_stays_in_gpr(&self, base: NodeId) -> bool {
        (self.reg_alloc_on || self.operand_in_place_on)
            && self.mir_mode == MirMode::Off
            && !self.carry_names(base)
            && self.resident_gpr(base).is_some_and(|reg| {
                !matches!(reg, RAX | RCX | RDX | R10 | R11) && reg != CALL_ARG_REGS[0]
            })
    }

    /// Record that `RAX` currently holds `id` (from its frame home) at `self.buf.pos()`.
    pub(in crate::ir_lower) fn note_rax_holds_node(&mut self, id: NodeId) {
        if !self.publish_reload_elide_on
            || self
                .publish_reload_excluded
                .get(id as usize)
                .copied()
                .unwrap_or(true)
            || self.resident_gpr(id).is_some()
        {
            return;
        }
        if let Ok(off) = self.slot_of_checked(id) {
            let pos = self.buf.pos();
            self.rax_home_mirror = Some((RAX, off, pos, pos));
            self.rax_home_mirror_node = Some(id);
        }
    }

    /// Preserve an intra-block `rax_home_mirror` that was valid at `pos_before`
    /// across code that did not modify `RAX` and emitted no incoming branch labels.
    pub(in crate::ir_lower) fn preserve_rax_home_mirror_from(
        &mut self,
        saved: Option<(u8, i32, usize, usize)>,
        saved_node: Option<NodeId>,
        pos_before: usize,
    ) {
        if !self.publish_reload_elide_on {
            return;
        }
        if let Some((RAX, off, _, end)) = saved {
            if end == pos_before {
                let pos = self.buf.pos();
                self.rax_home_mirror = Some((RAX, off, pos, pos));
                self.rax_home_mirror_node = saved_node;
            }
        }
    }

    pub(in crate::ir_lower) fn w4_ensure_guard_cond_slot(&mut self, cond_id: NodeId, any_fused: bool) {
        if !any_fused && !self.home_dropped.get(cond_id as usize).copied().unwrap_or(false) {
            let _ = self.slot_of(cond_id);
        }
    }
}

/// After `assign_inplace_chain_handoffs` collapses linear chains onto a single
/// GPR, fill any freed callee-saved GPRs with remaining `Int`/`Long` carried
/// values (such as loop bounds) and, when `Ref` residency is active, with
/// carried/loop-used `Ref` invariants whose ranges do not overlap existing holders.
#[allow(clippy::too_many_arguments)]
pub(in crate::ir_lower) fn w4_post_handoff_reservations(
    graph: &Graph,
    schedule: &Schedule,
    plan: &SlotPlan,
    live: &crate::regalloc::LiveModel,
    model: &crate::regalloc::MachineModel,
    split_gp_regs: &[u8],
    split_managed: &[bool],
    gp_reg_of: &mut [Option<u8>],
    carried_reserved: &mut usize,
) {
    let mut taken: Vec<u8> = gp_reg_of.iter().flatten().copied().collect();
    taken.extend_from_slice(split_gp_regs);
    taken.sort_unstable();
    taken.dedup();
    for (id, reg) in carried_reservation(graph, plan, live, &model.clobbers, gp_reg_of, &taken) {
        if let Some(slot) = gp_reg_of.get_mut(id) {
            if slot.is_none() {
                *slot = Some(reg);
                *carried_reserved += 1;
            }
        }
    }
    if !ir_ref_residency_enabled() {
        return;
    }
    let pays = ir_residency_pays_enabled();
    let n = graph.nodes.len().min(gp_reg_of.len());
    let mut use_count = vec![0u32; n];
    for node in &graph.nodes {
        for &input in &node.inputs {
            if input != NO_NODE {
                if let Some(c) = use_count.get_mut(input as usize) {
                    *c = c.saturating_add(1);
                }
            }
        }
    }
    let loop_aware = crate::regalloc::loop_phi_residency_enabled();
    let mut ref_cands: Vec<(u64, usize)> = (0..n)
        .filter(|&id| gp_reg_of[id].is_none())
        .filter(|&id| !split_managed.get(id).copied().unwrap_or(false))
        .filter(|&id| plan.node_color.get(id).copied().flatten().is_some())
        .filter(|&id| live.carried_and_read.get(id).copied().unwrap_or(false))
        .filter(|&id| {
            graph.nodes.get(id).is_some_and(|node| {
                node.ty == IrType::Ref && !matches!(node.op, Op::Const(_) | Op::Phi)
            })
        })
        .filter(|&id| {
            !pays
                || ir_residency_pays_here(
                    graph,
                    live,
                    schedule,
                    id,
                    use_count.get(id).copied().unwrap_or(0),
                )
        })
        .map(|id| (crate::regalloc::ranking_weight(live, id, loop_aware), id))
        .collect();
    ref_cands.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    for (_, id) in ref_cands {
        let (Some(pr), Some(lr)) = (
            plan.range.get(id).copied().flatten(),
            live.range.get(id).copied().flatten(),
        ) else {
            continue;
        };
        // `ir_gp_file()`, not `IR_LOWER_LS_GPRS`: the prologue saves only that file, so a
        // Win64 RSI/RDI handed out here would clobber the caller's callee-saved register.
        let chosen_reg = ir_gp_file().iter().copied().find(|&r| {
            if split_gp_regs.contains(&r) {
                return false;
            }
            if clobbered_within(&model.clobbers, pr.lo, pr.hi, crate::regalloc::PhysReg::gp(r))
                || clobbered_within(&model.clobbers, lr.lo, lr.hi, crate::regalloc::PhysReg::gp(r))
            {
                return false;
            }
            !gp_reg_of.iter().enumerate().any(|(other, &ro)| {
                if other == id || ro != Some(r) {
                    return false;
                }
                let p_ov = plan
                    .range
                    .get(other)
                    .copied()
                    .flatten()
                    .is_some_and(|or| or.overlaps(pr));
                let l_ov = live
                    .range
                    .get(other)
                    .copied()
                    .flatten()
                    .is_some_and(|or| or.lo <= lr.hi && lr.lo <= or.hi);
                p_ov || l_ov
            })
        });
        if let Some(reg) = chosen_reg {
            gp_reg_of[id] = Some(reg);
            REF_RESIDENCY_ADMITTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}
