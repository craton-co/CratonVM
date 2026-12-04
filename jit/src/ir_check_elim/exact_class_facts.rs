// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Dominating `ExactClassIs` and non-null `If`-edge facts for [`super::analyze`].

use super::{dominates, dominates_reflexive};
use crate::ir::{CmpOp, Graph, Node, NodeId, Op};
use crate::ir_schedule::Schedule;
use rustc_hash::{FxHashMap, FxHashSet};

/// Record a block-level fact `key` created in block `b`, under `fence` (see
/// [`super::analyze`]): plain (`None`), past an exception edge (`Some(Some(c))`),
/// or not at all (`Some(None)`).
pub(super) fn record_block_fact<K: Copy + Eq + std::hash::Hash>(
    plain: &mut FxHashMap<K, Vec<usize>>,
    after: &mut FxHashMap<K, Vec<usize>>,
    key: K,
    b: usize,
    fence: Option<Option<usize>>,
) {
    let (map, at) = match fence {
        None => (plain, b),
        Some(Some(c)) => (after, c),
        Some(None) => return,
    };
    let bs = map.entry(key).or_default();
    if bs.last() != Some(&at) {
        bs.push(at);
    }
}

/// Does a block-level fact `key` hold in block `b`? A plain fact by strict
/// dominance ([`dominates`]); a fenced one by reflexive dominance of its
/// continuation block, failing closed for an unreachable `b`.
pub(super) fn block_fact_holds<K: Eq + std::hash::Hash>(
    schedule: &Schedule,
    plain: &FxHashMap<K, Vec<usize>>,
    after: &FxHashMap<K, Vec<usize>>,
    key: &K,
    b: usize,
) -> bool {
    plain
        .get(key)
        .is_some_and(|bs| bs.iter().any(|&d| dominates(schedule, b, d)))
        || (schedule.dom.is_reachable(b)
            && after
                .get(key)
                .is_some_and(|cs| cs.iter().any(|&c| dominates_reflexive(schedule, b, c))))
}

fn is_zero_int_const(graph: &Graph, id: NodeId) -> bool {
    graph
        .nodes
        .get(id as usize)
        .is_some_and(|n| n.op == Op::Const(0))
}

/// `(obj, class_id)` when condition `cond`, evaluated to `holds`, proves
/// `obj` is non-null and has exact class `class_id`.
pub(super) fn exact_class_condition(
    graph: &Graph,
    cond: NodeId,
    holds: bool,
) -> Option<(NodeId, u32)> {
    let c = graph.nodes.get(cond as usize)?;
    match c.op {
        Op::ExactClassIs { class_id } if holds && c.inputs.len() == 1 => {
            return Some((c.inputs[0], class_id));
        }
        Op::Cmp(op) if c.inputs.len() == 2 => {
            let want_nonzero = match op {
                CmpOp::Ne => holds,
                CmpOp::Eq => !holds,
                _ => return None,
            };
            if want_nonzero {
                let inner = if is_zero_int_const(graph, c.inputs[1]) {
                    Some(c.inputs[0])
                } else if is_zero_int_const(graph, c.inputs[0]) {
                    Some(c.inputs[1])
                } else {
                    None
                };
                if let Some(inner_id) = inner {
                    if let Some(inner_node) = graph.nodes.get(inner_id as usize) {
                        if let Op::ExactClassIs { class_id } = inner_node.op {
                            if inner_node.inputs.len() == 1 {
                                return Some((inner_node.inputs[0], class_id));
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    let obj = non_null_cmp_operand(graph, cond, holds)?;
    let cid = crate::ir::exact_if_nonnull_in_graph(graph, obj, 0)?;
    Some((obj, cid))
}

fn non_null_cmp_operand(graph: &Graph, cond: NodeId, holds: bool) -> Option<NodeId> {
    let c = graph.nodes.get(cond as usize)?;
    let Op::Cmp(op) = c.op else {
        return None;
    };
    if c.inputs.len() != 2 {
        return None;
    }
    let proves_ne = match op {
        CmpOp::Ne => holds,
        CmpOp::Eq => !holds,
        _ => return None,
    };
    if !proves_ne {
        return None;
    }
    let is_null = |id: NodeId| {
        graph
            .nodes
            .get(id as usize)
            .is_some_and(|n| n.op == Op::Const(0) && n.ty == crate::ir::IrType::Ref)
    };
    if is_null(c.inputs[1]) {
        Some(c.inputs[0])
    } else if is_null(c.inputs[0]) {
        Some(c.inputs[1])
    } else {
        None
    }
}

fn non_null_condition(graph: &Graph, cond: NodeId, holds: bool) -> Option<NodeId> {
    if let Some((obj, _)) = exact_class_condition(graph, cond, holds) {
        return Some(obj);
    }
    non_null_cmp_operand(graph, cond, holds)
}

/// Dominating `ExactClassIs(obj, class_id)` facts across `If` hit edges and
/// earlier `Op::Guard`s, plus seeding `If`-edge non-null facts into `deref_after`.
pub(super) struct ExactClassFacts {
    local: FxHashSet<(NodeId, u32)>,
    blocks: FxHashMap<(NodeId, u32), Vec<usize>>,
    after: FxHashMap<(NodeId, u32), Vec<usize>>,
}

impl ExactClassFacts {
    pub(super) fn new(
        graph: &Graph,
        schedule: &Schedule,
        deref_after: &mut FxHashMap<NodeId, Vec<usize>>,
    ) -> Self {
        let mut after: FxHashMap<(NodeId, u32), Vec<usize>> = FxHashMap::default();
        for (b, block) in schedule.blocks.iter().enumerate() {
            if !schedule.dom.is_reachable(b) {
                continue;
            }
            let Some(ctrl) = graph.nodes.get(block.ctrl as usize) else {
                continue;
            };
            let Op::Proj(which) = ctrl.op else { continue };
            if which > 1 {
                continue;
            }
            let Some(&owner) = ctrl.inputs.first() else {
                continue;
            };
            if !matches!(graph.nodes.get(owner as usize).map(|n| &n.op), Some(Op::If)) {
                continue;
            }
            let Some(&cond) = graph.nodes[owner as usize].inputs.get(1) else {
                continue;
            };
            let holds = which == 0;
            if let Some((obj, cid)) = exact_class_condition(graph, cond, holds) {
                after.entry((obj, cid)).or_default().push(b);
                let ds = deref_after.entry(obj).or_default();
                if ds.last() != Some(&b) {
                    ds.push(b);
                }
            } else if let Some(obj) = non_null_condition(graph, cond, holds) {
                let ds = deref_after.entry(obj).or_default();
                if ds.last() != Some(&b) {
                    ds.push(b);
                }
            }
        }
        Self {
            local: FxHashSet::default(),
            blocks: FxHashMap::default(),
            after,
        }
    }

    #[inline]
    pub(super) fn begin_block(&mut self) {
        self.local.clear();
    }

    pub(super) fn proves_guard(
        &self,
        graph: &Graph,
        schedule: &Schedule,
        node: &Node,
        b: usize,
    ) -> bool {
        if !matches!(node.op, Op::Guard { .. }) {
            return false;
        }
        let Some(&cond) = node.inputs.get(1) else {
            return false;
        };
        let Some(pair) = exact_class_condition(graph, cond, true) else {
            return false;
        };
        self.local.contains(&pair)
            || block_fact_holds(schedule, &self.blocks, &self.after, &pair, b)
    }

    pub(super) fn record_node(
        &mut self,
        graph: &Graph,
        node: &Node,
        b: usize,
        fence: Option<Option<usize>>,
    ) {
        if !matches!(node.op, Op::Guard { .. }) {
            return;
        }
        let Some(&cond) = node.inputs.get(1) else {
            return;
        };
        if let Some(pair) = exact_class_condition(graph, cond, true) {
            self.local.insert(pair);
            record_block_fact(&mut self.blocks, &mut self.after, pair, b, fence);
        }
    }
}
