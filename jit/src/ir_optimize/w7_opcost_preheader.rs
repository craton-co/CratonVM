// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Additional loop-preheader hoisting helpers for collection, virtual-dispatch,
//! type-check, and StringBuilder loops (`OpCostRows`):
//! - Hoist `Guard(ExactClassIs { class_id }(inv))` on `every_iteration` when `inv` is loop-invariant.
//! - Hoist invariant masked bounds against any loop-invariant `int` bound (e.g. `ArrayList.size`).
//! - Plant `PredicateKind::Length` preheader guards for invariant `arr[x & m]` `ArrayLoad`s
//!   (both unconditional `every_iteration` reads like `TWO[i & 1]` and `static_final_non_null`
//!   reads like `OBJS[i & 7]` / `FOUR[i & 3]`) so `mask_guard_proves_access` eliminates loop checks.

use super::*;
use crate::ir::{CmpOp, Graph, IrType, NodeId, Op, SafepointSnapshot};
use rustc_hash::FxHashSet;

pub(super) fn is_proven_non_null_in_entry(
    graph: &Graph,
    entry_pred: NodeId,
    base: NodeId,
) -> bool {
    if super::entry_non_null_guard(graph, entry_pred, base).is_some() {
        return true;
    }
    if super::entry_guards(graph, entry_pred)
        .into_iter()
        .any(|(_, cn)| matches!(cn.op, Op::ExactClassIs { .. }) && cn.input_opt(0) == Some(base))
    {
        return true;
    }
    if matches!(
        graph.node_opt(base).map(|n| &n.op),
        Some(Op::Param(idx)) if graph.receiver_param == Some(*idx)
    ) {
        return true;
    }
    match graph.node_opt(base).map(|n| &n.op) {
        Some(Op::New { .. } | Op::NewArray { .. } | Op::MultiNewArray { .. }) => true,
        Some(Op::Const(raw)) => {
            *raw != 0 && graph.const_ref_meta.contains_key(&(*raw as usize))
        }
        Some(Op::IndyRootRef { slot_addr }) => {
            graph.const_ref_meta.get(slot_addr).is_some_and(|m| {
                m.non_null
                    || m.array_length.is_some()
                    || m.exact_class_id.is_some()
                    || m.static_field
                        .is_some_and(|key| graph.static_final_non_null.contains(&key))
            })
        }
        Some(Op::LoadStatic {
            class_id,
            field_index,
            ..
        }) => graph
            .static_final_non_null
            .contains(&(*class_id, *field_index)),
        _ => false,
    }
}

pub(super) fn entry_exact_class_guard(
    graph: &Graph,
    entry_pred: NodeId,
    recv: NodeId,
    class_id: u32,
) -> Option<NodeId> {
    super::entry_guards(graph, entry_pred)
        .into_iter()
        .find_map(|(gid, cn)| {
            matches!(
                cn.op,
                Op::ExactClassIs { class_id: c } if c == class_id && cn.input_opt(0) == Some(recv)
            )
            .then_some(gid)
        })
}

pub(super) fn body_only_reads_with_unbox(graph: &Graph, body: &FxHashSet<NodeId>) -> bool {
    body.iter().all(|&id| {
        let Some(n) = graph.node_opt(id) else {
            return true;
        };
        n.op == Op::Dead
            || n.op.is_pure()
            || n.op.is_control()
            || n.op == Op::Phi
            || matches!(
                n.op,
                Op::ArrayLoad(_)
                    | Op::ArrayLength
                    | Op::Guard { .. }
                    | Op::StrCharDecode
                    | Op::KeepAlive
            )
            || (matches!(n.op, Op::Load(_)) && !n.is_volatile_access())
            || matches!(n.op, Op::Unbox { op: u, .. } if u.is_load())
    })
}

pub(super) fn before_any_side_effect(
    graph: &Graph,
    body: &FxHashSet<NodeId>,
    users: &[Vec<NodeId>],
    region: NodeId,
    node_id: NodeId,
    ctrl: NodeId,
) -> bool {
    let is_effect = |nid: NodeId| -> bool {
        graph.node_opt(nid).is_some_and(|n| {
            matches!(
                n.op,
                Op::Store(_)
                    | Op::ArrayStore(_)
                    | Op::StoreStatic { .. }
                    | Op::Call { .. }
                    | Op::MonitorEnter
                    | Op::MonitorExit
                    | Op::New { .. }
                    | Op::NewArray { .. }
                    | Op::MultiNewArray { .. }
            )
        })
    };
    let mut visited: FxHashSet<NodeId> = FxHashSet::default();
    let mut stack = vec![ctrl];
    while let Some(c) = stack.pop() {
        if !visited.insert(c) {
            continue;
        }
        for &u in &users[c as usize] {
            if u != node_id && body.contains(&u) && is_effect(u) {
                if c != ctrl || u < node_id {
                    return false;
                }
            }
        }
        if c == region {
            continue;
        }
        if let Some(cn) = graph.node_opt(c) {
            for &inp in &cn.inputs {
                if body.contains(&inp)
                    && graph
                        .node_opt(inp)
                        .is_some_and(|in_n| in_n.op.is_control())
                {
                    stack.push(inp);
                }
            }
        }
    }
    true
}

/// Hoist invariant `Guard(ExactClassIs { class_id }(inv))` (and `Guard(inv != null)`
/// when `every_iteration` runs before any call/store in the loop) to `entry_pred`.
pub(super) fn hoist_invariant_exact_class_guards(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
    users: &[Vec<NodeId>],
    every_iteration: &[NodeId],
    only_reads: bool,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    left_frames: &mut Vec<u32>,
) -> usize {
    let mut hoisted = 0usize;
    let mut seen: FxHashSet<(NodeId, u32)> = FxHashSet::default();
    for &gid in every_iteration {
        let Some(gn) = graph.node_opt(gid) else {
            continue;
        };
        if !matches!(gn.op, Op::Guard { .. }) {
            continue;
        }
        let gctrl = gn.input_opt(0).unwrap_or(crate::ir::NO_NODE);
        if !only_reads && !before_any_side_effect(graph, body, users, region, gid, gctrl) {
            continue;
        }
        let Some(cid) = gn.input_opt(1) else {
            continue;
        };
        let Some((class_id, recv)) = graph.node_opt(cid).and_then(|cn| match cn.op {
            Op::ExactClassIs { class_id } => Some((class_id, cn.input_opt(0)?)),
            _ => None,
        }) else {
            continue;
        };
        if !super::invariant_in(graph, recv, region, body) {
            continue;
        }
        if !seen.insert((recv, class_id)) {
            if let Some(existing) = entry_exact_class_guard(graph, entry_pred, recv, class_id) {
                super::retire_to(graph, gid, existing, left_frames);
                hoisted += 1;
            }
            continue;
        }
        let replacement = if let Some(existing) =
            entry_exact_class_guard(graph, entry_pred, recv, class_id)
        {
            existing
        } else {
            let exact = graph.add(
                Op::ExactClassIs { class_id },
                IrType::Int,
                vec![recv],
                None,
            );
            let g_pre = graph.add(
                Op::Guard { bci: frame.bci },
                IrType::Void,
                vec![entry_pred, exact],
                Some(frame.bci),
            );
            let snap = super::entry_snapshot(graph, si, frame);
            graph.set_node_frame_snapshot(g_pre, snap);
            g_pre
        };
        super::retire_to(graph, gid, replacement, left_frames);
        hoisted += 1;
    }
    hoisted
}

/// Hoist `Guard(Cmp(Lt|Le, x & m, bound))` where `m >= 0` and `bound` is a
/// loop-invariant `IrType::Int` (such as hoisted `ArrayList.size`).
pub(super) fn hoist_invariant_int_masked_bound(
    graph: &mut Graph,
    gid: NodeId,
    region: NodeId,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    left_frames: &mut Vec<u32>,
) -> bool {
    let Some(gn) = graph.node_opt(gid) else {
        return false;
    };
    if !matches!(gn.op, Op::Guard { .. }) {
        return false;
    }
    let Some(c) = gn.input_opt(1).and_then(|cid| graph.node_opt(cid)) else {
        return false;
    };
    let cmp_op = match c.op {
        Op::Cmp(op @ (CmpOp::Lt | CmpOp::Le)) => op,
        _ => return false,
    };
    let Some((m, bound)) = super::masked_bound(graph, c) else {
        return false;
    };
    if m < 0 || m > i64::from(i32::MAX) {
        return false;
    }
    if body.contains(&bound)
        || !super::invariant_in(graph, bound, region, body)
        || graph.node_opt(bound).is_none_or(|bn| {
            bn.ty != IrType::Int || matches!(bn.op, Op::ArrayLength)
        })
    {
        return false;
    }
    // Check if an identical guard already exists on `entry_pred`.
    let existing = super::entry_guards(graph, entry_pred)
        .into_iter()
        .find_map(|(eg, ec)| match ec.op {
            Op::Cmp(op) if op == cmp_op && ec.input_opt(1) == Some(bound) => {
                let lhs = graph.node_opt(ec.input_opt(0)?)?;
                matches!(lhs.op, Op::Const(v) if v >= m).then_some(eg)
            }
            _ => None,
        });
    let replacement = if let Some(eg) = existing {
        eg
    } else {
        let mc = graph.add(Op::Const(m), IrType::Int, vec![], None);
        let cmp = graph.add(Op::Cmp(cmp_op), IrType::Int, vec![mc, bound], None);
        let g_pre = graph.add(
            Op::Guard { bci: frame.bci },
            IrType::Void,
            vec![entry_pred, cmp],
            Some(frame.bci),
        );
        let snap = super::entry_snapshot(graph, si, frame);
        graph.set_node_frame_snapshot(g_pre, snap);
        g_pre
    };
    super::retire_to(graph, gid, replacement, left_frames);
    true
}

/// Hoist loop-invariant `Op::ArrayLength(arr)` reads in a read-only loop when
/// `arr` is already proven non-null in `entry_pred`.
#[allow(clippy::too_many_arguments)]
pub(super) fn hoist_invariant_array_lengths(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    hb: usize,
    body: &FxHashSet<NodeId>,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    left_frames: &mut Vec<u32>,
) -> usize {
    let Some(mem) = entry_mem else {
        return 0;
    };
    let mut ids: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| graph.node_opt(id).is_some_and(|n| n.op == Op::ArrayLength))
        .collect();
    ids.sort_unstable();
    let mut hoisted = 0usize;
    for id in ids {
        let Some((in_mem, arr)) = graph
            .node_opt(id)
            .filter(|n| n.op == Op::ArrayLength)
            .and_then(|n| Some((n.input_opt(1)?, n.input_opt(2)?)))
        else {
            continue;
        };
        let mem_invariant = in_mem == mem
            || graph.node_opt(in_mem).is_some_and(|mn| {
                mn.op == Op::Phi
                    && mn.input_opt(0) == Some(region)
                    && mn.inputs[1..].iter().all(|&mi| mi == mem || mi == in_mem)
            });
        if !mem_invariant
            || !super::invariant_in(graph, arr, region, body)
            || !is_proven_non_null_in_entry(graph, entry_pred, arr)
        {
            continue;
        }
        let replacement = if let Some(existing) = super::entry_length_of(graph, entry_pred, arr) {
            existing
        } else {
            let pre = graph.add(
                Op::ArrayLength,
                IrType::Int,
                vec![entry_pred, mem, arr],
                Some(hb),
            );
            let snap = super::entry_snapshot(graph, si, frame);
            graph.set_node_frame_snapshot(pre, snap);
            pre
        };
        super::rewire_memory_and_retire(graph, id, in_mem, replacement, left_frames);
        hoisted += 1;
    }
    hoisted
}

/// Plant `PredicateKind::Length` preheader guards (`arr != null` + `m < arr.length`)
/// for bare `Op::ArrayLoad(arr, x & m)` accesses in a loop so
/// `mask_guard_proves_access` eliminates per-iteration null & bounds checks.
pub(super) fn plant_masked_array_load_preheader_guards(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    body: &FxHashSet<NodeId>,
    users: &[Vec<NodeId>],
    back_ctrls: &[NodeId],
    only_reads: bool,
    anchor_arrays: &std::collections::HashSet<NodeId>,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
) -> usize {
    let Some(mem) = entry_mem else {
        return 0;
    };
    // Collect candidates deterministically.
    let mut candidates: Vec<(NodeId, i64, usize)> = Vec::new();
    let mut seen_arr_mask: FxHashSet<(NodeId, i64)> = FxHashSet::default();
    let mut body_ids: Vec<NodeId> = body.iter().copied().collect();
    body_ids.sort_unstable();
    for id in body_ids {
        let Some(n) = graph.node_opt(id) else {
            continue;
        };
        if !matches!(n.op, Op::ArrayLoad(_)) || n.inputs.len() < 4 {
            continue;
        }
        let Some(bci) = n.bytecode_pc else {
            continue;
        };
        let ctrl = n.inputs[0];
        let arr = n.inputs[2];
        let idx = n.inputs[3];
        if !super::invariant_in(graph, arr, region, body)
            || anchor_arrays.contains(&arr)
            || matches!(
                graph.node_opt(arr).map(|an| &an.op),
                Some(Op::NewArray { .. } | Op::MultiNewArray { .. })
            )
        {
            continue;
        }
        let Some((m, _)) = graph.node_opt(idx).and_then(|ix| match ix.op {
            Op::And => {
                let a = ix.input_opt(0)?;
                let b = ix.input_opt(1)?;
                let mc = graph
                    .node_opt(a)
                    .and_then(|an| match an.op {
                        Op::Const(v) => Some(v),
                        _ => None,
                    })
                    .or_else(|| {
                        graph.node_opt(b).and_then(|bn| match bn.op {
                            Op::Const(v) => Some(v),
                            _ => None,
                        })
                    })?;
                Some((mc, ()))
            }
            _ => None,
        }) else {
            continue;
        };
        if m < 0 || m > i64::from(i32::MAX) {
            continue;
        }
        let proven_nn = is_proven_non_null_in_entry(graph, entry_pred, arr);
        let dom_back = ctrl == region || super::back_edges_dominated_by(graph, users, ctrl, back_ctrls);
        let pre_effect = only_reads || before_any_side_effect(graph, body, users, region, id, ctrl);
        // Only plant if the load runs on every iteration before any side effect
        // (so null check won't speculate over an untaken branch or past a store/call)
        // OR `arr` is already proven non-null (e.g. `static_final_non_null`) in a read-only loop.
        if !((dom_back && pre_effect) || (only_reads && proven_nn)) {
            continue;
        }
        if seen_arr_mask.insert((arr, m)) {
            candidates.push((arr, m, bci));
        }
    }

    let mut planted = 0usize;
    for (arr, m, _bci) in candidates {
        if !is_proven_non_null_in_entry(graph, entry_pred, arr) {
            let null_c = graph.add(Op::Const(0), IrType::Ref, vec![], None);
            let nn = graph.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![arr, null_c], None);
            let g_nn = graph.add(
                Op::Guard { bci: frame.bci },
                IrType::Void,
                vec![entry_pred, nn],
                Some(frame.bci),
            );
            let snap = super::entry_snapshot(graph, si, frame);
            graph.set_node_frame_snapshot(g_nn, snap);
            planted += 1;
        }
        if super::entry_mask_guard(graph, entry_pred, arr, m).is_some()
            || super::dominating_mask_guard(graph, entry_pred, arr, m).is_some()
        {
            continue;
        }
        let len = super::entry_length_of(graph, entry_pred, arr).unwrap_or_else(|| {
            let l = graph.add(
                Op::ArrayLength,
                IrType::Int,
                vec![entry_pred, mem, arr],
                Some(frame.bci),
            );
            let snap = super::entry_snapshot(graph, si, frame);
            graph.set_node_frame_snapshot(l, snap);
            l
        });
        let mc = graph.add(Op::Const(m), IrType::Int, vec![], None);
        let cmp = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![mc, len], None);
        let g_len = graph.add(
            Op::Guard { bci: frame.bci },
            IrType::Void,
            vec![entry_pred, cmp],
            Some(frame.bci),
        );
        let snap = super::entry_snapshot(graph, si, frame);
        graph.set_node_frame_snapshot(g_len, snap);
        planted += 1;
    }
    planted
}

/// Resolve the loop-entry `Memory` token from `region`'s `Memory` φ, or recover
/// the unique invariant `Memory` token when `mem_phi` was folded away.
pub(super) fn entry_memory_or_fallback(
    graph: &Graph,
    region: NodeId,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
) -> Option<NodeId> {
    if let Some(m) = super::loop_entry_memory(graph, region, entry_pred) {
        return Some(m);
    }
    let has_mem_phi = body.iter().any(|&id| {
        graph.node_opt(id).is_some_and(|n| {
            n.op == Op::Phi && n.ty == IrType::Memory && n.input_opt(0) == Some(region)
        })
    });
    if has_mem_phi {
        return None;
    }
    let mut mem_tokens: Vec<NodeId> = Vec::new();
    for &id in body {
        let Some(n) = graph.node_opt(id) else {
            continue;
        };
        for &inp in &n.inputs {
            if !body.contains(&inp)
                && graph.node_opt(inp).is_some_and(|mn| mn.ty == IrType::Memory)
                && !mem_tokens.contains(&inp)
            {
                mem_tokens.push(inp);
            }
        }
    }
    if mem_tokens.len() == 1 {
        return Some(mem_tokens[0]);
    }
    if mem_tokens.is_empty()
        && graph
            .node_opt(entry_pred)
            .is_some_and(|n| n.op == Op::Proj(0) && n.input_opt(0) == Some(graph.entry))
    {
        return graph.nodes.iter().enumerate().find_map(|(id, n)| {
            (n.op == Op::Proj(1)
                && n.ty == IrType::Memory
                && n.input_opt(0) == Some(graph.entry))
            .then_some(id as NodeId)
        });
    }
    None
}

#[derive(Clone, Copy)]
enum StringCallKind {
    HashCode { recv: NodeId },
    EqualsConst { recv: NodeId, const_id: NodeId },
}

impl StringCallKind {
    fn recv(self) -> NodeId {
        match self {
            Self::HashCode { recv } | Self::EqualsConst { recv, .. } => recv,
        }
    }
}

fn has_call_threw_user(graph: &Graph, users: &[Vec<NodeId>], id: NodeId) -> bool {
    users.get(id as usize).is_some_and(|us| {
        us.iter().any(|&u| {
            graph
                .node_opt(u)
                .is_some_and(|un| matches!(un.op, Op::CallThrew { .. }))
        })
    })
}

fn is_hoistable_const_string(
    graph: &Graph,
    users: &[Vec<NodeId>],
    region: NodeId,
    body: &FxHashSet<NodeId>,
    id: NodeId,
) -> bool {
    graph.node_opt(id).is_some_and(|n| {
        matches!(n.op, Op::ConstString { .. })
            && n.ty == IrType::Ref
            && n.inputs.len() == 2
            && !has_call_threw_user(graph, users, id)
            && (super::invariant_in(graph, id, region, body) || body.contains(&id))
    })
}

fn classify_string_call(
    graph: &Graph,
    users: &[Vec<NodeId>],
    region: NodeId,
    body: &FxHashSet<NodeId>,
    id: NodeId,
) -> Option<StringCallKind> {
    let n = graph.node_opt(id)?;
    let Op::Call { info_ptr } = n.op else {
        return None;
    };
    if info_ptr == 0 || n.ty != IrType::Int || has_call_threw_user(graph, users, id) {
        return None;
    }
    // SAFETY: a non-zero `info_ptr` on an `Op::Call` addresses a `JitInvokeInfo`
    // kept alive for the compile on the artifact (or leaked in unit tests).
    let info = unsafe { &*(info_ptr as *const crate::JitInvokeInfo) };
    if info.class_name != "java/lang/String" || !matches!(info.invoke_kind, 0 | 1) {
        return None;
    }
    match (info.method_name, info.descriptor, n.inputs.as_slice()) {
        ("hashCode", "()I", &[_, _, recv]) if super::invariant_in(graph, recv, region, body) => {
            Some(StringCallKind::HashCode { recv })
        }
        ("equals", "(Ljava/lang/Object;)Z", &[_, _, recv, arg])
            if super::invariant_in(graph, recv, region, body)
                && is_hoistable_const_string(graph, users, region, body, arg) =>
        {
            Some(StringCallKind::EqualsConst {
                recv,
                const_id: arg,
            })
        }
        _ => None,
    }
}

/// Hoist loop-invariant `String.hashCode()` and `String.equals(ConstString)` calls
/// out of loops whose receiver is invariant, planting a pre-header `Guard(recv != null)`
/// at `header_bci` first when `recv` is not already proven non-null so `calls == 0`
/// with `recv == null` deopts before invoking either call.
pub(in crate::ir_optimize) fn hoist_invariant_string_hash_and_equals(
    graph: &mut Graph,
    despec: &crate::deopt::DespecRegistry,
    method_key: &str,
    osr_route: bool,
) -> usize {
    use crate::deopt::{chain_predicate_withdrawn, predicate_withdrawn, PredicateKind};
    use rustc_hash::FxHashMap;

    if !super::trap_free_preheader_enabled() || graph.safepoints.is_empty() {
        return 0;
    }
    let is_osr = osr_route || graph.osr_compile;
    let mut left_frames: Vec<u32> = Vec::new();
    let mut hoisted = 0usize;

    for (region, entry_pred, back_ctrls) in super::super::loop_headers(graph) {
        let Some(entry_slot) = graph
            .node_opt(region)
            .filter(|r| matches!(r.op, Op::Region | Op::Merge))
            .and_then(|r| r.inputs.iter().position(|&p| p == entry_pred))
        else {
            continue;
        };
        if entry_pred == NO_NODE {
            continue;
        }
        let users = super::super::build_users(graph);
        let body = super::super::loop_body_with(graph, &users, region, entry_pred, &back_ctrls);
        if body.contains(&entry_pred) {
            continue;
        }
        let spliced_header = crate::ir_optimize::redundant_loads_pass::header_is_spliced(graph, region);
        if is_osr
            && if spliced_header {
                !super::super::spliced_loop_entered_only_through_its_pre_header(
                    graph, region, &body,
                )
            } else {
                !super::super::loop_entered_only_through_its_pre_header(
                    graph, region, entry_pred, &body,
                )
            }
        {
            continue;
        }
        let Some(pre_mem) = entry_memory_or_fallback(graph, region, entry_pred, &body) else {
            continue;
        };
        let mem_phi = users.get(region as usize).and_then(|us| {
            us.iter().copied().find(|&u| {
                graph.node_opt(u).is_some_and(|n| {
                    n.op == Op::Phi
                        && n.ty == IrType::Memory
                        && n.input_opt(0) == Some(region)
                        && n.input_opt(1 + entry_slot) == Some(pre_mem)
                })
            })
        });

        let mut cands: Vec<(NodeId, StringCallKind)> = body
            .iter()
            .copied()
            .filter_map(|id| classify_string_call(graph, &users, region, &body, id).map(|k| (id, k)))
            .collect();
        if cands.is_empty() {
            continue;
        }
        cands.sort_unstable_by_key(|&(id, _)| id);

        let entry_frame = if spliced_header {
            crate::ir_optimize::redundant_loads_pass::loop_entry_chain_frame(
                graph,
                region,
                entry_slot + 1,
                &body,
            )
        } else {
            super::super::loop_entry_frame(graph, region, entry_slot + 1, &body)
        };
        let Some((hb, frame)) = entry_frame else {
            continue;
        };

        let null_base_withdrawn = match frame.splice_scope.as_deref() {
            Some(chain) => match (chain.scopes.first(), chain.scopes.last()) {
                (Some(inner), Some(outer)) => chain_predicate_withdrawn(
                    despec,
                    method_key,
                    outer.bci,
                    &inner.method_key,
                    inner.bci,
                    PredicateKind::NullBase,
                ),
                _ => true,
            },
            None => u32::try_from(hb).ok().is_none_or(|bci32| {
                predicate_withdrawn(despec, method_key, bci32, PredicateKind::NullBase)
            }),
        };
        let preheader_traps =
            super::super::redundant_loads_pass::preheader_traps_block_entry_predicate(
                graph, entry_pred, hb,
            );

        let mut si: Option<u32> = None;
        let mut admitted_recvs: FxHashSet<NodeId> = FxHashSet::default();
        let mut rejected_recvs: FxHashSet<NodeId> = FxHashSet::default();
        let mut null_const: Option<NodeId> = None;

        // Plant all needed `Guard(recv != null)` nodes before creating any hoisted
        // `ConstString` / `Call` nodes so `NodeId` order keeps guards first in `entry_pred`.
        for &(_, kind) in &cands {
            let recv = kind.recv();
            if admitted_recvs.contains(&recv) || rejected_recvs.contains(&recv) {
                continue;
            }
            let proven_non_null = is_proven_non_null_in_entry(graph, entry_pred, recv)
                || crate::ir_optimize::redundant_loads_pass::late_base_non_null(
                    graph,
                    recv,
                    entry_pred,
                )
                || matches!(
                    graph.node_opt(recv).map(|n| &n.op),
                    Some(Op::ConstString { .. } | Op::ConstClass { .. })
                );
            if proven_non_null {
                admitted_recvs.insert(recv);
                continue;
            }
            if null_base_withdrawn || preheader_traps {
                rejected_recvs.insert(recv);
                continue;
            }
            let null =
                *null_const.get_or_insert_with(|| graph.add(Op::Const(0), IrType::Ref, vec![], None));
            let ne = graph.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null], None);
            let before_guard = graph.nodes.len();
            let guard = graph.add(
                Op::Guard { bci: hb },
                IrType::Void,
                vec![entry_pred, ne],
                Some(hb),
            );
            let idx = super::entry_snapshot(graph, &mut si, &frame);
            if !graph.set_node_frame_snapshot(guard, idx) {
                graph.kill(guard);
                graph.kill(ne);
                rejected_recvs.insert(recv);
                continue;
            }
            if spliced_header {
                graph
                    .chain_predicate_guards
                    .push((guard, PredicateKind::NullBase as u8));
            } else {
                super::super::tag_predicate_guards(graph, before_guard, PredicateKind::NullBase);
            }
            admitted_recvs.insert(recv);
        }

        let mut mem_tail = pre_mem;
        let mut hoisted_hashes: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        let mut hoisted_consts: FxHashMap<NodeId, NodeId> = FxHashMap::default();

        for (call_id, kind) in cands {
            if !admitted_recvs.contains(&kind.recv()) {
                continue;
            }
            let Some(call_op) = graph.node_opt(call_id).map(|n| n.op.clone()) else {
                continue;
            };
            match kind {
                StringCallKind::HashCode { recv } => {
                    if let Some(&pre_hc) = hoisted_hashes.get(&recv) {
                        let Some(call_in_mem) =
                            graph.node_opt(call_id).and_then(|n| n.input_opt(1))
                        else {
                            continue;
                        };
                        super::rewire_memory_and_retire(
                            graph,
                            call_id,
                            call_in_mem,
                            pre_hc,
                            &mut left_frames,
                        );
                        hoisted += 1;
                        continue;
                    }
                    let idx = super::entry_snapshot(graph, &mut si, &frame);
                    let pre_hc = graph.add(
                        call_op,
                        IrType::Int,
                        vec![entry_pred, mem_tail, recv],
                        Some(hb),
                    );
                    if !graph.set_node_frame_snapshot(pre_hc, idx) {
                        graph.kill(pre_hc);
                        continue;
                    }
                    mem_tail = pre_hc;
                    let Some(call_in_mem) = graph.node_opt(call_id).and_then(|n| n.input_opt(1))
                    else {
                        continue;
                    };
                    super::rewire_memory_and_retire(
                        graph,
                        call_id,
                        call_in_mem,
                        pre_hc,
                        &mut left_frames,
                    );
                    hoisted_hashes.insert(recv, pre_hc);
                    hoisted += 1;
                }
                StringCallKind::EqualsConst { recv, const_id } => {
                    let pre_arg = if !body.contains(&const_id) {
                        const_id
                    } else if let Some(&existing) = hoisted_consts.get(&const_id) {
                        existing
                    } else {
                        let Some((c_op, c_in_mem)) = graph
                            .node_opt(const_id)
                            .and_then(|n| Some((n.op.clone(), n.input_opt(1)?)))
                        else {
                            continue;
                        };
                        let idx = super::entry_snapshot(graph, &mut si, &frame);
                        let pre_c = graph.add(
                            c_op,
                            IrType::Ref,
                            vec![entry_pred, mem_tail],
                            Some(hb),
                        );
                        if !graph.set_node_frame_snapshot(pre_c, idx) {
                            graph.kill(pre_c);
                            continue;
                        }
                        mem_tail = pre_c;
                        super::rewire_memory_and_retire(
                            graph,
                            const_id,
                            c_in_mem,
                            pre_c,
                            &mut left_frames,
                        );
                        hoisted_consts.insert(const_id, pre_c);
                        pre_c
                    };
                    let idx = super::entry_snapshot(graph, &mut si, &frame);
                    let pre_eq = graph.add(
                        call_op,
                        IrType::Int,
                        vec![entry_pred, mem_tail, recv, pre_arg],
                        Some(hb),
                    );
                    if !graph.set_node_frame_snapshot(pre_eq, idx) {
                        graph.kill(pre_eq);
                        continue;
                    }
                    mem_tail = pre_eq;
                    // Re-read `call_id`'s memory input after `rewire_memory_and_retire(const_id, ...)`
                    // because `call_id` may directly consume `const_id` as its memory edge.
                    let Some(call_in_mem) = graph.node_opt(call_id).and_then(|n| n.input_opt(1))
                    else {
                        continue;
                    };
                    super::rewire_memory_and_retire(
                        graph,
                        call_id,
                        call_in_mem,
                        pre_eq,
                        &mut left_frames,
                    );
                    hoisted += 1;
                }
            }
        }

        if mem_tail != pre_mem {
            if let Some(mp) = mem_phi {
                let _ = graph.set_input(mp, 1 + entry_slot, mem_tail);
            }
        }
    }

    super::clean_orphaned_frames(graph, &left_frames);
    hoisted
}
