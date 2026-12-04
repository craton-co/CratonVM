// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! JIT round 24 item C (`jit-r24-alloc-and-ffm-loop-residuals-proposals-RETIRED-20261026.md`;
//! `CRATONVM_JIT_IR_UNROLL_CFG_BODY`, default ON since j27 2026-10-28): fully unroll a constant-trip
//! counted loop whose body is NOT one block.
//!
//! # Why
//!
//! The full unroller (`unroll_in`) takes only the single-block shape
//! `region -> If -> {back, exit}`: its recogniser answers "not counted" as
//! soon as the back edge is not a projection of the header's test
//! (`analyze_counted_loop`), which is every loop whose body branches. An 8-trip
//! `for (k = 0; k < 8; k++) x = (k & 1) == 0 ? a : b;` kept its loop, its
//! branch and its phi per trip, where HotSpot unrolls it fully and every copy's
//! `(k & 1) == 0` folds to a constant (the zki `volatile-store` row's inner
//! loop; `CRATONVM_DBG_UNROLL` now names that refusal).
//!
//! # What
//!
//! A loop `H: Merge(entry, back)` whose only control user is its exit test
//! `T: If(Cmp(cc, iv, bound))` with a stay projection `S` on the path to the
//! back edge and an exit projection `X`; `iv` a header φ from a constant by a
//! constant stride, `bound` a constant; `N` trips (simulated at the
//! induction variable's own width, at most [`MAX_TRIP`]); one exit (`X`); no
//! inner loop. Every body node is a control node (`If`, `Proj`, `Merge`), a φ,
//! or a value node that cannot transfer to the interpreter
//! (`ir_lower::can_deopt` is false: pure arithmetic, a direct non-volatile
//! `getstatic`, a store into a fresh object) or a direct primitive
//! `putstatic`. The rewrite clones the body `N` times in program order, each
//! copy's `S` (and anything anchored at `H`) re-pointed at the previous copy's
//! latch (the loop entry for copy 0) and each header φ replaced by its value
//! after the previous copy; then `X`'s users take the last latch and the φs'
//! users their exit values, and the loop is deleted. The caller's cleanup folds
//! each copy's branch on its now-constant induction value.
//!
//! # Why the frames stay right
//!
//! Nothing cloned can transfer, so a copy never reads a frame: copies carry no
//! bytecode pc (the pure-body unroll's rule). Every flat snapshot that named a
//! cloned value -- and the header's, which now names the exit values -- is
//! unreachable afterwards and joins `UNROLL_STRANDED_BCIS`, the lowering's net
//! (a by-bci transfer at one refuses the compile). A chain snapshot naming a
//! cloned value, or a frame outside the loop's pc range naming one, refuses.
//! Not an OSR graph's own loop (its header is an entry), as for every
//! loop-deleting pass.

use super::{
    build_users, collapse_trivial_merges, const_i64, eval_cmp_i64, header_is_spliced,
    lcmp_operands_of_zero_test, loop_body_with, loop_headers, FxHashMap, FxHashSet,
    UNROLL_STRANDED_BCIS,
};
use crate::ir::{CmpOp, Graph, IrType, Node, NodeId, Op, SafepointSnapshot, NO_NODE};

/// Largest constant trip count this pass retires a loop for.
const MAX_TRIP: i64 = 16;

/// Largest `trip x cloned nodes` product: the code size the copies may cost.
const MAX_CLONED_NODES: usize = 320;

/// Largest body node count for `main/post` partial unrolling of a `RuntimeBound`
/// diamond counted loop.
const MAX_PARTIAL_BODY_NODES: usize = 40;

/// `CRATONVM_JIT_IR_UNROLL_CFG_BODY` (JIT round 24 item C):
/// **default ON since j27 2026-10-28** (perf, `=0` kills). Read once per optimize (no `static`).
pub(super) fn cfg_unroll_enabled() -> bool {
    // WARNING j27-user-flip-20261028 (default ON; =0 restores the old default)
    true
}

/// Retire every loop of `graph` this module's section describes. Returns how
/// many were unrolled.
pub(super) fn unroll_cfg_loops(graph: &mut Graph) -> usize {
    let dbg = false;
    collapse_trivial_merges(graph);
    let mut done = 0usize;
    let mut partial_done = 0usize;
    let mut tried: FxHashSet<NodeId> = FxHashSet::default();
    // An unroll rewires its loop's exit to its entry, which changes every
    // enclosing loop's body: the loop list is taken again after each one.
    loop {
        let Some((region, entry_pred, back_ctrls)) = loop_headers(graph)
            .into_iter()
            .find(|l| !tried.contains(&l.0))
        else {
            break;
        };
        tried.insert(region);
        match unroll_one(graph, region, entry_pred, &back_ctrls) {
            Ok(trips) => {
                done += 1;
                if dbg || crate::x64::dbg_jitc_enabled() {
                    eprintln!(
                        "[DBG_UNROLL] region {region}: control-flow body fully unrolled ({trips} trip(s))"
                    );
                }
            }
            Err("the bound is not a constant") => {
                match partial_unroll_cfg_one(graph, region, entry_pred, &back_ctrls) {
                    Ok((main_hdr, factor)) => {
                        tried.insert(main_hdr);
                        done += 1;
                        partial_done += 1;
                        if dbg || crate::x64::dbg_jitc_enabled() {
                            eprintln!(
                                "[DBG_UNROLL] region {region}: control-flow body main/post unrolled ({factor}x)"
                            );
                        }
                    }
                    Err(why) if dbg => {
                        eprintln!(
                            "[DBG_UNROLL] region {region}: control-flow partial unroll refused -- {why}"
                        );
                    }
                    Err(_) => {}
                }
            }
            Err(why) => {
                if dbg {
                    eprintln!("[DBG_UNROLL] region {region}: control-flow unroll refused -- {why}");
                }
            }
        }
    }
    if partial_done > 0 {
        let named_before = super::orphan_frames::drop_orphaned_frame_copies_enabled()
            .then(|| super::orphan_frames::snapshot_named_mask(graph));
        super::run_bool_branch_folds(graph);
        if let Some(named_before) = named_before {
            super::orphan_frames::drop_orphaned_frame_copies(graph, &named_before, None);
        }
    }
    done
}

/// May `n`, a non-control body node, be cloned into a pc-less copy?
fn clonable(graph: &Graph, n: &Node) -> bool {
    if n.op == Op::Phi {
        return true;
    }
    if !crate::ir_lower::can_deopt(graph, n) {
        return true;
    }
    // A direct primitive `putstatic` of an initialised class: one store into
    // its statics cell, no call, no map, no sentinel (`emit_inline_putstatic`).
    matches!(n.op, Op::StoreStatic { .. })
        && graph
            .direct_static_access(n)
            .is_some_and(|(_, is_write)| is_write)
}

/// The induction variable, stride and trip count of the loop at `region`
/// whose header test is `t`, or why not. `entry_slot` / `back_slot` are the
/// header φs' input slots; `stay_is_true` says which projection of `t` stays.
fn trip_count(
    graph: &Graph,
    carried: &[NodeId],
    t: NodeId,
    entry_slot: usize,
    back_slot: usize,
    stay_is_true: bool,
) -> Result<i64, &'static str> {
    let cond = graph
        .node_opt(t)
        .and_then(|n| n.input_opt(1))
        .ok_or("no test condition")?;
    let cn = graph.node_opt(cond).ok_or("no test condition")?;
    let Op::Cmp(cc) = cn.op else {
        return Err("the test is not a compare");
    };
    let [a, b] = *cn.inputs.as_slice() else {
        return Err("the test is not a compare");
    };
    let [a, b] = lcmp_operands_of_zero_test(graph, a, b).unwrap_or([a, b]);
    for &p in carried {
        let iv_left = if a == p {
            true
        } else if b == p {
            false
        } else {
            continue;
        };
        let pn = graph.node_opt(p).ok_or("a header phi is gone")?;
        let init = const_i64(graph, pn.input_opt(entry_slot).unwrap_or(NO_NODE))
            .ok_or("the induction variable's entry value is not a constant")?;
        let next = pn.input_opt(back_slot).unwrap_or(NO_NODE);
        let nn = graph.node_opt(next).ok_or("no induction step")?;
        let stride = match (&nn.op, nn.inputs.as_slice()) {
            (Op::Add, [x, y]) if *x == p => const_i64(graph, *y),
            (Op::Add, [x, y]) if *y == p => const_i64(graph, *x),
            (Op::Sub, [x, y]) if *x == p => const_i64(graph, *y).and_then(i64::checked_neg),
            _ => None,
        }
        .filter(|&s| s != 0)
        .ok_or("the induction variable does not step by a constant")?;
        let bound =
            const_i64(graph, if iv_left { b } else { a }).ok_or("the bound is not a constant")?;
        let int = pn.ty == IrType::Int;
        if int
            && [init, stride, bound]
                .iter()
                .any(|&v| i64::from(v as i32) != v)
        {
            return Err("an int induction value out of range");
        }
        let mut i = init;
        let mut trips = 0i64;
        loop {
            let raw = if iv_left {
                eval_cmp_i64(cc, i, bound)
            } else {
                eval_cmp_i64(cc, bound, i)
            };
            if raw != stay_is_true {
                return Ok(trips);
            }
            trips += 1;
            if trips > MAX_TRIP {
                return Err("more trips than the cap");
            }
            i = if int {
                // Cast: both checked to be exact i32 values above.
                i64::from(
                    (i as i32)
                        .checked_add(stride as i32)
                        .ok_or("the int induction wraps")?,
                )
            } else {
                i.checked_add(stride).ok_or("the induction wraps")?
            };
        }
    }
    Err("the test names no constant-stride header phi")
}

struct CfgLoopShape {
    back: NodeId,
    header_bci: usize,
    entry_slot: usize,
    back_slot: usize,
    body: FxHashSet<NodeId>,
    t: NodeId,
    stay: NodeId,
    exit: NodeId,
    stay_is_true: bool,
    carried: Vec<NodeId>,
    carried_set: FxHashSet<NodeId>,
    clone: FxHashSet<NodeId>,
    order: Vec<NodeId>,
}

fn analyze_cfg_loop(
    graph: &Graph,
    region: NodeId,
    entry_pred: NodeId,
    back_ctrls: &[NodeId],
) -> Result<CfgLoopShape, &'static str> {
    let [back] = *back_ctrls else {
        return Err("not exactly one back edge");
    };
    if (graph.optimize_osr_route || graph.osr_compile) && !header_is_spliced(graph, region) {
        return Err("an OSR graph's own loop");
    }
    let header = graph.node_opt(region).ok_or("no header")?;
    let header_bci = header.bytecode_pc.ok_or("a header with no bytecode pc")?;
    let rin = header.inputs.clone();
    if rin.len() != 2 {
        return Err("not a two-input header");
    }
    let entry_slot = 1 + rin
        .iter()
        .position(|&c| c == entry_pred)
        .ok_or("no entry slot")?;
    let back_slot = 1 + rin.iter().position(|&c| c == back).ok_or("no back slot")?;
    let users = build_users(graph);
    let body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);

    // The header's one control user, its exit test, and the test's two
    // projections: the stay edge (in the body) and the exit (outside).
    let ctrl_users: Vec<NodeId> = users[region as usize]
        .iter()
        .copied()
        .filter(|&u| graph.node_opt(u).is_some_and(|n| n.op.is_control()))
        .collect();
    let [t] = *ctrl_users.as_slice() else {
        return Err("the header has another control user than its test");
    };
    if graph.node_opt(t).map(|n| &n.op) != Some(&Op::If) {
        return Err("the header's control user is not an If");
    }
    let projs: Vec<NodeId> = users[t as usize].clone();
    let [p0, p1] = *projs.as_slice() else {
        return Err("the test has users besides its two projections");
    };
    let (stay, exit) = match (body.contains(&p0), body.contains(&p1)) {
        (true, false) => (p0, p1),
        (false, true) => (p1, p0),
        _ => return Err("no single stay and exit projection"),
    };
    let stay_is_true = match graph.node_opt(stay).map(|n| &n.op) {
        Some(Op::Proj(0)) => true,
        Some(Op::Proj(1)) => false,
        _ => return Err("the stay edge is not a projection"),
    };
    if back == stay {
        return Err("a single-block body (the full unroller's shape)");
    }

    // The header φs.
    let carried: Vec<NodeId> = users[region as usize]
        .iter()
        .copied()
        .filter(|&u| {
            graph
                .node_opt(u)
                .is_some_and(|n| n.op == Op::Phi && n.input_opt(0) == Some(region))
        })
        .collect();
    if carried
        .iter()
        .any(|&p| graph.node_opt(p).is_none_or(|n| n.inputs.len() != 3))
    {
        return Err("a header phi without two values");
    }
    let carried_set: FxHashSet<NodeId> = carried.iter().copied().collect();

    // The clone set: every body node but the header, its test and stay edge
    // and the header φs; the φs of the body's own merges; and every pure node
    // computed from those (or from a header φ), which floats outside `body`.
    let mut clone: FxHashSet<NodeId> = body
        .iter()
        .copied()
        .filter(|&n| n != region && n != t && n != stay && !carried_set.contains(&n))
        .collect();
    for (id, n) in graph.nodes.iter().enumerate() {
        // Cast: arena index to node id.
        let id = id as NodeId;
        if n.op == Op::Phi
            && !carried_set.contains(&id)
            && n.input_opt(0)
                .is_some_and(|c| c != region && body.contains(&c))
        {
            clone.insert(id);
        }
    }
    let mut work: Vec<NodeId> = clone
        .iter()
        .copied()
        .chain(carried.iter().copied())
        .collect();
    while let Some(v) = work.pop() {
        for &u in &users[v as usize] {
            if clone.contains(&u) || carried_set.contains(&u) || u == t || u == region {
                continue;
            }
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if un.op == Op::Dead {
                continue;
            }
            if un.op.is_pure() && !un.op.is_control() && un.op != Op::Phi {
                clone.insert(u);
                work.push(u);
            }
        }
    }
    for &c in &clone {
        for &u in &users[c as usize] {
            let in_loop = clone.contains(&u) || carried_set.contains(&u) || u == region || u == t;
            if !in_loop && graph.node_opt(u).is_some_and(|n| n.op != Op::Dead) {
                return Err("a per-trip value or control edge leaves the loop");
            }
        }
    }

    // Program order: every input inside the clone set first, preserving
    // intra-block impure/guard NodeId order. A cycle is an inner loop.
    let order = super::opcost_typecheck_virt2::topo_sort_clone_set(graph, &clone)
        .ok_or("an inner cycle (a nested loop)")?;
    Ok(CfgLoopShape {
        back,
        header_bci,
        entry_slot,
        back_slot,
        body,
        t,
        stay,
        exit,
        stay_is_true,
        carried,
        carried_set,
        clone,
        order,
    })
}

/// Unroll the loop at `region` fully, or say why not (the graph untouched).
fn unroll_one(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    back_ctrls: &[NodeId],
) -> Result<i64, &'static str> {
    let shape = analyze_cfg_loop(graph, region, entry_pred, back_ctrls)?;
    let CfgLoopShape {
        back,
        header_bci,
        entry_slot,
        back_slot,
        t,
        stay,
        exit,
        stay_is_true,
        carried,
        clone,
        order,
        ..
    } = shape;
    let trips = trip_count(graph, &carried, t, entry_slot, back_slot, stay_is_true)?;

    // Nothing a copy computes may be read past the loop but through a header
    // φ, and only the exit leaves it.
    // LOOP27-1: an effectful clone may only keep the full unroll when it can
    // resume from a frame for its own trip. Reuse the established per-copy
    // frame planner/installer used by the other unrollers; per-copy frames are
    // default-on after fresh-process parity gates passed in both modes and all
    // three collectors.
    let frame_nodes: FxHashSet<NodeId> = clone
        .iter()
        .copied()
        .filter(|&c| {
            let Some(n) = graph.node_opt(c) else {
                return false;
            };
            !n.op.is_control() && !clonable(graph, n)
        })
        .collect();
    let frame_plan = if frame_nodes.is_empty() {
        None
    } else {
        if !super::ir_per_copy_frames_enabled() {
            if false {
                for &c in &frame_nodes {
                    if let Some(n) = graph.node_opt(c) {
                        eprintln!(
                            "[DBG_UNROLL] region {region}: clone refuses node={c} bci={:?} op={:?} type={:?}: needs per-copy frames (CRATONVM_JIT_IR_PER_COPY_FRAMES=0)",
                            n.bytecode_pc, n.op, n.ty
                        );
                    }
                }
            }
            return Err("a body node that can transfer to the interpreter");
        }
        if frame_nodes
            .iter()
            .any(|&c| graph.node_opt(c).and_then(|n| n.bytecode_pc).is_none())
        {
            return Err("a transferring body node has no bytecode pc for its per-copy frame");
        }
        Some(
            super::plan_copy_frames(graph, &frame_nodes)
                .map_err(|()| "per-copy frames cannot safely describe the cloned body")?,
        )
    };

    for &c in &clone {
        let cn = graph.node_opt(c).ok_or("a body node is gone")?;
        if cn.op.is_control() {
            if !matches!(cn.op, Op::If | Op::Proj(_) | Op::Merge | Op::Region) {
                return Err("a body control node that is no branch or join");
            }
        } else if !clonable(graph, cn) && !frame_nodes.contains(&c) {
            return Err("a body node that can transfer to the interpreter");
        }
    }
    if clone.len().saturating_mul(trips as usize) > MAX_CLONED_NODES {
        return Err("the copies would exceed the size budget");
    }

    // Frames: the loop's pc range, then every snapshot naming a cloned value.
    let mut lo = header_bci;
    let mut hi = header_bci;
    for &c in clone.iter().chain([t, stay].iter()) {
        if let Some(pc) = graph.node_opt(c).and_then(|n| n.bytecode_pc) {
            lo = lo.min(pc);
            hi = hi.max(pc);
        }
    }
    let mut stranded: Vec<usize> = vec![header_bci];
    for (si, sp) in graph.safepoints.iter().enumerate() {
        let names_clone = sp
            .locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .any(|&s| s != NO_NODE && clone.contains(&s));
        if !names_clone {
            continue;
        }
        // A planned frame is copied and rebound for every emitted clone, so
        // its original BCI is not stranded by the teardown.
        if frame_plan
            .as_ref()
            .is_some_and(|plan| plan.iter().any(|(_, copy)| copy.bci == sp.bci))
        {
            continue;
        }
        if sp.is_splice_state() {
            return Err("a chain frame names a per-trip value");
        }
        if sp.bci < lo || sp.bci > hi {
            // A snapshot beyond the cloned bytecode span can still belong to
            // the loop backedge (for example, javac's `goto` after the final
            // body update). It is safe to strand only when no live node can
            // transfer through that BCI or name this exact snapshot. Any
            // handler/post-loop frame that remains observable keeps the
            // transform fail-closed.
            let live_consumer = graph.nodes.iter().any(|n| {
                n.op != Op::Dead
                    && (n.frame_snapshot == Some(si as u32)
                        || (n.bytecode_pc == Some(sp.bci)
                            && !n.op.is_control()
                            && crate::ir_lower::can_deopt(graph, n)))
            });
            if sp.bci > hi && !sp.is_splice_state() && trips > 0 && !live_consumer {
                if !stranded.contains(&sp.bci) {
                    stranded.push(sp.bci);
                }
                continue;
            }
            if false {
                let named: Vec<(NodeId, Op, Option<usize>)> = sp
                    .locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .copied()
                    .filter(|&n| n != NO_NODE && clone.contains(&n))
                    .filter_map(|id| {
                        graph
                            .node_opt(id)
                            .map(|n| (id, n.op.clone(), n.bytecode_pc))
                    })
                    .collect();
                eprintln!(
                    "[DBG_UNROLL] region {region}: outside snapshot bci={} span={lo}..={hi} names={named:?}",
                    sp.bci
                );
            }
            return Err("a frame outside the loop names a per-trip value");
        }
        if !stranded.contains(&sp.bci) {
            stranded.push(sp.bci);
        }
    }

    // ── Commit ──
    let mut cur: FxHashMap<NodeId, NodeId> = carried
        .iter()
        .map(|&p| (p, graph.nodes[p as usize].inputs[entry_slot]))
        .collect();
    let mut prev_ctrl = entry_pred;
    for trip in 0..trips {
        let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        let mut iter_clones = Vec::with_capacity(order.len());
        subst.insert(region, prev_ctrl);
        subst.insert(stay, prev_ctrl);
        for &p in &carried {
            subst.insert(p, cur[&p]);
        }
        for &c in &order {
            let (op, ty, volatile, inputs) = {
                let n = &graph.nodes[c as usize];
                (n.op.clone(), n.ty, n.volatile_access, n.inputs.clone())
            };
            let inputs: Vec<NodeId> = inputs
                .iter()
                .map(|i| subst.get(i).copied().unwrap_or(*i))
                .collect();
            // Only a transferring clone carries its original BCI: its own
            // `frame_snapshot` names the per-trip state installed below.
            let copy_pc = frame_nodes
                .contains(&c)
                .then(|| graph.nodes[c as usize].bytecode_pc)
                .flatten();
            let copy = graph.add(op, ty, inputs, copy_pc);
            if volatile {
                graph.set_volatile_access(copy);
            }
            subst.insert(c, copy);
            iter_clones.push(copy);
        }
        if let Some(plan) = frame_plan.as_ref() {
            super::install_copy_frames(graph, plan, &subst, &iter_clones, trip == 0);
        }
        prev_ctrl = subst.get(&back).copied().unwrap_or(back);
        let next: Vec<(NodeId, NodeId)> = carried
            .iter()
            .map(|&p| {
                let b = graph.nodes[p as usize].inputs[back_slot];
                (p, subst.get(&b).copied().unwrap_or(b))
            })
            .collect();
        for (p, v) in next {
            cur.insert(p, v);
        }
    }
    graph.replace_all_uses(exit, prev_ctrl);
    for &p in &carried {
        let fin = cur[&p];
        if fin != p {
            graph.replace_all_uses(p, fin);
        }
    }
    graph.kill(t);
    graph.kill(stay);
    graph.kill(exit);
    graph.kill(region);
    for &p in &carried {
        graph.kill(p);
    }
    for &c in order.iter().rev() {
        graph.kill(c);
    }
    UNROLL_STRANDED_BCIS.with(|s| s.borrow_mut().flat.extend(stranded));
    Ok(trips)
}

fn partial_unroll_node_allowed(n: &Node) -> bool {
    if n.op.is_control() {
        return matches!(n.op, Op::If | Op::Proj(_) | Op::Merge | Op::Region);
    }
    if n.is_volatile_access() {
        return false;
    }
    n.op.is_pure()
        || matches!(
            n.op,
            Op::Phi
                | Op::Load(_)
                | Op::ArrayLoad(_)
                | Op::ArrayLength
                | Op::CheckCast { .. }
                | Op::InstanceOf { .. }
                | Op::Guard { .. }
        )
        || matches!(
            n.op,
            Op::Unbox { op: uop, .. } if uop.is_load() && !uop.is_ffm_element_read()
        )
}

/// Partially unroll a small (`<= MAX_PARTIAL_BODY_NODES`), call-free,
/// allocation-free, store-free `RuntimeBound` (`i = init; i < n; i += s`)
/// diamond counted loop in `main/post` 4x (or 2x) form.
fn partial_unroll_cfg_one(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    back_ctrls: &[NodeId],
) -> Result<(NodeId, usize), &'static str> {
    if !cfg_unroll_enabled() || !super::main_post_unroll_enabled() {
        return Err("cfg partial unrolling disabled");
    }
    if graph.partially_unrolled_headers.contains(&region) {
        return Err("already partially unrolled");
    }
    let shape = analyze_cfg_loop(graph, region, entry_pred, back_ctrls)?;
    let CfgLoopShape {
        entry_slot,
        back_slot,
        body,
        t,
        stay,
        stay_is_true,
        carried,
        carried_set,
        clone,
        order,
        ..
    } = shape;
    if !stay_is_true {
        return Err("stay edge is not the true branch");
    }
    if clone.is_empty() || clone.len() > MAX_PARTIAL_BODY_NODES {
        return Err("body size outside partial unroll budget");
    }
    let anchors = crate::ir::exception_edge_anchors(graph);
    if anchors.contains(&region)
        || anchors.contains(&t)
        || anchors.contains(&stay)
        || clone.iter().any(|c| anchors.contains(c))
    {
        return Err("loop anchors a compiled exception edge");
    }
    let cond = graph
        .node_opt(t)
        .and_then(|n| n.input_opt(1))
        .ok_or("no test condition")?;
    let cn = graph.node_opt(cond).ok_or("no test condition")?;
    let Op::Cmp(cc) = cn.op else {
        return Err("the test is not a compare");
    };
    let [ca, cb] = *cn.inputs.as_slice() else {
        return Err("the test is not a compare");
    };
    let (iv_pos, iv, bound, stride) = carried
        .iter()
        .enumerate()
        .find_map(|(pos, &p)| {
            let pn = graph.node_opt(p)?;
            if pn.ty != IrType::Int {
                return None;
            }
            let bnd = if cc == CmpOp::Lt && ca == p {
                cb
            } else if cc == CmpOp::Gt && cb == p {
                ca
            } else {
                return None;
            };
            if bnd == NO_NODE
                || body.contains(&bnd)
                || clone.contains(&bnd)
                || carried_set.contains(&bnd)
                || graph.node_opt(bnd).is_none_or(|bn| bn.ty != IrType::Int)
            {
                return None;
            }
            let next = pn.input_opt(back_slot)?;
            let nn = graph.node_opt(next)?;
            let s = match (&nn.op, nn.inputs.as_slice()) {
                (Op::Add, [x, y]) if *x == p => const_i64(graph, *y),
                (Op::Add, [x, y]) if *y == p => const_i64(graph, *x),
                _ => None,
            }
            .filter(|&s| (1..=64).contains(&s))?;
            Some((pos, p, bnd, s))
        })
        .ok_or("not a runtime-bound i < n int counted loop")?;

    for &c in &clone {
        let n = graph.node_opt(c).ok_or("a body node is gone")?;
        if !partial_unroll_node_allowed(n) {
            return Err("body contains call, allocation, store, or unsupported op");
        }
    }

    let factor: usize = if clone.len() <= 32 { 4 } else { 2 };
    let d = (factor as i64 - 1) * stride;
    if i64::from(d as i32) != d {
        return Err("step displacement overflow");
    }

    let frame_nodes: Vec<NodeId> = clone
        .iter()
        .copied()
        .filter(|&c| {
            graph
                .node_opt(c)
                .is_some_and(|n| !n.op.is_control() && crate::ir_lower::can_deopt(graph, n))
        })
        .collect();
    let frame_plan: Option<Vec<(u32, SafepointSnapshot)>> = if frame_nodes.is_empty() {
        None
    } else {
        if !super::unroll_main_post_deopt_enabled() || !super::ir_per_copy_frames_enabled() {
            return Err("per-copy frames disabled for deopting diamond body");
        }
        for &c in &frame_nodes {
            let n = graph.node_opt(c).ok_or("a body node is gone")?;
            if n.bytecode_pc.is_none() {
                return Err("a deopting body node has no bytecode pc");
            }
            let ctrl_pinned = n
                .inputs
                .first()
                .copied()
                .is_some_and(|ctrl| ctrl == region || ctrl == stay || clone.contains(&ctrl));
            if !ctrl_pinned {
                return Err("a deopting body node is not control-pinned inside the loop");
            }
        }
        let mut variant = body.clone();
        variant.extend(&clone);
        variant.extend(&carried_set);
        let Ok(plan) = super::plan_copy_frames_in(graph, &clone, Some(&variant)) else {
            return Err("per-copy frames cannot safely describe the cloned body");
        };
        let stale = plan.iter().any(|(_, sp)| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&v| {
                    v != NO_NODE
                        && variant.contains(&v)
                        && !clone.contains(&v)
                        && !carried_set.contains(&v)
                })
        });
        if stale {
            return Err("a snapshot names a loop-variant node no copy renames");
        }
        Some(plan)
    };

    // ── Commit main/post transformation (graph edits below cannot fail) ──
    if let Some(plan) = frame_plan.as_ref() {
        let identity: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        super::install_copy_frames(graph, plan, &identity, &order, true);
    }

    let dc = graph.add(Op::Const(d), IrType::Int, vec![], None);
    let lim = graph.add(Op::Sub, IrType::Int, vec![bound, dc], None);
    let ok = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![lim, bound], None);
    let if_pre = graph.add(Op::If, IrType::Control, vec![entry_pred, ok], None);
    let into_main = graph.add(Op::Proj(0), IrType::Control, vec![if_pre], None);
    let skip_main = graph.add(Op::Proj(1), IrType::Control, vec![if_pre], None);

    let main = graph.add(Op::Merge, IrType::Control, vec![into_main], None);
    let main_phis: Vec<NodeId> = carried
        .iter()
        .map(|&p| {
            let (ty, init) = (
                graph.nodes[p as usize].ty,
                graph.nodes[p as usize].inputs[entry_slot],
            );
            graph.add(Op::Phi, ty, vec![main, init], None)
        })
        .collect();
    let iv_main = main_phis[iv_pos];
    let main_cond = graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv_main, lim], None);
    let main_if = graph.add(Op::If, IrType::Control, vec![main, main_cond], None);
    let main_stay = graph.add(Op::Proj(0), IrType::Control, vec![main_if], None);
    let main_exit = graph.add(Op::Proj(1), IrType::Control, vec![main_if], None);

    let back_vals: Vec<NodeId> = carried
        .iter()
        .map(|&p| graph.nodes[p as usize].inputs[back_slot])
        .collect();
    let mut cur: Vec<NodeId> = main_phis.clone();
    let mut prev_ctrl = main_stay;
    for k in 0..factor {
        let mut subst: FxHashMap<NodeId, NodeId> = FxHashMap::default();
        subst.insert(region, prev_ctrl);
        subst.insert(stay, prev_ctrl);
        for (&p, &v) in carried.iter().zip(cur.iter()) {
            subst.insert(p, v);
        }
        let mut iter_clones = Vec::with_capacity(order.len());
        for &node in &order {
            let (op, ty, pc, volatile) = {
                let nd = &graph.nodes[node as usize];
                (nd.op.clone(), nd.ty, nd.bytecode_pc, nd.volatile_access)
            };
            let inputs: Vec<NodeId> = graph.nodes[node as usize]
                .inputs
                .iter()
                .map(|i| subst.get(i).copied().unwrap_or(*i))
                .collect();
            let copy = graph.add(
                op,
                ty,
                inputs,
                if frame_plan.is_some() { pc } else { None },
            );
            if volatile {
                graph.set_volatile_access(copy);
            }
            if let Some(&cid) = graph.exact_if_nonnull.get(&node) {
                graph.exact_if_nonnull.insert(copy, cid);
            }
            if graph.byte_array_nodes.contains(&node) {
                graph.byte_array_nodes.insert(copy);
            }
            if graph.final_java_field_reads.contains(&node) {
                graph.final_java_field_reads.insert(copy);
            }
            if frame_plan.is_some() {
                if let Some(&decl) = graph.field_decl_class.get(&node) {
                    graph.field_decl_class.insert(copy, decl);
                }
                if let Some(&row) = graph.field_rows.get(&node) {
                    graph.field_rows.insert(copy, row);
                }
                if let Some(&row_pc) = graph.field_row_pcs.get(&node) {
                    graph.field_row_pcs.insert(copy, row_pc);
                }
            }
            subst.insert(node, copy);
            iter_clones.push(copy);
        }
        if let Some(plan) = frame_plan.as_ref() {
            super::install_copy_frames(graph, plan, &subst, &iter_clones, false);
        }
        prev_ctrl = subst.get(&shape.back).copied().unwrap_or(shape.back);
        cur = back_vals
            .iter()
            .map(|bv| subst.get(bv).copied().unwrap_or(*bv))
            .collect();
        let step = graph.add(Op::Const((k as i64 + 1) * stride), IrType::Int, vec![], None);
        cur[iv_pos] = graph.add(Op::Add, IrType::Int, vec![iv_main, step], None);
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
            let (ty, init) = (
                graph.nodes[p as usize].ty,
                graph.nodes[p as usize].inputs[entry_slot],
            );
            graph.add(Op::Phi, ty, vec![join, mp, init], None)
        })
        .collect();
    graph.set_input(region, entry_slot - 1, join);
    for (&p, &j) in carried.iter().zip(joined.iter()) {
        graph.set_input(p, entry_slot, j);
    }
    graph.partially_unrolled_headers.extend([region, main]);
    Ok((main, factor))
}

#[cfg(test)]
mod tests;
