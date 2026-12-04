// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! j27 wave 5 (lane STRPIN): a pure value a deopt frame names is scheduled
//! before the deopt point that publishes the frame, inside one block.
//!
//! # The defect
//!
//! `ir_schedule` places data nodes block by block in id order and then sorts
//! each block topologically. A pure node with no data user inside the block
//! keeps its id position. A pass that REPLACES a value by a newly created node
//! (the boolean phi fold, `ir_optimize::bool_branch`, which turns javac's
//! `iconst_1 / iconst_0` join into a negated compare) leaves the new node with
//! a high id, and when its only remaining reader is a frame state, nothing
//! pulls it ahead of the guard that reads that frame. The lowerer then reaches
//! the guard before the value has a home, describes the slot as `Unsupported`,
//! and a REQUIRED splice chain (`ir_lower` `splice_chain_for_site`) latches
//! "a spliced guard's required caller chain cannot be published": the whole
//! optimizing compile is lost. `Buffer.limit(I)` / `position(I)` spliced into
//! a caller hit it on every compile (`(newLimit > capacity | newLimit < 0)` is
//! the folded boolean on the operand stack at the cold throw arm's `ifeq`), so
//! the NIO setter loops of the CharsetDecoder page ran the single-pass body.
//!
//! # The rule
//!
//! For each anchor (a node that can deopt) in a block, every pure non-phi
//! value that a snapshot the anchor may publish names, and that sits after the
//! anchor in the same block, moves to just before it -- together with its
//! in-block inputs that also sit after the anchor. A value whose in-block
//! input after the anchor is not pure is left alone (moving it would cross an
//! effect). Moving a pure node EARLIER is always legal for its users (they stay
//! after it) and for every frame (its home is written sooner), which is the
//! rule `priority_sort_block` already relies on.
//!
//! `CRATONVM_JIT_IR_SCHED_NAMED_BEFORE_ANCHOR`, default ON, `=0` restores the
//! old order.

use std::collections::HashMap;

use crate::ir::{Graph, NodeId, Op, NO_NODE};

/// `CRATONVM_JIT_IR_SCHED_NAMED_BEFORE_ANCHOR` (j27 wave 5, lane STRPIN;
/// default ON, `=0` kills). Read once per schedule.
pub(crate) fn enabled() -> bool {
    true
}

/// Snapshot indices per bci, built once per schedule. Per-copy snapshots
/// owned via `Node::frame_snapshot` are excluded unless no other snapshot
/// exists at that `bci` and an unnamed node still needs one.
pub(crate) fn snapshots_by_bci(graph: &Graph) -> HashMap<usize, Vec<usize>> {
    let mut per_copy_sis: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut unnamed_bcis: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for n in &graph.nodes {
        if n.op == Op::Dead {
            continue;
        }
        if let Some(si) = n.frame_snapshot {
            per_copy_sis.insert(si as usize);
        } else {
            if let Some(pc) = n.bytecode_pc {
                unnamed_bcis.insert(pc);
            }
            if let Op::Guard { bci } = n.op {
                unnamed_bcis.insert(bci);
            }
        }
    }
    let mut out: HashMap<usize, Vec<usize>> = HashMap::new();
    for (si, sp) in graph.safepoints.iter().enumerate() {
        if !per_copy_sis.contains(&si) {
            out.entry(sp.bci).or_default().push(si);
        }
    }
    for (si, sp) in graph.safepoints.iter().enumerate() {
        if per_copy_sis.contains(&si)
            && !out.contains_key(&sp.bci)
            && unnamed_bcis.contains(&sp.bci)
        {
            out.entry(sp.bci).or_default().push(si);
        }
    }
    out
}

/// The values the frames `anchor` may publish name: its own per-copy snapshot
/// when `frame_snapshot` is set, or every unowned snapshot at its bytecode pc.
fn named_by_anchor(
    graph: &Graph,
    anchor: NodeId,
    by_bci: &HashMap<usize, Vec<usize>>,
) -> Vec<NodeId> {
    let Some(n) = graph.nodes.get(anchor as usize) else {
        return Vec::new();
    };
    let push_unique = |v: &mut Vec<usize>, si: usize| {
        if !v.contains(&si) {
            v.push(si);
        }
    };
    let push_flat_at = |v: &mut Vec<usize>, bci: usize| {
        if let Some(list) = by_bci.get(&bci) {
            for &si in list {
                if graph
                    .safepoints
                    .get(si)
                    .is_some_and(|sp| !sp.is_splice_state())
                {
                    push_unique(v, si);
                }
            }
        }
    };
    let sis: Vec<usize> = if let Some(si) = n.frame_snapshot {
        let mut v = vec![si as usize];
        if let Some(outer_bci) = graph
            .safepoints
            .get(si as usize)
            .and_then(|sp| sp.splice_scope.as_ref())
            .and_then(|chain| chain.scopes.last())
            .map(|sc| sc.bci as usize)
        {
            push_flat_at(&mut v, outer_bci);
        } else if let Some(outer_bci) = n
            .bytecode_pc
            .and_then(|pc| crate::ir::splice_resume_map_this_build().and_then(|m| m.resume_bci(pc)))
        {
            push_flat_at(&mut v, outer_bci);
        }
        v
    } else {
        let guard_bci = match n.op {
            Op::Guard { bci } if Some(bci) != n.bytecode_pc => Some(bci),
            _ => None,
        };
        let mut v = Vec::new();
        for pc in [n.bytecode_pc, guard_bci].into_iter().flatten() {
            if let Some(list) = by_bci.get(&pc) {
                for &si in list {
                    push_unique(&mut v, si);
                }
                for &si in list {
                    if let Some(outer_bci) = graph
                        .safepoints
                        .get(si)
                        .and_then(|sp| sp.splice_scope.as_ref())
                        .and_then(|chain| chain.scopes.last())
                        .map(|sc| sc.bci as usize)
                    {
                        push_flat_at(&mut v, outer_bci);
                    }
                }
            }
            if let Some(outer_bci) =
                crate::ir::splice_resume_map_this_build().and_then(|m| m.resume_bci(pc))
            {
                if outer_bci != pc {
                    push_flat_at(&mut v, outer_bci);
                }
            }
        }
        v
    };
    let mut out = Vec::new();
    for si in sis {
        let Some(sp) = graph.safepoints.get(si) else {
            continue;
        };
        out.extend(
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .copied()
                .chain(sp.sb_virtual_nodes())
                .filter(|&v| v != NO_NODE),
        );
    }
    out
}

fn is_movable(graph: &Graph, id: NodeId) -> bool {
    graph
        .nodes
        .get(id as usize)
        .is_some_and(|n| n.op.is_pure() && !matches!(n.op, Op::Phi))
}

/// The nodes to move ahead of position `p` so that `v` (at a position after
/// `p`) is computed before it: `v` and its in-block inputs after `p`, or
/// `None` when one of them is not movable.
fn closure_after(
    graph: &Graph,
    nodes: &[NodeId],
    pos: &HashMap<NodeId, usize>,
    p: usize,
    v: NodeId,
) -> Option<Vec<NodeId>> {
    let mut out: Vec<NodeId> = Vec::new();
    let mut work = vec![v];
    while let Some(id) = work.pop() {
        if out.contains(&id) {
            continue;
        }
        if !is_movable(graph, id) {
            return None;
        }
        out.push(id);
        for &inp in &graph.nodes[id as usize].inputs {
            match pos.get(&inp) {
                // A value computed from the anchor itself (a post-call frame
                // naming the call's result) is defined by it: never ahead.
                Some(&q) if q == p => return None,
                Some(&q) if q > p => work.push(inp),
                _ => {}
            }
        }
    }
    out.sort_by_key(|id| pos.get(id).copied().unwrap_or(usize::MAX));
    debug_assert!(out.iter().all(|id| nodes.contains(id)));
    Some(out)
}

/// Move the named values of each anchor of `nodes` (one block, already in a
/// valid topological order) ahead of it. Returns how many nodes moved.
pub(crate) fn hoist_named_before_anchors(
    graph: &Graph,
    nodes: &mut Vec<NodeId>,
    by_bci: &HashMap<usize, Vec<usize>>,
) -> usize {
    let mut moved = 0usize;
    let mut pos = positions(nodes);
    let mut i = 0usize;
    while i < nodes.len() {
        let anchor = nodes[i];
        let is_anchor = graph.nodes.get(anchor as usize).is_some_and(|n| {
            n.op != Op::Dead
                && !n.op.is_pure()
                && crate::ir_lower::can_deopt(graph, n)
                && !(n.frame_snapshot.is_none() && crate::ir_lower::op_cannot_deopt(&n.op))
        });
        if is_anchor {
            let n = hoist_for_anchor(graph, nodes, &pos, i, by_bci);
            if n > 0 {
                moved += n;
                i += n;
                pos = positions(nodes);
            }
        }
        i += 1;
    }
    moved
}

fn positions(nodes: &[NodeId]) -> HashMap<NodeId, usize> {
    nodes.iter().enumerate().map(|(k, &id)| (id, k)).collect()
}

/// [`hoist_named_before_anchors`] for the anchor at position `p`: the number
/// of nodes inserted before it (the anchor moves right by as many).
fn hoist_for_anchor(
    graph: &Graph,
    nodes: &mut Vec<NodeId>,
    pos: &HashMap<NodeId, usize>,
    p: usize,
    by_bci: &HashMap<usize, Vec<usize>>,
) -> usize {
    let named = named_by_anchor(graph, nodes[p], by_bci);
    if named.is_empty() {
        return 0;
    }
    let mut take: Vec<NodeId> = Vec::new();
    for v in named {
        if !pos.get(&v).is_some_and(|&q| q > p) || take.contains(&v) {
            continue;
        }
        if let Some(c) = closure_after(graph, nodes, pos, p, v) {
            for id in c {
                if !take.contains(&id) {
                    take.push(id);
                }
            }
        }
    }
    if take.is_empty() {
        return 0;
    }
    take.sort_by_key(|id| pos[id]);
    nodes.retain(|id| !take.contains(id));
    let n = take.len();
    nodes.splice(p..p, take);
    n
}

#[cfg(test)]
mod tests;
