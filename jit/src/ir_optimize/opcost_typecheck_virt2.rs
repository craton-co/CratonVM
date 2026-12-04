// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! CFG-body main/post loop unrolling, constant-masked index folding, and
//! sound pre-header array load hoisting for polymorphic/type-test loops.
//!
//! Single-block counted loops (`region -> if -> {back_ctrl, exit_ctrl}`) are
//! unrolled by [`super::unroll_pure_body_enabled`], and constant-trip CFG loops
//! by [`super::cfg_unroll`]. Runtime-bound counted loops whose bodies branch
//! internally (e.g., polymorphic dispatch diamonds `TWO[i & 1].m()` or
//! `instanceof`/`checkcast` over `FOUR[i & 3]`) stay 1x unrolled in both passes.
//!
//! When such a loop has a single-entry, single-latch acyclic CFG body with no
//! heap writes, calls, or allocations, we unroll it in main/post form by a
//! factor matching its power-of-2 index mask (`(iv + k) & m`), fold each copy's
//! masked index to a constant `0..=m`, and hoist invariant non-trapping
//! constant-index `ArrayLoad`s into the main loop's pre-header `into_main`.

use rustc_hash::{FxHashMap, FxHashSet};

use super::mask_predicate::mask_guards_with_nodes;
use super::unroll_pure_body_enabled::{install_copy_frames, plan_copy_frames_in};
use super::{
    anchored_at, build_users, const_i64, control_dominates, is_loop_invariant,
    lcmp_operands_of_zero_test, loop_body_with, loop_headers, main_post_long_iv_enabled,
    main_post_unroll_enabled, unroll_enabled,
};
use crate::ir::{
    exception_edge_anchors, CmpOp, Graph, IrType, MemKind, Node, NodeId, Op, SafepointSlotKind,
    SafepointSnapshot, SbVirtualPart, NO_NODE,
};
use crate::ir_check_elim::const_mask_of;

const MAX_CFG_MAIN_POST_BODY_NODES: usize = 800;
const MAX_MASK_UNROLL_FACTOR: usize = 8;
const MAX_MAIN_UNSWITCH_BODY_NODES: usize = 256;
const MAX_MAIN_UNSWITCH_CONDS: usize = 2;

struct CfgBodyPlan {
    region: NodeId,
    entry_pred: NodeId,
    back_ctrl: NodeId,
    if_node: NodeId,
    stay_ctrl: NodeId,
    iv: NodeId,
    iv_init: Option<i64>,
    iv_ty: IrType,
    n: NodeId,
    s: i64,
    factor: usize,
    carried: Vec<NodeId>,
    order: Vec<NodeId>,
    body_ctrl: FxHashSet<NodeId>,
    all_variant: FxHashSet<NodeId>,
    needs_frames: bool,
}

/// Unroll eligible runtime-bound counted loops with internal forward-CFG
/// diamond bodies in main/post form, folding constant-masked induction
/// indices `(iv + k) & m` and hoisting non-trapping invariant `ArrayLoad`s
/// into the main loop's pre-entry `into_main` block.
pub(crate) fn unroll_cfg_main_post_loops(graph: &mut Graph) -> bool {
    if !unroll_enabled() || !main_post_unroll_enabled() {
        return false;
    }
    graph.cfg_main_post_unroll_attempted = true;
    let mut changed = false;
    // Iterate to a fixed point bounded by original header count so newly created
    // `main`/`join` merges are never re-processed.
    let initial_headers = loop_headers(graph);
    let all_header_set: FxHashSet<NodeId> = initial_headers.iter().map(|&(r, _, _)| r).collect();
    // A loop the vector pre-loop admits stays whole, as `unroll_in` leaves
    // it: split here, the pre-loop lands on the post loop's entry after the
    // scalar main loop has run the trip count (CMCE `pk_gen`'s
    // `a[c] ^= b[c] & m` rows ran scalar with bounds checks).
    let vector: Vec<NodeId> = if super::unroll_pure_body_enabled::unroll_yields_to_vector_enabled()
        && graph.nodes.iter().any(|n| matches!(n.op, Op::ArrayLoad(_)))
    {
        crate::ir_vector_loop::vector_loop_headers(graph)
    } else {
        Vec::new()
    };
    for (region, entry_pred, back_ctrls) in initial_headers {
        if back_ctrls.len() != 1
            || vector.contains(&region)
            || graph.partially_unrolled_headers.contains(&region)
            || graph.nodes.get(region as usize).is_none_or(|n| n.op == Op::Dead)
        {
            continue;
        }
        let back_ctrl = back_ctrls[0];
        let Some(plan) = analyze_cfg_loop(graph, region, entry_pred, back_ctrl, &all_header_set)
        else {
            continue;
        };
        if apply_cfg_main_post(graph, plan) {
            changed = true;
        }
    }
    changed
}

fn analyze_cfg_loop(
    graph: &Graph,
    region: NodeId,
    entry_pred: NodeId,
    back_ctrl: NodeId,
    all_headers: &FxHashSet<NodeId>,
) -> Option<CfgBodyPlan> {
    let rin = graph.nodes[region as usize].inputs.as_slice();
    if rin.len() != 2 || rin[0] != entry_pred || rin[1] != back_ctrl {
        return None;
    }
    if entry_pred == NO_NODE || entry_pred == back_ctrl {
        return None;
    }

    let users = build_users(graph);
    let region_ctrl_users: Vec<NodeId> = users[region as usize]
        .iter()
        .copied()
        .filter(|&u| graph.nodes[u as usize].op.is_control())
        .collect();
    if region_ctrl_users.len() != 1 {
        return None;
    }
    let if_node = region_ctrl_users[0];
    if graph.nodes[if_node as usize].op != Op::If {
        return None;
    }
    let if_projs: Vec<NodeId> = users[if_node as usize]
        .iter()
        .copied()
        .filter(|&u| matches!(graph.nodes[u as usize].op, Op::Proj(w) if w <= 1))
        .collect();
    if if_projs.len() != 2 || users[if_node as usize].len() != 2 {
        return None;
    }

    // Determine which projection stays inside the loop and reaches `back_ctrl`.
    let (stay_ctrl, body_ctrl) = if let Some(b) = collect_sese_body_ctrl(
        graph,
        &users,
        region,
        back_ctrl,
        if_projs[0],
        if_projs[1],
        all_headers,
    ) {
        (if_projs[0], b)
    } else if let Some(b) = collect_sese_body_ctrl(
        graph,
        &users,
        region,
        back_ctrl,
        if_projs[1],
        if_projs[0],
        all_headers,
    ) {
        (if_projs[1], b)
    } else {
        return None;
    };

    // Determine unroll factor: either a single-block counted alloc loop (`2x`),
    // or a CFG diamond loop based on its power-of-2 constant masks.
    let single_block = stay_ctrl == back_ctrl;
    if single_block
        && (graph
            .nodes
            .iter()
            .any(|n| matches!(n.op, Op::OsrMemory))
            || !graph.catch_arm_sites.is_empty())
    {
        return None;
    }

    let carried: Vec<NodeId> = anchored_at(graph, region)
        .into_iter()
        .filter(|&id| {
            let n = &graph.nodes[id as usize];
            n.op == Op::Phi && n.inputs.first().copied() == Some(region)
        })
        .collect();
    if carried.is_empty()
        || carried
            .iter()
            .any(|&p| graph.nodes[p as usize].inputs.len() != 3)
    {
        return None;
    }

    // Extract `(iv, n, iv_ty, s)` from header `if_node` test.
    let back_which = match graph.nodes[stay_ctrl as usize].op {
        Op::Proj(w) if w <= 1 => w,
        _ => return None,
    };
    let cond = graph.nodes[if_node as usize].inputs[1];
    let Op::Cmp(op) = graph.node_opt(cond)?.op else {
        return None;
    };
    let &[l_raw, r_raw] = graph.nodes[cond as usize].inputs.as_slice() else {
        return None;
    };
    let long_iv = main_post_long_iv_enabled();
    let (l, r) = if long_iv {
        lcmp_operands_of_zero_test(graph, l_raw, r_raw).map_or((l_raw, r_raw), |[a, b]| (a, b))
    } else {
        (l_raw, r_raw)
    };
    let stay_holds = back_which == 0;
    let (iv, n) = match (op, stay_holds) {
        (CmpOp::Lt, true) | (CmpOp::Ge, false) => (l, r),
        (CmpOp::Gt, true) | (CmpOp::Le, false) => (r, l),
        _ => return None,
    };
    let iv_ty = graph.node_opt(iv)?.ty;
    let wide = long_iv && iv_ty == IrType::Long;
    if !carried.contains(&iv) || (iv_ty != IrType::Int && !wide) {
        return None;
    }
    let iv_ty = if wide { IrType::Long } else { IrType::Int };
    let next = graph.nodes[iv as usize].inputs[2];
    let stride = match graph.node_opt(next) {
        Some(nn) if nn.op == Op::Add && nn.inputs.len() == 2 => {
            if nn.inputs[0] == iv {
                const_i64(graph, nn.inputs[1])
            } else if nn.inputs[1] == iv {
                const_i64(graph, nn.inputs[0])
            } else {
                None
            }
        }
        _ => None,
    };
    let s = stride.map(|v| if wide { v } else { i64::from(v as i32) })?;
    if !(1..=64).contains(&s) {
        return None;
    }
    let iv_init = const_i64(graph, graph.nodes[iv as usize].inputs[1]).map(|v| {
        if wide {
            v
        } else {
            i64::from(v as i32)
        }
    });

    // Collect body nodes (`body_ctrl \ {stay_ctrl}` + pinned data/phis + variant pure uses).
    let mut to_clone: FxHashSet<NodeId> = body_ctrl
        .iter()
        .copied()
        .filter(|&c| c != stay_ctrl)
        .collect();

    // Any node anchored on `body_ctrl` or `region` (except `if_node` and `carried` phis).
    let edge_anchors: FxHashSet<NodeId> = exception_edge_anchors(graph).into_iter().collect();
    for id in 0..graph.nodes.len() {
        let nid = id as NodeId;
        let nd = &graph.nodes[id];
        if nd.op == Op::Dead || nd.op.is_control() {
            continue;
        }
        if carried.contains(&nid) {
            continue;
        }
        let ctrl_pinned = if is_pinned_op(&nd.op, nd.inputs.len()) {
            nd.inputs.first().copied().unwrap_or(NO_NODE)
        } else {
            NO_NODE
        };
        if ctrl_pinned != NO_NODE && body_ctrl.contains(&ctrl_pinned) {
            to_clone.insert(nid);
        } else if ctrl_pinned == region || ctrl_pinned == if_node {
            // Unexpected control-pinned side-effect directly on the loop header.
            return None;
        }
    }

    // Forward closure from `carried` phis and `to_clone` across data users, stopping
    // outside the loop (never stepping through `carried` phis or non-body `Merge` phis).
    let mut work: Vec<NodeId> = carried.iter().copied().chain(to_clone.iter().copied()).collect();
    let mut variant: FxHashSet<NodeId> = work.iter().copied().collect();
    while let Some(cur) = work.pop() {
        for &u in &users[cur as usize] {
            if variant.contains(&u) {
                continue;
            }
            let un = &graph.nodes[u as usize];
            if un.op == Op::Dead || un.op.is_control() {
                continue;
            }
            if un.op == Op::Phi {
                let phi_ctrl = un.inputs.first().copied().unwrap_or(NO_NODE);
                if !body_ctrl.contains(&phi_ctrl) {
                    continue;
                }
            }
            if let Some(shape) = un.op.memory_shape() {
                if un.inputs.len() >= shape.min_full_arity {
                    let ctrl = un.inputs.first().copied().unwrap_or(NO_NODE);
                    if !body_ctrl.contains(&ctrl) {
                        continue;
                    }
                }
            } else if matches!(un.op, Op::Guard { .. }) {
                let ctrl = un.inputs.first().copied().unwrap_or(NO_NODE);
                if !body_ctrl.contains(&ctrl) {
                    continue;
                }
            }
            // Do not drag nodes anchored/used only at loop exit (e.g., `if_node` cond).
            if u == cond || u == if_node {
                continue;
            }
            variant.insert(u);
            to_clone.insert(u);
            work.push(u);
        }
    }
    if variant.contains(&n) {
        return None;
    }

    // Include `cond` and any pure users of `cond` in `all_variant` so frame-plan
    // validation rejects snapshots naming loop-variant values omitted from `to_clone`.
    let mut all_variant = variant.clone();
    if all_variant.insert(cond) {
        let mut cwork = vec![cond];
        while let Some(cur) = cwork.pop() {
            for &u in &users[cur as usize] {
                let un = &graph.nodes[u as usize];
                if un.op == Op::Dead || un.op.is_control() || un.op == Op::Phi {
                    continue;
                }
                if all_variant.insert(u) {
                    cwork.push(u);
                }
            }
        }
    }

    // Restrict `to_clone` to nodes actually needed by `body_ctrl`, `carried` back-edges,
    // or other `to_clone` nodes, and ensure no cloned value escapes the loop without
    // passing through a carried phi.
    let single_block_kind = if single_block {
        if !matches!((op, stay_holds), (CmpOp::Lt, true) | (CmpOp::Ge, false)) {
            return None;
        }
        Some(eligible_counted_alloc_single_block(
            graph,
            &to_clone,
            &edge_anchors,
            s,
        )?)
    } else {
        None
    };
    for &id in &to_clone {
        let nd = &graph.nodes[id as usize];
        if !single_block && !cfg_body_node_clonable(graph, id, nd, &body_ctrl, &edge_anchors) {
            return None;
        }
        // Check that no user outside `to_clone` (other than `carried` phi back-edge slots)
        // consumes a cloned body value directly.
        for &u in &users[id as usize] {
            if to_clone.contains(&u) {
                continue;
            }
            if u == region && id == back_ctrl {
                continue;
            }
            if carried.contains(&u) && graph.nodes[u as usize].inputs[2] == id {
                continue;
            }
            return None;
        }
    }

    let order = topo_sort_clone_set(graph, &to_clone)?;

    let factor = if let Some(has_alloc) = single_block_kind {
        if has_alloc {
            if order.len() <= 8 {
                8
            } else if order.len() <= 12 {
                4
            } else {
                2
            }
        } else {
            4
        }
    } else {
        // Determine unroll factor from power-of-2 constant masks `(x & m)` inside the body.
        let mut max_pow2_mod = 0usize;
        for &id in &order {
            if let Some(m) = const_mask_of(graph, id) {
                if m > 0 && (m & (m + 1)) == 0 && (m + 1) <= 8 {
                    max_pow2_mod = max_pow2_mod.max((m + 1) as usize);
                }
            }
        }
        if max_pow2_mod >= 2 {
            let target = if max_pow2_mod == 2 { 4 } else { max_pow2_mod };
            let capped = target.min(MAX_MASK_UNROLL_FACTOR);
            if order.len() * capped <= MAX_CFG_MAIN_POST_BODY_NODES {
                capped
            } else if capped == 8 && order.len() * 4 <= MAX_CFG_MAIN_POST_BODY_NODES {
                4
            } else if order.len() * 2 <= MAX_CFG_MAIN_POST_BODY_NODES {
                2
            } else {
                return None;
            }
        } else if order.len() <= 24 {
            4
        } else if order.len() <= 40 {
            2
        } else {
            return None;
        }
    };

    if factor < 2 || order.len() * factor > MAX_CFG_MAIN_POST_BODY_NODES {
        return None;
    }

    let needs_frames = order.iter().any(|&c| {
        let nd = &graph.nodes[c as usize];
        nd.bytecode_pc.is_some() || !crate::ir_lower::node_cannot_deopt(graph, nd)
    });

    Some(CfgBodyPlan {
        region,
        entry_pred,
        back_ctrl,
        if_node,
        stay_ctrl,
        iv,
        iv_init,
        iv_ty,
        n,
        s,
        factor,
        carried,
        order,
        body_ctrl,
        all_variant,
        needs_frames,
    })
}

fn eligible_counted_alloc_single_block(
    graph: &Graph,
    to_clone: &FxHashSet<NodeId>,
    edge_anchors: &FxHashSet<NodeId>,
    stride: i64,
) -> Option<bool> {
    if stride != 1 || to_clone.len() > 20 || to_clone.is_empty() {
        return None;
    }
    let mut has_alloc = false;
    let mut has_store = false;
    for &id in to_clone {
        let nd = &graph.nodes[id as usize];
        if nd.is_volatile_access() || edge_anchors.contains(&id) {
            return None;
        }
        match nd.op {
            Op::New { .. } => {
                has_alloc = true;
            }
            Op::NewArray { .. } => {
                let const_ok = nd
                    .inputs
                    .get(2)
                    .and_then(|&ln| const_i64(graph, ln))
                    .is_some_and(|v| (0..=i64::from(i32::MAX)).contains(&v));
                if !const_ok {
                    return None;
                }
                has_alloc = true;
            }
            Op::Store(_) | Op::ArrayStore(_) => {
                has_store = true;
            }
            Op::ArrayLoad(_)
            | Op::Add
            | Op::Sub
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Const(_)
            | Op::I2L
            | Op::L2I
            | Op::Cmp(_)
            | Op::Guard { .. } => {}
            _ => return None,
        }
    }
    if has_alloc && to_clone.len() > 16 {
        return None;
    }
    if has_alloc {
        Some(true)
    } else if has_store {
        Some(false)
    } else {
        None
    }
}

fn is_pinned_op(op: &Op, arity: usize) -> bool {
    if matches!(op, Op::Phi | Op::Guard { .. }) {
        return true;
    }
    op.memory_shape()
        .is_some_and(|shape| arity >= shape.min_full_arity)
}

fn collect_sese_body_ctrl(
    graph: &Graph,
    users: &[Vec<NodeId>],
    region: NodeId,
    back_ctrl: NodeId,
    start_ctrl: NodeId,
    other_proj: NodeId,
    all_headers: &FxHashSet<NodeId>,
) -> Option<FxHashSet<NodeId>> {
    let mut body: FxHashSet<NodeId> = FxHashSet::default();
    let mut stack = vec![start_ctrl];
    while let Some(c) = stack.pop() {
        if !body.insert(c) {
            continue;
        }
        if c == region || c == other_proj || (all_headers.contains(&c) && c != region) {
            return None;
        }
        if matches!(
            graph.nodes[c as usize].op,
            Op::Return | Op::Throw | Op::Region | Op::Start
        ) {
            return None;
        }
        if c == back_ctrl {
            let back_users: Vec<NodeId> = users[c as usize]
                .iter()
                .copied()
                .filter(|&u| graph.nodes[u as usize].op.is_control())
                .collect();
            if back_users != [region] {
                return None;
            }
            continue;
        }
        let mut has_ctrl_succ = false;
        for &u in &users[c as usize] {
            if graph.nodes[u as usize].op.is_control() {
                has_ctrl_succ = true;
                stack.push(u);
            }
        }
        if !has_ctrl_succ {
            return None;
        }
    }
    if !body.contains(&back_ctrl) {
        return None;
    }
    // Every internal Merge in `body` must take all its control predecessors from `body`.
    for &c in &body {
        if c == start_ctrl {
            continue;
        }
        if graph.nodes[c as usize].op == Op::Merge {
            for &pred in &graph.nodes[c as usize].inputs {
                if !body.contains(&pred) {
                    return None;
                }
            }
        }
    }
    Some(body)
}

fn cfg_body_node_clonable(
    graph: &Graph,
    id: NodeId,
    nd: &Node,
    body_ctrl: &FxHashSet<NodeId>,
    edge_anchors: &FxHashSet<NodeId>,
) -> bool {
    if body_ctrl.contains(&id) {
        return matches!(nd.op, Op::If | Op::Proj(_) | Op::Merge);
    }
    if nd.op == Op::Phi {
        return nd.inputs.first().is_some_and(|c| body_ctrl.contains(c));
    }
    if nd.op.is_pure() || (nd.inputs.len() == 2 && crate::ir_lower::int_division_cannot_trap(graph, nd))
    {
        return true;
    }
    if nd.is_volatile_access() || edge_anchors.contains(&id) {
        return false;
    }
    matches!(
        nd.op,
        Op::Load(_)
            | Op::ArrayLoad(_)
            | Op::ArrayLength
            | Op::InstanceOf { .. }
            | Op::CheckCast { .. }
            | Op::KeepAlive
            | Op::Guard { .. }
            | Op::ClassWordOf
            | Op::ExactClassIs { .. }
            | Op::ClassInitTest { .. }
    ) || matches!(nd.op, Op::Unbox { op: uop, .. } if uop.is_load())
        || prim_store_cannot_trap(graph, nd)
}

fn prim_store_cannot_trap(graph: &Graph, nd: &Node) -> bool {
    if nd.is_volatile_access() {
        return false;
    }
    match nd.op {
        Op::Store(kind) if kind != MemKind::Ref && nd.inputs.len() >= 5 => {
            crate::ir_lower::store_cannot_deopt(graph, nd)
        }
        Op::ArrayStore(kind) if kind != MemKind::Ref && nd.inputs.len() >= 5 => {
            if crate::ir_lower::const_array_bounds_proven(graph, nd) {
                return true;
            }
            let Some(arr_len) = graph
                .node_opt(nd.inputs[2])
                .filter(|an| matches!(an.op, Op::NewArray { .. }))
                .and_then(|an| an.input_opt(2))
                .and_then(|ln| const_i64(graph, ln))
                .filter(|&l| l > 0)
            else {
                return false;
            };
            let idx = nd.inputs[3];
            const_mask_of(graph, idx).is_some_and(|m| m >= 0 && m < arr_len)
                || const_i64(graph, idx).is_some_and(|c| (0..arr_len).contains(&c))
        }
        _ => false,
    }
}

/// Deterministic 3-color post-order DFS over `clone_set` starting from sorted
/// `NodeId`s. Matches `ir_schedule::topo_sort_block` so intra-block `Guard`,
/// `Load`, `Store`, and `Unbox` nodes preserve their relative `NodeId` order
/// even when an earlier impure node reads a higher-`NodeId` pure expression.
pub(super) fn topo_sort_clone_set(
    graph: &Graph,
    clone_set: &FxHashSet<NodeId>,
) -> Option<Vec<NodeId>> {
    let mut roots: Vec<NodeId> = clone_set.iter().copied().collect();
    roots.sort_unstable();
    let mut order: Vec<NodeId> = Vec::with_capacity(roots.len());
    let mut state: FxHashMap<NodeId, u8> =
        FxHashMap::with_capacity_and_hasher(roots.len(), Default::default());
    let mut stack: Vec<(NodeId, usize)> = Vec::new();

    for root in roots {
        match state.get(&root).copied().unwrap_or(0) {
            2 => continue,
            1 => return None,
            _ => {}
        }
        state.insert(root, 1);
        stack.push((root, 0));
        while let Some(top) = stack.last_mut() {
            let (node, idx) = *top;
            let nd = graph.node_opt(node)?;
            if idx < nd.inputs.len() {
                let inp = nd.inputs[idx];
                top.1 = idx + 1;
                if inp != NO_NODE && clone_set.contains(&inp) {
                    match state.get(&inp).copied().unwrap_or(0) {
                        0 => {
                            state.insert(inp, 1);
                            stack.push((inp, 0));
                        }
                        1 => return None,
                        _ => {}
                    }
                }
            } else {
                state.insert(node, 2);
                order.push(node);
                stack.pop();
            }
        }
    }
    (order.len() == clone_set.len()).then_some(order)
}

fn apply_cfg_main_post(graph: &mut Graph, plan: CfgBodyPlan) -> bool {
    let CfgBodyPlan {
        region,
        entry_pred,
        back_ctrl,
        if_node,
        stay_ctrl,
        iv,
        iv_init,
        iv_ty,
        n,
        s,
        factor,
        carried,
        order,
        body_ctrl,
        all_variant,
        needs_frames,
    } = plan;

    let frames: Option<Vec<(u32, SafepointSnapshot)>> = if needs_frames {
        let to_clone_set: FxHashSet<NodeId> = order.iter().copied().collect();
        let carried_set: FxHashSet<NodeId> = carried.iter().copied().collect();
        let mut in_loop_set = to_clone_set.clone();
        in_loop_set.insert(region);
        in_loop_set.insert(if_node);
        in_loop_set.insert(stay_ctrl);
        in_loop_set.extend(body_ctrl.iter().copied());
        in_loop_set.extend(all_variant.iter().copied());
        in_loop_set.extend(carried.iter().copied());
        let Ok(fp) = plan_copy_frames_in(graph, &to_clone_set, Some(&in_loop_set)) else {
            return false;
        };
        let stale = fp.iter().any(|(_, sp)| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .copied()
                .chain(sp.sb_virtual_nodes())
                .any(|v| {
                    v != NO_NODE
                        && all_variant.contains(&v)
                        && !to_clone_set.contains(&v)
                        && !carried_set.contains(&v)
                })
        });
        if stale {
            return false;
        }
        Some(fp)
    } else {
        None
    };

    if let Some(ref fp) = frames {
        let identity = FxHashMap::default();
        install_copy_frames(graph, fp, &identity, &order, true);
    }

    let iv_init_node = graph.nodes[iv as usize].inputs[1];
    let d = (factor as i64) * s - 1;
    let dc = graph.add(Op::Const(d), iv_ty, vec![], None);
    let lim = graph.add(Op::Sub, iv_ty, vec![n, dc], None);
    let no_underflow = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![lim, n], None);
    let has_trip = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv_init_node, lim], None);
    let ok = graph.add(Op::And, IrType::Int, vec![no_underflow, has_trip], None);
    let if_pre = graph.add(Op::If, IrType::Control, vec![entry_pred, ok], None);
    let into_main = graph.add(Op::Proj(0), IrType::Control, vec![if_pre], None);
    let skip_main = graph.add(Op::Proj(1), IrType::Control, vec![if_pre], None);

    let main = graph.add(Op::Merge, IrType::Control, vec![into_main], None);
    let main_phis: Vec<NodeId> = carried
        .iter()
        .map(|&p| {
            let ty = graph.nodes[p as usize].ty;
            let init = graph.nodes[p as usize].inputs[1];
            graph.add(Op::Phi, ty, vec![main, init], None)
        })
        .collect();
    let iv_pos = carried.iter().position(|&p| p == iv).unwrap_or(0);
    let iv_main = main_phis[iv_pos];
    let main_cond = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv_main, lim], None);
    let main_if = graph.add(Op::If, IrType::Control, vec![main, main_cond], None);
    let main_stay = graph.add(Op::Proj(0), IrType::Control, vec![main_if], None);
    let main_exit = graph.add(Op::Proj(1), IrType::Control, vec![main_if], None);

    let back_val: Vec<NodeId> = carried
        .iter()
        .map(|&p| graph.nodes[p as usize].inputs[2])
        .collect();
    let has_mem_writes = order.iter().any(|&c| {
        matches!(
            graph.nodes[c as usize].op,
            Op::Store(_) | Op::ArrayStore(_) | Op::New { .. } | Op::NewArray { .. }
        )
    });
    let main_phi_set: FxHashSet<NodeId> = main_phis.iter().copied().collect();
    let mut main_mem_init: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    if !has_mem_writes {
        for (&p, &mp) in carried.iter().zip(main_phis.iter()) {
            if graph.nodes[p as usize].ty == IrType::Memory {
                main_mem_init.insert(mp, graph.nodes[p as usize].inputs[1]);
            }
        }
    }

    let mut cur: Vec<NodeId> = main_phis.clone();
    let mut cur_ctrl = main_stay;
    let mut cloned_array_loads: Vec<NodeId> = Vec::new();
    let mut cloned_in_order: Vec<NodeId> = Vec::new();
    let mut uncond_spine: FxHashSet<NodeId> = FxHashSet::default();
    uncond_spine.insert(main_stay);
    let mut all_main_nodes: FxHashSet<NodeId> = main_phi_set.clone();

    for k in 0..factor {
        let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        subst.insert(stay_ctrl, cur_ctrl);
        subst.insert(region, cur_ctrl);
        subst.insert(if_node, cur_ctrl);
        for (&p, &v) in carried.iter().zip(cur.iter()) {
            subst.insert(p, v);
        }

        let mut iv_exprs: FxHashMap<NodeId, i64> = FxHashMap::default();
        iv_exprs.insert(iv_main, 0);
        if k > 0 {
            iv_exprs.insert(cur[iv_pos], (k as i64) * s);
        }

        let mut iter_clones: Vec<NodeId> = Vec::with_capacity(order.len());
        for &node in &order {
            let (op, ty, pc, volatile) = {
                let nd = &graph.nodes[node as usize];
                (nd.op.clone(), nd.ty, nd.bytecode_pc, nd.volatile_access)
            };
            let inputs: Vec<NodeId> = graph.nodes[node as usize]
                .inputs
                .iter()
                .map(|&i| subst.get(&i).copied().unwrap_or(i))
                .collect();

            // Constant-fold `(iv_main + delta) & m` when `(factor * s) & m == 0` and `s == 1`.
            if op == Op::And && inputs.len() == 2 && s == 1 {
                if let Some(init) = iv_init {
                    if let Some(folded) =
                        try_fold_masked_iv(graph, ty, &inputs, init, factor, s, &iv_exprs)
                    {
                        let clone = graph.add(Op::Const(folded), ty, vec![], None);
                        all_main_nodes.insert(clone);
                        subst.insert(node, clone);
                        iter_clones.push(clone);
                        continue;
                    }
                }
            }
            if let Op::Cmp(cmp @ (CmpOp::Eq | CmpOp::Ne)) = op {
                if inputs.len() == 2 {
                    let cmp_ty = graph.node_opt(inputs[0]).map(|n| n.ty);
                    if let (Some(lty), Some(rty), Some(a), Some(b)) = (
                        cmp_ty,
                        graph.node_opt(inputs[1]).map(|n| n.ty),
                        const_i64(graph, inputs[0]),
                        const_i64(graph, inputs[1]),
                    ) {
                        if matches!(lty, IrType::Int | IrType::Long) && lty == rty {
                            let eq = if lty == IrType::Int {
                                (a as i32) == (b as i32)
                            } else {
                                a == b
                            };
                            let res = if cmp == CmpOp::Eq { eq } else { !eq };
                            let clone = graph.add(Op::Const(i64::from(res)), ty, vec![], None);
                            all_main_nodes.insert(clone);
                            subst.insert(node, clone);
                            iter_clones.push(clone);
                            continue;
                        }
                    }
                }
            }

            let clone = graph.add(op, ty, inputs, if frames.is_some() { pc } else { None });
            copy_cloned_node_attrs(graph, node, clone, volatile);
            // Record `iv_main + delta` on cloned Add/Sub nodes.
            record_iv_offset_on_clone(graph, clone, &mut iv_exprs);

            if matches!(graph.nodes[clone as usize].op, Op::ArrayLoad(_)) {
                cloned_array_loads.push(clone);
            }
            all_main_nodes.insert(clone);
            subst.insert(node, clone);
            iter_clones.push(clone);
            cloned_in_order.push(clone);
        }

        if let Some(ref fp) = frames {
            install_copy_frames(graph, fp, &subst, &iter_clones, false);
        }

        cur = back_val
            .iter()
            .map(|bv| subst.get(bv).copied().unwrap_or(*bv))
            .collect();
        let step = graph.add(Op::Const((k as i64 + 1) * s), iv_ty, vec![], None);
        let next_iv = graph.add(Op::Add, iv_ty, vec![iv_main, step], None);
        all_main_nodes.insert(step);
        all_main_nodes.insert(next_iv);
        cur[iv_pos] = next_iv;
        cur_ctrl = subst.get(&back_ctrl).copied().unwrap_or(cur_ctrl);
        uncond_spine.insert(cur_ctrl);
    }

    graph.push_input(main, cur_ctrl);
    for (&mp, &v) in main_phis.iter().zip(cur.iter()) {
        graph.push_input(mp, v);
    }

    let join = graph.add(Op::Merge, IrType::Control, vec![main_exit, skip_main], None);
    let joined: Vec<NodeId> = carried
        .iter()
        .zip(main_phis.iter())
        .map(|(&p, &mp)| {
            let ty = graph.nodes[p as usize].ty;
            let init = graph.nodes[p as usize].inputs[1];
            graph.add(Op::Phi, ty, vec![join, mp, init], None)
        })
        .collect();
    graph.set_input(region, 0, join);
    for (&p, &jp) in carried.iter().zip(joined.iter()) {
        graph.set_input(p, 1, jp);
    }

    if !graph.partially_unrolled_headers.contains(&region) {
        graph.partially_unrolled_headers.push(region);
    }
    if !graph.partially_unrolled_headers.contains(&main) {
        graph.partially_unrolled_headers.push(main);
    }

    let main_phi_to_init: FxHashMap<NodeId, NodeId> = carried
        .iter()
        .zip(main_phis.iter())
        .map(|(&p, &mp)| (mp, graph.nodes[p as usize].inputs[1]))
        .collect();
    hoist_safe_const_array_loads(
        graph,
        region,
        entry_pred,
        into_main,
        has_mem_writes,
        &cloned_array_loads,
        &all_main_nodes,
        &main_mem_init,
        &main_phi_to_init,
    );
    hoist_main_preheader_invariants(
        graph,
        into_main,
        region,
        has_mem_writes,
        &cloned_in_order,
        &all_main_nodes,
        &uncond_spine,
        &main_phi_to_init,
        &main_mem_init,
    );
    unswitch_main_loops(graph, main, into_main, region);
    true
}

fn copy_cloned_node_attrs(graph: &mut Graph, src: NodeId, dst: NodeId, volatile: bool) {
    if volatile {
        graph.set_volatile_access(dst);
    }
    if let Some(&cid) = graph.exact_if_nonnull.get(&src) {
        graph.exact_if_nonnull.insert(dst, cid);
    }
    if graph.byte_array_nodes.contains(&src) {
        graph.byte_array_nodes.insert(dst);
    }
    if let Some(&decl) = graph.field_decl_class.get(&src) {
        graph.field_decl_class.insert(dst, decl);
    }
    if let Some(&row) = graph.field_rows.get(&src) {
        graph.field_rows.insert(dst, row);
    }
    if let Some(&row_pc) = graph.field_row_pcs.get(&src) {
        graph.field_row_pcs.insert(dst, row_pc);
    }
    if graph.final_java_field_reads.contains(&src) {
        graph.final_java_field_reads.insert(dst);
    }
}

fn record_iv_offset_on_clone(
    graph: &Graph,
    clone: NodeId,
    iv_exprs: &mut FxHashMap<NodeId, i64>,
) {
    let nd = &graph.nodes[clone as usize];
    if nd.inputs.len() != 2 {
        return;
    }
    let (a, b) = (nd.inputs[0], nd.inputs[1]);
    match nd.op {
        Op::Add => {
            if let (Some(&dx), Some(c)) = (iv_exprs.get(&a), const_i64(graph, b)) {
                iv_exprs.insert(clone, dx.wrapping_add(c));
            } else if let (Some(c), Some(&dx)) = (const_i64(graph, a), iv_exprs.get(&b)) {
                iv_exprs.insert(clone, dx.wrapping_add(c));
            }
        }
        Op::Sub => {
            if let (Some(&dx), Some(c)) = (iv_exprs.get(&a), const_i64(graph, b)) {
                iv_exprs.insert(clone, dx.wrapping_sub(c));
            }
        }
        _ => {}
    }
}

fn try_fold_masked_iv(
    graph: &Graph,
    ty: IrType,
    inputs: &[NodeId],
    init: i64,
    factor: usize,
    s: i64,
    iv_exprs: &FxHashMap<NodeId, i64>,
) -> Option<i64> {
    let (a, b) = (inputs[0], inputs[1]);
    let (dx, m) = if let (Some(&dx), Some(m)) = (iv_exprs.get(&a), const_i64(graph, b)) {
        (dx, m)
    } else if let (Some(m), Some(&dx)) = (const_i64(graph, a), iv_exprs.get(&b)) {
        (dx, m)
    } else {
        return None;
    };
    if m <= 0 || (m & (m + 1)) != 0 || (m + 1) > 16 {
        return None;
    }
    let step = (factor as i64).checked_mul(s)?;
    if (step & m) != 0 {
        return None;
    }
    if ty == IrType::Int {
        let sum = (init as i32).wrapping_add(dx as i32);
        Some(i64::from(sum) & m)
    } else {
        Some(init.wrapping_add(dx) & m)
    }
}

fn resolve_read_only_mem(
    graph: &Graph,
    mem: NodeId,
    has_mem_writes: bool,
    main_nodes: &FxHashSet<NodeId>,
    main_mem_init: &FxHashMap<NodeId, NodeId>,
    memo: &mut FxHashMap<NodeId, Option<NodeId>>,
) -> Option<NodeId> {
    if let Some(&init_mem) = main_mem_init.get(&mem) {
        return Some(init_mem);
    }
    if !main_nodes.contains(&mem) {
        return Some(mem);
    }
    if has_mem_writes {
        return None;
    }
    if let Some(&cached) = memo.get(&mem) {
        return cached;
    }
    memo.insert(mem, None);
    let res = (|| {
        let nd = graph.node_opt(mem)?;
        match &nd.op {
            Op::ArrayLoad(_)
            | Op::Load(_)
            | Op::ArrayLength
            | Op::InstanceOf { .. }
            | Op::CheckCast { .. } => {
                let pred = nd.input_opt(1)?;
                resolve_read_only_mem(graph, pred, has_mem_writes, main_nodes, main_mem_init, memo)
            }
            Op::Unbox { op, .. } if op.is_load() => {
                let pred = nd.input_opt(1)?;
                resolve_read_only_mem(graph, pred, has_mem_writes, main_nodes, main_mem_init, memo)
            }
            Op::Phi if nd.ty == IrType::Memory && nd.inputs.len() >= 2 => {
                let mut resolved = None;
                for &inp in &nd.inputs[1..] {
                    if inp == NO_NODE {
                        return None;
                    }
                    let r = resolve_read_only_mem(
                        graph,
                        inp,
                        has_mem_writes,
                        main_nodes,
                        main_mem_init,
                        memo,
                    )?;
                    match resolved {
                        None => resolved = Some(r),
                        Some(prev) if prev != r => return None,
                        _ => {}
                    }
                }
                resolved
            }
            _ => None,
        }
    })();
    memo.insert(mem, res);
    res
}

fn hoist_safe_const_array_loads(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    into_main: NodeId,
    has_mem_writes: bool,
    loads: &[NodeId],
    main_nodes: &FxHashSet<NodeId>,
    main_mem_init: &FxHashMap<NodeId, NodeId>,
    main_phi_to_init: &FxHashMap<NodeId, NodeId>,
) {
    if loads.is_empty() {
        return;
    }
    let guards = mask_guards_with_nodes(graph);
    let mut seen: FxHashMap<(NodeId, i64, NodeId, MemKind, IrType), NodeId> = FxHashMap::default();
    let mut mem_memo: FxHashMap<NodeId, Option<NodeId>> = FxHashMap::default();
    let mut preheader_snap: Option<(usize, u32)> = None;
    for &ld in loads {
        let (kind, ty, inputs) = {
            let nd = &graph.nodes[ld as usize];
            let Op::ArrayLoad(kind) = nd.op else {
                continue;
            };
            if (nd.inputs.len() != 4 && nd.inputs.len() != 5) || nd.is_volatile_access() {
                continue;
            }
            (kind, nd.ty, nd.inputs.clone())
        };
        let (mem, base, idx) = (inputs[1], inputs[2], inputs[3]);
        if main_nodes.contains(&base) {
            continue;
        }
        let Some(c) = const_i64(graph, idx).filter(|&v| (0..=i64::from(i32::MAX)).contains(&v))
        else {
            continue;
        };
        let Some(hoisted_mem) = resolve_read_only_mem(
            graph,
            mem,
            has_mem_writes,
            main_nodes,
            main_mem_init,
            &mut mem_memo,
        ) else {
            continue;
        };
        if kind == MemKind::Ref && !graph.catch_arm_sites.is_empty() {
            continue;
        }
        // Soundness: `into_main` executes whenever `lim < n` even if the main loop
        // runs 0 iterations. Require a dominating pre-header `Op::Guard` token or
        // static `const_array_bounds_proven` metadata proving `base != null && c < base.length`.
        let guard_tok = guards
            .iter()
            .find_map(|&(gid, g_ctrl, g_base, cap)| {
                (g_base == base
                    && cap >= c
                    && (g_ctrl == entry_pred || control_dominates(graph, g_ctrl, entry_pred)))
                .then_some(gid)
            })
            .or_else(|| {
                inputs.get(4).copied().filter(|&gid| {
                    graph.node_opt(gid).is_some_and(|gn| {
                        matches!(gn.op, Op::Guard { .. })
                            && gn.input_opt(0).is_some_and(|g_ctrl| {
                                g_ctrl == entry_pred || control_dominates(graph, g_ctrl, entry_pred)
                            })
                    })
                })
            });
        let (new_pc, new_snap, push_gid) = if let Some(gid) = guard_tok {
            let Op::Guard { bci: g_bci } = graph.nodes[gid as usize].op else {
                continue;
            };
            ((kind == MemKind::Ref).then_some(g_bci), None, Some(gid))
        } else {
            if !crate::ir_lower::const_array_bounds_proven(graph, &graph.nodes[ld as usize]) {
                continue;
            }
            if kind == MemKind::Ref {
                if preheader_snap.is_none() {
                    preheader_snap = clone_preheader_snapshot_for_main(
                        graph,
                        region,
                        main_phi_to_init,
                        |_, v| !main_nodes.contains(&v),
                    );
                }
                let Some((hdr_bci, hdr_si)) = preheader_snap else {
                    continue;
                };
                (Some(hdr_bci), Some(hdr_si), None)
            } else {
                (None, None, None)
            }
        };

        let key = (base, c, hoisted_mem, kind, ty);
        if let Some(&existing) = seen.get(&key) {
            graph.replace_all_uses(ld, existing);
            replace_node_in_safepoints(graph, ld, existing);
            graph.kill(ld);
            continue;
        }
        if let Some(gid) = push_gid {
            graph.set_inputs(ld, vec![into_main, hoisted_mem, base, idx, gid]);
        } else {
            graph.set_inputs(ld, vec![into_main, hoisted_mem, base, idx]);
        }
        // Hoisted load cannot trap; drop its loop-body frame snapshot ownership
        // (using preheader snap when ZGC `aaload` needs one without a guard token).
        graph.nodes[ld as usize].bytecode_pc = new_pc;
        graph.nodes[ld as usize].frame_snapshot = new_snap;
        seen.insert(key, ld);
    }
}

fn replace_node_in_safepoints(graph: &mut Graph, old: NodeId, new_id: NodeId) {
    for si in 0..graph.safepoints.len() {
        let (locs, stks, mons) = {
            let sp = &graph.safepoints[si];
            (sp.locals.clone(), sp.stack.clone(), sp.monitors.clone())
        };
        for (k, &v) in locs.iter().enumerate() {
            if v == old {
                graph.set_safepoint_slot(si, SafepointSlotKind::Local, k, new_id);
            }
        }
        for (k, &v) in stks.iter().enumerate() {
            if v == old {
                graph.set_safepoint_slot(si, SafepointSlotKind::Stack, k, new_id);
            }
        }
        for (k, &v) in mons.iter().enumerate() {
            if v == old {
                graph.set_safepoint_slot(si, SafepointSlotKind::Monitor, k, new_id);
            }
        }
    }
}

fn clone_preheader_snapshot_for_main(
    graph: &mut Graph,
    region: NodeId,
    main_phi_to_init: &FxHashMap<NodeId, NodeId>,
    is_preheader_val: impl Fn(&Graph, NodeId) -> bool,
) -> Option<(usize, u32)> {
    let header_bci = graph.nodes[region as usize].bytecode_pc?;
    let base_si = graph
        .safepoints
        .iter()
        .position(|s| s.bci == header_bci && !s.is_splice_state() && !s.post_call_only)?;
    let mut sp = graph.safepoints[base_si].clone();
    let map_slot = |v: NodeId| -> Option<NodeId> {
        if v == NO_NODE {
            return Some(NO_NODE);
        }
        let mut cur = v;
        if let Some(&init) = main_phi_to_init.get(&cur) {
            cur = init;
        } else if let Some(nd) = graph.node_opt(cur) {
            if nd.op == Op::Phi && nd.input_opt(0) == Some(region) {
                let jp = nd.input_opt(1)?;
                cur = main_phi_to_init.get(&jp).copied().unwrap_or_else(|| {
                    graph
                        .node_opt(jp)
                        .filter(|jn| jn.op == Op::Phi)
                        .and_then(|jn| jn.input_opt(2))
                        .unwrap_or(jp)
                });
            }
        }
        if !is_preheader_val(graph, cur) {
            return None;
        }
        Some(cur)
    };
    for slot in sp
        .locals
        .iter_mut()
        .chain(sp.stack.iter_mut())
        .chain(sp.monitors.iter_mut())
    {
        *slot = map_slot(*slot)?;
    }
    let idx = u32::try_from(graph.safepoints.len()).ok()?;
    graph.safepoints.push(sp);
    Some((header_bci, idx))
}

fn hoist_main_preheader_invariants(
    graph: &mut Graph,
    into_main: NodeId,
    region: NodeId,
    has_mem_writes: bool,
    cloned_in_order: &[NodeId],
    all_main_nodes: &FxHashSet<NodeId>,
    uncond_spine: &FxHashSet<NodeId>,
    main_phi_to_init: &FxHashMap<NodeId, NodeId>,
    main_mem_init: &FxHashMap<NodeId, NodeId>,
) {
    let mut hoisted: FxHashSet<NodeId> = FxHashSet::default();
    for &id in cloned_in_order {
        let nd = &graph.nodes[id as usize];
        if matches!(nd.op, Op::ArrayLoad(_)) && nd.input_opt(0) == Some(into_main) {
            hoisted.insert(id);
        }
    }

    let mut seen_class_word: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut seen_exact_is: FxHashMap<(u32, NodeId), NodeId> = FxHashMap::default();
    let mut seen_instanceof: FxHashMap<(usize, usize, NodeId), NodeId> = FxHashMap::default();
    let mut seen_cmp: FxHashMap<(u8, NodeId, NodeId, IrType), NodeId> = FxHashMap::default();
    let mut seen_guards: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut mem_memo: FxHashMap<NodeId, Option<NodeId>> = FxHashMap::default();
    let mut header_pre_snap: Option<(usize, u32)> = None;

    for _ in 0..3 {
        let mut changed = false;
        for &id in cloned_in_order {
            if hoisted.contains(&id) {
                continue;
            }
            let (op, ty, inputs) = {
                let nd = &graph.nodes[id as usize];
                if nd.op == Op::Dead {
                    continue;
                }
                (nd.op.clone(), nd.ty, nd.inputs.clone())
            };
            let is_inv = |inp: NodeId| -> bool {
                inp == NO_NODE || !all_main_nodes.contains(&inp) || hoisted.contains(&inp)
            };

            match op {
                Op::ClassWordOf if inputs.len() == 1 && is_inv(inputs[0]) => {
                    let obj = inputs[0];
                    if let Some(&existing) = seen_class_word.get(&obj) {
                        graph.replace_all_uses(id, existing);
                        replace_node_in_safepoints(graph, id, existing);
                        graph.kill(id);
                    } else {
                        graph.nodes[id as usize].bytecode_pc = None;
                        graph.nodes[id as usize].frame_snapshot = None;
                        seen_class_word.insert(obj, id);
                        hoisted.insert(id);
                    }
                    changed = true;
                }
                Op::ExactClassIs { class_id } if inputs.len() == 1 && is_inv(inputs[0]) => {
                    let obj = inputs[0];
                    let key = (class_id, obj);
                    if let Some(&existing) = seen_exact_is.get(&key) {
                        graph.replace_all_uses(id, existing);
                        replace_node_in_safepoints(graph, id, existing);
                        graph.kill(id);
                    } else {
                        graph.nodes[id as usize].bytecode_pc = None;
                        graph.nodes[id as usize].frame_snapshot = None;
                        seen_exact_is.insert(key, id);
                        hoisted.insert(id);
                    }
                    changed = true;
                }
                Op::InstanceOf {
                    name_ptr, name_len, ..
                } if inputs.len() >= 3 && is_inv(inputs[2]) && hoisted.contains(&inputs[2]) => {
                    let obj = inputs[2];
                    let mem = inputs[1];
                    let Some(hoisted_mem) = resolve_read_only_mem(
                        graph,
                        mem,
                        has_mem_writes,
                        all_main_nodes,
                        main_mem_init,
                        &mut mem_memo,
                    ) else {
                        continue;
                    };
                    let key = (name_ptr, name_len, obj);
                    if let Some(&existing) = seen_instanceof.get(&key) {
                        graph.replace_all_uses(id, existing);
                        replace_node_in_safepoints(graph, id, existing);
                        graph.kill(id);
                    } else {
                        graph.set_input(id, 0, into_main);
                        graph.set_input(id, 1, hoisted_mem);
                        graph.nodes[id as usize].bytecode_pc = None;
                        graph.nodes[id as usize].frame_snapshot = None;
                        seen_instanceof.insert(key, id);
                        hoisted.insert(id);
                    }
                    changed = true;
                }
                Op::Cmp(cmp_op)
                    if inputs.len() == 2
                        && is_inv(inputs[0])
                        && is_inv(inputs[1])
                        && (hoisted.contains(&inputs[0]) || hoisted.contains(&inputs[1])) =>
                {
                    let key = (cmp_op as u8, inputs[0], inputs[1], ty);
                    if let Some(&existing) = seen_cmp.get(&key) {
                        graph.replace_all_uses(id, existing);
                        replace_node_in_safepoints(graph, id, existing);
                        graph.kill(id);
                    } else {
                        graph.nodes[id as usize].bytecode_pc = None;
                        graph.nodes[id as usize].frame_snapshot = None;
                        seen_cmp.insert(key, id);
                        hoisted.insert(id);
                    }
                    changed = true;
                }
                Op::Guard { .. }
                    if inputs.len() >= 2
                        && uncond_spine.contains(&inputs[0])
                        && is_inv(inputs[1]) =>
                {
                    let cond = inputs[1];
                    if let Some(&existing) = seen_guards.get(&cond) {
                        graph.replace_all_uses(id, existing);
                        replace_node_in_safepoints(graph, id, existing);
                        graph.kill(id);
                        changed = true;
                        continue;
                    }
                    if header_pre_snap.is_none() {
                        header_pre_snap = clone_preheader_snapshot_for_main(
                            graph,
                            region,
                            main_phi_to_init,
                            |_, v| !all_main_nodes.contains(&v),
                        );
                    }
                    if let Some((hbci, pre_si)) = header_pre_snap {
                        graph.set_input(id, 0, into_main);
                        graph.nodes[id as usize].op = Op::Guard { bci: hbci };
                        graph.nodes[id as usize].bytecode_pc = Some(hbci);
                        graph.set_node_frame_snapshot(id, pre_si);
                        seen_guards.insert(cond, id);
                        hoisted.insert(id);
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }
}

struct MainVersionShape {
    entry_idx: usize,
    back_idx: usize,
    back_ctrl: NodeId,
    exit_if: NodeId,
    stay_ctrl: NodeId,
    exit_ctrl: NodeId,
    exit_proj_idx: u16,
    carried: Vec<NodeId>,
    body: FxHashSet<NodeId>,
}

fn analyze_main_version(
    graph: &Graph,
    users: &[Vec<NodeId>],
    hdr: NodeId,
    preheader: NodeId,
) -> Option<MainVersionShape> {
    let rnode = graph.node_opt(hdr)?;
    if rnode.op != Op::Merge || rnode.inputs.len() != 2 {
        return None;
    }
    let entry_idx = rnode.inputs.iter().position(|&c| c == preheader)?;
    let back_idx = 1 - entry_idx;
    let back_ctrl = rnode.inputs[back_idx];
    if back_ctrl == NO_NODE || back_ctrl == preheader {
        return None;
    }

    let mut carried = Vec::new();
    for &u in &users[hdr as usize] {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op == Op::Phi && un.inputs.first() == Some(&hdr) {
            if un.inputs.len() != 3 {
                return None;
            }
            carried.push(u);
        }
    }

    let body = loop_body_with(graph, users, hdr, preheader, &[back_ctrl]);
    if body.len() < 3 {
        return None;
    }
    let ctrl_users: Vec<NodeId> = users[hdr as usize]
        .iter()
        .copied()
        .filter(|&u| graph.node_opt(u).is_some_and(|n| n.op.is_control()))
        .collect();
    if ctrl_users.len() != 1 {
        return None;
    }
    let exit_if = ctrl_users[0];
    if graph.node_opt(exit_if).map(|n| &n.op) != Some(&Op::If) {
        return None;
    }
    let projs: Vec<NodeId> = users[exit_if as usize]
        .iter()
        .copied()
        .filter(|&u| graph.node_opt(u).is_some_and(|n| n.op != Op::Dead))
        .collect();
    let [p0, p1] = *projs.as_slice() else {
        return None;
    };
    let (stay_ctrl, exit_ctrl) = match (body.contains(&p0), body.contains(&p1)) {
        (true, false) => (p0, p1),
        (false, true) => (p1, p0),
        _ => return None,
    };
    let Op::Proj(exit_proj_idx) = graph.nodes[exit_ctrl as usize].op else {
        return None;
    };
    if body.iter().any(|&id| {
        graph.nodes[id as usize].op.is_control()
            && users[id as usize].iter().any(|&u| {
                graph.nodes[u as usize].op.is_control() && u != exit_ctrl && !body.contains(&u)
            })
    }) {
        return None;
    }

    Some(MainVersionShape {
        entry_idx,
        back_idx,
        back_ctrl,
        exit_if,
        stay_ctrl,
        exit_ctrl,
        exit_proj_idx,
        carried,
        body,
    })
}

fn unswitch_main_loops(graph: &mut Graph, main: NodeId, into_main: NodeId, region: NodeId) {
    let users = build_users(graph);
    let Some(shape) = analyze_main_version(graph, &users, main, into_main) else {
        return;
    };
    if shape.body.len() > MAX_MAIN_UNSWITCH_BODY_NODES {
        return;
    }

    let mut body_ids: Vec<NodeId> = shape.body.iter().copied().collect();
    body_ids.sort_unstable();
    let mut inv_conds: Vec<NodeId> = Vec::new();
    for id in body_ids {
        if id == shape.exit_if {
            continue;
        }
        let nd = &graph.nodes[id as usize];
        if nd.op != Op::If {
            continue;
        }
        let Some(cond) = nd.input_opt(1) else {
            continue;
        };
        if graph
            .node_opt(cond)
            .is_none_or(|cn| cn.op == Op::Dead || matches!(cn.op, Op::Const(_)))
        {
            continue;
        }
        if is_loop_invariant(graph, cond, main, &shape.body) && !inv_conds.contains(&cond) {
            inv_conds.push(cond);
        }
    }
    if inv_conds.is_empty() || inv_conds.len() > MAX_MAIN_UNSWITCH_CONDS {
        return;
    }

    let mut versions: Vec<(NodeId, NodeId)> = vec![(main, into_main)];
    for cond in inv_conds {
        if graph
            .node_opt(cond)
            .is_none_or(|cn| cn.op == Op::Dead || matches!(cn.op, Op::Const(_)))
        {
            continue;
        }
        let mut next_versions = Vec::with_capacity(versions.len() * 2);
        for (hdr, preheader) in versions {
            if let Some((hdr_a, into_a, into_b)) =
                unswitch_one_main_version(graph, hdr, preheader, cond)
            {
                if !graph.partially_unrolled_headers.contains(&hdr_a) {
                    graph.partially_unrolled_headers.push(hdr_a);
                }
                next_versions.push((hdr_a, into_a));
                next_versions.push((hdr, into_b));
            } else {
                next_versions.push((hdr, preheader));
            }
        }
        versions = next_versions;
        super::prune_constant_ifs(graph);
        super::collapse_trivial_merges(graph);
        super::scalar_cleanup(graph);
        for &(hdr, preheader) in &versions {
            hoist_version_guards(graph, preheader, hdr, region);
        }
    }
}

fn unswitch_one_main_version(
    graph: &mut Graph,
    hdr: NodeId,
    preheader: NodeId,
    cond: NodeId,
) -> Option<(NodeId, NodeId, NodeId)> {
    let users = build_users(graph);
    let shape = analyze_main_version(graph, &users, hdr, preheader)?;
    if shape.body.len() > MAX_MAIN_UNSWITCH_BODY_NODES {
        return None;
    }
    let test_ifs: Vec<NodeId> = shape
        .body
        .iter()
        .copied()
        .filter(|&id| {
            id != shape.exit_if
                && graph.nodes[id as usize].op == Op::If
                && graph.nodes[id as usize].input_opt(1) == Some(cond)
        })
        .collect();
    if test_ifs.is_empty() {
        return None;
    }

    let carried_set: FxHashSet<NodeId> = shape.carried.iter().copied().collect();
    let mut clone: FxHashSet<NodeId> = shape
        .body
        .iter()
        .copied()
        .filter(|&id| id != hdr && !carried_set.contains(&id))
        .collect();
    for (id, n) in graph.nodes.iter().enumerate() {
        let id = id as NodeId;
        if n.op == Op::Phi
            && !carried_set.contains(&id)
            && n.input_opt(0)
                .is_some_and(|c| c != hdr && shape.body.contains(&c))
        {
            clone.insert(id);
        }
    }

    // Pull in variant pure nodes read by `clone`, `carried`, or any snapshot claimed inside `clone`.
    let mut work: Vec<NodeId> = clone
        .iter()
        .chain(shape.carried.iter())
        .flat_map(|&id| graph.nodes[id as usize].inputs.iter().copied())
        .collect();
    for &id in clone.iter().chain([&hdr, &shape.exit_ctrl]) {
        if let Some(si) = graph.nodes[id as usize].frame_snapshot {
            if let Some(sp) = graph.safepoints.get(si as usize) {
                work.extend(
                    sp.locals
                        .iter()
                        .chain(&sp.stack)
                        .chain(&sp.monitors)
                        .copied()
                        .chain(sp.sb_virtual_nodes()),
                );
            }
        }
    }
    while let Some(id) = work.pop() {
        if let Some(n) = graph.node_opt(id) {
            if n.op.is_pure()
                && !clone.contains(&id)
                && !is_loop_invariant(graph, id, hdr, &shape.body)
            {
                clone.insert(id);
                work.extend(n.inputs.iter().copied());
            }
        }
    }
    if clone.len() > MAX_MAIN_UNSWITCH_BODY_NODES {
        return None;
    }

    // If any deopting node inside the loop relies on a bci-keyed unclaimed safepoint
    // naming loop nodes, refuse so we never leave duplicated unclaimed snapshots.
    for &id in clone.iter().chain([&hdr, &shape.exit_ctrl]) {
        let nd = &graph.nodes[id as usize];
        if nd.frame_snapshot.is_none() && crate::ir_lower::can_deopt(graph, nd) {
            if let Some(pc) = nd.bytecode_pc {
                let has_loop_sp = graph.safepoints.iter().any(|sp| {
                    sp.bci == pc
                        && !sp.post_call_only
                        && sp
                            .locals
                            .iter()
                            .chain(&sp.stack)
                            .chain(&sp.monitors)
                            .any(|s| clone.contains(s) || carried_set.contains(s))
                });
                if has_loop_sp {
                    return None;
                }
            }
        }
    }

    let order = topo_sort_clone_set(graph, &clone)?;

    let if_pre = graph.add(Op::If, IrType::Control, vec![preheader, cond], None);
    let into_a = graph.add(Op::Proj(0), IrType::Control, vec![if_pre], None);
    let into_b = graph.add(Op::Proj(1), IrType::Control, vec![if_pre], None);

    // Loop B keeps `hdr` on `into_b`.
    graph.set_input(hdr, shape.entry_idx, into_b);

    // Loop A gets cloned `header_a` on `into_a`.
    let header_pc = graph.nodes[hdr as usize].bytecode_pc;
    let header_a = graph.add(Op::Merge, IrType::Control, vec![into_a], header_pc);
    let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    subst.insert(hdr, header_a);

    let mut phis_a: Vec<NodeId> = Vec::with_capacity(shape.carried.len());
    for &p in &shape.carried {
        let ty = graph.nodes[p as usize].ty;
        let init = graph.nodes[p as usize].inputs[1 + shape.entry_idx];
        let pc = graph.nodes[p as usize].bytecode_pc;
        let phi_a = graph.add(Op::Phi, ty, vec![header_a, init], pc);
        subst.insert(p, phi_a);
        phis_a.push(phi_a);
    }

    let one = graph.add(Op::Const(1), IrType::Int, vec![], None);
    let zero = graph.add(Op::Const(0), IrType::Int, vec![], None);

    for &node in &order {
        let (op, ty, pc, volatile) = {
            let nd = &graph.nodes[node as usize];
            (nd.op.clone(), nd.ty, nd.bytecode_pc, nd.volatile_access)
        };
        let mut inputs: Vec<NodeId> = graph.nodes[node as usize]
            .inputs
            .iter()
            .map(|&i| subst.get(&i).copied().unwrap_or(i))
            .collect();
        if op == Op::If && inputs.get(1).copied() == Some(cond) {
            inputs[1] = one;
        }
        let clone_node = graph.add(op, ty, inputs, pc);
        copy_cloned_node_attrs(graph, node, clone_node, volatile);
        subst.insert(node, clone_node);
    }

    let back_ctrl_a = subst.get(&shape.back_ctrl).copied().unwrap_or(shape.back_ctrl);
    graph.push_input(header_a, back_ctrl_a);
    for (&p, &phi_a) in shape.carried.iter().zip(phis_a.iter()) {
        let back_val = graph.nodes[p as usize].inputs[1 + shape.back_idx];
        let back_val_a = subst.get(&back_val).copied().unwrap_or(back_val);
        graph.push_input(phi_a, back_val_a);
    }

    let exit_if_a = subst.get(&shape.exit_if).copied().unwrap_or(shape.exit_if);
    let exit_ctrl_a = graph.add(
        Op::Proj(shape.exit_proj_idx),
        IrType::Control,
        vec![exit_if_a],
        graph.nodes[shape.exit_ctrl as usize].bytecode_pc,
    );
    subst.insert(shape.exit_ctrl, exit_ctrl_a);

    // Clone per-node safepoint snapshots so Loop A and Loop B never share mutable indices.
    let mut si_map: FxHashMap<u32, u32> = FxHashMap::default();
    for &orig in order.iter().chain([&hdr, &shape.exit_ctrl]) {
        let Some(orig_si) = graph.nodes[orig as usize].frame_snapshot else {
            continue;
        };
        let Some(&clone_node) = subst.get(&orig) else {
            continue;
        };
        let new_si = if let Some(&mapped) = si_map.get(&orig_si) {
            mapped
        } else if let Some(orig_sp) = graph.safepoints.get(orig_si as usize).cloned() {
            let rename = |n: &NodeId| subst.get(n).copied().unwrap_or(*n);
            let locals: Vec<NodeId> = orig_sp.locals.iter().map(rename).collect();
            let stack: Vec<NodeId> = orig_sp.stack.iter().map(rename).collect();
            let monitors: Vec<NodeId> = orig_sp.monitors.iter().map(rename).collect();
            let si = graph.safepoints.len() as u32;
            let mut copy = SafepointSnapshot::new(orig_sp.bci, locals, stack, monitors);
            copy.monitor_elided_mask = orig_sp.monitor_elided_mask;
            copy.splice_scope = orig_sp.splice_scope;
            copy.post_call_of = if orig_sp.post_call_of == NO_NODE {
                NO_NODE
            } else {
                rename(&orig_sp.post_call_of)
            };
            copy.post_call_only = orig_sp.post_call_only;
            copy.copy_frame = true;
            copy.preserve_allocations = orig_sp.preserve_allocations;
            copy.sb_virtual_builders = orig_sp.sb_virtual_builders;
            for b in &mut copy.sb_virtual_builders {
                for p in &mut b.parts {
                    if let SbVirtualPart::Value { val, .. } = p {
                        *val = rename(val);
                    }
                }
            }
            graph.push_safepoint(copy);
            si_map.insert(orig_si, si);
            si
        } else {
            continue;
        };
        graph.set_node_frame_snapshot(clone_node, new_si);
    }

    // Merge Loop A and Loop B exits and rewire outside consumers.
    let exit_merge = graph.add(
        Op::Merge,
        IrType::Control,
        vec![exit_ctrl_a, shape.exit_ctrl],
        None,
    );
    let in_loop = |u: NodeId| clone.contains(&u) || carried_set.contains(&u) || u == hdr;
    for &u in &users[shape.exit_ctrl as usize] {
        if !in_loop(u) {
            let u_inputs = graph.nodes[u as usize].inputs.clone();
            for (idx, &inp) in u_inputs.iter().enumerate() {
                if inp == shape.exit_ctrl {
                    graph.set_input(u, idx, exit_merge);
                }
            }
        }
    }
    for &v in shape.carried.iter().chain(&order) {
        let ext_users: Vec<NodeId> = users[v as usize]
            .iter()
            .copied()
            .filter(|&u| !in_loop(u))
            .collect();
        if ext_users.is_empty() {
            continue;
        }
        let ty = graph.nodes[v as usize].ty;
        if ty == IrType::Control {
            continue;
        }
        let v_a = subst.get(&v).copied().unwrap_or(v);
        let exit_phi = graph.add(Op::Phi, ty, vec![exit_merge, v_a, v], None);
        for u in ext_users {
            let u_inputs = graph.nodes[u as usize].inputs.clone();
            for (idx, &inp) in u_inputs.iter().enumerate() {
                if inp == v {
                    graph.set_input(u, idx, exit_phi);
                }
            }
        }
    }

    // Loop B sees `cond == 0`.
    for t in test_ifs {
        graph.set_input(t, 1, zero);
    }

    Some((header_a, into_a, into_b))
}

fn compute_uncond_spine(
    graph: &Graph,
    users: &[Vec<NodeId>],
    body: &FxHashSet<NodeId>,
    stay_ctrl: NodeId,
    back_ctrl: NodeId,
) -> FxHashSet<NodeId> {
    let mut spine = FxHashSet::default();
    spine.insert(stay_ctrl);
    spine.insert(back_ctrl);
    for &cand in body {
        if cand == stay_ctrl || cand == back_ctrl || !graph.nodes[cand as usize].op.is_control() {
            continue;
        }
        let mut seen = FxHashSet::default();
        let mut work = vec![stay_ctrl];
        seen.insert(stay_ctrl);
        let mut reaches_back = false;
        while let Some(c) = work.pop() {
            if c == back_ctrl {
                reaches_back = true;
                break;
            }
            for &u in &users[c as usize] {
                if u != cand
                    && body.contains(&u)
                    && graph.nodes[u as usize].op.is_control()
                    && seen.insert(u)
                {
                    work.push(u);
                }
            }
        }
        if !reaches_back {
            spine.insert(cand);
        }
    }
    spine
}

fn hoist_version_guards(graph: &mut Graph, preheader: NodeId, hdr: NodeId, region: NodeId) {
    let users = build_users(graph);
    let Some(shape) = analyze_main_version(graph, &users, hdr, preheader) else {
        return;
    };
    let uncond_spine = compute_uncond_spine(
        graph,
        &users,
        &shape.body,
        shape.stay_ctrl,
        shape.back_ctrl,
    );
    let hdr_phi_to_init: FxHashMap<NodeId, NodeId> = shape
        .carried
        .iter()
        .map(|&p| (p, graph.nodes[p as usize].inputs[1 + shape.entry_idx]))
        .collect();

    let mut guards: Vec<NodeId> = shape
        .body
        .iter()
        .copied()
        .filter(|&id| matches!(graph.nodes[id as usize].op, Op::Guard { .. }))
        .collect();
    guards.sort_unstable();

    let mut seen_guards: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut header_pre_snap: Option<(usize, u32)> = None;
    for id in guards {
        let inputs = graph.nodes[id as usize].inputs.clone();
        if inputs.len() < 2
            || !uncond_spine.contains(&inputs[0])
            || !is_loop_invariant(graph, inputs[1], hdr, &shape.body)
        {
            continue;
        }
        let cond = inputs[1];
        if let Some(&existing) = seen_guards.get(&cond) {
            graph.replace_all_uses(id, existing);
            replace_node_in_safepoints(graph, id, existing);
            graph.kill(id);
            continue;
        }
        if header_pre_snap.is_none() {
            header_pre_snap =
                clone_preheader_snapshot_for_main(graph, region, &hdr_phi_to_init, |g, v| {
                    is_loop_invariant(g, v, hdr, &shape.body)
                });
        }
        if let Some((hbci, pre_si)) = header_pre_snap {
            graph.set_input(id, 0, preheader);
            graph.nodes[id as usize].op = Op::Guard { bci: hbci };
            graph.nodes[id as usize].bytecode_pc = Some(hbci);
            graph.set_node_frame_snapshot(id, pre_si);
            seen_guards.insert(cond, id);
        }
    }
}
