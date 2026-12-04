// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Register-residency, home-elision, and cold-edge reload helpers for
//! collection/virtual/typecheck/sync loop kernels (`OpCostRows`):
//! - Promote hot loop-invariant `Ref`s (`TWO`, `OBJS`, `FOUR`, `KEYS`, `tab`,
//!   `ed`, `LIST`, `sb`), diamond-merge `Ref` phis (`v_phi`), and hot loop
//!   `Int`/`Long` values into unused exclusive callee-saved GPRs (`IR_LOWER_LS_GPRS`).
//! - Drop dead `[rbp-...]` home stores for `!deopt_named_reachable` single-block
//!   `Int`/`Long` values in `IR_LS_CALLER_SAVED_GPRS` whose live range in the
//!   block has no caller-saved clobber.
//! - Preserve exclusive callee-saved `Ref` GPR residency across GC-free merges
//!   and reload invalidated dominating invariant `Ref` GPRs on cold GC/call edges.

use super::*;

fn node_is_gc_call_free(lo: &Lowerer<'_>, id: NodeId, n: &Node) -> bool {
    if lo.ref_node_never_runs_gc(id) {
        return true;
    }
    match &n.op {
        Op::LoadStatic {
            class_id,
            field_index,
            type_tag,
            ..
        } => lo.load_static_reads_directly(*class_id, *field_index, *type_tag),
        Op::StoreStatic {
            class_id,
            field_index,
            type_tag,
            ..
        } => lo.inline_putstatic_reads_directly(*class_id, *field_index, *type_tag),
        _ => false,
    }
}

pub(in crate::ir_lower) fn block_is_gc_call_free(lo: &Lowerer<'_>, block_idx: usize) -> bool {
    let Some(blk) = lo.schedule.blocks.get(block_idx) else {
        return false;
    };
    for &id in &blk.nodes {
        let Some(n) = lo.graph.nodes.get(id as usize) else {
            return false;
        };
        if !node_is_gc_call_free(lo, id, n) {
            return false;
        }
    }
    if let Some(tid) = blk.terminator {
        let Some(tn) = lo.graph.nodes.get(tid as usize) else {
            return false;
        };
        if !op_cannot_deopt(&tn.op) {
            return false;
        }
    }
    true
}

fn node_def_block(lo: &Lowerer<'_>, id: NodeId) -> Option<usize> {
    let n = lo.graph.nodes.get(id as usize)?;
    if n.op == Op::Start {
        return Some(0);
    }
    if n.op == Op::Phi {
        return n.input_opt(0).and_then(|c| lo.block_of_ctrl(c));
    }
    lo.schedule
        .blocks
        .iter()
        .position(|b| b.nodes.contains(&id))
        .or_else(|| matches!(n.op, Op::Param(_)).then_some(0))
}

fn block_dominates(lo: &Lowerer<'_>, dom: usize, target: usize) -> bool {
    let d = &lo.schedule.dom;
    d.is_reachable(dom) && d.is_reachable(target) && d.dominates(dom, target)
}

fn unshared_slot_range(lo: &Lowerer<'_>, id: usize) -> Option<LiveRange> {
    if lo.lazy_ref_home.get(id).copied().unwrap_or(false) {
        return None;
    }
    let c = lo.slot_plan.node_color.get(id).copied().flatten()?;
    let r = lo.slot_plan.range.get(id).copied().flatten()?;
    if lo
        .slot_plan
        .node_color
        .iter()
        .enumerate()
        .any(|(o, oc)| {
            o != id
                && *oc == Some(c)
                && lo
                    .slot_plan
                    .range
                    .get(o)
                    .copied()
                    .flatten()
                    .is_none_or(|ro| ro.lo <= r.hi && r.lo <= ro.hi)
        })
    {
        return None;
    }
    Some(r)
}

fn slot_range_covers_block(lo: &Lowerer<'_>, r: LiveRange, b: usize) -> bool {
    let Some(blk) = lo.schedule.blocks.get(b) else {
        return false;
    };
    if blk.nodes.is_empty() && blk.terminator.is_none() {
        return slot_plan_spans(&lo.schedule, &lo.slot_plan.pos_of)
            .and_then(|spans| spans.get(b).copied())
            .is_some_and(|(s, _)| r.lo <= s && s <= r.hi);
    }
    blk.nodes.iter().copied().chain(blk.terminator).all(|nid| {
        lo.slot_plan
            .pos_of
            .get(nid as usize)
            .copied()
            .flatten()
            .is_some_and(|p| r.lo <= p && p <= r.hi)
    })
}

fn is_gpr_completely_free(lo: &Lowerer<'_>, reg: u8) -> bool {
    if lo.gp_reg_of.iter().any(|g| *g == Some(reg)) {
        return false;
    }
    if lo
        .ls_at
        .iter()
        .flatten()
        .any(|t| t.destination() == Some((reg, true)))
    {
        return false;
    }
    if lo
        .ls_edge_copies
        .iter()
        .flat_map(|e| e.copies.iter())
        .any(|&(_, r, gp)| gp && r == reg)
    {
        return false;
    }
    true
}

fn loop_blocks_set(lo: &Lowerer<'_>) -> Vec<bool> {
    let nb = lo.schedule.blocks.len();
    let mut in_loop = vec![false; nb];
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for &succ in &blk.successors {
            if succ <= b && succ < nb {
                for k in succ..=b {
                    in_loop[k] = true;
                }
            }
        }
    }
    in_loop
}

fn collect_accum_chain(
    lo: &Lowerer<'_>,
    phi_id: usize,
    db: usize,
    ty: IrType,
    inputs: &[NodeId],
    in_loop: &[bool],
    block_of_node: &[Option<usize>],
    total_uses: &[usize],
    users: &[Vec<usize>],
) -> Vec<usize> {
    let mut chain: Vec<usize> = Vec::new();
    let mut curr = phi_id;
    loop {
        let mut in_loop_users = users[curr].iter().copied().filter(|&uid| {
            block_of_node
                .get(uid)
                .copied()
                .flatten()
                .is_some_and(|ub| in_loop[ub])
        });
        let Some(next) = in_loop_users.next() else {
            return Vec::new();
        };
        if in_loop_users.next().is_some() {
            return Vec::new();
        }
        if curr != phi_id && total_uses[curr] != 1 {
            return Vec::new();
        }
        if curr == phi_id && total_uses[phi_id] > 1 && block_of_node[next] == Some(db) {
            return Vec::new();
        }
        let Some(nn) = lo.graph.nodes.get(next) else {
            return Vec::new();
        };
        if nn.op != Op::Add
            || nn.ty != ty
            || nn.inputs.len() != 2
            || lo.gp_reg_of.get(next).copied().flatten().is_some()
            || lo.ls_managed.get(next).copied().unwrap_or(false)
            || lo.lazy_ref_home.get(next).copied().unwrap_or(false)
            || lo.slot_plan.range.get(next).copied().flatten().is_none()
            || !nn.inputs.contains(&(curr as NodeId))
            || chain.contains(&next)
        {
            return Vec::new();
        }
        chain.push(next);
        if inputs.iter().skip(1).any(|&inp| inp == next as NodeId) {
            return chain;
        }
        curr = next;
    }
}

fn gpr_free_for_range(
    lo: &Lowerer<'_>,
    reg: u8,
    span: LiveRange,
    is_ref: bool,
    def_id: usize,
    def_b: usize,
) -> bool {
    if !IR_LOWER_LS_GPRS.contains(&reg) || lo.biased_card_reg.is_some_and(|(br, _)| br == reg) {
        return false;
    }
    if is_gpr_completely_free(lo, reg) {
        return true;
    }
    if lo
        .ls_edge_copies
        .iter()
        .flat_map(|e| e.copies.iter())
        .any(|&(_, r, gp)| gp && r == reg)
    {
        return false;
    }
    for pos in span.lo..=span.hi {
        if lo
            .ls_at
            .get(pos)
            .is_some_and(|ts| ts.iter().any(|t| t.destination() == Some((reg, true))))
        {
            return false;
        }
    }
    let limit = lo.gp_reg_of.len().max(lo.ls_managed.len());
    for other in 0..limit {
        let gp_owner = lo.gp_reg_of.get(other).copied().flatten() == Some(reg);
        let ls_owner = lo.ls_managed.get(other).copied().unwrap_or(false)
            && lo.ls_split_registers(other as NodeId, true).contains(&reg);
        if !gp_owner && !ls_owner {
            continue;
        }
        let Some(wr) = lo.slot_plan.range.get(other).copied().flatten() else {
            return false;
        };
        if !(wr.hi < span.lo || wr.lo > span.hi) {
            return false;
        }
    }
    if is_ref {
        // Sharing a callee-saved GPR across disjoint ranges disables exclusive Ref
        // tracking (`is_exclusive_ref_gpr`), so allow only if no GC call occurs in `span`.
        let Some(spans) = slot_plan_spans(&lo.schedule, &lo.slot_plan.pos_of) else {
            return false;
        };
        if !def_block_tail_is_gc_call_free(lo, def_id, def_b) {
            return false;
        }
        for (b, &(bs, be)) in spans.iter().enumerate() {
            if b != def_b && !(be < span.lo || bs > span.hi) && !block_is_gc_call_free(lo, b) {
                return false;
            }
        }
    }
    true
}

/// Promote hot loop-invariant `Ref`s, loop diamond `Ref` phis, and hot `Int`/`Long`
/// values (including loop `Long` accumulator chains) into unused or range-disjoint
/// callee-saved GPRs in `IR_LOWER_LS_GPRS`.
pub(in crate::ir_lower) fn promote_opcost_loop_gprs(lo: &mut Lowerer<'_>) {
    if lo.schedule.blocks.is_empty() || lo.gp_reg_of.is_empty() {
        return;
    }

    let nb = lo.schedule.blocks.len();
    let in_loop = loop_blocks_set(lo);
    let mut natural_loops: Vec<Vec<bool>> = Vec::new();
    for (hdr, blk) in lo.schedule.blocks.iter().enumerate() {
        for &latch in &blk.predecessors {
            if latch >= hdr && latch < nb && block_dominates(lo, hdr, latch) {
                let mut lp = vec![false; nb];
                lp[hdr] = true;
                lp[latch] = true;
                let mut work = vec![latch];
                while let Some(b) = work.pop() {
                    if b == hdr {
                        continue;
                    }
                    for &p in &lo.schedule.blocks[b].predecessors {
                        if p < nb && block_dominates(lo, hdr, p) && !lp[p] {
                            lp[p] = true;
                            work.push(p);
                        }
                    }
                }
                natural_loops.push(lp);
            }
        }
    }
    let n_nodes = lo.graph.nodes.len();
    let mut def_blk = vec![None; n_nodes];
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for &id in &blk.nodes {
            if (id as usize) < n_nodes {
                def_blk[id as usize] = Some(b);
            }
        }
    }
    for (id, node) in lo.graph.nodes.iter().enumerate() {
        if node.op == Op::Start {
            def_blk[id] = Some(0);
        } else if node.op == Op::Phi {
            def_blk[id] = node.input_opt(0).and_then(|c| lo.block_of_ctrl(c));
        }
    }

    // Count uses inside loops and across blocks.
    let mut loop_uses = vec![0usize; n_nodes];
    let mut loop_use_blks: Vec<Vec<usize>> = vec![Vec::new(); n_nodes];
    let mut total_uses = vec![0usize; n_nodes];
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); n_nodes];
    let mut cross_block = vec![false; n_nodes];
    let mut block_of_node = vec![None; n_nodes];
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for &id in &blk.nodes {
            if (id as usize) < n_nodes {
                block_of_node[id as usize] = Some(b);
            }
        }
        if let Some(term) = blk.terminator {
            if (term as usize) < n_nodes {
                block_of_node[term as usize] = Some(b);
            }
        }
    }
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        let mut iter_ids: Vec<NodeId> = blk.nodes.clone();
        if let Some(t) = blk.terminator {
            iter_ids.push(t);
        }
        for uid in iter_ids {
            let Some(un) = lo.graph.nodes.get(uid as usize) else {
                continue;
            };
            for inp in lo.value_flow.operands(uid, un, false) {
                let u = inp as usize;
                if u >= n_nodes {
                    continue;
                }
                total_uses[u] += 1;
                users[u].push(uid as usize);
                if in_loop[b] {
                    loop_uses[u] += 1;
                    if un.op != Op::Phi {
                        loop_use_blks[u].push(b);
                    }
                }
                if def_blk[u] != Some(b) {
                    cross_block[u] = true;
                }
            }
        }
    }

    struct LoopCandidate {
        score: usize,
        id: usize,
        db: usize,
        span: LiveRange,
        is_ref: bool,
        chain: Vec<usize>,
    }

    let mut candidates: Vec<LoopCandidate> = Vec::new();
    for id in 0..n_nodes.min(lo.gp_reg_of.len()) {
        if lo.gp_reg_of[id].is_some()
            || lo.ls_managed.get(id).copied().unwrap_or(false)
            || lo.lazy_ref_home.get(id).copied().unwrap_or(false)
            || loop_uses[id] == 0
        {
            continue;
        }
        let Some(node) = lo.graph.nodes.get(id) else {
            continue;
        };
        if matches!(node.op, Op::Dead | Op::Const(_) | Op::ConstF(_)) {
            continue;
        }
        if lo.slot_plan.node_color.get(id).copied().flatten().is_none() {
            continue;
        }
        let Some(mut span) = lo.slot_plan.range.get(id).copied().flatten() else {
            continue;
        };
        let eligible_op = match node.op {
            Op::Phi => lo.phi_copy_regs_on,
            Op::Param(_) => {
                block_of_node[id].is_some()
                    && (node.ty == IrType::Ref
                        || (matches!(node.ty, IrType::Int | IrType::Long)
                            && ir_param_register_fill_enabled()
                            && !lo.poison_int_high_on))
            }
            _ => {
                block_of_node[id].is_some()
                    && (lo.home_is_one_store_rax(node)
                        || matches!(
                            node.op,
                            Op::Load(_)
                                | Op::ArrayLoad(_)
                                | Op::ArrayLength
                                | Op::LoadStatic { .. }
                                | Op::IndyRootRef { .. }
                        ))
            }
        };
        if !eligible_op {
            continue;
        }
        let Some(db) = def_blk[id] else {
            continue;
        };
        match node.ty {
            IrType::Ref => {
                if !lo.ref_residency_on {
                    continue;
                }
                let in_inner_preheader = in_loop[db]
                    && loop_use_blks[id].iter().all(|&ub| {
                        ub != db
                            && block_dominates(lo, db, ub)
                            && natural_loops.iter().any(|lp| lp[ub] && !lp[db])
                    });
                let is_inv = (!in_loop[db] || in_inner_preheader)
                    && loop_uses[id] > 0
                    && (db == 0
                        || loop_use_blks[id]
                            .iter()
                            .all(|&ub| block_dominates(lo, db, ub)));
                let is_phi = node.op == Op::Phi && in_loop[db];
                let score = if is_inv {
                    Some(1000 + loop_uses[id] * 100 + total_uses[id])
                } else if is_phi && cross_block[id] {
                    Some(700 + loop_uses[id] * 80)
                } else if loop_uses[id] >= 2 && cross_block[id] {
                    Some(400 + loop_uses[id] * 50)
                } else {
                    None
                };
                if let Some(score) = score {
                    candidates.push(LoopCandidate {
                        score,
                        id,
                        db,
                        span,
                        is_ref: true,
                        chain: Vec::new(),
                    });
                }
            }
            IrType::Int | IrType::Long => {
                // Promote loop-header Phis (with optional single-use `Op::Add` accumulator chains)
                // and cross-block loop values (`Int`/`Long`) with >= 2 uses in loops; skip
                // single-use non-header Merge Phis left in memory by `long_unread_phis`.
                let is_header_phi = node.op == Op::Phi
                    && lo.schedule.blocks[db]
                        .predecessors
                        .iter()
                        .any(|&p| p >= db);
                if (is_header_phi || !in_loop[db] || cross_block[id])
                    && (loop_uses[id] >= 2 || is_header_phi)
                {
                    let chain = if is_header_phi {
                        collect_accum_chain(
                            lo,
                            id,
                            db,
                            node.ty,
                            &node.inputs,
                            &in_loop,
                            &block_of_node,
                            &total_uses,
                            &users,
                        )
                    } else {
                        Vec::new()
                    };
                    for &link in &chain {
                        if let Some(lr) = lo.slot_plan.range.get(link).copied().flatten() {
                            span.lo = span.lo.min(lr.lo);
                            span.hi = span.hi.max(lr.hi);
                        }
                    }
                    let score = if !chain.is_empty() && node.ty == IrType::Long {
                        800 + loop_uses[id] * 30 + chain.len() * 40
                    } else {
                        let base = if is_header_phi { 300 } else { 150 };
                        base + loop_uses[id] * 30 + total_uses[id]
                    };
                    candidates.push(LoopCandidate {
                        score,
                        id,
                        db,
                        span,
                        is_ref: false,
                        chain,
                    });
                }
            }
            _ => {}
        }
    }
    candidates.sort_unstable_by(|a, b| b.score.cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    if candidates.is_empty() {
        return;
    }

    // `ir_gp_file()`: the prologue saves only that file (Win64 RSI/RDI are outside it).
    let mut free_gprs: Vec<u8> = ir_gp_file()
        .iter()
        .copied()
        .filter(|&r| IR_LOWER_LS_GPRS.contains(&r) && is_gpr_completely_free(lo, r))
        .collect();

    // If needed for high-value loop-invariant Refs / loop Phis / accumulators, evict a GPR
    // held solely by preheader-only (`!in_loop`) or single-block short-lived
    // non-Phi `Int` nodes (like `arr_len`, `px`, `cw`) that aren't `ls_managed`.
    let need_high_value = candidates.iter().filter(|c| c.score >= 700).count();
    if free_gprs.len() < need_high_value {
        for &r in ir_gp_file() {
            if !IR_LOWER_LS_GPRS.contains(&r) || free_gprs.contains(&r) {
                continue;
            }
            if lo
                .ls_at
                .iter()
                .flatten()
                .any(|t| t.destination() == Some((r, true)))
                || lo
                    .ls_edge_copies
                    .iter()
                    .flat_map(|e| e.copies.iter())
                    .any(|&(_, rr, gp)| gp && rr == r)
            {
                continue;
            }
            let owners: Vec<usize> = (0..lo.gp_reg_of.len())
                .filter(|&id| lo.gp_reg_of[id] == Some(r))
                .collect();
            let evictable = !owners.is_empty()
                && owners.iter().all(|&oid| {
                    let on = &lo.graph.nodes[oid];
                    let merge_single_use_phi = on.op == Op::Phi
                        && total_uses[oid] <= 1
                        && def_blk[oid].is_some_and(|db| {
                            !lo.schedule.blocks[db]
                                .predecessors
                                .iter()
                                .any(|&p| p >= db)
                        });
                    !lo.ls_managed.get(oid).copied().unwrap_or(false)
                        && !matches!(on.op, Op::Param(_))
                        && (merge_single_use_phi
                            || (on.op != Op::Phi
                                && on.ty == IrType::Int
                                && (loop_uses[oid] == 0
                                    || (!cross_block[oid] && total_uses[oid] <= 2))))
                });
            if evictable {
                for oid in owners {
                    lo.gp_reg_of[oid] = None;
                }
                free_gprs.push(r);
                if free_gprs.len() >= need_high_value {
                    break;
                }
            }
        }
    }

    for cand in candidates {
        if lo.gp_reg_of[cand.id].is_some()
            || cand
                .chain
                .iter()
                .any(|&link| lo.gp_reg_of.get(link).copied().flatten().is_some())
        {
            continue;
        }
        let needs_deopt_reg = lo
            .deopt_named_reachable
            .get(cand.id)
            .copied()
            .unwrap_or(true)
            || cand.chain.iter().any(|&link| {
                lo.deopt_named_reachable
                    .get(link)
                    .copied()
                    .unwrap_or(true)
            });
        let deopt_ok = |r: u8| !needs_deopt_reg || lo.deopt_image_holds_gpr(r);
        let chosen = ir_gp_file()
            .iter()
            .copied()
            .find(|&r| {
                IR_LOWER_LS_GPRS.contains(&r)
                    && !lo.biased_card_reg.is_some_and(|(br, _)| br == r)
                    && deopt_ok(r)
                    && is_gpr_completely_free(lo, r)
            })
            .or_else(|| {
                ir_gp_file().iter().copied().find(|&r| {
                    deopt_ok(r)
                        && gpr_free_for_range(lo, r, cand.span, cand.is_ref, cand.id, cand.db)
                })
            });
        if let Some(r) = chosen {
            lo.gp_reg_of[cand.id] = Some(r);
            for link in cand.chain {
                if let Some(slot) = lo.gp_reg_of.get_mut(link) {
                    *slot = Some(r);
                }
            }
        }
    }
}

/// Drop home stores for single-block `!deopt_named_reachable` `Int`/`Long`/`Ref` values
/// in `IR_LS_CALLER_SAVED_GPRS` (promoting unassigned trap-free `Load`/`ArrayLoad` defs
/// into free `R8`/`R9`) whose block-local live span has no caller-saved clobber.
pub(in crate::ir_lower) fn drop_caller_saved_safe_homes(lo: &mut Lowerer<'_>) {
    let caller_saved_admitted = lo.ls_caller_saved_on
        || (lo.reg_alloc_on
            && crate::ir_lower::promoted_pending_mark::caller_saved_admitted_with_mir(
                crate::ir_lower::promoted_pending_mark::ir_ls_caller_saved_enabled(),
                lo.mir_mode != MirMode::Off,
            ));
    if !caller_saved_admitted
        || !lo.elide_unnamed_homes_on
        || lo.mir_mode != MirMode::Off
        || lo.forced_chain_deopts
        || !ir_publish_at_def_enabled()
        || !ir_deopt_regs_enabled()
        || !ir_skip_live_republish_enabled()
        || !lo.phi_copy_regs_on
        || lo.home_dropped.is_empty()
        || lo.gp_reg_of.is_empty()
    {
        return;
    }
    let n_nodes = lo.graph.nodes.len();
    let mut user_blocks: Vec<Vec<(usize, Option<usize>)>> = vec![Vec::new(); n_nodes];
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for (pos, &uid) in blk.nodes.iter().enumerate() {
            if let Some(un) = lo.graph.nodes.get(uid as usize) {
                for inp in lo.value_flow.operands(uid, un, false) {
                    if (inp as usize) < n_nodes {
                        user_blocks[inp as usize].push((b, Some(pos)));
                    }
                }
            }
        }
        if let Some(tid) = blk.terminator {
            if let Some(tn) = lo.graph.nodes.get(tid as usize) {
                for inp in lo.value_flow.operands(tid, tn, false) {
                    if (inp as usize) < n_nodes {
                        user_blocks[inp as usize].push((b, None));
                    }
                }
            }
        }
    }

    let caller_saved_reg_free_in_span = |lo: &Lowerer<'_>,
                                         b: usize,
                                         def_pos: usize,
                                         max_upos: usize,
                                         my_lo: usize,
                                         effective_hi: usize,
                                         reg: u8|
     -> bool {
        if lo.biased_card_reg.is_some_and(|(br, _)| br == reg) {
            return false;
        }
        let limit = lo.gp_reg_of.len().max(lo.ls_managed.len());
        for other in 0..limit {
            let gp_owner = lo.gp_reg_of.get(other).copied().flatten() == Some(reg);
            let ls_owner = lo.ls_managed.get(other).copied().unwrap_or(false)
                && lo.ls_split_registers(other as NodeId, true).contains(&reg);
            if !gp_owner && !ls_owner {
                continue;
            }
            let Some(wr) = lo.slot_plan.range.get(other).copied().flatten() else {
                return false;
            };
            if !(wr.hi < my_lo || wr.lo > effective_hi) {
                return false;
            }
            if gp_owner {
                if let Some(blk) = lo.schedule.blocks.get(b) {
                    for &nid in &blk.nodes[..=max_upos] {
                        if lo
                            .cs_republish_after
                            .get(&nid)
                            .is_some_and(|vals| vals.contains(&(other as NodeId)))
                        {
                            return false;
                        }
                    }
                }
            }
        }
        if let Some(&start) = lo.ls_block_start.get(b) {
            for pos in (def_pos + 1)..=max_upos {
                if lo
                    .ls_at
                    .get(start + pos)
                    .is_some_and(|ts| ts.iter().any(|t| t.destination() == Some((reg, true))))
                {
                    return false;
                }
            }
        }
        true
    };

    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for (def_pos, &id) in blk.nodes.iter().enumerate() {
            let idx = id as usize;
            if idx >= lo.home_dropped.len() || lo.home_dropped[idx] {
                continue;
            }
            let existing_reg = lo.gp_reg_of.get(idx).copied().flatten();
            if let Some(reg) = existing_reg {
                if !IR_LS_CALLER_SAVED_GPRS.contains(&reg) {
                    continue;
                }
            }
            let Some(node) = lo.graph.nodes.get(idx) else {
                continue;
            };
            if existing_reg.is_none() && !matches!(node.op, Op::Load(_) | Op::ArrayLoad(_)) {
                continue;
            }
            let self_only_inline_ref_aload = matches!(node.op, Op::ArrayLoad(MemKind::Ref))
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                && !lo.implicit_throw_plans.contains_key(&id)
                && lo.ref_node_never_runs_gc(id)
                && lo
                    .cs_republish_after
                    .iter()
                    .all(|(&after, vals)| after == id || !vals.contains(&id));
            if lo.deopt_named_reachable.get(idx).copied().unwrap_or(true)
                || lo.elide_held.get(idx).copied().unwrap_or(false)
                || lo.elide_excluded.get(idx).copied().unwrap_or(false)
                || lo.ls_managed.get(idx).copied().unwrap_or(false)
                || lo.phi_coalesced_src.get(idx).copied().unwrap_or(false)
                || lo.carry_of.get(idx).copied().flatten().is_some()
                || lo.carry_deferred.get(idx).copied().unwrap_or(false)
                || lo.tail_carry_of.get(idx).copied().flatten().is_some()
                || lo.fused_cmp.get(idx).copied().unwrap_or(false)
                || lo.implicit_throw_plans.contains_key(&id)
                || lo.block_lazy_writers.iter().any(|&(wid, _)| wid == id)
                || (!self_only_inline_ref_aload
                    && lo.cs_republish_after.values().flatten().any(|&v| v == id))
            {
                continue;
            }
            let ref_producer_ok = node.ty == IrType::Ref
                && lo.ref_residency_on
                && !cratonvm_types::narrow_oops_enabled()
                && existing_reg.map_or(true, |r| matches!(r, R8 | R9))
                && !lo.lazy_ref_home.get(idx).copied().unwrap_or(false)
                && !node.is_volatile_access()
                && lo.ref_node_never_runs_gc(id)
                && match node.op {
                    Op::ArrayLoad(MemKind::Ref) => true,
                    Op::Load(MemKind::Ref) => {
                        !lo.graph.no_keepalive_referent_loads.contains(&id)
                            && node.bytecode_pc.is_some_and(|pc| {
                                !lo.graph.referent_load_pcs.contains(&pc)
                                    && lo.getfield_no_keepalive_bit(pc) == 0
                            })
                    }
                    _ => false,
                };
            let producer_ok = lo.home_is_one_store_rax(node)
                || matches!(node.op, Op::StrCharDecode | Op::Unbox { .. })
                || matches!(
                    node.op,
                    Op::Load(k) | Op::ArrayLoad(k) if !matches!(k, MemKind::Ref) || (lo.ref_residency_on && !cratonvm_types::narrow_oops_enabled())
                );
            let is_ref_node = node.ty == IrType::Ref;
            if matches!(node.op, Op::Param(_))
                || !(ref_producer_ok
                    || (matches!(node.ty, IrType::Int | IrType::Long) && producer_ok))
            {
                continue;
            }
            if is_ref_node
                && (!lo.ref_residency_on
                    || cratonvm_types::narrow_oops_enabled()
                    || (existing_reg.is_none() && !lo.ref_node_never_runs_gc(id)))
            {
                continue;
            }
            if user_blocks[idx].is_empty()
                || !user_blocks[idx]
                    .iter()
                    .all(|&(ub, upos)| ub == b && upos.is_some_and(|p| p > def_pos))
            {
                continue;
            }
            let Some(max_upos) = user_blocks[idx].iter().filter_map(|&(_, upos)| upos).max() else {
                continue;
            };
            let intermediate_safe = ((def_pos + 1)..max_upos).all(|mid_pos| {
                let mid_id = blk.nodes[mid_pos];
                !lo.implicit_throw_plans.contains_key(&mid_id)
                    && lo.graph.nodes.get(mid_id as usize).is_some_and(|mn| {
                        ir_op_caller_saved_transparent(mn)
                            && (!ref_producer_ok
                                || (lo.ref_node_never_runs_gc(mid_id)
                                    && existing_reg.map_or(true, |r| lo.assigned_gpr(mid_id) != Some(r))
                                    && !lo
                                        .lazy_ref_sites
                                        .get(&mid_id)
                                        .is_some_and(|vs| vs.contains(&id))))
                    })
            });
            if !intermediate_safe {
                continue;
            }
            let last_id = blk.nodes[max_upos];
            if lo.implicit_throw_plans.contains_key(&last_id)
                || (is_ref_node && !lo.ref_node_never_runs_gc(last_id))
            {
                continue;
            }
            let Some(un) = lo.graph.nodes.get(last_id as usize) else {
                continue;
            };
            let consumer_needs_r8_r9 = matches!(
                un.op,
                Op::Store(_)
                    | Op::Load(_)
                    | Op::ArrayLoad(MemKind::Ref)
                    | Op::ArrayStore(MemKind::Ref)
            );
            let reg = match existing_reg {
                Some(reg) => reg,
                None => {
                    if lo.slot_plan.node_color.get(idx).copied().flatten().is_none() {
                        continue;
                    }
                    let Some(my_range) = lo.slot_plan.range.get(idx).copied().flatten() else {
                        continue;
                    };
                    let effective_hi = lo
                        .slot_plan
                        .pos_of
                        .get(last_id as usize)
                        .copied()
                        .flatten()
                        .map_or(my_range.hi, |p| my_range.hi.max(p));
                    let base_gpr = matches!(node.op, Op::Load(_))
                        .then(|| node.inputs.get(2).and_then(|&base| lo.assigned_gpr(base)))
                        .flatten();
                    let candidates: &[u8] = &[R8, R9];
                    let Some(chosen) = candidates.iter().copied().find(|&cand| {
                        base_gpr != Some(cand)
                            && caller_saved_reg_free_in_span(
                                lo,
                                b,
                                def_pos,
                                max_upos,
                                my_range.lo,
                                effective_hi,
                                cand,
                            )
                    }) else {
                        continue;
                    };
                    chosen
                }
            };
            let aastore_ref_safe = !is_ref_node
                && un.op == Op::ArrayStore(MemKind::Ref)
                && (lo.aastore_type_check == 0
                    || aastore_covariance_known_safe(lo.graph, un.inputs[2], un.inputs[4]));
            let last_consumer_safe = if ref_producer_ok {
                matches!(reg, R8 | R9)
                    && !lo
                        .lazy_ref_sites
                        .get(&last_id)
                        .is_some_and(|vs| vs.contains(&id))
                    && lo.ref_node_never_runs_gc(last_id)
                    && !matches!(
                        un.op,
                        Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref) | Op::CheckCast { .. }
                    )
                    && (matches!(
                        un.op,
                        Op::Guard { .. } | Op::Load(_) | Op::Cmp(_) | Op::ArrayLoad(MemKind::Ref)
                    ) || matches!(
                        un.op,
                        Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()
                    ) || ir_op_caller_saved_transparent(un))
            } else {
                (!consumer_needs_r8_r9 || matches!(reg, R8 | R9))
                    && ((op_cannot_deopt(&un.op)
                        && matches!(
                            un.op,
                            Op::Add
                                | Op::Sub
                                | Op::And
                                | Op::Or
                                | Op::Xor
                                | Op::Cmp(_)
                                | Op::Shl
                                | Op::Shr
                                | Op::UShr
                                | Op::I2L
                                | Op::Unbox { .. }
                        ))
                        || ir_op_caller_saved_transparent(un)
                        || matches!(
                            un.op,
                            Op::Load(_) | Op::Store(_) | Op::ArrayLoad(MemKind::Ref) | Op::Unbox { .. }
                        )
                        || aastore_ref_safe
                        || matches!(
                            un.op,
                            Op::StoreStatic {
                                class_id,
                                field_index,
                                type_tag,
                                ..
                            } if lo.inline_putstatic_reads_directly(class_id, field_index, type_tag)
                        ))
            };
            if last_consumer_safe {
                if existing_reg.is_none() {
                    if let Some(slot) = lo.gp_reg_of.get_mut(idx) {
                        *slot = Some(reg);
                    }
                    lo.ls_caller_saved_values += 1;
                    lo.ls_caller_saved_on = true;
                }
                if self_only_inline_ref_aload {
                    if let Some(vals) = lo.cs_republish_after.get_mut(&id) {
                        vals.retain(|&v| v != id);
                    }
                }
                lo.home_dropped[idx] = true;
            }
        }
    }
}

fn is_exclusive_ref_gpr(lo: &Lowerer<'_>, id: usize) -> Option<u8> {
    let reg = lo.gp_reg_of.get(id).copied().flatten()?;
    if !IR_LOWER_LS_GPRS.contains(&reg) {
        return None;
    }
    let n = lo.graph.nodes.get(id)?;
    if n.ty != IrType::Ref || lo.home_dropped.get(id).copied().unwrap_or(false) {
        return None;
    }
    let count = lo.gp_reg_of.iter().filter(|g| **g == Some(reg)).count();
    if count != 1 {
        return None;
    }
    if lo
        .ls_at
        .iter()
        .flatten()
        .any(|t| t.destination() == Some((reg, true)))
        || lo
            .ls_edge_copies
            .iter()
            .flat_map(|e| e.copies.iter())
            .any(|&(_, r, gp)| gp && r == reg)
    {
        return None;
    }
    Some(reg)
}

fn def_block_tail_is_gc_call_free(lo: &Lowerer<'_>, id: usize, def_b: usize) -> bool {
    let Some(blk) = lo.schedule.blocks.get(def_b) else {
        return false;
    };
    let Some(node) = lo.graph.nodes.get(id) else {
        return false;
    };
    if node.op == Op::Phi {
        return block_is_gc_call_free(lo, def_b);
    }
    let Some(def_pos) = blk.nodes.iter().position(|&nid| nid as usize == id) else {
        return false;
    };
    for &nid in &blk.nodes[(def_pos + 1)..] {
        let Some(nn) = lo.graph.nodes.get(nid as usize) else {
            return false;
        };
        if !node_is_gc_call_free(lo, nid, nn) {
            return false;
        }
    }
    if let Some(tid) = blk.terminator {
        let Some(tn) = lo.graph.nodes.get(tid as usize) else {
            return false;
        };
        if !op_cannot_deopt(&tn.op) {
            return false;
        }
    }
    true
}

fn ref_survives_all_gc_edges(
    lo: &Lowerer<'_>,
    id: usize,
    def_b: usize,
    r: LiveRange,
) -> bool {
    if is_exclusive_ref_gpr(lo, id).is_none() || !def_block_tail_is_gc_call_free(lo, id, def_b) {
        return false;
    }
    let nb = lo.schedule.blocks.len();
    for gb in 0..nb {
        if gb == def_b
            || !lo.schedule.dom.is_reachable(gb)
            || !block_dominates(lo, def_b, gb)
            || block_is_gc_call_free(lo, gb)
        {
            continue;
        }
        let gblk = &lo.schedule.blocks[gb];
        if gblk.successors.is_empty() {
            continue;
        }
        if gblk.successors.len() != 1 {
            return false;
        }
        let succ = gblk.successors[0];
        if succ == def_b
            || succ >= nb
            || !block_dominates(lo, def_b, succ)
            || lo.call_throw_entry_blocks.contains(&succ)
        {
            return false;
        }
        let merge_ctrl = lo.schedule.blocks[succ].ctrl;
        let Some(mn) = lo.graph.nodes.get(merge_ctrl as usize) else {
            return false;
        };
        if !matches!(mn.op, Op::Merge | Op::Region)
            || !slot_range_covers_block(lo, r, gb)
            || !slot_range_covers_block(lo, r, succ)
        {
            return false;
        }
    }
    true
}

/// Preserve exclusive callee-saved `Ref` GPR residency across non-straight-line
/// block entries if every predecessor is dominated by `def_b`, the value's slot
/// range covers `block_idx`, and every GC-capable block dominated by `def_b`
/// reloads its GPR on a single-successor Merge/Region edge.
pub(in crate::ir_lower) fn preserve_ref_residency_at_block_entry(
    lo: &mut Lowerer<'_>,
    block_idx: usize,
    prev_live: &[bool],
) {
    let nb = lo.schedule.blocks.len();
    if !lo.ref_residency_on
        || block_idx >= nb
        || lo.schedule.blocks[block_idx].predecessors.is_empty()
        || lo.call_throw_entry_blocks.contains(&block_idx)
    {
        return;
    }
    for id in 0..lo.gp_reg_live.len().min(prev_live.len()) {
        if !prev_live[id] {
            continue;
        }
        let Some(r) = unshared_slot_range(lo, id) else {
            continue;
        };
        let Some(def_b) = node_def_block(lo, id as NodeId) else {
            continue;
        };
        if def_b == block_idx
            || !block_dominates(lo, def_b, block_idx)
            || !lo.schedule.blocks[block_idx]
                .predecessors
                .iter()
                .all(|&p| p < nb && block_dominates(lo, def_b, p))
            || !slot_range_covers_block(lo, r, block_idx)
        {
            continue;
        }
        if ref_survives_all_gc_edges(lo, id, def_b, r) {
            lo.gp_reg_live[id] = true;
        }
    }
}

/// At the end of a cold single-successor GC/call predecessor arm entering a
/// `Merge`/`Region`, reload any dominating exclusive callee-saved `Ref` GPR
/// whose live state was invalidated inside `pred_block`.
pub(in crate::ir_lower) fn reload_invariant_ref_gprs_on_cold_edge(
    lo: &mut Lowerer<'_>,
    pred_block: usize,
    succ_block: usize,
) {
    let nb = lo.schedule.blocks.len();
    if !lo.ref_residency_on
        || pred_block >= nb
        || succ_block >= nb
        || block_is_gc_call_free(lo, pred_block)
        || lo.call_throw_entry_blocks.contains(&succ_block)
    {
        return;
    }
    let pblk = &lo.schedule.blocks[pred_block];
    if pblk.successors.len() != 1 || pblk.successors[0] != succ_block {
        return;
    }
    let succ_ctrl = lo.schedule.blocks[succ_block].ctrl;
    if !lo
        .graph
        .nodes
        .get(succ_ctrl as usize)
        .is_some_and(|n| matches!(n.op, Op::Merge | Op::Region))
    {
        return;
    }
    let mut to_reload: Vec<(NodeId, u8)> = Vec::new();
    for id in 0..lo.gp_reg_of.len() {
        if lo.gp_reg_live.get(id).copied().unwrap_or(false) {
            continue;
        }
        let Some(reg) = is_exclusive_ref_gpr(lo, id) else {
            continue;
        };
        let Some(r) = unshared_slot_range(lo, id) else {
            continue;
        };
        let Some(def_b) = node_def_block(lo, id as NodeId) else {
            continue;
        };
        if def_b != pred_block
            && def_b != succ_block
            && block_dominates(lo, def_b, pred_block)
            && block_dominates(lo, def_b, succ_block)
            && slot_range_covers_block(lo, r, pred_block)
            && slot_range_covers_block(lo, r, succ_block)
            && ref_survives_all_gc_edges(lo, id, def_b, r)
        {
            to_reload.push((id as NodeId, reg));
        }
    }
    for (nid, reg) in to_reload {
        lo.ls_emit_home_load(nid, reg, true);
        lo.mark_gp_reg_live(nid);
    }
}

/// Plan cold-only stack spills for single-latch loop-carried `(phi, back_val)`
/// pairs in callee-saved `IR_LOWER_LS_GPRS` (e.g. `p`/`s` in 4x unrolled
/// `getfield`), removing per-iteration `[rbp-...]` fast-path stores on the
/// back-edge definition and phi copy while keeping exact cold deopt/GC state.
pub(in crate::ir_lower) fn plan_cold_spill_loop_phis(lo: &mut Lowerer<'_>) {
    if !lo.elide_unnamed_homes_on
        || !lo.reg_alloc_on
        || !lo.publish_at_def_on
        || !lo.phi_copy_regs_on
        || lo.mir_mode != MirMode::Off
        || lo.forced_chain_deopts
        || lo.deopt_named_reachable.is_empty()
    {
        return;
    }
    let nb = lo.schedule.blocks.len();
    let n = lo.graph.nodes.len();
    let mut node_loc: Vec<Option<(usize, usize)>> = vec![None; n];
    let mut term_blk: Vec<Option<usize>> = vec![None; n];
    for (b, blk) in lo.schedule.blocks.iter().enumerate() {
        for (pos, &nid) in blk.nodes.iter().enumerate() {
            if let Some(cell) = node_loc.get_mut(nid as usize) {
                *cell = Some((b, pos));
            }
        }
        if let Some(tid) = blk.terminator {
            if let Some(cell) = term_blk.get_mut(tid as usize) {
                *cell = Some(b);
            }
        }
    }
    let mut users: Vec<Vec<NodeId>> = vec![Vec::new(); n];
    for (uid, un) in lo.graph.nodes.iter().enumerate() {
        if un.op == Op::Dead {
            continue;
        }
        for &inp in &un.inputs {
            if let Some(list) = users.get_mut(inp as usize) {
                if !list.contains(&(uid as NodeId)) {
                    list.push(uid as NodeId);
                }
            }
        }
    }
    let (sp_users, _) = lo.collect_safepoint_trapping_users();
    let ref_cold_ok = lo.ref_residency_on
        && lo.proven_fields_on
        && lo.reloc_emit_on
        && Lowerer::ir_gc_point_maps_enabled()
        && lo.sp_id_slot_off > 0
        && ir_poll_slow_path_dead_home_clear_enabled()
        && crate::x64::zgc_colored_field_flip_bad_mask_cell().is_none()
        && crate::x64::zgc_colored_inline_load_barrier_base().is_none();

    for header_b in 1..nb {
        if !lo.schedule.dom.is_reachable(header_b) {
            continue;
        }
        let hdr = &lo.schedule.blocks[header_b];
        let mut back_edges = Vec::new();
        let mut entry_edges = Vec::new();
        for &p in &hdr.predecessors {
            if p >= header_b && p < nb && lo.schedule.dom.dominates(header_b, p) {
                back_edges.push(p);
            } else if p < header_b {
                entry_edges.push(p);
            }
        }
        if back_edges.len() != 1 || entry_edges.len() != 1 {
            continue;
        }
        let latch_b = back_edges[0];
        if lo.schedule.blocks[latch_b].terminator.is_some() {
            continue;
        }
        let mut in_loop = vec![false; nb];
        in_loop[header_b] = true;
        in_loop[latch_b] = true;
        let mut work = vec![latch_b];
        while let Some(b) = work.pop() {
            if b == header_b {
                continue;
            }
            for &p in &lo.schedule.blocks[b].predecessors {
                if p < nb && lo.schedule.dom.dominates(header_b, p) && !in_loop[p] {
                    in_loop[p] = true;
                    work.push(p);
                }
            }
        }
        let loop_order: Vec<usize> = (0..nb).filter(|&b| in_loop[b]).collect();
        // Require a single linear chain inside the loop body and only pure/Guard/Load nodes.
        let linear_safe_loop = loop_order.iter().all(|&b| {
            let blk = &lo.schedule.blocks[b];
            let loop_succs = blk
                .successors
                .iter()
                .filter(|&&s| s < nb && in_loop[s])
                .count();
            if lo.call_throw_entry_blocks.contains(&b) || loop_succs > 1 {
                return false;
            }
            let nodes_ok = blk.nodes.iter().all(|&nid| {
                let Some(nd) = lo.graph.nodes.get(nid as usize) else {
                    return false;
                };
                if op_cannot_deopt(&nd.op) {
                    return true;
                }
                match nd.op {
                    Op::Guard { .. } => !lo.implicit_throw_plans.contains_key(&nid),
                    Op::Load(_) => {
                        !nd.is_volatile_access()
                            && !lo.implicit_throw_plans.contains_key(&nid)
                            && !nd
                                .bytecode_pc
                                .is_some_and(|pc| lo.graph.referent_load_pcs.contains(&pc))
                            && lo.graph.catch_arm_sites.is_empty()
                            && nd.bytecode_pc.is_some_and(|tbci| {
                                !lo.bci_is_protected(tbci)
                                    && !lo.bci_is_protected(lo.resume_bci(tbci))
                            })
                    }
                    _ => false,
                }
            });
            let term_ok = blk.terminator.is_none_or(|tid| {
                lo.graph
                    .nodes
                    .get(tid as usize)
                    .is_some_and(|tn| op_cannot_deopt(&tn.op))
            });
            nodes_ok && term_ok
        });
        if !linear_safe_loop {
            continue;
        }
        let merge_ctrl = lo.schedule.blocks[header_b].ctrl;
        if !matches!(
            lo.graph.nodes[merge_ctrl as usize].op,
            Op::Merge | Op::Region
        ) {
            continue;
        }
        let Some(phis) = lo.phis_by_merge.get(&merge_ctrl) else {
            continue;
        };
        let from_pred: Vec<usize> = lo.graph.nodes[merge_ctrl as usize]
            .inputs
            .iter()
            .enumerate()
            .filter(|&(_, &ctrl_in)| lo.block_of_ctrl(ctrl_in) == Some(latch_b))
            .map(|(k, _)| k)
            .collect();
        if from_pred.len() != 1 {
            continue;
        }
        let back_in_idx = from_pred[0] + 1;
        let copies: Vec<(NodeId, NodeId, i32, i32)> = phis
            .iter()
            .filter_map(|&phi| {
                let back_val = lo
                    .graph
                    .nodes
                    .get(phi as usize)
                    .and_then(|n| n.inputs.get(back_in_idx))
                    .copied()
                    .filter(|&v| v != NO_NODE)?;
                let phi_slot = lo.planned_slot_off(phi).ok()?;
                let back_slot = lo.planned_slot_off(back_val).ok()?;
                Some((phi, back_val, phi_slot, back_slot))
            })
            .collect();
        let src_regs: Vec<(NodeId, u8)> = copies
            .iter()
            .filter_map(|&(_, back_val, _, _)| lo.assigned_gpr(back_val).map(|r| (back_val, r)))
            .collect();
        let ref_hdr_ok = ref_cold_ok
            && lo.is_call_free_gc_free_loop_header(header_b)
            && lo.poll_dead_ref_clear_site(latch_b).is_none();

        let mut exit_edges: Vec<(usize, usize)> = Vec::new();
        let mut exit_blocks: Vec<usize> = Vec::new();
        for &b in &loop_order {
            for &succ in &lo.schedule.blocks[b].successors {
                if succ < nb && !in_loop[succ] {
                    exit_edges.push((b, succ));
                    if !exit_blocks.contains(&succ) {
                        exit_blocks.push(succ);
                    }
                }
            }
        }
        let header_only_exits = exit_edges.iter().all(|&(b, _)| b == header_b)
            && exit_blocks.iter().all(|&succ| {
                let preds = &lo.schedule.blocks[succ].predecessors;
                preds.len() == 1 && preds[0] == header_b
            });

        let mut this_header_bcis: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        let header_bci = lo
            .graph
            .nodes
            .get(lo.schedule.blocks[header_b].ctrl as usize)
            .and_then(|n| n.bytecode_pc);
        if let Some(pc) = header_bci {
            this_header_bcis.insert(pc);
            this_header_bcis.insert(lo.resume_bci(pc));
        }
        let latch_end_bci = lo.schedule.blocks[latch_b]
            .nodes
            .iter()
            .rev()
            .find_map(|&nid| lo.graph.nodes.get(nid as usize).and_then(|n| n.bytecode_pc))
            .or(header_bci);

        for &(phi, back_val, phi_slot, back_slot) in &copies {
            if phi == back_val || phi_slot <= 0 || back_slot <= 0 {
                continue;
            }
            let (Some(pn), Some(bn)) = (
                lo.graph.nodes.get(phi as usize),
                lo.graph.nodes.get(back_val as usize),
            ) else {
                continue;
            };
            let ty_ok = match pn.ty {
                IrType::Int | IrType::Long => true,
                IrType::Ref => ref_hdr_ok,
                _ => false,
            };
            if !ty_ok || pn.ty != bn.ty {
                continue;
            }
            let Some(reg) = lo.assigned_gpr(phi) else {
                continue;
            };
            if !IR_LOWER_LS_GPRS.contains(&reg) || lo.assigned_gpr(back_val) != Some(reg) {
                continue;
            }
            let cant_drop = |id: NodeId| {
                let i = id as usize;
                lo.home_dropped.get(i).copied().unwrap_or(false)
                    || lo.lazy_ref_home.get(i).copied().unwrap_or(false)
                    || lo.site_named.get(i).copied().unwrap_or(false)
                    || lo.ls_managed.get(i).copied().unwrap_or(false)
                    || lo.test_and_remat.get(i).copied().unwrap_or(false)
                    || lo.elide_excluded.get(i).copied().unwrap_or(true)
                    || lo.carry_names(id)
                    || lo.cold_spill_nodes.contains(&id)
            };
            if cant_drop(phi) || cant_drop(back_val) {
                continue;
            }
            if src_regs
                .iter()
                .any(|&(s, r)| r == reg && s != back_val && s != phi)
            {
                continue;
            }
            let back_op_ok = lo.home_is_one_store_rax(bn)
                || matches!(bn.op, Op::Load(_) | Op::Add | Op::Sub);
            if !back_op_ok {
                continue;
            }
            let Some((back_blk, back_pos)) = node_loc.get(back_val as usize).copied().flatten()
            else {
                continue;
            };
            if !in_loop[back_blk] {
                continue;
            }
            let no_reg_write_after_back = loop_order.iter().all(|&b| {
                if b < back_blk {
                    return true;
                }
                let start = if b == back_blk { back_pos + 1 } else { 0 };
                lo.schedule.blocks[b].nodes[start..]
                    .iter()
                    .all(|&nid| lo.assigned_gpr(nid) != Some(reg))
            });
            if !no_reg_write_after_back {
                continue;
            }
            let first_write = loop_order.iter().find_map(|&b| {
                lo.schedule.blocks[b]
                    .nodes
                    .iter()
                    .enumerate()
                    .find(|&(_, &nid)| nid != phi && lo.assigned_gpr(nid) == Some(reg))
                    .map(|(pos, &nid)| (b, pos, nid))
            });
            let header_only_exits_ok =
                header_only_exits && first_write.is_none_or(|(wb, _, _)| wb > header_b);
            // Check uses of `phi` and `back_val` outside the loop.
            let mut phi_used_outside = false;
            let outside_phi_ok = users[phi as usize].iter().all(|&uid| {
                let Some(un) = lo.graph.nodes.get(uid as usize) else {
                    return false;
                };
                if let Some((ub, _)) = node_loc.get(uid as usize).copied().flatten() {
                    if in_loop[ub] {
                        return true;
                    }
                    phi_used_outside = true;
                    return block_dominates(lo, header_b, ub);
                }
                if let Some(ub) = term_blk.get(uid as usize).copied().flatten() {
                    if in_loop[ub] {
                        return true;
                    }
                    phi_used_outside = true;
                    return un.op == Op::Return && block_dominates(lo, header_b, ub);
                }
                false
            });
            if !outside_phi_ok {
                continue;
            }
            let outside_back_ok = users[back_val as usize].iter().all(|&uid| {
                if uid == phi {
                    return true;
                }
                if let Some((ub, upos)) = node_loc.get(uid as usize).copied().flatten() {
                    ub == back_blk && upos > back_pos
                } else {
                    false
                }
            });
            if !outside_back_ok {
                continue;
            }
            // Collect cold pad remat / lazy spill sites for `phi` and `back_val`.
            let mut trap_sites: Vec<(NodeId, NodeId, bool)> = Vec::new();
            let mut sp_ok = true;
            for (si, sp) in lo.graph.safepoints.iter().enumerate() {
                let mut names = |target: NodeId| {
                    sp.locals
                        .iter()
                        .chain(sp.stack.iter())
                        .chain(sp.monitors.iter())
                        .copied()
                        .chain(sp.sb_virtual_nodes())
                        .any(|v| v == target)
                };
                if names(phi) {
                    if latch_end_bci.is_some_and(|lb| {
                        (sp.bci == lb || sp.bci == lo.resume_bci(lb))
                            && !this_header_bcis.contains(&sp.bci)
                    }) {
                        sp_ok = false;
                        break;
                    }
                    if !this_header_bcis.contains(&sp.bci) && sp_users[si].is_empty() {
                        sp_ok = false;
                        break;
                    }
                    for &(tb, d) in &sp_users[si] {
                        if !in_loop[tb] {
                            phi_used_outside = true;
                            if !block_dominates(lo, header_b, tb) {
                                sp_ok = false;
                                break;
                            }
                            continue;
                        }
                        let Some((_, dpos)) = node_loc.get(d as usize).copied().flatten() else {
                            sp_ok = false;
                            break;
                        };
                        let before_overwrite = first_write.is_none_or(|(wb, wpos, w_nid)| {
                            tb < wb
                                || (tb == wb
                                    && (dpos < wpos
                                        || (dpos == wpos && d == w_nid && matches!(lo.graph.nodes[d as usize].op, Op::Guard { .. }))))
                        });
                        if !before_overwrite {
                            sp_ok = false;
                            break;
                        }
                        let is_load = matches!(lo.graph.nodes[d as usize].op, Op::Load(_));
                        trap_sites.push((d, phi, is_load));
                    }
                }
                if !sp_ok {
                    break;
                }
                if names(back_val) {
                    if !this_header_bcis.contains(&sp.bci) && sp_users[si].is_empty() {
                        sp_ok = false;
                        break;
                    }
                    for &(tb, d) in &sp_users[si] {
                        let Some((_, dpos)) = node_loc.get(d as usize).copied().flatten() else {
                            sp_ok = false;
                            break;
                        };
                        if tb != back_blk || dpos <= back_pos {
                            sp_ok = false;
                            break;
                        }
                        let is_load = matches!(lo.graph.nodes[d as usize].op, Op::Load(_));
                        trap_sites.push((d, back_val, is_load));
                    }
                }
                if !sp_ok {
                    break;
                }
            }
            if !sp_ok || (phi_used_outside && (!header_only_exits_ok || exit_blocks.is_empty())) {
                continue;
            }

            let wide = pn.ty != IrType::Int;
            if phi_used_outside {
                for &exit_b in &exit_blocks {
                    let flushes = lo.cold_spill_exit_flushes.entry(exit_b).or_default();
                    if !flushes.contains(&(reg, phi_slot)) {
                        flushes.push((reg, phi_slot));
                    }
                }
            }
            lo.cold_spill_nodes.insert(back_val);
            lo.cold_spill_backedge_phis.insert((phi, latch_b));
            lo.cold_spill_poll_nodes
                .entry(latch_b)
                .or_default()
                .push((back_val, reg, back_slot));
            for (d, nid, is_load) in trap_sites {
                let remats = lo.extra_dead_add_remats.entry(d).or_default();
                if !remats.iter().any(|&(n, imm, _)| n == nid && imm == 0) {
                    remats.push((nid, 0, wide));
                }
                if is_load {
                    let list = lo.lazy_ref_sites.entry(d).or_default();
                    if !list.contains(&nid) {
                        list.push(nid);
                    }
                }
            }
        }
    }
}
