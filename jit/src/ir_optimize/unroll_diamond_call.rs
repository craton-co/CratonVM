// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Partial (`main`/`post`) unrolling for counted loops with small acyclic
//! diamond bodies (`virt2`, `typeCheck`):
//! - Loop header has a single counted exit `If(iv < bound)` (or `<=`),
//!   with constant stride `+1`.
//! - Body control flow from `body_proj` to `back_ctrl` is a small acyclic DAG
//!   (<= 24 control nodes, no inner loops or early exits).
//! - Unrolls `main` loop by `4x` (or `2x`) with per-copy `SafepointSnapshot`s
//!   on deopt-capable nodes, feeding the untouched scalar `post` loop.

use crate::ir::{CmpOp, Graph, IrType, NodeId, Op, SafepointSnapshot, NO_NODE};
use crate::ir_lower::node_cannot_deopt;
use rustc_hash::{FxHashMap, FxHashSet};

const DIAMOND_MAX_BODY_CTRLS: usize = 24;
const DIAMOND_MAX_UNROLLED_NODES: usize = 180;

struct DiamondPlan {
    region: NodeId,
    entry_ctrl: NodeId,
    back_ctrl: NodeId,
    if_node: NodeId,
    body_proj: NodeId,
    exit_ctrl: NodeId,
    iv_phi: NodeId,
    bound: NodeId,
    strict: bool,
    header_phis: Vec<(NodeId, NodeId, NodeId)>, // (phi, init, back)
    body_ctrls: Vec<NodeId>,                    // topologically sorted, starts with body_proj, ends with back_ctrl
    body_nodes: Vec<NodeId>,                    // topologically sorted data/mem/guard/call nodes in body
    factor: usize,
}

fn const_i64(graph: &Graph, id: NodeId) -> Option<i64> {
    match graph.node_opt(id)?.op {
        Op::Const(v) => Some(v),
        _ => None,
    }
}

fn is_control_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Start | Op::If | Op::Proj(_) | Op::Merge | Op::Region | Op::Switch { .. }
    )
}

fn find_unique_snapshot(graph: &Graph, n: &crate::ir::Node) -> Option<u32> {
    if let Some(si) = n.frame_snapshot {
        let sp = graph.safepoints.get(si as usize)?;
        if sp.is_splice_state() || sp.post_call_only || sp.sb_virtual_nodes().next().is_some() {
            return None;
        }
        return Some(si);
    }
    let pc = n.bytecode_pc?;
    let mut found: Option<u32> = None;
    for (idx, sp) in graph.safepoints.iter().enumerate() {
        if sp.bci == pc && !sp.is_splice_state() && !sp.post_call_only {
            if found.is_some() || sp.sb_virtual_nodes().next().is_some() {
                return None;
            }
            found = Some(idx as u32);
        }
    }
    found
}

fn analyze_diamond_loop(
    graph: &Graph,
    region: NodeId,
    users: &[Vec<NodeId>],
) -> Option<DiamondPlan> {
    let rn = graph.node_opt(region)?;
    if !matches!(rn.op, Op::Merge | Op::Region) || rn.inputs.len() != 2 {
        return None;
    }
    let entry_ctrl = rn.inputs[0];
    let back_ctrl = rn.inputs[1];
    if entry_ctrl == NO_NODE || back_ctrl == NO_NODE {
        return None;
    }
    // Single-block loops are handled by `unroll_in`.
    if matches!(graph.node_opt(back_ctrl)?.op, Op::Proj(_))
        && graph.node_opt(back_ctrl)?.input_opt(0).and_then(|ifn| {
            graph.node_opt(ifn)?.input_opt(0)
        }) == Some(region)
    {
        return None;
    }

    // Header must have a single `Op::If` control user and `Op::Phi`s.
    let mut if_node = NO_NODE;
    let mut header_phis: Vec<(NodeId, NodeId, NodeId)> = Vec::new();
    for &u in &users[region as usize] {
        let un = graph.node_opt(u)?;
        if un.op == Op::Dead {
            continue;
        }
        if un.op == Op::If && un.input_opt(0) == Some(region) {
            if if_node != NO_NODE {
                return None;
            }
            if_node = u;
        } else if un.op == Op::Phi && un.input_opt(0) == Some(region) {
            if un.inputs.len() != 3 {
                return None;
            }
            header_phis.push((u, un.inputs[1], un.inputs[2]));
        } else if is_control_op(&un.op) {
            return None;
        }
    }
    if if_node == NO_NODE {
        return None;
    }

    let ifn = graph.node_opt(if_node)?;
    let cond_id = ifn.input_opt(1)?;
    let mut projs = [NO_NODE; 2];
    for &u in &users[if_node as usize] {
        let un = graph.node_opt(u)?;
        match un.op {
            Op::Proj(0) if projs[0] == NO_NODE => projs[0] = u,
            Op::Proj(1) if projs[1] == NO_NODE => projs[1] = u,
            Op::Dead => {}
            _ => return None,
        }
    }
    if projs[0] == NO_NODE || projs[1] == NO_NODE {
        return None;
    }

    // Walk forward from each projection to determine which enters the loop body reaching `back_ctrl`.
    let reaches_back = |start_proj: NodeId| -> bool {
        let mut vis: FxHashSet<NodeId> = FxHashSet::default();
        let mut stack = vec![start_proj];
        while let Some(c) = stack.pop() {
            if !vis.insert(c) {
                continue;
            }
            if c == back_ctrl {
                return true;
            }
            for &u in &users[c as usize] {
                let Some(un) = graph.node_opt(u) else {
                    continue;
                };
                if u != region && is_control_op(&un.op) {
                    stack.push(u);
                }
            }
        }
        false
    };
    if !reaches_back(projs[0]) {
        return None;
    }
    if reaches_back(projs[1]) {
        return None;
    }
    let (body_proj, exit_ctrl, body_is_true) = if reaches_back(projs[0]) && !reaches_back(projs[1])
    {
        (projs[0], projs[1], true)
    } else if reaches_back(projs[1]) && !reaches_back(projs[0]) {
        (projs[1], projs[0], false)
    } else {
        return None;
    };
    if !body_is_true {
        return None;
    }

    // Parse `Cmp(Lt | Le, iv_phi, bound)` (or flipped `Gt | Ge`).
    let cond = graph.node_opt(cond_id)?;
    let (strict, iv_phi, bound) = match cond.op {
        Op::Cmp(CmpOp::Lt) => (true, cond.input_opt(0)?, cond.input_opt(1)?),
        Op::Cmp(CmpOp::Le) => (false, cond.input_opt(0)?, cond.input_opt(1)?),
        Op::Cmp(CmpOp::Gt) => (true, cond.input_opt(1)?, cond.input_opt(0)?),
        Op::Cmp(CmpOp::Ge) => (false, cond.input_opt(1)?, cond.input_opt(0)?),
        _ => return None,
    };
    let iv_back = header_phis
        .iter()
        .find(|&&(p, _, _)| p == iv_phi)
        .map(|&(_, _, b)| b)?;
    if graph.node_opt(iv_phi)?.ty != IrType::Int || graph.node_opt(bound)?.ty != IrType::Int {
        return None;
    }
    // Require stride == +1: `iv_back = Add(iv_phi, Const(1))`.
    let iv_back_n = graph.node_opt(iv_back)?;
    if iv_back_n.op != Op::Add || iv_back_n.inputs.len() != 2 {
        return None;
    }
    let step_ok = (iv_back_n.inputs[0] == iv_phi && const_i64(graph, iv_back_n.inputs[1]) == Some(1))
        || (iv_back_n.inputs[1] == iv_phi && const_i64(graph, iv_back_n.inputs[0]) == Some(1));
    if !step_ok {
        return None;
    }

    // Collect all body control nodes reachable from `body_proj` without leaving to `region`.
    let mut ctrl_set: FxHashSet<NodeId> = FxHashSet::default();
    let mut stack = vec![body_proj];
    while let Some(c) = stack.pop() {
        if !ctrl_set.insert(c) {
            continue;
        }
        if ctrl_set.len() > DIAMOND_MAX_BODY_CTRLS {
            return None;
        }
        for &u in &users[c as usize] {
            let un = graph.node_opt(u)?;
            if u == region {
                if c != back_ctrl {
                    return None;
                }
                continue;
            }
            if is_control_op(&un.op) {
                if matches!(un.op, Op::Switch { .. } | Op::Start) {
                    return None;
                }
                stack.push(u);
            }
        }
    }
    if !ctrl_set.contains(&back_ctrl) {
        return None;
    }
    // Every control node in `ctrl_set` (except `body_proj`) must have ALL control preds inside `ctrl_set`,
    // and every control node in `ctrl_set` except `back_ctrl` must have >= 1 control succ in `ctrl_set`
    // and NO users outside `ctrl_set` (except `back_ctrl` -> `region`).
    for &c in &ctrl_set {
        let cn = graph.node_opt(c)?;
        if c != body_proj {
            for &inp in &cn.inputs {
                if !ctrl_set.contains(&inp) && graph.node_opt(inp).is_some_and(|n| is_control_op(&n.op)) {
                    return None;
                }
            }
            if matches!(cn.op, Op::Merge | Op::Region) && cn.inputs.is_empty() {
                return None;
            }
        }
        if c == back_ctrl {
            let ctrl_users: Vec<NodeId> = users[c as usize]
                .iter()
                .copied()
                .filter(|&u| graph.node_opt(u).is_some_and(|un| is_control_op(&un.op)))
                .collect();
            if ctrl_users != [region] {
                return None;
            }
        } else {
            let mut has_ctrl_succ = false;
            for &u in &users[c as usize] {
                let un = graph.node_opt(u)?;
                if is_control_op(&un.op) {
                    if !ctrl_set.contains(&u) {
                        return None;
                    }
                    has_ctrl_succ = true;
                }
            }
            if !has_ctrl_succ {
                return None;
            }
        }
    }

    // Topological sort of `ctrl_set` (detects any inner cycle!).
    let mut indeg: FxHashMap<NodeId, usize> = FxHashMap::default();
    for &c in &ctrl_set {
        let deg = if c == body_proj {
            0
        } else {
            graph.node_opt(c)?
                .inputs
                .iter()
                .filter(|&&inp| ctrl_set.contains(&inp))
                .count()
        };
        indeg.insert(c, deg);
    }
    let mut body_ctrls: Vec<NodeId> = Vec::with_capacity(ctrl_set.len());
    let mut ready = vec![body_proj];
    while let Some(c) = ready.pop() {
        body_ctrls.push(c);
        for &u in &users[c as usize] {
            if !ctrl_set.contains(&u) {
                continue;
            }
            if let Some(d) = indeg.get_mut(&u) {
                *d -= 1;
                if *d == 0 {
                    ready.push(u);
                }
            }
        }
    }
    if body_ctrls.len() != ctrl_set.len() || body_ctrls.last().copied() != Some(back_ctrl) {
        return None;
    }

    // Collect body data/mem/guard/call nodes:
    // 1. Nodes pinned to `ctrl_set` (including `Op::Phi` on merges in `ctrl_set`).
    let mut body_set: FxHashSet<NodeId> = FxHashSet::default();
    let mut work: Vec<NodeId> = Vec::new();
    for &c in &body_ctrls {
        for &u in &users[c as usize] {
            let un = graph.node_opt(u)?;
            if un.op == Op::Dead || is_control_op(&un.op) {
                continue;
            }
            if un.input_opt(0) == Some(c) && body_set.insert(u) {
                work.push(u);
            }
        }
    }
    // 2. Include header phi back-edge values (`back`), and any pure nodes inside the loop
    //    (defined on `header` phis or `body_set`).
    let header_phi_set: FxHashSet<NodeId> = header_phis.iter().map(|&(p, _, _)| p).collect();
    for &(_, _, b) in &header_phis {
        if !header_phi_set.contains(&b) && graph.node_opt(b).is_some_and(|bn| !matches!(bn.op, Op::Const(_) | Op::Param(_) | Op::Proj(_))) {
            // Only add if it depends on `header_phi_set` or `body_set` or `ctrl_set` (not loop-invariant).
            work.push(b);
        }
    }
    let mut depends_in_loop: FxHashMap<NodeId, bool> = FxHashMap::default();
    fn is_loop_variant(
        graph: &Graph,
        id: NodeId,
        header_phi_set: &FxHashSet<NodeId>,
        ctrl_set: &FxHashSet<NodeId>,
        body_set: &FxHashSet<NodeId>,
        cache: &mut FxHashMap<NodeId, bool>,
        visiting: &mut FxHashSet<NodeId>,
    ) -> bool {
        if let Some(&res) = cache.get(&id) {
            return res;
        }
        if header_phi_set.contains(&id) || ctrl_set.contains(&id) || body_set.contains(&id) {
            cache.insert(id, true);
            return true;
        }
        if !visiting.insert(id) {
            return false;
        }
        let Some(n) = graph.node_opt(id) else {
            return false;
        };
        if matches!(
            n.op,
            Op::Start | Op::Param(_) | Op::Const(_) | Op::ConstF(_) | Op::Proj(_) | Op::Merge | Op::Region | Op::Phi
        ) {
            visiting.remove(&id);
            cache.insert(id, false);
            return false;
        }
        let res = n.inputs.iter().any(|&inp| {
            inp != NO_NODE
                && is_loop_variant(graph, inp, header_phi_set, ctrl_set, body_set, cache, visiting)
        });
        visiting.remove(&id);
        cache.insert(id, res);
        res
    }
    let mut visiting = FxHashSet::default();
    for &c in &body_ctrls {
        if let Some(cn) = graph.node_opt(c) {
            if matches!(cn.op, Op::If) {
                if let Some(cond) = cn.input_opt(1) {
                    if is_loop_variant(
                        graph,
                        cond,
                        &header_phi_set,
                        &ctrl_set,
                        &body_set,
                        &mut depends_in_loop,
                        &mut visiting,
                    ) && !header_phi_set.contains(&cond)
                        && !ctrl_set.contains(&cond)
                        && body_set.insert(cond)
                    {
                        work.push(cond);
                    }
                }
            }
        }
    }
    for &(_, _, b) in &header_phis {
        if is_loop_variant(
            graph,
            b,
            &header_phi_set,
            &ctrl_set,
            &body_set,
            &mut depends_in_loop,
            &mut visiting,
        ) && !header_phi_set.contains(&b)
            && body_set.insert(b)
        {
            work.push(b);
        }
    }
    while let Some(id) = work.pop() {
        let Some(n) = graph.node_opt(id) else {
            continue;
        };
        for &inp in &n.inputs {
            if inp == NO_NODE || body_set.contains(&inp) || header_phi_set.contains(&inp) || ctrl_set.contains(&inp) {
                continue;
            }
            if is_loop_variant(
                graph,
                inp,
                &header_phi_set,
                &ctrl_set,
                &body_set,
                &mut depends_in_loop,
                &mut visiting,
            ) {
                if !graph.node_opt(inp)?.op.is_pure() {
                    return None;
                }
                if body_set.insert(inp) {
                    work.push(inp);
                }
            }
        }
    }
    if header_phi_set.contains(&bound) || body_set.contains(&bound) || ctrl_set.contains(&bound) {
        return None;
    }

    // Check every node in `body_set`: allowed ops, no external users, valid snapshots.
    let edge_anchors: FxHashSet<NodeId> =
        crate::ir::exception_edge_anchors(graph).into_iter().collect();
    for &id in &body_set {
        if edge_anchors.contains(&id) {
            return None;
        }
        let n = graph.node_opt(id)?;
        let op_ok = n.op.is_pure()
            || n.op == Op::Phi
            || matches!(
                n.op,
                Op::ArrayLoad(_) | Op::ArrayLength | Op::Guard { .. } | Op::Call { .. }
            )
            || (matches!(n.op, Op::Load(_)) && !n.is_volatile_access())
            || matches!(
                n.op,
                Op::Unbox { op: uop, .. } if uop.is_load()
            );
        if !op_ok {
            return None;
        }
        // No user outside `body_set`, `ctrl_set`, or `header` back-edges.
        for &u in &users[id as usize] {
            if body_set.contains(&u) || ctrl_set.contains(&u) {
                continue;
            }
            let is_header_back = header_phis
                .iter()
                .any(|&(p, _, b)| u == p && b == id);
            if !is_header_back {
                return None;
            }
        }
        let check_snapshot_slots = |sp: &SafepointSnapshot,
                                    depends_in_loop: &mut FxHashMap<NodeId, bool>,
                                    visiting: &mut FxHashSet<NodeId>|
         -> bool {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .all(|&v| {
                    v == NO_NODE
                        || body_set.contains(&v)
                        || header_phi_set.contains(&v)
                        || !is_loop_variant(
                            graph,
                            v,
                            &header_phi_set,
                            &ctrl_set,
                            &body_set,
                            depends_in_loop,
                            visiting,
                        )
                })
        };
        if !node_cannot_deopt(graph, n) {
            let si = find_unique_snapshot(graph, n)?;
            let sp = &graph.safepoints[si as usize];
            if !check_snapshot_slots(sp, &mut depends_in_loop, &mut visiting) {
                return None;
            }
        }
        if matches!(n.op, Op::Call { .. }) {
            for sp in graph.safepoints.iter().filter(|sp| sp.post_call_of == id) {
                if sp.is_splice_state()
                    || sp.sb_virtual_nodes().next().is_some()
                    || !check_snapshot_slots(sp, &mut depends_in_loop, &mut visiting)
                {
                    return None;
                }
            }
        }
    }

    // Topologically order `body_set`, preserving intra-block impure/guard order.
    let body_nodes = super::opcost_typecheck_virt2::topo_sort_clone_set(graph, &body_set)?;

    let per_copy = body_ctrls.len() + body_nodes.len();
    let factor = if per_copy * 4 <= DIAMOND_MAX_UNROLLED_NODES {
        4
    } else if per_copy * 2 <= DIAMOND_MAX_UNROLLED_NODES {
        2
    } else {
        return None;
    };

    Some(DiamondPlan {
        region,
        entry_ctrl,
        back_ctrl,
        if_node,
        body_proj,
        exit_ctrl,
        iv_phi,
        bound,
        strict,
        header_phis,
        body_ctrls,
        body_nodes,
        factor,
    })
}

fn clone_node_with_subst(
    graph: &mut Graph,
    orig: NodeId,
    subst: &FxHashMap<NodeId, NodeId>,
) -> NodeId {
    let (op, ty, orig_inputs, pc) = {
        let n = &graph.nodes[orig as usize];
        (n.op.clone(), n.ty, n.inputs.clone(), n.bytecode_pc)
    };
    let inputs: Vec<NodeId> = orig_inputs
        .iter()
        .map(|&inp| subst.get(&inp).copied().unwrap_or(inp))
        .collect();
    let clone = graph.add(op, ty, inputs, pc);
    if graph.final_java_field_reads.contains(&orig) {
        graph.final_java_field_reads.insert(clone);
    }
    if graph.byte_array_nodes.contains(&orig) {
        graph.byte_array_nodes.insert(clone);
    }
    if let Some(&decl) = graph.field_decl_class.get(&orig) {
        graph.field_decl_class.insert(clone, decl);
    }
    if let Some(&row) = graph.field_rows.get(&orig) {
        graph.field_rows.insert(clone, row);
    }
    if let Some(&row_pc) = graph.field_row_pcs.get(&orig) {
        graph.field_row_pcs.insert(clone, row_pc);
    }
    clone
}

fn copy_snapshot(
    graph: &mut Graph,
    si: u32,
    subst: &FxHashMap<NodeId, NodeId>,
) -> u32 {
    let sp = graph.safepoints[si as usize].clone();
    let map = |v: NodeId| -> NodeId {
        if v == NO_NODE {
            NO_NODE
        } else {
            subst.get(&v).copied().unwrap_or(v)
        }
    };
    let mut copy = SafepointSnapshot::new(
        sp.bci,
        sp.locals.iter().copied().map(map).collect(),
        sp.stack.iter().copied().map(map).collect(),
        sp.monitors.iter().copied().map(map).collect(),
    );
    copy.monitor_elided_mask = sp.monitor_elided_mask;
    copy.copy_frame = true;
    graph.safepoints.push(copy);
    (graph.safepoints.len() - 1) as u32
}

pub(in crate::ir_optimize) fn try_partial_unroll_diamond_loop(
    graph: &mut Graph,
    region: NodeId,
    users: &[Vec<NodeId>],
) -> bool {
    if graph.partially_unrolled_headers.contains(&region) {
        return false;
    }
    let Some(plan) = analyze_diamond_loop(graph, region, users) else {
        return false;
    };
    let has_call = plan.body_nodes.iter().any(|&id| {
        matches!(
            graph.nodes[id as usize].op,
            Op::Call { .. } | Op::IndyBridge { .. }
        )
    });
    let has_masked_array_load = plan.body_nodes.iter().any(|&id| {
        let n = &graph.nodes[id as usize];
        matches!(n.op, Op::ArrayLoad(_))
            && n.inputs.len() >= 4
            && crate::ir_check_elim::const_mask_of(graph, n.inputs[3])
                .is_some_and(|m| m >= 0)
    });
    if !has_call && has_masked_array_load {
        return false;
    }
    // If an unconditional masked `ArrayLoad` on an invariant array lacks its
    // preheader length guard and `region` has a header safepoint, let `w7`
    // plant it first before unrolling 4x.
    if graph.nodes[region as usize].bytecode_pc.is_some() {
        let mut awaits_w7 = false;
        for &id in &plan.body_nodes {
            let n = &graph.nodes[id as usize];
            if matches!(n.op, Op::ArrayLoad(_)) && n.inputs.len() >= 4 {
                let arr = n.inputs[2];
                let idx = n.inputs[3];
                let ctrl = n.inputs[0];
                let inv_arr = !plan.header_phis.iter().any(|&(p, _, _)| p == arr)
                    && !plan.body_nodes.contains(&arr);
                if inv_arr && ctrl == plan.body_proj {
                    if let Some(m) = crate::ir_check_elim::const_mask_of(graph, idx) {
                        if super::w7_trap_free_preheader::entry_mask_guard(
                            graph,
                            plan.entry_ctrl,
                            arr,
                            m,
                        )
                        .is_none()
                        {
                            awaits_w7 = true;
                            break;
                        }
                    }
                }
            }
        }
        if awaits_w7 {
            return false;
        }
    }
    let Some(iv_idx) = plan
        .header_phis
        .iter()
        .position(|&(p, _, _)| p == plan.iv_phi)
    else {
        return false;
    };
    let k = plan.factor;

    // Preheader min-bound check: `bound >= i32::MIN + k` so `bound - (k - 1)` never overflows.
    let min_c = graph.add(
        Op::Const(i64::from(i32::MIN) + k as i64),
        IrType::Int,
        vec![],
        None,
    );
    let min_ok = graph.add(
        Op::Cmp(CmpOp::Ge),
        IrType::Int,
        vec![plan.bound, min_c],
        None,
    );
    let pre_if = graph.add(
        Op::If,
        IrType::Control,
        vec![plan.entry_ctrl, min_ok],
        None,
    );
    let main_pre = graph.add(Op::Proj(0), IrType::Control, vec![pre_if], None);
    let skip_main = graph.add(Op::Proj(1), IrType::Control, vec![pre_if], None);

    let span_c = graph.add(Op::Const((k - 1) as i64), IrType::Int, vec![], None);
    let limit = graph.add(Op::Sub, IrType::Int, vec![plan.bound, span_c], None);

    let main_header = graph.add(Op::Merge, IrType::Control, vec![main_pre, NO_NODE], None);
    let mut main_phis: Vec<NodeId> = Vec::with_capacity(plan.header_phis.len());
    for &(orig_p, init_v, _) in &plan.header_phis {
        let ty = graph.nodes[orig_p as usize].ty;
        let mp = graph.add(Op::Phi, ty, vec![main_header, init_v, NO_NODE], None);
        main_phis.push(mp);
    }
    let main_iv = main_phis[iv_idx];
    let cmp_op = if plan.strict { CmpOp::Lt } else { CmpOp::Le };
    let main_cmp = graph.add(Op::Cmp(cmp_op), IrType::Int, vec![main_iv, limit], None);
    let main_if = graph.add(
        Op::If,
        IrType::Control,
        vec![main_header, main_cmp],
        None,
    );
    let main_body_entry = graph.add(Op::Proj(0), IrType::Control, vec![main_if], None);
    let main_exit = graph.add(Op::Proj(1), IrType::Control, vec![main_if], None);

    let orig_sp_len = graph.safepoints.len();
    let mut cur_entry = main_body_entry;
    let mut cur_vals: Vec<NodeId> = main_phis.clone();
    for _j in 0..k {
        let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        subst.insert(plan.body_proj, cur_entry);
        for (idx, &(orig_p, _, _)) in plan.header_phis.iter().enumerate() {
            subst.insert(orig_p, cur_vals[idx]);
        }
        for &c in &plan.body_ctrls {
            if c == plan.body_proj {
                continue;
            }
            let cc = clone_node_with_subst(graph, c, &subst);
            subst.insert(c, cc);
        }
        let mut snap_cache: FxHashMap<u32, u32> = FxHashMap::default();
        for &n in &plan.body_nodes {
            let cn = clone_node_with_subst(graph, n, &subst);
            subst.insert(n, cn);
            if !node_cannot_deopt(graph, &graph.nodes[n as usize]) {
                if let Some(orig_si) = find_unique_snapshot(graph, &graph.nodes[n as usize]) {
                    let new_si = *snap_cache
                        .entry(orig_si)
                        .or_insert_with(|| copy_snapshot(graph, orig_si, &subst));
                    graph.set_node_frame_snapshot(cn, new_si);
                }
            }
        }
        // Clone any `post_call_only` snapshots belonging to `Op::Call` nodes in `body_nodes`
        // once all cloned `body_nodes` are in `subst`.
        let post_calls: Vec<(usize, NodeId)> = (0..orig_sp_len)
            .filter_map(|sp_idx| {
                let target = graph.safepoints[sp_idx].post_call_of;
                (target != NO_NODE
                    && matches!(graph.nodes[target as usize].op, Op::Call { .. }))
                .then(|| subst.get(&target).copied().map(|cn| (sp_idx, cn)))
                .flatten()
            })
            .collect();
        for (sp_idx, cn) in post_calls {
            let new_si = copy_snapshot(graph, sp_idx as u32, &subst);
            let sp_mut = &mut graph.safepoints[new_si as usize];
            sp_mut.post_call_only = true;
            sp_mut.post_call_of = cn;
            sp_mut.copy_frame = true;
        }
        // Remap non-control data inputs of cloned `body_ctrls` (such as `Op::If`
        // conditions) now that all `body_nodes` clones are in `subst`.
        for &c in &plan.body_ctrls {
            if c == plan.body_proj {
                continue;
            }
            let cc = subst[&c];
            let orig_inputs = graph.nodes[c as usize].inputs.clone();
            for (slot, &inp) in orig_inputs.iter().enumerate() {
                if let Some(&mapped) = subst.get(&inp) {
                    graph.set_input(cc, slot, mapped);
                }
            }
        }
        cur_entry = subst[&plan.back_ctrl];
        for (idx, &(_, _, back_v)) in plan.header_phis.iter().enumerate() {
            cur_vals[idx] = subst.get(&back_v).copied().unwrap_or(back_v);
        }
    }

    graph.set_input(main_header, 1, cur_entry);
    for (idx, &mp) in main_phis.iter().enumerate() {
        graph.set_input(mp, 2, cur_vals[idx]);
    }

    // Wire `post` scalar loop (`plan.region`) after `main`.
    let post_entry = graph.add(
        Op::Merge,
        IrType::Control,
        vec![skip_main, main_exit],
        None,
    );
    graph.set_input(plan.region, 0, post_entry);
    for (idx, &(orig_p, init_v, _)) in plan.header_phis.iter().enumerate() {
        let ty = graph.nodes[orig_p as usize].ty;
        let join_phi = graph.add(
            Op::Phi,
            ty,
            vec![post_entry, init_v, main_phis[idx]],
            None,
        );
        graph.set_input(orig_p, 1, join_phi);
    }

    graph.partially_unrolled_headers.extend([plan.region, main_header]);
    let _ = (plan.if_node, plan.exit_ctrl);
    true
}
