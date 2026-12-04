// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {

    pub(in crate::ir_lower) fn non_null_guard_receiver(&self, cond_id: NodeId) -> Option<NodeId> {
        let cond = self.graph.nodes.get(cond_id as usize)?;
        if let Some((recv, _)) = self.exact_class_from_guard_cond(cond) {
            return Some(recv);
        }
        if matches!(cond.op, Op::Cmp(CmpOp::Ne)) && cond.inputs.len() == 2 {
            let is_zero = |x: NodeId| {
                self.graph
                    .nodes
                    .get(x as usize)
                    .is_some_and(|n| matches!(n.op, Op::Const(0)))
            };
            let recv = if is_zero(cond.inputs[1]) {
                Some(cond.inputs[0])
            } else if is_zero(cond.inputs[0]) {
                Some(cond.inputs[1])
            } else {
                None
            }?;
            if self
                .graph
                .nodes
                .get(recv as usize)
                .is_some_and(|n| n.ty == IrType::Ref)
            {
                return Some(recv);
            }
        }
        None
    }

    pub(in crate::ir_lower) fn dominating_guard_proves_non_null(
        &self,
        base: NodeId,
        block: usize,
    ) -> bool {
        let dom = &self.schedule.dom;
        if !dom.is_reachable(block) {
            return false;
        }
        let target_canon = self.field_proof_canon(base);
        let entries = self.field_proof_entry_blocks();
        let no_throw_entries =
            self.call_throw_entry_blocks.is_empty() && self.graph.catch_arm_sites.is_empty();
        for (tb, blk) in self.schedule.blocks.iter().enumerate() {
            if !dom.is_reachable(tb) || !dom.dominates(tb, block) {
                continue;
            }
            if tb != block && !no_throw_entries {
                continue;
            }
            if tb != block
                && entries.iter().any(|&e| {
                    e != tb
                        && Self::osr_entry_can_reach(self.schedule, e, Some(tb), block, true)
                })
            {
                continue;
            }
            for &nid in &blk.nodes {
                if tb == block && Some(nid) == self.cur_def {
                    break;
                }
                let Some(n) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if !matches!(n.op, Op::Guard { .. }) || n.inputs.len() < 2 {
                    continue;
                }
                if let Some(recv) = self.non_null_guard_receiver(n.inputs[1]) {
                    if recv == base || self.field_proof_canon(recv) == target_canon {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub(in crate::ir_lower) fn value_known_non_null_at(
        &self,
        base: NodeId,
        block: usize,
    ) -> bool {
        self.receiver_already_non_null(base)
            || self.block_guard_proves_non_null(base)
            || self.dominating_guard_proves_non_null(base, block)
            || self.dominating_instanceof_proves_non_null(base, block)
    }

    pub(in crate::ir_lower) fn exact_class_guard_already_proven(
        &self,
        recv: NodeId,
        cid: u32,
        block: usize,
    ) -> bool {
        self.dominating_exact_class(recv, block) == Some(cid)
            || self.unbox_exact_class_proven(recv, cid)
            || (self.value_known_non_null_at(recv, block)
                && self.exact_class_if_non_null(recv, block) == Some(cid))
    }

    pub(in crate::ir_lower) fn try_elide_fused_exact_class_guard(&mut self, cond_id: NodeId) -> bool {
        let Some((class_id, recv)) = self.fused_guard_exact_class_info(cond_id) else {
            return false;
        };
        if self.exact_class_guard_already_proven(recv, class_id, self.cur_lower_block) {
            self.note_fused_exact_class_guard_proven(recv, class_id);
            return true;
        }
        false
    }

    pub(in crate::ir_lower) fn unbox_exact_if_non_null(
        &self,
        recv: NodeId,
        class_id: u32,
        class_proven: bool,
    ) -> bool {
        if class_proven {
            return false;
        }
        let canon = self.field_proof_canon(recv);
        self.checkcast_null_or_exact_proven.contains(&(recv, class_id))
            || self.checkcast_null_or_exact_proven.contains(&(canon, class_id))
            || self.array_load_exact_elem_class(recv) == Some(class_id)
            || (canon != recv && self.array_load_exact_elem_class(canon) == Some(class_id))
    }

    pub(in crate::ir_lower) fn note_store_receiver_exact_class_compact_proven(
        &mut self,
        base: NodeId,
    ) {
        let b = self.cur_lower_block;
        self.note_receiver_non_null(base);
        if let Some(cid) = self.exact_class_if_non_null(base, b) {
            self.note_exact_class_compact_proven(base, cid, b);
        }
    }

    pub(in crate::ir_lower) fn note_fused_exact_class_guard_proven(
        &mut self,
        recv: NodeId,
        cid: u32,
    ) {
        self.note_fused_exact_class_guard_proven_opt(recv, cid, false);
    }

    pub(in crate::ir_lower) fn note_fused_exact_class_guard_proven_opt(
        &mut self,
        recv: NodeId,
        cid: u32,
        prove_compact: bool,
    ) {
        self.note_receiver_non_null(recv);
        self.note_exact_class_compact_proven(recv, cid, self.cur_lower_block);
        if !self.checkcast_null_or_exact_proven.contains(&(recv, cid)) {
            self.checkcast_null_or_exact_proven.push((recv, cid));
        }
        if crate::ir::ir_unbox_guard_cse_enabled()
            && !self.unbox_class_proven.contains(&(recv, cid))
        {
            self.unbox_class_proven.push((recv, cid));
        }
        if prove_compact {
            if let Some(block) = self.field_proof_block() {
                if !self.compact_proven.contains(&(recv, block)) {
                    self.compact_proven.push((recv, block));
                }
            }
        }
    }

    /// Fuse single-use in-block `Op::And(x, mask)` into array index formation
    /// (`gp_load_index_rcx`), skipping the intermediate home store and reload.
    pub(in crate::ir_lower) fn fused_add_base_imm(&self, x: NodeId) -> Option<(NodeId, i32)> {
        let xn = self.graph.nodes.get(x as usize)?;
        if xn.op != Op::Add || xn.ty != IrType::Int || xn.inputs.len() != 2 {
            return None;
        }
        match (self.alu_imm32(xn.inputs[1]), self.alu_imm32(xn.inputs[0])) {
            (Some(imm), _) if xn.inputs[0] != NO_NODE => Some((xn.inputs[0], imm)),
            (None, Some(imm)) if xn.inputs[1] != NO_NODE => Some((xn.inputs[1], imm)),
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn gpr_never_reloaded_from_home(
        &self,
        id: NodeId,
        span: &[NodeId],
    ) -> bool {
        let Some(reg) = self.assigned_gpr(id) else {
            return false;
        };
        if !IR_LOWER_LS_GPRS.contains(&reg) || IR_LS_CALLER_SAVED_GPRS.contains(&reg) {
            return false;
        }
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        if !matches!(node.ty, IrType::Int | IrType::Long) {
            return false;
        }
        if self.ls_managed.get(id as usize).copied().unwrap_or(true)
            || self.cold_spill_nodes.contains(&id)
            || self.carry_names(id)
        {
            return false;
        }
        !span.iter().any(|&later| {
            self.assigned_gpr(later) == Some(reg)
                || self.ls_at.get(later as usize).is_some_and(|ts| {
                    ts.iter().any(|t| t.destination() == Some((reg, true)))
                })
        })
    }

    fn blocks_on_paths_between(&self, hdr_b: usize, cur_b: usize) -> Option<Vec<usize>> {
        if hdr_b == cur_b {
            return Some(Vec::new());
        }
        let nb = self.schedule.blocks.len();
        if hdr_b >= nb
            || cur_b >= nb
            || !self.schedule.dom.is_reachable(hdr_b)
            || !self.schedule.dom.is_reachable(cur_b)
            || !self.schedule.dom.dominates(hdr_b, cur_b)
        {
            return None;
        }
        let term_ok = |b: usize| -> bool {
            self.schedule.blocks.get(b).is_some_and(|blk| {
                blk.terminator.is_none_or(|tid| {
                    self.graph
                        .nodes
                        .get(tid as usize)
                        .is_some_and(|tn| op_cannot_deopt(&tn.op) || tn.op == Op::If)
                })
            })
        };
        if !term_ok(hdr_b) {
            return None;
        }
        let mut visited = vec![false; nb];
        visited[cur_b] = true;
        let mut work = vec![cur_b];
        let mut between = Vec::new();
        while let Some(b) = work.pop() {
            let blk = self.schedule.blocks.get(b)?;
            if blk.predecessors.is_empty() {
                return None;
            }
            for &p in &blk.predecessors {
                if p == hdr_b {
                    continue;
                }
                if p >= nb
                    || !self.schedule.dom.is_reachable(p)
                    || !self.schedule.dom.dominates(hdr_b, p)
                    || !term_ok(p)
                {
                    return None;
                }
                if !visited[p] {
                    visited[p] = true;
                    between.push(p);
                    work.push(p);
                }
            }
        }
        Some(between)
    }

    fn edge_copies_clobber_gpr(
        &self,
        start_b: usize,
        between: &[usize],
        cur_b: usize,
        gp: u8,
    ) -> bool {
        self.ls_edge_copies.iter().any(|e| {
            (e.pred == start_b || between.contains(&e.pred))
                && (e.succ == cur_b || between.contains(&e.succ))
                && e.copies.iter().any(|&(_, r, is_gp)| is_gp && r == gp)
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn val_live_across_span(
        &self,
        val: NodeId,
        start_b: usize,
        start_after_pos: Option<usize>,
        between: &[usize],
        cur_b: usize,
        cpos: usize,
        idx: NodeId,
        ignore_fused: bool,
        src_carried: bool,
        require_caller_transparent: bool,
    ) -> bool {
        let val_color = self.slot_plan.node_color.get(val as usize).copied().flatten();
        let val_gp = self.assigned_gpr(val);
        if start_b != cur_b
            && val_gp.is_some_and(|g| self.edge_copies_clobber_gpr(start_b, between, cur_b, g))
        {
            return false;
        }
        let has_home = !self.home_dropped.get(val as usize).copied().unwrap_or(true);
        let dropped_const = self.is_dropped_const(val);
        let cs_only = !has_home
            && !dropped_const
            && val_gp.is_some_and(|r| !IR_LOWER_LS_GPRS.contains(&r));

        let check_slice = |slice: &[NodeId]| -> bool {
            let never_reloaded = self.gpr_never_reloaded_from_home(val, slice);
            slice.iter().copied().any(|later| {
                if ignore_fused
                    && (later == idx
                        || self.fused_test_and.get(later as usize).copied().unwrap_or(false)
                        || self.test_and_remat.get(later as usize).copied().unwrap_or(false)
                        || self.fused_i2l.get(later as usize).copied().unwrap_or(false)
                        || self
                            .fused_i2l_dropped_ands
                            .get(later as usize)
                            .copied()
                            .unwrap_or(false)
                        || self
                            .fused_index_and
                            .get(later as usize)
                            .copied()
                            .flatten()
                            .is_some())
                {
                    return false;
                }
                let ln = self.graph.nodes.get(later as usize);
                if ignore_fused
                    && ln.is_some_and(|n| {
                        matches!(
                            n.op,
                            Op::Const(_) | Op::ConstF(_) | Op::KeepAlive | Op::OsrMemory
                        )
                    })
                {
                    return false;
                }
                let c = self
                    .slot_plan
                    .node_color
                    .get(later as usize)
                    .copied()
                    .flatten();
                let r = self.assigned_gpr(later);
                let later_writes_home = later != idx
                    && !self.home_dropped.get(later as usize).copied().unwrap_or(false);
                let cs_clobbered = if require_caller_transparent {
                    val_gp.is_some_and(|rx| {
                        !IR_LOWER_LS_GPRS.contains(&rx)
                            && ln.is_some_and(|n| !ir_op_caller_saved_transparent(n))
                    })
                } else {
                    (src_carried
                        || val_gp.is_some_and(|g| IR_LS_CALLER_SAVED_GPRS.contains(&g)))
                        && !self.ref_node_never_runs_gc(later)
                };
                let homeless_trap = require_caller_transparent
                    && (cs_only || (!has_home && !dropped_const && val_gp.is_none()))
                    && ln.is_some_and(|n| {
                        !self.node_id_cannot_deopt_here(later, n)
                            && !matches!(
                                n.op,
                                Op::ArrayLoad(_) | Op::ArrayLength | Op::Guard { .. }
                            )
                    });
                (later_writes_home && !never_reloaded && c.is_some() && c == val_color)
                    || (r.is_some() && r == val_gp)
                    || cs_clobbered
                    || homeless_trap
            })
        };

        let start_nodes = &self.schedule.blocks[start_b].nodes;
        let first_idx = start_after_pos.map_or(0, |p| p + 1);
        if start_b == cur_b {
            !check_slice(&start_nodes[first_idx..cpos])
        } else {
            if check_slice(&start_nodes[first_idx..]) {
                return false;
            }
            for &mb in between {
                if check_slice(&self.schedule.blocks[mb].nodes) {
                    return false;
                }
            }
            !check_slice(&self.schedule.blocks[cur_b].nodes[..cpos])
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_spread_and_index(
        &self,
        def_b: usize,
        pred_apos: usize,
        cur_b: usize,
        cpos: usize,
        cnode: &Node,
        idx: NodeId,
        inode: &Node,
        trap_reach: &mut Option<SafepointTrapReach>,
    ) -> Option<(NodeId, NodeId, NodeId, NodeId, u32)> {
        if !matches!(cnode.op, Op::ArrayLoad(_) | Op::ArrayStore(_)) {
            return None;
        }
        let block = self.schedule.blocks.get(def_b)?;
        let node_eligible = |nid: NodeId| -> bool {
            let i = nid as usize;
            let split_bound = self.ls_managed.get(i).copied().unwrap_or(false)
                || self.phi_coalesced_src.get(i).copied().unwrap_or(false)
                || self.ls_at.iter().any(|ts| ts.iter().any(|t| t.node() == nid))
                || self
                    .ls_edge_copies
                    .iter()
                    .any(|e| e.copies.iter().any(|&(n, _, _)| n == nid));
            self.use_count.get(i).copied() == Some(1)
                && !split_bound
                && self.assigned_xmm(nid).is_none()
                && !self.carry_names(nid)
                && !self.test_and_remat.get(i).copied().unwrap_or(false)
                && !self.fused_test_and.get(i).copied().unwrap_or(false)
                && !self.elide_excluded.get(i).copied().unwrap_or(false)
        };
        let not_in_trap = |nid: NodeId, reach: &mut Option<SafepointTrapReach>| -> bool {
            let named = self
                .deopt_named_reachable
                .get(nid as usize)
                .copied()
                .unwrap_or(true);
            let unreached = self.elide_unnamed_homes_on
                && !self.elide_reach.get(nid as usize).copied().unwrap_or(true)
                && !self.elide_held.get(nid as usize).copied().unwrap_or(true)
                && !self.elide_excluded.get(nid as usize).copied().unwrap_or(true);
            if !named || unreached {
                return true;
            }
            let r = reach.get_or_insert_with(|| self.collect_safepoint_trap_reach());
            !self.any_reachable_trap_names(r, nid, |_, _| false)
        };
        let try_pair = |xor_id: NodeId,
                        mask_node: NodeId,
                        trap_reach: &mut Option<SafepointTrapReach>|
         -> Option<(NodeId, NodeId, NodeId, NodeId, u32)> {
            if xor_id == NO_NODE
                || mask_node == NO_NODE
                || xor_id == mask_node
                || xor_id == idx
                || mask_node == idx
                || !node_eligible(xor_id)
                || !not_in_trap(xor_id, trap_reach)
            {
                return None;
            }
            let xor_carry_ok = self
                .carry_of
                .get(xor_id as usize)
                .copied()
                .flatten()
                .is_none_or(|(_, cid)| cid == idx)
                && self
                    .tail_carry_of
                    .get(xor_id as usize)
                    .copied()
                    .flatten()
                    .is_none_or(|cid| cid == idx);
            if !xor_carry_ok {
                return None;
            }
            let xor_b = self.schedule.node_to_block.get(xor_id as usize).copied()?;
            let xor_pos = if xor_b == def_b {
                block.nodes[..pred_apos]
                    .iter()
                    .rposition(|&nid| nid == xor_id)?
            } else if self.schedule.dom.is_reachable(xor_b)
                && self.schedule.dom.dominates(xor_b, def_b)
            {
                self.schedule.blocks[xor_b]
                    .nodes
                    .iter()
                    .rposition(|&nid| nid == xor_id)?
            } else {
                return None;
            };
            let xn = self.graph.nodes.get(xor_id as usize)?;
            if xn.op != Op::Xor || xn.ty != IrType::Int || xn.inputs.len() != 2 {
                return None;
            }
            let match_ushr = |h: NodeId, ushr_id: NodeId| -> Option<(NodeId, u32)> {
                if h == NO_NODE
                    || ushr_id == NO_NODE
                    || h == ushr_id
                    || h == xor_id
                    || h == idx
                    || h == mask_node
                    || ushr_id == mask_node
                    || !node_eligible(ushr_id)
                {
                    return None;
                }
                let ushr_carry_ok = self
                    .carry_of
                    .get(ushr_id as usize)
                    .copied()
                    .flatten()
                    .is_none_or(|(_, cid)| cid == xor_id)
                    && self
                        .tail_carry_of
                        .get(ushr_id as usize)
                        .copied()
                        .flatten()
                        .is_none_or(|cid| cid == xor_id);
                if !ushr_carry_ok {
                    return None;
                }
                let sn = self.graph.nodes.get(ushr_id as usize)?;
                if sn.op != Op::UShr
                    || sn.ty != IrType::Int
                    || sn.inputs.len() != 2
                    || sn.inputs[0] != h
                {
                    return None;
                }
                let hn = self.graph.nodes.get(h as usize)?;
                if hn.ty != IrType::Int {
                    return None;
                }
                let s = self
                    .alu_imm32(sn.inputs[1])
                    .filter(|&s| (1..=31).contains(&s))? as u32;
                Some((ushr_id, s))
            };
            let (h, ushr_id, shift) = if let Some((u, s)) = match_ushr(xn.inputs[0], xn.inputs[1]) {
                (xn.inputs[0], u, s)
            } else if let Some((u, s)) = match_ushr(xn.inputs[1], xn.inputs[0]) {
                (xn.inputs[1], u, s)
            } else {
                return None;
            };
            let ushr_b = self.schedule.node_to_block.get(ushr_id as usize).copied()?;
            let ushr_pos = if ushr_b == xor_b {
                self.schedule.blocks[xor_b].nodes[..xor_pos]
                    .iter()
                    .rposition(|&nid| nid == ushr_id)?
            } else if self.schedule.dom.is_reachable(ushr_b)
                && self.schedule.dom.dominates(ushr_b, xor_b)
            {
                self.schedule.blocks[ushr_b]
                    .nodes
                    .iter()
                    .rposition(|&nid| nid == ushr_id)?
            } else {
                return None;
            };
            let between = self.blocks_on_paths_between(ushr_b, cur_b)?;
            if !not_in_trap(ushr_id, trap_reach) {
                return None;
            }
            let is_ref_aastore = matches!(cnode.op, Op::ArrayStore(MemKind::Ref));
            let op_readable_and_live = |val: NodeId| -> bool {
                let vn = match self.graph.nodes.get(val as usize) {
                    Some(n) if n.ty == IrType::Int => n,
                    _ => return false,
                };
                if matches!(vn.op, Op::Const(_)) {
                    return true;
                }
                if self.carry_names(val)
                    || self.carry_of.get(val as usize).copied().flatten().is_some()
                    || self
                        .tail_carry_of
                        .get(val as usize)
                        .copied()
                        .flatten()
                        .is_some()
                {
                    return false;
                }
                let gp = self.assigned_gpr(val);
                let has_home = !self.home_dropped.get(val as usize).copied().unwrap_or(true)
                    && self.planned_slot_off(val).is_ok();
                let cold_ok = !is_ref_aastore
                    || has_home
                    || gp.is_some_and(|r| IR_LOWER_LS_GPRS.contains(&r));
                if !(gp.is_some() || has_home) || !cold_ok {
                    return false;
                }
                let val_b = self.schedule.node_to_block.get(val as usize).copied();
                let (span_b, span_after, span_between) = if val_b == Some(cur_b) {
                    let pos = self.schedule.blocks[cur_b].nodes[..cpos]
                        .iter()
                        .rposition(|&nid| nid == val);
                    (cur_b, pos, Vec::new())
                } else if val_b == Some(ushr_b) {
                    let pos = self.schedule.blocks[ushr_b]
                        .nodes
                        .iter()
                        .rposition(|&nid| nid == val);
                    (ushr_b, pos.or(Some(ushr_pos)), between.clone())
                } else if let Some(vb) = val_b.filter(|b| between.contains(b)) {
                    let Some(vb_between) = self.blocks_on_paths_between(vb, cur_b) else {
                        return false;
                    };
                    let pos = self.schedule.blocks[vb]
                        .nodes
                        .iter()
                        .rposition(|&nid| nid == val);
                    (vb, pos, vb_between)
                } else {
                    (ushr_b, (val == h).then_some(ushr_pos), between.clone())
                };
                self.val_live_across_span(
                    val,
                    span_b,
                    span_after,
                    &span_between,
                    cur_b,
                    cpos,
                    idx,
                    true,
                    false,
                    true,
                )
            };
            if !op_readable_and_live(h) || !op_readable_and_live(mask_node) {
                return None;
            }
            Some((xor_id, ushr_id, h, mask_node, shift))
        };
        try_pair(inode.inputs[0], inode.inputs[1], trap_reach)
            .or_else(|| try_pair(inode.inputs[1], inode.inputs[0], trap_reach))
    }

    pub(in crate::ir_lower) fn plan_fused_index_ands(&mut self) {
        let n = self.graph.nodes.len();
        self.fused_index_and = vec![None; n];
        self.fused_index_reg_and = vec![None; n];
        self.fused_index_add = vec![None; n];
        if self.mir_mode != MirMode::Off || !self.elide_unnamed_homes_on {
            return;
        }
        let color = |id: NodeId| {
            self.slot_plan
                .node_color
                .get(id as usize)
                .copied()
                .flatten()
        };
        let mut trap_reach: Option<SafepointTrapReach> = None;
        let mut plan: Vec<(NodeId, NodeId, u32, Option<NodeId>, Option<(NodeId, i32)>)> =
            Vec::new();
        let mut reg_plan: Vec<(NodeId, NodeId, NodeId, Option<(NodeId, NodeId)>)> = Vec::new();
        let mut rcx_carries: Vec<(NodeId, NodeId, bool, bool)> = Vec::new();
        let mut spread_plan: Vec<(NodeId, NodeId, NodeId, NodeId, NodeId, u32)> = Vec::new();
        for (cur_b, block) in self.schedule.blocks.iter().enumerate() {
            let b_idx = cur_b;
            for (cpos, &cons) in block.nodes.iter().enumerate() {
                let Some(cnode) = self.graph.nodes.get(cons as usize) else {
                    continue;
                };
                let bounds_safe = self.node_id_cannot_deopt_here(cons, cnode)
                    || (self.check_elision.bounds_elided(cons)
                        && self.check_elision.null_elided(cons))
                    || self.mask_guard_proven(cnode)
                    || const_array_bounds_proven(self.graph, cnode);
                if !matches!(
                    cnode.op,
                    Op::ArrayLoad(_) | Op::ArrayStore(_) | Op::StrCharDecode
                ) || cnode.inputs.len() < 4
                    || (!bounds_safe && !matches!(cnode.op, Op::ArrayLoad(_)))
                {
                    continue;
                }
                let idx = cnode.inputs[3];
                let (same_block, pred_apos) =
                    if let Some(apos) = block.nodes[..cpos].iter().rposition(|&nid| nid == idx) {
                        (true, apos)
                    } else if block.predecessors.len() == 1 {
                        let pb = block.predecessors[0];
                        let Some(pblk) = self.schedule.blocks.get(pb) else {
                            continue;
                        };
                        let term_ok = pb != cur_b
                            && pblk.terminator.is_none_or(|tid| {
                                self.graph
                                    .nodes
                                    .get(tid as usize)
                                    .is_some_and(|tn| op_cannot_deopt(&tn.op))
                            });
                        let Some(apos) = term_ok
                            .then(|| pblk.nodes.iter().rposition(|&nid| nid == idx))
                            .flatten()
                        else {
                            continue;
                        };
                        (false, apos)
                    } else {
                        continue;
                    };
                let Some(inode) = self.graph.nodes.get(idx as usize) else {
                    continue;
                };
                let idx_carry = self.carry_of.get(idx as usize).copied().flatten();
                let idx_carry_ok = match idx_carry {
                    None => true,
                    Some((_, cons_id)) if cons_id == cons => {
                        !self.carry_deferred.get(idx as usize).copied().unwrap_or(false)
                    }
                    Some(_) => false,
                };
                let idx_carried_to_cons = idx_carry.is_some_and(|(_, cid)| cid == cons);
                let idx_named_reachable = self
                    .deopt_named_reachable
                    .get(idx as usize)
                    .copied()
                    .unwrap_or(true);
                let idx_unreached = self.elide_unnamed_homes_on
                    && !self.elide_reach.get(idx as usize).copied().unwrap_or(true)
                    && !self.elide_held.get(idx as usize).copied().unwrap_or(true)
                    && !self.elide_excluded.get(idx as usize).copied().unwrap_or(true);
                let idx_split_bound = self.ls_managed.get(idx as usize).copied().unwrap_or(false)
                    || self.phi_coalesced_src.get(idx as usize).copied().unwrap_or(false)
                    || self
                        .ls_at
                        .iter()
                        .any(|ts| ts.iter().any(|t| t.node() == idx))
                    || self
                        .ls_edge_copies
                        .iter()
                        .any(|e| e.copies.iter().any(|&(n, _, _)| n == idx));
                if inode.op != Op::And
                    || inode.ty != IrType::Int
                    || inode.inputs.len() != 2
                    || self.use_count.get(idx as usize).copied() != Some(1)
                    || idx_split_bound
                    || self.assigned_xmm(idx).is_some()
                    || (!idx_carried_to_cons && self.carry_names(idx))
                    || !idx_carry_ok
                    || self
                        .test_and_remat
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(false)
                    || self
                        .fused_test_and
                        .get(idx as usize)
                        .copied()
                        .unwrap_or(false)
                    || self.elide_excluded.get(idx as usize).copied().unwrap_or(false)
                    || self.elided_byte_mask_ands.contains_key(&idx)
                {
                    continue;
                }
                let cons_safe_for_idx = bounds_safe
                    && (self.node_id_cannot_deopt_here(cons, cnode)
                        || !matches!(cnode.op, Op::ArrayStore(MemKind::Ref))
                        || self.graph.catch_arm_sites.is_empty()
                        || aastore_covariance_known_safe(
                            self.graph,
                            cnode.inputs[2],
                            cnode.inputs[4],
                        ));
                let can_ignore_trap = |_bi: usize, nid: NodeId| -> bool {
                    if nid == cons && cons_safe_for_idx {
                        return true;
                    }
                    if !self.graph.catch_arm_sites.is_empty() {
                        return false;
                    }
                    let Some(dn) = self.graph.nodes.get(nid as usize) else {
                        return false;
                    };
                    if dn
                        .bytecode_pc
                        .is_some_and(|pc| self.bci_is_protected(self.resume_bci(pc)))
                    {
                        return false;
                    }
                    match dn.op {
                        Op::New { class_id, .. } => {
                            self.new_class_proven_initialized(class_id, dn.bytecode_pc)
                        }
                        Op::NewArray { .. } => dn
                            .inputs
                            .get(2)
                            .and_then(|&ln| self.graph.nodes.get(ln as usize))
                            .is_some_and(|ln| {
                                matches!(ln.op, Op::Const(v) if (0..=i64::from(i32::MAX)).contains(&v))
                            }),
                        Op::Store(_) if !dn.is_volatile_access() => {
                            self.node_id_cannot_deopt_here(nid, dn)
                                || self.check_elision.null_elided(nid)
                                || dn
                                    .inputs
                                    .get(2)
                                    .and_then(|&bn| self.graph.nodes.get(bn as usize).map(|node| (bn, node)))
                                    .is_some_and(|(bn, node)| {
                                        matches!(node.op, Op::New { .. } | Op::NewArray { .. })
                                            || self.receiver_already_non_null(bn)
                                    })
                        }
                        Op::ArrayLength => {
                            self.node_id_cannot_deopt_here(nid, dn)
                                || self.check_elision.null_elided(nid)
                        }
                        Op::ArrayLoad(_) if !dn.is_volatile_access() => {
                            self.node_id_cannot_deopt_here(nid, dn)
                                || (self.check_elision.bounds_elided(nid)
                                    && self.check_elision.null_elided(nid))
                                || self.mask_guard_proven(dn)
                                || const_array_bounds_proven(self.graph, dn)
                        }
                        Op::ArrayStore(_) if !dn.is_volatile_access() => {
                            (self.node_id_cannot_deopt_here(nid, dn)
                                || (self.check_elision.bounds_elided(nid)
                                    && self.check_elision.null_elided(nid))
                                || self.mask_guard_proven(dn)
                                || const_array_bounds_proven(self.graph, dn))
                                && (!matches!(dn.op, Op::ArrayStore(MemKind::Ref))
                                    || aastore_covariance_known_safe(
                                        self.graph,
                                        dn.inputs[2],
                                        dn.inputs[4],
                                    ))
                        }
                        _ => false,
                    }
                };
                let mut idx_remat_trap_only = false;
                if idx_named_reachable && !idx_unreached {
                    let reach =
                        trap_reach.get_or_insert_with(|| self.collect_safepoint_trap_reach());
                    if self.any_reachable_trap_names(reach, idx, can_ignore_trap) {
                        if !same_block
                            || self.any_reachable_trap_names_other_block(
                                reach,
                                cur_b,
                                idx,
                                can_ignore_trap,
                            )
                        {
                            continue;
                        }
                        idx_remat_trap_only = true;
                    }
                }
                let def_b = if same_block {
                    cur_b
                } else {
                    block.predecessors[0]
                };
                if let Some((xor_id, ushr_id, h, mask_node, shift)) = self.plan_spread_and_index(
                    def_b,
                    pred_apos,
                    cur_b,
                    cpos,
                    cnode,
                    idx,
                    inode,
                    &mut trap_reach,
                ) {
                    spread_plan.push((idx, xor_id, ushr_id, h, mask_node, shift));
                    continue;
                }
                let imm_mask = |nid: NodeId| -> Option<u32> {
                    let kn = self.graph.nodes.get(nid as usize)?;
                    if kn.ty != IrType::Int {
                        return None;
                    }
                    let Op::Const(v) = kn.op else {
                        return None;
                    };
                    (0..=i64::from(i32::MAX)).contains(&v).then_some(v as u32)
                };
                let active_ls_gpr = |id: NodeId, from_pos: usize, to_pos: usize| -> Option<u8> {
                    if !self.ls_managed.get(id as usize).copied().unwrap_or(false) {
                        return None;
                    }
                    let b_start = *self.ls_block_start.get(b_idx)?;
                    let regs = self.ls_split_registers(id, true);
                    regs.into_iter().find(|&r| {
                        if !IR_LOWER_LS_GPRS.contains(&r) {
                            return false;
                        }
                        let span_clobbers = (b_start + from_pos..=b_start + to_pos).any(|lp| {
                            self.ls_at.get(lp).is_some_and(|ts| {
                                ts.iter()
                                    .any(|t| t.node() == id || t.destination() == Some((r, true)))
                            })
                        });
                        if span_clobbers {
                            return false;
                        }
                        let edge_conflict = self.ls_edge_copies.iter().any(|e| {
                            e.succ == b_idx
                                && e.copies.iter().any(|&(n, reg, gp)| {
                                    gp && ((n == id && reg != r) || (n != id && reg == r))
                                })
                        });
                        let mut active = !edge_conflict
                            && (self.ls_edge_copies.iter().any(|e| {
                                e.succ == b_idx
                                    && e.copies
                                        .iter()
                                        .any(|&(n, reg, gp)| gp && n == id && reg == r)
                            }) || self.ls_origin.0.get(id as usize).copied().flatten() == Some(r));
                        for lp in b_start..b_start + from_pos {
                            if let Some(ts) = self.ls_at.get(lp) {
                                for &t in ts {
                                    if t.node() == id {
                                        active = t.destination() == Some((r, true));
                                    } else if t.destination() == Some((r, true)) {
                                        active = false;
                                    }
                                }
                            }
                        }
                        active
                    })
                };
                let (x, mask) = match (imm_mask(inode.inputs[1]), imm_mask(inode.inputs[0])) {
                    (Some(m), _) => (inode.inputs[0], m),
                    (None, Some(m)) => (inode.inputs[1], m),
                    (None, None) => {
                        let reg_ok_in = |op: NodeId, from_pos: usize| -> Option<(u8, Option<u32>)> {
                            if self.phi_coalesced_src.get(op as usize).copied().unwrap_or(false)
                                || self.carry_names(op)
                                || self.carry_of.get(op as usize).copied().flatten().is_some()
                                || self
                                    .tail_carry_of
                                    .get(op as usize)
                                    .copied()
                                    .flatten()
                                    .is_some()
                            {
                                return None;
                            }
                            if self.ls_managed.get(op as usize).copied().unwrap_or(false) {
                                return active_ls_gpr(op, from_pos, cpos).map(|r| (r, None));
                            }
                            let r = self.assigned_gpr(op)?;
                            IR_LOWER_LS_GPRS.contains(&r).then_some((r, color(op)))
                        };
                        if same_block
                            && !idx_remat_trap_only
                            && matches!(cnode.op, Op::ArrayLoad(_))
                            && self.check_elision.bounds_elided(cons)
                            && self.check_elision.null_elided(cons)
                        {
                            let (a, b) = (inode.inputs[0], inode.inputs[1]);
                            if let (Some((ra, ca)), Some((rb, cb))) =
                                (reg_ok_in(a, pred_apos), reg_ok_in(b, pred_apos))
                            {
                                let clobbered = block.nodes[pred_apos + 1..cpos].iter().any(|&later| {
                                    if later == idx
                                        || plan.iter().any(|&(pi, ..)| pi == later)
                                        || reg_plan.iter().any(|&(pi, ..)| pi == later)
                                    {
                                        return false;
                                    }
                                    let r = self.assigned_gpr(later);
                                    let c = color(later);
                                    let lw = later != idx
                                        && !self.home_dropped.get(later as usize).copied().unwrap_or(false);
                                    (r.is_some() && (r == Some(ra) || r == Some(rb)))
                                        || (lw && c.is_some() && (c == ca || c == cb))
                                });
                                if !clobbered {
                                    reg_plan.push((idx, a, b, None));
                                }
                            } else if block.nodes[pred_apos + 1..cpos]
                                .iter()
                                .all(|&mid| self.opcost_node_emits_nothing_at_def(mid))
                                && !self.dead_home_clears.contains_key(&cons)
                                && !self.carry_names(cnode.inputs[2])
                                && self
                                    .tail_carry_of
                                    .get(cnode.inputs[2] as usize)
                                    .copied()
                                    .flatten()
                                    .is_none()
                            {
                                let (carried_op, reg_info) =
                                    match (reg_ok_in(a, pred_apos), reg_ok_in(b, pred_apos)) {
                                        (None, Some(rb)) => (a, Some(rb)),
                                        (Some(ra), None) => (b, Some(ra)),
                                        _ => (NO_NODE, None),
                                    };
                                if let Some((rother, cother)) = reg_info {
                                    let carried_to_idx = self.assigned_gpr(carried_op).is_none()
                                        && (self.carry_of.get(carried_op as usize).copied().flatten()
                                            == Some((RAX, idx))
                                            || (self
                                                .tail_carry_of
                                                .get(carried_op as usize)
                                                .copied()
                                                .flatten()
                                                == Some(idx)
                                                && !self.carry_names(carried_op)));
                                    let apos_carried = block.nodes[..pred_apos]
                                        .iter()
                                        .rposition(|&nid| nid == carried_op);
                                    if carried_to_idx
                                        && apos_carried.is_some_and(|ap| {
                                            !block.nodes[ap + 1..cpos].iter().any(|&later| {
                                                later != idx
                                                    && ((self.assigned_gpr(later) == Some(rother))
                                                        || (!self
                                                            .home_dropped
                                                            .get(later as usize)
                                                            .copied()
                                                            .unwrap_or(false)
                                                            && cother.is_some()
                                                            && color(later) == cother))
                                            })
                                        })
                                    {
                                        reg_plan.push((idx, a, b, Some((carried_op, cons))));
                                    } else if !carried_to_idx
                                        && self.assigned_gpr(carried_op).is_none()
                                        && !self.carry_names(carried_op)
                                        && self
                                            .carry_of
                                            .get(carried_op as usize)
                                            .copied()
                                            .flatten()
                                            .is_none()
                                        && self
                                            .tail_carry_of
                                            .get(carried_op as usize)
                                            .copied()
                                            .flatten()
                                            .is_none()
                                        && !self
                                            .home_dropped
                                            .get(carried_op as usize)
                                            .copied()
                                            .unwrap_or(true)
                                        && self.planned_slot_off(carried_op).is_ok()
                                    {
                                        reg_plan.push((idx, a, b, None));
                                    }
                                }
                            }
                        }
                        if !reg_plan.iter().any(|&(pi, ..)| pi == idx)
                            && same_block
                            && matches!(cnode.op, Op::ArrayLoad(_))
                            && self.assigned_gpr(idx).is_none()
                            && !self.carry_names(idx)
                            && self.carry_of.get(idx as usize).copied().flatten().is_none()
                            && self.tail_carry_of.get(idx as usize).copied().flatten().is_none()
                            && !rcx_carries.iter().any(|&(p_idx, ..)| p_idx == idx)
                            && !plan.iter().any(|&(p_idx, p_x, ..)| p_idx == idx || p_x == idx)
                            && !reg_plan
                                .iter()
                                .any(|&(p_idx, p_a, p_b, _)| p_idx == idx || p_a == idx || p_b == idx)
                            && !spread_plan
                                .iter()
                                .any(|&(p_idx, p_x, p_u, ..)| p_idx == idx || p_x == idx || p_u == idx)
                        {
                            let mid_slice = &block.nodes[pred_apos + 1..cpos];
                            let rcx_clear = mid_slice
                                .iter()
                                .all(|&mid| self.opcost_node_emits_nothing_at_def(mid));
                            let one_rcx_preserver = mid_slice.len() == 1
                                && self.node_preserves_rcx(mid_slice[0]);
                            if rcx_clear || one_rcx_preserver {
                                let drop_home = !(idx_named_reachable && !idx_unreached)
                                    && !self.elide_excluded.get(idx as usize).copied().unwrap_or(false);
                                rcx_carries.push((idx, cons, one_rcx_preserver, drop_home));
                            }
                        }
                        continue;
                    }
                };
                let imm_add_disp = |nid: NodeId| -> Option<i32> {
                    let kn = self.graph.nodes.get(nid as usize)?;
                    if kn.ty != IrType::Int {
                        return None;
                    }
                    let Op::Const(v) = kn.op else {
                        return None;
                    };
                    i32::try_from(v).ok()
                };
                let add_fuse: Option<(usize, NodeId, i32, Option<u8>)> = if !same_block {
                    None
                } else {
                    self
                    .graph
                    .nodes
                    .get(x as usize)
                    .filter(|xn| {
                        let x_uses = self.use_count.get(x as usize).copied().unwrap_or(0);
                        let is_fresh_int_store = |u: NodeId| -> bool {
                            let Some(un) = self.graph.nodes.get(u as usize) else {
                                return false;
                            };
                            if !self.reg_alloc_on
                                || !self.inline_prim_putfield_on
                                || !crate::x64::inline_putfield_enabled()
                                || !cratonvm_types::compact_ref_fields_enabled()
                                || !self.proven_fields_on
                                || crate::x64::narrow_oops_block_inline_fields()
                                || un.op != Op::Store(MemKind::Int)
                                || un.is_volatile_access()
                                || un.inputs.get(4) != Some(&x)
                            {
                                return false;
                            }
                            let Some(recv) = un.inputs.get(2).copied() else {
                                return false;
                            };
                            if recv == x {
                                return false;
                            }
                            let fresh_new = self
                                .graph
                                .nodes
                                .get(recv as usize)
                                .is_some_and(|rn| {
                                    matches!(
                                        rn.op,
                                        Op::New { class_id, num_fields }
                                            if cratonvm_types::compact_tlab_total_size(
                                                class_id,
                                                num_fields,
                                            )
                                            .is_some()
                                    )
                                });
                            if !fresh_new {
                                return false;
                            }
                            let Some(pc) = un.bytecode_pc else {
                                return false;
                            };
                            let row = if self.graph.synthetic_field_access_pcs.contains(&pc) {
                                self.synthetic_store_row
                            } else {
                                self.compact_fields.get(&(pc, false)).copied()
                            };
                            row.is_some_and(|(_, is_ref, tag)| !is_ref && tag == b'I')
                        };
                        let all_users_in_block_ands = x_uses == 1
                            || (x_uses > 1
                                && self.graph.users_of(x).iter().all(|&u| {
                                    block.nodes.contains(&u)
                                        && (self
                                            .graph
                                            .nodes
                                            .get(u as usize)
                                            .is_some_and(|un| un.op == Op::And)
                                            || is_fresh_int_store(u))
                                }));
                        xn.op == Op::Add
                            && xn.ty == IrType::Int
                            && xn.inputs.len() >= 2
                            && x_uses >= 1
                            && all_users_in_block_ands
                            && !self.ls_managed.get(x as usize).copied().unwrap_or(false)
                            && !self.phi_coalesced_src.get(x as usize).copied().unwrap_or(false)
                            && !self.carry_names(x)
                            && !self.elide_excluded.get(x as usize).copied().unwrap_or(false)
                            && self.assigned_xmm(x).is_none()
                    })
                    .and_then(|xn| {
                        let xpos = block.nodes[..pred_apos].iter().rposition(|&nid| nid == x)?;
                        let (base, disp) = match (
                            imm_add_disp(xn.inputs[1]),
                            imm_add_disp(xn.inputs[0]),
                        ) {
                            (Some(d), _) => (xn.inputs[0], d),
                            (None, Some(d)) => (xn.inputs[1], d),
                            (None, None) => return None,
                        };
                        let base_gp = self
                            .assigned_gpr(base)
                            .or_else(|| active_ls_gpr(base, xpos, cpos));
                        let base_ok = base != NO_NODE
                            && !self.carry_names(base)
                            && self.carry_of.get(base as usize).copied().flatten().is_none()
                            && self
                                .tail_carry_of
                                .get(base as usize)
                                .copied()
                                .flatten()
                                .is_none()
                            && self
                                .graph
                                .nodes
                                .get(base as usize)
                                .is_some_and(|bn| bn.ty == IrType::Int && !matches!(bn.op, Op::Const(_)))
                            && (base_gp.is_some()
                                || (!self
                                    .home_dropped
                                    .get(base as usize)
                                    .copied()
                                    .unwrap_or(true)
                                    && self.planned_slot_off(base).is_ok()));
                        base_ok.then_some((xpos, base, disp, base_gp))
                    })
                };
                if let Some((xpos, base, disp, base_gp)) = add_fuse {
                    let x_named_reachable = self
                        .deopt_named_reachable
                        .get(x as usize)
                        .copied()
                        .unwrap_or(true);
                    let x_unreached = self.elide_unnamed_homes_on
                        && !self.elide_reach.get(x as usize).copied().unwrap_or(true)
                        && !self.elide_held.get(x as usize).copied().unwrap_or(true)
                        && !self.elide_excluded.get(x as usize).copied().unwrap_or(true);
                    let mut remat_trap_only = idx_remat_trap_only;
                    let x_trap_blocked = x_named_reachable && !x_unreached && {
                        let reach =
                            trap_reach.get_or_insert_with(|| self.collect_safepoint_trap_reach());
                        if self.any_reachable_trap_names(reach, x, can_ignore_trap) {
                            if !self.any_reachable_trap_names_other_block(
                                reach,
                                cur_b,
                                x,
                                can_ignore_trap,
                            ) {
                                remat_trap_only = true;
                                false
                            } else {
                                true
                            }
                        } else {
                            false
                        }
                    };
                    let base_deopt_ok = !remat_trap_only
                        || (self
                            .deopt_nameable
                            .get(base as usize)
                            .copied()
                            .unwrap_or(false)
                            && base_gp.is_some_and(|r| {
                                IR_LOWER_LS_GPRS.contains(&r) && self.deopt_image_holds_gpr(r)
                            }))
                        || (!self.home_dropped.get(base as usize).copied().unwrap_or(true)
                            && self.planned_slot_off(base).is_ok());
                    if !x_trap_blocked && base_deopt_ok {
                        let live_val = base;
                        let live_has_home =
                            !self.home_dropped.get(base as usize).copied().unwrap_or(true);
                        let live_dropped_const = self.is_dropped_const(base);
                        let clobber_start = xpos + 1;
                        let (live_color, live_gp) = (color(live_val), base_gp);
                        let live_caller_saved_only = !live_has_home
                            && !live_dropped_const
                            && live_gp.is_some_and(|r| !IR_LOWER_LS_GPRS.contains(&r));
                        let max_user_pos = {
                            let user_max = self
                                .graph
                                .users_of(x)
                                .iter()
                                .filter_map(|&u| block.nodes.iter().position(|&nid| nid == u))
                                .max()
                                .unwrap_or(cpos)
                                .max(cpos);
                            if remat_trap_only {
                                let reach = trap_reach
                                    .get_or_insert_with(|| self.collect_safepoint_trap_reach());
                                let trap_idx = self
                                    .last_reachable_trap_pos_in_block(
                                        reach,
                                        cur_b,
                                        idx,
                                        can_ignore_trap,
                                        block.nodes.len(),
                                    )
                                    .unwrap_or(cpos);
                                let trap_x = self
                                    .last_reachable_trap_pos_in_block(
                                        reach,
                                        cur_b,
                                        x,
                                        can_ignore_trap,
                                        block.nodes.len(),
                                    )
                                    .unwrap_or(cpos);
                                user_max.max(trap_idx).max(trap_x)
                            } else {
                                user_max
                            }
                        };
                        let clobbered = block.nodes[clobber_start..max_user_pos].iter().any(|&later| {
                            if later == idx
                                || self.fused_test_and.get(later as usize).copied().unwrap_or(false)
                                || self.test_and_remat.get(later as usize).copied().unwrap_or(false)
                                || self.fused_i2l.get(later as usize).copied().unwrap_or(false)
                                || self
                                    .fused_i2l_dropped_ands
                                    .get(later as usize)
                                    .copied()
                                    .unwrap_or(false)
                                || self
                                    .fused_index_and
                                    .get(later as usize)
                                    .copied()
                                    .flatten()
                                    .is_some()
                            {
                                return false;
                            }
                            let c = color(later);
                            let r = self.assigned_gpr(later);
                            let ln = self.graph.nodes.get(later as usize);
                            if ln.is_some_and(|n| {
                                matches!(n.op, Op::Const(_) | Op::ConstF(_) | Op::KeepAlive | Op::OsrMemory)
                            }) {
                                return false;
                            }
                            let later_writes_home = later != idx
                                && !self.home_dropped.get(later as usize).copied().unwrap_or(false)
                                && !plan.iter().any(|&(p_idx, p_x, _, _, p_add)| {
                                    p_idx == later || (p_add.is_some() && p_x == later)
                                });
                            let cs_clobbered = live_gp.is_some_and(|rx| {
                                !IR_LOWER_LS_GPRS.contains(&rx)
                                    && ln.is_some_and(|n| !ir_op_caller_saved_transparent(n))
                            });
                            let homeless_trap = (live_caller_saved_only
                                || (!live_has_home && !live_dropped_const && live_gp.is_none()))
                                && ln.is_some_and(|n| {
                                    !self.node_id_cannot_deopt_here(later, n)
                                        && !matches!(n.op, Op::ArrayLoad(_) | Op::ArrayLength | Op::Guard { .. })
                                });
                            (later_writes_home
                                && !live_gp.is_some_and(|g| IR_LOWER_LS_GPRS.contains(&g))
                                && c.is_some()
                                && c == live_color)
                                || (r.is_some() && r == live_gp)
                                || cs_clobbered
                                || homeless_trap
                        });
                        if !clobbered {
                            plan.push((idx, x, mask, None, Some((base, disp))));
                            continue;
                        }
                    }
                }
                let x_carried_to_idx = same_block
                    && block.nodes[pred_apos + 1..cpos]
                        .iter()
                        .all(|&mid| self.opcost_node_emits_nothing_at_def(mid))
                    && matches!(cnode.op, Op::ArrayLoad(_) | Op::StrCharDecode)
                    && !self.dead_home_clears.contains_key(&cons)
                    && !self.carry_names(cnode.inputs[2])
                    && self
                        .tail_carry_of
                        .get(cnode.inputs[2] as usize)
                        .copied()
                        .flatten()
                        .is_none()
                    && self.assigned_gpr(x).is_none()
                    && (self.carry_of.get(x as usize).copied().flatten() == Some((RAX, idx))
                        || (self.tail_carry_of.get(x as usize).copied().flatten() == Some(idx)
                            && !self.carry_names(x)));
                let x_add_base = (!self.carry_names(x)
                    && self.carry_of.get(x as usize).copied().flatten().is_none()
                    && self
                        .tail_carry_of
                        .get(x as usize)
                        .copied()
                        .flatten()
                        .is_none())
                .then(|| self.opcost_add_const_parts(x))
                .flatten()
                .map(|(b, _)| b)
                .filter(|&b| {
                    b != NO_NODE
                        && !self.carry_names(b)
                        && self.carry_of.get(b as usize).copied().flatten().is_none()
                        && self
                            .graph
                            .nodes
                            .get(b as usize)
                            .is_some_and(|bn| bn.ty == IrType::Int)
                        && (self.assigned_gpr(b).is_some()
                            || (!self.home_dropped.get(b as usize).copied().unwrap_or(true)
                                && self.planned_slot_off(b).is_ok()))
                });
                let direct_x_ok = x != NO_NODE
                    && (!x_carried_to_idx
                        && (self.carry_names(x)
                            || self.carry_of.get(x as usize).copied().flatten().is_some()))
                        == false
                    && self
                        .graph
                        .nodes
                        .get(x as usize)
                        .is_some_and(|xn| xn.ty == IrType::Int)
                    && (x_carried_to_idx
                        || self.assigned_gpr(x).is_some()
                        || (!self.home_dropped.get(x as usize).copied().unwrap_or(true)
                            && self.planned_slot_off(x).is_ok()));
                if x_add_base.is_none() && !direct_x_ok {
                    continue;
                }
                let src = x_add_base.unwrap_or(x);
                let src_carried = x_add_base.is_none() && x_carried_to_idx;
                let (src_color, src_gp) = (color(src), self.assigned_gpr(src));
                let node_clobbers = |later: NodeId| {
                    let c = color(later);
                    let r = self.assigned_gpr(later);
                    let later_writes_home = later != idx
                        && !self.home_dropped.get(later as usize).copied().unwrap_or(false);
                    // A value with a register can still be reloaded from its home
                    // (cold spill), so a later home write of its colour clobbers it too.
                    (later_writes_home
                        && !src_gp.is_some_and(|g| IR_LOWER_LS_GPRS.contains(&g))
                        && c.is_some()
                        && c == src_color)
                        || (r.is_some() && r == src_gp)
                        || ((src_carried
                            || src_gp.is_some_and(|g| IR_LS_CALLER_SAVED_GPRS.contains(&g)))
                            && !self.ref_node_never_runs_gc(later))
                };
                if add_fuse.is_none() && idx_remat_trap_only {
                    let src_deopt_ok = (self
                        .deopt_nameable
                        .get(src as usize)
                        .copied()
                        .unwrap_or(false)
                        && src_gp.is_some_and(|r| {
                            IR_LOWER_LS_GPRS.contains(&r) && self.deopt_image_holds_gpr(r)
                        }))
                        || (!self.home_dropped.get(src as usize).copied().unwrap_or(true)
                            && self.planned_slot_off(src).is_ok());
                    if !src_deopt_ok || src_carried {
                        continue;
                    }
                }
                let clobbered = if !same_block && x_add_base.is_none() {
                    let pb = block.predecessors[0];
                    let pnodes = &self.schedule.blocks[pb].nodes;
                    pnodes[pred_apos + 1..].iter().copied().any(node_clobbers)
                        || block.nodes[..cpos].iter().copied().any(node_clobbers)
                } else {
                    let clobber_start = if x_add_base.is_some() {
                        block.nodes[..cpos]
                            .iter()
                            .rposition(|&nid| nid == src)
                            .map_or(0, |p| p + 1)
                    } else {
                        pred_apos + 1
                    };
                    let clobber_end = if idx_remat_trap_only {
                        let reach =
                            trap_reach.get_or_insert_with(|| self.collect_safepoint_trap_reach());
                        self.last_reachable_trap_pos_in_block(
                            reach,
                            cur_b,
                            idx,
                            can_ignore_trap,
                            block.nodes.len(),
                        )
                        .unwrap_or(cpos)
                        .max(cpos)
                    } else {
                        cpos
                    };
                    block.nodes[clobber_start..clobber_end]
                        .iter()
                        .copied()
                        .any(node_clobbers)
                };
                if clobbered {
                    continue;
                }
                plan.push((idx, x, mask, x_carried_to_idx.then_some(cons), None));
            }
        }
        if (!plan.is_empty() || !reg_plan.is_empty() || !spread_plan.is_empty())
            && self.home_dropped.len() < n
        {
            self.home_dropped.resize(n, false);
        }
        let mut add_fuse_counts: std::collections::HashMap<NodeId, u32> =
            std::collections::HashMap::new();
        for &(_, px, _, _, add_fuse) in &plan {
            if add_fuse.is_some() {
                *add_fuse_counts.entry(px).or_default() += 1;
            }
        }
        for (idx, x, mask, retarget_cons, add_fuse) in plan {
            let store_users = if add_fuse.is_some() {
                self.graph
                    .users_of(x)
                    .iter()
                    .filter(|&&u| {
                        self.graph
                            .nodes
                            .get(u as usize)
                            .is_some_and(|un| un.op == Op::Store(MemKind::Int))
                    })
                    .count() as u32
            } else {
                0
            };
            let drop_add = add_fuse.filter(|_| {
                add_fuse_counts.get(&x).copied().unwrap_or(0) + store_users
                    == self.use_count.get(x as usize).copied().unwrap_or(0)
            });
            if add_fuse.is_some() && drop_add.is_none() {
                continue;
            }
            self.fused_index_and[idx as usize] = Some((x, mask));
            self.home_dropped[idx as usize] = true;
            if let Some(cell) = self.site_named.get_mut(idx as usize) {
                *cell = false;
            }
            if let Some((base, disp)) = drop_add {
                self.fused_index_add[x as usize] = Some((base, disp));
                self.home_dropped[x as usize] = true;
                if let Some(cell) = self.site_named.get_mut(x as usize) {
                    *cell = false;
                }
                if let Some(cell) = self.carry_of.get_mut(x as usize) {
                    *cell = None;
                }
                if let Some(cell) = self.tail_carry_of.get_mut(x as usize) {
                    *cell = None;
                }
                if let Some(cell) = self.gp_reg_of.get_mut(x as usize) {
                    *cell = None;
                }
            }
            if let Some(cell) = self.gp_reg_of.get_mut(idx as usize) {
                *cell = None;
            }
            if let Some(cell) = self.carry_of.get_mut(idx as usize) {
                *cell = None;
            }
            if let Some(cell) = self.tail_carry_of.get_mut(idx as usize) {
                *cell = None;
            }
            if let Some(cons) = retarget_cons {
                if let Some(cell @ Some((RAX, _))) = self.carry_of.get_mut(x as usize) {
                    *cell = Some((RAX, cons));
                }
                if let Some(cell @ Some(_)) = self.tail_carry_of.get_mut(x as usize) {
                    *cell = Some(cons);
                }
            }
        }
        for (idx, a, b, retarget_carry) in reg_plan {
            self.fused_index_reg_and[idx as usize] = Some((a, b));
            self.home_dropped[idx as usize] = true;
            if let Some(cell) = self.site_named.get_mut(idx as usize) {
                *cell = false;
            }
            if let Some(cell) = self.gp_reg_of.get_mut(idx as usize) {
                *cell = None;
            }
            if let Some((carried_op, cons)) = retarget_carry {
                if let Some(cell @ Some((RAX, _))) = self.carry_of.get_mut(carried_op as usize) {
                    *cell = Some((RAX, cons));
                }
                if let Some(cell @ Some(_)) = self.tail_carry_of.get_mut(carried_op as usize) {
                    *cell = Some(cons);
                }
            }
        }
        for (idx, xor_id, ushr_id, h, mask_node, shift) in spread_plan {
            self.fused_index_and[idx as usize] = Some((xor_id, mask_node));
            self.fused_index_add[xor_id as usize] = Some((h, shift as i32));
            self.fused_index_add[ushr_id as usize] = Some((h, shift as i32));
            self.home_dropped[idx as usize] = true;
            self.home_dropped[xor_id as usize] = true;
            self.home_dropped[ushr_id as usize] = true;
            for dead in [idx, xor_id, ushr_id] {
                if let Some(cell) = self.site_named.get_mut(dead as usize) {
                    *cell = false;
                }
                if let Some(cell) = self.gp_reg_of.get_mut(dead as usize) {
                    *cell = None;
                }
                if let Some(cell) = self.carry_of.get_mut(dead as usize) {
                    *cell = None;
                }
                if let Some(cell) = self.tail_carry_of.get_mut(dead as usize) {
                    *cell = None;
                }
            }
        }
        if !rcx_carries.is_empty() {
            if self.carry_of.len() < n {
                self.carry_of.resize(n, None);
            }
            if self.carry_deferred.len() < n {
                self.carry_deferred.resize(n, false);
            }
            if self.home_dropped.len() < n {
                self.home_dropped.resize(n, false);
            }
            for (idx, cons, deferred, drop_home) in rcx_carries {
                if self.fused_index_and[idx as usize].is_some()
                    || self.fused_index_reg_and[idx as usize].is_some()
                    || self.carry_of[idx as usize].is_some()
                {
                    continue;
                }
                self.carry_of[idx as usize] = Some((RCX, cons));
                self.carry_deferred[idx as usize] = deferred;
                if drop_home {
                    self.home_dropped[idx as usize] = true;
                }
                if let Some(cell) = self.tail_carry_of.get_mut(idx as usize) {
                    *cell = None;
                }
            }
        }
        self.plan_load_and_cold_spill_homes();
        super::mir_plan_and_init::w6_residency_helpers::plan_cold_spill_loop_phis(self);
    }

    pub(in crate::ir_lower) fn try_elide_proven_checkcast(
        &mut self,
        id: NodeId,
        obj: NodeId,
        slot: i32,
        result_forwarded: bool,
        cid: u32,
    ) -> bool {
        let cur_b = self.cur_lower_block;
        let dom_exact = self.dominating_exact_class(obj, cur_b) == Some(cid);
        let non_null = self.value_known_non_null_at(obj, cur_b);
        let exact_if_nn = dom_exact
            || self.checkcast_exact_proven(obj, cid)
            || self.exact_class_if_non_null(obj, cur_b) == Some(cid);
        if !exact_if_nn {
            return false;
        }
        if !self.checkcast_null_or_exact_proven.contains(&(id, cid)) {
            self.checkcast_null_or_exact_proven.push((id, cid));
        }
        if !self.checkcast_null_or_exact_proven.contains(&(obj, cid)) {
            self.checkcast_null_or_exact_proven.push((obj, cid));
        }
        if dom_exact || non_null {
            self.note_receiver_non_null(id);
            self.note_receiver_non_null(obj);
            self.note_exact_class_compact_proven(id, cid, cur_b);
            self.note_exact_class_compact_proven(obj, cid, cur_b);
            if crate::ir::ir_unbox_guard_cse_enabled() {
                if !self.unbox_class_proven.contains(&(id, cid)) {
                    self.unbox_class_proven.push((id, cid));
                }
                if !self.unbox_class_proven.contains(&(obj, cid)) {
                    self.unbox_class_proven.push((obj, cid));
                }
            }
        }
        if result_forwarded {
            if let Some(cell) = self.defined_nodes.get_mut(id as usize) {
                *cell = false;
            }
        } else {
            self.gp_load_value(RAX, obj);
            self.store_rax(slot);
        }
        self.pending_getfield_kept_ref_regs = Some(!0u16);
        true
    }

    pub(in crate::ir_lower) fn checkcast_site_may_outline(&self, id: NodeId) -> bool {
        if self.tail_sink.cur
            || !self.reloc_emit_on
            || !Self::ir_gc_point_maps_enabled()
            || !crate::x64::checkcast_inline_enabled()
            || self.mir_mode != MirMode::Off
            || self.checkcast == 0
            || self.call_throw_plans.contains_key(&id)
            || self
                .poll_fp_reloads
                .get(&(TYPECHECK_FP_RELOAD_KEY | id as usize))
                .is_some_and(|v| !v.is_empty())
            || self.lazy_ref_sites.contains_key(&id)
            || self.gp_reg_of.get(id as usize).copied().flatten().is_some()
            || self.home_dropped.get(id as usize).copied().unwrap_or(false)
            || self.carry_names_producer(id)
        {
            return false;
        }
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        let Op::CheckCast { name_ptr, name_len } = node.op else {
            return false;
        };
        if name_ptr == 0 || name_len == 0 {
            return false;
        }
        // SAFETY: `Op::CheckCast` names are interned `&'static str`s leaked for process lifetime.
        let first = unsafe { *(name_ptr as *const u8) };
        if first == b'[' {
            return false;
        }
        let Some(cid) =
            crate::typecheck_target_for_site(name_ptr as *const u8).filter(|&c| c != 0)
        else {
            return false;
        };
        if !crate::typecheck_target_is_final_class(name_ptr as *const u8)
            && !self.cha_leaf_classes.contains(&cid)
        {
            return false;
        }
        let Some(obj) = node.inputs.get(2).copied() else {
            return false;
        };
        let obj_is_null_const = self
            .graph
            .nodes
            .get(obj as usize)
            .is_some_and(|n| matches!(n.op, Op::Const(0)));
        obj_is_null_const
            || (!self.home_dropped.get(obj as usize).copied().unwrap_or(false)
                && self.planned_slot_off(obj).is_ok())
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn try_emit_exact_final_checkcast_or_outline(
        &mut self,
        id: NodeId,
        obj: NodeId,
        slot: i32,
        name_ptr: usize,
        name_len: usize,
        cid: u32,
        cast_proxy_cell: Option<usize>,
        result_forwarded: bool,
        hit_to_join: bool,
        sp_live_hi: i32,
        hit_patch: &mut Option<usize>,
        to_join: &mut Vec<usize>,
    ) -> (bool, bool) {
        if name_ptr == 0 || name_len == 0 {
            return (false, false);
        }
        let obj_is_null_const = self
            .graph
            .nodes
            .get(obj as usize)
            .is_some_and(|n| matches!(n.op, Op::Const(0)));
        let obj_slot_res = if obj_is_null_const {
            Ok(0)
        } else {
            self.slot_of_checked(obj)
        };
        let outline_slow = !self.tail_sink.cur
            && self.reloc_emit_on
            && Self::ir_gc_point_maps_enabled()
            && self.mir_mode == MirMode::Off
            && self.deferred_checkcast_tails.len() < 1024
            && !self.call_throw_plans.contains_key(&id)
            && self
                .poll_fp_reloads
                .get(&(TYPECHECK_FP_RELOAD_KEY | id as usize))
                .is_none_or(|v| v.is_empty())
            && !self.lazy_ref_sites.contains_key(&id)
            && self.checkcast != 0
            && self.gp_reg_of.get(id as usize).copied().flatten().is_none()
            && !self.home_dropped.get(id as usize).copied().unwrap_or(false)
            && !self.carry_names_producer(id)
            && obj_slot_res.is_ok();
        if !outline_slow {
            let fast = self.try_emit_exact_final_checkcast(
                id,
                obj,
                slot,
                name_ptr,
                name_len,
                cid,
                cast_proxy_cell,
                result_forwarded,
                hit_to_join,
                hit_patch,
                to_join,
            );
            return (fast, false);
        }
        // SAFETY: `Op::CheckCast` names are interned `&'static str`s leaked for process lifetime.
        let first = unsafe { *(name_ptr as *const u8) };
        if first == b'['
            || (!crate::typecheck_target_is_final_class(name_ptr as *const u8)
                && !self.cha_leaf_classes.contains(&cid))
        {
            return (false, false);
        }
        crate::CHECKCAST_INLINE_SITES_IR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.gp_load_value(RAX, obj);
        let non_null = self.check_elision.null_elided(id)
            || self.receiver_already_non_null(obj)
            || self.block_guard_proves_non_null(obj);
        let null_hit = if !non_null {
            self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
            Some(self.emit_jcc_rel32(0x84)) // JZ -> hit
        } else {
            None
        };
        self.buf.emit(&[
            0xF6,
            0x40,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
            cratonvm_types::KIND_TAG_BYTE_MASK,
        ]);
        let kind_slow = self.emit_jcc_rel32(0x85);
        self.buf.emit(&[0x81, 0x78, 0x00]); // CMP DWORD [RAX+0], cid
        self.buf.emit(&cid.to_le_bytes());
        let miss_slow = self.emit_jcc_rel32(0x85);
        let hit_at = self.buf.pos();
        if let Some(nh) = null_hit {
            self.patch_rel32_to_target(nh, hit_at);
        }
        if !result_forwarded {
            self.store_rax(slot);
        }
        let resume = self.buf.pos();
        if !self.checkcast_null_or_exact_proven.contains(&(id, cid)) {
            self.checkcast_null_or_exact_proven.push((id, cid));
        }
        if !self.checkcast_null_or_exact_proven.contains(&(obj, cid)) {
            self.checkcast_null_or_exact_proven.push((obj, cid));
        }
        if non_null {
            self.note_receiver_non_null(id);
            self.note_receiver_non_null(obj);
            if crate::ir::ir_unbox_guard_cse_enabled() {
                if !self.unbox_class_proven.contains(&(id, cid)) {
                    self.unbox_class_proven.push((id, cid));
                }
                if !self.unbox_class_proven.contains(&(obj, cid)) {
                    self.unbox_class_proven.push((obj, cid));
                }
            }
            self.note_checkcast_compact_proven(id, obj, cid);
        }
        let was_defined = std::mem::replace(&mut self.defined_nodes[id as usize], false);
        let saved_pending_shadow = std::mem::take(&mut self.pending_shadow);
        let map_start = self.buf.mark();
        self.emit_pending_call_clears();
        self.defer_frame_block_ensure = true;
        let map = self.emit_safepoint_map(sp_live_hi);
        self.defer_frame_block_ensure = false;
        let map_end = self.buf.pos();
        let slow_map_bytes = self.buf.as_slice()[map_start.len..map_end].to_vec();
        self.buf.rewind_to_mark(map_start);
        self.defined_nodes[id as usize] = if result_forwarded { false } else { was_defined };
        let slow_pending_shadow = std::mem::replace(&mut self.pending_shadow, saved_pending_shadow);
        let ensure_frame_block = !self.frame_block.is_empty() && map.is_some();
        let (tc_mask, mut ref_reloads) = self.typecheck_kept_ref_reloads(id);
        let (cold_reloads, cold_mask) = self.cold_ref_reloads_here(None, &[]);
        for (reg, home) in cold_reloads {
            if !ref_reloads.iter().any(|&(r, _)| r == reg) {
                ref_reloads.push((reg, home));
            }
        }
        self.pending_getfield_kept_ref_regs = Some(cold_mask | tc_mask);
        self.deferred_checkcast_tails.push(DeferredCheckCastTail {
            slow: vec![kind_slow, miss_slow],
            slow_map_bytes,
            ensure_frame_block,
            map,
            pending_shadow: slow_pending_shadow,
            slot,
            result_forwarded,
            obj_slot: obj_slot_res.unwrap_or(0),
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
            exit_bci: self.resume_bci(self.cur_bci),
            node_pc: self.cur_node_pc,
            site_bci: self.cur_bci,
            site_frame: self.cur_node_frame,
            ref_reloads,
            box_unbox: None,
        });
        (true, true)
    }

    pub(in crate::ir_lower) fn carry_names_producer(&self, id: NodeId) -> bool {
        self.carry_of.get(id as usize).copied().flatten().is_some()
            || self
                .tail_carry_of
                .get(id as usize)
                .copied()
                .flatten()
                .is_some()
    }

    pub(in crate::ir_lower) fn emit_deferred_checkcast_tails(&mut self) {
        let tails = std::mem::take(&mut self.deferred_checkcast_tails);
        if !tails.is_empty() {
            let saved_pc = self.cur_node_pc;
            let saved_bci = self.cur_bci;
            let saved_frame = self.cur_node_frame;
            let saved_pending_shadow = std::mem::take(&mut self.pending_shadow);
            for mut tail in tails {
                for p in tail.slow {
                    self.patch_rel32_to_here(p);
                }
                self.cur_node_pc = tail.node_pc;
                self.cur_bci = tail.site_bci;
                self.cur_node_frame = tail.site_frame;
                if !tail.slow_map_bytes.is_empty() {
                    self.buf.emit(&tail.slow_map_bytes);
                }
                if tail.ensure_frame_block && !self.frame_block.is_empty() {
                    self.emit_frame_block_ensure();
                }
                self.load_context(CALL_ARG_REGS[0]);
                if tail.obj_slot > 0 {
                    self.load_reg_from_frame(CALL_ARG_REGS[1], tail.obj_slot);
                } else {
                    self.emit_mov_reg_imm64(CALL_ARG_REGS[1], 0);
                }
                self.emit_mov_reg_imm64(CALL_ARG_REGS[2], tail.name_ptr as u64);
                self.emit_mov_reg_imm64(CALL_ARG_REGS[3], tail.name_len as u64);
                self.emit_mov_reg_imm64(RAX, tail.helper as u64);
                self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
                let ret_addr = self.buf.pos();
                self.anchor_safepoint_return(tail.map.as_mut(), ret_addr);
                self.note_inline_frame_return_site_at(ret_addr);
                self.emit_post_call_frame_record();
                self.pending_shadow = tail.pending_shadow;
                self.emit_shadow_reload();
                self.emit_lazy_ref_reloads(&tail.ref_reloads);
                self.emit_call_return_sentinel_tail(IrType::Ref);
                if !tail.result_forwarded {
                    let mut bytes = FrameAccess::new();
                    enc_frame_store(RAX, tail.slot, &mut bytes);
                    self.buf.emit(bytes.as_slice());
                }
                if let Some(bu) = tail.box_unbox {
                    self.emit_deferred_box_unbox_tail_read(bu);
                }
                let jmp = self.emit_jmp_rel32();
                self.patch_rel32_to_target(jmp, tail.resume);
            }
            self.pending_shadow = saved_pending_shadow;
            self.cur_node_pc = saved_pc;
            self.cur_bci = saved_bci;
            self.cur_node_frame = saved_frame;
        }
        self.emit_deferred_legacy_guard_tails();
    }

    pub(in crate::ir_lower) fn const_has_no_stack_readers(&self, id: NodeId) -> bool {
        let Some(cnode) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        let is_int_or_long = matches!(cnode.ty, IrType::Int | IrType::Long);
        let is_ref_null = cnode.ty == IrType::Ref && matches!(cnode.op, Op::Const(0));
        if !is_int_or_long && !is_ref_null {
            return false;
        }
        if is_int_or_long {
            return true;
        }
        // `IrType::Ref` `Const(0)` may still hit `slot_of` in `part_07.rs` ref store/aastore slow paths
        // or helper calls if used as a stored value or call arg; drop only when every user reads via
        // `gp_load_value` / `emit_value_phi_copies` / `frame_value_for` / `Cmp` / `If`.
        for (uid, u) in self.graph.nodes.iter().enumerate() {
            if u.op == Op::Dead || !u.inputs.contains(&id) {
                continue;
            }
            match &u.op {
                Op::Phi | Op::Cmp(_) | Op::If | Op::Return | Op::Guard { .. } => {}
                Op::Store(_) | Op::ArrayStore(_) | Op::Call { .. } => return false,
                Op::Load(_) => {
                    if u.inputs.get(2) == Some(&id) {
                        return false;
                    }
                }
                _ => {
                    let _ = uid;
                    return false;
                }
            }
        }
        true
    }

    pub(in crate::ir_lower) fn drop_guaranteed_unused_const_homes(&mut self) {
        if !self.phi_copy_regs_on || !self.const_imm_on || self.mir_mode != MirMode::Off {
            return;
        }
        let n = self.home_dropped.len().min(self.graph.nodes.len());
        for id in 0..n {
            let nid = id as NodeId;
            if self.home_dropped[id]
                || self.elide_excluded.get(id).copied().unwrap_or(false)
                || self.gp_reg_of.get(id).copied().flatten().is_some()
                || self.ls_managed.get(id).copied().unwrap_or(false)
            {
                continue;
            }
            let node = &self.graph.nodes[id];
            if !matches!(node.op, Op::Const(_)) {
                continue;
            }
            if !self.const_has_no_stack_readers(nid) {
                continue;
            }
            // Only drop on `keep_deopt_image` retry when every use is guaranteed immediate-capable
            // (never calls `slot_of`).
            let safe = self.graph.nodes.iter().all(|u| {
                u.op == Op::Dead
                    || !u.inputs.contains(&nid)
                    || matches!(
                        u.op,
                        Op::Add
                            | Op::Sub
                            | Op::Mul
                            | Op::And
                            | Op::Or
                            | Op::Xor
                            | Op::Shl
                            | Op::Shr
                            | Op::UShr
                            | Op::Cmp(_)
                            | Op::If
                            | Op::Phi
                            | Op::Return
                            | Op::ArrayLoad(_)
                            | Op::NewArray { .. }
                            | Op::Guard { .. }
                    )
                    || (matches!(u.op, Op::Load(_) | Op::Store(_)) && u.inputs.get(3) == Some(&nid))
            });
            if safe {
                self.home_dropped[id] = true;
                self.const_homes_dropped += 1;
            }
        }
    }

    pub(in crate::ir_lower) fn node_has_resolved_inline_field_row(
        &self,
        node_id: NodeId,
        node: &Node,
        is_ref: bool,
    ) -> bool {
        let Some(pc) = node.bytecode_pc else {
            return false;
        };
        if self.graph.synthetic_field_access_pcs.contains(&pc) {
            return self
                .graph
                .field_rows
                .get(&node_id)
                .copied()
                .is_some_and(|(_, r_is_ref, _)| r_is_ref == is_ref)
                || self.graph.field_row_pcs.get(&node_id).is_some_and(|src| {
                    !self.graph.synthetic_field_access_pcs.contains(src)
                        && self.compact_fields.contains_key(&(*src, is_ref))
                });
        }
        self.compact_fields.contains_key(&(pc, is_ref))
    }

    pub(in crate::ir_lower) fn ref_node_never_runs_gc(&self, node_id: NodeId) -> bool {
        let Some(node) = self.graph.nodes.get(node_id as usize) else {
            return false;
        };
        if op_cannot_deopt(&node.op) || guard_const_true_cannot_trap(self.graph, node) {
            return true;
        }
        match node.op {
            Op::ArrayLength | Op::Guard { .. } | Op::Div | Op::Rem | Op::StrCharDecode | Op::ExactClassIs { .. } => true,
            Op::Store(kind) => {
                !matches!(kind, MemKind::Ref)
                    && crate::x64::inline_putfield_enabled()
                    && cratonvm_types::compact_ref_fields_enabled()
                    && self.node_has_resolved_inline_field_row(node_id, node, false)
            }
            Op::Unbox { op, .. } if op.is_load() => true,
            Op::ArrayLoad(kind) => {
                !matches!(kind, MemKind::Ref) || !crate::x64::zgc_ref_element_load_calls_helper()
            }
            Op::ArrayStore(kind) => {
                !matches!(kind, MemKind::Ref)
                    || self.gated_ir_aastore_gates().is_some()
                    || self.ir_g1_aastore_plan().is_some()
            }
            Op::Load(kind) => {
                (crate::x64::guarded_inline_getfield_enabled()
                    || crate::x64::inline_getfield_enabled())
                    && (!matches!(kind, MemKind::Ref)
                        || !crate::x64::zgc_read_barrier_blocks_inline_fields())
                    && self.node_has_resolved_inline_field_row(
                        node_id,
                        node,
                        matches!(kind, MemKind::Ref),
                    )
            }
            _ => false,
        }
    }

    pub(in crate::ir_lower) fn is_call_free_gc_free_loop_header(&self, block_idx: usize) -> bool {
        let nb = self.schedule.blocks.len();
        if block_idx == 0
            || block_idx >= nb
            || !self.schedule.dom.is_reachable(block_idx)
            || self.call_throw_entry_blocks.contains(&block_idx)
            || self.block_is_opaque_osr_arm(block_idx)
        {
            return false;
        }
        let hdr = &self.schedule.blocks[block_idx];
        // Require a single non-back-edge entry predecessor whose Ref residency matches `block_idx - 1`.
        let mut entry_preds = hdr
            .predecessors
            .iter()
            .copied()
            .filter(|&p| !(p >= block_idx && self.schedule.dom.dominates(block_idx, p)));
        let Some(entry_pred) = entry_preds.next() else {
            return false;
        };
        if entry_preds.next().is_some() || entry_pred >= block_idx {
            return false;
        }
        let has_valid_entry = entry_pred == block_idx - 1
            || (entry_pred + 1..block_idx).all(|mid| {
                let mb = &self.schedule.blocks[mid];
                mb.nodes.iter().chain(mb.terminator.iter()).all(|&nid| {
                    self.graph.nodes.get(nid as usize).is_some_and(|nd| {
                        op_cannot_deopt(&nd.op)
                            && !(nd.ty == IrType::Ref && self.assigned_gpr(nid).is_some())
                    })
                }) && !self.call_throw_entry_blocks.contains(&mid)
                    && self.schedule.dom.dominates(entry_pred, mid)
            });
        if !has_valid_entry {
            return false;
        }
        // Every block in the natural loop dominated by `block_idx` that can reach a back-edge
        // must execute zero GC-triggering operations.
        let mut in_loop = vec![false; nb];
        let mut work = Vec::new();
        for &p in &hdr.predecessors {
            if p >= block_idx && p < nb && self.schedule.dom.dominates(block_idx, p) && !in_loop[p]
            {
                in_loop[p] = true;
                work.push(p);
            }
        }
        if work.is_empty() {
            return false;
        }
        in_loop[block_idx] = true;
        while let Some(b) = work.pop() {
            if b == block_idx {
                continue;
            }
            for &p in &self.schedule.blocks[b].predecessors {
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
            let blk = &self.schedule.blocks[b];
            for &nid in &blk.nodes {
                let node_ok = self.ref_node_never_runs_gc(nid)
                    || self.graph.nodes.get(nid as usize).is_some_and(|n| {
                        !matches!(n.op, Op::Call { .. })
                            && (self.node_preserves_kept_ref_residency(nid)
                                || (matches!(n.op, Op::Store(MemKind::Ref))
                                    && self.putfield_object != 0)
                                || (matches!(n.op, Op::ArrayStore(MemKind::Ref))
                                    && self.ref_aastore_never_leaves_stale_ref_gprs()))
                    });
                if !node_ok {
                    return false;
                }
            }
            if let Some(tid) = blk.terminator {
                if let Some(tn) = self.graph.nodes.get(tid as usize) {
                    if !op_cannot_deopt(&tn.op) {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub(in crate::ir_lower) fn extend_poll_invariant_ref_reloads(
        &self,
        pred: usize,
        slow_clears: &[i32],
        reloads: &mut Vec<(u8, i16)>,
    ) {
        if !self.ref_residency_on || !self.reloc_emit_on || !Self::ir_gc_point_maps_enabled() {
            return;
        }
        for (reg_idx, owner) in self.gp_reg_owner.iter().enumerate() {
            let Some(id) = *owner else {
                continue;
            };
            let reg = reg_idx as u8;
            if !IR_LOWER_LS_GPRS.contains(&reg) || reloads.iter().any(|&(r, _)| r == reg) {
                continue;
            }
            let Some(node) = self.graph.nodes.get(id as usize) else {
                continue;
            };
            if node.ty != IrType::Ref
                || !self
                    .defined_nodes
                    .get(id as usize)
                    .copied()
                    .unwrap_or(false)
                || !self.gp_reg_live.get(id as usize).copied().unwrap_or(false)
                || self.home_dropped.get(id as usize).copied().unwrap_or(false)
            {
                continue;
            }
            let Some(home) = self.home_offset_of(id) else {
                continue;
            };
            if slow_clears.contains(&home) {
                continue;
            }
            if let Some((poll_pos, _, _)) = self.poll_dead_ref_clear_site(pred) {
                let live_at_poll = self
                    .slot_plan
                    .range
                    .get(id as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|r| r.lo < poll_pos && poll_pos <= r.hi);
                if !live_at_poll {
                    continue;
                }
            }
            if let Ok(home16) = i16::try_from(home) {
                reloads.push((reg, home16));
            }
        }
    }

    pub(in crate::ir_lower) fn exact_array_elem_matches_final_class(
        &self,
        elem: NodeId,
        class_id: u32,
    ) -> bool {
        if class_id == 0 {
            return false;
        }
        let is_final_well_known = self.direct_helpers.integer_class_id() == Some(class_id)
            || crate::ir_lower::ir_long_class_id(&self.direct_helpers) == Some(class_id);
        if !is_final_well_known {
            return false;
        }
        let Some(en) = self.graph.nodes.get(elem as usize) else {
            return false;
        };
        if !matches!(en.op, Op::ArrayLoad(MemKind::Ref)) {
            return false;
        }
        let Some(&arr) = en.inputs.get(2) else {
            return false;
        };
        let Some(an) = self.graph.nodes.get(arr as usize) else {
            return false;
        };
        match &an.op {
            Op::NewArray {
                element_type: 0,
                component_class_id,
            } => *component_class_id == class_id,
            Op::IndyRootRef { slot_addr } => {
                let Some(arr_cid) = self
                    .graph
                    .const_ref_meta
                    .get(slot_addr)
                    .and_then(|m| m.exact_class_id)
                else {
                    return false;
                };
                crate::ir_lower::typecheck_array_component(&self.direct_helpers, arr_cid)
                    == Some(class_id)
            }
            Op::LoadStatic {
                class_id: s_cid,
                field_index,
                ..
            } => {
                let Some(arr_cid) = self.graph.const_ref_meta.values().find_map(|m| {
                    (m.static_field == Some((*s_cid, *field_index)))
                        .then_some(m.exact_class_id)
                        .flatten()
                }) else {
                    return false;
                };
                crate::ir_lower::typecheck_array_component(&self.direct_helpers, arr_cid)
                    == Some(class_id)
            }
            _ => false,
        }
    }

    pub(in crate::ir_lower) fn emit_exact_class_guard_to_pad(
        &mut self,
        recv: NodeId,
        class_id: u32,
        point_ptr: u64,
    ) {
        let non_null =
            self.receiver_already_non_null(recv) || self.block_guard_proves_non_null(recv);
        let exact_elem = self.exact_array_elem_matches_final_class(recv, class_id);
        if exact_elem {
            if !non_null {
                self.gp_load_value(RAX, recv);
                self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
                self.emit_deopt_jcc_to_pad(0x84, point_ptr); // JZ -> pad
            }
            return;
        }
        self.gp_load_value(RAX, recv);
        let mut alias_patches = Vec::new();
        if !non_null {
            self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
            alias_patches.push(self.emit_jcc_rel32(0x84)); // JZ -> pad
        }
        const _: () = assert!(cratonvm_types::KIND_TAGS_BYTE_OFFSET <= 127);
        self.buf.emit(&[
            0xF6,
            0x40,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
            cratonvm_types::KIND_TAG_BYTE_MASK,
        ]); // TEST BYTE [RAX + KIND_TAGS], MASK
        alias_patches.push(self.emit_jcc_rel32(0x85)); // JNE -> pad
        self.buf.emit(&[0x81, 0x78, 0x00]);
        self.buf.emit(&class_id.to_le_bytes()); // CMP DWORD [RAX + 0], class_id
        self.emit_deopt_jcc_to_pad(0x85, point_ptr); // JNE -> pad
        if !alias_patches.is_empty() {
            if let Some(&(pad_patch, _)) = self.deopt_pads.last() {
                self.deopt_pad_aliases.insert(pad_patch, alias_patches);
            }
        }
    }

    pub(in crate::ir_lower) fn emit_deferred_unbox_tails(&mut self) {
        for tail in std::mem::take(&mut self.deferred_unbox_tails) {
            self.patch_rel32_to_here(tail.to_legacy);
            if tail.is_64 {
                self.buf.emit(&[0x48, 0x8B, 0x80]); // MOV RAX, QWORD [RAX + disp32]
            } else {
                self.buf.emit(&[0x8B, 0x80]); // MOV EAX, DWORD [RAX + disp32]
            }
            self.buf.emit(&tail.legacy_off.to_le_bytes());
            self.emit_jmp_back_to(tail.resume);
        }
    }

    /// Collect `(reg, home_slot)` pairs for every live `Ref` currently held in
    /// `gp_reg_owner` across an `Op::New` slow-path `jit_new_object` stub call.
    /// Returns `(reloads, all_covered)` where `all_covered` is true iff every
    /// live non-const `Ref` in `gp_reg_owner` (excluding `skip_reg`) is backed by
    /// a slot published in `map`.
    pub(in crate::ir_lower) fn collect_new_ref_reloads(
        &self,
        skip_reg: Option<u8>,
        map: Option<&SafepointMapToken>,
    ) -> (Vec<(u8, i16)>, bool) {
        if !self.ref_residency_on {
            return (Vec::new(), false);
        }
        let mut reloads = Vec::new();
        let mut all_covered = true;
        let map_offsets = map.and_then(|t| self.oop_maps.get(t.index));
        for (reg_idx, owner) in self.gp_reg_owner.iter().enumerate() {
            let Some(id) = *owner else {
                continue;
            };
            let reg = reg_idx as u8;
            if Some(reg) == skip_reg {
                continue;
            }
            let Some(node) = self.graph.nodes.get(id as usize) else {
                continue;
            };
            if node.ty != IrType::Ref
                || !self.gp_reg_live.get(id as usize).copied().unwrap_or(false)
            {
                continue;
            }
            if matches!(node.op, Op::Const(_)) {
                continue;
            }
            if !IR_LOWER_LS_GPRS.contains(&reg)
                || !self.defined_nodes.get(id as usize).copied().unwrap_or(false)
                || self.home_dropped.get(id as usize).copied().unwrap_or(false)
            {
                all_covered = false;
                continue;
            }
            let Some(home) = self.home_offset_of(id) else {
                all_covered = false;
                continue;
            };
            let Ok(home16) = i16::try_from(home) else {
                all_covered = false;
                continue;
            };
            if !map_offsets.is_some_and(|e| e.frame_slot_offsets.contains(&home16)) {
                all_covered = false;
                continue;
            }
            reloads.push((reg, home16));
        }
        (reloads, all_covered)
    }

    pub(in crate::ir_lower) fn plan_fused_i2l_adds(&mut self) {
        let n = self.graph.nodes.len();
        self.fused_i2l = vec![false; n];
        self.fused_i2l_dropped_ands = vec![false; n];
        self.fused_i2l_and_masks.clear();
        if self.mir_mode != MirMode::Off {
            return;
        }
        let mut carry_target_count = vec![0u32; n];
        for &c in &self.carry_of {
            if let Some((_, cons)) = c {
                if let Some(cell) = carry_target_count.get_mut(cons as usize) {
                    *cell = cell.saturating_add(1);
                }
            }
        }
        let color = |id: NodeId| {
            self.slot_plan
                .node_color
                .get(id as usize)
                .copied()
                .flatten()
        };
        let is_deopt_pinned = |id: usize| {
            let named_reachable = self
                .deopt_named_reachable
                .get(id)
                .copied()
                .unwrap_or_else(|| self.deopt_named.get(id).copied().unwrap_or(false));
            let unreached = self.elide_unnamed_homes_on
                && !self.elide_reach.get(id).copied().unwrap_or(true)
                && !self.elide_held.get(id).copied().unwrap_or(true)
                && !self.elide_excluded.get(id).copied().unwrap_or(true);
            named_reachable && !unreached
        };
        for (b_idx, blk) in self.schedule.blocks.iter().enumerate() {
            for (apos, &nid) in blk.nodes.iter().enumerate() {
                let Some(an) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if an.op != Op::Add
                    || an.ty != IrType::Long
                    || an.inputs.len() < 2
                    || self
                        .test_and_remat
                        .get(nid as usize)
                        .copied()
                        .unwrap_or(false)
                {
                    continue;
                }
                for &cand in &an.inputs[..2] {
                    let ci = cand as usize;
                    let Some(cn) = self.graph.nodes.get(ci) else {
                        continue;
                    };
                    if cn.op != Op::I2L || cn.inputs.is_empty() {
                        continue;
                    }
                    let Some(cpos) = blk.nodes[..apos].iter().position(|&id| id == cand) else {
                        continue;
                    };
                    let i2l_in = cn.inputs[0];
                    let other = if cand == an.inputs[0] {
                        an.inputs[1]
                    } else {
                        an.inputs[0]
                    };
                    let carry_ok = match self.carry_of.get(ci).copied().flatten() {
                        None => true,
                        Some((_, cons)) if cons == nid => true,
                        Some(_) => false,
                    };
                    let ls_managed = self.ls_managed.get(ci).copied().unwrap_or(false);
                    let other_carry_ok = match self.carry_of.get(other as usize).copied().flatten() {
                        None => true,
                        Some((_, cons)) if cons == nid => true,
                        Some(_) => false,
                    };
                    if self.use_count.get(ci).copied().unwrap_or(0) != 1
                        || is_deopt_pinned(ci)
                        || self.schedule.node_to_block.get(ci).copied() != Some(b_idx)
                        || ls_managed
                        || !carry_ok
                        || self.carry_deferred.get(ci).copied().unwrap_or(false)
                        || !other_carry_ok
                        || self.carry_names(other)
                        || self.fused_i2l[ci]
                    {
                        continue;
                    }
                    // Try looking through a single-use `elided_byte_mask_ands` `And(raw, 0xFF)`
                    // first; fall back to `i2l_in` itself if `And` cannot be dropped.
                    let can_use_src = |src: NodeId,
                                       src_consumer: NodeId,
                                       scan_start: usize,
                                       skip_and: Option<NodeId>|
                     -> Option<(bool, bool)> {
                        if src == NO_NODE {
                            return None;
                        }
                        let src_carry = self.carry_of.get(src as usize).copied().flatten();
                        let src_carry_ok = match src_carry {
                            None => true,
                            Some((_, cons)) if cons == src_consumer => {
                                !self.carry_deferred.get(src as usize).copied().unwrap_or(false)
                            }
                            Some(_) => false,
                        };
                        let carried_to_consumer =
                            src_carry.is_some_and(|(_, cons)| cons == src_consumer);
                        if !src_carry_ok || (!carried_to_consumer && self.carry_names(src)) {
                            return None;
                        }
                        let src_gp = self.assigned_gpr(src);
                        let dropped_const = self.is_dropped_const(src);
                        let src_home_dropped = self
                            .home_dropped
                            .get(src as usize)
                            .copied()
                            .unwrap_or(true);
                        let src_has_home = !src_home_dropped || carried_to_consumer;
                        let ls_src = self.ls_managed.get(src as usize).copied().unwrap_or(false);
                        if (ls_src && src_home_dropped)
                            || (src_gp.is_none()
                                && !dropped_const
                                && (!src_has_home || self.planned_slot_off(src).is_err()))
                        {
                            return None;
                        }
                        let src_color = color(src);
                        let clobbered = blk.nodes[scan_start..apos].iter().any(|&later| {
                            if later == cand
                                || Some(later) == skip_and
                                || self.fused_i2l.get(later as usize).copied().unwrap_or(false)
                                || self
                                    .fused_index_and
                                    .get(later as usize)
                                    .copied()
                                    .flatten()
                                    .is_some()
                                || self
                                    .fused_i2l_dropped_ands
                                    .get(later as usize)
                                    .copied()
                                    .unwrap_or(false)
                            {
                                return false;
                            }
                            let c = color(later);
                            let r = self.assigned_gpr(later);
                            let later_node = self.graph.nodes.get(later as usize);
                            let gp_clobbered = src_gp.is_some_and(|rx| {
                                !IR_LOWER_LS_GPRS.contains(&rx)
                                    && later_node.is_some_and(|ln| {
                                        !ir_op_caller_saved_transparent(ln)
                                    })
                            });
                            let homeless_trap = !src_has_home
                                && !dropped_const
                                && later_node.is_some_and(|ln| {
                                    !self.node_id_cannot_deopt_here(later, ln)
                                        && !matches!(ln.op, Op::ArrayLoad(_) | Op::Guard { .. })
                                });
                            (c.is_some() && c == src_color)
                                || (r.is_some() && r == src_gp)
                                || gp_clobbered
                                || homeless_trap
                        });
                        if clobbered {
                            return None;
                        }
                        Some((carried_to_consumer, true))
                    };

                    let mut chosen: Option<(NodeId, Option<NodeId>, bool, Option<u32>)> = None;
                    let mask_node_base_ok = |mi: usize, mask_carry_ok: bool, mask_carried_to_cand: bool| {
                        self.use_count.get(mi).copied().unwrap_or(0) == 1
                            && !is_deopt_pinned(mi)
                            && self.schedule.node_to_block.get(mi).copied() == Some(b_idx)
                            && blk.nodes[..cpos].contains(&i2l_in)
                            && self.gp_reg_of.get(mi).copied().flatten().is_none()
                            && !self.ls_managed.get(mi).copied().unwrap_or(false)
                            && (!self.carry_names(i2l_in) || mask_carried_to_cand)
                            && mask_carry_ok
                            && carry_target_count[ci] <= u32::from(mask_carried_to_cand)
                            && !self.fused_test_and.get(mi).copied().unwrap_or(false)
                            && !self.test_and_remat.get(mi).copied().unwrap_or(false)
                            && self
                                .fused_index_and
                                .get(mi)
                                .copied()
                                .flatten()
                                .is_none()
                            && !self.fused_i2l_dropped_ands[mi]
                    };
                    let mask_carry_ok = match self.carry_of.get(i2l_in as usize).copied().flatten() {
                        None => true,
                        Some((_, cons)) if cons == cand => {
                            !self.carry_deferred.get(i2l_in as usize).copied().unwrap_or(false)
                        }
                        Some(_) => false,
                    };
                    let mask_carried_to_cand = self
                        .carry_of
                        .get(i2l_in as usize)
                        .copied()
                        .flatten()
                        .is_some_and(|(_, cons)| cons == cand);
                    if let Some(&raw) = self.elided_byte_mask_ands.get(&i2l_in) {
                        if mask_node_base_ok(i2l_in as usize, mask_carry_ok, mask_carried_to_cand) {
                            let scan_start = blk.nodes[..apos]
                                .iter()
                                .position(|&id| id == raw)
                                .map_or(0, |rpos| rpos + 1);
                            if let Some((raw_carried_to_mask, _)) =
                                can_use_src(raw, i2l_in, scan_start, Some(i2l_in))
                            {
                                chosen = Some((raw, Some(i2l_in), raw_carried_to_mask, None));
                            }
                        }
                    }
                    if chosen.is_none()
                        && mask_node_base_ok(i2l_in as usize, mask_carry_ok, mask_carried_to_cand)
                    {
                        if let Some(mnode) = self
                            .graph
                            .nodes
                            .get(i2l_in as usize)
                            .filter(|n| n.op == Op::And && n.ty == IrType::Int && n.inputs.len() == 2)
                        {
                            let imm_nonneg = |cid: NodeId| -> Option<u32> {
                                let kn = self.graph.nodes.get(cid as usize)?;
                                (kn.ty == IrType::Int)
                                    .then_some(&kn.op)
                                    .and_then(|op| match op {
                                        Op::Const(v) if (0..=i64::from(i32::MAX)).contains(v) => {
                                            Some(*v as u32)
                                        }
                                        _ => None,
                                    })
                            };
                            let raw_mask = match (
                                imm_nonneg(mnode.inputs[1]),
                                imm_nonneg(mnode.inputs[0]),
                            ) {
                                (Some(m), _) => Some((mnode.inputs[0], m)),
                                (None, Some(m)) => Some((mnode.inputs[1], m)),
                                (None, None) => None,
                            };
                            if let Some((raw, mask)) = raw_mask {
                                if let Some(rpos) = blk.nodes[..apos].iter().position(|&id| id == raw)
                                {
                                    if let Some((raw_carried, _)) =
                                        can_use_src(raw, i2l_in, rpos + 1, Some(i2l_in))
                                    {
                                        if !raw_carried {
                                            chosen = Some((raw, Some(i2l_in), false, Some(mask)));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if chosen.is_none() {
                        let x_carried_to_cand = self
                            .carry_of
                            .get(i2l_in as usize)
                            .copied()
                            .flatten()
                            .is_some_and(|(_, cons)| cons == cand);
                        if carry_target_count[ci] <= u32::from(x_carried_to_cand) {
                            if let Some((x_carried, _)) =
                                can_use_src(i2l_in, cand, cpos + 1, None)
                            {
                                chosen = Some((i2l_in, None, x_carried, None));
                            }
                        }
                    }
                    let Some((src, dropped_and, src_carried, and_mask)) = chosen else {
                        continue;
                    };
                    if let Some(cell) = self.carry_of.get_mut(ci) {
                        *cell = None;
                    }
                    if let Some(mask_and) = dropped_and {
                        if let Some(cell) = self.carry_of.get_mut(mask_and as usize) {
                            *cell = None;
                        }
                        self.fused_i2l_dropped_ands[mask_and as usize] = true;
                        if let Some(mask) = and_mask {
                            self.fused_i2l_and_masks.insert(mask_and, (src, mask));
                        }
                        if let Some(hd) = self.home_dropped.get_mut(mask_and as usize) {
                            *hd = true;
                        }
                    }
                    let retarget_byte_load = src_carried
                        && dropped_and.is_some_and(|mask_and| {
                            self.carry_of
                                .get(src as usize)
                                .copied()
                                .flatten()
                                .is_some_and(|(reg, _)| reg == RAX)
                                && blk.nodes[..apos]
                                    .iter()
                                    .position(|&id| id == src)
                                    .is_some_and(|rpos| {
                                        blk.nodes[rpos + 1..apos].iter().all(|&mid| {
                                            mid == mask_and
                                                || mid == ci as NodeId
                                                || self.opcost_node_emits_nothing_at_def(mid)
                                        })
                                    })
                        });
                    if src_carried {
                        if retarget_byte_load {
                            self.carry_of[src as usize] = Some((RAX, nid));
                        } else {
                            self.carry_of[src as usize] = None;
                            if !self.is_dropped_const(src) {
                                if let Some(hd) = self.home_dropped.get_mut(src as usize) {
                                    *hd = false;
                                }
                            }
                        }
                    }
                    self.fused_i2l[ci] = true;
                    break;
                }
            }
        }
    }

    pub(in crate::ir_lower) fn fused_i2l_tail_carry_pair(
        &self,
        nodes: &[NodeId],
        w: usize,
        plan: &[(NodeId, NodeId)],
    ) -> Option<(NodeId, NodeId)> {
        if w < 2 {
            return None;
        }
        let mid = nodes[w - 1];
        let cons = nodes[w];
        let cn = self.graph.nodes.get(cons as usize)?;
        if !self.fused_i2l.get(mid as usize).copied().unwrap_or(false)
            || cn.op != Op::Add
            || cn.ty != IrType::Long
            || cn.inputs.len() < 2
            || self.test_and_remat.get(cons as usize).copied().unwrap_or(false)
            || self.dead_home_clears.contains_key(&cons)
        {
            return None;
        }
        let prev = nodes[w - 2];
        let mn = self.graph.nodes.get(mid as usize)?;
        if mn.inputs.first() != Some(&prev) || (cn.inputs[0] != mid && cn.inputs[1] != mid) {
            return None;
        }
        let other = if cn.inputs[0] == mid { cn.inputs[1] } else { cn.inputs[0] };
        if self.carry_names(other)
            || plan.iter().any(|&(p, _)| p == other)
            || !self.tail_carry_producer_ok(prev)
        {
            return None;
        }
        Some((prev, cons))
    }

    pub(in crate::ir_lower) fn has_carried_fused_i2l_input(
        &self,
        cons: NodeId,
        plan: &[(NodeId, NodeId)],
    ) -> bool {
        let Some(cn) = self.graph.nodes.get(cons as usize) else {
            return false;
        };
        cn.op == Op::Add
            && cn.ty == IrType::Long
            && cn.inputs.len() >= 2
            && cn.inputs[..2].iter().any(|&inp| {
                self.fused_i2l.get(inp as usize).copied().unwrap_or(false)
                    && self.graph.nodes.get(inp as usize).is_some_and(|in_n| {
                        in_n.inputs.first().is_some_and(|&x| {
                            let x = if self
                                .fused_i2l_dropped_ands
                                .get(x as usize)
                                .copied()
                                .unwrap_or(false)
                            {
                                self.elided_byte_mask_ands.get(&x).copied().unwrap_or(x)
                            } else {
                                x
                            };
                            self.carry_of
                                .get(x as usize)
                                .copied()
                                .flatten()
                                .is_some_and(|(_, t)| t == cons)
                                || plan.iter().any(|&(p, t)| p == x && t == cons)
                        })
                    })
            })
    }

    pub(in crate::ir_lower) fn try_emit_fused_add_i2l(&mut self, id: NodeId, slot: i32) -> bool {
        let node = &self.graph.nodes[id as usize];
        if node.op != Op::Add || node.ty != IrType::Long || node.inputs.len() < 2 {
            return false;
        }
        let (a, b) = (node.inputs[0], node.inputs[1]);
        let (acc, i2l_in) = if self.fused_i2l.get(b as usize).copied().unwrap_or(false) {
            (a, self.graph.nodes[b as usize].inputs[0])
        } else if self.fused_i2l.get(a as usize).copied().unwrap_or(false) {
            (b, self.graph.nodes[a as usize].inputs[0])
        } else {
            return false;
        };
        let masked_i2l = if self
            .fused_i2l_dropped_ands
            .get(i2l_in as usize)
            .copied()
            .unwrap_or(false)
        {
            self.fused_i2l_and_masks.get(&i2l_in).copied()
        } else {
            None
        };
        let x = if let Some((raw, _)) = masked_i2l {
            raw
        } else if self
            .fused_i2l_dropped_ands
            .get(i2l_in as usize)
            .copied()
            .unwrap_or(false)
        {
            self.elided_byte_mask_ands
                .get(&i2l_in)
                .copied()
                .unwrap_or(i2l_in)
        } else {
            i2l_in
        };
        let emit_movsxd_reg = |lower: &mut Self, reg: u8, src: NodeId| {
            if reg == RCX {
                lower.note_rcx_written();
            }
            if let Some((_, mask)) = masked_i2l {
                if let Some(rx) = lower.resident_gpr(src) {
                    let rex = (u8::from(rx >= 8) << 2) | u8::from(reg >= 8);
                    if rex != 0 {
                        lower.buf.emit_byte(0x40 | rex);
                    }
                    lower.buf.emit(&[0x89, 0xC0 | ((rx & 7) << 3) | (reg & 7)]);
                } else {
                    lower.gp_load_value(reg, src);
                }
                lower.emit_and_reg32_imm(reg, mask);
                return;
            }
            if let Some(rx) = lower.resident_gpr(src) {
                if lower.int_already_sign_extended(src) {
                    lower.emit_mov_reg_reg64(reg, rx);
                } else {
                    let rex = 0x48 | if reg >= 8 { 4 } else { 0 } | if rx >= 8 { 1 } else { 0 };
                    lower
                        .buf
                        .emit(&[rex, 0x63, 0xC0 | ((reg & 7) << 3) | (rx & 7)]);
                }
            } else if lower
                .graph
                .nodes
                .get(src as usize)
                .is_some_and(|n| matches!(n.op, Op::Const(_)))
            {
                lower.gp_load_value(reg, src);
                if !lower.int_already_sign_extended(src) {
                    let rex = if reg >= 8 { 0x4D } else { 0x48 };
                    lower
                        .buf
                        .emit(&[rex, 0x63, 0xC0 | ((reg & 7) << 3) | (reg & 7)]);
                }
            } else if !lower.carry_names(src)
                && !matches!(lower.tail_carry, Some((p, _, _)) if p == src)
            {
                if let Ok(off) = lower.slot_of_checked(src) {
                    lower.token_read_check(src);
                    if reg == RAX
                        && lower.publish_reload_elide_on
                        && !lower
                            .publish_reload_excluded
                            .get(src as usize)
                            .copied()
                            .unwrap_or(true)
                        && lower.int_already_sign_extended(src)
                        && lower.rax_home_mirror.is_some_and(|(s, home, _, end)| {
                            s == RAX && home == off && end == lower.buf.pos()
                        })
                    {
                        lower.publish_reload_elides.push((lower.buf.pos(), src));
                        if let Some(cell) = lower.publish_reload_elided.get_mut(src as usize) {
                            *cell = true;
                        }
                        return;
                    }
                    let rex = if reg >= 8 { 0x4C } else { 0x48 };
                    lower.buf.emit(&[rex, 0x63]);
                    lower.emit_rbp_modrm_disp(reg, off);
                    return;
                }
                lower.gp_load_value(reg, src);
                if !lower.int_already_sign_extended(src) {
                    let rex = if reg >= 8 { 0x4D } else { 0x48 };
                    lower
                        .buf
                        .emit(&[rex, 0x63, 0xC0 | ((reg & 7) << 3) | (reg & 7)]);
                }
            } else {
                lower.gp_load_value(reg, src);
                if !lower.int_already_sign_extended(src) {
                    let rex = if reg >= 8 { 0x4D } else { 0x48 };
                    lower
                        .buf
                        .emit(&[rex, 0x63, 0xC0 | ((reg & 7) << 3) | (reg & 7)]);
                }
            }
        };
        let emit_add_rr = |lower: &mut Self, d: u8, s: u8| {
            let rex = 0x48
                | if s >= 8 { 4 } else { 0 }
                | if d >= 8 { 1 } else { 0 };
            lower
                .buf
                .emit(&[rex, 0x01, 0xC0 | ((s & 7) << 3) | (d & 7)]);
        };
        let emit_add2_into = |lower: &mut Self, d: u8, a: u8, b: u8| {
            if d == a {
                emit_add_rr(lower, d, b);
            } else if d == b {
                emit_add_rr(lower, d, a);
            } else if a != 4 || b != 4 {
                let (base, index) = if b == 4 { (b, a) } else { (a, b) };
                let (bytes, len) = lea_reg_base_index_bytes(d, base, index, true);
                lower.buf.emit(&bytes[..len]);
            } else {
                lower.emit_mov_reg_reg64(d, a);
                emit_add_rr(lower, d, b);
            }
        };
        if self.carry_names(acc) {
            self.gp_load_value(RAX, acc);
            if masked_i2l.is_none() && !self.carry_names(x) {
                if let Some(rx) = self
                    .resident_gpr(x)
                    .filter(|_| self.int_already_sign_extended(x))
                {
                    // ADD RAX, rx
                    let rex = if rx >= 8 { 0x4C } else { 0x48 };
                    self.buf.emit(&[rex, 0x01, 0xC0 | ((rx & 7) << 3)]);
                    self.store_rax(slot);
                    return true;
                }
            }
            emit_movsxd_reg(self, RCX, x);
            self.buf.emit(&[0x48, 0x01, 0xC8]); // ADD RAX, RCX
            self.store_rax(slot);
            return true;
        }
        let dst = self.integer_result_gpr(IrType::Long, slot);
        let acc_reg = self.resident_gpr(acc);
        let x_sext_reg = (masked_i2l.is_none())
            .then(|| {
                self.resident_gpr(x)
                    .filter(|_| self.int_already_sign_extended(x))
            })
            .flatten();
        let x_carried_here = self
            .carry_of
            .get(x as usize)
            .copied()
            .flatten()
            .is_some_and(|(reg, cons)| reg == RAX && cons == id)
            || matches!(self.live_carry, Some((p, c, RAX, _)) if p == x && c == id);
        let x_tail_carried = matches!(self.tail_carry, Some((p, c, _)) if p == x && c == id);
        if let (Some(d), Some(r_acc)) = (dst, acc_reg) {
            if (!self.carry_names(x) || x_carried_here) && self.carry_at_store(slot).is_none() {
                if let Some(rx) = (!self.carry_names(x) && !x_tail_carried)
                    .then_some(())
                    .and(x_sext_reg)
                {
                    emit_add2_into(self, d, r_acc, rx);
                    self.publish_integer_result(d, slot);
                    return true;
                }
                emit_movsxd_reg(self, RAX, x);
                emit_add2_into(self, d, r_acc, RAX);
                self.publish_integer_result(d, slot);
                return true;
            }
        }
        if let Some(r_acc) = acc_reg {
            if let Some(rx) = (!self.carry_names(x) && !x_tail_carried)
                .then_some(())
                .and(x_sext_reg)
            {
                emit_add2_into(self, RAX, r_acc, rx);
                self.store_rax(slot);
                return true;
            }
            emit_movsxd_reg(self, RAX, x);
            emit_add_rr(self, RAX, r_acc);
            self.store_rax(slot);
            return true;
        }
        emit_movsxd_reg(self, RAX, x);
        if !self.emit_alu_acc_imm(acc, 0x05, true) && !self.emit_alu_acc_frame(acc, 0x05, true) {
            self.gp_load_value(RCX, acc);
            self.buf.emit(&[0x48, 0x01, 0xC8]); // ADD RAX, RCX
        }
        self.store_rax(slot);
        true
    }
}

/// Simulate or apply back-edge phi source coalescing onto `gp_reg_of` / `phi_coalesced_src`.
pub(in crate::ir_lower) fn coalesce_back_edge_phi_sources_with(
    graph: &Graph,
    schedule: &Schedule,
    slot_plan: &SlotPlan,
    phis_by_merge: &HashMap<NodeId, Vec<NodeId>>,
    gp_reg_of: &mut [Option<u8>],
    phi_coalesced_src: &mut [bool],
) -> usize {
    let n = gp_reg_of.len();
    let mut phi_coalesced = 0usize;
    let mut use_count = vec![0u32; graph.nodes.len()];
    for node in &graph.nodes {
        for &input in &node.inputs {
            if input != NO_NODE {
                if let Some(c) = use_count.get_mut(input as usize) {
                    *c = c.saturating_add(1);
                }
            }
        }
    }
    let foreign_phis_admitted = ir_phi_coalesce_foreign_phi_enabled();
    for p in 0..graph.nodes.len().min(n) {
        let Some(pn) = graph.nodes.get(p) else {
            continue;
        };
        if pn.op != Op::Phi || !matches!(pn.ty, IrType::Int | IrType::Long) {
            continue;
        }
        let Some(reg) = gp_reg_of.get(p).copied().flatten() else {
            continue;
        };
        if !IR_LOWER_LS_GPRS.contains(&reg) {
            continue;
        }
        let Some(&merge_ctrl) = pn.inputs.first() else {
            continue;
        };
        let Some(merge) = graph.nodes.get(merge_ctrl as usize) else {
            continue;
        };
        if !matches!(merge.op, Op::Merge | Op::Region) {
            continue;
        }
        let Some(header) = ctrl_block_of(graph, schedule, merge_ctrl) else {
            continue;
        };
        for k in 0..merge.inputs.len() {
            let Some(&v) = pn.inputs.get(k + 1) else {
                continue;
            };
            let Some(&ctrl_in) = merge.inputs.get(k) else {
                continue;
            };
            let Some(b) = ctrl_block_of(graph, schedule, ctrl_in) else {
                continue;
            };
            if v == NO_NODE
                || !phi_source_coalesces_with(
                    graph,
                    schedule,
                    slot_plan,
                    phis_by_merge,
                    gp_reg_of,
                    phi_coalesced_src,
                    p,
                    v as usize,
                    b,
                    header,
                    reg,
                    &use_count,
                    foreign_phis_admitted,
                )
            {
                continue;
            }
            if let Some(cell) = gp_reg_of.get_mut(v as usize) {
                *cell = Some(reg);
            }
            if let Some(cell) = phi_coalesced_src.get_mut(v as usize) {
                *cell = true;
            }
            phi_coalesced += 1;
        }
    }
    phi_coalesced
}

#[allow(clippy::too_many_arguments)]
pub(in crate::ir_lower) fn phi_source_coalesces_with(
    graph: &Graph,
    schedule: &Schedule,
    slot_plan: &SlotPlan,
    phis_by_merge: &HashMap<NodeId, Vec<NodeId>>,
    gp_reg_of: &[Option<u8>],
    phi_coalesced_src: &[bool],
    p: usize,
    v: usize,
    b: usize,
    header: usize,
    reg: u8,
    use_count: &[u32],
    foreign_phis_admitted: bool,
) -> bool {
    let (Some(pn), Some(vn)) = (graph.nodes.get(p), graph.nodes.get(v)) else {
        return false;
    };
    if !matches!(vn.op, Op::Add | Op::Sub) || vn.ty != pn.ty {
        return false;
    }
    if use_count.get(v).copied() != Some(1)
        || phi_coalesced_src.get(v).copied().unwrap_or(true)
        || gp_reg_of.get(v).is_none()
    {
        return false;
    }
    if schedule.node_to_block.get(v).copied() != Some(b) {
        return false;
    }
    let Some(block) = schedule.blocks.get(b) else {
        return false;
    };
    if block.terminator.is_some() || block.successors.as_slice() != [header] {
        return false;
    }
    let Some(&merge_ctrl) = pn.inputs.first() else {
        return false;
    };
    let Some(merge) = graph.nodes.get(merge_ctrl as usize) else {
        return false;
    };
    let from_b = merge
        .inputs
        .iter()
        .filter(|&&c| ctrl_block_of(graph, schedule, c) == Some(b))
        .count();
    if from_b != 1 {
        return false;
    }
    let phi = p as NodeId;
    let Some(at) = block.nodes.iter().position(|&x| x as usize == v) else {
        return false;
    };
    for &x in block.nodes.iter().skip(at + 1) {
        let Some(xn) = graph.nodes.get(x as usize) else {
            return false;
        };
        if !op_cannot_deopt(&xn.op) || xn.inputs.contains(&phi) {
            return false;
        }
    }
    if let Some(phis) = phis_by_merge.get(&merge_ctrl) {
        for &q in phis {
            if q == phi {
                continue;
            }
            let Some(qn) = graph.nodes.get(q as usize) else {
                return false;
            };
            for (k, &ctrl_in) in merge.inputs.iter().enumerate() {
                if ctrl_block_of(graph, schedule, ctrl_in) == Some(b)
                    && qn.inputs.get(k + 1) == Some(&phi)
                {
                    return false;
                }
            }
        }
    }
    let Some(vr) = slot_plan.range.get(v).copied().flatten() else {
        return false;
    };
    for (w, r) in gp_reg_of.iter().enumerate() {
        if *r != Some(reg) || w == p || w == v {
            continue;
        }
        match graph.nodes.get(w) {
            Some(wn) if wn.op != Op::Phi => {}
            Some(wn)
                if foreign_phis_admitted
                    && foreign_phi_spares_block_with(graph, schedule, wn, b, merge_ctrl) => {}
            _ => return false,
        }
        let Some(wr) = slot_plan.range.get(w).copied().flatten() else {
            return false;
        };
        if !(wr.hi < vr.lo || wr.lo > vr.hi) {
            return false;
        }
    }
    true
}

pub(in crate::ir_lower) fn foreign_phi_spares_block_with(
    graph: &Graph,
    schedule: &Schedule,
    wn: &Node,
    b: usize,
    header_merge: NodeId,
) -> bool {
    if wn.op != Op::Phi {
        return false;
    }
    let Some(&w_merge) = wn.inputs.first() else {
        return false;
    };
    if w_merge == header_merge {
        return false;
    }
    let Some(mn) = graph.nodes.get(w_merge as usize) else {
        return false;
    };
    if !matches!(mn.op, Op::Merge | Op::Region) {
        return false;
    }
    mn.inputs
        .iter()
        .all(|&c| matches!(ctrl_block_of(graph, schedule, c), Some(pb) if pb != b))
}

#[allow(clippy::too_many_arguments)]
pub(in crate::ir_lower) fn assign_free_callee_saved_loop_invariants(
    graph: &Graph,
    schedule: &Schedule,
    plan: &SlotPlan,
    live: &crate::regalloc::LiveModel,
    clobbers: &[(usize, Vec<crate::regalloc::PhysReg>)],
    split_gp_regs: &[u8],
    gp_reg_of: &mut [Option<u8>],
    reg_of: &[Option<u8>],
    split_managed: &[bool],
) {
    let mut gp_effective = gp_reg_of.to_vec();
    if !split_managed.iter().any(|&m| m)
        && split_gp_regs.is_empty()
        && ir_phi_coalesce_back_edge_enabled(graph)
    {
        let mut phis_by_merge: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for (pid, pn) in graph.nodes.iter().enumerate() {
            if pn.op == Op::Phi {
                if let Some(&merge) = pn.inputs.first() {
                    phis_by_merge.entry(merge).or_default().push(pid as NodeId);
                }
            }
        }
        let mut src_sim = vec![false; gp_effective.len()];
        coalesce_back_edge_phi_sources_with(
            graph,
            schedule,
            plan,
            &phis_by_merge,
            &mut gp_effective,
            &mut src_sim,
        );
    }
    let mut occupied: std::collections::HashMap<u8, Option<(bool, Vec<(usize, usize)>)>> =
        ir_gp_file()
            .iter()
            .copied()
            .filter(|r| !split_gp_regs.contains(r))
            .map(|r| (r, Some((false, Vec::new()))))
            .collect();
    for (oid, slot) in gp_effective.iter().enumerate() {
        let Some(r) = *slot else {
            continue;
        };
        let Some(entry) = occupied.get_mut(&r) else {
            continue;
        };
        if let Some(orng) = plan.range.get(oid).copied().flatten() {
            if let Some((has_phi, vec)) = entry.as_mut() {
                if graph.nodes.get(oid).is_some_and(|nd| nd.op == Op::Phi) {
                    *has_phi = true;
                }
                vec.push((orng.lo, orng.hi));
            }
        } else {
            *entry = None;
        }
    }
    let candidates: Vec<u8> = ir_gp_file()
        .iter()
        .copied()
        .filter(|r| occupied.get(r).is_some_and(Option::is_some))
        .collect();
    if candidates.is_empty() {
        return;
    }
    let n = graph.nodes.len();
    let nb = schedule.blocks.len();
    // Detect blocks that belong to loops containing calls/allocs (so we prioritize call-free loops for Refs).
    let mut block_in_call_loop = vec![false; nb];
    for cb in 0..nb {
        let blk = &schedule.blocks[cb];
        let has_call = blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
            graph.nodes.get(nid as usize).is_some_and(|nd| {
                matches!(
                    nd.op,
                    Op::Call { .. }
                        | Op::IndyBridge { .. }
                        | Op::NewArray { .. }
                        | Op::NewCp { .. }
                        | Op::MonitorEnter
                        | Op::MonitorExit
                        | Op::StoreStatic { .. }
                )
            })
        });
        if has_call {
            block_in_call_loop[cb] = true;
        }
    }
    let mut cands: Vec<(bool, u64, usize)> = Vec::new();
    for id in 0..n {
        if gp_reg_of.get(id).copied().flatten().is_some()
            || gp_effective.get(id).copied().flatten().is_some()
            || reg_of.get(id).copied().flatten().is_some()
            || split_managed.get(id).copied().unwrap_or(false)
            || plan.node_color.get(id).copied().flatten().is_none()
        {
            continue;
        }
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        let ty_ok = matches!(node.ty, IrType::Int | IrType::Long)
            || (ir_ref_residency_enabled() && node.ty == IrType::Ref);
        let non_null_ref_const =
            node.ty == IrType::Ref && matches!(node.op, Op::Const(raw) if raw != 0);
        if !ty_ok
            || matches!(node.op, Op::ConstF(_) | Op::Phi)
            || (matches!(node.op, Op::Const(_)) && !non_null_ref_const)
        {
            continue;
        }
        let weight = live.weight.get(id).copied().unwrap_or(0);
        if weight < 1 {
            continue;
        }
        let def_blk = schedule.node_to_block.get(id).copied().unwrap_or(nb);
        if def_blk >= nb || live.loop_depth.get(def_blk).copied().unwrap_or(0) > 0 {
            continue;
        }
        // Check whether any reader sits inside a loop, and for Refs prefer call-free loops.
        let nid = id as NodeId;
        let mut in_loop_use = false;
        let mut uses_in_call_block = false;
        for (uid, un) in graph.nodes.iter().enumerate() {
            if un.op == Op::Dead || !un.inputs.contains(&nid) {
                continue;
            }
            let ub = schedule.node_to_block.get(uid).copied().unwrap_or(nb);
            if ub < nb && live.loop_depth.get(ub).copied().unwrap_or(0) > 0 {
                in_loop_use = true;
                if block_in_call_loop[ub] {
                    uses_in_call_block = true;
                }
            }
        }
        if !in_loop_use {
            continue;
        }
        // Rank call-free loop uses ahead of call-block uses, then weight, then id.
        cands.push((node.ty == IrType::Ref && uses_in_call_block, weight, id));
    }
    cands.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    for (_, _, id) in cands {
        let Some(range) = plan.range.get(id).copied().flatten() else {
            continue;
        };
        let reg_ok = |r: u8, require_empty: bool| -> bool {
            let Some(Some((has_phi, intervals))) = occupied.get(&r) else {
                return false;
            };
            if require_empty {
                if !intervals.is_empty() {
                    return false;
                }
            } else if *has_phi
                || intervals
                    .iter()
                    .any(|&(lo, hi)| lo <= range.hi && range.lo <= hi)
            {
                return false;
            }
            !clobbered_within(
                clobbers,
                range.lo,
                range.hi,
                crate::regalloc::PhysReg::gp(r),
            )
        };
        let Some(&reg) = candidates
            .iter()
            .find(|&&r| reg_ok(r, true))
            .or_else(|| candidates.iter().find(|&&r| reg_ok(r, false)))
        else {
            continue;
        };
        gp_reg_of[id] = Some(reg);
        if let Some(Some((_, intervals))) = occupied.get_mut(&reg) {
            intervals.push((range.lo, range.hi));
        }
    }
}

impl<'a> Lowerer<'a> {
    /// Snapshot the live callee-saved (`IR_LOWER_LS_GPRS`) `IrType::Ref` register
    /// residency leaving `block_idx` (captured before edge-specific terminator /
    /// phi / vector-preloop emissions). Skips blocks with back-edge polls,
    /// `ls_edge_copies` leaving `block_idx`, or possible vector preloops.
    pub(in crate::ir_lower) fn record_block_exit_ref_owners(&mut self, block_idx: usize) {
        if !self.ref_residency_on {
            return;
        }
        let blk = &self.schedule.blocks[block_idx];
        if blk.successors.iter().any(|&s| s <= block_idx)
            || self.ls_edge_copies.iter().any(|e| e.pred == block_idx)
        {
            return;
        }
        let may_emit_vec_preloop = blk.terminator.is_none()
            && blk
                .successors
                .first()
                .is_some_and(|&s| self.schedule.blocks[s].predecessors.len() > 1)
            && crate::ir_vector_loop::ir_vector_loop_enabled()
            && self
                .vec_plans
                .as_ref()
                .is_none_or(|ps| ps.iter().any(|p| p.entry_pred == block_idx));
        if may_emit_vec_preloop {
            return;
        }
        if self.block_exit_ref_owners.len() <= block_idx {
            self.block_exit_ref_owners.resize(self.schedule.blocks.len(), None);
        }
        let mut snap = [None; 16];
        for (slot, owner) in self.gp_reg_owner.iter().enumerate() {
            if !IR_LOWER_LS_GPRS.contains(&(slot as u8)) {
                continue;
            }
            let Some(id) = *owner else {
                continue;
            };
            if self.graph.nodes.get(id as usize).map(|n| n.ty) == Some(IrType::Ref)
                && self.gp_reg_live.get(id as usize).copied().unwrap_or(false)
            {
                snap[slot] = Some(id);
            }
        }
        self.block_exit_ref_owners[block_idx] = Some(snap);
    }

    /// Restore `IrType::Ref` register residency from a single already-lowered predecessor.
    pub(in crate::ir_lower) fn restore_block_exit_ref_owners(&mut self, pred_block: usize) {
        self.invalidate_ref_residency(None);
        for slot in 0..self.gp_reg_owner.len() {
            if let Some(prev) = self.gp_reg_owner[slot] {
                if self.graph.nodes.get(prev as usize).map(|n| n.ty) == Some(IrType::Ref) {
                    self.gp_reg_owner[slot] = None;
                }
            }
        }
        let Some(Some(snap)) = self.block_exit_ref_owners.get(pred_block).copied() else {
            return;
        };
        for (slot, owner_opt) in snap.into_iter().enumerate() {
            let Some(owner) = owner_opt else {
                continue;
            };
            if let Some(prev) = self.gp_reg_owner[slot] {
                if prev != owner {
                    if let Some(cell) = self.gp_reg_live.get_mut(prev as usize) {
                        *cell = false;
                    }
                }
            }
            self.gp_reg_owner[slot] = Some(owner);
            if let Some(cell) = self.gp_reg_live.get_mut(owner as usize) {
                *cell = true;
            }
        }
    }
}
