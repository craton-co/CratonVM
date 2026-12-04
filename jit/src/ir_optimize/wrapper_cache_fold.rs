// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Early IR fold for spliced wrapper-cache diamonds (`Integer.valueOf` /
//! `Long.valueOf`) whose result never escapes past primitive field reads,
//! unboxes, and null checks.
//!
//! # Why
//!
//! Under `--real-jdk`, `IrBuilder` bytecode-inlines `Integer.valueOf(i)` into
//! a 1-`If` or 2-`If` diamond (`if (i >= low && i <= high) return cache[i - low];
//! return new Integer(i);`). `ea_ir_bridge::box_diamond_fold` runs AFTER
//! `ir_optimize::optimize_with`, so loop-optimization passes (`w7_trap_free_preheader`,
//! `unroll_wide_pure`, and `ir_vector_loop`) saw the full `If` / `New` /
//! `ArrayLoad` diamond inside the loop body and failed to vectorize or retire
//! the cache range checks.
//!
//! Folding non-escaping, non-snapshot-live wrapper cache diamonds here in
//! `optimize_passes` (before `split_if`, unrolling, and vectorization) turns
//! loops like `for (i = 0; i < n; i++) s += Integer.valueOf(i + 1000).intValue()`
//! into pure primitive reductions. Diamonds whose box is still consultable in
//! a surviving `SafepointSnapshot` or has non-unbox users are left intact for
//! `ea_ir_bridge::box_diamond_fold` (which preserves virtual-object deopt
//! materialization).

use super::{
    build_users, is_memory_token_slot, memory_token_slot, retreating_edge_targets, FxHashSet,
};
use crate::ir::{
    splice_resume_map_this_build, CmpOp, Graph, IrType, MemKind, NodeId, Op, SbVirtualPart,
    UnboxOp, NO_NODE,
};
use crate::ir_lower::{node_cannot_deopt, op_cannot_deopt};

const MAX_FOLD_ITERS: usize = 64;

/// Fold spliced wrapper-cache diamonds (`Integer.valueOf` / `Long.valueOf`)
/// whose result is only read back as its primitive value (plus optional null
/// checks) and is not named by any surviving consultable snapshot. Returns the
/// number of diamonds folded.
pub(super) fn fold_wrapper_cache_diamonds(graph: &mut Graph) -> usize {
    if graph.box_class_ids == (None, None) || graph.box_value_of_pc_ranges.is_empty() {
        return 0;
    }
    let has_candidate_new = graph.nodes.iter().any(|n| {
        matches!(
            n.op,
            Op::New {
                class_id,
                num_fields: 1
            } if Some(class_id) == graph.box_class_ids.0 || Some(class_id) == graph.box_class_ids.1
        )
    });
    if !has_candidate_new {
        return 0;
    }

    let mut folded = 0usize;
    for _ in 0..MAX_FOLD_ITERS {
        let users = build_users(graph);
        let Some(retreating) = retreating_edge_targets(graph, &users) else {
            break;
        };
        let mut did_fold = false;
        for idx in 0..graph.nodes.len() {
            let phi = idx as NodeId;
            if let Some(plan) = plan_diamond_fold(graph, &users, &retreating, phi) {
                apply_diamond_fold(graph, plan);
                folded += 1;
                did_fold = true;
                break;
            }
        }
        if !did_fold {
            break;
        }
    }
    if folded > 0 {
        let dead_mask: Vec<bool> = graph.nodes.iter().map(|n| n.op == Op::Dead).collect();
        let _ = graph.clear_safepoint_slots_where(|slot, _, v| {
            slot.kind != crate::ir::SafepointSlotKind::Monitor
                && dead_mask.get(v as usize).copied().unwrap_or(false)
        });
    }
    folded
}

struct DiamondPlan {
    phi: NodeId,
    merge: NodeId,
    entry_ctrl: NodeId,
    entry_mem: NodeId,
    value: NodeId,
    merge_mem_phis: Vec<NodeId>,
    folded_readers: Vec<NodeId>,
    null_cmps: Vec<(NodeId, bool)>,
    folded_guards: Vec<NodeId>,
    inner_ctrls: FxHashSet<NodeId>,
    inner_nodes: FxHashSet<NodeId>,
    killed_set: FxHashSet<NodeId>,
}

fn wrapper_type_and_kind(graph: &Graph, class_id: u32) -> Option<(IrType, MemKind, UnboxOp)> {
    if Some(class_id) == graph.box_class_ids.0 {
        Some((IrType::Int, MemKind::Int, UnboxOp::IntValue))
    } else if Some(class_id) == graph.box_class_ids.1 {
        Some((IrType::Long, MemKind::Long, UnboxOp::LongValue))
    } else {
        None
    }
}

fn const_int(graph: &Graph, id: NodeId) -> Option<i64> {
    match graph.node_opt(id)?.op {
        Op::Const(v) => Some(v),
        _ => None,
    }
}

fn is_zero_const(graph: &Graph, id: NodeId) -> bool {
    graph.node_opt(id).is_some_and(|n| {
        n.op == Op::Const(0) && matches!(n.ty, IrType::Ref | IrType::Int)
    })
}

fn is_derived_from_value(graph: &Graph, node: NodeId, value: NodeId, depth: u32) -> bool {
    if node == value {
        return true;
    }
    if depth >= 8 {
        return false;
    }
    let Some(n) = graph.node_opt(node) else {
        return false;
    };
    match n.op {
        Op::Add | Op::Sub | Op::And | Op::Or | Op::Xor | Op::Shl | Op::Shr | Op::UShr => n
            .inputs
            .iter()
            .any(|&inp| is_derived_from_value(graph, inp, value, depth + 1)),
        Op::I2L | Op::L2I => n
            .input_opt(0)
            .is_some_and(|inp| is_derived_from_value(graph, inp, value, depth + 1)),
        _ => false,
    }
}

fn cond_mentions_value(graph: &Graph, cond: NodeId, value: NodeId, depth: u32) -> bool {
    if depth >= 4 {
        return false;
    }
    let Some(n) = graph.node_opt(cond) else {
        return false;
    };
    match n.op {
        Op::Cmp(_) => n
            .inputs
            .iter()
            .any(|&inp| is_derived_from_value(graph, inp, value, 0)),
        Op::Neg | Op::And | Op::Or | Op::Xor => n
            .inputs
            .iter()
            .any(|&inp| cond_mentions_value(graph, inp, value, depth + 1)),
        _ => false,
    }
}

fn is_jump_entered_cond(graph: &Graph, cond: NodeId) -> bool {
    graph.node_opt(cond).is_some_and(|n| {
        matches!(n.op, Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. })
    })
}

fn strip_single_pred(
    graph: &Graph,
    mut ctrl: NodeId,
    retreating: &FxHashSet<NodeId>,
) -> Option<(NodeId, Vec<NodeId>)> {
    let mut chain = Vec::new();
    for _ in 0..16 {
        let n = graph.node_opt(ctrl)?;
        if matches!(n.op, Op::Merge | Op::Region) && n.inputs.len() == 1 {
            if retreating.contains(&ctrl) {
                return None;
            }
            chain.push(ctrl);
            ctrl = n.inputs[0];
        } else {
            return Some((ctrl, chain));
        }
    }
    None
}

fn if_proj_owner(graph: &Graph, proj: NodeId) -> Option<(NodeId, u16)> {
    let n = graph.node_opt(proj)?;
    let Op::Proj(idx) = n.op else {
        return None;
    };
    if idx > 1 {
        return None;
    }
    let iff = n.input_opt(0)?;
    (graph.node_opt(iff)?.op == Op::If).then_some((iff, idx))
}

struct DiamondCfg {
    entry_if: NodeId,
    entry_ctrl: NodeId,
    inner_ifs: Vec<NodeId>,
    inner_ctrls: FxHashSet<NodeId>,
}

fn trace_diamond_cfg(
    graph: &Graph,
    c0: NodeId,
    c1: NodeId,
    retreating: &FxHashSet<NodeId>,
) -> Option<DiamondCfg> {
    let (r0, ch0) = strip_single_pred(graph, c0, retreating)?;
    let (r1, ch1) = strip_single_pred(graph, c1, retreating)?;

    // Shape A: single `If` splitting into two arms joining at `merge`.
    if let (Some((if0, p0)), Some((if1, p1))) = (if_proj_owner(graph, r0), if_proj_owner(graph, r1))
    {
        if if0 == if1 && p0 != p1 {
            let entry_ctrl = graph.node_opt(if0)?.input_opt(0)?;
            let mut inner_ctrls = FxHashSet::default();
            inner_ctrls.extend([if0, r0, r1]);
            inner_ctrls.extend(ch0);
            inner_ctrls.extend(ch1);
            return Some(DiamondCfg {
                entry_if: if0,
                entry_ctrl,
                inner_ifs: vec![if0],
                inner_ctrls,
            });
        }
    }

    // Shape B: two chained `If`s (`if1 -> if2`) where the two non-cache arms
    // (or non-alloc arms) join at a 2-input `join_arm` `Op::Merge`.
    let try_two_if = |arm_merge_root: NodeId,
                      arm_merge_chain: &[NodeId],
                      single_root: NodeId,
                      single_chain: &[NodeId]|
     -> Option<DiamondCfg> {
        let mn = graph.node_opt(arm_merge_root)?;
        if mn.op != Op::Merge || mn.inputs.len() != 2 || retreating.contains(&arm_merge_root) {
            return None;
        }
        let (if2, q) = if_proj_owner(graph, single_root)?;
        let if2_ctrl = graph.node_opt(if2)?.input_opt(0)?;
        let (if1_proj, mid_chain) = strip_single_pred(graph, if2_ctrl, retreating)?;
        let (if1, p) = if_proj_owner(graph, if1_proj)?;
        if if1 == if2 {
            return None;
        }
        let (mr0, mch0) = strip_single_pred(graph, mn.inputs[0], retreating)?;
        let (mr1, mch1) = strip_single_pred(graph, mn.inputs[1], retreating)?;
        let want_a = if_proj_owner(graph, mr0)?;
        let want_b = if_proj_owner(graph, mr1)?;
        let expected_1 = (if1, 1 - p);
        let expected_2 = (if2, 1 - q);
        if !((want_a == expected_1 && want_b == expected_2)
            || (want_a == expected_2 && want_b == expected_1))
        {
            return None;
        }
        let entry_ctrl = graph.node_opt(if1)?.input_opt(0)?;
        let mut inner_ctrls = FxHashSet::default();
        inner_ctrls.extend([
            if1,
            if2,
            if1_proj,
            single_root,
            arm_merge_root,
            mr0,
            mr1,
        ]);
        inner_ctrls.extend(arm_merge_chain.iter().copied());
        inner_ctrls.extend(single_chain.iter().copied());
        inner_ctrls.extend(mid_chain);
        inner_ctrls.extend(mch0);
        inner_ctrls.extend(mch1);
        Some(DiamondCfg {
            entry_if: if1,
            entry_ctrl,
            inner_ifs: vec![if1, if2],
            inner_ctrls,
        })
    };

    try_two_if(r0, &ch0, r1, &ch1).or_else(|| try_two_if(r1, &ch1, r0, &ch0))
}

fn is_pure_floating_op(op: &Op) -> bool {
    matches!(
        op,
        Op::Const(_)
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Neg
            | Op::Cmp(_)
            | Op::I2L
            | Op::L2I
            | Op::I2B
            | Op::I2C
            | Op::I2S
    )
}

fn collect_pure_internal_user(
    graph: &Graph,
    users: &[Vec<NodeId>],
    start: NodeId,
    inner_ctrls: &FxHashSet<NodeId>,
    inner_nodes: &FxHashSet<NodeId>,
    merge_mem_set: &FxHashSet<NodeId>,
    pure_internal: &mut FxHashSet<NodeId>,
) -> bool {
    if inner_ctrls.contains(&start) || inner_nodes.contains(&start) || merge_mem_set.contains(&start)
    {
        return true;
    }
    if pure_internal.contains(&start) {
        return true;
    }
    let Some(sn) = graph.node_opt(start) else {
        return false;
    };
    if !is_pure_floating_op(&sn.op) {
        return false;
    }
    // Optimistically insert to break impossible cycles, then validate all users.
    pure_internal.insert(start);
    let Some(us) = users.get(start as usize) else {
        return false;
    };
    for &u in us {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op == Op::Dead {
            continue;
        }
        if !collect_pure_internal_user(
            graph,
            users,
            u,
            inner_ctrls,
            inner_nodes,
            merge_mem_set,
            pure_internal,
        ) {
            return false;
        }
    }
    true
}

fn is_allowed_inner_op(op: &Op, nid: NodeId, new_obj: NodeId, store: NodeId, cache_load: NodeId) -> bool {
    if nid == new_obj || nid == store || nid == cache_load {
        return true;
    }
    matches!(
        op,
        Op::LoadStatic { .. }
            | Op::IndyRootRef { .. }
            | Op::ArrayLength
            | Op::Guard { .. }
            | Op::Const(_)
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Neg
            | Op::Cmp(_)
            | Op::I2L
            | Op::L2I
            | Op::I2B
            | Op::I2C
            | Op::I2S
    )
}

pub(crate) fn box_value_of_owner(graph: &Graph, nid: NodeId) -> Option<(usize, bool)> {
    graph.box_value_of_owner(nid)
}

fn resolve_entry_mem(
    graph: &Graph,
    seeds: &[NodeId],
    inner_nodes: &FxHashSet<NodeId>,
) -> Option<NodeId> {
    let mut entry_mem: Option<NodeId> = None;
    let mut stack: Vec<NodeId> = seeds.to_vec();
    let mut seen = FxHashSet::default();
    while let Some(cur) = stack.pop() {
        if cur == NO_NODE || !seen.insert(cur) {
            continue;
        }
        if inner_nodes.contains(&cur) {
            let n = graph.node_opt(cur)?;
            if n.op == Op::Phi {
                if n.ty != IrType::Memory {
                    return None;
                }
                for &inp in n.inputs.iter().skip(1) {
                    stack.push(inp);
                }
            } else {
                let slot = memory_token_slot(n)?;
                stack.push(n.input_opt(slot)?);
            }
        } else {
            let n = graph.node_opt(cur)?;
            if n.op == Op::Dead {
                return None;
            }
            match entry_mem {
                None => entry_mem = Some(cur),
                Some(prev) if prev == cur => {}
                Some(_) => return None,
            }
        }
    }
    entry_mem
}

fn surviving_mem_token(
    graph: &Graph,
    node: NodeId,
    killed_set: &FxHashSet<NodeId>,
    entry_mem: NodeId,
) -> Option<NodeId> {
    let mut cur = graph.node_opt(node)?.input_opt(1)?;
    for _ in 0..32 {
        if cur == NO_NODE {
            return None;
        }
        if !killed_set.contains(&cur) {
            return Some(cur);
        }
        let cn = graph.node_opt(cur)?;
        if cn.op == Op::Phi {
            return Some(entry_mem);
        }
        let Some(slot) = memory_token_slot(cn) else {
            return Some(entry_mem);
        };
        cur = cn.input_opt(slot)?;
    }
    None
}

fn any_surviving_consultable_snapshot_names(
    graph: &Graph,
    killed_set: &FxHashSet<NodeId>,
    unreplaced_killed: &FxHashSet<NodeId>,
) -> bool {
    if graph.safepoints.is_empty() {
        return false;
    }
    // Monitor stack slots may never become NO_NODE.
    for sp in &graph.safepoints {
        for &m in &sp.monitors {
            if unreplaced_killed.contains(&m) {
                return true;
            }
        }
    }

    let splices = splice_resume_map_this_build();
    let snapshot_bcis: FxHashSet<usize> = graph
        .safepoints
        .iter()
        .filter(|sp| !sp.is_splice_state())
        .map(|sp| sp.bci)
        .collect();
    let chain_bcis: FxHashSet<usize> = graph
        .safepoints
        .iter()
        .filter(|sp| sp.is_guard_splice_state())
        .map(|sp| sp.bci)
        .collect();
    let resume = |pc: usize| -> Option<usize> {
        if snapshot_bcis.contains(&pc) {
            return Some(pc);
        }
        let at = splices.as_ref()?.resume_bci(pc)?;
        snapshot_bcis.contains(&at).then_some(at)
    };

    let mut bcis: FxHashSet<usize> = FxHashSet::default();
    let mut claimed: FxHashSet<u32> = FxHashSet::default();
    let mut all_consultable = false;

    for (idx, n) in graph.nodes.iter().enumerate() {
        let nid = idx as NodeId;
        if n.op == Op::Dead || killed_set.contains(&nid) {
            continue;
        }
        if let Some(si) = n.frame_snapshot {
            claimed.insert(si);
        }
        if matches!(n.op, Op::Merge | Op::Region) {
            if let Some(pc) = n.bytecode_pc {
                bcis.insert(pc);
                if let Some(at) = splices.as_ref().and_then(|m| m.resume_bci(pc)) {
                    bcis.insert(at);
                }
            }
            continue;
        }
        if let Some(pc) = n.bytecode_pc {
            if chain_bcis.contains(&pc) && !op_cannot_deopt(&n.op) {
                bcis.insert(pc);
            }
        }
        if let Op::Guard { bci } = n.op {
            if chain_bcis.contains(&bci) {
                bcis.insert(bci);
            }
        }
        if node_cannot_deopt(graph, n) {
            continue;
        }
        let Some(pc) = n.bytecode_pc else {
            all_consultable = true;
            break;
        };
        let Some(r) = resume(pc) else {
            all_consultable = true;
            break;
        };
        bcis.insert(r);
        if let Op::Guard { bci } = n.op {
            let Some(rb) = resume(bci) else {
                all_consultable = true;
                break;
            };
            bcis.insert(rb);
        }
    }

    let post_call_live: Vec<bool> = graph
        .safepoints
        .iter()
        .map(|sp| {
            sp.post_call_of != NO_NODE
                && !killed_set.contains(&sp.post_call_of)
                && graph
                    .node_opt(sp.post_call_of)
                    .is_some_and(|n| n.op != Op::Dead)
        })
        .collect();

    for (si, sp) in graph.safepoints.iter().enumerate() {
        let consultable = all_consultable
            || bcis.contains(&sp.bci)
            || claimed.contains(&(si as u32))
            || post_call_live[si];
        if !consultable {
            continue;
        }
        let names_unreplaced = sp
            .locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .any(|v| unreplaced_killed.contains(v))
            || sp.sb_virtual_builders.iter().any(|b| {
                b.parts.iter().any(|p| match p {
                    SbVirtualPart::Value { val, .. } => unreplaced_killed.contains(val),
                    _ => false,
                })
            });
        if names_unreplaced {
            return true;
        }
    }
    false
}

fn plan_diamond_fold(
    graph: &Graph,
    users: &[Vec<NodeId>],
    retreating: &FxHashSet<NodeId>,
    phi: NodeId,
) -> Option<DiamondPlan> {
    let pn = graph.node_opt(phi)?;
    if pn.op != Op::Phi || pn.ty != IrType::Ref || pn.inputs.len() != 3 {
        return None;
    }
    let merge = pn.inputs[0];
    let mn = graph.node_opt(merge)?;
    if mn.op != Op::Merge || mn.inputs.len() != 2 || retreating.contains(&merge) {
        return None;
    }
    let v0 = pn.inputs[1];
    let v1 = pn.inputs[2];
    if v0 == v1 {
        return None;
    }

    let (new_obj, cache_load, alloc_idx, cache_idx) = match (
        &graph.node_opt(v0)?.op,
        &graph.node_opt(v1)?.op,
    ) {
        (
            Op::New {
                class_id: _,
                num_fields: 1,
            },
            Op::ArrayLoad(MemKind::Ref),
        ) => (v0, v1, 0usize, 1usize),
        (
            Op::ArrayLoad(MemKind::Ref),
            Op::New {
                class_id: _,
                num_fields: 1,
            },
        ) => (v1, v0, 1usize, 0usize),
        _ => return None,
    };

    let Op::New {
        class_id,
        num_fields: 1,
    } = graph.node_opt(new_obj)?.op
    else {
        return None;
    };
    let (expected_ty, expected_mk, expected_uop) = wrapper_type_and_kind(graph, class_id)?;

    // Unique Store into `new_obj` carrying `value` at constant field offset `off_val`.
    let mut store_opt: Option<(NodeId, i64, NodeId)> = None;
    for &u in users.get(new_obj as usize)? {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op == Op::Dead {
            continue;
        }
        if let Op::Store(mk) = un.op {
            if un.inputs.get(2) == Some(&new_obj) {
                if store_opt.is_some_and(|(prev, _, _)| prev != u)
                    || mk != expected_mk
                    || un.inputs.len() < 5
                {
                    return None;
                }
                let off_val = const_int(graph, un.inputs[3])?;
                let val = un.inputs[4];
                if graph.node_opt(val)?.ty != expected_ty {
                    return None;
                }
                store_opt = Some((u, off_val, val));
            }
        }
    }
    let (store, off_val, value) = store_opt?;
    if graph.node_opt(value)?.op == Op::Dead {
        return None;
    }

    // `cache_load` must read from a static/root cache array using an index derived from `value`.
    let cn = graph.node_opt(cache_load)?;
    if cn.inputs.len() < 4 {
        return None;
    }
    let arr = cn.inputs[2];
    let idx = cn.inputs[3];
    let arr_op = &graph.node_opt(arr)?.op;
    let is_static_cache = matches!(
        arr_op,
        Op::LoadStatic {
            type_tag: b'[' | b'L',
            ..
        } | Op::IndyRootRef { .. }
    );
    if !is_static_cache || !is_derived_from_value(graph, idx, value, 0) {
        return None;
    }

    let cfg = trace_diamond_cfg(
        graph,
        mn.inputs[alloc_idx],
        mn.inputs[cache_idx],
        retreating,
    )?;
    if cfg.inner_ctrls.contains(&merge)
        || cfg.inner_ctrls.contains(&cfg.entry_ctrl)
        || cfg
            .inner_ctrls
            .iter()
            .any(|c| retreating.contains(c))
    {
        return None;
    }
    if cfg.inner_ifs.iter().any(|&iff| {
        graph
            .node_opt(iff)
            .and_then(|n| n.input_opt(1))
            .is_none_or(|c| is_jump_entered_cond(graph, c))
    }) {
        return None;
    }
    let has_value_compare = cfg.inner_ifs.iter().any(|&iff| {
        graph
            .node_opt(iff)
            .and_then(|n| n.input_opt(1))
            .is_some_and(|c| cond_mentions_value(graph, c, value, 0))
    });
    if !has_value_compare {
        return None;
    }

    // Collect `merge` Phis (`phi` + optional `Memory` Phis) and reject any other Phi on `merge`.
    let mut merge_mem_phis = Vec::new();
    for &u in users.get(merge as usize)? {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op == Op::Dead {
            continue;
        }
        if un.op == Op::Phi && un.input_opt(0) == Some(merge) {
            if u == phi {
                continue;
            }
            if un.ty == IrType::Memory && un.inputs.len() == 3 {
                merge_mem_phis.push(u);
            } else {
                return None;
            }
        }
    }

    // Collect and validate every node anchored inside `inner_ctrls`.
    let mut inner_nodes = FxHashSet::default();
    for &c in &cfg.inner_ctrls {
        for &u in users.get(c as usize)? {
            if u == merge || cfg.inner_ctrls.contains(&u) {
                continue;
            }
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if un.op == Op::Dead {
                continue;
            }
            if un.input_opt(0) != Some(c) {
                return None;
            }
            if un.op == Op::Phi {
                if un.ty != IrType::Memory {
                    return None;
                }
                inner_nodes.insert(u);
                continue;
            }
            if !is_allowed_inner_op(&un.op, u, new_obj, store, cache_load) {
                return None;
            }
            inner_nodes.insert(u);
        }
    }
    if !inner_nodes.contains(&new_obj)
        || !inner_nodes.contains(&store)
        || !inner_nodes.contains(&cache_load)
    {
        return None;
    }
    let expected_is_long = expected_ty == IrType::Long;
    let Some((root_base, owner_is_long)) = box_value_of_owner(graph, new_obj) else {
        return None;
    };
    if owner_is_long != expected_is_long {
        return None;
    }
    let want_owner = Some((root_base, expected_is_long));
    if box_value_of_owner(graph, store) != want_owner
        || box_value_of_owner(graph, cache_load) != want_owner
        || cfg
            .inner_ifs
            .iter()
            .any(|&iff| box_value_of_owner(graph, iff) != want_owner)
    {
        return None;
    }
    for &nid in &inner_nodes {
        let Some(nn) = graph.node_opt(nid) else {
            return None;
        };
        if matches!(
            nn.op,
            Op::Guard { .. }
                | Op::ArrayLoad(_)
                | Op::ArrayLength
                | Op::LoadStatic { .. }
                | Op::IndyRootRef { .. }
        ) && box_value_of_owner(graph, nid) != want_owner
        {
            return None;
        }
    }

    // Ensure `inner_nodes` do not escape outside `{inner_ctrls, inner_nodes, phi, merge_mem_phis}`,
    // while pulling in any floating pure compare/arithmetic nodes (such as
    // `static_arr != null` or `idx < arr_len`) consumed solely inside the diamond.
    let merge_mem_set: FxHashSet<NodeId> = merge_mem_phis.iter().copied().collect();
    let mut pure_internal = FxHashSet::default();
    for &nid in &inner_nodes {
        for &u in users.get(nid as usize)? {
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if un.op == Op::Dead {
                continue;
            }
            if cfg.inner_ctrls.contains(&u)
                || inner_nodes.contains(&u)
                || merge_mem_set.contains(&u)
            {
                continue;
            }
            if (nid == new_obj || nid == cache_load) && u == phi {
                continue;
            }
            if !collect_pure_internal_user(
                graph,
                users,
                u,
                &cfg.inner_ctrls,
                &inner_nodes,
                &merge_mem_set,
                &mut pure_internal,
            ) {
                return None;
            }
        }
    }
    inner_nodes.extend(pure_internal);

    // Trace a single dominating `entry_mem` before the diamond.
    let mut mem_seeds: Vec<NodeId> = Vec::new();
    for &mp in &merge_mem_phis {
        let mpn = graph.node_opt(mp)?;
        mem_seeds.push(mpn.inputs[1]);
        mem_seeds.push(mpn.inputs[2]);
    }
    if let Some(s) = memory_token_slot(graph.node_opt(store)?) {
        mem_seeds.push(graph.node_opt(store)?.input_opt(s)?);
    }
    if let Some(s) = memory_token_slot(graph.node_opt(cache_load)?) {
        mem_seeds.push(graph.node_opt(cache_load)?.input_opt(s)?);
    }
    let entry_mem = resolve_entry_mem(graph, &mem_seeds, &inner_nodes)?;
    if cfg.inner_ctrls.contains(&entry_mem)
        || inner_nodes.contains(&entry_mem)
        || entry_mem == phi
        || entry_mem == merge
        || merge_mem_set.contains(&entry_mem)
    {
        return None;
    }

    // Collect every non-snapshot user of `phi` and require it to be a matching
    // field `Load`, `Unbox`, or null comparison `Cmp(Ne/Eq, phi, 0)`.
    let mut folded_readers = Vec::new();
    let mut null_cmps = Vec::new();
    for &u in users.get(phi as usize)? {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op == Op::Dead {
            continue;
        }
        match &un.op {
            Op::Load(mk)
                if *mk == expected_mk
                    && un.inputs.len() >= 4
                    && un.inputs[2] == phi
                    && const_int(graph, un.inputs[3]) == Some(off_val) =>
            {
                folded_readers.push(u);
            }
            Op::Unbox { op, class_id: uc }
                if *op == expected_uop
                    && *uc == class_id
                    && un.inputs.len() == 3
                    && un.inputs[2] == phi =>
            {
                folded_readers.push(u);
            }
            Op::Cmp(cc @ (CmpOp::Ne | CmpOp::Eq)) if un.inputs.len() == 2 => {
                let (a, b) = (un.inputs[0], un.inputs[1]);
                if (a == phi && is_zero_const(graph, b)) || (b == phi && is_zero_const(graph, a))
                {
                    null_cmps.push((u, *cc == CmpOp::Ne));
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    folded_readers.sort_unstable();
    folded_readers.dedup();
    null_cmps.sort_unstable();
    null_cmps.dedup();

    let reader_set: FxHashSet<NodeId> = folded_readers.iter().copied().collect();
    let mut folded_guards = Vec::new();
    for &(cmp_id, is_ne) in &null_cmps {
        if !is_ne {
            continue;
        }
        for &gu in users.get(cmp_id as usize)? {
            let Some(gn) = graph.node_opt(gu) else {
                continue;
            };
            if gn.op == Op::Dead {
                continue;
            }
            if matches!(gn.op, Op::Guard { .. }) && gn.input_opt(1) == Some(cmp_id) {
                let only_folded_users = users
                    .get(gu as usize)
                    .map(|us| {
                        us.iter().all(|&uu| {
                            reader_set.contains(&uu)
                                || graph.node_opt(uu).is_none_or(|n| n.op == Op::Dead)
                        })
                    })
                    .unwrap_or(true);
                if only_folded_users {
                    folded_guards.push(gu);
                }
            }
        }
    }
    folded_guards.sort_unstable();
    folded_guards.dedup();

    let mut killed_set = FxHashSet::default();
    killed_set.insert(phi);
    killed_set.insert(merge);
    killed_set.extend(merge_mem_phis.iter().copied());
    killed_set.extend(cfg.inner_ctrls.iter().copied());
    killed_set.extend(inner_nodes.iter().copied());
    killed_set.extend(folded_readers.iter().copied());
    killed_set.extend(folded_guards.iter().copied());
    killed_set.extend(null_cmps.iter().map(|&(id, _)| id));

    // Any node that is killed WITHOUT calling `replace_all_uses` to a live
    // equivalent must not be referenced by a surviving consultable snapshot.
    let mut unreplaced_killed = FxHashSet::default();
    unreplaced_killed.insert(phi);
    unreplaced_killed.insert(merge);
    unreplaced_killed.extend(cfg.inner_ctrls.iter().copied());
    unreplaced_killed.extend(inner_nodes.iter().copied());
    unreplaced_killed.extend(folded_guards.iter().copied());

    if any_surviving_consultable_snapshot_names(graph, &killed_set, &unreplaced_killed) {
        return None;
    }

    Some(DiamondPlan {
        phi,
        merge,
        entry_ctrl: cfg.entry_ctrl,
        entry_mem,
        value,
        merge_mem_phis,
        folded_readers,
        null_cmps,
        folded_guards,
        inner_ctrls: cfg.inner_ctrls,
        inner_nodes,
        killed_set,
    })
}

fn apply_diamond_fold(graph: &mut Graph, plan: DiamondPlan) {
    // Resolve surviving memory tokens for each folded reader before mutating/killing.
    let reader_tokens: Vec<(NodeId, NodeId)> = plan
        .folded_readers
        .iter()
        .filter_map(|&r| {
            surviving_mem_token(graph, r, &plan.killed_set, plan.entry_mem).map(|tok| (r, tok))
        })
        .collect();

    for (r, tok) in reader_tokens {
        for u in graph.users_of(r) {
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if un.op == Op::Dead || plan.killed_set.contains(&u) {
                continue;
            }
            let slots: Vec<usize> = un
                .inputs
                .iter()
                .enumerate()
                .filter_map(|(i, &inp)| (inp == r && is_memory_token_slot(un, i)).then_some(i))
                .collect();
            for i in slots {
                graph.set_input(u, i, tok);
            }
        }
        graph.replace_all_uses(r, plan.value);
        graph.kill(r);
    }

    for (cmp_id, is_ne) in plan.null_cmps {
        let c = graph.add(Op::Const(i64::from(is_ne)), IrType::Int, vec![], None);
        graph.replace_all_uses(cmp_id, c);
        graph.kill(cmp_id);
    }

    for g_id in plan.folded_guards {
        graph.kill(g_id);
    }

    for mp in plan.merge_mem_phis {
        graph.replace_all_uses(mp, plan.entry_mem);
        graph.kill(mp);
    }

    graph.kill(plan.phi);
    graph.replace_all_uses(plan.merge, plan.entry_ctrl);
    graph.kill(plan.merge);

    for nid in plan.inner_nodes {
        graph.kill(nid);
    }
    for cid in plan.inner_ctrls {
        graph.kill(cid);
    }
}
