// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Main/post unrolling for counted loops whose body contains acyclic internal
//! `If`/`Proj`/`Merge` diamonds (`typeCheck`, `virt2`).

use super::unroll_pure_body_enabled::{
    install_copy_frames, main_post_long_iv_enabled, partial_unroll_factor, plan_copy_frames_in,
    unroll_body_node_clonable,
};
use super::{const_value, lcmp_operands_of_zero_test, FxHashMap, FxHashSet, UNROLL_MAX_BODY, UNROLL_MAX_TOTAL_WIDE};
use crate::ir::{CmpOp, Graph, IrType, NodeId, Op, SafepointSnapshot, NO_NODE};

const MAX_DIAMOND_CTRLS: usize = 24;

fn forward_ctrls_stopping_at(
    graph: &Graph,
    users: &[Vec<NodeId>],
    start: NodeId,
    stop_before: NodeId,
) -> FxHashSet<NodeId> {
    let mut visited: FxHashSet<NodeId> = FxHashSet::default();
    let mut stack = vec![start];
    while let Some(c) = stack.pop() {
        if c == stop_before || !visited.insert(c) {
            continue;
        }
        for &u in &users[c as usize] {
            if graph.nodes[u as usize].op.is_control() {
                stack.push(u);
            }
        }
    }
    visited
}

fn body_ctrl_closure(
    graph: &Graph,
    users: &[Vec<NodeId>],
    stay_proj: NodeId,
    back_ctrl: NodeId,
    region: NodeId,
) -> Option<FxHashSet<NodeId>> {
    let mut set: FxHashSet<NodeId> = FxHashSet::default();
    let mut stack = vec![stay_proj];
    while let Some(c) = stack.pop() {
        if !set.insert(c) {
            continue;
        }
        if set.len() > MAX_DIAMOND_CTRLS {
            return None;
        }
        let op = &graph.nodes[c as usize].op;
        if c != stay_proj && !matches!(op, Op::If | Op::Proj(0 | 1) | Op::Merge) {
            return None;
        }
        if c == back_ctrl {
            let cus: Vec<NodeId> = users[c as usize]
                .iter()
                .copied()
                .filter(|&u| graph.nodes[u as usize].op.is_control())
                .collect();
            if cus != [region] {
                return None;
            }
            continue;
        }
        let mut has_next = false;
        for &u in &users[c as usize] {
            if !graph.nodes[u as usize].op.is_control() {
                continue;
            }
            if u == region {
                return None;
            }
            has_next = true;
            stack.push(u);
        }
        if !has_next {
            return None;
        }
    }
    if !set.contains(&back_ctrl) {
        return None;
    }
    // Every internal Merge (including back_ctrl) must take all preds from inside `set`,
    // and every internal If must have clean [Proj(0), Proj(1)] inside `set`.
    for &c in &set {
        let cn = &graph.nodes[c as usize];
        match cn.op {
            Op::Merge => {
                if cn.inputs.iter().any(|&p| p == NO_NODE || !set.contains(&p)) {
                    return None;
                }
            }
            Op::If => {
                let mut p0 = 0usize;
                let mut p1 = 0usize;
                for &u in &users[c as usize] {
                    if !graph.nodes[u as usize].op.is_control() {
                        continue;
                    }
                    match graph.nodes[u as usize].op {
                        Op::Proj(0) => p0 += 1,
                        Op::Proj(1) => p1 += 1,
                        _ => return None,
                    }
                }
                if p0 != 1 || p1 != 1 {
                    return None;
                }
            }
            _ => {}
        }
    }
    // Acyclicity check on internal CFG.
    let mut indeg: FxHashMap<NodeId, usize> = FxHashMap::default();
    for &c in &set {
        let count = if c == stay_proj {
            0
        } else {
            graph.nodes[c as usize]
                .inputs
                .iter()
                .filter(|&&p| set.contains(&p))
                .count()
        };
        indeg.insert(c, count);
    }
    let mut ready = vec![stay_proj];
    let mut visited = 0usize;
    while let Some(c) = ready.pop() {
        visited += 1;
        if c == back_ctrl {
            continue;
        }
        for &u in &users[c as usize] {
            if set.contains(&u) {
                if let Some(d) = indeg.get_mut(&u) {
                    *d -= 1;
                    if *d == 0 {
                        ready.push(u);
                    }
                }
            }
        }
    }
    (visited == set.len()).then_some(set)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_unroll_diamond_loop(
    graph: &mut Graph,
    users: &[Vec<NodeId>],
    region: NodeId,
    entry_pred: NodeId,
    back_ctrl: NodeId,
    entry_slot: usize,
    back_slot: usize,
    dbg: bool,
) -> bool {
    if entry_slot != 1 || back_slot != 2 {
        return false;
    }
    let rin = graph.nodes[region as usize].inputs.as_slice();
    if rin.len() != 2 || rin[0] != entry_pred || rin[1] != back_ctrl {
        return false;
    }
    let region_ctrl_users: Vec<NodeId> = users[region as usize]
        .iter()
        .copied()
        .filter(|&u| graph.nodes[u as usize].op.is_control())
        .collect();
    let &[if_node] = region_ctrl_users.as_slice() else {
        return false;
    };
    if graph.nodes[if_node as usize].op != Op::If {
        return false;
    }
    let mut p0 = NO_NODE;
    let mut p1 = NO_NODE;
    for &u in &users[if_node as usize] {
        match graph.nodes[u as usize].op {
            Op::Proj(0) if p0 == NO_NODE => p0 = u,
            Op::Proj(1) if p1 == NO_NODE => p1 = u,
            _ => return false,
        }
    }
    if p0 == NO_NODE || p1 == NO_NODE {
        return false;
    }
    let r0 = forward_ctrls_stopping_at(graph, users, p0, region);
    let r1 = forward_ctrls_stopping_at(graph, users, p1, region);
    let (stay_proj, exit_ctrl, stay_holds) = match (r0.contains(&back_ctrl), r1.contains(&back_ctrl)) {
        (true, false) => (p0, p1, true),
        (false, true) => (p1, p0, false),
        _ => return false,
    };
    if stay_proj == back_ctrl {
        return false;
    }
    let Some(body_ctrls) = body_ctrl_closure(graph, users, stay_proj, back_ctrl, region) else {
        return false;
    };

    // Carried phis at `region` and internal merge phis inside `body_ctrls`.
    let mut carried: Vec<NodeId> = Vec::new();
    let mut internal_phis: FxHashSet<NodeId> = FxHashSet::default();
    for (id, node) in graph.nodes.iter().enumerate() {
        if node.op == Op::Phi {
            let anchor = node.inputs.first().copied().unwrap_or(NO_NODE);
            if anchor == region {
                if node.inputs.len() != 3 {
                    return false;
                }
                carried.push(id as NodeId);
            } else if body_ctrls.contains(&anchor) {
                internal_phis.insert(id as NodeId);
            }
        }
    }
    let carried_set: FxHashSet<NodeId> = carried.iter().copied().collect();

    // Parse stay test `iv < n` with unit stride `s == 1` (preventing signed IV wrap on `lim`).
    let cond = graph.nodes[if_node as usize].inputs[1];
    let Some(cn) = graph.node_opt(cond) else {
        return false;
    };
    let Op::Cmp(op) = cn.op else {
        return false;
    };
    let &[l, r] = cn.inputs.as_slice() else {
        return false;
    };
    let long_iv = main_post_long_iv_enabled();
    let (l, r) = if long_iv {
        lcmp_operands_of_zero_test(graph, l, r).map_or((l, r), |[a, b]| (a, b))
    } else {
        (l, r)
    };
    let (iv, n) = match (op, stay_holds) {
        (CmpOp::Lt, true) | (CmpOp::Ge, false) => (l, r),
        (CmpOp::Gt, true) | (CmpOp::Le, false) => (r, l),
        _ => return false,
    };
    let iv_ty = graph.node_opt(iv).map(|x| x.ty);
    let wide = long_iv && iv_ty == Some(IrType::Long);
    if !carried_set.contains(&iv) || (iv_ty != Some(IrType::Int) && !wide) {
        return false;
    }
    let iv_ty = if wide { IrType::Long } else { IrType::Int };
    let next = graph.nodes[iv as usize].inputs[2];
    let stride = match graph.node_opt(next) {
        Some(nn) if nn.op == Op::Add && nn.inputs.len() == 2 => {
            if nn.inputs[0] == iv {
                const_value(&graph.nodes, nn.inputs[1])
            } else if nn.inputs[1] == iv {
                const_value(&graph.nodes, nn.inputs[0])
            } else {
                None
            }
        }
        _ => None,
    };
    let Some(s) = stride.map(|v| if wide { v } else { i64::from(v as i32) }) else {
        return false;
    };
    if s != 1 {
        return false;
    }

    // Forward variance closure from `carried` (passing through `internal_phis`, stopping at exit/other phis).
    let mut variant: FxHashSet<NodeId> = carried_set.clone();
    variant.extend(body_ctrls.iter().copied());
    variant.extend(internal_phis.iter().copied());
    let mut vw: Vec<NodeId> = carried.iter().chain(internal_phis.iter()).copied().collect();
    while let Some(c) = vw.pop() {
        for &u in &users[c as usize] {
            if u == exit_ctrl || u == region {
                continue;
            }
            if graph.nodes[u as usize].op == Op::Phi
                && !carried_set.contains(&u)
                && !internal_phis.contains(&u)
            {
                continue;
            }
            if variant.insert(u) {
                vw.push(u);
            }
        }
    }
    if variant.contains(&n) || graph.node_opt(n).map(|x| x.ty) != Some(iv_ty) {
        return false;
    }

    // Side-effect screen across all nodes in the loop body.
    let edge_anchors: FxHashSet<NodeId> = crate::ir::exception_edge_anchors(graph)
        .into_iter()
        .collect();
    let in_loop_ctrl = |c: NodeId| c == region || c == if_node || body_ctrls.contains(&c);
    let mut deopt_reads: Vec<NodeId> = Vec::new();
    let mut deopt_guards: Vec<NodeId> = Vec::new();
    for id in 0..graph.nodes.len() {
        let nid = id as NodeId;
        let nd = &graph.nodes[id];
        let op = &nd.op;
        if matches!(
            op,
            Op::Store(_)
                | Op::Call { .. }
                | Op::IndyBridge { .. }
                | Op::MultiNewArray { .. }
                | Op::NewCp { .. }
                | Op::ConstString { .. }
                | Op::ConstClass { .. }
                | Op::LoadStatic { .. }
                | Op::StoreStatic { .. }
                | Op::New { .. }
                | Op::NewArray { .. }
                | Op::ArrayLength
                | Op::ArrayLoad(_)
                | Op::ArrayStore(_)
                | Op::ByteArrayCopy
                | Op::Guard { .. }
                | Op::MonitorEnter
                | Op::MonitorExit
        ) {
            let pinned = match op.memory_shape() {
                Some(shape) => nd.inputs.len() >= shape.min_full_arity,
                None => matches!(op, Op::Guard { .. }),
            };
            let ctrl = if pinned {
                nd.inputs.first().copied().unwrap_or(NO_NODE)
            } else {
                NO_NODE
            };
            let in_loop = if ctrl == NO_NODE {
                variant.contains(&nid)
            } else {
                in_loop_ctrl(ctrl)
            };
            if !in_loop {
                continue;
            }
            if nd.is_volatile_access() || edge_anchors.contains(&nid) || !pinned {
                return false;
            }
            if matches!(op, Op::ArrayLoad(_) | Op::ArrayLength | Op::StrCharDecode)
                || matches!(
                    op,
                    Op::Unbox { op: uop, .. } if uop.is_load() && !uop.is_ffm_element_read()
                )
            {
                deopt_reads.push(nid);
                continue;
            }
            if matches!(op, Op::Guard { .. })
                && nd.inputs.get(1).is_some_and(|&c| {
                    c != NO_NODE
                        && variant.contains(&c)
                        && !matches!(graph.nodes.get(c as usize).map(|x| &x.op), Some(Op::Const(0)))
                })
            {
                deopt_guards.push(nid);
                continue;
            }
            return false;
        } else if matches!(op, Op::Load(_)) {
            let pinned = op
                .memory_shape()
                .is_some_and(|shape| nd.inputs.len() >= shape.min_full_arity);
            let ctrl = if pinned {
                nd.inputs.first().copied().unwrap_or(NO_NODE)
            } else {
                NO_NODE
            };
            let in_loop = if ctrl == NO_NODE {
                variant.contains(&nid)
            } else {
                in_loop_ctrl(ctrl)
            };
            if in_loop {
                if nd.is_volatile_access() || edge_anchors.contains(&nid) {
                    return false;
                }
                if !crate::ir_lower::node_cannot_deopt(graph, nd) {
                    if !pinned {
                        return false;
                    }
                    deopt_reads.push(nid);
                }
            }
        }
    }

    // Backward closure of `to_clone` starting from `cond`, carried back values,
    // `body_ctrls`, `internal_phis`, `deopt_reads`, and `deopt_guards`.
    let mut seeds: Vec<NodeId> = vec![cond];
    for &p in &carried {
        seeds.push(graph.nodes[p as usize].inputs[back_slot]);
    }
    seeds.extend(body_ctrls.iter().copied());
    seeds.extend(internal_phis.iter().copied());
    seeds.extend(deopt_reads.iter().copied());
    seeds.extend(deopt_guards.iter().copied());

    let mut to_clone: FxHashSet<NodeId> = FxHashSet::default();
    let mut cw = seeds;
    while let Some(c) = cw.pop() {
        if c == NO_NODE
            || c as usize >= graph.nodes.len()
            || c == region
            || c == if_node
            || carried_set.contains(&c)
            || (!body_ctrls.contains(&c) && !internal_phis.contains(&c) && !variant.contains(&c))
        {
            continue;
        }
        if to_clone.contains(&c) {
            continue;
        }
        let cn = &graph.nodes[c as usize];
        let allowed = body_ctrls.contains(&c)
            || internal_phis.contains(&c)
            || unroll_body_node_clonable(graph, c)
            || deopt_reads.contains(&c)
            || deopt_guards.contains(&c);
        if !allowed {
            return false;
        }
        to_clone.insert(c);
        for &inp in &cn.inputs {
            cw.push(inp);
        }
    }

    if deopt_reads.iter().any(|r| !to_clone.contains(r))
        || deopt_guards.iter().any(|g| !to_clone.contains(g))
    {
        return false;
    }
    // Defer diamond loops reading constant/bounds-proven arrays (or
    // invariant arrays indexed by a small power-of-two mask that
    // `plant_mask_predicates` will guard) to
    // `opcost_typecheck_virt2::unroll_cfg_main_post_loops`.
    if !graph.osr_compile
        && !graph.cfg_main_post_unroll_attempted
        && super::main_post_unroll_enabled()
        && deopt_reads.iter().any(|&r| {
            let nd = &graph.nodes[r as usize];
            crate::ir_lower::const_array_bounds_proven(graph, nd)
                || (matches!(nd.op, Op::ArrayLoad(_))
                    && !nd.is_volatile_access()
                    && nd.inputs.len() >= 4
                    && !to_clone.contains(&nd.inputs[2])
                    && !carried_set.contains(&nd.inputs[2])
                    && graph.node_opt(nd.inputs[3]).is_some_and(|idxn| {
                        idxn.op == Op::And
                            && idxn.ty == IrType::Int
                            && idxn.inputs.len() == 2
                            && idxn.inputs.iter().any(|&c_id| {
                                graph.node_opt(c_id).is_some_and(|cn| {
                                    cn.ty == IrType::Int
                                        && matches!(cn.op, Op::Const(m) if m > 0 && m <= 15 && (m & (m + 1)) == 0)
                                })
                            })
                    }))
        })
    {
        return false;
    }
    let factor = partial_unroll_factor();
    if factor < 2 || to_clone.is_empty() || to_clone.len() > UNROLL_MAX_BODY || to_clone.len() * factor > UNROLL_MAX_TOTAL_WIDE {
        return false;
    }

    // No stray pinned nodes and no non-control escapes.
    for id in 0..graph.nodes.len() {
        let nid = id as NodeId;
        let nd = &graph.nodes[id];
        if nd.op == Op::Dead || nd.op.is_control() || to_clone.contains(&nid) || carried_set.contains(&nid) {
            continue;
        }
        if nd.inputs.first().copied().is_some_and(in_loop_ctrl) {
            return false;
        }
    }
    for &d in &to_clone {
        for &u in &users[d as usize] {
            if !(to_clone.contains(&u)
                || carried_set.contains(&u)
                || u == if_node
                || (d == back_ctrl && u == region))
            {
                return false;
            }
        }
    }

    // Frame plan check when any cloned node can deopt.
    let any_deopt = to_clone.iter().any(|&c| {
        graph
            .node_opt(c)
            .is_some_and(|nd| !crate::ir_lower::node_cannot_deopt(graph, nd))
    });
    let frames: Option<Vec<(u32, SafepointSnapshot)>> = if any_deopt {
        let mut in_loop_all = to_clone.clone();
        in_loop_all.insert(region);
        in_loop_all.insert(if_node);
        in_loop_all.insert(exit_ctrl);
        in_loop_all.extend(carried.iter().copied());
        let Ok(plan) = plan_copy_frames_in(graph, &to_clone, Some(&in_loop_all)) else {
            return false;
        };
        let stale = plan.iter().any(|(_, sp)| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&v| {
                    v != NO_NODE
                        && variant.contains(&v)
                        && !to_clone.contains(&v)
                        && !carried_set.contains(&v)
                })
        });
        if stale {
            return false;
        }
        Some(plan)
    } else {
        None
    };

    // Deterministic topological order (sorted by NodeId so Guard/Load/Unbox relative order holds).
    let Some(order) = super::opcost_typecheck_virt2::topo_sort_clone_set(graph, &to_clone) else {
        return false;
    };

    // ── Graph mutation (cannot fail past this line) ─────────────────
    if let Some(plan) = frames.as_deref() {
        install_copy_frames(graph, plan, &FxHashMap::default(), &order, true);
    }

    let d = (factor as i64 - 1) * s;
    let dc = graph.add(Op::Const(d), iv_ty, vec![], None);
    let lim = graph.add(Op::Sub, iv_ty, vec![n, dc], None);
    let ok = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![lim, n], None);
    let if_pre = graph.add(Op::If, IrType::Control, vec![entry_pred, ok], None);
    let into_main = graph.add(Op::Proj(0), IrType::Control, vec![if_pre], None);
    let skip_main = graph.add(Op::Proj(1), IrType::Control, vec![if_pre], None);

    let main = graph.add(Op::Merge, IrType::Control, vec![into_main], None);
    let main_phis: Vec<NodeId> = carried
        .iter()
        .map(|&p| {
            let (ty, init) = (graph.nodes[p as usize].ty, graph.nodes[p as usize].inputs[1]);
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
    let mut cur: Vec<NodeId> = main_phis.clone();
    let mut prev_ctrl = main_stay;

    for k in 0..factor {
        let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        subst.insert(region, prev_ctrl);
        subst.insert(stay_proj, prev_ctrl);
        for (&p, &v) in carried.iter().zip(cur.iter()) {
            subst.insert(p, v);
        }
        let mut iter_clones: Vec<NodeId> = Vec::with_capacity(order.len());
        for &node in &order {
            if node == stay_proj {
                continue;
            }
            let (op, ty, pc, volatile) = {
                let nd = &graph.nodes[node as usize];
                (nd.op.clone(), nd.ty, nd.bytecode_pc, nd.volatile_access)
            };
            let inputs: Vec<NodeId> = graph.nodes[node as usize]
                .inputs
                .iter()
                .map(|&i| subst.get(&i).copied().unwrap_or(i))
                .collect();
            let clone = graph.add(op, ty, inputs, if frames.is_some() { pc } else { None });
            if volatile {
                graph.set_volatile_access(clone);
            }
            if frames.is_some() {
                if let Some(&decl) = graph.field_decl_class.get(&node) {
                    graph.field_decl_class.insert(clone, decl);
                }
                if let Some(&row) = graph.field_rows.get(&node) {
                    graph.field_rows.insert(clone, row);
                }
                if let Some(&row_pc) = graph.field_row_pcs.get(&node) {
                    graph.field_row_pcs.insert(clone, row_pc);
                }
            }
            if let Some(&cid) = graph.exact_if_nonnull.get(&node) {
                graph.exact_if_nonnull.insert(clone, cid);
            }
            subst.insert(node, clone);
            iter_clones.push(clone);
        }
        if let Some(plan) = frames.as_deref() {
            install_copy_frames(graph, plan, &subst, &iter_clones, false);
        }
        prev_ctrl = subst.get(&back_ctrl).copied().unwrap_or(prev_ctrl);
        cur = back_val
            .iter()
            .map(|bv| subst.get(bv).copied().unwrap_or(*bv))
            .collect();
        let step = graph.add(Op::Const((k as i64 + 1) * s), iv_ty, vec![], None);
        cur[iv_pos] = graph.add(Op::Add, iv_ty, vec![iv_main, step], None);
    }

    graph.push_input(main, prev_ctrl);
    for (&mp, &v) in main_phis.iter().zip(cur.iter()) {
        graph.push_input(mp, v);
    }

    let join = graph.add(Op::Merge, IrType::Control, vec![main_exit, skip_main], None);
    let joined: Vec<NodeId> = carried
        .iter()
        .zip(main_phis.iter())
        .map(|(&p, &mp)| {
            let (ty, init) = (graph.nodes[p as usize].ty, graph.nodes[p as usize].inputs[1]);
            graph.add(Op::Phi, ty, vec![join, mp, init], None)
        })
        .collect();
    graph.set_input(region, 0, join);
    for (&p, &j) in carried.iter().zip(joined.iter()) {
        graph.set_input(p, 1, j);
    }
    graph.partially_unrolled_headers.extend([region, main]);
    if dbg {
        eprintln!(
            "[DBG_UNROLL] diamond main/post unrolled (region {region}, factor {factor}, stride {s}, {} nodes/copy)",
            order.len()
        );
    }
    true
}
