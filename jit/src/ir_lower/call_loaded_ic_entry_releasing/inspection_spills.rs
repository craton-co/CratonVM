// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {

    /// Wave 3: for each inspection bci, the blocks of the points that inspect
    /// a frame there -- the nodes `emit_inspection_spills` spills before, and
    /// the back-edge branches. The same predicates `site_named_blocked` uses.
    pub(in crate::ir_lower) fn inspection_blocks_by_bci(
        &self,
        spill_bcis: &std::collections::HashSet<usize>,
        back_edges: bool,
    ) -> HashMap<usize, Vec<usize>> {
        let graph = self.graph;
        let mut out: HashMap<usize, Vec<usize>> = HashMap::new();
        let add = |bci: usize, b: usize, out: &mut HashMap<usize, Vec<usize>>| {
            if !spill_bcis.contains(&bci) {
                return;
            }
            let list = out.entry(bci).or_default();
            if !list.contains(&b) {
                list.push(b);
            }
        };
        for (nid, node) in graph.nodes.iter().enumerate() {
            let Some(pc) = node.bytecode_pc else {
                continue;
            };
            if self.node_cannot_deopt_here(node) || op_traps_only_through_pads(&node.op) {
                continue;
            }
            let Some(b) = self
                .schedule
                .node_to_block
                .get(nid)
                .copied()
                .filter(|&b| b < self.schedule.blocks.len())
            else {
                continue;
            };
            add(pc, b, &mut out);
            add(self.resume_bci(pc), b, &mut out);
        }
        for (b, block) in self.schedule.blocks.iter().enumerate() {
            if !back_edges || !block.successors.iter().any(|&s| s <= b) {
                continue;
            }
            if let Some(pc) = block
                .terminator
                .and_then(|t| graph.nodes.get(t as usize))
                .and_then(|t| t.bytecode_pc)
            {
                add(pc, b, &mut out);
            }
        }
        out
    }

    /// JIT round 25 item 1a, wave 3 (`CRATONVM_JIT_IR_ELIDE_HOMES_SPILL_AT_INSPECTION`):
    /// store-at-inspection instead of store-at-definition. Before node `at`
    /// (or, `term`, before the back-edge poll of terminator `at`) can park
    /// its frame where something reads it without a register file -- a call,
    /// an allocation, a monitor, a safepointing helper, a poll -- write every
    /// site-named value a frame state at its bci names into its home from its
    /// register, unless a store of it already happened on every path here
    /// (one in this block earlier, or in a dominating block: SSA values never
    /// change, and the home word is the value's for its whole colouring range).
    /// The frame states at those bcis keep naming the HOME
    /// ([`Self::site_named_frame_value`]), so every reader -- table points,
    /// stack walks, debugger local reads, post-call and back-edge exits,
    /// reason-9 frames, OSR -- reads it exactly as before. No VM change.
    ///
    /// A value not live at the node (its register may already be another's)
    /// was blocked by the plan; if one gets here anyway the attempt refuses
    /// it and the retry keeps its home.
    ///
    /// This is also the location answer item 2 can reuse for a reference in
    /// a callee-saved register at a GC point: [`Self::site_location_of`].
    pub(in crate::ir_lower) fn emit_inspection_spills(&mut self, at: NodeId, term: bool, block_idx: usize) {
        if !self.spill_at_inspection_on || self.site_spill_named.is_empty() {
            return;
        }
        let graph = self.graph;
        let Some(node) = graph.nodes.get(at as usize) else {
            return;
        };
        let Some(pc) = node.bytecode_pc else {
            return;
        };
        // Only the nodes that made their bci an inspection bci (the same
        // predicate `site_named_blocked` used), and back-edge branches.
        if !term && (self.node_cannot_deopt_here(node) || op_traps_only_through_pads(&node.op)) {
            return;
        }
        let resume = self.resume_bci(pc);
        let mut owed: Vec<NodeId> = Vec::new();
        for bci in [pc, resume] {
            if let Some(list) = self.site_spill_named.get(&bci) {
                for &v in list {
                    if !owed.contains(&v) {
                        owed.push(v);
                    }
                }
            }
        }
        for v in owed {
            if self.spilled_on_every_path(v, block_idx) {
                self.inspection_spills_deduped += 1;
                continue;
            }
            let reg = self.gp_reg_of.get(v as usize).copied().flatten();
            let home = self.home_offset_of(v);
            match (reg, home) {
                (Some(reg), Some(off))
                    if self.resident_gpr(v) == Some(reg) && self.site_live_at(v, at, term) =>
                {
                    if term && self.site_named_loop_on {
                        // W6-B: a back-edge poll's spill goes into its slow
                        // path, the only way a frame is parked here. Not a
                        // store on every path, so not recorded for the dedup.
                        self.poll_slow_spills.push((reg, off));
                    } else {
                        self.store_abi_reg_raw(reg, off);
                        self.site_spills.entry(v).or_default().push(block_idx);
                        self.inspection_spills_emitted += 1;
                    }
                }
                _ => {
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: v },
                        format!(
                            "n{v} is named at inspection bci {pc} but its register is not provably its there"
                        ),
                    ));
                }
            }
        }
    }

}
