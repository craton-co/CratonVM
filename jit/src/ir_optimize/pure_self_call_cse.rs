// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Pure self-call deduplication & memo-phi reuse (`dedup_pure_self_calls`).
//!
//! When a method is proven strictly pure (primitive arguments and return type,
//! loop-free DAG, zero heap/static/array reads or writes, zero allocations,
//! zero monitors, zero exceptions/guards, and every `Op::Call` is a direct
//! self-call `invoke_kind == 4`), recursive self-inlining exposes overlapping
//! sub-calls with identical argument expressions (e.g. `f(n - 2)` or `f(n - 4)`
//! evaluated in multiple branches).
//!
//! Evaluating `(avail_flag, avail_val)` across forward `Merge`s in RPO order
//! reuses any already-computed pure self-call on paths where it ran (`avail_flag != 0`)
//! while calling on paths where it has not yet run (`avail_flag == 0`) — never
//! introducing speculative calls on base-case branches, preserving exact
//! termination, stack depth, and wrapping arithmetic.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::ir::{memory_token_slot, CmpOp, Graph, IrType, NodeId, Op, NO_NODE};

fn is_prim_value_ty(ty: IrType) -> bool {
    matches!(ty, IrType::Int | IrType::Long | IrType::Float | IrType::Double)
}

fn is_allowed_pure_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Const(_)
            | Op::ConstF(_)
            | Op::Param(_)
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Neg
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Cmp(_)
            | Op::FCmp { .. }
            | Op::LCmp
            | Op::I2L
            | Op::L2I
            | Op::I2F
            | Op::I2D
            | Op::L2F
            | Op::L2D
            | Op::F2I
            | Op::F2L
            | Op::F2D
            | Op::D2I
            | Op::D2L
            | Op::D2F
            | Op::I2B
            | Op::I2C
            | Op::I2S
            | Op::ScalarIntrinsic(_)
    )
}

fn is_self_call_op(op: &Op) -> bool {
    let &Op::Call { info_ptr } = op else {
        return false;
    };
    if info_ptr == 0 {
        return false;
    }
    // SAFETY: `info_ptr` in `Op::Call` points to a live `JitInvokeInfo` owned by the compile.
    let info = unsafe { &*(info_ptr as *const crate::JitInvokeInfo) };
    info.invoke_kind == 4
}

fn graph_is_pure_self_rec(graph: &Graph) -> bool {
    if graph.osr_compile || graph.optimize_osr_route {
        return false;
    }
    let mut self_call_count = 0usize;
    let mut has_return = false;
    for n in &graph.nodes {
        match &n.op {
            Op::Dead => {}
            Op::Start => {}
            Op::Proj(_) => {
                if !matches!(n.ty, IrType::Control | IrType::Memory) {
                    return false;
                }
            }
            Op::If | Op::Merge | Op::Region => {}
            Op::Phi => {
                if n.ty != IrType::Memory && !is_prim_value_ty(n.ty) {
                    return false;
                }
            }
            Op::Return => {
                if n.inputs.len() != 2 {
                    return false;
                }
                let val_ty = graph
                    .nodes
                    .get(n.inputs[1] as usize)
                    .map(|vn| vn.ty)
                    .unwrap_or(IrType::Void);
                if !is_prim_value_ty(val_ty) {
                    return false;
                }
                has_return = true;
            }
            Op::Param(_) => {
                if !is_prim_value_ty(n.ty) {
                    return false;
                }
            }
            op if is_self_call_op(op) => {
                if !is_prim_value_ty(n.ty) || n.inputs.len() < 2 {
                    return false;
                }
                for &arg in &n.inputs[2..] {
                    let arg_ty = graph
                        .nodes
                        .get(arg as usize)
                        .map(|an| an.ty)
                        .unwrap_or(IrType::Void);
                    if !is_prim_value_ty(arg_ty) {
                        return false;
                    }
                }
                self_call_count += 1;
            }
            op if is_allowed_pure_op(op) => {}
            _ => return false,
        }
    }
    has_return && self_call_count >= 2
}

/// Canonicalize `(x + c1) + c2` / `x - c` so identical offsets share one GVN node.
fn canonicalize_int_long_offsets(graph: &mut Graph) {
    let len = graph.nodes.len();
    for nid in 0..len {
        let (op, ty, inputs) = {
            let n = &graph.nodes[nid];
            if !matches!(n.ty, IrType::Int | IrType::Long) || n.inputs.len() != 2 {
                continue;
            }
            (n.op.clone(), n.ty, [n.inputs[0], n.inputs[1]])
        };
        if op == Op::Sub {
            if let Some(Op::Const(c)) = graph.nodes.get(inputs[1] as usize).map(|x| &x.op).cloned() {
                let neg = if ty == IrType::Int {
                    i64::from((c as i32).wrapping_neg())
                } else {
                    c.wrapping_neg()
                };
                let neg_id = graph.add(Op::Const(neg), ty, vec![], None);
                graph.nodes[nid].op = Op::Add;
                graph.set_input(nid as NodeId, 1, neg_id);
            }
        }
    }
    let len2 = graph.nodes.len();
    for nid in 0..len2 {
        let (ty, l, r) = {
            let n = &graph.nodes[nid];
            if n.op != Op::Add || !matches!(n.ty, IrType::Int | IrType::Long) || n.inputs.len() != 2 {
                continue;
            }
            (n.ty, n.inputs[0], n.inputs[1])
        };
        let Some(&Op::Const(c2)) = graph.nodes.get(r as usize).map(|x| &x.op) else {
            continue;
        };
        let (inner_x, c1) = match graph.nodes.get(l as usize) {
            Some(ln) if ln.op == Op::Add && ln.ty == ty && ln.inputs.len() == 2 => {
                if let Some(&Op::Const(k)) = graph.nodes.get(ln.inputs[1] as usize).map(|x| &x.op) {
                    (ln.inputs[0], k)
                } else if let Some(&Op::Const(k)) =
                    graph.nodes.get(ln.inputs[0] as usize).map(|x| &x.op)
                {
                    (ln.inputs[1], k)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        let sum = if ty == IrType::Int {
            i64::from((c1 as i32).wrapping_add(c2 as i32))
        } else {
            c1.wrapping_add(c2)
        };
        let c_id = graph.add(Op::Const(sum), ty, vec![], None);
        graph.set_input(nid as NodeId, 0, inner_x);
        graph.set_input(nid as NodeId, 1, c_id);
    }
}

fn zero_const_for_ty(graph: &mut Graph, ty: IrType) -> NodeId {
    match ty {
        IrType::Int => graph.add(Op::Const(0), IrType::Int, vec![], None),
        IrType::Long => graph.add(Op::Const(0), IrType::Long, vec![], None),
        IrType::Float => graph.add(Op::ConstF(0), IrType::Float, vec![], None),
        IrType::Double => graph.add(Op::ConstF(0), IrType::Double, vec![], None),
        _ => NO_NODE,
    }
}

fn replace_call_uses(
    graph: &mut Graph,
    call_id: NodeId,
    new_mem: NodeId,
    new_val: NodeId,
    skip_nodes: &[NodeId],
) {
    let call_snap = graph.nodes[call_id as usize].frame_snapshot;
    let total = graph.nodes.len();
    for uid_u in 0..total {
        let uid = uid_u as NodeId;
        if uid == call_id || skip_nodes.contains(&uid) {
            continue;
        }
        let u_op = graph.nodes[uid_u].op.clone();
        if u_op == Op::Dead {
            continue;
        }
        let u_ty = graph.nodes[uid_u].ty;
        let in_len = graph.nodes[uid_u].inputs.len();
        let mem_slot = memory_token_slot(&graph.nodes[uid_u]);
        for s in 0..in_len {
            if graph.nodes[uid_u].inputs[s] == call_id {
                let is_mem = (u_op == Op::Phi && u_ty == IrType::Memory && s >= 1)
                    || mem_slot == Some(s);
                graph.set_input(uid, s, if is_mem { new_mem } else { new_val });
            }
        }
    }
    for (si, sp) in graph.safepoints.iter_mut().enumerate() {
        if call_snap == Some(si as u32) {
            continue;
        }
        for loc in &mut sp.locals {
            if *loc == call_id {
                *loc = new_val;
            }
        }
        for st in &mut sp.stack {
            if *st == call_id {
                *st = new_val;
            }
        }
    }
}

pub(in crate::ir_optimize) fn dedup_pure_self_calls(graph: &mut Graph) -> usize {
    if !graph_is_pure_self_rec(graph) {
        return 0;
    }
    canonicalize_int_long_offsets(graph);
    super::gvn(graph);
    super::scalar_cleanup(graph);
    if !graph_is_pure_self_rec(graph) {
        return 0;
    }

    let mut deduplicated = 0usize;
    let mut processed_keys: FxHashSet<(u8, Vec<NodeId>)> = FxHashSet::default();

    for _round in 0..16 {
        let sched = crate::ir_schedule::schedule(graph);
        let nb = sched.blocks.len();
        let (depths, _) = crate::ir_schedule::loop_nest(&sched.blocks, &sched.dom);
        if depths.iter().any(|&d| d != 0) {
            return deduplicated;
        }
        if !sched.misplaced_reads(graph).is_empty() {
            return deduplicated;
        }

        // Precompute predecessor block mapping for every `Merge`/`Region` block BEFORE mutating `graph`.
        let mut merge_pred_blocks: Vec<Option<Vec<Option<usize>>>> = vec![None; nb];
        for (b_idx, blk) in sched.blocks.iter().enumerate() {
            if !sched.dom.is_reachable(b_idx) {
                continue;
            }
            let ctrl_b = blk.ctrl as usize;
            if matches!(graph.nodes[ctrl_b].op, Op::Merge | Op::Region) {
                let mapped: Vec<Option<usize>> = graph.nodes[ctrl_b]
                    .inputs
                    .iter()
                    .map(|&mc| crate::ir_lower::ctrl_block_of(graph, &sched, mc))
                    .collect();
                merge_pred_blocks[b_idx] = Some(mapped);
            }
        }

        // Collect self-calls in schedule block order.
        let mut groups: FxHashMap<(u8, Vec<NodeId>), Vec<(usize, NodeId)>> = FxHashMap::default();
        for (b_idx, blk) in sched.blocks.iter().enumerate() {
            if !sched.dom.is_reachable(b_idx) {
                continue;
            }
            for &nid in &blk.nodes {
                let n = &graph.nodes[nid as usize];
                if is_self_call_op(&n.op) {
                    let key = (n.ty as u8, n.inputs[2..].to_vec());
                    groups.entry(key).or_default().push((b_idx, nid));
                }
            }
        }

        // Pick the next unprocessed group with >= 2 calls.
        let mut chosen: Option<((u8, Vec<NodeId>), Vec<(usize, NodeId)>)> = None;
        for (k, v) in groups {
            if v.len() >= 2 && !processed_keys.contains(&k) {
                if chosen.as_ref().is_none_or(|(_, cv)| {
                    v[0].0 < cv[0].0 || (v[0].0 == cv[0].0 && v[0].1 < cv[0].1)
                }) {
                    chosen = Some((k, v));
                }
            }
        }
        let Some((key, calls)) = chosen else {
            break;
        };
        processed_keys.insert(key.clone());

        let call_ty = graph.nodes[calls[0].1 as usize].ty;
        // Verify all argument nodes dominate every call block in `calls`.
        let args_dom_all = key.1.iter().all(|&arg| {
            let Some(&ab) = sched.node_to_block.get(arg as usize) else {
                return false;
            };
            ab < nb && calls.iter().all(|&(cb, _)| sched.dom.dominates(ab, cb))
        });
        if !args_dom_all {
            continue;
        }

        // Collapse same-block duplicates directly first.
        let mut killed_in_block = false;
        for w in calls.windows(2) {
            if w[0].0 == w[1].0 {
                let (c_prev, c_dup) = (w[0].1, w[1].1);
                let prev_mem = graph.nodes[c_dup as usize].inputs[1];
                replace_call_uses(graph, c_dup, prev_mem, c_prev, &[]);
                graph.kill(c_dup);
                deduplicated += 1;
                killed_in_block = true;
            }
        }
        if killed_in_block {
            processed_keys.remove(&key);
            continue;
        }

        let c0_i = graph.add(Op::Const(0), IrType::Int, vec![], None);
        let c1_i = graph.add(Op::Const(1), IrType::Int, vec![], None);
        let zero_val = zero_const_for_ty(graph, call_ty);
        if zero_val == NO_NODE {
            continue;
        }

        // Propagate `avail: Option<(flag_node, val_node)>` across DAG blocks in RPO order `0..nb`.
        let mut dag_rpo_ok = true;
        for b in 0..nb {
            if !sched.dom.is_reachable(b) {
                continue;
            }
            for &p in &sched.blocks[b].predecessors {
                if p >= b {
                    dag_rpo_ok = false;
                    break;
                }
            }
        }
        if !dag_rpo_ok {
            continue;
        }

        let mut call_in_block: FxHashMap<usize, NodeId> = FxHashMap::default();
        for &(b_idx, cid) in &calls {
            call_in_block.insert(b_idx, cid);
        }

        let mut out_avail: Vec<Option<(NodeId, NodeId)>> = vec![None; nb];
        let mut group_changed = false;

        for b in 0..nb {
            if !sched.dom.is_reachable(b) {
                continue;
            }
            let ctrl_b = sched.blocks[b].ctrl;
            let in_avail: Option<(NodeId, NodeId)> = if b == 0 {
                None
            } else if let Some(ref pred_bs) = merge_pred_blocks[b] {
                let mut pred_states: Vec<Option<(NodeId, NodeId)>> =
                    Vec::with_capacity(pred_bs.len());
                let mut any_some = false;
                let mut all_mapped = true;
                for &pb_opt in pred_bs {
                    let Some(pb) = pb_opt else {
                        all_mapped = false;
                        break;
                    };
                    if pb >= b {
                        all_mapped = false;
                        break;
                    }
                    let st = out_avail[pb];
                    if st.is_some() {
                        any_some = true;
                    }
                    pred_states.push(st);
                }
                if !all_mapped || !any_some {
                    None
                } else if pred_states.iter().all(|s| *s == pred_states[0]) {
                    pred_states[0]
                } else {
                    let mut phi_f_in = Vec::with_capacity(1 + pred_states.len());
                    let mut phi_v_in = Vec::with_capacity(1 + pred_states.len());
                    phi_f_in.push(ctrl_b);
                    phi_v_in.push(ctrl_b);
                    for st in pred_states {
                        match st {
                            Some((f, v)) => {
                                phi_f_in.push(f);
                                phi_v_in.push(v);
                            }
                            None => {
                                phi_f_in.push(c0_i);
                                phi_v_in.push(zero_val);
                            }
                        }
                    }
                    let pf = graph.add(Op::Phi, IrType::Int, phi_f_in, None);
                    let pv = graph.add(Op::Phi, call_ty, phi_v_in, None);
                    Some((pf, pv))
                }
            } else if sched.blocks[b].predecessors.len() == 1 {
                let pb = sched.blocks[b].predecessors[0];
                out_avail[pb]
            } else {
                None
            };

            if let Some(&cid) = call_in_block.get(&b) {
                match in_avail {
                    None => {
                        out_avail[b] = Some((c1_i, cid));
                    }
                    Some((f, v)) if f == c1_i => {
                        let in_mem = graph.nodes[cid as usize].inputs[1];
                        replace_call_uses(graph, cid, in_mem, v, &[]);
                        graph.kill(cid);
                        out_avail[b] = Some((c1_i, v));
                        deduplicated += 1;
                        group_changed = true;
                    }
                    Some((f, v)) => {
                        let Some(pos) = sched.blocks[b].nodes.iter().position(|&x| x == cid) else {
                            out_avail[b] = Some((c1_i, cid));
                            continue;
                        };
                        let ctrl_j = graph.nodes[cid as usize].inputs[0];
                        let mem_j = graph.nodes[cid as usize].inputs[1];
                        let cond =
                            graph.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![f, c0_i], None);
                        let if_hit =
                            graph.add(Op::If, IrType::Control, vec![ctrl_j, cond], None);
                        let hit_proj =
                            graph.add(Op::Proj(0), IrType::Control, vec![if_hit], None);
                        let miss_proj =
                            graph.add(Op::Proj(1), IrType::Control, vec![if_hit], None);
                        graph.set_input(cid, 0, miss_proj);

                        let join_ctrl = graph.add(
                            Op::Merge,
                            IrType::Control,
                            vec![hit_proj, miss_proj],
                            None,
                        );
                        let join_mem = graph.add(
                            Op::Phi,
                            IrType::Memory,
                            vec![join_ctrl, mem_j, cid],
                            None,
                        );
                        let join_val =
                            graph.add(Op::Phi, call_ty, vec![join_ctrl, v, cid], None);

                        for &after_id in sched.blocks[b].nodes[pos + 1..]
                            .iter()
                            .chain(sched.blocks[b].terminator.iter())
                        {
                            if graph
                                .nodes
                                .get(after_id as usize)
                                .and_then(|an| an.inputs.first().copied())
                                == Some(ctrl_j)
                            {
                                graph.set_input(after_id, 0, join_ctrl);
                            }
                        }
                        let total_now = graph.nodes.len();
                        for mid_u in 0..total_now {
                            let mid = mid_u as NodeId;
                            if mid == join_ctrl || mid == if_hit {
                                continue;
                            }
                            if matches!(graph.nodes[mid_u].op, Op::Merge | Op::Region) {
                                let m_len = graph.nodes[mid_u].inputs.len();
                                for s in 0..m_len {
                                    if graph.nodes[mid_u].inputs[s] == ctrl_j {
                                        graph.set_input(mid, s, join_ctrl);
                                    }
                                }
                            }
                        }

                        replace_call_uses(graph, cid, join_mem, join_val, &[join_mem, join_val]);
                        out_avail[b] = Some((c1_i, join_val));
                        deduplicated += 1;
                        group_changed = true;
                    }
                }
            } else {
                out_avail[b] = in_avail;
            }
        }

        if group_changed {
            super::scalar_cleanup(graph);
        }
    }

    deduplicated
}

#[cfg(test)]
#[path = "pure_self_call_cse_tests.rs"]
mod tests;
