// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Wave 7b (lane ir-opt-inline): a LATE trap-free pre-header for a loop that
//! only reads (`CRATONVM_JIT_IR_TRAP_FREE_PREHEADER`, default ON).
//!
//! # Why
//!
//! `for (i = 0; i < n; i++) x += s.charAt(i & 63)` over an invariant String
//! `s` keeps, after every earlier loop pass, `Guard(coder == 0)`,
//! `Guard(value != null)`, `ArrayLength(value)` and `Guard((i & 63) <
//! value.length)` inside the loop, in both modes: the real-JDK splice of
//! `String.charAt` -> `StringLatin1.charAt` -> `Preconditions.checkIndex`, and
//! the `--compatible` decode. The length predicates (`plant_length_predicates`)
//! run right after the loop rounds, BEFORE the late passes (the class
//! predicate, the field forward, the `charAt` read hoist) make `s.coder` and
//! `s.value` pre-header values, so those guards became invariant only after
//! every planter had looked; and no planter takes a constant-masked bounds
//! GUARD (`mask_predicate` plants for an `a[x & m]` ACCESS, not for the
//! `checkIndex` guard in front of it). Each trapping node left in the body is a
//! deopt point that pins its frame's values (the dead UTF-16 index math
//! `((i & 63) << 1) + 1` among them), and keeps the body off the main/post
//! unroller's pure route (`unroll_wide_pure`, `strip_mine`).
//!
//! # What
//!
//! For each single-entry loop whose body only reads (no store, call,
//! allocation, monitor or volatile access), on a guard the loop runs every
//! iteration (its control dominates every back edge):
//!
//! * `Guard(a op b)`, `a` and `b` loop-invariant: one `Guard{header}(a op b)`
//!   in the pre-header ([`crate::deopt::PredicateKind::Length`], the length
//!   predicates' kind for the same move);
//! * then `Guard(x & m < len)` (or `len > x & m`), `m` a constant in
//!   `0..=i32::MAX`, `len` the `ArrayLength` of an invariant array `a`
//!   (possibly `len >> s` with `s` zero or proven zero by a pre-header
//!   `Guard(s == 0)`, the UTF-16-aware `value.length >> coder`): the
//!   `mask_predicate` guard `Guard{header}(m < a.length)` in the pre-header
//!   ([`crate::deopt::PredicateKind::Mask`]), which `ir_check_elim` and
//!   `mask_predicate::mask_guard_proves_access` already read;
//!
//! then, from the facts the pre-header guards state, an in-body `If` or
//! `Guard` on the same compare folds (`If(coder == 0)`: the UTF-16 arm is
//! pruned by `prune_constant_ifs`), and an in-body `ArrayLength(a)` of an array
//! the pre-header already reads becomes that read.
//!
//! # Why it is sound
//!
//! Every guard planted here deopts to the LOOP ENTRY with the loop-entry frame
//! (`loop_entry_frame`: the header snapshot with each header φ at its entry
//! value), exactly the discipline of `install_range_predicates`: nothing of the
//! loop has run, the interpreter runs the loop itself and raises what the
//! bytecode raises where it raises it. A guard's condition is computed from
//! values defined before the loop (an invariant compare) or is a stronger
//! statement than every per-iteration one (`x & m <= m < a.length`), so a
//! passing pre-header guard implies every in-body one, and a failing one costs
//! a deopt, never a wrong result. A header whose predicate keeps failing is
//! withdrawn by the de-spec registry (`predicate_withdrawn` for the planter's
//! kind), after which the in-body guards stay. A shift proven zero is proven by
//! a guard ALREADY in the pre-header when the bounds guard is decided. The
//! pre-header dominates the single-entry body, so a fact it proves holds at
//! every in-body node; an in-body guard is only ever folded to TRUE (a guard
//! folded to false would be a site trap). An array's length never changes, so
//! an in-body length read of an array the pre-header read is the same value.
//!
//! Not on the optimizing OSR route or an OSR-door graph unless every entry of
//! the loop passes its pre-header (`loop_entered_only_through_its_pre_header`,
//! the late invariant hoist's rule).

use super::{
    back_edges_dominated_by, build_users, is_loop_invariant, loop_body_with,
    loop_entered_only_through_its_pre_header, loop_entry_frame, loop_entry_memory, loop_headers,
    orphaned_predicate_frames, spliced_loop_entered_only_through_its_pre_header,
    tag_predicate_guards, FxHashSet,
};
use crate::deopt::PredicateKind;
use crate::ir::{CmpOp, Graph, IrType, Node, NodeId, Op, SafepointSnapshot, NO_NODE};

/// `CRATONVM_JIT_IR_TRAP_FREE_PREHEADER` (wave 7b, lane ir-opt-inline; perf,
/// **default ON**, `=0` kills). Read once per optimize; no `static`.
pub(super) fn trap_free_preheader_enabled() -> bool {
    true
}

/// At most this many guards one loop's pre-header takes from its body.
const MAX_HOISTS_PER_LOOP: usize = 24;

/// What one run of [`plant_trap_free_preheaders`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PreheaderCensus {
    /// In-body invariant guards moved to a pre-header.
    pub(super) invariant: usize,
    /// In-body constant-masked bounds guards answered by a pre-header mask
    /// guard (planted here or already there).
    pub(super) masked: usize,
    /// In-body `If` / `Guard` conditions folded from a pre-header fact.
    pub(super) folded: usize,
    /// In-body `ArrayLength`s replaced by the pre-header's read.
    pub(super) lengths: usize,
    /// In-body invariant `final` field loads (`String.value` / `String.coder`)
    /// hoisted to the pre-header.
    pub(super) loads: usize,
}

impl PreheaderCensus {
    /// Did the run change the graph?
    pub(super) fn changed(&self) -> bool {
        self.invariant + self.masked + self.folded + self.lengths + self.loads > 0
    }

    fn add(&mut self, other: PreheaderCensus) {
        self.invariant += other.invariant;
        self.masked += other.masked;
        self.folded += other.folded;
        self.lengths += other.lengths;
        self.loads += other.loads;
    }
}

/// Does `body` only read: no node that writes memory, calls, allocates, locks
/// or is a volatile access? Guards, loads, element and length reads, the
/// `--compatible` `charAt` decode and fences are reads.
pub(super) fn body_only_reads(graph: &Graph, body: &FxHashSet<NodeId>) -> bool {
    body.iter().all(|&id| {
        let Some(n) = graph.node_opt(id) else {
            return true;
        };
        if n.is_volatile_access() {
            return false;
        }
        match &n.op {
            Op::Call { .. }
            | Op::IndyBridge { .. }
            | Op::Store(_)
            | Op::ArrayStore(_)
            | Op::StoreStatic { .. }
            | Op::MonitorEnter
            | Op::MonitorExit
            | Op::New { .. }
            | Op::NewArray { .. }
            | Op::NewCp { .. }
            | Op::MultiNewArray { .. } => false,
            Op::Phi
            | Op::Dead
            | Op::OsrMemory
            | Op::Guard { .. }
            | Op::Load(_)
            | Op::ArrayLoad(_)
            | Op::ArrayLength
            | Op::StrCharDecode
            | Op::KeepAlive
            | Op::ClassInitTest { .. }
            | Op::InstanceOf { .. } => true,
            Op::LoadStatic {
                is_volatile: false,
                ..
            } => super::redundant_loads_pass::is_direct_static_read(graph, n),
            op => {
                op.is_control()
                    || (!crate::ir::memory_shape_of(op).may_write()
                        && !super::licm_hoist_barrier(op))
            }
        }
    })
}

/// The two inputs of a `Cmp`, with its operator.
fn cmp_parts(n: &Node) -> Option<(CmpOp, NodeId, NodeId)> {
    match (&n.op, n.inputs.as_slice()) {
        (Op::Cmp(op), &[a, b]) => Some((*op, a, b)),
        _ => None,
    }
}

/// Is `id` the `int` constant 0?
fn is_int_zero(graph: &Graph, id: NodeId) -> bool {
    graph
        .node_opt(id)
        .is_some_and(|n| n.ty == IrType::Int && n.op == Op::Const(0))
}

/// The array `len` is the length of: `ArrayLength(a)`, or `ArrayLength(a) >>
/// s` / `>>> s` with `s` the constant 0 or a node in `zero` (proven 0 at the
/// loop entry).
fn length_base(graph: &Graph, len: NodeId, zero: &FxHashSet<NodeId>) -> Option<NodeId> {
    let n = graph.node_opt(len)?;
    match &n.op {
        Op::ArrayLength => n.input_opt(2),
        Op::Shr | Op::UShr => {
            let s = n.input_opt(1)?;
            if !zero.contains(&s) && !is_int_zero(graph, s) {
                return None;
            }
            let inner = graph.node_opt(n.input_opt(0)?)?;
            (inner.op == Op::ArrayLength)
                .then(|| inner.input_opt(2))
                .flatten()
        }
        _ => None,
    }
}

/// The length read under `len` (itself, or the shifted one).
fn length_read(graph: &Graph, len: NodeId) -> Option<&Node> {
    let n = graph.node_opt(len)?;
    match &n.op {
        Op::ArrayLength => Some(n),
        Op::Shr | Op::UShr => graph
            .node_opt(n.input_opt(0)?)
            .filter(|inner| inner.op == Op::ArrayLength),
        _ => None,
    }
}

/// `(m, len)` when `cond` is `x & m < len` or `len > x & m`
/// (`ir_check_elim::const_mask_of`).
fn masked_bound(graph: &Graph, cond: &Node) -> Option<(i64, NodeId)> {
    let (idx, len) = match cmp_parts(cond)? {
        (CmpOp::Lt, idx, len) => (idx, len),
        (CmpOp::Gt, len, idx) => (idx, len),
        _ => return None,
    };
    let m = crate::ir_check_elim::const_mask_of(graph, idx)?;
    (0..=i64::from(i32::MAX)).contains(&m).then_some((m, len))
}

/// The value `v == 0` / `0 == v` proves zero.
fn proves_zero(graph: &Graph, cond: &Node) -> Option<NodeId> {
    let (CmpOp::Eq, a, b) = cmp_parts(cond)? else {
        return None;
    };
    match (is_int_zero(graph, a), is_int_zero(graph, b)) {
        (false, true) => Some(a),
        (true, false) => Some(b),
        _ => None,
    }
}

/// The live guards anchored on `entry_pred` with their condition nodes.
fn entry_guards(graph: &Graph, entry_pred: NodeId) -> Vec<(NodeId, &Node)> {
    graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.op, Op::Guard { .. }) && n.input_opt(0) == Some(entry_pred))
        .filter_map(|(id, n)| Some((id as NodeId, graph.node_opt(n.input_opt(1)?)?)))
        .collect()
}

/// The values the pre-header guards prove zero.
fn entry_zeros(graph: &Graph, entry_pred: NodeId) -> FxHashSet<NodeId> {
    entry_guards(graph, entry_pred)
        .into_iter()
        .filter_map(|(_, c)| proves_zero(graph, c))
        .collect()
}

fn is_method_entry_ctrl(graph: &Graph, c: NodeId) -> bool {
    c == graph.entry
        || graph
            .node_opt(c)
            .is_some_and(|cn| cn.op == Op::Proj(0) && cn.input_opt(0) == Some(graph.entry))
}

fn find_mask_guard(
    graph: &Graph,
    entry_pred: NodeId,
    arr: NodeId,
    m: i64,
    include_dom: bool,
) -> Option<NodeId> {
    let ctrl_ok = |gc: NodeId| {
        gc == entry_pred
            || (include_dom
                && (is_method_entry_ctrl(graph, gc)
                    || super::control_dominates(graph, gc, entry_pred)))
    };
    graph.nodes.iter().enumerate().find_map(|(id, n)| {
        if !matches!(n.op, Op::Guard { .. }) || !n.input_opt(0).is_some_and(ctrl_ok) {
            return None;
        }
        let c = graph.node_opt(n.input_opt(1)?)?;
        let (CmpOp::Lt, k, len) = cmp_parts(c)? else {
            return None;
        };
        let kn = graph.node_opt(k)?;
        let Op::Const(kv) = kn.op else {
            return None;
        };
        let ln = graph.node_opt(len)?;
        (kn.ty == IrType::Int
            && kv >= m
            && ln.op == Op::ArrayLength
            && ln.input_opt(0).is_some_and(ctrl_ok)
            && ln.input_opt(2) == Some(arr))
        .then_some(id as NodeId)
    })
}

/// The live pre-header guard on `entry_pred` stating `k < bound` with `k >= m`.
fn entry_invariant_mask_guard(
    graph: &Graph,
    entry_pred: NodeId,
    bound: NodeId,
    m: i64,
) -> Option<NodeId> {
    entry_guards(graph, entry_pred)
        .into_iter()
        .find_map(|(id, c)| {
            let (k, b) = match cmp_parts(c)? {
                (CmpOp::Lt, k, b) => (k, b),
                (CmpOp::Gt, b, k) => (k, b),
                _ => return None,
            };
            let kn = graph.node_opt(k)?;
            let Op::Const(kv) = kn.op else {
                return None;
            };
            (b == bound && kn.ty == IrType::Int && i64::from(kv as i32) >= m).then_some(id)
        })
}

/// The live pre-header mask guard on `entry_pred` covering `arr` up to at
/// least `m`, its `ArrayLength` anchored there too (the `mask_predicate`
/// shape).
pub(super) fn entry_mask_guard(graph: &Graph, entry_pred: NodeId, arr: NodeId, m: i64) -> Option<NodeId> {
    find_mask_guard(graph, entry_pred, arr, m, false)
}

/// Like [`entry_mask_guard`], also accepting guards and length reads on
/// controls dominating `entry_pred`.
pub(super) fn dominating_mask_guard(
    graph: &Graph,
    entry_pred: NodeId,
    arr: NodeId,
    m: i64,
) -> Option<NodeId> {
    find_mask_guard(graph, entry_pred, arr, m, true)
}

/// The pre-header `ArrayLength(arr)` anchored on (or dominating) `entry_pred`, if any.
fn entry_length_of(graph: &Graph, entry_pred: NodeId, arr: NodeId) -> Option<NodeId> {
    graph.nodes.iter().enumerate().find_map(|(id, n)| {
        (n.op == Op::ArrayLength
            && n.input_opt(0).is_some_and(|c| {
                c == entry_pred
                    || is_method_entry_ctrl(graph, c)
                    || super::control_dominates(graph, c, entry_pred)
            })
            && n.input_opt(2) == Some(arr))
        .then_some(id as NodeId)
    })
}

/// The `Cmp` facts the live guards anchored on `entry_pred` state:
/// `(op, a, b)` holds at every node of the loop the pre-header enters.
fn entry_facts(graph: &Graph, entry_pred: NodeId) -> Vec<(CmpOp, NodeId, NodeId)> {
    entry_guards(graph, entry_pred)
        .into_iter()
        .filter_map(|(_, c)| cmp_parts(c))
        .collect()
}

/// Does a fact decide `cond` (`Some(true)` / `Some(false)`)?
fn decided_by(facts: &[(CmpOp, NodeId, NodeId)], cond: &Node) -> Option<bool> {
    let (cop, ca, cb) = cmp_parts(cond)?;
    facts.iter().find_map(|&(op, a, b)| {
        let same =
            (ca, cb) == (a, b) || (matches!(op, CmpOp::Eq | CmpOp::Ne) && (ca, cb) == (b, a));
        if !same {
            None
        } else if cop == op {
            Some(true)
        } else if cop == op.negate() {
            Some(false)
        } else {
            None
        }
    })
}

/// Plant the pre-header the module notes describe in every loop that takes
/// one. `despec` / `method_key` withdraw a header per planter kind;
/// `osr_route` is `OptimizeContext::osr_route`.
pub(super) fn plant_trap_free_preheaders(
    graph: &mut Graph,
    despec: &crate::deopt::DespecRegistry,
    method_key: &str,
    osr_route: bool,
) -> PreheaderCensus {
    let mut census = PreheaderCensus::default();
    if !trap_free_preheader_enabled() || graph.safepoints.is_empty() {
        return census;
    }
    let mut left_frames: Vec<u32> = Vec::new();
    for (region, entry_pred, back_ctrls) in loop_headers(graph) {
        if entry_pred == NO_NODE
            || !matches!(
                graph.node_opt(region).map(|n| &n.op),
                Some(Op::Region | Op::Merge)
            )
        {
            continue;
        }
        let site = LoopSite {
            region,
            entry_pred,
            back_ctrls: &back_ctrls,
        };
        let is_osr = osr_route || graph.osr_compile;
        census.add(plant_one(
            graph,
            despec,
            method_key,
            is_osr,
            site,
            &mut left_frames,
        ));
    }
    clean_orphaned_frames(graph, &left_frames);
    census
}

pub(super) fn clean_orphaned_frames(graph: &mut Graph, left_frames: &[u32]) {
    if !left_frames.is_empty() {
        let orphans = orphaned_predicate_frames(graph, left_frames);
        if !orphans.is_empty() {
            let mut keep = vec![true; graph.safepoints.len()];
            for o in orphans {
                if let Some(k) = keep.get_mut(o) {
                    *k = false;
                }
            }
            let _ = graph.retain_safepoints(&keep);
        }
    }
}

/// One loop, as `loop_headers` names it.
#[derive(Clone, Copy)]
struct LoopSite<'a> {
    region: NodeId,
    entry_pred: NodeId,
    back_ctrls: &'a [NodeId],
}

/// The loop-entry snapshot this loop's planted nodes name, pushed on first
/// use.
fn entry_snapshot(graph: &mut Graph, si: &mut Option<u32>, frame: &SafepointSnapshot) -> u32 {
    if let Some(idx) = *si {
        return idx;
    }
    graph.push_safepoint(frame.clone());
    // Cast: a snapshot index fits the node field's `u32`, as every planter's.
    let idx = (graph.safepoints.len() - 1) as u32;
    *si = Some(idx);
    idx
}

/// Kill `old` (an in-body guard or length read) in favour of `new`, keeping
/// its frame for the orphan sweep.
fn retire_to(graph: &mut Graph, old: NodeId, new: NodeId, left_frames: &mut Vec<u32>) {
    if let Some(fs) = graph.node_opt(old).and_then(|n| n.frame_snapshot) {
        left_frames.push(fs);
    }
    graph.replace_all_uses(old, new);
    graph.kill(old);
}

/// Is `id` a value defined before the loop of `region` / `body`?
fn invariant_in(graph: &Graph, id: NodeId, region: NodeId, body: &FxHashSet<NodeId>) -> bool {
    !body.contains(&id) && is_loop_invariant(graph, id, region, body)
}

fn plant_one(
    graph: &mut Graph,
    despec: &crate::deopt::DespecRegistry,
    method_key: &str,
    is_osr: bool,
    site: LoopSite<'_>,
    left_frames: &mut Vec<u32>,
) -> PreheaderCensus {
    use crate::deopt::{predicate_withdrawn, PredicateKind};
    let LoopSite {
        region,
        entry_pred,
        back_ctrls,
    } = site;
    let mut census = PreheaderCensus::default();
    let mut users = build_users(graph);
    let mut body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
    if is_osr
        && !loop_entered_only_through_its_pre_header(graph, region, entry_pred, &body)
        && !spliced_loop_entered_only_through_its_pre_header(graph, region, &body)
    {
        return census;
    }
    let only_reads = body_only_reads(graph, &body)
        || w7_opcost_preheader::body_only_reads_with_unbox(graph, &body);
    let Some(header_bci) = graph.node_opt(region).and_then(|r| r.bytecode_pc) else {
        return census;
    };
    let Ok(bci32) = u32::try_from(header_bci) else {
        return census;
    };
    let invariant_ok = !predicate_withdrawn(despec, method_key, bci32, PredicateKind::Length);
    let mask_ok = !predicate_withdrawn(despec, method_key, bci32, PredicateKind::Mask);
    let class_ok = !predicate_withdrawn(despec, method_key, bci32, PredicateKind::Class);
    if !invariant_ok && !mask_ok && !class_ok {
        return census;
    }
    let Some(entry_slot) = graph
        .node_opt(region)
        .and_then(|r| r.inputs.iter().position(|&p| p == entry_pred))
        .map(|p| p + 1)
    else {
        return census;
    };
    let Some((hb, frame)) = loop_entry_frame(graph, region, entry_slot, &body) else {
        return census;
    };
    let mut si: Option<u32> = None;
    let mut hoisted = 0usize;
    if invariant_ok {
        let loop_clean_for_class_init = !body.iter().any(|&bid| {
            graph.node_opt(bid).is_some_and(|bn| {
                bn.is_volatile_access()
                    || matches!(
                        bn.op,
                        Op::Call { .. }
                            | Op::IndyBridge { .. }
                            | Op::LoadStatic { .. }
                            | Op::StoreStatic { .. }
                            | Op::MonitorEnter
                            | Op::MonitorExit
                            | Op::Throw
                    )
            })
        });
        if loop_clean_for_class_init {
            let mut header_cits: Vec<NodeId> = body
                .iter()
                .copied()
                .filter(|&id| {
                    graph.node_opt(id).is_some_and(|g| {
                        matches!(g.op, Op::Guard { .. }) && g.inputs.as_slice().first() == Some(&region)
                    })
                })
                .collect();
            header_cits.sort_unstable();
            for gid in header_cits {
                if hoisted >= MAX_HOISTS_PER_LOOP {
                    break;
                }
                let Some(cond_id) = graph.node_opt(gid).and_then(|g| g.input_opt(1)) else {
                    continue;
                };
                if let Some(Op::ClassInitTest {
                    state_addr,
                    initialized,
                }) = graph.node_opt(cond_id).map(|c| c.op.clone())
                {
                    let idx = entry_snapshot(graph, &mut si, &frame);
                    let cit = graph.add(
                        Op::ClassInitTest {
                            state_addr,
                            initialized,
                        },
                        IrType::Int,
                        vec![entry_pred],
                        None,
                    );
                    let ng = graph.add(
                        Op::Guard { bci: hb },
                        IrType::Void,
                        vec![entry_pred, cit],
                        Some(hb),
                    );
                    if !graph.set_node_frame_snapshot(ng, idx) {
                        graph.kill(ng);
                        graph.kill(cit);
                    } else {
                        retire_to(graph, gid, ng, left_frames);
                        let cond_has_users = graph.nodes.iter().any(|n| {
                            n.op != Op::Dead && n.inputs.contains(&cond_id)
                        });
                        if !cond_has_users {
                            graph.kill(cond_id);
                        }
                        census.invariant += 1;
                        hoisted += 1;
                    }
                }
            }
        }
    }
    let entry_mem =
        w7_opcost_preheader::entry_memory_or_fallback(graph, region, entry_pred, &body);
    if only_reads && !is_osr && mask_ok {
        let hoisted_loads = hoist_invariant_final_array_loads_with_frame(
            graph,
            region,
            entry_pred,
            entry_mem,
            Some((hb, &frame, &mut si)),
            &users,
            &body,
        );
        if hoisted_loads > 0 {
            census.loads += hoisted_loads;
            users = build_users(graph);
            body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        }
    }
    if !is_osr && (invariant_ok || mask_ok) {
        let moved = hoist_invariant_final_loads(
            graph,
            region,
            entry_pred,
            entry_mem,
            hb,
            &frame,
            &mut si,
            &users,
            &body,
            left_frames,
        );
        if moved > 0 {
            census.loads += moved;
            users = build_users(graph);
            body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        }
    }
    let has_str_charat = body.iter().any(|&id| {
        graph
            .node_opt(id)
            .is_some_and(|n| n.op == Op::StrCharDecode && n.inputs.len() == 5)
    });
    if has_str_charat && invariant_ok && mask_ok && !super::header_is_spliced(graph, region) {
        let snap = entry_snapshot(graph, &mut si, &frame);
        let mut charat_replaced = 0usize;
        let charat_planted = super::charat_trap::hoist_invariant_string_charat(
            graph,
            region,
            entry_pred,
            back_ctrls,
            entry_mem,
            hb,
            snap,
            false,
            left_frames,
            &mut charat_replaced,
        );
        if charat_planted > 0 || charat_replaced > 0 {
            census.masked += charat_planted;
            census.lengths += charat_replaced;
            users = build_users(graph);
            body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        }
    }
    // JIT round 20 wave 5 (`R20FuzzLicm1`): a division's zero guard stays at
    // its division's bci unless the guard token orders the division after it.
    let token_edges = crate::ir::guard_token_edges_enabled();
    let division_bcis: FxHashSet<usize> = graph
        .nodes
        .iter()
        .filter(|n| matches!(n.op, Op::Div | Op::Rem))
        .filter_map(|n| n.bytecode_pc)
        .collect();
    // nio21 wave 6 L2: no pre-header length test of an array an
    // exception-edge anchor of the body indexes.
    let anchors = crate::ir::exception_edge_anchors(graph);
    let anchor_arrays =
        crate::ir::exception_edge_anchor_arrays(graph, &anchors, &|id: NodeId| body.contains(&id));

    // Which guards run every iteration, decided before the first edit: the
    // dominance answer reads a users map that must match the arena.
    let mut every_iteration: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| {
            let Some(g) = graph.node_opt(id) else {
                return false;
            };
            let Op::Guard { bci } = g.op else {
                return false;
            };
            // Exactly `[ctrl, cond]`: a guard carrying another guard's token
            // is ordered after it, and stays.
            let &[gctrl, _] = g.inputs.as_slice() else {
                return false;
            };
            !(division_bcis.contains(&bci) && !token_edges)
                && (gctrl == region || back_edges_dominated_by(graph, &users, gctrl, back_ctrls))
        })
        .collect();
    every_iteration.sort_unstable();
    let live_cond = |graph: &Graph, gid: NodeId| -> Option<NodeId> {
        graph
            .node_opt(gid)
            .filter(|g| matches!(g.op, Op::Guard { .. }))
            .and_then(|g| g.input_opt(1))
    };

    // Phase 0b: hoist invariant `Guard(ExactClassIs(recv))` and any newly exposed
    // invariant loads BEFORE Phase 1 so subsequent `!= null` guards hoist too.
    let exact_hoisted = if class_ok {
        let before_exact = graph.nodes.len();
        let n = w7_opcost_preheader::hoist_invariant_exact_class_guards(
            graph,
            region,
            entry_pred,
            &body,
            &users,
            &every_iteration,
            only_reads,
            &frame,
            &mut si,
            left_frames,
        );
        tag_predicate_guards(graph, before_exact, PredicateKind::Class);
        n
    } else {
        0
    };
    if exact_hoisted > 0 {
        hoisted += exact_hoisted;
        census.invariant += exact_hoisted;
        users = build_users(graph);
        body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        if only_reads && !is_osr && mask_ok {
            let loads_after = hoist_invariant_final_array_loads_with_frame(
                graph,
                region,
                entry_pred,
                entry_mem,
                Some((hb, &frame, &mut si)),
                &users,
                &body,
            );
            if loads_after > 0 {
                hoisted += loads_after;
                census.loads += loads_after;
                users = build_users(graph);
                body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
            }
        }
    }
    let hoisted_exact_class = if invariant_ok || class_ok {
        hoist_invariant_class_guards(
            graph,
            region,
            entry_pred,
            entry_mem,
            hb,
            &frame,
            &mut si,
            &every_iteration,
            &body,
            left_frames,
            &mut hoisted,
            &mut census,
        )
    } else {
        false
    };
    if hoisted_exact_class && !is_osr && (invariant_ok || mask_ok) {
        users = build_users(graph);
        body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        let moved = hoist_invariant_final_loads(
            graph,
            region,
            entry_pred,
            entry_mem,
            hb,
            &frame,
            &mut si,
            &users,
            &body,
            left_frames,
        );
        if moved > 0 {
            census.loads += moved;
            users = build_users(graph);
            body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
        }
    }

    // Phase 1: invariant compares.
    if only_reads && invariant_ok {
        hoist_invariant_guards_phase1(
            graph,
            region,
            entry_pred,
            hb,
            &frame,
            &mut si,
            &every_iteration,
            &body,
            left_frames,
            &mut hoisted,
            &mut census,
        );
        if !is_osr && mask_ok && census.invariant > 0 {
            let users_now = build_users(graph);
            let hoisted_loads = hoist_invariant_final_array_loads_with_frame(
                graph,
                region,
                entry_pred,
                entry_mem,
                Some((hb, &frame, &mut si)),
                &users_now,
                &body,
            );
            if hoisted_loads > 0 {
                census.loads += hoisted_loads;
                users = build_users(graph);
                body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
                hoist_invariant_guards_phase1(
                    graph,
                    region,
                    entry_pred,
                    hb,
                    &frame,
                    &mut si,
                    &every_iteration,
                    &body,
                    left_frames,
                    &mut hoisted,
                    &mut census,
                );
            }
        }
        // Speculative `coder == 0` guard for invariant `String.coder` feeds of
        // `Op::StrCharDecode` so Phase 2 can match `ArrayLength(value) >> coder`
        // and the body decode lowers branchless. Withdrawn via `PredicateKind::Length`.
        hoisted += plant_str_char_decode_zero_coder_guards(
            graph,
            region,
            entry_pred,
            hb,
            &frame,
            &mut si,
            &body,
            MAX_HOISTS_PER_LOOP.saturating_sub(hoisted),
            &mut census,
        );
    }

    // Phase 2: constant-masked bounds, a shift proven zero only by a guard
    // that is in the pre-header now.
    if mask_ok {
        let before_mask = graph.nodes.len();
        let masked_planted = w7_opcost_preheader::plant_masked_array_load_preheader_guards(
            graph,
            region,
            entry_pred,
            entry_mem,
            &body,
            &users,
            back_ctrls,
            only_reads,
            &anchor_arrays,
            &frame,
            &mut si,
        );
        tag_predicate_guards(graph, before_mask, PredicateKind::Mask);
        hoisted += masked_planted;
        census.masked += masked_planted;
        if only_reads {
            let zero = entry_zeros(graph, entry_pred);
            for &gid in &every_iteration {
            if hoisted >= MAX_HOISTS_PER_LOOP {
                break;
            }
            let Some(c) = live_cond(graph, gid).and_then(|c| graph.node_opt(c)) else {
                continue;
            };
            let Some((m, len)) = masked_bound(graph, c) else {
                continue;
            };
            let Some(arr) = length_base(graph, len, &zero) else {
                if invariant_ok
                    && invariant_in(graph, len, region, &body)
                    && graph.node_opt(len).is_some_and(|ln| ln.ty == IrType::Int)
                {
                    let ng = match entry_invariant_mask_guard(graph, entry_pred, len, m) {
                        Some(existing) => existing,
                        None => {
                            let idx = entry_snapshot(graph, &mut si, &frame);
                            let before = graph.nodes.len();
                            let k = graph.add(Op::Const(m), IrType::Int, vec![], None);
                            let cmp =
                                graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k, len], Some(hb));
                            let ng = graph.add(
                                Op::Guard { bci: hb },
                                IrType::Void,
                                vec![entry_pred, cmp],
                                Some(hb),
                            );
                            if !graph.set_node_frame_snapshot(ng, idx) {
                                graph.kill(ng);
                                graph.kill(cmp);
                                graph.kill(k);
                                continue;
                            }
                            tag_predicate_guards(graph, before, PredicateKind::Length);
                            ng
                        }
                    };
                    retire_to(graph, gid, ng, left_frames);
                    census.masked += 1;
                    hoisted += 1;
                } else if invariant_ok && {
                    let before_bound = graph.nodes.len();
                    let moved = w7_opcost_preheader::hoist_invariant_int_masked_bound(
                        graph,
                        gid,
                        region,
                        entry_pred,
                        &body,
                        &frame,
                        &mut si,
                        left_frames,
                    );
                    if moved {
                        tag_predicate_guards(graph, before_bound, PredicateKind::Length);
                    }
                    moved
                } {
                    hoisted += 1;
                    census.masked += 1;
                }
                continue;
            };
            let admitted = graph.node_opt(arr).is_some_and(|an| {
                an.ty == IrType::Ref
                    && !matches!(an.op, Op::NewArray { .. } | Op::MultiNewArray { .. })
            }) && invariant_in(graph, arr, region, &body)
                && !anchor_arrays.contains(&arr);
            if !admitted {
                continue;
            }
            // The memory the in-body length read reads when it is outside the
            // body: the fallback for a loop with no memory φ.
            let read_mem = length_read(graph, len)
                .and_then(|n| n.input_opt(1))
                .filter(|m| !body.contains(m));
            let ng = match entry_mask_guard(graph, entry_pred, arr, m) {
                Some(existing) => existing,
                None => {
                    let Some(mem) = entry_mem.or(read_mem) else {
                        continue;
                    };
                    let idx = entry_snapshot(graph, &mut si, &frame);
                    let before = graph.nodes.len();
                    let pre_len_existing = entry_length_of(graph, entry_pred, arr);
                    let pre_len = pre_len_existing.unwrap_or_else(|| {
                        graph.add(
                            Op::ArrayLength,
                            IrType::Int,
                            vec![entry_pred, mem, arr],
                            Some(hb),
                        )
                    });
                    let k = graph.add(Op::Const(m), IrType::Int, vec![], None);
                    let cmp =
                        graph.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k, pre_len], Some(hb));
                    let ng = graph.add(
                        Op::Guard { bci: hb },
                        IrType::Void,
                        vec![entry_pred, cmp],
                        Some(hb),
                    );
                    if !(pre_len_existing.is_some()
                        || graph.set_node_frame_snapshot(pre_len, idx))
                        || !graph.set_node_frame_snapshot(ng, idx)
                    {
                        graph.kill(ng);
                        graph.kill(cmp);
                        if pre_len_existing.is_none() {
                            graph.kill(pre_len);
                        }
                        continue;
                    }
                    tag_predicate_guards(graph, before, PredicateKind::Mask);
                    ng
                }
            };
            retire_to(graph, gid, ng, left_frames);
            census.masked += 1;
            hoisted += 1;
        }
        }
    }

    if only_reads && invariant_ok {
        let if_hoists = hoist_invariant_exit_ifs(
            graph, region, entry_pred, entry_mem, hb, &frame, &mut si, &users, back_ctrls, &body,
        );
        census.invariant += if_hoists;
    }
    census.folded = fold_body_tests(graph, entry_pred, &body, &anchors);
    if only_reads {
        census.folded += specialize_body_zero_shifts_and_decodes(graph, entry_pred, &body);
        census.lengths += reuse_entry_lengths(graph, region, entry_pred, &body, left_frames);
        if !is_osr && mask_ok && invariant_ok {
            let arr_lens = w7_opcost_preheader::hoist_invariant_array_lengths(
                graph,
                region,
                entry_pred,
                entry_mem,
                hb,
                &body,
                &frame,
                &mut si,
                left_frames,
            );
            if arr_lens > 0 {
                hoisted += arr_lens;
                census.lengths += arr_lens;
                users = build_users(graph);
                body = loop_body_with(graph, &users, region, entry_pred, back_ctrls);
                hoist_invariant_guards_phase1(
                    graph,
                    region,
                    entry_pred,
                    hb,
                    &frame,
                    &mut si,
                    &every_iteration,
                    &body,
                    left_frames,
                    &mut hoisted,
                    &mut census,
                );
            }
        }
    }
    census
}

/// Does `cond` test `(x & m) >= 0` (or equivalent) for a non-negative constant
/// mask `m` (`0..=i32::MAX`), which holds for every `int` `x`?
fn masked_nonneg_cond(graph: &Graph, cond: &Node) -> bool {
    let (op, a, b) = match cmp_parts(cond) {
        Some(parts) => parts,
        None => return false,
    };
    let is_const = |id: NodeId, want: i64| {
        graph
            .node_opt(id)
            .is_some_and(|n| n.ty == IrType::Int && matches!(n.op, Op::Const(v) if i64::from(v as i32) == want))
    };
    let idx = match op {
        CmpOp::Ge if is_const(b, 0) => a,
        CmpOp::Le if is_const(a, 0) => b,
        CmpOp::Gt if is_const(b, -1) => a,
        CmpOp::Lt if is_const(a, -1) => b,
        _ => return false,
    };
    crate::ir_check_elim::const_mask_of(graph, idx).is_some()
}

/// Fold the in-body `If` / `Guard` tests the pre-header's facts decide; a
/// guard only to TRUE. Returns how many conditions were folded.
fn fold_body_tests(
    graph: &mut Graph,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
    anchors: &std::collections::HashSet<NodeId>,
) -> usize {
    let facts = entry_facts(graph, entry_pred);
    let mut tests: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| {
            graph
                .node_opt(id)
                .is_some_and(|n| matches!(n.op, Op::If | Op::Guard { .. }) && n.inputs.len() >= 2)
        })
        .collect();
    tests.sort_unstable();
    let mut folded = 0usize;
    let mut one: Option<NodeId> = None;
    let mut nil: Option<NodeId> = None;
    for id in tests {
        let Some(n) = graph.node_opt(id) else {
            continue;
        };
        let is_guard = matches!(n.op, Op::Guard { .. });
        if is_guard && anchors.contains(&id) {
            continue;
        }
        let ctrl = n.inputs[0];
        let holds = graph.node_opt(n.inputs[1]).and_then(|c| {
            decided_by(&facts, c).or_else(|| (is_guard && masked_nonneg_cond(graph, c)).then_some(true))
        });
        let Some(holds) = holds else {
            continue;
        };
        if is_guard && !holds {
            continue;
        }
        let k = if holds {
            *one.get_or_insert_with(|| graph.add(Op::Const(1), IrType::Int, vec![], None))
        } else {
            *nil.get_or_insert_with(|| graph.add(Op::Const(0), IrType::Int, vec![], None))
        };
        if graph.set_input(id, 1, k) {
            folded += 1;
            if !is_guard {
                collapse_folded_if(graph, id, ctrl, holds);
            }
        }
    }
    folded
}

/// Collapse a folded `If(ctrl, Const(holds))` when its dead projection only
/// reaches `Merge` nodes without `Phi`s, exposing the surviving arm's nodes
/// directly under `ctrl` for subsequent preheader passes.
fn collapse_folded_if(graph: &mut Graph, if_id: NodeId, ctrl: NodeId, holds: bool) {
    let taken_idx = u16::from(!holds);
    let dead_idx = 1 - taken_idx;
    let mut taken_proj = None;
    let mut dead_proj = None;
    for u in graph.users_of(if_id) {
        match graph.node_opt(u).map(|n| &n.op) {
            Some(Op::Proj(w)) if *w == taken_idx => taken_proj = Some(u),
            Some(Op::Proj(w)) if *w == dead_idx => dead_proj = Some(u),
            _ => {}
        }
    }
    if let Some(dp) = dead_proj {
        let dp_users = graph.users_of(dp);
        for &m in &dp_users {
            let Some(mn) = graph.node_opt(m) else {
                return;
            };
            if mn.op != Op::Merge
                || graph
                    .users_of(m)
                    .into_iter()
                    .any(|u| graph.node_opt(u).is_some_and(|un| un.op == Op::Phi))
            {
                return;
            }
        }
        for m in dp_users {
            let Some(mn) = graph.node_opt(m) else {
                continue;
            };
            let inputs_copy = mn.inputs.clone();
            let kept: Vec<NodeId> = inputs_copy.iter().copied().filter(|&x| x != dp).collect();
            if kept.len() == 1 {
                let single = if Some(kept[0]) == taken_proj {
                    ctrl
                } else {
                    kept[0]
                };
                let mut m_users: Vec<(NodeId, usize)> = Vec::new();
                for u in graph.users_of(m) {
                    for i in 0..graph.nodes[u as usize].inputs.len() {
                        if graph.nodes[u as usize].inputs[i] == m {
                            m_users.push((u, i));
                        }
                    }
                }
                for (u, idx) in m_users {
                    graph.set_input(u, idx, single);
                }
            } else {
                for (idx, &inp) in inputs_copy.iter().enumerate() {
                    if inp == dp {
                        graph.set_input(m, idx, NO_NODE);
                    }
                }
            }
        }
    }
    if let Some(tp) = taken_proj {
        let mut tp_users: Vec<(NodeId, usize)> = Vec::new();
        for u in graph.users_of(tp) {
            for i in 0..graph.nodes[u as usize].inputs.len() {
                if graph.nodes[u as usize].inputs[i] == tp {
                    tp_users.push((u, i));
                }
            }
        }
        for (u, idx) in tp_users {
            graph.set_input(u, idx, ctrl);
        }
    }
}

/// Redirect memory-token users of `old` to `in_mem`, then retire `old` to `new`.
pub(super) fn rewire_memory_and_retire(
    graph: &mut Graph,
    old: NodeId,
    in_mem: NodeId,
    new: NodeId,
    left_frames: &mut Vec<u32>,
) {
    let mut edits: Vec<(NodeId, usize)> = Vec::new();
    for u in graph.users_of(old) {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        for (slot, &x) in un.inputs.as_slice().iter().enumerate() {
            if x == old && crate::ir::is_memory_token_slot(un, slot) {
                edits.push((u, slot));
            }
        }
    }
    for (u, slot) in edits {
        let _ = graph.set_input(u, slot, in_mem);
    }
    retire_to(graph, old, new, left_frames);
}

/// Replace each in-body `ArrayLength(a)` of an invariant array the pre-header
/// reads by that read: memory-token users take the read's own incoming token,
/// value users the pre-header read. Returns how many were replaced.
fn reuse_entry_lengths(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
    left_frames: &mut Vec<u32>,
) -> usize {
    let mut lengths: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| graph.node_opt(id).is_some_and(|n| n.op == Op::ArrayLength))
        .collect();
    lengths.sort_unstable();
    let mut replaced = 0usize;
    for al in lengths {
        let Some((in_mem, arr)) = graph
            .node_opt(al)
            .filter(|n| n.op == Op::ArrayLength)
            .and_then(|n| Some((n.input_opt(1)?, n.input_opt(2)?)))
        else {
            continue;
        };
        if !invariant_in(graph, arr, region, body) {
            continue;
        }
        let Some(pre) = entry_length_of(graph, entry_pred, arr) else {
            continue;
        };
        rewire_memory_and_retire(graph, al, in_mem, pre, left_frames);
        replaced += 1;
    }
    replaced
}

/// Hoist loop-invariant `If` exits (such as `local_throw_dynamic_edge`'s
/// `InstanceOf` + `ClassInitTest` event guards) in a read-only loop.
#[allow(clippy::too_many_arguments)]
fn hoist_invariant_exit_ifs(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    hb: usize,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    users: &[Vec<NodeId>],
    back_ctrls: &[NodeId],
    body: &FxHashSet<NodeId>,
) -> usize {
    let mut ifs: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| {
            graph.node_opt(id).is_some_and(|n| {
                n.op == Op::If
                    && n.inputs.len() >= 2
                    && (n.inputs[0] == region
                        || back_edges_dominated_by(graph, users, n.inputs[0], back_ctrls)
                        || is_pure_class_init_cond(graph, n.inputs[1], 0))
            })
        })
        .collect();
    ifs.sort_unstable();
    let mut hoisted = 0usize;
    for iff in ifs {
        let Some(cond) = graph.node_opt(iff).and_then(|n| n.input_opt(1)) else {
            continue;
        };
        let (mut p0, mut p1) = (None, None);
        for &u in &users[iff as usize] {
            match graph.node_opt(u).map(|n| &n.op) {
                Some(Op::Proj(0)) => p0 = Some(u),
                Some(Op::Proj(1)) => p1 = Some(u),
                _ => {}
            }
        }
        let (Some(p0), Some(p1)) = (p0, p1) else {
            continue;
        };
        let (keep_true, spec_final) = match (body.contains(&p0), body.contains(&p1)) {
            (true, false) => (true, false),
            (false, true) => (false, false),
            (true, true) => {
                let Some((op @ (CmpOp::Eq | CmpOp::Ne), a, b)) =
                    graph.node_opt(cond).and_then(cmp_parts)
                else {
                    continue;
                };
                let final_var = if is_int_zero(graph, b) {
                    Some(a)
                } else if is_int_zero(graph, a) {
                    Some(b)
                } else {
                    None
                };
                let Some(v) = final_var.filter(|&v| {
                    invariant_in(graph, v, region, body)
                        && graph.final_java_field_reads.contains(&v)
                }) else {
                    continue;
                };
                let _ = v;
                (op == CmpOp::Eq, true)
            }
            _ => continue,
        };
        let mut order: Vec<NodeId> = Vec::new();
        let mut visited: FxHashSet<NodeId> = FxHashSet::default();
        if !collect_hoistable_cond(graph, cond, region, body, &mut visited, &mut order) {
            if !spec_final {
                if let Some((m, len)) = graph
                    .node_opt(cond)
                    .and_then(|cn| masked_exit_bound(graph, cn, keep_true))
                {
                    if let Some(arr) = graph
                        .node_opt(len)
                        .filter(|ln| ln.op == Op::ArrayLength)
                        .and_then(|ln| ln.input_opt(2))
                        .filter(|&arr| invariant_in(graph, arr, region, body))
                    {
                        let pre_len = entry_length_of(graph, entry_pred, arr).or_else(|| {
                            let mem = entry_mem?;
                            let pre_len = graph.add(
                                Op::ArrayLength,
                                IrType::Int,
                                vec![entry_pred, mem, arr],
                                Some(hb),
                            );
                            let idx = entry_snapshot(graph, si, frame);
                            if !graph.set_node_frame_snapshot(pre_len, idx) {
                                graph.kill(pre_len);
                                return None;
                            }
                            Some(pre_len)
                        });
                        if let Some(pre_len) = pre_len {
                            let idx = entry_snapshot(graph, si, frame);
                            let before = graph.nodes.len();
                            let k_m = graph.add(Op::Const(m), IrType::Int, vec![], None);
                            let cmp = graph.add(
                                Op::Cmp(CmpOp::Lt),
                                IrType::Int,
                                vec![k_m, pre_len],
                                Some(hb),
                            );
                            let ng = graph.add(
                                Op::Guard { bci: hb },
                                IrType::Void,
                                vec![entry_pred, cmp],
                                Some(hb),
                            );
                            if graph.set_node_frame_snapshot(ng, idx) {
                                tag_predicate_guards(
                                    graph,
                                    before,
                                    crate::deopt::PredicateKind::Mask,
                                );
                                let k = graph.add(
                                    Op::Const(if keep_true { 1 } else { 0 }),
                                    IrType::Int,
                                    vec![],
                                    None,
                                );
                                if graph.set_input(iff, 1, k) {
                                    hoisted += 1;
                                    if let Some(ctrl) =
                                        graph.node_opt(iff).and_then(|n| n.input_opt(0))
                                    {
                                        collapse_folded_if(graph, iff, ctrl, keep_true);
                                    }
                                }
                            } else {
                                graph.kill(ng);
                                graph.kill(cmp);
                                graph.kill(k_m);
                            }
                        }
                    }
                }
            }
            continue;
        }
        let needs_mem = order.iter().any(|&id| {
            graph
                .node_opt(id)
                .is_some_and(|n| matches!(n.op, Op::InstanceOf { .. }))
        });
        let read_mem = order.iter().find_map(|&id| {
            graph
                .node_opt(id)
                .filter(|n| matches!(n.op, Op::InstanceOf { .. }))
                .and_then(|n| n.input_opt(1))
                .filter(|&m| invariant_in(graph, m, region, body))
        });
        let mem = if needs_mem {
            let Some(m) = entry_mem.or(read_mem) else {
                continue;
            };
            Some(m)
        } else {
            None
        };
        let idx = entry_snapshot(graph, si, frame);
        let mut cloned: std::collections::HashMap<NodeId, NodeId> =
            std::collections::HashMap::new();
        let mut ok = true;
        for id in order {
            let Some(n) = graph.node_opt(id).cloned() else {
                ok = false;
                break;
            };
            let map_in = |x: NodeId| cloned.get(&x).copied().unwrap_or(x);
            let (new_op, new_inputs, snap) = match &n.op {
                Op::IndyRootRef { slot_addr } => (
                    Op::IndyRootRef {
                        slot_addr: *slot_addr,
                    },
                    vec![entry_pred],
                    false,
                ),
                Op::ClassInitTest {
                    state_addr,
                    initialized,
                } => (
                    Op::ClassInitTest {
                        state_addr: *state_addr,
                        initialized: *initialized,
                    },
                    vec![entry_pred],
                    false,
                ),
                Op::InstanceOf {
                    name_ptr,
                    name_len,
                    seen_cell,
                    header_only,
                } => (
                    Op::InstanceOf {
                        name_ptr: *name_ptr,
                        name_len: *name_len,
                        seen_cell: *seen_cell,
                        header_only: *header_only,
                    },
                    vec![entry_pred, mem.unwrap(), map_in(n.inputs[2])],
                    true,
                ),
                op @ (Op::And | Op::Or | Op::Xor | Op::Cmp(_) | Op::Const(_)) => (
                    op.clone(),
                    n.inputs.iter().map(|&x| map_in(x)).collect(),
                    false,
                ),
                _ => {
                    ok = false;
                    break;
                }
            };
            let new_id = graph.add(new_op, n.ty, new_inputs, snap.then_some(hb));
            if snap && !graph.set_node_frame_snapshot(new_id, idx) {
                graph.kill(new_id);
                ok = false;
                break;
            }
            cloned.insert(id, new_id);
        }
        if !ok {
            continue;
        }
        let pre_cond = cloned.get(&cond).copied().unwrap_or(cond);
        let guard_cond = if keep_true {
            pre_cond
        } else {
            let zero = graph.add(Op::Const(0), IrType::Int, vec![], None);
            graph.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![pre_cond, zero], None)
        };
        let before = graph.nodes.len();
        let ng = graph.add(
            Op::Guard { bci: hb },
            IrType::Void,
            vec![entry_pred, guard_cond],
            Some(hb),
        );
        if !graph.set_node_frame_snapshot(ng, idx) {
            graph.kill(ng);
            continue;
        }
        if spec_final {
            tag_predicate_guards(graph, before, crate::deopt::PredicateKind::Length);
        }
        let k = graph.add(
            Op::Const(if keep_true { 1 } else { 0 }),
            IrType::Int,
            vec![],
            None,
        );
        if graph.set_input(iff, 1, k) {
            hoisted += 1;
            if let Some(ctrl) = graph.node_opt(iff).and_then(|n| n.input_opt(0)) {
                collapse_folded_if(graph, iff, ctrl, keep_true);
            }
        }
    }
    hoisted
}

fn is_ref_null(graph: &Graph, id: NodeId) -> bool {
    graph
        .node_opt(id)
        .is_some_and(|n| n.ty == IrType::Ref && n.op == Op::Const(0))
}

#[allow(clippy::too_many_arguments)]
fn hoist_invariant_guards_phase1(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    hb: usize,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    every_iteration: &[NodeId],
    body: &FxHashSet<NodeId>,
    left_frames: &mut Vec<u32>,
    hoisted: &mut usize,
    census: &mut PreheaderCensus,
) {
    for &gid in every_iteration {
        if *hoisted >= MAX_HOISTS_PER_LOOP {
            break;
        }
        let Some((op, a, b)) = graph
            .node_opt(gid)
            .filter(|g| matches!(g.op, Op::Guard { .. }))
            .and_then(|g| g.input_opt(1))
            .and_then(|c| graph.node_opt(c))
            .and_then(cmp_parts)
        else {
            continue;
        };
        let constant = |id: NodeId| {
            graph
                .node_opt(id)
                .is_some_and(|n| matches!(n.op, Op::Const(_)))
        };
        if !invariant_in(graph, a, region, body)
            || !invariant_in(graph, b, region, body)
            || (constant(a) && constant(b))
        {
            continue;
        }
        let idx = entry_snapshot(graph, si, frame);
        let before = graph.nodes.len();
        let cmp = graph.add(Op::Cmp(op), IrType::Int, vec![a, b], None);
        let ng = graph.add(
            Op::Guard { bci: hb },
            IrType::Void,
            vec![entry_pred, cmp],
            Some(hb),
        );
        if !graph.set_node_frame_snapshot(ng, idx) {
            graph.kill(ng);
            graph.kill(cmp);
            continue;
        }
        tag_predicate_guards(graph, before, crate::deopt::PredicateKind::Length);
        retire_to(graph, gid, ng, left_frames);
        census.invariant += 1;
        *hoisted += 1;
    }
}

fn entry_non_null_guard(graph: &Graph, entry_pred: NodeId, base: NodeId) -> Option<NodeId> {
    entry_guards(graph, entry_pred).into_iter().find_map(|(id, c)| {
        let (CmpOp::Ne, a, b) = cmp_parts(c)? else {
            return None;
        };
        ((a == base && is_ref_null(graph, b)) || (b == base && is_ref_null(graph, a)))
            .then_some(id)
    })
}

/// Speculatively plant `Guard{hb}(coder == 0)` on `entry_pred` for invariant
/// `coder` inputs of `Op::StrCharDecode` in `body`, tagged `PredicateKind::Length`.
#[allow(clippy::too_many_arguments)]
fn plant_str_char_decode_zero_coder_guards(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    hb: usize,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    body: &FxHashSet<NodeId>,
    budget: usize,
    census: &mut PreheaderCensus,
) -> usize {
    if budget == 0 {
        return 0;
    }
    let mut zeros = entry_zeros(graph, entry_pred);
    let mut ids: Vec<NodeId> = body.iter().copied().collect();
    ids.sort_unstable();
    let mut planted = 0usize;
    for id in ids {
        if planted >= budget {
            break;
        }
        let Some(coder) = graph
            .node_opt(id)
            .filter(|n| n.op == Op::StrCharDecode && n.inputs.len() >= 5)
            .map(|n| n.inputs[4])
        else {
            continue;
        };
        if !invariant_in(graph, coder, region, body)
            || graph
                .node_opt(coder)
                .is_some_and(|n| matches!(n.op, Op::Const(_)))
            || zeros.contains(&coder)
        {
            continue;
        }
        let idx = entry_snapshot(graph, si, frame);
        let before = graph.nodes.len();
        let zero = graph.add(Op::Const(0), IrType::Int, vec![], None);
        let cmp = graph.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], None);
        let ng = graph.add(
            Op::Guard { bci: hb },
            IrType::Void,
            vec![entry_pred, cmp],
            Some(hb),
        );
        if !graph.set_node_frame_snapshot(ng, idx) {
            graph.kill(ng);
            graph.kill(cmp);
            graph.kill(zero);
            continue;
        }
        tag_predicate_guards(graph, before, crate::deopt::PredicateKind::Length);
        zeros.insert(coder);
        census.invariant += 1;
        planted += 1;
    }
    planted
}

fn pure_uses_all_in_body(
    graph: &Graph,
    id: NodeId,
    body: &FxHashSet<NodeId>,
    depth: usize,
) -> bool {
    if depth > 4 {
        return false;
    }
    let users = graph.users_of(id);
    !users.is_empty()
        && users.into_iter().all(|u| {
            body.contains(&u)
                || graph
                    .node_opt(u)
                    .is_some_and(|un| un.op.is_pure() && pure_uses_all_in_body(graph, u, body, depth + 1))
        })
}

/// When `coder` is proven zero at `entry_pred` (or already constant 0), rewrite
/// `Op::StrCharDecode` input 4 in `body` to `Const(0)` and fold `Op::Shr` /
/// `Op::UShr` of `(len, coder)` in the loop to `len`.
fn specialize_body_zero_shifts_and_decodes(
    graph: &mut Graph,
    entry_pred: NodeId,
    body: &FxHashSet<NodeId>,
) -> usize {
    let zeros = entry_zeros(graph, entry_pred);
    let mut body_ids: Vec<NodeId> = body.iter().copied().collect();
    body_ids.sort_unstable();
    let mut folded = 0usize;
    let mut zero_const: Option<NodeId> = None;
    for id in body_ids {
        let Some((op, inputs)) = graph
            .node_opt(id)
            .map(|n| (n.op.clone(), n.inputs.as_slice().to_vec()))
        else {
            continue;
        };
        if op == Op::StrCharDecode && inputs.len() >= 5 {
            let coder = inputs[4];
            if zeros.contains(&coder) && !is_int_zero(graph, coder) {
                let z = *zero_const
                    .get_or_insert_with(|| graph.add(Op::Const(0), IrType::Int, vec![], None));
                if graph.set_input(id, 4, z) {
                    folded += 1;
                }
            }
        }
    }
    // `Op::Shr` / `Op::UShr` are pure so `loop_body_with` excludes them from
    // `body`; scan the arena for shifts whose operand is in `body` or whose
    // uses stay inside `body`.
    for id in 0..graph.nodes.len() as NodeId {
        let Some((op, inputs)) = graph
            .node_opt(id)
            .map(|n| (n.op.clone(), n.inputs.as_slice().to_vec()))
        else {
            continue;
        };
        if !matches!(op, Op::Shr | Op::UShr) || inputs.len() < 2 {
            continue;
        }
        let len = inputs[0];
        let shift = inputs[1];
        if len == NO_NODE || len == id || graph.node_opt(len).is_none() {
            continue;
        }
        if !(zeros.contains(&shift) || is_int_zero(graph, shift)) {
            continue;
        }
        if body.contains(&len) || pure_uses_all_in_body(graph, id, body, 0) {
            graph.replace_all_uses(id, len);
            graph.kill(id);
            folded += 1;
        }
    }
    folded
}

#[path = "w7_opcost_preheader.rs"]
mod w7_opcost_preheader;
pub(super) use w7_opcost_preheader::hoist_invariant_string_hash_and_equals;

#[cfg(test)]
fn hoist_invariant_final_array_loads(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    users: &[Vec<NodeId>],
    body: &FxHashSet<NodeId>,
) -> usize {
    hoist_invariant_final_array_loads_with_frame(
        graph,
        region,
        entry_pred,
        entry_mem,
        None,
        users,
        body,
    )
}

fn hoist_invariant_final_array_loads_with_frame(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    mut preheader_frame: Option<(usize, &SafepointSnapshot, &mut Option<u32>)>,
    users: &[Vec<NodeId>],
    body: &FxHashSet<NodeId>,
) -> usize {
    let only_reads = body_only_reads(graph, body)
        || w7_opcost_preheader::body_only_reads_with_unbox(graph, body);
    let mut loads: Vec<(NodeId, Option<NodeId>, NodeId)> = body
        .iter()
        .copied()
        .filter_map(|id| {
            let n = graph.node_opt(id)?;
            if n.inputs.len() < 4 || !matches!(n.op, Op::Load(_)) || n.is_volatile_access() {
                return None;
            }
            let mem = entry_mem
                .or_else(|| n.input_opt(1).filter(|&m| invariant_in(graph, m, region, body)))?;
            let is_final = graph.final_java_field_reads.contains(&id);
            let mem_invariant = n.input_opt(1) == Some(mem)
                || n.input_opt(1).is_some_and(|m| {
                    graph.node_opt(m).is_some_and(|mn| {
                        mn.op == Op::Phi
                            && mn.input_opt(0) == Some(region)
                            && mn.inputs[1..].iter().all(|&mi| mi == mem || mi == m)
                    })
                });
            if !is_final && !(only_reads && mem_invariant) {
                return None;
            }
            if !invariant_in(graph, n.inputs[2], region, body)
                || !invariant_in(graph, n.inputs[3], region, body)
            {
                return None;
            }
            let late_nn = super::late_base_non_null(graph, n.inputs[2], entry_pred)
                || w7_opcost_preheader::is_proven_non_null_in_entry(graph, entry_pred, n.inputs[2]);
            let guard_nn = if late_nn {
                None
            } else {
                entry_non_null_guard(graph, entry_pred, n.inputs[2])
            };
            if !late_nn && guard_nn.is_none() {
                return None;
            }
            let type_narrowed = body.iter().any(|&bid| {
                graph.node_opt(bid).is_some_and(|bn| {
                    (matches!(
                        bn.op,
                        Op::ExactClassIs { .. }
                            | Op::InstanceOf { .. }
                            | Op::CheckCast { .. }
                    ) && bn.inputs.contains(&n.inputs[2])
                        && users[bid as usize].iter().any(|&u| {
                            body.contains(&u)
                                && graph.node_opt(u).is_some_and(|un| un.op != Op::Dead)
                        }))
                        || (matches!(bn.op, Op::Guard { .. })
                            && bn.input_opt(1).is_some_and(|cid| {
                                graph.node_opt(cid).is_some_and(|cn| {
                                    matches!(cn.op, Op::ExactClassIs { .. })
                                        && cn.input_opt(0) == Some(n.inputs[2])
                                })
                            }))
                })
            });
            if type_narrowed {
                return None;
            }
            let used_as_final_str_or_arr = match n.op {
                Op::Load(crate::ir::MemKind::Ref) => users[id as usize].iter().any(|&u| {
                    body.contains(&u)
                        && graph.node_opt(u).is_some_and(|un| {
                            un.op == Op::ArrayLength
                                || (un.op == Op::StrCharDecode && un.input_opt(2) == Some(id))
                        })
                }),
                Op::Load(crate::ir::MemKind::Int | crate::ir::MemKind::Byte) => {
                    users[id as usize].iter().any(|&u| {
                        graph.node_opt(u).is_some_and(|un| {
                            (body.contains(&u)
                                && ((un.op == Op::StrCharDecode && un.input_opt(4) == Some(id))
                                    || matches!(un.op, Op::Shr | Op::UShr | Op::Cmp(_))))
                                || (un.op.is_pure()
                                    && ((matches!(un.op, Op::Shr | Op::UShr)
                                        && un.input_opt(1) == Some(id))
                                        || matches!(un.op, Op::Cmp(_))))
                        })
                    })
                }
                _ => false,
            };
            used_as_final_str_or_arr.then_some((id, guard_nn, mem))
        })
        .collect();
    loads.sort_unstable_by_key(|&(id, _, _)| id);
    let mut hoisted = 0usize;
    for (id, guard_nn, mem) in loads {
        if graph.node_opt(id).is_none() {
            continue;
        }
        let copy = super::late_hoist_copy_guarded(
            graph,
            id,
            entry_pred,
            mem,
            guard_nn.unwrap_or(NO_NODE),
        );
        if let Some((hb, frame, ref mut si)) = preheader_frame {
            let snap = entry_snapshot(graph, si, frame);
            if let Some(cn) = graph.nodes.get_mut(copy as usize) {
                cn.bytecode_pc = Some(hb);
            }
            graph.set_node_frame_snapshot(copy, snap);
        }
        hoisted += 1;
    }
    hoisted
}

fn body_narrows_base(graph: &Graph, body: &FxHashSet<NodeId>, base: NodeId) -> bool {
    body.iter().any(|&bid| {
        graph.node_opt(bid).is_some_and(|bn| match bn.op {
            Op::ExactClassIs { .. } | Op::InstanceOf { .. } | Op::CheckCast { .. } => {
                bn.inputs.contains(&base)
            }
            Op::Guard { .. } | Op::If => bn
                .input_opt(1)
                .and_then(|cid| graph.node_opt(cid))
                .is_some_and(|cn| {
                    matches!(
                        cn.op,
                        Op::ExactClassIs { .. } | Op::InstanceOf { .. } | Op::CheckCast { .. }
                    ) && cn.inputs.contains(&base)
                }),
            _ => false,
        })
    })
}

fn copy_hoisted_load_metadata(
    graph: &mut Graph,
    src: NodeId,
    dst: NodeId,
    orig_pc: Option<usize>,
    hb: usize,
) {
    if graph.final_java_field_reads.contains(&src) {
        graph.final_java_field_reads.insert(dst);
    }
    if let Some(&decl) = graph.field_decl_class.get(&src) {
        graph.field_decl_class.insert(dst, decl);
    }
    if let Some(&row) = graph.field_rows.get(&src) {
        graph.field_rows.insert(dst, row);
    } else if let Some(&row_pc) = graph.field_row_pcs.get(&src) {
        graph.field_row_pcs.insert(dst, row_pc);
    } else if let Some(pc) = orig_pc {
        if !graph.synthetic_field_access_pcs.contains(&pc) {
            graph.field_row_pcs.insert(dst, pc);
        }
    }
    if graph.byte_array_nodes.contains(&src) {
        graph.byte_array_nodes.insert(dst);
    }
    if graph.tl_trusted_loads.contains(&src) {
        graph.tl_trusted_loads.insert(dst);
    }
    if graph.ffm_final_field_reads.contains(&src) {
        graph.ffm_final_field_reads.insert(dst);
    }
    graph.synthetic_field_access_pcs.insert(hb);
}

#[allow(clippy::too_many_arguments)]
fn hoist_invariant_final_loads(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    hb: usize,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    users: &[Vec<NodeId>],
    body: &FxHashSet<NodeId>,
    left_frames: &mut Vec<u32>,
) -> usize {
    use crate::ir::MemKind;
    let feeds_loop_test_or_shift = |uid: NodeId| -> bool {
        let Some(un) = graph.node_opt(uid) else {
            return false;
        };
        match un.op {
            Op::If | Op::Guard { .. } => body.contains(&uid),
            Op::Cmp(_) | Op::Shr | Op::UShr => users[uid as usize].iter().any(|&uu| {
                body.contains(&uu)
                    || graph.node_opt(uu).is_some_and(|uun| {
                        matches!(uun.op, Op::Cmp(_) | Op::Shr | Op::UShr)
                            && users[uu as usize].iter().any(|&uuu| body.contains(&uuu))
                    })
            }),
            _ => false,
        }
    };
    let mut loads: Vec<NodeId> = body
        .iter()
        .copied()
        .filter(|&id| {
            let Some(n) = graph.node_opt(id) else {
                return false;
            };
            let is_direct_static = matches!(
                n.op,
                Op::LoadStatic {
                    is_volatile: false,
                    ..
                }
            ) && !n.is_volatile_access()
                && super::redundant_loads_pass::is_direct_static_read(graph, n)
                && users[id as usize].iter().any(|&u| {
                    body.contains(&u)
                        && graph.node_opt(u).is_some_and(|un| {
                            matches!(
                                un.op,
                                Op::InstanceOf { .. }
                                    | Op::ExactClassIs { .. }
                                    | Op::ArrayLength
                                    | Op::If
                                    | Op::Guard { .. }
                                    | Op::Cmp(_)
                            )
                        })
                });
            if is_direct_static {
                return true;
            }
            let is_ref = matches!(n.op, Op::Load(MemKind::Ref));
            let is_prim = matches!(n.op, Op::Load(MemKind::Byte | MemKind::Int));
            if !is_ref && !is_prim {
                return false;
            }
            if !graph.final_java_field_reads.contains(&id)
                || n.inputs.len() < 4
                || !invariant_in(graph, n.inputs[2], region, body)
                || !invariant_in(graph, n.inputs[3], region, body)
                || !super::late_base_non_null(graph, n.inputs[2], entry_pred)
                || body_narrows_base(graph, body, n.inputs[2])
                || super::redundant_loads_pass::base_typed_ambiguously(graph, n.inputs[2])
            {
                return false;
            }
            if is_ref {
                users[id as usize].iter().any(|&u| {
                    body.contains(&u)
                        && graph.node_opt(u).is_some_and(|un| un.op == Op::ArrayLength)
                })
            } else {
                users[id as usize]
                    .iter()
                    .any(|&u| feeds_loop_test_or_shift(u))
            }
        })
        .collect();
    loads.sort_unstable();
    let mut mem = entry_mem;
    let mut hoisted = 0usize;
    for id in loads {
        let Some(n) = graph.node_opt(id).cloned() else {
            continue;
        };
        let Some(pre_mem) = mem.or_else(|| n.input_opt(1).filter(|m| !body.contains(m))) else {
            continue;
        };
        let pre_inputs = if matches!(n.op, Op::LoadStatic { .. }) {
            vec![entry_pred, pre_mem]
        } else {
            let lic = n
                .input_opt(4)
                .filter(|&g| {
                    !body.contains(&g)
                        && graph
                            .node_opt(g)
                            .is_some_and(|gn| matches!(gn.op, Op::Guard { .. }))
                })
                .unwrap_or_else(|| {
                    super::redundant_loads_pass::late_base_licensing_guard(
                        graph,
                        n.inputs[2],
                        entry_pred,
                    )
                });
            crate::ir::with_licensing_guard(
                vec![entry_pred, pre_mem, n.inputs[2], n.inputs[3]],
                lic,
            )
        };
        let idx = entry_snapshot(graph, si, frame);
        let is_load_static = matches!(n.op, Op::LoadStatic { .. });
        let pre = graph.add(n.op, n.ty, pre_inputs, Some(hb));
        if !graph.set_node_frame_snapshot(pre, idx) {
            graph.kill(pre);
            continue;
        }
        if !is_load_static {
            copy_hoisted_load_metadata(graph, id, pre, n.bytecode_pc, hb);
        }
        rewire_memory_and_retire(graph, id, n.inputs[1], pre, left_frames);
        if mem.is_some() {
            mem = Some(pre);
        }
        hoisted += 1;
    }
    hoisted
}

/// Hoist invariant `ClassInitTest` / `InstanceOf` / `ExactClassIs` guard
/// conditions of the guards that run every iteration to the pre-header
/// (`PredicateKind::Class`). Returns whether an exact-class guard moved.
#[allow(clippy::too_many_arguments)]
fn hoist_invariant_class_guards(
    graph: &mut Graph,
    region: NodeId,
    entry_pred: NodeId,
    entry_mem: Option<NodeId>,
    hb: usize,
    frame: &SafepointSnapshot,
    si: &mut Option<u32>,
    every_iteration: &[NodeId],
    body: &FxHashSet<NodeId>,
    left_frames: &mut Vec<u32>,
    hoisted: &mut usize,
    census: &mut PreheaderCensus,
) -> bool {
    let mut hoisted_exact_class = false;
    for &gid in every_iteration {
        if *hoisted >= MAX_HOISTS_PER_LOOP {
            break;
        }
        let Some(cid) = graph
            .node_opt(gid)
            .filter(|g| matches!(g.op, Op::Guard { .. }))
            .and_then(|g| g.input_opt(1))
        else {
            continue;
        };
        let Some(cn) = graph.node_opt(cid) else {
            continue;
        };
            if let Op::ClassInitTest {
                state_addr,
                initialized,
            } = cn.op
            {
                let idx = entry_snapshot(graph, si, frame);
                let before = graph.nodes.len();
                let pre_test = graph.add(
                    Op::ClassInitTest {
                        state_addr,
                        initialized,
                    },
                    IrType::Int,
                    vec![entry_pred],
                    None,
                );
                let ng = graph.add(
                    Op::Guard { bci: hb },
                    IrType::Void,
                    vec![entry_pred, pre_test],
                    Some(hb),
                );
                if !graph.set_node_frame_snapshot(ng, idx) {
                    graph.kill(ng);
                    graph.kill(pre_test);
                    continue;
                }
                tag_predicate_guards(graph, before, PredicateKind::Class);
                retire_to(graph, gid, ng, left_frames);
                if graph.users_of(cid).is_empty() {
                    graph.kill(cid);
                }
                census.invariant += 1;
                *hoisted += 1;
                continue;
            }
            if let Op::InstanceOf {
                name_ptr,
                name_len,
                seen_cell,
                header_only,
            } = cn.op
            {
                let (Some(in_mem), Some(exc)) = (cn.input_opt(1), cn.input_opt(2)) else {
                    continue;
                };
                if !invariant_in(graph, exc, region, body) {
                    continue;
                }
                let Some(pre_mem) = entry_mem.or_else(|| (!body.contains(&in_mem)).then_some(in_mem)) else {
                    continue;
                };
                let idx = entry_snapshot(graph, si, frame);
                let before = graph.nodes.len();
                let pre_inst = graph.add(
                    Op::InstanceOf {
                        name_ptr,
                        name_len,
                        seen_cell,
                        header_only,
                    },
                    IrType::Int,
                    vec![entry_pred, pre_mem, exc],
                    Some(hb),
                );
                if !graph.set_node_frame_snapshot(pre_inst, idx) {
                    graph.kill(pre_inst);
                    continue;
                }
                let ng = graph.add(
                    Op::Guard { bci: hb },
                    IrType::Void,
                    vec![entry_pred, pre_inst],
                    Some(hb),
                );
                if !graph.set_node_frame_snapshot(ng, idx) {
                    graph.kill(ng);
                    graph.kill(pre_inst);
                    continue;
                }
                tag_predicate_guards(graph, before, PredicateKind::Class);
                retire_to(graph, gid, ng, left_frames);
                rewire_memory_and_retire(graph, cid, in_mem, pre_inst, left_frames);
                census.invariant += 1;
                *hoisted += 1;
                continue;
            }
            if let Op::ExactClassIs { class_id } = cn.op {
                let Some(recv) = cn.input_opt(0) else {
                    continue;
                };
                if !invariant_in(graph, recv, region, body) {
                    continue;
                }
                let idx = entry_snapshot(graph, si, frame);
                let before = graph.nodes.len();
                let exact = graph.add(Op::ExactClassIs { class_id }, IrType::Int, vec![recv], None);
                let ng = graph.add(
                    Op::Guard { bci: hb },
                    IrType::Void,
                    vec![entry_pred, exact],
                    Some(hb),
                );
                if !graph.set_node_frame_snapshot(ng, idx) {
                    graph.kill(ng);
                    graph.kill(exact);
                    continue;
                }
                tag_predicate_guards(graph, before, PredicateKind::Class);
                retire_to(graph, gid, ng, left_frames);
                census.invariant += 1;
                *hoisted += 1;
                hoisted_exact_class = true;
                continue;
            }
    }
    hoisted_exact_class
}

fn masked_exit_bound(graph: &Graph, cond: &Node, keep_true: bool) -> Option<(i64, NodeId)> {
    let (op, a, b) = cmp_parts(cond)?;
    let (idx, len) = match (keep_true, op) {
        (true, CmpOp::Lt) => (a, b),
        (true, CmpOp::Gt) => (b, a),
        (false, CmpOp::Ge) => (a, b),
        (false, CmpOp::Le) => (b, a),
        _ => return None,
    };
    let m = crate::ir_check_elim::const_mask_of(graph, idx)?;
    (0..=i64::from(i32::MAX)).contains(&m).then_some((m, len))
}

fn is_pure_class_init_cond(graph: &Graph, id: NodeId, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    let Some(n) = graph.node_opt(id) else {
        return false;
    };
    match &n.op {
        Op::ClassInitTest { .. } => true,
        Op::And | Op::Or | Op::Xor | Op::Cmp(_) => {
            !n.inputs.is_empty()
                && n.inputs.iter().all(|&d| {
                    is_pure_class_init_cond(graph, d, depth + 1)
                        || graph
                            .node_opt(d)
                            .is_some_and(|dn| matches!(dn.op, Op::Const(_)))
                })
        }
        _ => false,
    }
}

fn collect_hoistable_cond(
    graph: &Graph,
    id: NodeId,
    region: NodeId,
    body: &FxHashSet<NodeId>,
    visited: &mut FxHashSet<NodeId>,
    order: &mut Vec<NodeId>,
) -> bool {
    if invariant_in(graph, id, region, body) || !visited.insert(id) {
        return true;
    }
    if visited.len() > 16 {
        return false;
    }
    let Some(n) = graph.node_opt(id) else {
        return false;
    };
    let deps: &[NodeId] = match &n.op {
        Op::ClassInitTest { .. } | Op::Const(_) | Op::IndyRootRef { .. } => &[],
        Op::InstanceOf { .. } if n.inputs.len() >= 3 => &n.inputs[2..3],
        Op::And | Op::Or | Op::Xor | Op::Cmp(_) => &n.inputs,
        _ => return false,
    };
    for &d in deps {
        if !collect_hoistable_cond(graph, d, region, body, visited, order) {
            return false;
        }
    }
    order.push(id);
    true
}

#[cfg(test)]
#[path = "w7_trap_free_preheader_tests.rs"]
mod tests;
