// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Target-neutral 2D `(i, j, k) -> (i, k, j)` loop interchange for zero-initialized
//! `MultiNewArray` integer/long dot-product matrix accumulation.
//!
//! Rewriting `for (i) for (j) { sum = 0; for (k) sum += a[i][k] * b[k][j]; c[i][j] = sum; }`
//! into a rectangularity-guarded `(i, k, j)` nest eliminates strided row-pointer chasing
//! across `b[k]` and exposes a unit-stride inner `j` loop (`c_i[j] += a_ik * b_k[j]`) to
//! `ir_vector_loop` (AVX2 on x86-64, 4x-unrolled NEON `MLA.4S` on AArch64).
//! Any null, ragged, or non-positive-dimension input branches before touching `c`
//! to the untouched `(i, j, k)` loop so exception types and evaluation order match
//! HotSpot byte-for-byte.

use rustc_hash::FxHashSet;

use crate::ir::{CmpOp, Graph, IrType, MemKind, NodeId, Op, NO_NODE};

use super::build_users;

pub(super) fn loop_interchange_2d_enabled() -> bool {
    cratonvm_types::flags::runtime_flag_default_on("CRATONVM_JIT_IR_LOOP_INTERCHANGE_2D")
}

struct MatmulNest {
    c_id: NodeId,
    alloc_bci: usize,
    snap_src_idx: usize,
    a_arr: NodeId,
    b_arr: NodeId,
    bound_n: NodeId,
    bound_m: NodeId,
    bound_k: NodeId,
    elem_ty: IrType,
    elem_kind: MemKind,
    hdr_i: NodeId,
    entry_slot_i: usize,
    pre_i: NodeId,
    phi_i: NodeId,
    phi_mem_i: NodeId,
    exit_j_proj: NodeId,
    phi_mem_j: NodeId,
    row0_osr_upgrade: bool,
    exit_i_ctrl: NodeId,
    slow_loop_nodes: FxHashSet<NodeId>,
}

pub(super) fn interchange_2d_matmul(graph: &mut Graph) -> usize {
    let users = build_users(graph);
    let Some(nest) = find_matmul_nest(graph, &users) else {
        return 0;
    };
    if apply_interchange(graph, &nest) {
        1
    } else {
        0
    }
}

fn step_trivial_merge(graph: &Graph, users: &[Vec<NodeId>], mut ctrl: NodeId) -> NodeId {
    for _ in 0..8 {
        let Some(us) = users.get(ctrl as usize) else {
            break;
        };
        let mut ctrl_users = us.iter().copied().filter(|&u| {
            graph
                .nodes
                .get(u as usize)
                .is_some_and(|n| n.op.is_control())
        });
        let Some(only) = ctrl_users.next() else {
            break;
        };
        if ctrl_users.next().is_some() {
            break;
        };
        let Some(un) = graph.nodes.get(only as usize) else {
            break;
        };
        if matches!(un.op, Op::Merge) && un.inputs.as_slice() == [ctrl] {
            ctrl = only;
        } else {
            break;
        }
    }
    ctrl
}

fn is_const_int(graph: &Graph, id: NodeId, want: i64) -> bool {
    graph
        .nodes
        .get(id as usize)
        .is_some_and(|n| n.ty == IrType::Int && n.op == Op::Const(want))
}

fn is_const_zero(graph: &Graph, id: NodeId, ty: IrType) -> bool {
    graph
        .nodes
        .get(id as usize)
        .is_some_and(|n| n.ty == ty && n.op == Op::Const(0))
}

fn is_inc_one(graph: &Graph, id: NodeId, iv: NodeId) -> bool {
    let Some(n) = graph.nodes.get(id as usize) else {
        return false;
    };
    if n.op != Op::Add || n.ty != IrType::Int || n.inputs.len() != 2 {
        return false;
    }
    (n.inputs[0] == iv && is_const_int(graph, n.inputs[1], 1))
        || (n.inputs[1] == iv && is_const_int(graph, n.inputs[0], 1))
}

/// Match `If [hdr, Cmp]` proving `iv < bound` on one `Proj` and exiting on the other.
/// Returns `(body_proj, exit_proj, bound)`.
fn match_counted_lt_if(
    graph: &Graph,
    users: &[Vec<NodeId>],
    hdr: NodeId,
    iv: NodeId,
) -> Option<(NodeId, NodeId, NodeId)> {
    let mut ctrl_users = users.get(hdr as usize)?.iter().copied().filter(|&u| {
        graph
            .nodes
            .get(u as usize)
            .is_some_and(|n| n.op.is_control() && n.inputs.first() == Some(&hdr))
    });
    let if_id = ctrl_users.next()?;
    if ctrl_users.next().is_some() {
        return None;
    }
    let if_node = graph.nodes.get(if_id as usize)?;
    if if_node.op != Op::If || if_node.inputs.len() != 2 {
        return None;
    }
    let cmp_node = graph.nodes.get(if_node.inputs[1] as usize)?;
    let Op::Cmp(cop) = cmp_node.op else {
        return None;
    };
    if cmp_node.inputs.len() != 2 {
        return None;
    }
    let mut p0 = None;
    let mut p1 = None;
    for &u in users.get(if_id as usize)? {
        if let Some(un) = graph.nodes.get(u as usize) {
            if un.inputs.first() == Some(&if_id) {
                match un.op {
                    Op::Proj(0) => p0 = Some(u),
                    Op::Proj(1) => p1 = Some(u),
                    _ => {}
                }
            }
        }
    }
    let (p0, p1) = (p0?, p1?);
    match cop {
        CmpOp::Lt if cmp_node.inputs[0] == iv => Some((p0, p1, cmp_node.inputs[1])),
        CmpOp::Gt if cmp_node.inputs[1] == iv => Some((p0, p1, cmp_node.inputs[0])),
        CmpOp::Ge if cmp_node.inputs[0] == iv => Some((p1, p0, cmp_node.inputs[1])),
        CmpOp::Le if cmp_node.inputs[1] == iv => Some((p1, p0, cmp_node.inputs[0])),
        _ => None,
    }
}

fn find_matmul_nest(graph: &Graph, users: &[Vec<NodeId>]) -> Option<MatmulNest> {
    for (cid_usize, c_node) in graph.nodes.iter().enumerate() {
        if !matches!(c_node.op, Op::MultiNewArray { .. })
            || c_node.ty != IrType::Ref
            || c_node.inputs.len() != 4
        {
            continue;
        }
        let c_id = cid_usize as NodeId;
        let alloc_ctrl = c_node.inputs[0];
        let rows_dim = c_node.inputs[2];
        let cols_dim = c_node.inputs[3];
        if graph.nodes.get(rows_dim as usize)?.ty != IrType::Int
            || graph.nodes.get(cols_dim as usize)?.ty != IrType::Int
        {
            continue;
        }
        let alloc_bci = c_node.bytecode_pc?;
        let snap_src_idx = c_node
            .frame_snapshot
            .map(|idx| idx as usize)
            .filter(|&idx| {
                graph
                    .safepoints
                    .get(idx)
                    .is_some_and(|s| !s.post_call_only)
            })
            .or_else(|| {
                graph
                    .safepoints
                    .iter()
                    .position(|s| s.bci == alloc_bci && !s.post_call_only)
            })?;
        // Snapshot at `alloc_bci` must only name values defined strictly before `c_id`!
        let snap = &graph.safepoints[snap_src_idx];
        let snap_all_before = snap
            .locals
            .iter()
            .chain(snap.stack.iter())
            .chain(snap.monitors.iter())
            .all(|&v| v == NO_NODE || v < c_id);
        if !snap_all_before {
            continue;
        }

        // Find `hdr_i`: reached from `alloc_ctrl` via optional single-input `Merge`s.
        let pre_i = step_trivial_merge(graph, users, alloc_ctrl);
        let mut hdr_i_opt = None;
        for &u in users.get(pre_i as usize)? {
            if let Some(un) = graph.nodes.get(u as usize) {
                if matches!(un.op, Op::Merge | Op::Region) && un.inputs.len() == 2 {
                    if let Some(pos) = un.inputs.iter().position(|&c| c == pre_i) {
                        hdr_i_opt = Some((u, pos));
                        break;
                    }
                }
            }
        }
        let Some((hdr_i, entry_slot_i)) = hdr_i_opt else {
            continue;
        };
        let back_slot_i = 1 - entry_slot_i;
        let latch_i = graph.nodes[hdr_i as usize].inputs[back_slot_i];

        // Inspect Phis of `hdr_i`: exactly `(phi_i: Int, phi_mem_i: Memory)`.
        let mut phi_i = NO_NODE;
        let mut phi_mem_i = NO_NODE;
        let mut bad_phi = false;
        for &u in users.get(hdr_i as usize)? {
            let un = &graph.nodes[u as usize];
            if un.op == Op::Phi && un.inputs.first() == Some(&hdr_i) {
                if un.inputs.len() != 3 {
                    bad_phi = true;
                    break;
                }
                match un.ty {
                    IrType::Int if phi_i == NO_NODE => phi_i = u,
                    IrType::Memory if phi_mem_i == NO_NODE => phi_mem_i = u,
                    _ => {
                        bad_phi = true;
                        break;
                    }
                }
            }
        }
        if bad_phi || phi_i == NO_NODE || phi_mem_i == NO_NODE {
            continue;
        }
        let phi_i_in = &graph.nodes[phi_i as usize].inputs;
        let phi_mem_i_in = &graph.nodes[phi_mem_i as usize].inputs;
        if !is_const_int(graph, phi_i_in[1 + entry_slot_i], 0)
            || !is_inc_one(graph, phi_i_in[1 + back_slot_i], phi_i)
            || phi_mem_i_in[1 + entry_slot_i] != c_id
        {
            continue;
        }
        let Some((body_i_proj, exit_i_proj, bound_n)) =
            match_counted_lt_if(graph, users, hdr_i, phi_i)
        else {
            continue;
        };
        if bound_n != rows_dim {
            continue;
        }

        // Follow `body_i_proj` to `hdr_j`.
        let pre_j = step_trivial_merge(graph, users, body_i_proj);
        let mut hdr_j_opt = None;
        for &u in users.get(pre_j as usize)? {
            let un = &graph.nodes[u as usize];
            if matches!(un.op, Op::Merge | Op::Region) && un.inputs.len() == 2 {
                if let Some(pos) = un.inputs.iter().position(|&c| c == pre_j) {
                    hdr_j_opt = Some((u, pos));
                    break;
                }
            }
        }
        let Some((hdr_j, entry_slot_j)) = hdr_j_opt else {
            continue;
        };
        let back_slot_j = 1 - entry_slot_j;
        let latch_j = graph.nodes[hdr_j as usize].inputs[back_slot_j];

        let mut phi_j = NO_NODE;
        let mut phi_mem_j = NO_NODE;
        for &u in users.get(hdr_j as usize)? {
            let un = &graph.nodes[u as usize];
            if un.op == Op::Phi && un.inputs.first() == Some(&hdr_j) {
                if un.inputs.len() != 3 {
                    bad_phi = true;
                    break;
                }
                match un.ty {
                    IrType::Int if phi_j == NO_NODE => phi_j = u,
                    IrType::Memory if phi_mem_j == NO_NODE => phi_mem_j = u,
                    _ => {
                        bad_phi = true;
                        break;
                    }
                }
            }
        }
        if bad_phi
            || phi_j == NO_NODE
            || phi_mem_j == NO_NODE
            || phi_mem_i_in[1 + back_slot_i] != phi_mem_j
        {
            continue;
        }
        let phi_j_in = &graph.nodes[phi_j as usize].inputs;
        let phi_mem_j_in = &graph.nodes[phi_mem_j as usize].inputs;
        if !is_const_int(graph, phi_j_in[1 + entry_slot_j], 0)
            || !is_inc_one(graph, phi_j_in[1 + back_slot_j], phi_j)
            || phi_mem_j_in[1 + entry_slot_j] != phi_mem_i
        {
            continue;
        }
        let Some((body_j_proj, exit_j_proj, bound_m)) =
            match_counted_lt_if(graph, users, hdr_j, phi_j)
        else {
            continue;
        };
        if bound_m != cols_dim || step_trivial_merge(graph, users, exit_j_proj) != latch_i {
            continue;
        }

        // Follow `body_j_proj` to `hdr_k`.
        let pre_k = step_trivial_merge(graph, users, body_j_proj);
        let mut hdr_k_opt = None;
        for &u in users.get(pre_k as usize)? {
            let un = &graph.nodes[u as usize];
            if matches!(un.op, Op::Merge | Op::Region) && un.inputs.len() == 2 {
                if let Some(pos) = un.inputs.iter().position(|&c| c == pre_k) {
                    hdr_k_opt = Some((u, pos));
                    break;
                }
            }
        }
        let Some((hdr_k, entry_slot_k)) = hdr_k_opt else {
            continue;
        };
        let back_slot_k = 1 - entry_slot_k;
        let latch_k = graph.nodes[hdr_k as usize].inputs[back_slot_k];

        let mut int_phis_k = Vec::new();
        let mut long_phis_k = Vec::new();
        let mut mem_phi_k = NO_NODE;
        for &u in users.get(hdr_k as usize)? {
            let un = &graph.nodes[u as usize];
            if un.op == Op::Phi && un.inputs.first() == Some(&hdr_k) {
                if un.inputs.len() != 3 {
                    bad_phi = true;
                    break;
                }
                match un.ty {
                    IrType::Int => int_phis_k.push(u),
                    IrType::Long => long_phis_k.push(u),
                    IrType::Memory if mem_phi_k == NO_NODE => mem_phi_k = u,
                    _ => {
                        bad_phi = true;
                        break;
                    }
                }
            }
        }
        if bad_phi {
            continue;
        }
        if mem_phi_k != NO_NODE {
            let mp = &graph.nodes[mem_phi_k as usize].inputs;
            if mp[1 + entry_slot_k] != phi_mem_j {
                continue;
            }
        }

        // Identify `(phi_k, phi_sum, elem_ty, elem_kind)`.
        let mut matched_k = None;
        if int_phis_k.len() == 2 && long_phis_k.is_empty() {
            for &(cand_k, cand_sum) in &[(int_phis_k[0], int_phis_k[1]), (int_phis_k[1], int_phis_k[0])] {
                let ki = &graph.nodes[cand_k as usize].inputs;
                let si = &graph.nodes[cand_sum as usize].inputs;
                if is_const_int(graph, ki[1 + entry_slot_k], 0)
                    && is_inc_one(graph, ki[1 + back_slot_k], cand_k)
                    && is_const_zero(graph, si[1 + entry_slot_k], IrType::Int)
                {
                    if let Some((bk, ek, bnd)) = match_counted_lt_if(graph, users, hdr_k, cand_k) {
                        matched_k = Some((cand_k, cand_sum, IrType::Int, MemKind::Int, bk, ek, bnd));
                        break;
                    }
                }
            }
        } else if int_phis_k.len() == 1 && long_phis_k.len() == 1 {
            let (cand_k, cand_sum) = (int_phis_k[0], long_phis_k[0]);
            let ki = &graph.nodes[cand_k as usize].inputs;
            let si = &graph.nodes[cand_sum as usize].inputs;
            if is_const_int(graph, ki[1 + entry_slot_k], 0)
                && is_inc_one(graph, ki[1 + back_slot_k], cand_k)
                && is_const_zero(graph, si[1 + entry_slot_k], IrType::Long)
            {
                if let Some((bk, ek, bnd)) = match_counted_lt_if(graph, users, hdr_k, cand_k) {
                    matched_k = Some((cand_k, cand_sum, IrType::Long, MemKind::Long, bk, ek, bnd));
                }
            }
        }
        let Some((phi_k, phi_sum, elem_ty, elem_kind, body_k_proj, exit_k_proj, bound_k)) =
            matched_k
        else {
            continue;
        };
        if bound_k >= hdr_i
            || graph.nodes.get(bound_k as usize)?.ty != IrType::Int
            || step_trivial_merge(graph, users, body_k_proj) != latch_k
            || step_trivial_merge(graph, users, exit_k_proj) != latch_j
        {
            continue;
        }

        // Verify `store_cij = ArrayStore(elem_kind) [_, mem_in, c_row, phi_j, phi_sum]`
        // on `exit_k_proj` / `latch_j` (`IrBuilder` threads `ArrayLoad` through `self.mem`,
        // so `store_cij.inputs[1]` may be `phi_mem_j`, `mem_phi_k`, or `c_row`).
        let store_cij = phi_mem_j_in[1 + back_slot_j];
        let st_node = &graph.nodes[store_cij as usize];
        let c_row = if st_node.inputs.len() == 5 {
            st_node.inputs[2]
        } else {
            continue;
        };
        if st_node.op != Op::ArrayStore(elem_kind)
            || (st_node.inputs[1] != phi_mem_j
                && st_node.inputs[1] != mem_phi_k
                && st_node.inputs[1] != c_row)
            || st_node.inputs[3] != phi_j
            || st_node.inputs[4] != phi_sum
            || (st_node.inputs[0] != exit_k_proj && st_node.inputs[0] != latch_j)
        {
            continue;
        }
        let c_row_node = &graph.nodes[c_row as usize];
        if c_row_node.op != Op::ArrayLoad(MemKind::Ref)
            || c_row_node.inputs.len() != 4
            || (c_row_node.inputs[1] != phi_mem_i
                && c_row_node.inputs[1] != phi_mem_j
                && c_row_node.inputs[1] != mem_phi_k)
            || c_row_node.inputs[2] != c_id
            || c_row_node.inputs[3] != phi_i
        {
            continue;
        }

        // Verify `next_sum = Add(phi_sum, Mul(a[i][k], b[k][j]))`.
        let next_sum = graph.nodes[phi_sum as usize].inputs[1 + back_slot_k];
        let ns_node = &graph.nodes[next_sum as usize];
        if ns_node.op != Op::Add || ns_node.ty != elem_ty || ns_node.inputs.len() != 2 {
            continue;
        }
        let prod = if ns_node.inputs[0] == phi_sum {
            ns_node.inputs[1]
        } else if ns_node.inputs[1] == phi_sum {
            ns_node.inputs[0]
        } else {
            continue;
        };
        let prod_node = &graph.nodes[prod as usize];
        if prod_node.op != Op::Mul || prod_node.ty != elem_ty || prod_node.inputs.len() != 2 {
            continue;
        }

        let match_aik_bkj = |x: NodeId, y: NodeId| -> Option<(NodeId, NodeId, NodeId, NodeId)> {
            let xn = graph.nodes.get(x as usize)?;
            let yn = graph.nodes.get(y as usize)?;
            if xn.op != Op::ArrayLoad(elem_kind)
                || yn.op != Op::ArrayLoad(elem_kind)
                || xn.inputs.len() != 4
                || yn.inputs.len() != 4
                || xn.inputs[3] != phi_k
                || yn.inputs[3] != phi_j
            {
                return None;
            }
            let a_row = xn.inputs[2];
            let b_row = yn.inputs[2];
            let arn = graph.nodes.get(a_row as usize)?;
            let brn = graph.nodes.get(b_row as usize)?;
            if arn.op != Op::ArrayLoad(MemKind::Ref)
                || brn.op != Op::ArrayLoad(MemKind::Ref)
                || arn.inputs.len() != 4
                || brn.inputs.len() != 4
                || arn.inputs[3] != phi_i
                || brn.inputs[3] != phi_k
            {
                return None;
            }
            Some((arn.inputs[2], brn.inputs[2], a_row, b_row))
        };
        let Some((a_arr, b_arr, a_row, b_row)) = match_aik_bkj(prod_node.inputs[0], prod_node.inputs[1])
            .or_else(|| match_aik_bkj(prod_node.inputs[1], prod_node.inputs[0]))
        else {
            continue;
        };

        if mem_phi_k != NO_NODE {
            let mp_back = graph.nodes[mem_phi_k as usize].inputs[1 + back_slot_k];
            let valid_k_back = [
                mem_phi_k,
                phi_mem_j,
                a_row,
                b_row,
                prod_node.inputs[0],
                prod_node.inputs[1],
            ]
            .contains(&mp_back);
            if !valid_k_back {
                continue;
            }
        }

        // Both `a_arr` and `b_arr` must be defined strictly before `c_id` (so they
        // dominate `pre_i` and cannot alias the freshly allocated `c_id`!).
        if a_arr >= c_id || b_arr >= c_id {
            continue;
        }

        // Ensure NO unexpected impure/control nodes exist in the loop nest `[hdr_i ..]`
        // before `exit_i_ctrl`: every control/memory-anchored node attached to the loop's
        // controls must belong to our exact `{a_row, b_row, aik, bkj, c_row, store_cij}` set!
        let allowed_ctrls: FxHashSet<NodeId> = [
            hdr_i,
            body_i_proj,
            pre_j,
            latch_i,
            hdr_j,
            body_j_proj,
            pre_k,
            exit_j_proj,
            latch_j,
            hdr_k,
            body_k_proj,
            latch_k,
            exit_k_proj,
        ]
        .into_iter()
        .collect();
        let allowed_impure: FxHashSet<NodeId> = [
            a_row,
            b_row,
            prod_node.inputs[0],
            prod_node.inputs[1],
            c_row,
            store_cij,
        ]
        .into_iter()
        .collect();

        let mut clean = true;
        for (nid_u, n) in graph.nodes.iter().enumerate() {
            let nid = nid_u as NodeId;
            if matches!(n.op, Op::Dead | Op::Phi | Op::Proj(_)) {
                continue;
            }
            if n.op.is_control() {
                if n.inputs.iter().any(|&inp| allowed_ctrls.contains(&inp))
                    && !allowed_ctrls.contains(&nid)
                    && n.op != Op::If
                {
                    // `exit_i_proj` itself is NOT in `allowed_ctrls`, so post-loop
                    // nodes anchored at `exit_i_proj` are unaffected.
                    clean = false;
                    break;
                }
            } else if let Some(&c0) = n.inputs.first() {
                if allowed_ctrls.contains(&c0) && !allowed_impure.contains(&nid) {
                    clean = false;
                    break;
                }
            }
        }
        if !clean {
            continue;
        }

        // Also ensure `c_id` has no users before `hdr_i` (only `phi_mem_i`, `c_row`,
        // post-loop `Return` / nodes after `exit_i_proj`).
        let c_users_ok = users[c_id as usize].iter().all(|&u| {
            u == phi_mem_i || u == c_row || u > store_cij
        });
        if !c_users_ok {
            continue;
        }

        let row0_osr_upgrade = exit_j_proj == latch_i;
        let mut slow_loop_nodes = allowed_impure;
        slow_loop_nodes.extend(allowed_ctrls);
        slow_loop_nodes.extend([phi_i, phi_mem_i, phi_j, phi_mem_j, phi_k, phi_sum]);
        if mem_phi_k != NO_NODE {
            slow_loop_nodes.insert(mem_phi_k);
        }

        return Some(MatmulNest {
            c_id,
            alloc_bci,
            snap_src_idx,
            a_arr,
            b_arr,
            bound_n,
            bound_m,
            bound_k,
            elem_ty,
            elem_kind,
            hdr_i,
            entry_slot_i,
            pre_i,
            phi_i,
            phi_mem_i,
            exit_j_proj,
            phi_mem_j,
            row0_osr_upgrade,
            exit_i_ctrl: exit_i_proj,
            slow_loop_nodes,
        });
    }
    None
}

fn emit_rectangularity_check(
    graph: &mut Graph,
    nest: &MatmulNest,
    entry_ctrl: NodeId,
    check_mem: NodeId,
    start_row: NodeId,
    c0_i: NodeId,
    c1_i: NodeId,
    null_ref: NodeId,
    snap_idx: u32,
) -> Option<(NodeId, NodeId)> {
    let bci = Some(nest.alloc_bci);
    let mut slow_edges: Vec<NodeId> = Vec::with_capacity(16);
    let mut add_guard_if = |g: &mut Graph,
                            ctrl: NodeId,
                            cond: NodeId,
                            slow: &mut Vec<NodeId>|
     -> NodeId {
        let if_id = g.add(Op::If, IrType::Control, vec![ctrl, cond], None);
        let ok = g.add(Op::Proj(0), IrType::Control, vec![if_id], None);
        let fail = g.add(Op::Proj(1), IrType::Control, vec![if_id], None);
        slow.push(fail);
        ok
    };
    let add_deopting = |g: &mut Graph, op: Op, ty: IrType, inputs: Vec<NodeId>| -> Option<NodeId> {
        let id = g.add(op, ty, inputs, bci);
        if !g.set_node_frame_snapshot(id, snap_idx) {
            return None;
        }
        Some(id)
    };

    let mut ctrl = entry_ctrl;
    for &bnd in &[nest.bound_n, nest.bound_m, nest.bound_k] {
        let gt0 = graph.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![bnd, c0_i], None);
        ctrl = add_guard_if(graph, ctrl, gt0, &mut slow_edges);
    }
    for &(arr, min_len) in &[
        (nest.a_arr, nest.bound_n),
        (nest.b_arr, nest.bound_k),
        (nest.c_id, nest.bound_n),
    ] {
        let non_null = graph.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![arr, null_ref], None);
        ctrl = add_guard_if(graph, ctrl, non_null, &mut slow_edges);
        let alen = add_deopting(
            graph,
            Op::ArrayLength,
            IrType::Int,
            vec![ctrl, check_mem, arr],
        )?;
        let len_ok = graph.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![alen, min_len], None);
        ctrl = add_guard_if(graph, ctrl, len_ok, &mut slow_edges);
    }

    // Check `a[r]` (>= K) & `c[r]` (>= M) for `r = start_row .. N`.
    let chk_a_hdr = graph.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let phi_r = graph.add(Op::Phi, IrType::Int, vec![chk_a_hdr, start_row, NO_NODE], None);
    let r_lt_n = graph.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![phi_r, nest.bound_n],
        None,
    );
    let if_r = graph.add(Op::If, IrType::Control, vec![chk_a_hdr, r_lt_n], None);
    let mut r_body = graph.add(Op::Proj(0), IrType::Control, vec![if_r], None);
    let r_done = graph.add(Op::Proj(1), IrType::Control, vec![if_r], None);

    for &(outer_arr, row_min) in &[(nest.a_arr, nest.bound_k), (nest.c_id, nest.bound_m)] {
        let row_ref = add_deopting(
            graph,
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![r_body, check_mem, outer_arr, phi_r],
        )?;
        let row_nn = graph.add(
            Op::Cmp(CmpOp::Ne),
            IrType::Int,
            vec![row_ref, null_ref],
            None,
        );
        r_body = add_guard_if(graph, r_body, row_nn, &mut slow_edges);
        let row_len = add_deopting(
            graph,
            Op::ArrayLength,
            IrType::Int,
            vec![r_body, check_mem, row_ref],
        )?;
        let row_ok = graph.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![row_len, row_min], None);
        r_body = add_guard_if(graph, r_body, row_ok, &mut slow_edges);
    }
    let next_r = graph.add(Op::Add, IrType::Int, vec![phi_r, c1_i], None);
    graph.set_input(chk_a_hdr, 1, r_body);
    graph.set_input(phi_r, 2, next_r);

    // Check `b[rk]` (>= M) for `rk = 0 .. K`.
    let chk_b_hdr = graph.add(Op::Region, IrType::Control, vec![r_done, NO_NODE], None);
    let phi_rk = graph.add(Op::Phi, IrType::Int, vec![chk_b_hdr, c0_i, NO_NODE], None);
    let rk_lt_k = graph.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![phi_rk, nest.bound_k],
        None,
    );
    let if_rk = graph.add(Op::If, IrType::Control, vec![chk_b_hdr, rk_lt_k], None);
    let mut rk_body = graph.add(Op::Proj(0), IrType::Control, vec![if_rk], None);
    let fast_ok = graph.add(Op::Proj(1), IrType::Control, vec![if_rk], None);

    let bk_chk = add_deopting(
        graph,
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![rk_body, check_mem, nest.b_arr, phi_rk],
    )?;
    let bk_nn = graph.add(
        Op::Cmp(CmpOp::Ne),
        IrType::Int,
        vec![bk_chk, null_ref],
        None,
    );
    rk_body = add_guard_if(graph, rk_body, bk_nn, &mut slow_edges);
    let bk_len = add_deopting(
        graph,
        Op::ArrayLength,
        IrType::Int,
        vec![rk_body, check_mem, bk_chk],
    )?;
    let bk_ok = graph.add(
        Op::Cmp(CmpOp::Ge),
        IrType::Int,
        vec![bk_len, nest.bound_m],
        None,
    );
    rk_body = add_guard_if(graph, rk_body, bk_ok, &mut slow_edges);
    let next_rk = graph.add(Op::Add, IrType::Int, vec![phi_rk, c1_i], None);
    graph.set_input(chk_b_hdr, 1, rk_body);
    graph.set_input(phi_rk, 2, next_rk);

    let slow_fail = graph.add(Op::Merge, IrType::Control, slow_edges, None);
    Some((fast_ok, slow_fail))
}

fn apply_interchange(graph: &mut Graph, nest: &MatmulNest) -> bool {
    let mut snap_copy = graph.safepoints[nest.snap_src_idx].clone();
    snap_copy.copy_frame = true;
    let Ok(snap_idx) = u32::try_from(graph.safepoints.len()) else {
        return false;
    };
    graph.safepoints.push(snap_copy);

    let bci = Some(nest.alloc_bci);
    let c0_i = graph.add(Op::Const(0), IrType::Int, vec![], None);
    let c1_i = graph.add(Op::Const(1), IrType::Int, vec![], None);
    let null_ref = graph.add(Op::Const(0), IrType::Ref, vec![], None);

    let add_deopting = |g: &mut Graph, op: Op, ty: IrType, inputs: Vec<NodeId>| -> Option<NodeId> {
        let id = g.add(op, ty, inputs, bci);
        if !g.set_node_frame_snapshot(id, snap_idx) {
            return None;
        }
        Some(id)
    };

    let orig_nodes_len = graph.nodes.len();
    let init_mem = nest.c_id;

    // 1. Pre-loop rectangularity check from `nest.pre_i` (`start_row = 0`).
    let Some((fast_ok_0, slow_fail_0)) = emit_rectangularity_check(
        graph,
        nest,
        nest.pre_i,
        init_mem,
        c0_i,
        c0_i,
        c1_i,
        null_ref,
        snap_idx,
    ) else {
        return false;
    };

    // 2. Optional row-0 OSR upgrade at `nest.exit_j_proj`: when OSR enters `matmul`
    //    mid-row-0 (`hdr_k` / `hdr_j` / `hdr_i` with `phi_i == 0`), as soon as row 0
    //    finishes (`exit_j_proj`), validate rectangularity for `r = 1 .. N` (`c[1..N]`
    //    are untouched `MultiNewArray` zeros!) and run rows `1 .. N` in the vectorized
    //    `(i, k, j)` fast loop!
    let (fast_entry, start_fi, start_fmem) = if nest.row0_osr_upgrade {
        let is_row0 = graph.add(
            Op::Cmp(CmpOp::Eq),
            IrType::Int,
            vec![nest.phi_i, c0_i],
            None,
        );
        let if_row0 = graph.add(
            Op::If,
            IrType::Control,
            vec![nest.exit_j_proj, is_row0],
            None,
        );
        let row0_try = graph.add(Op::Proj(0), IrType::Control, vec![if_row0], None);
        let not_row0 = graph.add(Op::Proj(1), IrType::Control, vec![if_row0], None);

        let Some((fast_ok_1, slow_fail_1)) = emit_rectangularity_check(
            graph,
            nest,
            row0_try,
            nest.phi_mem_j,
            c1_i,
            c0_i,
            c1_i,
            null_ref,
            snap_idx,
        ) else {
            return false;
        };

        let back_slot_i = 1 - nest.entry_slot_i;
        let new_latch_i = graph.add(
            Op::Merge,
            IrType::Control,
            vec![not_row0, slow_fail_1],
            None,
        );
        graph.set_input(nest.hdr_i, back_slot_i, new_latch_i);

        let fast_join = graph.add(
            Op::Merge,
            IrType::Control,
            vec![fast_ok_0, fast_ok_1],
            None,
        );
        let phi_start_row = graph.add(
            Op::Phi,
            IrType::Int,
            vec![fast_join, c0_i, c1_i],
            None,
        );
        let phi_start_mem = graph.add(
            Op::Phi,
            IrType::Memory,
            vec![fast_join, init_mem, nest.phi_mem_j],
            None,
        );
        (fast_join, phi_start_row, phi_start_mem)
    } else {
        (fast_ok_0, c0_i, init_mem)
    };

    // 3. Interchanged `(i, k, j)` fast path (`i = start_fi .. bound_n`)!
    let fast_hdr_i = graph.add(Op::Region, IrType::Control, vec![fast_entry, NO_NODE], None);
    let phi_fi = graph.add(Op::Phi, IrType::Int, vec![fast_hdr_i, start_fi, NO_NODE], None);
    let phi_fmem_i = graph.add(
        Op::Phi,
        IrType::Memory,
        vec![fast_hdr_i, start_fmem, NO_NODE],
        None,
    );
    let fi_lt_n = graph.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![phi_fi, nest.bound_n],
        None,
    );
    let if_fi = graph.add(Op::If, IrType::Control, vec![fast_hdr_i, fi_lt_n], None);
    let body_fi = graph.add(Op::Proj(0), IrType::Control, vec![if_fi], None);
    let exit_fi = graph.add(Op::Proj(1), IrType::Control, vec![if_fi], None);

    let Some(ci_row) = add_deopting(
        graph,
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_fi, phi_fmem_i, nest.c_id, phi_fi],
    ) else {
        return false;
    };
    let Some(ai_row) = add_deopting(
        graph,
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_fi, phi_fmem_i, nest.a_arr, phi_fi],
    ) else {
        return false;
    };

    // Middle `k` loop:
    let fast_hdr_k = graph.add(Op::Region, IrType::Control, vec![body_fi, NO_NODE], None);
    let phi_fk = graph.add(Op::Phi, IrType::Int, vec![fast_hdr_k, c0_i, NO_NODE], None);
    let phi_fmem_k = graph.add(
        Op::Phi,
        IrType::Memory,
        vec![fast_hdr_k, phi_fmem_i, NO_NODE],
        None,
    );
    let fk_lt_k = graph.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![phi_fk, nest.bound_k],
        None,
    );
    let if_fk = graph.add(Op::If, IrType::Control, vec![fast_hdr_k, fk_lt_k], None);
    let body_fk = graph.add(Op::Proj(0), IrType::Control, vec![if_fk], None);
    let exit_fk = graph.add(Op::Proj(1), IrType::Control, vec![if_fk], None);

    let Some(aik_val) = add_deopting(
        graph,
        Op::ArrayLoad(nest.elem_kind),
        nest.elem_ty,
        vec![body_fk, phi_fmem_k, ai_row, phi_fk],
    ) else {
        return false;
    };
    let Some(bk_row) = add_deopting(
        graph,
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_fk, phi_fmem_k, nest.b_arr, phi_fk],
    ) else {
        return false;
    };

    // Inner `j` loop (unit-stride vectorizable `c_i[j] = c_i[j] + a_ik * b_k[j]`!):
    let fast_hdr_j = graph.add(Op::Region, IrType::Control, vec![body_fk, NO_NODE], None);
    let phi_fj = graph.add(Op::Phi, IrType::Int, vec![fast_hdr_j, c0_i, NO_NODE], None);
    let phi_fmem_j = graph.add(
        Op::Phi,
        IrType::Memory,
        vec![fast_hdr_j, phi_fmem_k, NO_NODE],
        None,
    );
    let fj_lt_m = graph.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![phi_fj, nest.bound_m],
        None,
    );
    let if_fj = graph.add(Op::If, IrType::Control, vec![fast_hdr_j, fj_lt_m], None);
    let body_fj = graph.add(Op::Proj(0), IrType::Control, vec![if_fj], None);
    let exit_fj = graph.add(Op::Proj(1), IrType::Control, vec![if_fj], None);

    let Some(cj_old) = add_deopting(
        graph,
        Op::ArrayLoad(nest.elem_kind),
        nest.elem_ty,
        vec![body_fj, phi_fmem_j, ci_row, phi_fj],
    ) else {
        return false;
    };
    let Some(bkj_val) = add_deopting(
        graph,
        Op::ArrayLoad(nest.elem_kind),
        nest.elem_ty,
        vec![body_fj, phi_fmem_j, bk_row, phi_fj],
    ) else {
        return false;
    };
    let prod_val = graph.add(Op::Mul, nest.elem_ty, vec![aik_val, bkj_val], None);
    let cj_new = graph.add(Op::Add, nest.elem_ty, vec![cj_old, prod_val], None);
    let Some(st_cj) = add_deopting(
        graph,
        Op::ArrayStore(nest.elem_kind),
        IrType::Memory,
        vec![body_fj, phi_fmem_j, ci_row, phi_fj, cj_new],
    ) else {
        return false;
    };
    let next_fj = graph.add(Op::Add, IrType::Int, vec![phi_fj, c1_i], None);
    graph.set_input(fast_hdr_j, 1, body_fj);
    graph.set_input(phi_fj, 2, next_fj);
    graph.set_input(phi_fmem_j, 2, st_cj);

    let next_fk = graph.add(Op::Add, IrType::Int, vec![phi_fk, c1_i], None);
    graph.set_input(fast_hdr_k, 1, exit_fj);
    graph.set_input(phi_fk, 2, next_fk);
    graph.set_input(phi_fmem_k, 2, phi_fmem_j);

    let next_fi = graph.add(Op::Add, IrType::Int, vec![phi_fi, c1_i], None);
    graph.set_input(fast_hdr_i, 1, exit_fk);
    graph.set_input(phi_fi, 2, next_fi);
    graph.set_input(phi_fmem_i, 2, phi_fmem_k);

    // 5. Wire `slow_fail_0` into `nest.hdr_i` (`entry_slot_i`), and join `exit_fi`
    //    with `nest.exit_i_ctrl`!
    graph.set_input(nest.hdr_i, nest.entry_slot_i, slow_fail_0);

    let join_exit = graph.add(
        Op::Merge,
        IrType::Control,
        vec![exit_fi, nest.exit_i_ctrl],
        None,
    );
    let join_mem = graph.add(
        Op::Phi,
        IrType::Memory,
        vec![join_exit, phi_fmem_i, nest.phi_mem_i],
        None,
    );

    // Redirect all post-loop users of `nest.exit_i_ctrl` and `nest.phi_mem_i`!
    for nid_u in 0..orig_nodes_len {
        let nid = nid_u as NodeId;
        if nest.slow_loop_nodes.contains(&nid) {
            continue;
        }
        let inputs_len = graph.nodes[nid_u].inputs.len();
        for slot in 0..inputs_len {
            let cur = graph.nodes[nid_u].inputs[slot];
            if cur == nest.exit_i_ctrl {
                graph.set_input(nid, slot, join_exit);
            } else if cur == nest.phi_mem_i {
                graph.set_input(nid, slot, join_mem);
            }
        }
    }

    true
}

#[cfg(test)]
#[path = "loop_interchange_2d_tests.rs"]
mod tests;
