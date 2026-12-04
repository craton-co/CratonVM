// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Dead node elimination (shared by `optimize_with` and post-EA snapshot cleanup).

use crate::ir::{Graph, NodeId, Op, NO_NODE};
use super::plant_null_base_load_predicates::{
    is_dce_root, is_forward_control, live_snapshot_mask, trusted_static_final_read,
    IR_DCE_NODES_KILLED,
};
use super::unroll_pure_body_enabled::build_users;

/// Eliminate nodes unreachable from observable roots (`Return`, side effects,
/// surviving safepoint snapshots, forward control, and `extra_roots`).
pub(in crate::ir_optimize) fn eliminate_dead_nodes_with_extra_roots(
    graph: &mut Graph,
    extra_roots: &[NodeId],
    scalar_replaced_objects: Option<&crate::ir_lower::ScalarReplacementMap>,
) -> usize {
    if graph.exit == NO_NODE {
        return 0;
    }

    if !graph.safepoints.is_empty() {
        let node_is_live: Vec<bool> = graph.nodes.iter().map(|n| n.op != Op::Dead).collect();
        // The lowerer still needs dead allocation IDs to match scalar-replacement recipes,
        // and held monitors may never be normalized to `NO_NODE`.
        let _ = graph.clear_safepoint_slots_where(|slot, _, v| {
            slot.kind != crate::ir::SafepointSlotKind::Monitor
                && !node_is_live.get(v as usize).copied().unwrap_or(false)
                && !scalar_replaced_objects.is_some_and(|sr| sr.objects.contains_key(&v))
        });
    }

    let mut reachable: Vec<bool> = vec![false; graph.nodes.len()];
    let mut worklist: Vec<NodeId> = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| is_dce_root(&n.op) && !trusted_static_final_read(graph, &n.op))
        .map(|(id, _)| id as NodeId)
        .collect();
    if worklist.is_empty() {
        worklist.push(graph.exit);
    }
    worklist.extend(graph.wide_entry.values().copied());

    for &phi in &graph.promoted_join_phis {
        if graph.node_opt(phi).is_some_and(|n| n.op == Op::Phi) {
            worklist.push(phi);
        }
    }
    for &id in extra_roots {
        if graph
            .node_opt(id)
            .is_some_and(|n| n.op != Op::Dead)
        {
            worklist.push(id);
        }
    }
    let snapshot_mask = live_snapshot_mask(graph);
    for (si, sp) in graph.safepoints.iter().enumerate() {
        if snapshot_mask
            .as_ref()
            .is_some_and(|m| !m.get(si).copied().unwrap_or(true))
        {
            continue;
        }
        for slot in sp
            .locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .copied()
            .chain(sp.sb_virtual_nodes())
        {
            if graph.is_valid_id(slot) {
                worklist.push(slot);
            }
        }
    }

    if graph.is_valid_id(graph.entry) && graph.nodes[graph.entry as usize].op != Op::Dead {
        let users = build_users(graph);
        let mut seen = vec![false; graph.nodes.len()];
        let mut stack: Vec<NodeId> = vec![graph.entry];
        seen[graph.entry as usize] = true;
        while let Some(c) = stack.pop() {
            worklist.push(c);
            for &u in &users[c as usize] {
                let un = &graph.nodes[u as usize];
                if !seen[u as usize] && is_forward_control(un) {
                    seen[u as usize] = true;
                    stack.push(u);
                }
            }
        }
    }

    while let Some(id) = worklist.pop() {
        match reachable.get_mut(id as usize) {
            Some(seen) if !*seen => *seen = true,
            _ => continue,
        }
        let node = &graph.nodes[id as usize];
        for &inp in &node.inputs {
            if graph.is_valid_id(inp) {
                worklist.push(inp);
            }
        }
    }

    let mut killed = 0u64;
    for id in 0..graph.nodes.len() {
        if !reachable[id] && graph.nodes[id].op != Op::Dead {
            if id as NodeId == graph.entry {
                continue;
            }
            graph.kill(id as NodeId);
            killed += 1;
        }
    }
    if killed > 0 {
        IR_DCE_NODES_KILLED.fetch_add(killed, std::sync::atomic::Ordering::Relaxed);
    }

    if snapshot_mask.is_some() {
        let node_is_live: Vec<bool> = graph.nodes.iter().map(|n| n.op != Op::Dead).collect();
        let _ = graph.clear_safepoint_slots_where(|slot, _, v| {
            slot.kind != crate::ir::SafepointSlotKind::Monitor
                && !node_is_live.get(v as usize).copied().unwrap_or(false)
                && !scalar_replaced_objects.is_some_and(|sr| sr.objects.contains_key(&v))
        });
    }
    if scalar_replaced_objects.is_none() && !graph.safepoints.is_empty() {
        let has_dead_monitor = graph.safepoints.iter().any(|sp| {
            sp.monitors.iter().any(|&m| {
                m == NO_NODE || graph.node_opt(m).is_none_or(|n| n.op == Op::Dead)
            })
        });
        if has_dead_monitor {
            let named = super::orphan_frames::snapshot_named_mask(graph);
            let mut live_bcis = std::collections::HashSet::new();
            let splices = super::SPLICE_RESUME.with(|c| c.borrow().clone());
            for n in &graph.nodes {
                if n.op == Op::Dead {
                    continue;
                }
                if let Op::Guard { bci } = n.op {
                    live_bcis.insert(bci);
                    if let Some(rb) = splices.as_ref().and_then(|m| m.resume_bci(bci)) {
                        live_bcis.insert(rb);
                    }
                }
                if let Some(pc) = n.bytecode_pc {
                    live_bcis.insert(pc);
                    if let Some(rb) = splices.as_ref().and_then(|m| m.resume_bci(pc)) {
                        live_bcis.insert(rb);
                    }
                }
            }
            let keep: Vec<bool> = graph
                .safepoints
                .iter()
                .enumerate()
                .map(|(si, sp)| {
                    let sp_dead_mon = sp.monitors.iter().any(|&m| {
                        m == NO_NODE || graph.node_opt(m).is_none_or(|n| n.op == Op::Dead)
                    });
                    if !sp_dead_mon {
                        return true;
                    }
                    let mask_live = snapshot_mask
                        .as_ref()
                        .and_then(|m| m.get(si).copied())
                        .unwrap_or_else(|| live_bcis.contains(&sp.bci));
                    mask_live || named.get(si).copied().unwrap_or(false)
                })
                .collect();
            let _ = graph.retain_safepoints(&keep);
        }
    }

    killed as usize
}

/// Reclaim dead pure computations left orphaned once escape analysis removes
/// allocations/guards and `ir_prune_unconsumable_snapshots_described` drops the
/// snapshots that named them (e.g. `IntegerCache.cache[i + 128]` index math
/// after `Integer.valueOf` is scalar-replaced), while keeping every value named
/// by `sr_map` or loop-promoted cell writebacks/stores alive.
pub fn eliminate_dead_nodes_post_ea(
    graph: &mut Graph,
    sr_map: Option<&crate::ir_lower::ScalarReplacementMap>,
) -> usize {
    let mut extra_roots: Vec<NodeId> = Vec::new();
    if let Some(sr) = sr_map {
        extra_roots.extend(crate::ir_lower::scalar_replacement_field_values(sr));
        extra_roots.extend(sr.objects.values().filter_map(|vo| vo.non_null_cond));
    }
    for &(hdr, wb) in &graph.promoted_cell_writebacks {
        extra_roots.push(hdr);
        extra_roots.push(wb);
    }
    for &(exit, st) in &graph.promoted_sunk_stores {
        extra_roots.push(exit);
        extra_roots.push(st);
    }
    eliminate_dead_nodes_with_extra_roots(graph, &extra_roots, sr_map)
}
