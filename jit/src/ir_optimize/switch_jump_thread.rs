// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Jump-threading for `Op::Merge -> Op::Switch(Phi(Consts))`.
//!
//! Source `switch (String)` (and similar multi-arm dispatch patterns) lowers to
//! condition branches that write integer selector constants into a shared local
//! variable, join at an `Op::Merge`, and feed an `Op::Switch` on that `Op::Phi`.
//! Threading constant edges past the `Merge` directly to the switch arm they
//! select removes the extra join and jump-table dispatch:
//! - When every incoming edge has a constant selector (full threading), the
//!   `Merge`, selector `Phi`, `Switch`, and any unreachable arms are retired.
//! - When some incoming edges are non-constant (partial threading), constant
//!   edges splice into per-arm landing `Merge`s while residual edges continue
//!   through the `Merge -> Switch`.

use super::apply_loop_block_coarsening_in_place::divisions_licensed_by;
use super::orphan_frames::collecting_orphaned_frames;
use super::plant_null_base_load_predicates::is_forward_control;
use super::redundant_loads_pass::{control_not_dominated_by, retreating_edge_targets};
use super::unroll_pure_body_enabled::{build_users, UNROLL_STRANDED_BCIS};
use super::{FxHashMap, FxHashSet};
use crate::ir::{Graph, IrType, NodeId, Op, SafepointSlotKind, NO_NODE};

const MAX_SWITCH_PROJS: usize = 4096;
const DATA_DEPTH: u32 = 8;
const REJOIN_CANDIDATES: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loc {
    Side(usize),
    Rejoin(NodeId),
}

struct SafepointUpdate {
    snapshot: usize,
    kind: SafepointSlotKind,
    slot: usize,
    loc: Loc,
    phi: NodeId,
}

struct SwitchThreadPlan {
    merge: NodeId,
    sw_id: NodeId,
    selector: NodeId,
    projs: Vec<NodeId>,
    preds: Vec<NodeId>,
    arm_busy: Vec<bool>,
    /// Per-switch-slot list of incoming `merge` edge indices that jump to it.
    edges_per_slot: Vec<Vec<usize>>,
    /// Incoming `merge` edge indices whose selector value is non-constant.
    residual_edges: Vec<usize>,
    /// `Memory` phis followed by value phis (including `selector` when live outside `sw_id`).
    split_phis: Vec<NodeId>,
    mem_phi_count: usize,
    /// `(user, input_slot, loc, merge_phi)` for every live IR use of a split phi.
    phi_slots: Vec<(NodeId, usize, Loc, NodeId)>,
    /// `(rejoin_merge, slot_index_per_kept_input)` for post-switch join merges.
    rejoin_sides: Vec<(NodeId, Vec<usize>)>,
    /// Surviving safepoint slots inside threaded regions whose value phi moves.
    sp_updates: Vec<SafepointUpdate>,
    /// Full-thread dead-arm pruning: `(join_merge, kept_input_indices)`.
    dead_joins: Vec<(NodeId, Vec<usize>)>,
    /// Full-thread dead-arm nodes to clear from dead safepoints and kill.
    dead_kill: FxHashSet<NodeId>,
    /// Flat bcis whose unconsultable snapshots lost a killed value.
    stranded: Vec<usize>,
    /// Replacement `graph.exit` if full-thread dead-arm pruning kills the old one.
    new_exit: Option<NodeId>,
}

fn live_users(graph: &Graph, users: &[Vec<NodeId>], id: NodeId) -> Vec<NodeId> {
    users
        .get(id as usize)
        .map(|u| {
            u.iter()
                .copied()
                .filter(|&x| graph.node_opt(x).is_some_and(|n| n.op != Op::Dead))
                .collect()
        })
        .unwrap_or_default()
}

fn is_live(graph: &Graph, id: NodeId) -> bool {
    graph.node_opt(id).is_some_and(|n| n.op != Op::Dead)
}

fn switch_slot_for_const(low: i32, high: i32, n_projs: usize, val: i64) -> usize {
    let k = val as i32;
    if k >= low && k <= high {
        (k as i64 - low as i64) as usize
    } else {
        n_projs - 1
    }
}

/// Where a floating pure node is consumed, if every use resolves to one `Loc`.
fn data_loc(
    graph: &Graph,
    users: &[Vec<NodeId>],
    x: NodeId,
    depth: u32,
    loc_of: &dyn Fn(NodeId) -> Option<Loc>,
) -> Option<Loc> {
    if depth == 0 {
        return None;
    }
    let named_in_sp = graph.safepoints.iter().any(|sp| {
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .any(|&v| v == x)
    });
    if named_in_sp {
        return None;
    }
    let mut xu = live_users(graph, users, x);
    xu.sort_unstable();
    xu.dedup();
    if xu.is_empty() {
        return None;
    }
    let mut out: Option<Loc> = None;
    for u in xu {
        let un = graph.node_opt(u)?;
        let mut here: Vec<Loc> = Vec::new();
        if un.op == Op::Phi {
            let jn = graph.node_opt(un.input_opt(0)?)?;
            for (k, &v) in un.inputs.iter().enumerate() {
                if k > 0 && v == x {
                    here.push(loc_of(*jn.inputs.get(k - 1)?)?);
                }
            }
        } else if let Some(a) = un
            .input_opt(0)
            .filter(|&a| a != x && graph.node_opt(a).is_some_and(|n| n.ty == IrType::Control))
        {
            here.push(loc_of(a)?);
        } else if !un.op.is_control() && un.ty != IrType::Memory {
            here.push(data_loc(graph, users, u, depth - 1, loc_of)?);
        } else {
            return None;
        }
        for l in here {
            match out {
                None => out = Some(l),
                Some(prev) if prev == l => {}
                Some(_) => return None,
            }
        }
    }
    out
}

fn collect_dead_switch_arms(
    graph: &Graph,
    users: &[Vec<NodeId>],
    sw_id: NodeId,
    merge: NodeId,
    live_projs: &[NodeId],
    dead_projs: &[NodeId],
) -> Option<(
    FxHashSet<NodeId>,
    FxHashSet<NodeId>,
    Vec<(NodeId, Vec<usize>)>,
    FxHashSet<NodeId>,
    Option<NodeId>,
)> {
    let users_of = |id: NodeId| users.get(id as usize).map(Vec::as_slice).unwrap_or(&[]);
    let dead_proj_set: FxHashSet<NodeId> = dead_projs.iter().copied().collect();

    if !is_live(graph, graph.entry) {
        return None;
    }
    let mut reach: FxHashSet<NodeId> = FxHashSet::default();
    reach.insert(graph.entry);
    let mut work: Vec<NodeId> = vec![graph.entry];
    while let Some(c) = work.pop() {
        for &u in users_of(c) {
            if !dead_proj_set.contains(&u)
                && graph.node_opt(u).is_some_and(is_forward_control)
                && reach.insert(u)
            {
                work.push(u);
            }
        }
    }
    if !reach.contains(&sw_id) {
        return None;
    }

    let mut dead_ctrl: FxHashSet<NodeId> = dead_proj_set;
    let mut joins: FxHashSet<NodeId> = FxHashSet::default();
    let mut work: Vec<NodeId> = dead_projs.to_vec();
    while let Some(c) = work.pop() {
        for &u in users_of(c) {
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if !is_forward_control(un) {
                continue;
            }
            if reach.contains(&u) {
                if un.op != Op::Merge {
                    return None;
                }
                joins.insert(u);
            } else if dead_ctrl.insert(u) {
                work.push(u);
            }
        }
    }
    if dead_ctrl
        .iter()
        .any(|&c| graph.node_opt(c).is_some_and(|n| n.op == Op::Region))
    {
        return None;
    }

    let mut join_list: Vec<NodeId> = joins.iter().copied().collect();
    join_list.sort_unstable();
    let mut dead_joins: Vec<(NodeId, Vec<usize>)> = Vec::with_capacity(join_list.len());
    for &m in &join_list {
        let mn = graph.node_opt(m)?;
        let kept: Vec<usize> = mn
            .inputs
            .iter()
            .enumerate()
            .filter(|&(_, &c)| !dead_ctrl.contains(&c))
            .map(|(j, _)| j)
            .collect();
        if kept.is_empty() {
            return None;
        }
        for &p in users_of(m) {
            let Some(pn) = graph.node_opt(p) else {
                continue;
            };
            if pn.op != Op::Phi || pn.input_opt(0) != Some(m) {
                continue;
            }
            if pn.inputs.len() != mn.inputs.len() + 1 {
                return None;
            }
            if kept.len() == 1 {
                let only = kept.first().and_then(|&j| pn.inputs.get(j + 1).copied());
                if only.is_none() || only == Some(p) || only == Some(NO_NODE) {
                    return None;
                }
            }
        }
        dead_joins.push((m, kept));
    }

    let is_control_node = |id: NodeId| graph.node_opt(id).is_some_and(|n| n.ty == IrType::Control);
    let mut kill: FxHashSet<NodeId> = dead_ctrl.clone();
    let mut work: Vec<NodeId> = dead_ctrl.iter().copied().collect();
    while let Some(x) = work.pop() {
        for &u in users_of(x) {
            if kill.contains(&u) || joins.contains(&u) || !is_live(graph, u) {
                continue;
            }
            let un = graph.node_opt(u)?;
            if is_forward_control(un) {
                return None;
            }
            let anchor = un.input_opt(0).filter(|&a| is_control_node(a));
            if un.op == Op::Phi {
                let m = un.input_opt(0)?;
                if dead_ctrl.contains(&m) {
                    kill.insert(u);
                    work.push(u);
                    continue;
                }
                let (_, kept) = dead_joins.iter().find(|(j, _)| *j == m)?;
                let reads_through_live_edge = un
                    .inputs
                    .iter()
                    .enumerate()
                    .skip(1)
                    .any(|(k, &val)| val == x && kept.contains(&(k - 1)));
                if reads_through_live_edge {
                    return None;
                }
                continue;
            }
            match anchor {
                Some(a) if dead_ctrl.contains(&a) => {
                    kill.insert(u);
                    work.push(u);
                    if matches!(un.op, Op::Guard { .. }) {
                        for d in divisions_licensed_by(graph, users, u) {
                            if is_live(graph, d) && kill.insert(d) {
                                work.push(d);
                            }
                        }
                    }
                }
                Some(_) => return None,
                None => {
                    kill.insert(u);
                    work.push(u);
                }
            }
        }
    }
    if kill.contains(&sw_id)
        || kill.contains(&merge)
        || live_projs.iter().any(|p| kill.contains(p))
    {
        return None;
    }

    let new_exit = if kill.contains(&graph.exit) {
        let survivor = graph
            .nodes
            .iter()
            .enumerate()
            .rev()
            .map(|(id, n)| (id as NodeId, n))
            .find(|&(id, n)| n.op == Op::Return && !kill.contains(&id))
            .map(|(id, _)| id)?;
        Some(survivor)
    } else {
        None
    };

    Some((reach, dead_ctrl, dead_joins, kill, new_exit))
}

fn anchor_ctrl(graph: &Graph, node: &crate::ir::Node) -> Option<NodeId> {
    node.input_opt(0)
        .filter(|&c| graph.node_opt(c).is_some_and(|n| n.ty == IrType::Control))
}

fn plan_switch_thread(
    graph: &Graph,
    users: &[Vec<NodeId>],
    retreating: &FxHashSet<NodeId>,
    sw_id: NodeId,
) -> Option<SwitchThreadPlan> {
    let sw = graph.node_opt(sw_id)?;
    let Op::Switch { low, high } = sw.op else {
        return None;
    };
    let merge = sw.input_opt(0)?;
    let selector = sw.input_opt(1)?;
    if retreating.contains(&merge) {
        return None;
    }
    let mn = graph.node_opt(merge)?;
    if mn.op != Op::Merge || mn.inputs.len() < 2 {
        return None;
    }
    let preds: Vec<NodeId> = mn.inputs.iter().copied().collect();
    if preds.contains(&NO_NODE) {
        return None;
    }
    let sel_node = graph.node_opt(selector)?;
    if sel_node.op != Op::Phi
        || sel_node.ty != IrType::Int
        || sel_node.input_opt(0) != Some(merge)
        || sel_node.inputs.len() != preds.len() + 1
        || sel_node.phi_value_inputs().any(|v| v.is_none())
    {
        return None;
    }

    let n_projs = crate::ir::switch_projection_count(low, high);
    if n_projs < 2 || n_projs > MAX_SWITCH_PROJS {
        return None;
    }
    let mut projs = vec![NO_NODE; n_projs];
    let sw_users = live_users(graph, users, sw_id);
    if sw_users.len() != n_projs {
        return None;
    }
    for u in sw_users {
        let un = graph.node_opt(u)?;
        match un.op {
            Op::Proj(w)
                if un.ty == IrType::Control
                    && (w as usize) < n_projs
                    && projs[w as usize] == NO_NODE =>
            {
                projs[w as usize] = u;
            }
            _ => return None,
        }
    }
    if projs.contains(&NO_NODE) {
        return None;
    }

    // Collect every Phi anchored at `merge`; refuse any non-Phi/non-Switch user.
    let mut mem_phis: Vec<NodeId> = Vec::new();
    let mut val_phis: Vec<NodeId> = Vec::new();
    let mut merge_users = live_users(graph, users, merge);
    merge_users.sort_unstable();
    merge_users.dedup();
    for u in merge_users {
        if u == sw_id || u == selector {
            continue;
        }
        let un = graph.node_opt(u)?;
        if un.op != Op::Phi
            || un.input_opt(0) != Some(merge)
            || un.inputs.len() != preds.len() + 1
            || un.phi_value_inputs().any(|v| v.is_none())
        {
            return None;
        }
        if un.ty == IrType::Memory {
            mem_phis.push(u);
        } else if matches!(
            un.ty,
            IrType::Int | IrType::Long | IrType::Ref | IrType::Float | IrType::Double
        ) {
            val_phis.push(u);
        } else {
            return None;
        }
    }

    // Validate predecessors and classify constant vs residual incoming edges.
    let mut seen_preds: FxHashSet<NodeId> = FxHashSet::default();
    let mut arm_busy: Vec<bool> = Vec::with_capacity(preds.len());
    let mut edges_per_slot: Vec<Vec<usize>> = vec![Vec::new(); n_projs];
    let mut residual_edges: Vec<usize> = Vec::new();
    for (j, &c) in preds.iter().enumerate() {
        if !seen_preds.insert(c) || c == sw_id || projs.contains(&c) {
            return None;
        }
        let cn = graph.node_opt(c)?;
        if cn.ty != IrType::Control || !matches!(cn.op, Op::Proj(_) | Op::Merge | Op::Region) {
            return None;
        }
        let cu = live_users(graph, users, c);
        if cu.iter().filter(|&&u| u == merge).count() != 1 {
            return None;
        }
        let busy = cu.len() > 1;
        if busy {
            for &u in &cu {
                if u == merge {
                    continue;
                }
                let un = graph.node_opt(u)?;
                if un.ty == IrType::Control || un.op.is_control() {
                    return None;
                }
            }
        }
        arm_busy.push(busy);

        let v = sel_node.inputs[1 + j];
        let const_slot = graph.node_opt(v).and_then(|vn| match vn.op {
            Op::Const(k) if vn.ty == IrType::Int => {
                Some(switch_slot_for_const(low, high, n_projs, k))
            }
            _ => None,
        });
        if busy || const_slot.is_none() {
            if let Op::Proj(_) = cn.op {
                let flag = cn
                    .input_opt(0)
                    .and_then(|i| graph.node_opt(i))
                    .filter(|i| i.op == Op::If)
                    .and_then(|i| i.input_opt(1))
                    .and_then(|f| graph.node_opt(f));
                if flag.is_some_and(|f| {
                    matches!(
                        f.op,
                        Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. } | Op::CallThrew { .. }
                    )
                }) {
                    return None;
                }
            }
        }
        match const_slot {
            Some(slot) => edges_per_slot[slot].push(j),
            None => residual_edges.push(j),
        }
    }

    if edges_per_slot.iter().all(Vec::is_empty) {
        return None;
    }
    let full = residual_edges.is_empty();

    let live_slots: Vec<usize> = if full {
        (0..n_projs)
            .filter(|&s| !edges_per_slot[s].is_empty())
            .collect()
    } else {
        (0..n_projs).collect()
    };
    let live_projs: Vec<NodeId> = live_slots.iter().map(|&s| projs[s]).collect();
    let dead_projs: Vec<NodeId> = if full {
        (0..n_projs)
            .filter(|&s| edges_per_slot[s].is_empty())
            .map(|s| projs[s])
            .collect()
    } else {
        Vec::new()
    };

    let (reach, dead_ctrl, dead_joins, dead_kill, new_exit) = if !dead_projs.is_empty() {
        collect_dead_switch_arms(graph, users, sw_id, merge, &live_projs, &dead_projs)?
    } else {
        let reach = control_not_dominated_by(graph, users, NO_NODE);
        if !reach.contains(&sw_id) {
            return None;
        }
        (
            reach,
            FxHashSet::default(),
            Vec::new(),
            FxHashSet::default(),
            None,
        )
    };

    let mut sel_users = live_users(graph, users, selector);
    sel_users.retain(|&u| u != sw_id && !dead_kill.contains(&u));
    let sel_sp_named = graph.safepoints.iter().any(|sp| {
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .any(|&v| v == selector)
    });
    let selector_side = !sel_users.is_empty() || sel_sp_named;

    let mem_phi_count = mem_phis.len();
    let mut split_phis: Vec<NodeId> = mem_phis;
    split_phis.extend(val_phis);
    if selector_side {
        split_phis.push(selector);
    }

    // Dominance map across live switch projections (`Side(slot)` / `Rejoin(merge)`).
    let mut not_dominated: FxHashMap<usize, FxHashSet<NodeId>> = FxHashMap::default();
    for &s in &live_slots {
        not_dominated.insert(s, control_not_dominated_by(graph, users, projs[s]));
    }
    let side_of = |ctrl: NodeId| -> Option<usize> {
        if ctrl == NO_NODE || !reach.contains(&ctrl) {
            return None;
        }
        let mut found = None;
        for &s in &live_slots {
            if !not_dominated[&s].contains(&ctrl) {
                if found.is_some() {
                    return None;
                }
                found = Some(s);
            }
        }
        found
    };

    let mut rejoins: Vec<(NodeId, Vec<usize>, FxHashSet<NodeId>)> = Vec::new();
    for (id, n) in graph.nodes.iter().enumerate() {
        let id = id as NodeId;
        if n.op != Op::Merge
            || id == merge
            || dead_ctrl.contains(&id)
            || !reach.contains(&id)
        {
            continue;
        }
        let mut sides: Vec<usize> = Vec::with_capacity(n.inputs.len());
        let mut ok = true;
        for &c in n.inputs.iter() {
            if dead_ctrl.contains(&c) {
                continue;
            }
            match side_of(c) {
                Some(s) => sides.push(s),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !sides.is_empty() {
            rejoins.push((id, sides, control_not_dominated_by(graph, users, id)));
            if rejoins.len() >= REJOIN_CANDIDATES {
                break;
            }
        }
    }

    let loc_of = |ctrl: NodeId| -> Option<Loc> {
        if let Some(s) = side_of(ctrl) {
            return Some(Loc::Side(s));
        }
        if ctrl == NO_NODE || !reach.contains(&ctrl) {
            return None;
        }
        rejoins
            .iter()
            .find(|(_, _, not_dom)| !not_dom.contains(&ctrl))
            .map(|&(j, _, _)| Loc::Rejoin(j))
    };

    // Route every live IR use of every split phi.
    let mut phi_slots: Vec<(NodeId, usize, Loc, NodeId)> = Vec::new();
    let mut needed_rejoins: FxHashSet<NodeId> = FxHashSet::default();
    for &q in &split_phis {
        let is_value = graph
            .node_opt(q)
            .is_some_and(|n| n.ty != IrType::Memory);
        let mut qu = live_users(graph, users, q);
        qu.sort_unstable();
        qu.dedup();
        for u in qu {
            if (q == selector && u == sw_id) || dead_kill.contains(&u) {
                continue;
            }
            let un = graph.node_opt(u)?;
            let anchor = if un.op == Op::Phi {
                None
            } else {
                let a = un.input_opt(0)?;
                if graph.node_opt(a)?.ty == IrType::Control {
                    Some(a)
                } else if is_value && !un.op.is_control() && un.ty != IrType::Memory {
                    None
                } else {
                    return None;
                }
            };
            let floating = un.op != Op::Phi && anchor.is_none();
            let floating_loc = if floating {
                Some(data_loc(graph, users, u, DATA_DEPTH, &loc_of)?)
            } else {
                None
            };
            for (k, &x) in un.inputs.iter().enumerate() {
                if x != q {
                    continue;
                }
                if k == 0 && !floating {
                    return None;
                }
                let loc = match (floating_loc, un.op == Op::Phi) {
                    (Some(l), _) => l,
                    (None, true) => {
                        let jn = un.input_opt(0)?;
                        let edge = *graph.node_opt(jn)?.inputs.get(k - 1)?;
                        if dead_ctrl.contains(&edge) {
                            continue;
                        }
                        loc_of(edge)?
                    }
                    (None, false) => loc_of(anchor?)?,
                };
                if let Loc::Side(s) = loc {
                    if !full && edges_per_slot[s].is_empty() {
                        // In partial threading an unthreaded slot still receives
                        // `merge -> sw_id -> projs[s]`, so `q` still dominates it.
                        continue;
                    }
                }
                if let Loc::Rejoin(j) = loc {
                    if !full
                        && rejoins
                            .iter()
                            .find(|(r, _, _)| *r == j)
                            .is_some_and(|(_, sides, _)| {
                                sides.iter().all(|&s| edges_per_slot[s].is_empty())
                            })
                    {
                        continue;
                    }
                    needed_rejoins.insert(j);
                }
                phi_slots.push((u, k, loc, q));
            }
        }
    }

    // Safepoint snapshot soundness & updates.
    let mut tracked_sp_vals: FxHashSet<NodeId> = dead_kill.clone();
    if full {
        tracked_sp_vals.insert(selector);
        tracked_sp_vals.insert(merge);
        tracked_sp_vals.insert(sw_id);
        tracked_sp_vals.extend(projs.iter().copied());
        tracked_sp_vals.extend(split_phis.iter().copied());
    } else {
        tracked_sp_vals.extend(split_phis[mem_phi_count..].iter().copied());
    }

    let splices = crate::ir::splice_resume_map_this_build();
    let mut killed_and_dead: FxHashSet<NodeId> = dead_kill.clone();
    if full {
        killed_and_dead.insert(merge);
        killed_and_dead.insert(sw_id);
        killed_and_dead.extend(projs.iter().copied());
        killed_and_dead.extend(split_phis.iter().copied());
        killed_and_dead.insert(selector);
    }

    // Identify all surviving deopting sites per snapshot index.
    let mut sp_readers: FxHashMap<usize, Vec<NodeId>> = FxHashMap::default();
    let mut flat_bci_to_first_si: FxHashMap<usize, usize> = FxHashMap::default();
    let mut chain_bci_to_first_si: FxHashMap<usize, usize> = FxHashMap::default();
    for (si, sp) in graph.safepoints.iter().enumerate() {
        if !sp.post_call_only && sp.post_call_of == NO_NODE {
            if sp.is_splice_state() {
                chain_bci_to_first_si.entry(sp.bci).or_insert(si);
            } else {
                flat_bci_to_first_si.entry(sp.bci).or_insert(si);
            }
        }
    }
    let mut surviving_pcless_deopt = false;
    let mut surviving_bcis: FxHashSet<usize> = FxHashSet::default();
    for (id, n) in graph.nodes.iter().enumerate() {
        let id = id as NodeId;
        if n.op == Op::Dead || killed_and_dead.contains(&id) {
            continue;
        }
        if let Some(pc) = n.bytecode_pc {
            surviving_bcis.insert(pc);
        }
        if crate::ir_lower::node_cannot_deopt(graph, n) {
            continue;
        }
        if n.bytecode_pc.is_none() && n.frame_snapshot.is_none() {
            surviving_pcless_deopt = true;
        }
        if let Some(si) = n.frame_snapshot {
            sp_readers.entry(si as usize).or_default().push(id);
            continue;
        }
        let mut pcs = [n.bytecode_pc, None];
        if let Op::Guard { bci } = n.op {
            pcs[1] = Some(bci);
        }
        for pc in pcs.into_iter().flatten() {
            if let Some(&si) = chain_bci_to_first_si.get(&pc) {
                sp_readers.entry(si).or_default().push(id);
            }
            let flat_bci = if let Some(map) = splices.as_ref() {
                map.resume_bci(pc)?
            } else {
                pc
            };
            if let Some(&si) = flat_bci_to_first_si.get(&flat_bci) {
                sp_readers.entry(si).or_default().push(id);
            }
        }
    }

    let mut sp_updates: Vec<SafepointUpdate> = Vec::new();
    let mut stranded: Vec<usize> = Vec::new();
    let merge_val_phi_set: FxHashSet<NodeId> =
        split_phis[mem_phi_count..].iter().copied().collect();

    for (si, sp) in graph.safepoints.iter().enumerate() {
        if sp.monitors
            .iter()
            .any(|&v| v != NO_NODE && tracked_sp_vals.contains(&v))
        {
            return None;
        }
        let mut hits: Vec<(SafepointSlotKind, usize, NodeId)> = Vec::new();
        for (idx, &v) in sp.locals.iter().enumerate() {
            if v != NO_NODE && tracked_sp_vals.contains(&v) {
                hits.push((SafepointSlotKind::Local, idx, v));
            }
        }
        for (idx, &v) in sp.stack.iter().enumerate() {
            if v != NO_NODE && tracked_sp_vals.contains(&v) {
                hits.push((SafepointSlotKind::Stack, idx, v));
            }
        }
        if hits.is_empty() {
            continue;
        }

        let mut readers = sp_readers.remove(&si).unwrap_or_default();
        if sp.post_call_of != NO_NODE
            && is_live(graph, sp.post_call_of)
            && !killed_and_dead.contains(&sp.post_call_of)
        {
            readers.push(sp.post_call_of);
        }

        if readers.is_empty() {
            if !full {
                // In partial threading no node is killed, so an unconsulted
                // snapshot cannot reference a Dead node; check whether any
                // site at its bci could lose dominance if it existed.
                if surviving_bcis.contains(&sp.bci) {
                    return None;
                }
                continue;
            }
            // No surviving node consults this snapshot (`dead_kill` / killed `Switch` bci).
            if surviving_bcis.contains(&sp.bci) && surviving_pcless_deopt {
                return None;
            }
            if !sp.is_splice_state() && sp.post_call_of == NO_NODE {
                stranded.push(sp.bci);
            }
            continue;
        }

        // Every hit must be a value Phi from `merge` (never a killed dead-arm node).
        if hits.iter().any(|&(_, _, v)| !merge_val_phi_set.contains(&v)) {
            return None;
        }

        let mut common_loc: Option<Loc> = None;
        for site in readers {
            let site_ctrl = graph.node_opt(site).and_then(|n| anchor_ctrl(graph, n))?;
            let loc = loc_of(site_ctrl)?;
            match common_loc {
                None => common_loc = Some(loc),
                Some(prev) if prev == loc => {}
                Some(_) => return None,
            }
        }
        let loc = common_loc?;
        match loc {
            Loc::Side(s) if !full && edges_per_slot[s].is_empty() => continue,
            Loc::Rejoin(j)
                if !full
                    && rejoins
                        .iter()
                        .find(|(r, _, _)| *r == j)
                        .is_some_and(|(_, sides, _)| {
                            sides.iter().all(|&s| edges_per_slot[s].is_empty())
                        }) =>
            {
                continue;
            }
            Loc::Rejoin(j) => {
                needed_rejoins.insert(j);
            }
            Loc::Side(_) => {}
        }
        for (kind, slot, phi) in hits {
            sp_updates.push(SafepointUpdate {
                snapshot: si,
                kind,
                slot,
                loc,
                phi,
            });
        }
    }

    let rejoin_sides = rejoins
        .into_iter()
        .filter(|(j, _, _)| needed_rejoins.contains(j))
        .map(|(j, sides, _)| (j, sides))
        .collect();

    Some(SwitchThreadPlan {
        merge,
        sw_id,
        selector,
        projs,
        preds,
        arm_busy,
        edges_per_slot,
        residual_edges,
        split_phis,
        mem_phi_count,
        phi_slots,
        rejoin_sides,
        sp_updates,
        dead_joins,
        dead_kill,
        stranded,
        new_exit,
    })
}

fn apply_switch_thread(graph: &mut Graph, plan: SwitchThreadPlan) {
    let full = plan.residual_edges.is_empty();
    let n_projs = plan.projs.len();

    // Save old inputs of every `split_phi` before `set_inputs` overwrites them in partial mode.
    let saved_phi_inputs: Vec<(NodeId, IrType, Vec<NodeId>)> = plan
        .split_phis
        .iter()
        .filter_map(|&q| graph.node_opt(q).map(|n| (q, n.ty, n.inputs.to_vec())))
        .collect();

    // 1. Build per-slot control targets.
    let mut targets = vec![NO_NODE; n_projs];
    if full {
        for slot in 0..n_projs {
            let edges = &plan.edges_per_slot[slot];
            if edges.is_empty() {
                continue;
            }
            if edges.len() == 1 && !plan.arm_busy[edges[0]] {
                targets[slot] = plan.preds[edges[0]];
            } else {
                let ins: Vec<NodeId> = edges.iter().map(|&j| plan.preds[j]).collect();
                targets[slot] = graph.add(Op::Merge, IrType::Control, ins, None);
            }
        }
    } else {
        for slot in 0..n_projs {
            let edges = &plan.edges_per_slot[slot];
            if edges.is_empty() {
                targets[slot] = plan.projs[slot];
                continue;
            }
            let mut ins = Vec::with_capacity(1 + edges.len());
            ins.push(plan.projs[slot]);
            ins.extend(edges.iter().map(|&j| plan.preds[j]));
            let t_slot = graph.add(Op::Merge, IrType::Control, ins, None);
            // Redirect pre-existing uses of `projs[slot]` (not `t_slot` itself!) to `t_slot`.
            let limit = t_slot as usize;
            let mut rewire: Vec<(NodeId, usize)> = Vec::new();
            for uid in 0..limit {
                let n = &graph.nodes[uid];
                if n.op == Op::Dead {
                    continue;
                }
                for (k, &inp) in n.inputs.iter().enumerate() {
                    if inp == plan.projs[slot] {
                        rewire.push((uid as NodeId, k));
                    }
                }
            }
            for (uid, k) in rewire {
                graph.set_input(uid, k, t_slot);
            }
            targets[slot] = t_slot;
        }
    }

    // 2. If partial, shrink `merge` and every Phi at `merge` down to `residual_edges`.
    if !full {
        let mut phis_at_merge: Vec<NodeId> = vec![plan.selector];
        for &q in &plan.split_phis {
            if q != plan.selector {
                phis_at_merge.push(q);
            }
        }
        for p in phis_at_merge {
            let Some(pn) = graph.node_opt(p) else {
                continue;
            };
            let old_ins: Vec<NodeId> = pn.inputs.iter().copied().collect();
            let mut new_ins = Vec::with_capacity(1 + plan.residual_edges.len());
            new_ins.push(plan.merge);
            for &j in &plan.residual_edges {
                if let Some(&v) = old_ins.get(1 + j) {
                    new_ins.push(v);
                }
            }
            graph.set_inputs(p, new_ins);
        }
        let new_merge_ins: Vec<NodeId> = plan
            .residual_edges
            .iter()
            .map(|&j| plan.preds[j])
            .collect();
        graph.set_inputs(plan.merge, new_merge_ins);
    }

    // 3. Resolve each split Phi's value on every slot.
    let mut slot_values: Vec<(NodeId, Vec<NodeId>)> = Vec::with_capacity(saved_phi_inputs.len());
    for (q, ty, old_ins) in &saved_phi_inputs {
        let mut vals = vec![NO_NODE; n_projs];
        for slot in 0..n_projs {
            let edges = &plan.edges_per_slot[slot];
            if edges.is_empty() {
                if !full {
                    vals[slot] = *q;
                }
                continue;
            }
            if full {
                if edges.len() == 1 {
                    vals[slot] = old_ins.get(1 + edges[0]).copied().unwrap_or(NO_NODE);
                } else {
                    let mut inputs = Vec::with_capacity(1 + edges.len());
                    inputs.push(targets[slot]);
                    for &j in edges {
                        inputs.push(old_ins.get(1 + j).copied().unwrap_or(NO_NODE));
                    }
                    vals[slot] = graph.add(Op::Phi, *ty, inputs, None);
                }
            } else {
                let mut inputs = Vec::with_capacity(2 + edges.len());
                inputs.push(targets[slot]);
                inputs.push(*q);
                for &j in edges {
                    inputs.push(old_ins.get(1 + j).copied().unwrap_or(NO_NODE));
                }
                vals[slot] = graph.add(Op::Phi, *ty, inputs, None);
            }
        }
        slot_values.push((*q, vals));
    }

    // 4. Build at most one rejoin Phi per `(rejoin_merge, split_phi)` and apply
    //    all `phi_slots` / `sp_updates` BEFORE `dead_joins` shifts Phi indices.
    let mut rejoin_values: FxHashMap<(NodeId, NodeId), NodeId> = FxHashMap::default();
    let mut new_rejoin_phis: FxHashSet<NodeId> = FxHashSet::default();
    let resolve_loc = |loc: Loc,
                       q: NodeId,
                       graph: &mut Graph,
                       rejoin_values: &mut FxHashMap<(NodeId, NodeId), NodeId>,
                       new_rejoin_phis: &mut FxHashSet<NodeId>|
     -> Option<NodeId> {
        let (_, vals) = slot_values.iter().find(|(id, _)| *id == q)?;
        match loc {
            Loc::Side(s) => Some(vals[s]),
            Loc::Rejoin(j) => {
                if let Some(&cached) = rejoin_values.get(&(j, q)) {
                    return Some(cached);
                }
                let (_, sides) = plan.rejoin_sides.iter().find(|(r, _)| *r == j)?;
                if sides.len() == 1 {
                    let v = vals[sides[0]];
                    rejoin_values.insert((j, q), v);
                    return Some(v);
                }
                let ty = graph.node_opt(q).map(|n| n.ty).unwrap_or(IrType::Int);
                let mut inputs = Vec::with_capacity(1 + sides.len());
                inputs.push(j);
                inputs.extend(sides.iter().map(|&s| vals[s]));
                let v = graph.add(Op::Phi, ty, inputs, None);
                rejoin_values.insert((j, q), v);
                new_rejoin_phis.insert(v);
                Some(v)
            }
        }
    };

    for &(user, slot, loc, q) in &plan.phi_slots {
        if let Some(v) = resolve_loc(loc, q, graph, &mut rejoin_values, &mut new_rejoin_phis) {
            graph.set_input(user, slot, v);
        }
    }
    for spu in &plan.sp_updates {
        if let Some(v) = resolve_loc(
            spu.loc,
            spu.phi,
            graph,
            &mut rejoin_values,
            &mut new_rejoin_phis,
        ) {
            graph.set_safepoint_slot(spu.snapshot, spu.kind, spu.slot, v);
        }
    }

    // 5. Prune full-thread dead-arm join edges, preserving newly added rejoin Phis
    //    whose input lists were already built over the kept incoming edges.
    if full && !plan.dead_joins.is_empty() {
        for (m, kept) in &plan.dead_joins {
            let existing_phis: Vec<NodeId> = (0..graph.nodes.len())
                .filter_map(|id| {
                    let nid = id as NodeId;
                    if new_rejoin_phis.contains(&nid) {
                        return None;
                    }
                    let n = graph.node_opt(nid)?;
                    (n.op == Op::Phi && n.input_opt(0) == Some(*m)).then_some(nid)
                })
                .collect();
            for p in existing_phis {
                let Some(pn) = graph.node_opt(p) else {
                    continue;
                };
                let values: Vec<NodeId> = kept
                    .iter()
                    .filter_map(|&j| pn.inputs.get(j + 1).copied())
                    .collect();
                if let [only] = values.as_slice() {
                    let only = *only;
                    graph.replace_all_uses(p, only);
                    graph.kill(p);
                } else {
                    let mut inputs = Vec::with_capacity(values.len() + 1);
                    inputs.push(*m);
                    inputs.extend(values);
                    graph.set_inputs(p, inputs);
                }
            }
            if let Some(mn) = graph.node_opt(*m) {
                let inputs: Vec<NodeId> = kept
                    .iter()
                    .filter_map(|&j| mn.inputs.get(j).copied())
                    .collect();
                graph.set_inputs(*m, inputs);
            }
        }
    }

    // 6. In full threading, bypass `projs` -> `targets` and kill retired switch/dead-arm nodes.
    if full {
        for (slot, &proj) in plan.projs.iter().enumerate() {
            if !plan.edges_per_slot[slot].is_empty() {
                graph.replace_all_uses(proj, targets[slot]);
            }
        }

        let mut dead: Vec<NodeId> = plan.dead_kill.into_iter().collect();
        dead.sort_unstable();
        for &id in &dead {
            if graph
                .node_opt(id)
                .is_some_and(|n| !matches!(n.ty, IrType::Control | IrType::Memory | IrType::Void))
            {
                graph.replace_all_uses(id, NO_NODE);
            }
            graph.kill(id);
        }
        for &proj in &plan.projs {
            if is_live(graph, proj) {
                graph.kill(proj);
            }
        }
        graph.kill(plan.sw_id);
        for (i, &q) in plan.split_phis.iter().enumerate() {
            if i >= plan.mem_phi_count && is_live(graph, q) {
                graph.replace_all_uses(q, NO_NODE);
            }
            if is_live(graph, q) {
                graph.kill(q);
            }
        }
        if is_live(graph, plan.selector) {
            graph.replace_all_uses(plan.selector, NO_NODE);
            graph.kill(plan.selector);
        }
        graph.kill(plan.merge);
        if let Some(exit) = plan.new_exit {
            graph.exit = exit;
        }
    }

    if !plan.stranded.is_empty() {
        UNROLL_STRANDED_BCIS.with(|c| c.borrow_mut().flat.extend(plan.stranded));
    }
}

/// Jump-thread `Op::Merge -> Op::Switch(Phi(Consts))` across the graph.
///
/// Handles both full threading (all `Merge` predecessors provide constant
/// selector inputs, bypassing and retiring the `Merge` + `Switch`) and partial
/// threading (some predecessors are non-constant, splicing per-target landing
/// `Merge`s while keeping residual edges through `Merge -> Switch`).
/// Returns the number of switches threaded.
pub(super) fn jump_thread_merge_switches(graph: &mut Graph) -> usize {
    collecting_orphaned_frames(graph, |graph| {
        let mut threaded = 0usize;
        let candidates: Vec<NodeId> = graph
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(id, n)| matches!(n.op, Op::Switch { .. }).then_some(id as NodeId))
            .collect();
        if candidates.is_empty() {
            return 0;
        }
        let mut state: Option<(Vec<Vec<NodeId>>, FxHashSet<NodeId>)> = None;
        for sw_id in candidates {
            if !is_live(graph, sw_id) {
                continue;
            }
            if state.is_none() {
                let users = build_users(graph);
                let Some(retreating) = retreating_edge_targets(graph, &users) else {
                    return threaded;
                };
                state = Some((users, retreating));
            }
            let Some((users, retreating)) = state.as_ref() else {
                return threaded;
            };
            if let Some(plan) = plan_switch_thread(graph, users, retreating, sw_id) {
                apply_switch_thread(graph, plan);
                threaded += 1;
                state = None;
            }
        }
        threaded
    })
}
