// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Fast-path lowering helpers and per-class compact-only latch hoisting for
//! `OpCostRows` field/typeCheck loops (`getfield`, `typeCheck`, `virt2`).

use super::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(in crate::ir_lower) struct OpcostCompileGuards {
    compact_latch_safe_blocks: Vec<bool>,
    compact_latch_classes: HashSet<u32>,
    preheader_compact_latches: HashMap<usize, (usize, Vec<usize>)>,
    block_compact_checked: (Option<usize>, HashSet<NodeId>),
    cold_lazy_homes: HashSet<NodeId>,
}

impl<'a> Lowerer<'a> {
    /// Clear any per-compile state on this `Lowerer`.
    pub(in crate::ir_lower) fn opcost_reset_compile_guards(&self) {
        *self.opcost_guards.borrow_mut() = OpcostCompileGuards::default();
    }

    #[cfg(test)]
    pub(in crate::ir_lower) fn opcost_set_compact_latch_for_test(
        &self,
        cid: u32,
        num_blocks: usize,
    ) {
        let mut g = self.opcost_guards.borrow_mut();
        *g = OpcostCompileGuards::default();
        g.compact_latch_classes.insert(cid);
        g.compact_latch_safe_blocks = vec![true; num_blocks];
    }

    /// Skip the per-load bit-63 tag check when `ZGC_READ_BARRIER_ARMED == 0`
    /// is already hoisted at entry/preheader and rechecked at covered polls.
    pub(in crate::ir_lower) fn emit_zgc_plain_ref_word_guard_fast(
        &mut self,
        dst: u8,
        slow: &mut Vec<usize>,
    ) {
        if self.zgc_unarmed_proven_here() {
            return;
        }
        self.emit_zgc_plain_ref_word_guard_core(dst, slow);
    }

    /// True when `mov dst, [receiver + off]` may overwrite `receiver` directly
    /// (no post-load barrier/slow edge reads `receiver` after the load).
    pub(in crate::ir_lower) fn opcost_allow_in_place_ref_load(
        &self,
        _base: NodeId,
        colored_base: Option<u64>,
        implicit_nn_site: Option<usize>,
    ) -> bool {
        colored_base.is_none()
            && implicit_nn_site.is_none()
            && (self.zgc_fused_gate.is_none() || self.zgc_unarmed_proven_here())
    }

    /// Track `base` as compact-proven within the current block even if a prior
    /// load's `had_slow_rejoin` cleared `block_cse` (used only after a deopting
    /// compact guard or hoisted compact latch, never after a rejoining legacy arm).
    pub(in crate::ir_lower) fn opcost_mark_block_compact_checked(&self, base: NodeId) {
        let blk = self.cur_lower_block;
        let mut entry = self.opcost_guards.borrow_mut();
        if entry.block_compact_checked.0 != Some(blk) {
            entry.block_compact_checked.0 = Some(blk);
            entry.block_compact_checked.1.clear();
        }
        entry.block_compact_checked.1.insert(base);
    }

    pub(in crate::ir_lower) fn opcost_block_compact_checked(&self, base: NodeId) -> bool {
        let blk = self.cur_lower_block;
        let g = self.opcost_guards.borrow();
        g.block_compact_checked.0 == Some(blk) && g.block_compact_checked.1.contains(&base)
    }

    pub(in crate::ir_lower) fn opcost_compact_latch_proven_here(
        &self,
        block: Option<usize>,
        def_id: Option<NodeId>,
    ) -> bool {
        let (Some(b), Some(id)) = (block, def_id) else {
            return false;
        };
        let Some(&cid) = self.graph.field_decl_class.get(&id) else {
            return false;
        };
        let g = self.opcost_guards.borrow();
        g.compact_latch_classes.contains(&cid)
            && g.compact_latch_safe_blocks.get(b).copied().unwrap_or(false)
    }

    pub(in crate::ir_lower) fn opcost_class_compact_latch_proven(
        &self,
        block: Option<usize>,
        cid: u32,
    ) -> bool {
        let Some(b) = block else {
            return false;
        };
        let g = self.opcost_guards.borrow();
        g.compact_latch_classes.contains(&cid)
            && g.compact_latch_safe_blocks.get(b).copied().unwrap_or(false)
    }

    fn emit_compact_latch_cmp(&mut self, addr: usize) {
        self.emit_mov_reg_imm64(R10, addr as u64);
        self.buf.emit(&[0x41, 0x80, 0x3A, 0x00]); // CMP BYTE PTR [R10], 0
    }

    /// Emit any per-class compact-only latch guards scheduled for `block_idx`.
    pub(in crate::ir_lower) fn opcost_emit_preheader_compact_latches(&mut self, block_idx: usize) {
        let entry = self
            .opcost_guards
            .borrow()
            .preheader_compact_latches
            .get(&block_idx)
            .cloned();
        let Some((pre_bci, addrs)) = entry else {
            return;
        };
        for addr in addrs {
            self.emit_compact_latch_cmp(addr);
            self.emit_deopt_unless(0x84, pre_bci, DeoptReason::SpeculationFailed);
        }
    }

    fn opcost_safepoint_ready_at_top(&self, blk_idx: usize, bci: usize) -> bool {
        if self.pc_is_in_a_spliced_body(bci) || self.keep_set_chain_only_pcs.contains(&bci) {
            return false;
        }
        let Some(&si) = self.safepoint_first_by_bci.get(&bci) else {
            return false;
        };
        let Some(sp) = self.graph.safepoints.get(si) else {
            return false;
        };
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| {
                if v == NO_NODE {
                    return true;
                }
                if !self.frame_value_located(v)
                    || self.site_named.get(v as usize).copied().unwrap_or(false)
                {
                    return false;
                }
                let Some(node) = self.graph.nodes.get(v as usize) else {
                    return false;
                };
                if matches!(
                    node.op,
                    Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Dead
                ) {
                    return true;
                }
                let Some(&b_v) = self.schedule.node_to_block.get(v as usize) else {
                    return false;
                };
                if b_v >= self.schedule.blocks.len() || !self.schedule.dom.is_reachable(b_v) {
                    return false;
                }
                if matches!(node.op, Op::Phi) {
                    self.schedule.dom.dominates(b_v, blk_idx)
                } else {
                    b_v != blk_idx && self.schedule.dom.dominates(b_v, blk_idx)
                }
            })
    }

    fn opcost_find_entry_guard_bci(&self) -> Option<usize> {
        let entry_bci = self
            .schedule
            .blocks
            .first()
            .and_then(|b| self.graph.nodes.get(b.ctrl as usize))
            .and_then(|n| n.bytecode_pc)
            .unwrap_or(0);
        if entry_bci == 0
            && !self.pc_is_in_a_spliced_body(entry_bci)
            && self.safepoint_first_by_bci.contains_key(&entry_bci)
            && self.flat_site_frame_located(entry_bci)
        {
            return Some(entry_bci);
        }
        let b0 = self.schedule.blocks.first()?;
        for &nid in b0.nodes.iter().chain(b0.terminator.iter()) {
            let Some(n) = self.graph.nodes.get(nid as usize) else {
                continue;
            };
            if let Some(bci) = n.bytecode_pc {
                if self.opcost_safepoint_ready_at_top(0, bci) {
                    return Some(bci);
                }
            }
            if n.op != Op::Dead && !matches!(n.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Proj(_) | Op::Start | Op::IndyRootRef { .. }) {
                break;
            }
        }
        None
    }

    fn opcost_find_preheader_guard_bci(&self, pre_b: usize, in_cycle: &[bool]) -> Option<usize> {
        let mut cur = pre_b;
        for hop in 0..5 {
            let blk = &self.schedule.blocks[cur];
            if let Some(bci) = blk
                .nodes
                .iter()
                .chain(blk.terminator.iter())
                .filter_map(|&nid| self.graph.nodes.get(nid as usize)?.bytecode_pc)
                .find(|&bci| self.opcost_safepoint_ready_at_top(pre_b, bci))
            {
                return Some(bci);
            }
            if blk.predecessors.len() != 1 {
                break;
            }
            let pred = blk.predecessors[0];
            if pred >= in_cycle.len() || in_cycle[pred] {
                break;
            }
            let pred_blk = &self.schedule.blocks[pred];
            let has_side_effect = hop > 0
                && pred_blk.nodes.iter().any(|&nid| {
                    self.graph.nodes.get(nid as usize).is_some_and(|n| {
                        n.op != Op::Dead
                            && !matches!(n.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Proj(_) | Op::Start | Op::IndyRootRef { .. })
                    })
                });
            if has_side_effect {
                break;
            }
            cur = pred;
        }
        self.opcost_safepoint_ready_at_top(pre_b, 0).then_some(0)
    }

    /// Hoist per-class compact-only latches (`class_compact_only_guard`) to
    /// entry block 0 or dominating loop preheaders alongside `layout_epoch`.
    pub(in crate::ir_lower) fn opcost_hoist_compact_latches(&mut self) {
        if self.leaf_entry.plan.leaf_frame
            || !self.layout_guard_deopt_on
            || !self.proven_scope_on
            || !self.proven_preheader_on
            || self.graph.method_self_lock.is_some()
            || !self.graph.catch_arm_sites.is_empty()
            || self.schedule.blocks.is_empty()
        {
            return;
        }
        let nb = self.schedule.blocks.len();
        let cycles = self.field_proof_cycle_blocks().to_vec();
        let mut candidates: Vec<(u32, usize, Vec<usize>)> = Vec::new();
        let mut by_cid: HashMap<u32, (usize, Vec<usize>)> = HashMap::new();
        for (bi, blk) in self.schedule.blocks.iter().enumerate() {
            if !cycles.get(bi).copied().unwrap_or(false)
                || self.call_throw_entry_blocks.contains(&bi)
            {
                continue;
            }
            for &nid in &blk.nodes {
                let Some(node) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if node.is_volatile_access() {
                    continue;
                }
                let cid_opt = match node.op {
                    Op::Load(_) | Op::Store(_) => self.graph.field_decl_class.get(&nid).copied(),
                    Op::Unbox { op, class_id } if op.is_load() && !op.is_ffm_element_read() => {
                        Some(class_id)
                    }
                    _ => None,
                };
                let Some(cid) = cid_opt else {
                    continue;
                };
                let Some(ptr) = cratonvm_types::class_compact_only_guard(cid) else {
                    continue;
                };
                let entry = by_cid.entry(cid).or_insert_with(|| (ptr as usize, Vec::new()));
                if !entry.1.contains(&bi) {
                    entry.1.push(bi);
                }
            }
        }
        if by_cid.is_empty() {
            return;
        }
        for (cid, (addr, blks)) in by_cid {
            candidates.push((cid, addr, blks));
        }

        // Try entry block 0 first when epoch is already proven at entry.
        if !self.call_throw_entry_blocks.contains(&0) && self.epoch_proof_holds(0) {
            if let Some(entry_bci) = self.opcost_find_entry_guard_bci() {
                let entry_ready = {
                    let saved_frame = self.cur_node_frame.take();
                    let ok = self.flat_site_frame_located(entry_bci);
                    self.cur_node_frame = saved_frame;
                    ok
                };
                if entry_ready {
                    let cand_blocks: std::collections::HashSet<usize> = candidates
                        .iter()
                        .flat_map(|(_, _, blks)| blks.iter().copied())
                        .collect();
                    let mut guards = OpcostCompileGuards::default();
                    guards.compact_latch_safe_blocks = (0..nb)
                        .map(|bi| {
                            !self.call_throw_entry_blocks.contains(&bi)
                                && if cand_blocks.contains(&bi) {
                                    self.epoch_proof_reaches(0, bi)
                                } else {
                                    self.epoch_proof_reaches_query(0, bi)
                                }
                        })
                        .collect();
                    for (cid, addr, _) in candidates {
                        self.emit_compact_latch_cmp(addr);
                        self.emit_deopt_unless(0x84, entry_bci, DeoptReason::SpeculationFailed);
                        guards.compact_latch_classes.insert(cid);
                    }
                    *self.opcost_guards.borrow_mut() = guards;
                    return;
                }
            }
        }

        // Otherwise hoist into dominating loop preheaders.
        let mut guards = OpcostCompileGuards {
            compact_latch_safe_blocks: vec![false; nb],
            ..OpcostCompileGuards::default()
        };
        for pre_b in 0..nb {
            if cycles.get(pre_b).copied().unwrap_or(false)
                || self.call_throw_entry_blocks.contains(&pre_b)
                || !self.schedule.dom.is_reachable(pre_b)
                || !self.epoch_proof_holds(pre_b)
            {
                continue;
            }
            let matching: Vec<(u32, usize)> = candidates
                .iter()
                .filter(|(cid, _, blks)| {
                    !guards.compact_latch_classes.contains(cid)
                        && blks.iter().all(|&cb| self.schedule.dom.dominates(pre_b, cb))
                })
                .map(|&(cid, addr, _)| (cid, addr))
                .collect();
            if matching.is_empty() {
                continue;
            }
            let Some(pre_bci) = self.opcost_find_preheader_guard_bci(pre_b, &cycles) else {
                continue;
            };
            let pre_ready = {
                let saved_blk = self.cur_lower_block;
                let saved_frame = self.cur_node_frame.take();
                self.cur_lower_block = pre_b;
                let ok = self.flat_site_frame_located(pre_bci);
                self.cur_node_frame = saved_frame;
                self.cur_lower_block = saved_blk;
                ok
            };
            if !pre_ready {
                continue;
            }
            let mut addrs = Vec::with_capacity(matching.len());
            for (cid, addr) in matching {
                guards.compact_latch_classes.insert(cid);
                addrs.push(addr);
            }
            let cand_blocks: std::collections::HashSet<usize> = candidates
                .iter()
                .flat_map(|(_, _, blks)| blks.iter().copied())
                .collect();
            for bi in 0..nb {
                if !self.call_throw_entry_blocks.contains(&bi)
                    && self.schedule.dom.is_reachable(bi)
                    && self.schedule.dom.dominates(pre_b, bi)
                    && if cand_blocks.contains(&bi) {
                        self.epoch_proof_reaches(pre_b, bi)
                    } else {
                        self.epoch_proof_reaches_query(pre_b, bi)
                    }
                {
                    guards.compact_latch_safe_blocks[bi] = true;
                }
            }
            guards.preheader_compact_latches.insert(pre_b, (pre_bci, addrs));
        }
        if !guards.compact_latch_classes.is_empty() {
            *self.opcost_guards.borrow_mut() = guards;
        }
    }

    /// Compute the maximal safe block set reachable from `root` within a loop
    /// preheader without crossing unsafe blocks (`!block_safe[b]`) or exiting
    /// non-cycle blocks, closed under reachable predecessors so no unsafe path
    /// can re-enter `safe` without passing `root`.
    pub(in crate::ir_lower) fn opcost_loop_scoped_zgc_safe_blocks(
        &self,
        root: usize,
        cycles: &[bool],
        block_safe: &[bool],
    ) -> Vec<usize> {
        let nb = self.schedule.blocks.len();
        if root >= nb || !block_safe[root] {
            return Vec::new();
        }
        let mut in_safe = vec![false; nb];
        let mut stack = vec![root];
        while let Some(b) = stack.pop() {
            if b >= nb || in_safe[b] || !block_safe[b] {
                continue;
            }
            if b != root && !cycles.get(b).copied().unwrap_or(false) {
                continue;
            }
            in_safe[b] = true;
            for &s in &self.schedule.blocks[b].successors {
                if s < nb && !in_safe[s] {
                    if block_safe[s] && cycles.get(s).copied().unwrap_or(false) {
                        stack.push(s);
                    }
                }
            }
        }
        // Prune any block (other than `root`) that has a reachable predecessor outside `in_safe`.
        loop {
            let mut changed = false;
            for b in 0..nb {
                if !in_safe[b] || b == root {
                    continue;
                }
                let pred_ok = self.schedule.blocks[b].predecessors.iter().all(|&p| {
                    p >= nb || !self.schedule.dom.is_reachable(p) || in_safe[p]
                });
                if !pred_ok {
                    in_safe[b] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        (0..nb).filter(|&b| in_safe[b]).collect()
    }

    /// True if `id` was given a cold-only lazy home by [`Self::opcost_prepare_fast_plans`].
    pub(in crate::ir_lower) fn opcost_is_cold_lazy_home(&self, id: NodeId) -> bool {
        self.opcost_guards.borrow().cold_lazy_homes.contains(&id)
    }

    /// Collect `(guard_bcis, entry_or_preheader_bcis)` that may consult a
    /// safepoint snapshot by `bci` even when `sp_users[si]` is empty.
    pub(in crate::ir_lower) fn opcost_guard_bcis(&self) -> (HashSet<usize>, HashSet<usize>) {
        let mut guard_bcis: HashSet<usize> = HashSet::new();
        guard_bcis.insert(0);
        for &bci in self
            .preheader_epoch_guards
            .values()
            .chain(self.preheader_tail_epoch_guards.values())
            .chain(self.preheader_zgc_unarmed_guards.values())
        {
            guard_bcis.insert(bci);
        }
        for &(pre_bci, _) in self.opcost_guards.borrow().preheader_compact_latches.values() {
            guard_bcis.insert(pre_bci);
        }
        let mut entry_preheader_bcis: HashSet<usize> = HashSet::new();
        let cycles = self.field_proof_cycle_blocks();
        let polls_active = crate::x64::jit_safepoint_polls_enabled()
            && self.safepoint_flag_addr != 0
            && self.safepoint_slow_path != 0;
        let insert_non_spliced = |set: &mut HashSet<usize>, bci: usize| {
            if !self.pc_is_in_a_spliced_body(bci) && !self.keep_set_chain_only_pcs.contains(&bci) {
                set.insert(bci);
                set.insert(self.resume_bci(bci));
            }
        };
        for (b, blk) in self.schedule.blocks.iter().enumerate() {
            if !self.schedule.dom.is_reachable(b) {
                continue;
            }
            let is_preheader = blk.successors.iter().any(|&s| {
                self.schedule
                    .blocks
                    .get(s)
                    .is_some_and(|sb| sb.predecessors.len() >= 2)
            });
            if b == 0 || is_preheader {
                if let Some(bci) = self
                    .graph
                    .nodes
                    .get(blk.ctrl as usize)
                    .and_then(|cn| cn.bytecode_pc)
                {
                    insert_non_spliced(&mut guard_bcis, bci);
                    if self.splice_state_first_by_pc.contains_key(&bci) {
                        guard_bcis.insert(bci);
                    }
                }
            }
            if b == 0 {
                for &nid in blk.nodes.iter().chain(blk.terminator.iter()) {
                    let Some(n) = self.graph.nodes.get(nid as usize) else {
                        continue;
                    };
                    if n.op != Op::Dead
                        && !matches!(
                            n.op,
                            Op::Const(_)
                                | Op::ConstF(_)
                                | Op::Param(_)
                                | Op::Proj(_)
                                | Op::Start
                                | Op::IndyRootRef { .. }
                        )
                    {
                        break;
                    }
                    if let Some(bci) = n.bytecode_pc {
                        insert_non_spliced(&mut entry_preheader_bcis, bci);
                        if self.splice_state_first_by_pc.contains_key(&bci) {
                            entry_preheader_bcis.insert(bci);
                        }
                    }
                }
            } else if is_preheader && !cycles.get(b).copied().unwrap_or(false) {
                for &nid in blk.nodes.iter().chain(blk.terminator.iter()) {
                    if let Some(bci) = self.graph.nodes.get(nid as usize).and_then(|n| n.bytecode_pc)
                    {
                        insert_non_spliced(&mut entry_preheader_bcis, bci);
                        if self.splice_state_first_by_pc.contains_key(&bci) {
                            entry_preheader_bcis.insert(bci);
                        }
                    }
                }
            }
            if polls_active
                && blk.successors.iter().any(|&s| s <= b)
                && !crate::ir_optimize::latch_enters_only_strip_inner(self.graph, self.schedule, b)
            {
                if let Some(t) = blk.terminator {
                    if let Some(bci) = self.graph.nodes.get(t as usize).and_then(|tn| tn.bytecode_pc)
                    {
                        guard_bcis.insert(bci);
                        guard_bcis.insert(self.resume_bci(bci));
                    }
                }
            }
        }
        (guard_bcis, entry_preheader_bcis)
    }

    pub(in crate::ir_lower) fn opcost_empty_sp_consulted(
        &self,
        si: usize,
        bci: usize,
        guard_bcis: &HashSet<usize>,
        entry_preheader_bcis: &HashSet<usize>,
    ) -> bool {
        if self
            .graph
            .safepoints
            .get(si)
            .is_some_and(|sp| sp.is_splice_state())
        {
            return guard_bcis.contains(&bci)
                || guard_bcis.contains(&self.resume_bci(bci))
                || (self.splice_state_first_by_pc.get(&bci) == Some(&si)
                    && (entry_preheader_bcis.contains(&bci)
                        || entry_preheader_bcis.contains(&self.resume_bci(bci))));
        }
        guard_bcis.contains(&bci)
            || (self.safepoint_first_by_bci.get(&bci) == Some(&si)
                && entry_preheader_bcis.contains(&bci))
    }

    /// Prepare `OpCostRows` fast lowering plans after entry/preheader guards
    /// (`opcost_hoist_compact_latches` and `emit_entry_zgc_unarmed_guard_if_needed`)
    /// have settled, before any block is emitted.
    pub(in crate::ir_lower) fn opcost_prepare_fast_plans(&mut self) {
        if self.mir_mode != MirMode::Off {
            return;
        }
        self.opcost_plan_fused_i2l_and_drop_loads();
        self.opcost_plan_header_dead_add_remats();
        self.opcost_plan_cold_lazy_homes();
    }

    /// Fuse `[Op::Load(Int/Short/Byte/Char), Op::I2L, Op::Add(Long)]` when
    /// neither `Load` nor `I2L` is named by any reachable deopt, dropping the
    /// `Load` home write and carrying the sign-extended word directly in `RAX`
    /// into `try_emit_fused_add_i2l`.
    pub(in crate::ir_lower) fn opcost_plan_fused_i2l_and_drop_loads(&mut self) {
        if self.poison_int_high_on || !self.elide_unnamed_homes_on {
            return;
        }
        let n = self.graph.nodes.len();
        if self.fused_i2l.len() < n {
            self.fused_i2l.resize(n, false);
        }
        if self.home_dropped.len() < n {
            self.home_dropped.resize(n, false);
        }
        if self.carry_of.len() < n {
            self.carry_of.resize(n, None);
        }
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let (guard_bcis, entry_preheader_bcis) = self.opcost_guard_bcis();
        let is_deopt_live = |id: NodeId| -> bool {
            if self.deopt_named_reachable.get(id as usize).copied() == Some(false) {
                return false;
            }
            self.graph.safepoints.iter().enumerate().any(|(si, sp)| {
                let names = sp
                    .locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .copied()
                    .chain(sp.sb_virtual_nodes())
                    .any(|v| v == id);
                if !names {
                    return false;
                }
                sp.sb_virtual_nodes().any(|v| v == id)
                    || poll_header_bcis.contains(&sp.bci)
                    || !sp_users[si].is_empty()
                    || self.opcost_empty_sp_consulted(
                        si,
                        sp.bci,
                        &guard_bcis,
                        &entry_preheader_bcis,
                    )
            })
        };
        let mut use_count = vec![0u32; n];
        for node in &self.graph.nodes {
            if node.op == Op::Dead || (node.op == Op::Phi && node.ty == IrType::Memory) {
                continue;
            }
            for (slot, &inp) in node.inputs.iter().enumerate() {
                if crate::ir::is_memory_token_slot(node, slot) {
                    continue;
                }
                if let Some(c) = use_count.get_mut(inp as usize) {
                    *c = c.saturating_add(1);
                }
            }
        }
        let mut carry_targets = vec![0u32; n];
        for (pid, c) in self.carry_of.iter().enumerate() {
            if let Some((_, cons)) = c {
                if let Some(cnt) = carry_targets.get_mut(*cons as usize) {
                    *cnt = cnt.saturating_add(1);
                }
            }
            let _ = pid;
        }
        for tc in self.tail_carry_of.iter().flatten() {
            if let Some(cnt) = carry_targets.get_mut(*tc as usize) {
                *cnt = cnt.saturating_add(1);
            }
        }
        let mut rax_plan: Vec<(NodeId, NodeId, NodeId)> = Vec::new();
        let mut reg_plan: Vec<(NodeId, NodeId)> = Vec::new();
        for blk in &self.schedule.blocks {
            if blk.nodes.len() < 3 {
                continue;
            }
            for (load_pos, &load_id) in blk.nodes.iter().enumerate() {
                let li = load_id as usize;
                if li >= n {
                    continue;
                }
                let ln = &self.graph.nodes[li];
                let is_sign_ext_load = (matches!(
                    ln.op,
                    Op::Load(MemKind::Int | MemKind::Short | MemKind::Byte | MemKind::Char)
                ) || matches!(
                    ln.op,
                    Op::Unbox {
                        op: crate::ir::UnboxOp::IntValue | crate::ir::UnboxOp::FieldInt(_),
                        ..
                    }
                )) && ln.ty == IrType::Int
                    && !self.poisons_int_def(load_id);
                if !is_sign_ext_load
                    || use_count[li] != 1
                    || self.block_lazy_writers.iter().any(|&(wid, _)| wid == load_id)
                {
                    continue;
                }
                let Some(i2l_pos) = ((load_pos + 1)..blk.nodes.len()).find(|&p| {
                    let nid = blk.nodes[p];
                    self.graph.nodes.get(nid as usize).is_some_and(|in_| {
                        in_.op == Op::I2L && in_.ty == IrType::Long && in_.inputs.as_slice() == [load_id]
                    })
                }) else {
                    continue;
                };
                let i2l_id = blk.nodes[i2l_pos];
                let ii = i2l_id as usize;
                if ii >= n || use_count[ii] != 1 {
                    continue;
                }
                let Some(add_pos) = ((i2l_pos + 1)..blk.nodes.len()).find(|&p| {
                    let nid = blk.nodes[p];
                    self.graph.nodes.get(nid as usize).is_some_and(|an| {
                        an.op == Op::Add
                            && an.ty == IrType::Long
                            && an.inputs.len() == 2
                            && (an.inputs[0] == i2l_id || an.inputs[1] == i2l_id)
                    })
                }) else {
                    continue;
                };
                let add_id = blk.nodes[add_pos];
                let ai = add_id as usize;
                let an = &self.graph.nodes[ai];
                let acc = if an.inputs[0] == i2l_id {
                    an.inputs[1]
                } else {
                    an.inputs[0]
                };
                if acc == load_id || acc == i2l_id || acc == NO_NODE {
                    continue;
                }
                if is_deopt_live(load_id) || is_deopt_live(i2l_id) {
                    continue;
                }
                let flag = |v: &[bool], idx: usize| v.get(idx).copied().unwrap_or(false);
                let effective_gpr = |nid: NodeId| -> Option<u8> {
                    self.assigned_gpr(nid).or_else(|| {
                        if !self.ls_managed.get(nid as usize).copied().unwrap_or(false) {
                            return None;
                        }
                        let regs = self.ls_split_registers(nid, true);
                        (regs.len() == 1).then_some(regs[0])
                    })
                };
                let acc_gpr = effective_gpr(acc);
                if acc_gpr.is_some_and(|r| r == RAX || r == RCX) {
                    continue;
                }
                let acc_ok = match acc_gpr {
                    Some(acc_r) => {
                        !flag(&self.ls_managed, acc as usize) || {
                            let acc_ls = self.slot_plan.pos_of.get(acc as usize).copied().flatten();
                            let add_ls = self.slot_plan.pos_of.get(ai).copied().flatten();
                            let has_origin =
                                self.ls_origin.0.get(acc as usize).copied().flatten() == Some(acc_r);
                            let birth_at_acc = acc_ls.is_some_and(|slo| {
                                self.ls_at.get(slo).is_some_and(|ts| {
                                    ts.iter().any(|t| {
                                        t.node() == acc && t.destination() == Some((acc_r, true))
                                    })
                                })
                            });
                            (has_origin || birth_at_acc)
                                && matches!((acc_ls, add_ls), (Some(slo), Some(shi)) if slo < shi && {
                                    ((slo + 1)..=shi).all(|lp| {
                                        self.ls_at.get(lp).is_none_or(|ts| {
                                            !ts.iter().any(|t| {
                                                (t.node() == acc
                                                    && matches!(
                                                        t,
                                                        crate::ir_lower::LsTransition::Drop {
                                                            gp: true,
                                                            ..
                                                        }
                                                    ))
                                                    || (t.node() != acc
                                                        && t.destination() == Some((acc_r, true)))
                                            })
                                        })
                                    })
                                })
                        }
                    }
                    None => {
                        !flag(&self.ls_managed, acc as usize)
                            && !flag(&self.home_dropped, acc as usize)
                            && !flag(&self.lazy_ref_home, acc as usize)
                            && !flag(&self.test_and_remat, acc as usize)
                            && !self.is_cold_spill_only(acc)
                            && self.planned_slot_off(acc).is_ok()
                    }
                };
                if flag(&self.home_dropped, li)
                    || (flag(&self.home_dropped, ii) && !flag(&self.fused_i2l, ii))
                    || flag(&self.elide_excluded, li)
                    || flag(&self.elide_excluded, ii)
                    || flag(&self.ls_managed, li)
                    || flag(&self.ls_managed, ii)
                    || flag(&self.test_and_remat, li)
                    || flag(&self.test_and_remat, ii)
                    || flag(&self.test_and_remat, ai)
                    || self.assigned_gpr(i2l_id).is_some()
                    || !acc_ok
                    || effective_gpr(add_id).is_some_and(|r| r == RAX || r == RCX)
                {
                    continue;
                }
                let load_carry = self.carry_of.get(li).copied().flatten();
                let load_tail = self.tail_carry_of.get(li).copied().flatten();
                let i2l_carry = self.carry_of.get(ii).copied().flatten();
                let i2l_tail = self.tail_carry_of.get(ii).copied().flatten();
                if let Some(lreg) = self.assigned_gpr(load_id) {
                    if lreg == RAX
                        || lreg == RCX
                        || carry_targets[li] > 0
                        || self.carry_names(load_id)
                        || load_carry.is_some()
                        || load_tail.is_some()
                        || i2l_carry.is_some()
                        || i2l_tail.is_some()
                    {
                        continue;
                    }
                    let caller_saved = !IR_LOWER_LS_GPRS.contains(&lreg);
                    let reg_intact = blk.nodes[(load_pos + 1)..add_pos]
                        .iter()
                        .all(|&mid| {
                            if mid == i2l_id {
                                return true;
                            }
                            if self.assigned_gpr(mid) == Some(lreg) {
                                return false;
                            }
                            if !caller_saved {
                                return true;
                            }
                            self.graph.nodes.get(mid as usize).is_some_and(|mn| {
                                ir_op_caller_saved_transparent(mn) && self.ref_node_never_runs_gc(mid)
                            })
                        });
                    if reg_intact {
                        reg_plan.push((load_id, i2l_id));
                    }
                    continue;
                }
                let rax_intact = blk.nodes[(load_pos + 1)..add_pos]
                    .iter()
                    .all(|&mid| {
                        mid == i2l_id
                            || flag(&self.fused_i2l, mid as usize)
                            || flag(&self.fused_i2l_dropped_ands, mid as usize)
                            || flag(&self.test_and_remat, mid as usize)
                            || flag(&self.fused_test_and, mid as usize)
                            || self
                                .fused_index_and
                                .get(mid as usize)
                                .copied()
                                .flatten()
                                .is_some()
                            || self.graph.nodes.get(mid as usize).is_some_and(|mn| {
                                match mn.op {
                                    Op::Const(_) | Op::ConstF(_) => self.is_dropped_const(mid),
                                    Op::KeepAlive | Op::OsrMemory => true,
                                    _ => false,
                                }
                            })
                    });
                if !rax_intact {
                    continue;
                }
                let expected_ii_targets =
                    u32::from(load_carry.is_some_and(|(_, c)| c == i2l_id))
                        + u32::from(load_tail == Some(i2l_id));
                let expected_ai_targets =
                    u32::from(load_carry.is_some_and(|(_, c)| c == add_id))
                        + u32::from(load_tail == Some(add_id))
                        + u32::from(i2l_carry.is_some())
                        + u32::from(i2l_tail.is_some());
                if !load_carry.is_none_or(|(_, c)| c == i2l_id || c == add_id)
                    || !load_tail.is_none_or(|c| c == i2l_id || c == add_id)
                    || !i2l_carry.is_none_or(|(_, c)| c == add_id)
                    || !i2l_tail.is_none_or(|c| c == add_id)
                    || self.tail_carry_of.get(ai).copied().flatten().is_some()
                    || self.carry_of.get(ai).copied().flatten().is_some()
                    || carry_targets[li] > 0
                    || carry_targets[ii] != expected_ii_targets
                    || carry_targets[ai] != expected_ai_targets
                    || self.carry_names(acc)
                    || self.carry_of.get(acc as usize).copied().flatten().is_some()
                    || self.tail_carry_of.get(acc as usize).copied().flatten().is_some()
                {
                    continue;
                }
                rax_plan.push((load_id, i2l_id, add_id));
            }
        }
        for (load_id, i2l_id, add_id) in rax_plan {
            self.fused_i2l[i2l_id as usize] = true;
            self.home_dropped[load_id as usize] = true;
            if let Some(cell) = self.tail_carry_of.get_mut(load_id as usize) {
                *cell = None;
            }
            if let Some(cell) = self.carry_of.get_mut(i2l_id as usize) {
                *cell = None;
            }
            if let Some(cell) = self.tail_carry_of.get_mut(i2l_id as usize) {
                *cell = None;
            }
            self.carry_of[load_id as usize] = Some((RAX, add_id));
        }
        for (load_id, i2l_id) in reg_plan {
            self.fused_i2l[i2l_id as usize] = true;
            self.home_dropped[load_id as usize] = true;
            self.home_dropped[i2l_id as usize] = true;
        }
    }

    /// Extend dead `Add(x, imm)` home-store rematerialization across
    /// dominated blocks (e.g. unrolled `iv + 1..k` in a loop header whose only
    /// safepoints live at dominated `Op::Load` / `Op::Guard` traps in the body).
    fn opcost_plan_header_dead_add_remats(&mut self) {
        if !self.phi_copy_regs_on || !self.elide_unnamed_homes_on {
            return;
        }
        let n = self.graph.nodes.len();
        if self.test_and_remat.len() < n {
            self.test_and_remat.resize(n, false);
        }
        if self.test_guard_cond.len() < n {
            self.test_guard_cond.resize(n, None);
        }
        let mut use_count = vec![0u32; n];
        for (uid, node) in self.graph.nodes.iter().enumerate() {
            if node.op == Op::Dead
                || matches!(node.op, Op::KeepAlive)
                || self
                    .fused_index_and
                    .get(uid)
                    .copied()
                    .flatten()
                    .is_some_and(|(fx, _)| {
                        self.fused_index_add
                            .get(fx as usize)
                            .copied()
                            .flatten()
                            .is_some()
                    })
            {
                continue;
            }
            for (slot, &inp) in node.inputs.iter().enumerate() {
                if crate::ir::is_memory_token_slot(node, slot) {
                    continue;
                }
                if let Some(c) = use_count.get_mut(inp as usize) {
                    *c = c.saturating_add(1);
                }
            }
        }
        let mut guard_bcis: HashSet<usize> = HashSet::new();
        for &bci in self
            .preheader_epoch_guards
            .values()
            .chain(self.preheader_zgc_unarmed_guards.values())
        {
            guard_bcis.insert(bci);
        }
        for blk in &self.schedule.blocks {
            if blk.successors.iter().any(|&s| {
                self.schedule
                    .blocks
                    .get(s)
                    .is_some_and(|sb| sb.predecessors.len() >= 2)
            }) {
                if let Some(bci) = self
                    .graph
                    .nodes
                    .get(blk.ctrl as usize)
                    .and_then(|cn| cn.bytecode_pc)
                {
                    guard_bcis.insert(bci);
                    guard_bcis.insert(self.resume_bci(bci));
                }
            }
            if let Some(t) = blk.terminator {
                if let Some(bci) = self.graph.nodes.get(t as usize).and_then(|tn| tn.bytecode_pc) {
                    if blk.successors.iter().any(|&s| s <= self.schedule.node_to_block[t as usize]) {
                        guard_bcis.insert(bci);
                        guard_bcis.insert(self.resume_bci(bci));
                    }
                }
            }
        }

        let mut plan: Vec<(NodeId, i32, bool, Vec<NodeId>)> = Vec::new();
        for (hdr_b, blk) in self.schedule.blocks.iter().enumerate() {
            if !self.schedule.dom.is_reachable(hdr_b) {
                continue;
            }
            for (apos, &a) in blk.nodes.iter().enumerate() {
                let ai = a as usize;
                let Some(an) = self.graph.nodes.get(ai) else {
                    continue;
                };
                if an.op != Op::Add || !matches!(an.ty, IrType::Int | IrType::Long) || an.inputs.len() != 2 {
                    continue;
                }
                let wide = an.ty == IrType::Long;
                let caller_saved_gp = self
                    .assigned_gpr(a)
                    .is_some_and(|r| IR_LS_CALLER_SAVED_GPRS.contains(&r) && !self.ls_managed.get(ai).copied().unwrap_or(false));
                if use_count[ai] != 0
                    || !self.deopt_named.get(ai).copied().unwrap_or(false)
                    || self.test_and_remat[ai]
                    || (self.assigned_gpr(a).is_some() && !caller_saved_gp)
                    || self.home_dropped.get(ai).copied().unwrap_or(true)
                    || self.elide_excluded.get(ai).copied().unwrap_or(true)
                    || self.carry_names(a)
                    || self.carry_of.get(ai).copied().flatten().is_some()
                    || self.tail_carry_of.get(ai).copied().flatten().is_some()
                {
                    continue;
                }
                let (x, imm) = match (self.alu_imm32(an.inputs[1]), self.alu_imm32(an.inputs[0])) {
                    (Some(v), None) if v != 0 => (an.inputs[0], v),
                    (None, Some(v)) if v != 0 => (an.inputs[1], v),
                    _ => continue,
                };
                let xi = x as usize;
                if x == NO_NODE
                    || xi >= n
                    || self.home_dropped.get(xi).copied().unwrap_or(true)
                    || self.is_dropped_const(x)
                    || self.slot_plan.node_color.get(xi).copied().flatten().is_none()
                    || self.carry_names(x)
                    || self.carry_of.get(xi).copied().flatten().is_some()
                    || self.tail_carry_of.get(xi).copied().flatten().is_some()
                {
                    continue;
                }
                let mut sp_entries: Vec<(usize, usize)> = Vec::new();
                let mut sb_bad = false;
                for (si, sp) in self.graph.safepoints.iter().enumerate() {
                    let names_a = sp.locals.contains(&a)
                        || sp.stack.contains(&a)
                        || sp.monitors.contains(&a)
                        || sp.sb_virtual_nodes().any(|v| v == a);
                    if !names_a {
                        continue;
                    }
                    if sp.sb_virtual_nodes().any(|v| v == a) || guard_bcis.contains(&sp.bci) {
                        sb_bad = true;
                        break;
                    }
                    sp_entries.push((si, sp.bci));
                }
                if sb_bad || sp_entries.is_empty() {
                    continue;
                }
                let mut d_nodes: Vec<NodeId> = Vec::new();
                let mut all_ok = true;
                for (si, bci) in sp_entries {
                    let mut matched_here = false;
                    let first_si = self.safepoint_first_by_bci.get(&bci).copied();
                    for (mid, mn) in self.graph.nodes.iter().enumerate() {
                        if mn.op == Op::Dead || self.node_cannot_deopt_here(mn) {
                            continue;
                        }
                        let Some(mpc) = mn.bytecode_pc else {
                            continue;
                        };
                        let matches_sp = match mn.frame_snapshot {
                            Some(fs) => fs as usize == si,
                            None => {
                                first_si == Some(si)
                                    && (mpc == bci || self.resume_bci(mpc) == bci)
                            }
                        };
                        if !matches_sp {
                            continue;
                        }
                        if (!matches!(mn.op, Op::Load(_) | Op::Guard { .. } | Op::Store(_))
                            || mn.is_volatile_access())
                            || self.bci_is_protected(mpc)
                            || self.bci_is_protected(self.resume_bci(mpc))
                            || self.implicit_throw_plans.contains_key(&(mid as NodeId))
                        {
                            all_ok = false;
                            break;
                        }
                        let Some(&bm) = self.schedule.node_to_block.get(mid) else {
                            all_ok = false;
                            break;
                        };
                        if !self.schedule.dom.is_reachable(bm)
                            || !self.schedule.dom.dominates(hdr_b, bm)
                        {
                            all_ok = false;
                            break;
                        }
                        if bm == hdr_b {
                            let mpos = self.schedule.blocks[bm]
                                .nodes
                                .iter()
                                .position(|&id| id == mid as NodeId);
                            if mpos.is_none_or(|p| p <= apos) {
                                all_ok = false;
                                break;
                            }
                        }
                        matched_here = true;
                        let did = mid as NodeId;
                        if !d_nodes.contains(&did) {
                            d_nodes.push(did);
                        }
                    }
                    if !all_ok || !matched_here {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok && !d_nodes.is_empty() {
                    plan.push((a, imm, wide, d_nodes));
                }
            }
        }
        for (a, imm, wide, d_nodes) in plan {
            for d in d_nodes {
                self.record_dead_add_pad_remat(a, d, imm, wide, true);
            }
        }
    }

    fn opcost_load_has_compact_row(&self, mid: NodeId, mn: &Node, pc: usize) -> bool {
        let is_ref = mn.ty == IrType::Ref;
        self.compact_fields.contains_key(&(pc, is_ref))
            || self.graph.field_row_pcs.get(&mid).is_some_and(|&src| {
                !self.graph.synthetic_field_access_pcs.contains(&src)
                    && self.compact_fields.contains_key(&(src, is_ref))
            })
    }

    /// Drop in-loop hot home writes for block-local callee-saved `Long`/`Ref`/`Int`
    /// values (`s_1..3`, `p_1..3` in `getfield`) whose only safepoints in their
    /// live range are pad-free `Op::Load` / `Op::Unbox` / `Op::Guard` traps (`lazy_spills`).
    pub(in crate::ir_lower) fn opcost_plan_cold_lazy_homes(&mut self) {
        if !self.elide_unnamed_homes_on
            || !self.phi_copy_regs_on
            || !self.publish_at_def_on
            || !self.proven_scope_on
            || self.leaf_entry.plan.leaf_frame
            || !self.graph.catch_arm_sites.is_empty()
            || !ir_getfield_cold_tail_enabled()
        {
            return;
        }
        let n = self.graph.nodes.len();
        let narrow = cratonvm_types::narrow_oops_enabled();
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let (guard_bcis, entry_preheader_bcis) = self.opcost_guard_bcis();
        let mut chosen: Vec<(
            NodeId,
            Vec<NodeId>,
            Option<(usize, u8)>,
            Option<(usize, NodeId, u8)>,
        )> = Vec::new();
        for b in 0..self.schedule.blocks.len() {
            if !self.schedule.dom.is_reachable(b)
                || !self.epoch_proof_holds(b)
                || self.call_throw_entry_blocks.contains(&b)
            {
                continue;
            }
            let blk_nodes = self.schedule.blocks[b].nodes.clone();
            let zgc_plain_deopt_or_tail = !narrow
                && crate::x64::zgc_colored_inline_load_barrier_base().is_none()
                && !crate::x64::zgc_inline_field_loads_gated();
            let zgc_unarmed = self.zgc_fused_gate.is_none()
                || self.zgc_unarmed_safe_blocks.get(b).copied().unwrap_or(false);
            let zgc_ok = zgc_unarmed || zgc_plain_deopt_or_tail;

            // Precompute per-block compact/non-null proofs for Op::Load nodes so
            // proven_receiver_mode sees this block as field_proof_block() and
            // chained loads on the same receiver (e.g. HashMap$Node) inherit
            // earlier Establish traps in the same block.
            let mut load_proofs: HashMap<NodeId, (bool, bool, bool)> = HashMap::new();
            let mut established_compact: HashSet<NodeId> = HashSet::new();
            let saved_cur_def = self.cur_def;
            let saved_node_frame = self.cur_node_frame;
            for &nid in &blk_nodes {
                let Some(ln) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if let Op::Guard { .. } = ln.op {
                    if self.proven_fields_on
                        && !self.implicit_throw_plans.contains_key(&nid)
                        && self
                            .test_guard_cond
                            .get(nid as usize)
                            .copied()
                            .flatten()
                            .is_none()
                    {
                        if let Some(&cond_id) = ln.inputs.get(1) {
                            if let Some(cn) = self.graph.nodes.get(cond_id as usize) {
                                let exact_base = match cn.op {
                                    Op::ExactClassIs { class_id }
                                        if class_id != 0 && class_id < 0x8000_0000 =>
                                    {
                                        cn.inputs.first().copied()
                                    }
                                    _ => {
                                        self.exact_class_from_guard_cond(cn).and_then(|(recv, cid)| {
                                            (cid != 0 && cid < 0x8000_0000).then_some(recv)
                                        })
                                    }
                                };
                                if let Some(base) = exact_base {
                                    if base != NO_NODE
                                        && self
                                            .graph
                                            .nodes
                                            .get(base as usize)
                                            .is_some_and(|bn| bn.ty == IrType::Ref)
                                    {
                                        established_compact.insert(self.field_proof_canon(base));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
                let Op::Load(_) = ln.op else {
                    continue;
                };
                if ln.is_volatile_access()
                    || !matches!(ln.ty, IrType::Int | IrType::Long | IrType::Ref)
                {
                    continue;
                }
                let Some(pc) = ln.bytecode_pc else {
                    continue;
                };
                let base = ln.inputs.get(2).copied().unwrap_or(NO_NODE);
                let referent_gate = ln.ty == IrType::Ref
                    && (self.graph.referent_load_pcs.contains(&pc)
                        || self.graph.no_keepalive_referent_loads.contains(&nid));
                let has_compact_row = self.opcost_load_has_compact_row(nid, ln, pc);
                self.cur_def = Some(nid);
                self.cur_node_frame = ln.frame_snapshot;
                let pr_no_deopt = self.proven_receiver_mode(base, pc, false);
                let pr_deopt = self.proven_receiver_mode(base, pc, true);
                let non_null = self.node_id_cannot_deopt_here(nid, ln)
                    || pr_no_deopt == Some(ProvenReceiverMode::Proven)
                    || self.receiver_already_non_null(base)
                    || self.value_known_non_null_at(base, b)
                    || self.node_never_null(base)
                    || self.check_elision.null_elided(nid);
                self.cur_def = saved_cur_def;
                self.cur_node_frame = saved_node_frame;
                let base_canon = self.field_proof_canon(base);
                let prior_est = self.proven_fields_on && established_compact.contains(&base_canon);
                let is_proven = self.opcost_compact_latch_proven_here(Some(b), Some(nid))
                    || pr_no_deopt == Some(ProvenReceiverMode::Proven)
                    || prior_est;
                let is_establish = self.proven_fields_on
                    && crate::x64::trusted_oop_receiver_getfield_enabled()
                    && !referent_gate
                    && has_compact_row
                    && self
                        .graph
                        .nodes
                        .get(base as usize)
                        .is_some_and(|bn| bn.ty == IrType::Ref)
                    && pr_deopt == Some(ProvenReceiverMode::Establish);
                load_proofs.insert(nid, (is_proven, is_establish, non_null || prior_est));
                if !referent_gate
                    && has_compact_row
                    && !self.implicit_throw_plans.contains_key(&nid)
                    && self.proven_fields_on
                    && crate::x64::trusted_oop_receiver_getfield_enabled()
                    && self
                        .graph
                        .nodes
                        .get(base as usize)
                        .is_some_and(|bn| bn.ty == IrType::Ref)
                    && matches!(
                        pr_deopt,
                        Some(ProvenReceiverMode::Proven | ProvenReceiverMode::Establish)
                    )
                {
                    established_compact.insert(base_canon);
                }
            }
            self.cur_def = saved_cur_def;
            self.cur_node_frame = saved_node_frame;

            for (pos, &id) in blk_nodes.iter().enumerate() {
                let i = id as usize;
                if i >= n {
                    continue;
                }
                let node = &self.graph.nodes[i];
                let ok_ty_op = match node.ty {
                    IrType::Long => matches!(
                        node.op,
                        Op::Add | Op::Sub | Op::Mul | Op::And | Op::Or | Op::Xor
                    ),
                    IrType::Int => matches!(
                        node.op,
                        Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()
                    ),
                    IrType::Ref => {
                        self.ref_residency_on
                            && !narrow
                            && (matches!(node.op, Op::Load(_))
                                || (node.op == Op::ArrayLoad(MemKind::Ref)
                                    && !crate::x64::zgc_ref_element_load_calls_helper()
                                    && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                                    && !self.implicit_throw_plans.contains_key(&id)))
                    }
                    _ => false,
                };
                if !ok_ty_op {
                    continue;
                }
                let flag = |v: &[bool], idx: usize| v.get(idx).copied().unwrap_or(false);
                let is_ls_managed = flag(&self.ls_managed, i);
                let reg = if let Some(r) = self.assigned_gpr(id) {
                    r
                } else if is_ls_managed {
                    let regs = self.ls_split_registers(id, true);
                    if regs.len() == 1 {
                        regs[0]
                    } else {
                        continue;
                    }
                } else {
                    continue;
                };
                let is_cs = IR_LS_CALLER_SAVED_GPRS.contains(&reg);
                if (!IR_LOWER_LS_GPRS.contains(&reg) && !is_cs)
                    || (is_cs && (!self.ls_caller_saved_on || !self.deopt_image_holds_gpr(reg)))
                    || reg == DEOPT_ARG0
                    || (!zgc_unarmed
                        && (!self.deopt_nameable.get(i).copied().unwrap_or(false)
                            || !self.deopt_image_holds_gpr(reg)))
                {
                    continue;
                }
                if flag(&self.home_dropped, i)
                    || flag(&self.lazy_ref_home, i)
                    || flag(&self.phi_coalesced_src, i)
                    || flag(&self.elide_excluded, i)
                    || flag(&self.test_and_remat, i)
                    || self.carry_names(id)
                    || self.carry_of.get(i).copied().flatten().is_some()
                    || self.tail_carry_of.get(i).copied().flatten().is_some()
                    || self.slot_plan.node_color.get(i).copied().flatten().is_none()
                    || self.block_lazy_writers.iter().any(|&(wid, _)| wid == id)
                {
                    continue;
                }
                // Every value use in the graph must be inside `blk_nodes[pos + 1..]`.
                // Follow fused `Op::I2L` and `Op::Cmp` / `Op::ExactClassIs` wrappers
                // to their local machine consumers.
                let mut all_uses_local = true;
                let mut last_use_pos: Option<usize> = None;
                let mut stack: Vec<(NodeId, usize)> = vec![(id, pos)];
                while let Some((val, after)) = stack.pop() {
                    let mut saw_user = false;
                    for (uid, un) in self.graph.nodes.iter().enumerate() {
                        if un.op == Op::Dead || (un.op == Op::Phi && un.ty == IrType::Memory) {
                            continue;
                        }
                        let used_as_val = un.inputs.iter().enumerate().any(|(slot, &inp)| {
                            inp == val && !crate::ir::is_memory_token_slot(un, slot)
                        });
                        if !used_as_val {
                            continue;
                        }
                        saw_user = true;
                        if self.schedule.node_to_block.get(uid).copied() != Some(b) {
                            all_uses_local = false;
                            break;
                        }
                        let Some(upos) = blk_nodes.iter().position(|&nid| nid == uid as NodeId)
                        else {
                            all_uses_local = false;
                            break;
                        };
                        if upos <= after {
                            all_uses_local = false;
                            break;
                        }
                        let is_fused_wrapper = (un.op == Op::I2L && flag(&self.fused_i2l, uid))
                            || (matches!(un.op, Op::Cmp(_) | Op::ExactClassIs { .. })
                                && flag(&self.fused_cmp, uid));
                        if is_fused_wrapper {
                            stack.push((uid as NodeId, upos));
                        } else {
                            last_use_pos = Some(last_use_pos.map_or(upos, |prev| prev.max(upos)));
                        }
                    }
                    if !all_uses_local || (val != id && !saw_user) {
                        all_uses_local = false;
                        break;
                    }
                }
                let Some(end_pos) = last_use_pos else {
                    continue;
                };
                if !all_uses_local {
                    continue;
                }
                let end_node = blk_nodes[end_pos];
                let end_op_allows_reuse = matches!(
                    self.graph.nodes[end_node as usize].op,
                    Op::Load(_) | Op::Add | Op::Sub | Op::Xor | Op::Or | Op::And
                ) || matches!(
                    self.graph.nodes[end_node as usize].op,
                    Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()
                );
                let mut birth_ls: Option<(usize, u8)> = None;
                let mut end_check_ls: Option<(usize, NodeId, u8)> = None;
                if is_ls_managed {
                    if self.ls_split_registers(id, true).as_slice() != [reg] {
                        continue;
                    }
                    let edge_touched = self
                        .ls_edge_copies
                        .iter()
                        .any(|e| e.copies.iter().any(|&(nid, _, gp)| gp && nid == id));
                    let start_ls = self.slot_plan.pos_of.get(i).copied().flatten();
                    let end_ls = self
                        .slot_plan
                        .pos_of
                        .get(end_node as usize)
                        .copied()
                        .flatten();
                    let has_origin = self.ls_origin.0.get(i).copied().flatten() == Some(reg);
                    let starts_at_def = !has_origin
                        && start_ls.is_some_and(|slo| {
                            self.ls_at.get(slo).is_some_and(|ts| {
                                ts.iter()
                                    .any(|t| t.node() == id && t.destination() == Some((reg, true)))
                            })
                        });
                    let ls_ok = !edge_touched
                        && (has_origin || starts_at_def)
                        && match (start_ls, end_ls) {
                            (Some(slo), Some(shi)) if slo < shi => {
                                self.ls_at.iter().enumerate().all(|(ls_p, ts)| {
                                    ts.iter().all(|&t| {
                                        if t.node() == id {
                                            if ls_p == slo {
                                                !has_origin && t.destination() == Some((reg, true))
                                            } else {
                                                matches!(
                                                    t,
                                                    crate::ir_lower::LsTransition::Drop {
                                                        gp: true,
                                                        ..
                                                    }
                                                ) && ls_p > shi
                                            }
                                        } else if (ls_p > slo || (ls_p == slo && starts_at_def))
                                            && ls_p <= shi
                                        {
                                            t.destination() != Some((reg, true))
                                                || (ls_p == shi
                                                    && t.node() == end_node
                                                    && end_op_allows_reuse)
                                        } else {
                                            true
                                        }
                                    })
                                })
                            }
                            _ => false,
                        };
                    if !ls_ok {
                        continue;
                    }
                    if starts_at_def {
                        birth_ls = start_ls.map(|slo| (slo, reg));
                    }
                    end_check_ls = end_ls.map(|shi| (shi, end_node, reg));
                }
                let mut clobbered = false;
                let mut hook_sites: Vec<NodeId> = Vec::new();
                let mut allowed_bcis: HashSet<usize> = HashSet::new();
                if is_cs && !is_ls_managed {
                    let ls_pos = self.ls_block_start.get(b).copied().map(|base| base + pos);
                    if ls_pos.and_then(|lp| self.ls_at.get(lp)).is_some_and(|ts| {
                        ts.iter().any(|t| t.destination() == Some((reg, true)))
                    }) {
                        continue;
                    }
                }
                for u_pos in (pos + 1)..=end_pos {
                    let mid = blk_nodes[u_pos];
                    let mn = &self.graph.nodes[mid as usize];
                    let mid_writes_reg = self.assigned_gpr(mid) == Some(reg)
                        || self.ls_origin.0.get(mid as usize).copied().flatten() == Some(reg);
                    if u_pos < end_pos && mid_writes_reg {
                        clobbered = true;
                        break;
                    }
                    if u_pos == end_pos
                        && mid_writes_reg
                        && !(matches!(mn.op, Op::Load(_) | Op::Add | Op::Sub | Op::Xor | Op::Or | Op::And)
                            || matches!(mn.op, Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()))
                    {
                        clobbered = true;
                        break;
                    }
                    if is_cs {
                        if !is_ls_managed {
                            let ls_pos =
                                self.ls_block_start.get(b).copied().map(|base| base + u_pos);
                            if ls_pos.and_then(|lp| self.ls_at.get(lp)).is_some_and(|ts| {
                                ts.iter().any(|t| t.destination() == Some((reg, true)))
                            }) {
                                clobbered = true;
                                break;
                            }
                        }
                        let cs_op_ok = matches!(mn.op, Op::Guard { .. } | Op::Load(_))
                            || matches!(mn.op, Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read())
                            || crate::ir_lower::promoted_pending_mark::ir_op_caller_saved_transparent(mn)
                            || (mn.op == Op::ArrayLoad(MemKind::Ref)
                                && !crate::x64::zgc_ref_element_load_calls_helper()
                                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                                && zgc_ok);
                        if !cs_op_ok || self.implicit_throw_plans.contains_key(&mid) {
                            clobbered = true;
                            break;
                        }
                    }
                    let array_load_ref_ok = mn.op != Op::ArrayLoad(MemKind::Ref)
                        || (!self.implicit_throw_plans.contains_key(&mid)
                            && zgc_ok
                            && !crate::x64::zgc_ref_element_load_calls_helper()
                            && !crate::x64::zgc_read_barrier_blocks_inline_fields());
                    if !(is_cs && matches!(mn.op, Op::Load(_) | Op::Unbox { .. }))
                        && array_load_ref_ok
                        && self.node_id_cannot_deopt_here(mid, mn)
                    {
                        continue;
                    }
                    if let Op::Guard { bci } = mn.op {
                        if self.deopt_image_holds_gpr(reg)
                            && !self.bci_is_protected(bci)
                            && !self.bci_is_protected(self.resume_bci(bci))
                            && !self.implicit_throw_plans.contains_key(&mid)
                        {
                            hook_sites.push(mid);
                            allowed_bcis.insert(bci);
                            allowed_bcis.insert(self.resume_bci(bci));
                            continue;
                        }
                        clobbered = true;
                        break;
                    }
                    if matches!(mn.op, Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()) {
                        let Some(pc) = mn.bytecode_pc else {
                            clobbered = true;
                            break;
                        };
                        if !self.bci_is_protected(pc)
                            && !self.bci_is_protected(self.resume_bci(pc))
                            && !self.implicit_throw_plans.contains_key(&mid)
                            && self.deopt_image_holds_gpr(reg)
                        {
                            hook_sites.push(mid);
                            allowed_bcis.insert(pc);
                            allowed_bcis.insert(self.resume_bci(pc));
                            continue;
                        }
                        clobbered = true;
                        break;
                    }
                    let Op::Load(_) = mn.op else {
                        clobbered = true;
                        break;
                    };
                    if mn.is_volatile_access()
                        || !matches!(mn.ty, IrType::Int | IrType::Long | IrType::Ref)
                    {
                        clobbered = true;
                        break;
                    }
                    let Some(pc) = mn.bytecode_pc else {
                        clobbered = true;
                        break;
                    };
                    if self.bci_is_protected(pc)
                        || self.bci_is_protected(self.resume_bci(pc))
                        || self.implicit_throw_plans.contains_key(&mid)
                    {
                        clobbered = true;
                        break;
                    }
                    let referent_gate = mn.ty == IrType::Ref
                        && (self.graph.referent_load_pcs.contains(&pc)
                            || self.graph.no_keepalive_referent_loads.contains(&mid));
                    let has_compact_row = self.opcost_load_has_compact_row(mid, mn, pc);
                    let base = mn.inputs.get(2).copied().unwrap_or(NO_NODE);
                    let (is_proven, is_establish, non_null_proven) =
                        load_proofs.get(&mid).copied().unwrap_or((false, false, false));
                    let no_deopt = self.node_id_cannot_deopt_here(mid, mn);
                    let compact_ok = if is_cs {
                        is_proven || (is_establish && non_null_proven)
                    } else {
                        is_proven || is_establish || no_deopt
                    };
                    if referent_gate
                        || !has_compact_row
                        || !self.getfield_cold_tail_admitted(base)
                        || self.carry_names(base)
                        || !compact_ok
                        || (mn.ty == IrType::Ref && (narrow || !zgc_ok))
                    {
                        clobbered = true;
                        break;
                    }
                    if !no_deopt {
                        hook_sites.push(mid);
                        allowed_bcis.insert(pc);
                        allowed_bcis.insert(self.resume_bci(pc));
                    }
                }
                if clobbered {
                    continue;
                }
                // Check every safepoint naming `id` only hits our verified load sites
                // (`hook_sites`) or unconsulted empty snapshots at allowed bcis.
                let mut sp_ok = true;
                for (si, sp) in self.graph.safepoints.iter().enumerate() {
                    let in_sb = sp.sb_virtual_nodes().any(|v| v == id);
                    let names_id = in_sb
                        || sp.locals.contains(&id)
                        || sp.stack.contains(&id)
                        || sp.monitors.contains(&id);
                    if !names_id {
                        continue;
                    }
                    if in_sb || poll_header_bcis.contains(&sp.bci) {
                        sp_ok = false;
                        break;
                    }
                    if sp_users[si].is_empty() {
                        if !allowed_bcis.contains(&sp.bci)
                            || self.opcost_empty_sp_consulted(
                                si,
                                sp.bci,
                                &guard_bcis,
                                &entry_preheader_bcis,
                            )
                        {
                            sp_ok = false;
                            break;
                        }
                    } else if !sp_users[si]
                        .iter()
                        .all(|&(_, trapping_node)| hook_sites.contains(&trapping_node))
                    {
                        sp_ok = false;
                        break;
                    }
                }
                if !sp_ok {
                    continue;
                }
                chosen.push((id, hook_sites, birth_ls, end_check_ls));
            }
        }
        // Only keep a candidate whose `end_node` reuses `reg` at `shi` if `ls_at[shi]`
        // will not materialize a birth transition for `end_node` before lowering it.
        // When `end_node` itself computes directly into `reg` at `shi` (`end_op_allows_reuse`
        // + unique pre-def birth transition), promote `end_node`'s birth into `ls_origin`
        // rather than domino-evicting the preceding chain (`s7..s1`, `p7..p1`).
        let end_node_promotable = |shi: usize, end_node: NodeId, reg: u8| -> bool {
            let ei = end_node as usize;
            self.ls_managed.get(ei).copied().unwrap_or(false)
                && self.ls_origin.0.get(ei).copied().flatten().is_none()
                && self.ls_split_registers(end_node, true).as_slice() == [reg]
                && self.slot_plan.pos_of.get(ei).copied().flatten() == Some(shi)
                && !self.carry_names(end_node)
                && self.home_offset_of(end_node).is_none_or(|slot| {
                    self.carry_at_store(slot).is_none() && self.tail_carry_at_store(slot).is_none()
                })
                && self.ls_at.get(shi).is_some_and(|ts| {
                    ts.iter()
                        .any(|t| t.node() == end_node && t.destination() == Some((reg, true)))
                        && ts
                            .iter()
                            .all(|t| t.node() != end_node || t.destination() == Some((reg, true)))
                        && !ts
                            .iter()
                            .any(|t| t.node() != end_node && t.destination() == Some((reg, true)))
                })
        };
        loop {
            let before = chosen.len();
            let snap: Vec<(NodeId, Option<(usize, u8)>)> =
                chosen.iter().map(|&(id, _, b_ls, _)| (id, b_ls)).collect();
            chosen.retain(|&(_, _, _, end_check)| {
                let Some((shi, end_node, reg)) = end_check else {
                    return true;
                };
                let end_writes_in_ls = self.ls_at.get(shi).is_some_and(|ts| {
                    ts.iter()
                        .any(|t| t.node() == end_node && t.destination() == Some((reg, true)))
                });
                !end_writes_in_ls
                    || snap
                        .iter()
                        .any(|&(cid, c_birth)| cid == end_node && c_birth == Some((shi, reg)))
                    || end_node_promotable(shi, end_node, reg)
            });
            if chosen.len() == before {
                break;
            }
        }
        if chosen.is_empty() {
            return;
        }
        let chosen_ids: HashSet<NodeId> = chosen.iter().map(|&(id, _, _, _)| id).collect();
        let mut extra_end_births: Vec<(usize, NodeId, u8)> = Vec::new();
        for &(_, _, _, end_check) in &chosen {
            if let Some((shi, end_node, reg)) = end_check {
                if !chosen_ids.contains(&end_node) && end_node_promotable(shi, end_node, reg) {
                    extra_end_births.push((shi, end_node, reg));
                }
            }
        }
        if self.home_dropped.len() < n {
            self.home_dropped.resize(n, false);
        }
        if self.lazy_ref_home.len() < n {
            self.lazy_ref_home.resize(n, false);
        }
        for (shi, end_node, reg) in extra_end_births {
            if let Some(ts) = self.ls_at.get_mut(shi) {
                ts.retain(|t| t.node() != end_node);
            }
            if (end_node as usize) < self.ls_origin.0.len() {
                self.ls_origin.0[end_node as usize] = Some(reg);
            }
            self.ls_set_gp_reg(end_node, Some(reg));
        }
        for (id, sites, birth_ls, _) in chosen {
            if let Some((slo, reg)) = birth_ls {
                // Consume the birth load/move at `id`'s own def position so
                // `ls_apply_transitions(slo)` does not read a dropped home.
                if let Some(ts) = self.ls_at.get_mut(slo) {
                    ts.retain(|t| t.node() != id);
                }
                if (id as usize) < self.ls_origin.0.len() {
                    self.ls_origin.0[id as usize] = Some(reg);
                }
                self.ls_set_gp_reg(id, Some(reg));
            }
            self.home_dropped[id as usize] = true;
            self.lazy_ref_home[id as usize] = true;
            self.opcost_guards.borrow_mut().cold_lazy_homes.insert(id);
            for s in sites {
                self.lazy_ref_sites.entry(s).or_default().push(id);
            }
        }
    }

    /// Compare-only referent operand (`refersTo` equality/inequality check).
    pub(in crate::ir_lower) fn compare_only_read_operand(&self) -> Option<NodeId> {
        let load = self.cur_def?;
        let mut operand: Option<NodeId> = None;
        for user in self.graph.nodes.iter() {
            if user.op == Op::Dead {
                continue;
            }
            for (slot, &input) in user.inputs.iter().enumerate() {
                if input != load || crate::ir::is_memory_token_slot(user, slot) {
                    continue;
                }
                if !(matches!(user.op, Op::Cmp(CmpOp::Eq | CmpOp::Ne))
                    && user.inputs.len() == 2
                    && slot < 2)
                {
                    return None;
                }
                let other = user.inputs[1 - slot];
                if other == load || operand.is_some_and(|o| o != other) {
                    return None;
                }
                operand = Some(other);
            }
        }
        operand
    }

    /// True when node `id` is statically non-null.
    pub(in crate::ir_lower) fn node_never_null(&self, id: NodeId) -> bool {
        self.graph.nodes.get(id as usize).is_some_and(|n| {
            crate::ir_check_elim::definitely_non_null(&n.op)
                || matches!(n.op, Op::IndyRootRef { .. })
                || matches!(n.op, Op::Call { info_ptr } if info_ptr != 0 && {
                    // SAFETY: a live `JitInvokeInfo` of this compile.
                    let i: &crate::JitInvokeInfo = unsafe { &*(info_ptr as *const crate::JitInvokeInfo) };
                    i.invoke_kind == 0 && crate::is_object_get_class_site(i.method_name, i.descriptor)
                })
        })
    }

    pub(in crate::ir_lower) fn getfield_no_keepalive_bit(&self, pc: usize) -> u64 {
        let listed = self.cur_def.is_some_and(|d| {
            self.graph.no_keepalive_referent_loads.contains(&d)
                && self
                    .graph
                    .nodes
                    .get(d as usize)
                    .is_some_and(|n| matches!(n.op, Op::Load(_)) && n.bytecode_pc == Some(pc))
        });
        if listed {
            cratonvm_jit_api::GETFIELD_NO_KEEPALIVE
        } else {
            0
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests;
