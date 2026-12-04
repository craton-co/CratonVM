// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Overflow helpers extracted from `fast_barriers.rs` (dead-add pad remat,
//! RAX mirror/prefix-proof cleanup, and cold outlined Ref-residency reloads).

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    pub(in crate::ir_lower) fn lower_fp_const_or_conv(&mut self, id: NodeId, node: &Node) {
        match &node.op {
            Op::ConstF(bits) => {
                let slot = self.alloc_slot(id);
                self.emit_mov_rax_imm64(*bits as i64);
                self.store_rax(slot);
                self.publish_fp_from_slot(id, slot, node.ty == IrType::Double);
            }
            Op::I2F => {
                let slot = self.alloc_slot(id);
                self.gp_load_value(RAX, node.inputs[0]);
                self.buf.emit(&[0x0F, 0x57, 0xC0]);
                self.buf.emit(&[0xF3, 0x0F, 0x2A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, false);
            }
            Op::I2D => {
                let slot = self.alloc_slot(id);
                self.gp_load_value(RAX, node.inputs[0]);
                self.buf.emit(&[0x0F, 0x57, 0xC0]);
                self.buf.emit(&[0xF2, 0x0F, 0x2A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, true);
            }
            Op::L2F => {
                let slot = self.alloc_slot(id);
                self.gp_load_value(RAX, node.inputs[0]);
                self.buf.emit(&[0x0F, 0x57, 0xC0]);
                self.buf.emit(&[0xF3, 0x48, 0x0F, 0x2A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, false);
            }
            Op::L2D => {
                let slot = self.alloc_slot(id);
                self.gp_load_value(RAX, node.inputs[0]);
                self.buf.emit(&[0x0F, 0x57, 0xC0]);
                self.buf.emit(&[0xF2, 0x48, 0x0F, 0x2A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, true);
            }
            Op::F2I => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], false);
                self.buf.emit(&[0xF3, 0x0F, 0x2C, 0xC0]);
                self.emit_fp_to_int_fixup(false, false);
                self.buf.emit(&[0x48, 0x63, 0xC0]);
                self.store_rax(slot);
            }
            Op::F2L => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], false);
                self.buf.emit(&[0xF3, 0x48, 0x0F, 0x2C, 0xC0]);
                self.emit_fp_to_int_fixup(false, true);
                self.store_rax(slot);
            }
            Op::F2D => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], false);
                self.buf.emit(&[0xF3, 0x0F, 0x5A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, true);
            }
            Op::D2I => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], true);
                self.buf.emit(&[0xF2, 0x0F, 0x2C, 0xC0]);
                self.emit_fp_to_int_fixup(true, false);
                self.buf.emit(&[0x48, 0x63, 0xC0]);
                self.store_rax(slot);
            }
            Op::D2L => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], true);
                self.buf.emit(&[0xF2, 0x48, 0x0F, 0x2C, 0xC0]);
                self.emit_fp_to_int_fixup(true, true);
                self.store_rax(slot);
            }
            Op::D2F => {
                let slot = self.alloc_slot(id);
                self.fp_load_value(XMM0, node.inputs[0], true);
                self.buf.emit(&[0xF2, 0x0F, 0x5A, 0xC0]);
                self.fp_store_value(id, slot, XMM0, false);
            }
            _ => {}
        }
    }

    pub(in crate::ir_lower) fn finish_lower_data_node_publish(&mut self, id: NodeId) {
        if self.assigned_gpr(id).is_some()
            && !(ir_skip_live_republish_enabled() && self.resident_gpr(id).is_some())
            && !self.home_dropped.get(id as usize).copied().unwrap_or(false)
            && !self.is_cold_spill_only(id)
        {
            if let Some(off) = self.node_slot.get(id as usize).copied().flatten() {
                let slot = off.get() as i32;
                self.publish_gp_from_slot(id, slot);
            }
        }
    }

    pub(in crate::ir_lower) fn latch_unlowered_op_bailout(&mut self, id: NodeId) {
        let node = &self.graph.nodes[id as usize];
        let other = &node.op;
        self.latch_bailout(Bailout::with_context(
            BailoutReason::UnsupportedShape("ir_lower: op has no lowering arm"),
            format!(
                "n{id} ({other:?}, {:?}) reached lower_data_node's catch-all; \
                 emitting nothing would drop its semantics",
                node.ty
            ),
        ));
    }
    /// Cold deopt remat for `Op::Add(x, Const(imm))` with `use_count == 0`
    /// named only at safepoints of one single trapping node `d` (`Guard` or `Load`):
    /// skip emitting `ADD/LEA + MOV` in the loop body and rebuild `[rbp - slot] = x + imm`
    /// inside `d`'s cold deopt pads.
    pub(in crate::ir_lower) fn plan_dead_add_pad_remats(
        &mut self,
        recipes: &std::collections::HashSet<NodeId>,
    ) {
        if self.forced_chain_deopts {
            return;
        }
        let flag = |v: &[bool], id: NodeId| v.get(id as usize).copied().unwrap_or(false);
        let color = |id: NodeId| {
            self.slot_plan
                .node_color
                .get(id as usize)
                .copied()
                .flatten()
        };
        let mut used_pairs: std::collections::HashSet<(NodeId, NodeId)> =
            std::collections::HashSet::new();
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let (guard_bcis, entry_preheader_bcis) = self.opcost_guard_bcis();
        let mut add_plan: Vec<(NodeId, NodeId, i32, bool)> = Vec::new();
        let mut zero_pad_dead_adds: Vec<NodeId> = Vec::new();
        let all_uses_fused = |this: &Self, a: NodeId| -> bool {
            let users = this.graph.users_of(a);
            !users.is_empty()
                && users.iter().all(|&u| {
                    this.fused_index_and
                        .get(u as usize)
                        .copied()
                        .flatten()
                        .is_some()
                })
        };
        for (cur_b, block) in self.schedule.blocks.iter().enumerate() {
            for (apos, &a) in block.nodes.iter().enumerate() {
                let Some(an) = self.graph.nodes.get(a as usize) else {
                    continue;
                };
                let zero_uses = self.use_count.get(a as usize).copied() == Some(0);
                let only_fused = !zero_uses && an.ty == IrType::Int && all_uses_fused(self, a);
                let tail_only_to_fused = only_fused
                    && self
                        .tail_carry_of
                        .get(a as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|c| {
                            self.fused_index_and
                                .get(c as usize)
                                .copied()
                                .flatten()
                                .is_some_and(|(fx, _)| fx == a)
                        });
                if an.op != Op::Add
                    || !matches!(an.ty, IrType::Int | IrType::Long)
                    || an.inputs.len() != 2
                    || (!zero_uses && !only_fused)
                    || flag(&self.test_and_remat, a)
                    || flag(&self.fused_test_and, a)
                    || flag(&self.ls_managed, a)
                    || (!only_fused && flag(&self.home_dropped, a))
                    || flag(&self.elide_excluded, a)
                    || self.assigned_xmm(a).is_some()
                    || recipes.contains(&a)
                    || self.carry_names(a)
                    || self.carry_of.get(a as usize).copied().flatten().is_some()
                    || (self.tail_carry_of.get(a as usize).copied().flatten().is_some()
                        && !tail_only_to_fused)
                {
                    continue;
                }
                if only_fused && !flag(&self.deopt_named_reachable, a) {
                    zero_pad_dead_adds.push(a);
                    continue;
                }
                if !flag(&self.deopt_named, a)
                    || (!only_fused && flag(&self.home_dropped, a))
                    || self.planned_slot_off(a).is_err()
                {
                    continue;
                }
                let (x, imm) = match (self.alu_imm32(an.inputs[1]), self.alu_imm32(an.inputs[0])) {
                    (Some(imm), _) => (an.inputs[0], imm),
                    (None, Some(imm)) => (an.inputs[1], imm),
                    (None, None) => continue,
                };
                let x_in_frame = !flag(&self.home_dropped, x)
                    && !self.is_cold_spill_only(x)
                    && self.planned_slot_off(x).is_ok();
                let x_in_saved_gpr = self
                    .assigned_gpr(x)
                    .is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r));
                let x_reg_deopt_ok = x_in_saved_gpr
                    && (!flag(&self.ls_managed, x)
                        || self.deopt_nameable.get(x as usize).copied().unwrap_or(false));
                if x == NO_NODE
                    || self.value_flow.is_absorbed(x)
                    || self.is_dropped_const(x)
                    || (!x_in_frame && !x_reg_deopt_ok)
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
                // Resolve every live safepoint snapshot naming `a` to trapping nodes
                // in `block.nodes[apos + 1..]` or a single-predecessor successor.
                // Dead copy-frame snapshots with no trapping users (and outside
                // loop-header polls) are ignored.
                let single_succ: Option<usize> = (block.successors.len() == 1
                    && block.terminator.is_none_or(|tid| {
                        self.graph
                            .nodes
                            .get(tid as usize)
                            .is_some_and(|tn| op_cannot_deopt(&tn.op))
                    }))
                .then(|| {
                    let sb = block.successors[0];
                    (sb != cur_b
                        && self
                            .schedule
                            .blocks
                            .get(sb)
                            .is_some_and(|sblk| sblk.predecessors == [cur_b]))
                    .then_some(sb)
                })
                .flatten();
                let check_empty_consulted = !only_fused && flag(&self.deopt_named_reachable, a);
                let mut targets: Vec<(bool, usize, NodeId)> = Vec::new();
                let mut ok = true;
                let mut any_named_sp = false;
                for (si, sp) in self.graph.safepoints.iter().enumerate() {
                    let in_sb = sp.sb_virtual_nodes().any(|v| v == a);
                    let names_a = in_sb
                        || sp.locals.contains(&a)
                        || sp.stack.contains(&a)
                        || sp.monitors.contains(&a);
                    if !names_a {
                        continue;
                    }
                    if in_sb
                        || poll_header_bcis.contains(&sp.bci)
                        || (check_empty_consulted
                            && sp_users[si].is_empty()
                            && self.opcost_empty_sp_consulted(
                                si,
                                sp.bci,
                                &guard_bcis,
                                &entry_preheader_bcis,
                            ))
                    {
                        ok = false;
                        break;
                    }
                    if sp_users[si].is_empty() {
                        continue;
                    }
                    any_named_sp = true;
                    for &(tb, d) in &sp_users[si] {
                        let (in_succ, dpos) = if tb == cur_b {
                            let Some(rel_pos) = block.nodes[apos + 1..].iter().position(|&n| n == d)
                            else {
                                ok = false;
                                break;
                            };
                            (false, apos + 1 + rel_pos)
                        } else if Some(tb) == single_succ {
                            let Some(spos) = self.schedule.blocks[tb]
                                .nodes
                                .iter()
                                .position(|&n| n == d)
                            else {
                                ok = false;
                                break;
                            };
                            (true, spos)
                        } else {
                            ok = false;
                            break;
                        };
                        if !targets.iter().any(|&(_, _, prev)| prev == d) {
                            targets.push((in_succ, dpos, d));
                        }
                    }
                    if !ok {
                        break;
                    }
                }
                if ok && !any_named_sp {
                    zero_pad_dead_adds.push(a);
                    continue;
                }
                if !ok || targets.is_empty() {
                    continue;
                }
                let all_targets_ok = targets.iter().all(|&(_, _, d)| {
                    self.deopt_node_admits_pad_remat(d, &self.graph.nodes[d as usize], true)
                });
                if !all_targets_ok {
                    continue;
                }
                let max_cur_dpos = targets
                    .iter()
                    .filter(|&&(in_succ, _, _)| !in_succ)
                    .map(|&(_, dp, _)| dp)
                    .max();
                let max_succ_dpos = targets
                    .iter()
                    .filter(|&&(in_succ, _, _)| in_succ)
                    .map(|&(_, dp, _)| dp)
                    .max();
                let (x_color, x_gp) = (color(x), self.assigned_gpr(x));
                let clobbers_x = |later: NodeId| {
                    let c = color(later);
                    let r = self.assigned_gpr(later);
                    let frame_bad = c.is_some() && c == x_color;
                    let reg_bad = x_in_saved_gpr && r.is_some() && r == x_gp;
                    if x_in_frame && x_in_saved_gpr {
                        frame_bad && reg_bad
                    } else if x_in_frame {
                        frame_bad
                    } else {
                        reg_bad
                    }
                };
                let clobbered = if let (Some(sb), Some(sdp)) = (single_succ, max_succ_dpos) {
                    block.nodes[apos + 1..].iter().copied().any(clobbers_x)
                        || self.schedule.blocks[sb].nodes[..=sdp]
                            .iter()
                            .copied()
                            .any(clobbers_x)
                } else if let Some(cdp) = max_cur_dpos {
                    block.nodes[apos + 1..=cdp]
                        .iter()
                        .copied()
                        .any(clobbers_x)
                } else {
                    continue;
                };
                if clobbered {
                    continue;
                }
                for &(_, _, d) in &targets {
                    if used_pairs.insert((a, d)) {
                        add_plan.push((a, d, imm, an.ty == IrType::Long));
                    }
                }
            }
        }
        for a in zero_pad_dead_adds {
            if let Some(cell) = self.test_and_remat.get_mut(a as usize) {
                *cell = true;
            }
            if let Some(cell) = self.gp_reg_of.get_mut(a as usize) {
                *cell = None;
            }
            if let Some(cell) = self.tail_carry_of.get_mut(a as usize) {
                *cell = None;
            }
        }
        for (a, d, imm, wide) in add_plan {
            self.record_dead_add_pad_remat(a, d, imm, wide, true);
        }
    }

    pub(in crate::ir_lower) fn deopt_node_admits_pad_remat(
        &self,
        d: NodeId,
        dn: &Node,
        allow_store: bool,
    ) -> bool {
        let Some(tbci) = dn.bytecode_pc else {
            return false;
        };
        let no_catch_or_call_throw = self.graph.catch_arm_sites.is_empty()
            && !u32::try_from(tbci).is_ok_and(|tb| {
                self.graph.call_throw_sites.iter().any(|s| s.bci == tb)
            });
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
            Op::Load(_) => {
                !dn.is_volatile_access()
                    && !self.implicit_throw_plans.contains_key(&d)
                    && dn.inputs.get(2).is_some_and(|&base| {
                        self.check_elision.null_elided(d)
                            || self.receiver_already_non_null(base)
                            || no_catch_or_call_throw
                    })
            }
            Op::Store(_) | Op::ArrayLoad(_) | Op::ArrayStore(_) | Op::Unbox { .. }
                if allow_store =>
            {
                !self.implicit_throw_plans.contains_key(&d) && no_catch_or_call_throw
            }
            _ => false,
        }
    }

    pub(in crate::ir_lower) fn record_dead_add_pad_remat(
        &mut self,
        a: NodeId,
        d: NodeId,
        imm: i32,
        wide: bool,
        clear_gpr: bool,
    ) {
        if let Some(cell) = self.test_and_remat.get_mut(a as usize) {
            *cell = true;
        }
        if clear_gpr {
            if let Some(cell) = self.gp_reg_of.get_mut(a as usize) {
                *cell = None;
            }
            if let Some(cell) = self.tail_carry_of.get_mut(a as usize) {
                *cell = None;
            }
        }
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

    /// Attach a [`PadRemat`] (`is_add: true`) to any cold deopt pads pushed
    /// while lowering `deopt_id`.
    pub(in crate::ir_lower) fn attach_add_pad_remats(
        &mut self,
        deopt_id: NodeId,
        pads_before: usize,
    ) {
        if pads_before >= self.deopt_pads.len() {
            return;
        }
        let primary = self
            .test_guard_cond
            .get(deopt_id as usize)
            .copied()
            .flatten();
        let extras = self
            .extra_dead_add_remats
            .get(&deopt_id)
            .cloned()
            .unwrap_or_default();
        if primary.is_none() && extras.is_empty() {
            return;
        }
        let mut built: Vec<PadRemat> = Vec::new();
        for (a, imm, wide) in primary.into_iter().chain(extras) {
            if imm == 0 && !self.test_and_remat.get(a as usize).copied().unwrap_or(false) {
                let Some(reg) = self.resident_gpr(a) else {
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: a },
                        format!("n{a}: cold spill pad missing resident GPR"),
                    ));
                    return;
                };
                let Ok(slot) = self.slot_of_checked(a) else {
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: a },
                        format!("n{a}: cold spill pad missing home slot"),
                    ));
                    return;
                };
                built.push(PadRemat {
                    x_loc: XLoc::Reg(reg),
                    imm: 0,
                    wide,
                    slot,
                    is_add: true,
                });
                continue;
            }
            let Some(an) = self.graph.nodes.get(a as usize) else {
                continue;
            };
            if an.op != Op::Add || an.inputs.len() != 2 {
                continue;
            }
            let x = match (self.alu_imm32(an.inputs[1]), self.alu_imm32(an.inputs[0])) {
                (Some(v), _) if v == imm => an.inputs[0],
                (_, Some(v)) if v == imm => an.inputs[1],
                _ => continue,
            };
            let frame_ok = !self.is_dropped_const(x)
                && !self.home_dropped.get(x as usize).copied().unwrap_or(true)
                && !self.is_cold_spill_only(x);
            let x_loc = if let Some(r) = self
                .resident_gpr(x)
                .filter(|&r| IR_LOWER_LS_GPRS.contains(&r))
            {
                XLoc::Reg(r)
            } else if frame_ok {
                match self.slot_of_checked(x) {
                    Ok(off) => XLoc::Frame(off),
                    Err(_) => {
                        self.latch_bailout(Bailout::with_context(
                            BailoutReason::UnallocatedValue { node: x },
                            format!("n{a}: pad add-remat missing frame slot for n{x}"),
                        ));
                        return;
                    }
                }
            } else {
                self.latch_bailout(Bailout::with_context(
                    BailoutReason::UnallocatedValue { node: x },
                    format!("n{a}: pad add-remat missing resident/frame input n{x}"),
                ));
                return;
            };
            let slot = match self.slot_of_checked(a) {
                Ok(s) => s,
                Err(_) => {
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: a },
                        format!("n{a}: pad add-remat missing home slot"),
                    ));
                    return;
                }
            };
            built.push(PadRemat {
                x_loc,
                imm,
                wide,
                slot,
                is_add: true,
            });
        }
        for i in pads_before..self.deopt_pads.len() {
            let patch = self.deopt_pads[i].0;
            for &remat in &built {
                self.push_pad_remat_unique(patch, remat);
            }
        }
    }

    pub(in crate::ir_lower) fn push_pad_remat_unique(&mut self, patch: usize, remat: PadRemat) {
        if self
            .deopt_pad_remats
            .get(&patch)
            .is_some_and(|e| e.slot == remat.slot)
            || self
                .extra_pad_remats
                .get(&patch)
                .is_some_and(|v| v.iter().any(|e| e.slot == remat.slot))
        {
            return;
        }
        if let std::collections::hash_map::Entry::Vacant(e) = self.deopt_pad_remats.entry(patch) {
            e.insert(remat);
        } else {
            self.extra_pad_remats.entry(patch).or_default().push(remat);
        }
    }

    pub(in crate::ir_lower) fn attach_and_zero_guard_remats(
        &mut self,
        guard_id: NodeId,
        cond_id: NodeId,
        at: XLoc,
        imm: i32,
        wide: bool,
        and_pads_before: usize,
        pads_before: usize,
    ) {
        let remat = |i: NodeId| self.test_and_remat.get(i as usize).copied();
        let and_node = self
            .graph
            .nodes
            .get(cond_id as usize)
            .and_then(|c| c.inputs.iter().copied().find(|&i| remat(i) == Some(true)));
        if let Some(a) = and_node {
            match (
                self.slot_of_checked(a),
                self.deopt_pads.get(and_pads_before..),
            ) {
                (Ok(slot), Some(pads)) if !pads.is_empty() => {
                    let r = PadRemat {
                        x_loc: at,
                        imm,
                        wide,
                        slot,
                        is_add: false,
                    };
                    let patches: Vec<usize> = pads.iter().map(|&(p, _)| p).collect();
                    for patch in patches {
                        self.push_pad_remat_unique(patch, r);
                    }
                }
                _ => self.latch_bailout(Bailout::with_context(
                    BailoutReason::UnallocatedValue { node: a },
                    format!("n{a}: its guard's pad cannot rebuild its home"),
                )),
            }
        }
        if let Some(obj) = self.non_null_guard_receiver(cond_id) {
            self.note_receiver_non_null(obj);
        }
        self.attach_add_pad_remats(guard_id, pads_before);
    }

    /// Attach a cold [`PadRemat`] spilling live `RDX` to `slot` on every
    /// deopt pad pushed since `pads_before`.
    pub(in crate::ir_lower) fn attach_rdx_pad_remats(&mut self, slot: i32, pads_before: usize) {
        if pads_before >= self.deopt_pads.len() {
            return;
        }
        let remat = PadRemat {
            x_loc: XLoc::Reg(RDX),
            imm: 0,
            wide: true,
            slot,
            is_add: true,
        };
        let patches: Vec<usize> = self.deopt_pads[pads_before..]
            .iter()
            .map(|&(p, _)| p)
            .collect();
        for patch in patches {
            self.push_pad_remat_unique(patch, remat);
        }
    }

    /// JIT rx27 wave 6: rebuild a [`PadRemat`]'s home word, first thing in its
    /// deopt pad. Clobbers RAX and the flags only (or nothing when `imm == 0`
    /// and `is_add` for a cold register-home spill).
    pub(in crate::ir_lower) fn emit_pad_remat(&mut self, r: PadRemat) {
        if r.is_add && r.imm == 0 {
            if let XLoc::Reg(reg) = r.x_loc {
                self.store_abi_reg_raw(reg, r.slot);
                return;
            }
        }
        match r.x_loc {
            XLoc::Reg(reg) => self.emit_mov_reg_reg64(RAX, reg),
            XLoc::Frame(off) => self.load_reg_from_frame(RAX, off),
            XLoc::Rax => {}
        }
        // ADD (0x05) or AND (0x25) RAX/EAX, imm32.
        let opcode = if r.is_add { 0x05 } else { 0x25 };
        if r.wide {
            self.buf.emit(&[0x48, opcode]);
        } else {
            self.buf.emit(&[opcode]);
        }
        self.buf.emit(&r.imm.to_le_bytes());
        let mut bytes = FrameAccess::new();
        enc_frame_store(RAX, r.slot, &mut bytes);
        self.buf.emit(bytes.as_slice());
    }

    pub(in crate::ir_lower) fn is_rax_home_mirror_at_pos(&self, id: NodeId) -> bool {
        self.publish_reload_elide_on
            && !self
                .publish_reload_excluded
                .get(id as usize)
                .copied()
                .unwrap_or(true)
            && self.slot_of_checked(id).ok().is_some_and(|off| {
                self.rax_home_mirror.is_some_and(|(src, home, _, end)| {
                    src == RAX && home == off && end == self.buf.pos()
                })
            })
    }

    pub(in crate::ir_lower) fn should_commute_binop_to_rax(
        &self,
        id: NodeId,
        a: NodeId,
        b: NodeId,
    ) -> bool {
        if self.alu_imm32(a).is_some()
            || self.carry_names(a)
            || matches!(self.tail_carry, Some((p, _, _)) if p == a)
            || self.resident_gpr(a) == Some(RAX)
            || self.is_rax_home_mirror_at_pos(a)
        {
            return false;
        }
        matches!(self.live_carry, Some((p, c, RAX, _)) if p == b && c == id)
            || matches!(self.tail_carry, Some((p, c, _)) if p == b && c == id)
            || self.resident_gpr(b) == Some(RAX)
            || self.is_rax_home_mirror_at_pos(b)
    }

    pub(in crate::ir_lower) fn binop_operands_rax_first(
        &self,
        id: NodeId,
        a: NodeId,
        b: NodeId,
    ) -> (NodeId, NodeId) {
        if self.should_commute_binop_to_rax(id, a, b) {
            (b, a)
        } else {
            (a, b)
        }
    }

    pub(in crate::ir_lower) fn collect_exempt_prefix_rax_ops(
        &mut self,
        code: &[u8],
        base: u64,
        exempt: &mut std::collections::HashSet<usize>,
        is_publish_reload: bool,
    ) {
        if self.prefix_rax_proofs.is_empty() {
            return;
        }
        let jmps: std::collections::HashSet<usize> =
            self.prefix_rax_proofs.iter().map(|&(j, _, _)| j).collect();
        let none = std::collections::HashSet::new();
        let into_jmps = home_reload_targets_except(code, base, &jmps, &none);
        let mut bad: Vec<NodeId> = Vec::new();
        for &(j, op, prod) in &self.prefix_rax_proofs {
            if into_jmps.contains(&j) {
                let matches_verifier = if is_publish_reload {
                    self.publish_reload_elides.iter().any(|&(_, p)| p == prod)
                } else {
                    self.tail_carry_points.iter().any(|&(_, p)| p == prod)
                };
                if matches_verifier {
                    bad.push(prod);
                }
            } else {
                exempt.insert(op);
            }
        }
        bad.sort_unstable();
        bad.dedup();
        for prod in bad {
            if is_publish_reload {
                self.publish_reload_refused += 1;
            } else {
                self.tail_carries_refused += 1;
            }
            self.latch_bailout(Bailout::with_context(
                BailoutReason::UnallocatedValue { node: prod },
                format!("n{prod}'s elided home store: a branch reaches its prefix's hit JMP"),
            ));
        }
    }

    /// Collect `(register, home)` pairs for live, non-home-dropped `Ref` GP
    /// registers so an outlined `Op::Load` tail can reload them only if the
    /// cold helper runs, preserving fast-path `Ref` register residency.
    pub(in crate::ir_lower) fn cold_ref_reloads_here(
        &self,
        exclude_reg: Option<u8>,
        lazy_spills: &[(u8, i32)],
    ) -> (Vec<(u8, i32)>, u16) {
        if !self.ref_residency_on {
            return (Vec::new(), 0);
        }
        let mut reloads = Vec::new();
        let mut kept_mask = 0u16;
        for (slot_idx, owner_opt) in self.gp_reg_owner.iter().enumerate() {
            let Some(owner) = *owner_opt else {
                continue;
            };
            let reg = slot_idx as u8;
            if Some(reg) == exclude_reg
                || !self.gp_reg_live.get(owner as usize).copied().unwrap_or(false)
                || self.graph.nodes.get(owner as usize).map(|n| n.ty) != Some(IrType::Ref)
            {
                continue;
            }
            if lazy_spills.iter().any(|&(r, _)| r == reg) {
                kept_mask |= 1u16 << slot_idx;
                continue;
            }
            if self.home_dropped.get(owner as usize).copied().unwrap_or(false)
                || self.ls_managed.get(owner as usize).copied().unwrap_or(false)
                || self.cold_spill_nodes.contains(&owner)
            {
                continue;
            }
            if let Ok(home) = self.slot_of_checked(owner) {
                reloads.push((reg, home));
                kept_mask |= 1u16 << slot_idx;
            }
        }
        (reloads, kept_mask)
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "fast_barriers_extras_tests.rs"]
mod tests;
