// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! JIT round 25 wave 2 (lane branch-fold): branches and booleans the IR tier
//! kept although the graph already decides them. Four folds, each behind its
//! own opt-in switch, run by `ir_optimize::run_bool_branch_folds` after the
//! split-if and again after the late constant-`If` prune
//! (`docs/feature-designs/jit-ir-optimizations.md`).
//!
//! # The folds
//!
//! * **Boolean φ to its branch's condition** (`CRATONVM_JIT_IR_BOOL_PHI_FOLD`).
//!   `phi(M; 1, 0, ..)` whose every edge with a `1` is dominated by one
//!   projection of an `If(c)` and every edge with a `0` by the other is `c != 0`
//!   (or `c == 0`), wherever the φ is defined. That is javac's `iconst_1 /
//!   iconst_0` join of `return a < b` (a spliced boolean getter) or `boolean
//!   f = x != null`. The φ is replaced by `c` itself (`c` a compare, already
//!   `0`/`1`), by the negated compare, or by `Cmp(Ne|Eq, c, 0)`. The edge copies
//!   of the two constants go, and a test of the φ becomes a test of `c`.
//! * **Boolean compares** (same switch). `Cmp(cc, B, k)` with `B` known to be
//!   `0` or `1` (a compare, a `0`/`1` constant, a φ of those) and `k` an `int`
//!   constant is `B`, `!B` (a compare negated in place, never a materialised
//!   boolean compared again) or a constant -- the `ifeq` the builder puts on
//!   every boolean (`If(Cmp(Eq, B, 0))`), which lowered as `setcc; movzx;
//!   store; reload; test; jcc`.
//! * **Empty diamonds** (`CRATONVM_JIT_IR_EMPTY_DIAMOND_FOLD`). An `If` both of
//!   whose projections reach the same `Merge` through nothing but single-input
//!   merges, with every φ there equal on the two edges, decides nothing: the
//!   join takes the `If`'s own control and the `If` goes. The first fold leaves
//!   exactly this behind (its φ was the arms' only content).
//! * **Branch-implied `If`s** (`CRATONVM_JIT_IR_BRANCH_IMPLIED_IFS`). The
//!   `If` twin of `decide_branch_implied_guards`: an `If` on the same
//!   condition node as an `If` whose edge reaches it through a single-
//!   predecessor control chain, or on a compare of the same two operands that
//!   edge's compare implies or refutes (`a < b` implies `a <= b` and refutes
//!   `a > b`), gets a constant condition; `prune_constant_ifs` then cuts the
//!   dead arm.
//!
//! # Soundness
//!
//! * The φ fold changes no value: on every edge into `M` that a projection of
//!   `If(c)` dominates, `c` had the value that projection tests, and `c` is an
//!   SSA value (it does not change between the `If` and `M`). The replacement's
//!   operands are `c`'s or `c` itself, which dominate the `If` and so every use
//!   of the φ. Frame states naming the φ follow it (`replace_all_uses`
//!   rewrites snapshot slots) and name a node with the same value. No control
//!   changes. Refused for a graph with a jump-entered arm the lowering enters
//!   past its `If` (`CatchEntryFlag`, `CallThrew`): a value live into such an
//!   arm is held to rules this pass does not check. An opaque OSR arm is safe
//!   anyway (the lowering admits an arm only when its dataflow live-in set is
//!   constants, `Lowerer::emit_osr_entry_stubs`), but a replacement computed
//!   above the arm and read below it would make the lowering WITHHOLD that
//!   entry; so a φ whose deciding `If` dominates an opaque OSR arm from which
//!   the join is reachable is left alone (review R1): the fold never costs an
//!   OSR entry.
//! * The compare fold is a truth table over the two values `B` can take.
//!   Negating `Cmp(cc, x, y)` is exact for the integer / reference compare
//!   (`CmpOp::negate`); refused for a compare over `lcmp` / `fcmp` (exact, but
//!   it would cost the lowering their fused forms).
//! * An empty diamond's `If` has no effect but the choice of edge, and every
//!   node after the join sees the same values on both edges (the φs agree), so
//!   the choice is unobservable. Nothing is anchored on either arm. Its
//!   condition is a pure value (no `If` raises); a frame naming it keeps it
//!   alive through DCE. Not on a jump-entered `If` (`OsrEntryFlag` too: the
//!   OSR stub looks its arm up by that `If`).
//! * An implied `If` is decided only when every path to it took the deciding
//!   edge (a single-predecessor chain, never across a join or a back edge), and
//!   the facts compare the same SSA nodes. The walk stops at a jump-entered
//!   `If`, whose arm is entered past it. The removed arm's frame states are
//!   unreachable once the arm is gone (`prune_constant_ifs`' own rules).

use super::{
    build_users, const_node_by_scan, control_not_dominated_by, forward_control_closure,
    retreating_edge_targets, FxHashMap, FxHashSet,
};
use crate::ir::{CmpOp, Graph, IrType, NodeId, Op, NO_NODE};

/// `CRATONVM_JIT_IR_BOOL_PHI_FOLD` (JIT round 25 wave 2; default ON since round 26, `=0` kills): the boolean
/// φ and boolean compare folds. Read once per round.
pub(super) fn bool_phi_fold_enabled() -> bool {
    // R26-FLIP (default ON, `=0` kills).
    true
}

/// `CRATONVM_JIT_IR_EMPTY_DIAMOND_FOLD` (JIT round 25 wave 2; default ON since round 26, `=0` kills): the
/// empty-diamond collapse.
pub(super) fn empty_diamond_fold_enabled() -> bool {
    // R26-FLIP (default ON, `=0` kills).
    true
}

/// `CRATONVM_JIT_IR_BRANCH_IMPLIED_IFS` (JIT round 25 wave 2; default ON since round 26, `=0` kills): `If`s
/// a dominating branch edge decides.
pub(super) fn branch_implied_ifs_enabled() -> bool {
    // R26-FLIP (default ON, `=0` kills).
    true
}

/// Is any of this module's folds on?
pub(super) fn any_enabled() -> bool {
    bool_phi_fold_enabled() || empty_diamond_fold_enabled() || branch_implied_ifs_enabled()
}

/// What the folds did to one body, for the `CRATONVM_DBG_JITC` line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BoolBranchCensus {
    /// Boolean φs replaced by their branch's condition.
    pub(super) phis: usize,
    /// Compares of a boolean against a constant simplified.
    pub(super) compares: usize,
    /// Empty diamonds collapsed (their `If` removed).
    pub(super) diamonds: usize,
    /// `If`s given a constant condition by a dominating edge.
    pub(super) branches: usize,
    /// Dead arms `prune_constant_ifs` cut after a round (counted by the caller).
    pub(super) arms: usize,
    /// `And(B, 1)` of a known boolean `B` replaced by `B`.
    pub(super) masks: usize,
}

impl BoolBranchCensus {
    /// Rewrites made by the folds themselves (not the prune that follows).
    pub(super) fn rewrites(&self) -> usize {
        self.phis + self.compares + self.diamonds + self.branches + self.masks
    }

    pub(super) fn add(&mut self, other: &BoolBranchCensus) {
        self.phis += other.phis;
        self.compares += other.compares;
        self.diamonds += other.diamonds;
        self.branches += other.branches;
        self.arms += other.arms;
        self.masks += other.masks;
    }
}

/// One round of every enabled fold. The caller prunes and cleans up.
pub(super) fn fold_round(graph: &mut Graph) -> BoolBranchCensus {
    let mut census = BoolBranchCensus::default();
    if bool_phi_fold_enabled() {
        census.masks = fold_boolean_masks(graph);
        census.phis = fold_boolean_phis(graph);
        census.compares = simplify_boolean_compares(graph);
        census.compares += fold_null_checked_ref_phis(graph);
    }
    if empty_diamond_fold_enabled() {
        census.diamonds = collapse_empty_diamonds(graph);
    }
    if bool_phi_fold_enabled() {
        census.diamonds += fold_pow2_reset_diamonds(graph);
    }
    if branch_implied_ifs_enabled() {
        census.branches = decide_branch_implied_ifs(graph);
    }
    census
}

/// How deep [`known_boolean`] follows φs.
const BOOL_DEPTH: u32 = 4;
/// `If`s on the upward walk from a join that are asked to decide its φ.
const IF_CANDIDATES: usize = 6;
/// Control nodes the upward walks visit.
const WALK_BUDGET: usize = 256;
/// Dominance walks (each one pass over the graph's control) per round.
const DOMINANCE_WALKS: usize = 64;

/// A condition whose `If`'s true edge is entered by a JUMP past the `If`
/// (the OSR stub, a compiled handler's probe, a call-site exception pad):
/// the graph's paths through it are not the only ones that reach its arm.
fn is_jump_entered_flag(op: &Op) -> bool {
    matches!(
        op,
        Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. } | Op::CallThrew { .. }
    )
}

/// Does the graph hold an arm entered past its `If` from inside the frame (a
/// compiled handler or a call-site exception edge)? See the module notes.
fn graph_has_jump_entered_arms(graph: &Graph) -> bool {
    graph
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::CatchEntryFlag { .. } | Op::CallThrew { .. }))
}

fn int_const_of(graph: &Graph, id: NodeId) -> Option<i64> {
    let n = graph.node_opt(id)?;
    match n.op {
        Op::Const(v) if n.ty == IrType::Int => Some(v),
        _ => None,
    }
}

/// An `int` constant node of value `v`: the lowest-id existing one, or new.
fn int_const_node(graph: &mut Graph, v: i64) -> NodeId {
    match const_node_by_scan(graph, v, IrType::Int) {
        Some(id) => id,
        None => graph.add(Op::Const(v), IrType::Int, vec![], None),
    }
}

fn cmp_holds(cc: CmpOp, a: i32, b: i32) -> bool {
    match cc {
        CmpOp::Eq => a == b,
        CmpOp::Ne => a != b,
        CmpOp::Lt => a < b,
        CmpOp::Le => a <= b,
        CmpOp::Gt => a > b,
        CmpOp::Ge => a >= b,
    }
}

/// The orderings (`<` = 1, `==` = 2, `>` = 4) under which `cc` holds.
fn outcomes(cc: CmpOp) -> u8 {
    match cc {
        CmpOp::Lt => 1,
        CmpOp::Eq => 2,
        CmpOp::Gt => 4,
        CmpOp::Le => 3,
        CmpOp::Ge => 6,
        CmpOp::Ne => 5,
    }
}

/// Given `a held b`, does `a want b` hold (`Some(true)`), fail
/// (`Some(false)`), or is it open (`None`)?
fn cmp_implies(held: CmpOp, want: CmpOp) -> Option<bool> {
    let (h, w) = (outcomes(held), outcomes(want));
    if h & !w == 0 {
        Some(true)
    } else if h & w == 0 {
        Some(false)
    } else {
        None
    }
}

/// Is `x` an `int` that is always `0` or `1`: a compare, a `0`/`1` constant,
/// or a φ of those (up to `depth` φs deep)?
fn known_boolean(graph: &Graph, x: NodeId, depth: u32) -> bool {
    let Some(n) = graph.node_opt(x) else {
        return false;
    };
    if n.ty != IrType::Int {
        return false;
    }
    match n.op {
        Op::Cmp(_) => n.inputs.len() == 2,
        Op::Const(v) => v == 0 || v == 1,
        // `x & 1`: the `boolean` return narrowing (`ireturn` of a `Z` method).
        Op::And if n.inputs.len() == 2 => {
            n.inputs.iter().any(|&k| int_const_of(graph, k) == Some(1))
        }
        Op::Phi if depth > 0 => {
            let mut any = false;
            for v in n.phi_value_inputs() {
                let Some(v) = v else {
                    return false;
                };
                if v == x || graph.node_opt(v).is_some_and(|m| m.op == Op::Dead) {
                    continue;
                }
                if !known_boolean(graph, v, depth - 1) {
                    return false;
                }
                any = true;
            }
            any
        }
        _ => false,
    }
}

/// `Cmp(cc, a, b)` that may be negated in place: the integer / reference
/// compare, not one over an `lcmp` / `fcmp` three-way value.
fn negatable_cmp(graph: &Graph, c: NodeId) -> Option<(CmpOp, NodeId, NodeId)> {
    let n = graph.node_opt(c)?;
    let Op::Cmp(cc) = n.op else {
        return None;
    };
    if n.ty != IrType::Int || n.inputs.len() != 2 {
        return None;
    }
    let (a, b) = (n.input_opt(0)?, n.input_opt(1)?);
    for x in [a, b] {
        let xn = graph.node_opt(x)?;
        if matches!(xn.op, Op::FCmp { .. } | Op::LCmp)
            || !matches!(xn.ty, IrType::Int | IrType::Long | IrType::Ref)
        {
            return None;
        }
    }
    Some((cc, a, b))
}

/// `Proj(0)` and `Proj(1)` of `iff`, when they are its only live users.
fn if_projections(graph: &Graph, users: &[Vec<NodeId>], iff: NodeId) -> Option<[NodeId; 2]> {
    let mut projs = [NO_NODE; 2];
    for &u in users.get(iff as usize)? {
        let un = graph.node_opt(u)?;
        if un.op == Op::Dead {
            continue;
        }
        match un.op {
            Op::Proj(w) if un.ty == IrType::Control && w <= 1 && projs[w as usize] == NO_NODE => {
                projs[w as usize] = u;
            }
            _ => return None,
        }
    }
    if projs.contains(&NO_NODE) {
        None
    } else {
        Some(projs)
    }
}

// ── The boolean φ ─────────────────────────────────────────────────────

/// Replace every boolean φ a dominating `If` decides by that `If`'s
/// condition. Returns how many were replaced.
fn fold_boolean_phis(graph: &mut Graph) -> usize {
    let users = build_users(graph);
    let Some(retreating) = retreating_edge_targets(graph, &users) else {
        return 0;
    };
    let candidates: Vec<NodeId> = (0..graph.nodes.len() as NodeId)
        .filter(|&id| boolean_phi_shape(graph, &retreating, id))
        .collect();
    if candidates.is_empty() {
        return 0;
    }
    let dbg = crate::x64::dbg_jitc_enabled();
    if graph_has_jump_entered_arms(graph) {
        if dbg {
            eprintln!(
                "[cratonvm-jitc] ir-bool-phi: candidates={} refused_jump_entered_arms={}",
                candidates.len(),
                candidates.len()
            );
        }
        return 0;
    }
    // Control reachable from the entry (no node removed from the walk).
    let reach = control_not_dominated_by(graph, &users, NO_NODE);
    let arms = opaque_osr_arms(graph);
    let mut cache: FxHashMap<NodeId, FxHashSet<NodeId>> = FxHashMap::default();
    let mut forward: FxHashMap<NodeId, FxHashSet<NodeId>> = FxHashMap::default();
    let mut folded = 0usize;
    let (mut no_decider, mut osr_cross) = (0usize, 0usize);
    let total = candidates.len();
    for phi in candidates {
        // The fold only rewrites data edges, so the control-only `users`,
        // `reach` and dominance sets stay exact across the loop.
        let Some((cond, positive, projs)) = deciding_if(graph, &users, &reach, &mut cache, phi)
        else {
            no_decider += 1;
            continue;
        };
        let Some(join) = graph.node_opt(phi).and_then(|p| p.input_opt(0)) else {
            continue;
        };
        if crosses_opaque_osr_arm(graph, &users, &mut cache, &mut forward, &arms, projs, join) {
            osr_cross += 1;
            continue;
        }
        let pc = graph.node_opt(cond).and_then(|n| n.bytecode_pc);
        let replacement = boolean_of(graph, cond, positive, pc);
        if replacement == phi {
            continue;
        }
        graph.replace_all_uses(phi, replacement);
        graph.kill(phi);
        folded += 1;
    }
    if dbg {
        eprintln!(
            "[cratonvm-jitc] ir-bool-phi: candidates={total} folded={folded} no_decider={no_decider} osr_cross={osr_cross}"
        );
    }
    folded
}

/// An `int` φ at a non-header `Merge` whose values are `0`/`1` constants,
/// both present.
fn boolean_phi_shape(graph: &Graph, retreating: &FxHashSet<NodeId>, id: NodeId) -> bool {
    let Some(p) = graph.node_opt(id) else {
        return false;
    };
    if p.op != Op::Phi || p.ty != IrType::Int {
        return false;
    }
    let Some(m) = p.input_opt(0) else {
        return false;
    };
    let Some(mn) = graph.node_opt(m) else {
        return false;
    };
    if mn.op != Op::Merge
        || retreating.contains(&m)
        || mn.inputs.len() < 2
        || p.inputs.len() != mn.inputs.len() + 1
    {
        return false;
    }
    let mut seen = [false; 2];
    for v in p.phi_value_inputs() {
        match v.and_then(|v| int_const_of(graph, v)) {
            Some(0) => seen[0] = true,
            Some(1) => seen[1] = true,
            _ => return false,
        }
    }
    seen[0] && seen[1]
}

/// The `If`s met walking up from `from` along first control inputs, nearest
/// first. A dominator of `from` lies on every path, so on this one.
fn dominating_if_candidates(graph: &Graph, from: NodeId) -> Vec<NodeId> {
    let mut out: Vec<NodeId> = Vec::new();
    let mut seen: FxHashSet<NodeId> = FxHashSet::default();
    let mut cur = from;
    for _ in 0..WALK_BUDGET {
        if !seen.insert(cur) {
            break;
        }
        let Some(n) = graph.node_opt(cur) else {
            break;
        };
        let next = match n.op {
            Op::Proj(_) if n.ty == IrType::Control => {
                let parent = n.input_opt(0);
                if let Some(pid) = parent {
                    if graph.node_opt(pid).is_some_and(|x| x.op == Op::If) {
                        out.push(pid);
                        if out.len() >= IF_CANDIDATES {
                            break;
                        }
                    }
                }
                parent
            }
            Op::If | Op::Switch { .. } | Op::Merge | Op::Region => n.input_opt(0),
            _ => None,
        };
        match next {
            Some(x) => cur = x,
            None => break,
        }
    }
    out
}

/// Which projection of an `If` (`projs`) dominates the control node `c`:
/// `Some(0)` / `Some(1)`, or `None` (neither, or the walk budget is spent).
fn dominated_side(
    graph: &Graph,
    users: &[Vec<NodeId>],
    cache: &mut FxHashMap<NodeId, FxHashSet<NodeId>>,
    projs: [NodeId; 2],
    c: NodeId,
) -> Option<usize> {
    let mut dom = [false; 2];
    for (s, &p) in projs.iter().enumerate() {
        if !cache.contains_key(&p) {
            if cache.len() >= DOMINANCE_WALKS {
                return None;
            }
            let set = control_not_dominated_by(graph, users, p);
            cache.insert(p, set);
        }
        dom[s] = !cache.get(&p)?.contains(&c);
    }
    match dom {
        [true, false] => Some(0),
        [false, true] => Some(1),
        _ => None,
    }
}

/// The condition of the `If` that decides the boolean φ `phi`, and whether
/// the φ is that condition (`true`: `1` on the true edge) or its negation.
fn deciding_if(
    graph: &Graph,
    users: &[Vec<NodeId>],
    reach: &FxHashSet<NodeId>,
    cache: &mut FxHashMap<NodeId, FxHashSet<NodeId>>,
    phi: NodeId,
) -> Option<(NodeId, bool, [NodeId; 2])> {
    let p = graph.node_opt(phi)?;
    let m = p.input_opt(0)?;
    let mn = graph.node_opt(m)?;
    let preds: Vec<NodeId> = mn.inputs.iter().copied().collect();
    let mut values: Vec<i64> = Vec::with_capacity(preds.len());
    for v in p.phi_value_inputs() {
        values.push(int_const_of(graph, v?)?);
    }
    if values.len() != preds.len() || preds.iter().any(|&c| c == NO_NODE || !reach.contains(&c)) {
        return None;
    }
    let first = *preds.first()?;
    for iff in dominating_if_candidates(graph, first) {
        let Some(n) = graph.node_opt(iff) else {
            continue;
        };
        if n.inputs.len() != 2 {
            continue;
        }
        let Some(cond) = n.input_opt(1) else {
            continue;
        };
        let Some(cn) = graph.node_opt(cond) else {
            continue;
        };
        if cn.ty != IrType::Int || is_jump_entered_flag(&cn.op) || matches!(cn.op, Op::Const(_)) {
            continue;
        }
        let Some(projs) = if_projections(graph, users, iff) else {
            continue;
        };
        let mut side_val: [Option<i64>; 2] = [None, None];
        let mut ok = true;
        for (&c, &v) in preds.iter().zip(values.iter()) {
            let Some(side) = dominated_side(graph, users, cache, projs, c) else {
                ok = false;
                break;
            };
            match side_val[side] {
                None => side_val[side] = Some(v),
                Some(w) if w == v => {}
                Some(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        match side_val {
            [Some(1), Some(0)] => return Some((cond, true, projs)),
            [Some(0), Some(1)] => return Some((cond, false, projs)),
            _ => {}
        }
    }
    None
}

/// The opaque OSR arms of the graph: each `Proj(0)` of an `If(OsrEntryFlag)`.
fn opaque_osr_arms(graph: &Graph) -> Vec<NodeId> {
    graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            n.op == Op::Proj(0)
                && n.ty == IrType::Control
                && n.input_opt(0)
                    .and_then(|i| graph.node_opt(i))
                    .filter(|i| i.op == Op::If)
                    .and_then(|i| i.input_opt(1))
                    .and_then(|f| graph.node_opt(f))
                    .is_some_and(|f| matches!(f.op, Op::OsrEntryFlag { .. }))
        })
        .map(|(id, _)| id as NodeId)
        .collect()
}

/// Review R1: does an opaque OSR arm lie between the deciding `If` (`projs`)
/// and the join -- dominated by one of its projections, with the join
/// forward-reachable from it? The replacement would then be live across the
/// arm's entry and the lowering would withhold it. `true` (refuse) also when
/// the dominance budget is spent.
fn crosses_opaque_osr_arm(
    graph: &Graph,
    users: &[Vec<NodeId>],
    cache: &mut FxHashMap<NodeId, FxHashSet<NodeId>>,
    forward: &mut FxHashMap<NodeId, FxHashSet<NodeId>>,
    arms: &[NodeId],
    projs: [NodeId; 2],
    join: NodeId,
) -> bool {
    for &arm in arms {
        let mut inside = false;
        for &p in &projs {
            if !cache.contains_key(&p) {
                if cache.len() >= DOMINANCE_WALKS {
                    return true;
                }
                let set = control_not_dominated_by(graph, users, p);
                cache.insert(p, set);
            }
            match cache.get(&p) {
                Some(set) if !set.contains(&arm) => inside = true,
                Some(_) => {}
                None => return true,
            }
        }
        if !inside {
            continue;
        }
        let reached = forward
            .entry(arm)
            .or_insert_with(|| forward_control_closure(graph, users, arm));
        if reached.contains(&join) {
            return true;
        }
    }
    false
}

/// The node equal to `c != 0` (`positive`) or `c == 0`, reusing `c` or
/// negating its compare where that is exact.
fn boolean_of(graph: &mut Graph, cond: NodeId, positive: bool, pc: Option<usize>) -> NodeId {
    if positive {
        if known_boolean(graph, cond, BOOL_DEPTH) {
            return cond;
        }
        let zero = int_const_node(graph, 0);
        return graph.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cond, zero], pc);
    }
    if let Some((cc, a, b)) = negatable_cmp(graph, cond) {
        return graph.add(Op::Cmp(cc.negate()), IrType::Int, vec![a, b], pc);
    }
    let zero = int_const_node(graph, 0);
    graph.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cond, zero], pc)
}

// ── The boolean compare ───────────────────────────────────────────────

/// What a compare of a boolean against a constant is.
enum BoolRewrite {
    /// The boolean itself.
    Same(NodeId),
    /// The boolean compare `Cmp(cc, a, b)` (already negated).
    Negated(CmpOp, NodeId, NodeId),
    /// A constant.
    Const(i64),
}

fn boolean_compare_rewrite(graph: &Graph, id: NodeId) -> Option<BoolRewrite> {
    let n = graph.node_opt(id)?;
    let Op::Cmp(cc) = n.op else {
        return None;
    };
    if n.ty != IrType::Int || n.inputs.len() != 2 {
        return None;
    }
    let (a, b) = (n.input_opt(0)?, n.input_opt(1)?);
    let (x, cc, k) = match (int_const_of(graph, b), int_const_of(graph, a)) {
        (Some(vb), Some(va)) => {
            return Some(BoolRewrite::Const(i64::from(cmp_holds(
                cc,
                va as i32,
                vb as i32,
            ))));
        }
        (Some(k), None) => (a, cc, k),
        (None, Some(k)) => (b, cc.swapped(), k),
        _ => return None,
    };
    if !known_boolean(graph, x, BOOL_DEPTH) {
        return None;
    }
    let k = k as i32;
    match (cmp_holds(cc, 0, k), cmp_holds(cc, 1, k)) {
        (false, true) => Some(BoolRewrite::Same(x)),
        (true, false) => {
            let (inner, p, q) = negatable_cmp(graph, x)?;
            Some(BoolRewrite::Negated(inner.negate(), p, q))
        }
        (true, true) => Some(BoolRewrite::Const(1)),
        (false, false) => Some(BoolRewrite::Const(0)),
    }
}

/// Rewrite every `Cmp(cc, B, k)` of a known boolean `B` (see the module
/// notes). Returns how many compares were replaced.
fn simplify_boolean_compares(graph: &mut Graph) -> usize {
    let len = graph.nodes.len();
    let mut changed = 0usize;
    for id in 0..len {
        let id = id as NodeId;
        let Some(rewrite) = boolean_compare_rewrite(graph, id) else {
            continue;
        };
        let pc = graph.nodes[id as usize].bytecode_pc;
        let replacement = match rewrite {
            BoolRewrite::Same(x) => x,
            BoolRewrite::Negated(cc, a, b) => graph.add(Op::Cmp(cc), IrType::Int, vec![a, b], pc),
            BoolRewrite::Const(v) => int_const_node(graph, v),
        };
        if replacement == id {
            continue;
        }
        graph.replace_all_uses(id, replacement);
        graph.kill(id);
        changed += 1;
    }
    changed
}

/// When `x` is a loop-carried int induction variable (plus optional constant
/// add/sub offsets) whose initial value and constant stride both preserve all bits
/// of a low-bit power-of-two mask `mask`, return `(x + offset) & mask` as a
/// constant. Exact even across 32-bit wrap because `2^32 & mask == 0`.
fn iv_masked_const(graph: &Graph, mut cur: NodeId, mask: i64) -> Option<i64> {
    if mask <= 0 || i64::from(mask as i32) != mask {
        return None;
    }
    let m = mask as u32;
    if (m & m.wrapping_add(1)) != 0 {
        return None;
    }
    let mut offset = 0i32;
    for _ in 0..8 {
        let n = graph.node_opt(cur)?;
        if n.ty != IrType::Int || n.inputs.len() != 2 {
            break;
        }
        match n.op {
            Op::Add => match (int_const_of(graph, n.inputs[1]), int_const_of(graph, n.inputs[0])) {
                (Some(k), _) => {
                    offset = offset.wrapping_add(k as i32);
                    cur = n.inputs[0];
                }
                (None, Some(k)) => {
                    offset = offset.wrapping_add(k as i32);
                    cur = n.inputs[1];
                }
                (None, None) => break,
            },
            Op::Sub => {
                if let Some(k) = int_const_of(graph, n.inputs[1]) {
                    offset = offset.wrapping_sub(k as i32);
                    cur = n.inputs[0];
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    let pn = graph.node_opt(cur)?;
    if pn.op != Op::Phi || pn.ty != IrType::Int || pn.inputs.len() != 3 {
        return None;
    }
    let c0 = int_const_of(graph, pn.inputs[1])? as i32;
    let bn = graph.node_opt(pn.inputs[2])?;
    if bn.ty != IrType::Int || bn.inputs.len() != 2 {
        return None;
    }
    let step = match (&bn.op, bn.inputs.as_slice()) {
        (Op::Add, [a, b]) if *a == cur => int_const_of(graph, *b)? as i32,
        (Op::Add, [a, b]) if *b == cur => int_const_of(graph, *a)? as i32,
        (Op::Sub, [a, b]) if *a == cur => (int_const_of(graph, *b)? as i32).wrapping_neg(),
        _ => return None,
    };
    if (step as u32 & m) != 0 {
        return None;
    }
    Some(i64::from((c0.wrapping_add(offset) as u32 & m) as i32))
}

/// `And(B, 1)` / `And(1, B)` of a known boolean `B` (a compare, a `0`/`1`
/// constant, a φ of those, or another such mask) is `B`: the `boolean`
/// return narrowing a spliced `ireturn` leaves on a value that is already
/// `0` or `1`. Returns how many masks were replaced. Exact: `B & 1 == B` for
/// `B` in `{0, 1}`.
fn fold_boolean_masks(graph: &mut Graph) -> usize {
    let len = graph.nodes.len();
    let mut changed = 0usize;
    for id in 0..len {
        let id = id as NodeId;
        let Some(n) = graph.node_opt(id) else {
            continue;
        };
        if n.op != Op::And || n.ty != IrType::Int || n.inputs.len() != 2 {
            continue;
        }
        let (a, b) = (n.inputs[0], n.inputs[1]);
        let (x, mask) = match (int_const_of(graph, a), int_const_of(graph, b)) {
            (None, Some(m)) => (a, m),
            (Some(m), None) => (b, m),
            _ => continue,
        };
        if let Some(folded) = iv_masked_const(graph, x, mask) {
            let k = int_const_node(graph, folded);
            if k != id {
                graph.replace_all_uses(id, k);
                graph.kill(id);
                changed += 1;
                continue;
            }
        }
        if mask != 1 || x == id || !known_boolean(graph, x, BOOL_DEPTH) {
            continue;
        }
        graph.replace_all_uses(id, x);
        graph.kill(id);
        changed += 1;
    }
    changed
}

// ── The empty diamond ─────────────────────────────────────────────────

/// One empty diamond's collapse, decided before any mutation.
struct DiamondPlan {
    iff: NodeId,
    /// The `If`'s control: the join's new input.
    ctrl: NodeId,
    merge: NodeId,
    /// The join's input positions of the two arms (`j0` takes `ctrl`, `j1`
    /// goes).
    j0: usize,
    j1: usize,
    /// Both projections and the single-input merges between them and the join.
    chain: Vec<NodeId>,
}

/// From the projection `p`, follow single-input merges, each the only live
/// user of the node before it, to the multi-input `Merge` they end at:
/// `(join, the node naming it, every node on the way)`.
fn empty_arm(
    graph: &Graph,
    users: &[Vec<NodeId>],
    p: NodeId,
) -> Option<(NodeId, NodeId, Vec<NodeId>)> {
    let mut chain = vec![p];
    let mut cur = p;
    for _ in 0..8 {
        let live: Vec<NodeId> = users
            .get(cur as usize)?
            .iter()
            .copied()
            .filter(|&u| graph.node_opt(u).is_some_and(|n| n.op != Op::Dead))
            .collect();
        let [u] = live.as_slice() else {
            return None;
        };
        let u = *u;
        let un = graph.node_opt(u)?;
        if un.op != Op::Merge {
            return None;
        }
        if un.inputs.len() == 1 {
            chain.push(u);
            cur = u;
            continue;
        }
        return Some((u, cur, chain));
    }
    None
}

/// The one position of `x` in `slice`, or `None` (absent or repeated).
fn single_position(slice: &[NodeId], x: NodeId) -> Option<usize> {
    let mut found = None;
    for (j, &c) in slice.iter().enumerate() {
        if c == x {
            if found.is_some() {
                return None;
            }
            found = Some(j);
        }
    }
    found
}

fn plan_empty_diamond(
    graph: &Graph,
    users: &[Vec<NodeId>],
    retreating: &FxHashSet<NodeId>,
    iff: NodeId,
) -> Option<DiamondPlan> {
    let n = graph.node_opt(iff)?;
    if n.op != Op::If || n.inputs.len() != 2 {
        return None;
    }
    let ctrl = n.input_opt(0)?;
    let cn = graph.node_opt(ctrl)?;
    if cn.ty != IrType::Control || !matches!(cn.op, Op::Proj(_) | Op::Merge | Op::Region) {
        return None;
    }
    let cond = graph.node_opt(n.input_opt(1)?)?;
    if is_jump_entered_flag(&cond.op) {
        return None;
    }
    let projs = if_projections(graph, users, iff)?;
    let (m0, last0, mut chain) = empty_arm(graph, users, projs[0])?;
    let (m1, last1, chain1) = empty_arm(graph, users, projs[1])?;
    if m0 != m1 || retreating.contains(&m0) {
        return None;
    }
    let mn = graph.node_opt(m0)?;
    if mn.op != Op::Merge || mn.inputs.iter().any(|&c| c == ctrl) {
        return None;
    }
    let j0 = single_position(mn.inputs.as_slice(), last0)?;
    let j1 = single_position(mn.inputs.as_slice(), last1)?;
    if j0 == j1 {
        return None;
    }
    // Every φ at the join agrees on the two edges.
    for &u in users.get(m0 as usize)? {
        let Some(un) = graph.node_opt(u) else {
            continue;
        };
        if un.op != Op::Phi || un.input_opt(0) != Some(m0) {
            continue;
        }
        if un.inputs.len() != mn.inputs.len() + 1 {
            return None;
        }
        if un.inputs.get(j0 + 1) != un.inputs.get(j1 + 1) {
            return None;
        }
    }
    chain.extend(chain1);
    Some(DiamondPlan {
        iff,
        ctrl,
        merge: m0,
        j0,
        j1,
        chain,
    })
}

fn apply_empty_diamond(graph: &mut Graph, plan: DiamondPlan) {
    let Some(mn) = graph.node_opt(plan.merge) else {
        return;
    };
    let new_inputs: Vec<NodeId> = mn
        .inputs
        .iter()
        .enumerate()
        .filter(|&(j, _)| j != plan.j1)
        .map(|(j, &c)| if j == plan.j0 { plan.ctrl } else { c })
        .collect();
    let mut phis: Vec<NodeId> = graph
        .users_of(plan.merge)
        .into_iter()
        .filter(|&p| {
            graph
                .node_opt(p)
                .is_some_and(|n| n.op == Op::Phi && n.input_opt(0) == Some(plan.merge))
        })
        .collect();
    phis.sort_unstable();
    phis.dedup();
    for p in phis {
        let Some(pn) = graph.node_opt(p) else {
            continue;
        };
        let inputs: Vec<NodeId> = pn
            .inputs
            .iter()
            .enumerate()
            .filter(|&(k, _)| k != plan.j1 + 1)
            .map(|(_, &v)| v)
            .collect();
        graph.set_inputs(p, inputs);
    }
    graph.set_inputs(plan.merge, new_inputs);
    for c in plan.chain {
        graph.kill(c);
    }
    graph.kill(plan.iff);
}

/// Collapse every empty diamond (see the module notes). Returns how many.
fn collapse_empty_diamonds(graph: &mut Graph) -> usize {
    let users = build_users(graph);
    let Some(retreating) = retreating_edge_targets(graph, &users) else {
        return 0;
    };
    let mut plans: Vec<DiamondPlan> = Vec::new();
    // One plan per join: a second would read input positions the first moves.
    let mut joins: FxHashSet<NodeId> = FxHashSet::default();
    for id in 0..graph.nodes.len() {
        if let Some(plan) = plan_empty_diamond(graph, &users, &retreating, id as NodeId) {
            if joins.insert(plan.merge) {
                plans.push(plan);
            }
        }
    }
    let n = plans.len();
    for plan in plans {
        apply_empty_diamond(graph, plan);
    }
    n
}

// ── The branch-implied `If` ───────────────────────────────────────────

/// Walk up the single-predecessor control chain from `ctrl` for an `If` edge
/// that decides `cond`: `Some(true)` / `Some(false)` for the value `cond`'s
/// `If` would test, `None` when no edge on the chain decides it.
pub(super) fn implied_by_dominating_edge(
    graph: &Graph,
    ctrl: NodeId,
    cond: NodeId,
) -> Option<bool> {
    let c = graph.node_opt(cond)?;
    let want = match c.op {
        Op::Cmp(cc) if c.inputs.len() == 2 => Some((cc, c.inputs[0], c.inputs[1])),
        _ => None,
    };
    let mut cur = ctrl;
    for _ in 0..WALK_BUDGET {
        let cn = graph.node_opt(cur)?;
        match cn.op {
            Op::Proj(k) => {
                let iff_id = cn.input_opt(0)?;
                let iff = graph.node_opt(iff_id)?;
                if iff.op != Op::If {
                    return None;
                }
                let c2_id = iff.input_opt(1)?;
                let c2 = graph.node_opt(c2_id)?;
                if is_jump_entered_flag(&c2.op) {
                    return None;
                }
                if k <= 1 {
                    if c2_id == cond {
                        return Some(k == 0);
                    }
                    if let (Some((cc, a, b)), Op::Cmp(cc2)) = (want, &c2.op) {
                        if c2.inputs.len() == 2 {
                            let held = if k == 0 { *cc2 } else { cc2.negate() };
                            let (x, y) = (c2.inputs[0], c2.inputs[1]);
                            let held_ab = if x == a && y == b {
                                Some(held)
                            } else if x == b && y == a {
                                Some(held.swapped())
                            } else {
                                None
                            };
                            if let Some(v) = held_ab.and_then(|h| cmp_implies(h, cc)) {
                                return Some(v);
                            }
                        }
                    }
                }
                cur = iff.input_opt(0)?;
            }
            Op::Merge | Op::Region if cn.inputs.len() == 1 => cur = cn.input_opt(0)?,
            _ => return None,
        }
    }
    None
}

/// Give every `If` a dominating edge decides a constant condition. Returns
/// how many.
fn decide_branch_implied_ifs(graph: &mut Graph) -> usize {
    let mut decided: Vec<(NodeId, bool)> = Vec::new();
    for (id, n) in graph.nodes.iter().enumerate() {
        if n.op != Op::If || n.inputs.len() != 2 {
            continue;
        }
        let (Some(ctrl), Some(cond)) = (n.input_opt(0), n.input_opt(1)) else {
            continue;
        };
        let Some(c) = graph.node_opt(cond) else {
            continue;
        };
        if matches!(c.op, Op::Const(_)) || is_jump_entered_flag(&c.op) {
            continue;
        }
        if let Some(v) = implied_by_dominating_edge(graph, ctrl, cond) {
            decided.push((id as NodeId, v));
        }
    }
    if decided.is_empty() {
        return 0;
    }
    let one = int_const_node(graph, 1);
    let zero = int_const_node(graph, 0);
    for &(iff, v) in &decided {
        graph.set_input(iff, 1, if v { one } else { zero });
    }
    decided.len()
}

fn is_ref_null_const(graph: &Graph, id: NodeId) -> bool {
    graph
        .node_opt(id)
        .is_some_and(|n| n.op == Op::Const(0) && n.ty == IrType::Ref)
}

/// Build an `IrType::Int` `0`/`1` φ mirroring whether `phi` (`IrType::Ref`) is
/// non-null on each path, when every leaf input is either `Const(0)` (null) or
/// a provably non-null allocation (`Op::New` / `Op::NewArray`).
fn build_is_non_null_phi(
    graph: &mut Graph,
    phi: NodeId,
    cache: &mut FxHashMap<NodeId, NodeId>,
    depth: u32,
) -> Option<NodeId> {
    if let Some(&cached) = cache.get(&phi) {
        return Some(cached);
    }
    if depth >= BOOL_DEPTH {
        return None;
    }
    let (merge, pc, value_inputs) = {
        let p = graph.node_opt(phi)?;
        if p.op != Op::Phi || p.ty != IrType::Ref || p.inputs.len() < 2 {
            return None;
        }
        (p.inputs[0], p.bytecode_pc, p.inputs[1..].to_vec())
    };
    let mut mapped = Vec::with_capacity(value_inputs.len() + 1);
    mapped.push(merge);
    let mut saw_null = false;
    let mut saw_non_null = false;
    for v in value_inputs {
        if v == phi || v == NO_NODE {
            return None;
        }
        if is_ref_null_const(graph, v) {
            saw_null = true;
            mapped.push(int_const_node(graph, 0));
        } else if matches!(
            graph.node_opt(v).map(|n| &n.op),
            Some(Op::New { .. } | Op::NewArray { .. })
        ) {
            saw_non_null = true;
            mapped.push(int_const_node(graph, 1));
        } else if matches!(
            graph.node_opt(v).map(|n| (&n.op, n.ty)),
            Some((Op::Phi, IrType::Ref))
        ) {
            let inner = build_is_non_null_phi(graph, v, cache, depth + 1)?;
            saw_null = true;
            saw_non_null = true;
            mapped.push(inner);
        } else {
            return None;
        }
    }
    if !saw_null || !saw_non_null {
        return None;
    }
    let int_phi = graph.add(Op::Phi, IrType::Int, mapped, pc);
    cache.insert(phi, int_phi);
    Some(int_phi)
}

/// Replace `Cmp(Eq|Ne, phi, null)` with `Cmp(Eq|Ne, is_non_null_phi, 0)` when
/// `phi` merges `null` and fresh allocations, freeing `phi` from the compare so
/// `bool_branch` / `split_if` and escape analysis can reason about it.
fn fold_null_checked_ref_phis(graph: &mut Graph) -> usize {
    let mut candidates: Vec<(NodeId, NodeId)> = Vec::new();
    for (id, n) in graph.nodes.iter().enumerate() {
        let Op::Cmp(cc) = n.op else {
            continue;
        };
        if !matches!(cc, CmpOp::Eq | CmpOp::Ne) || n.inputs.len() != 2 {
            continue;
        }
        let (a, b) = (n.inputs[0], n.inputs[1]);
        let phi = if is_ref_null_const(graph, b) {
            a
        } else if is_ref_null_const(graph, a) {
            b
        } else {
            continue;
        };
        if matches!(
            graph.node_opt(phi).map(|p| (&p.op, p.ty)),
            Some((Op::Phi, IrType::Ref))
        ) {
            candidates.push((id as NodeId, phi));
        }
    }
    if candidates.is_empty() {
        return 0;
    }
    let mut cache: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut rewritten = 0usize;
    for (cmp_id, phi) in candidates {
        let Some(int_phi) = build_is_non_null_phi(graph, phi, &mut cache, 0) else {
            continue;
        };
        let zero = int_const_node(graph, 0);
        graph.set_input(cmp_id, 0, int_phi);
        graph.set_input(cmp_id, 1, zero);
        rewritten += 1;
    }
    rewritten
}

fn ctrl_has_jump_entered_pred(graph: &Graph, ctrl: NodeId) -> bool {
    let Some(cn) = graph.node_opt(ctrl) else {
        return false;
    };
    match cn.op {
        Op::Proj(_) => cn
            .input_opt(0)
            .and_then(|iff| graph.node_opt(iff))
            .filter(|iff| iff.op == Op::If)
            .and_then(|iff| iff.input_opt(1))
            .and_then(|cond| graph.node_opt(cond))
            .is_some_and(|cond| is_jump_entered_flag(&cond.op)),
        _ => false,
    }
}

/// Fold `if (recv.f == P) { acc += P; recv.f = 0; }` (where `P` is a power
/// of two and `recv.f` is a non-escaping allocation's zero-initialized `Int`
/// field incremented by `1` immediately before the branch) into branch-free
/// `recv.f = (cnt + 1) & (P - 1)` and `acc += (cnt + 1) & P`.
fn fold_pow2_reset_diamonds(graph: &mut Graph) -> usize {
    use crate::ir::MemKind;
    let users = build_users(graph);
    let Some(retreating) = retreating_edge_targets(graph, &users) else {
        return 0;
    };
    struct Pow2ResetPlan {
        iff: NodeId,
        ctrl: NodeId,
        merge: NodeId,
        eq_idx: usize,
        p: i32,
        next_cnt: NodeId,
        cnt_st: NodeId,
        st_zero: NodeId,
        mem_phi: NodeId,
        val_phi: Option<(NodeId, NodeId, bool)>, // (phi, ne_acc, is_long)
        eq_kill: Vec<NodeId>,
        ne_kill: Vec<NodeId>,
    }
    let mut plans: Vec<Pow2ResetPlan> = Vec::new();
    let mut used_merges: FxHashSet<NodeId> = FxHashSet::default();

    for id in 0..graph.nodes.len() {
        let iff = id as NodeId;
        let Some(n) = graph.node_opt(iff) else {
            continue;
        };
        if n.op != Op::If || n.inputs.len() != 2 {
            continue;
        }
        let ctrl = n.inputs[0];
        let cond_id = n.inputs[1];
        let Some(cond) = graph.node_opt(cond_id) else {
            continue;
        };
        if is_jump_entered_flag(&cond.op) {
            continue;
        }
        let Op::Cmp(cc) = cond.op else {
            continue;
        };
        if !matches!(cc, CmpOp::Eq | CmpOp::Ne) || cond.inputs.len() != 2 {
            continue;
        }
        let (cmp_lhs, p_i64) = match (
            int_const_of(graph, cond.inputs[1]),
            int_const_of(graph, cond.inputs[0]),
        ) {
            (Some(v), _) => (cond.inputs[0], v),
            (None, Some(v)) => (cond.inputs[1], v),
            _ => continue,
        };
        let Ok(p) = i32::try_from(p_i64) else {
            continue;
        };
        if p < 2 || (p as u32 & (p as u32 - 1)) != 0 || p > (1 << 29) {
            continue;
        }
        let Some(projs) = if_projections(graph, &users, iff) else {
            continue;
        };
        let (eq_proj, ne_proj) = if cc == CmpOp::Eq {
            (projs[0], projs[1])
        } else {
            (projs[1], projs[0])
        };
        let Some((merge, ne_last, ne_chain)) = empty_arm(graph, &users, ne_proj) else {
            continue;
        };
        if retreating.contains(&merge) || used_merges.contains(&merge) {
            continue;
        }
        let Some(mn) = graph.node_opt(merge) else {
            continue;
        };
        if mn.inputs.len() != 2 {
            continue;
        }
        // Walk the eq_proj control chain to `merge`, collecting internal control nodes.
        let mut eq_ctrls = vec![eq_proj];
        let mut eq_cur = eq_proj;
        let mut eq_last = NO_NODE;
        for _ in 0..8 {
            let mut single_merges: Vec<NodeId> = Vec::new();
            let mut hits_merge = false;
            for &u in users.get(eq_cur as usize).map_or(&[][..], Vec::as_slice) {
                let Some(un) = graph.node_opt(u) else {
                    continue;
                };
                if un.op == Op::Merge {
                    if u == merge {
                        hits_merge = true;
                    } else if un.inputs.len() == 1 {
                        single_merges.push(u);
                    }
                }
            }
            if hits_merge && single_merges.is_empty() {
                eq_last = eq_cur;
                break;
            }
            if !hits_merge && single_merges.len() == 1 {
                let next_c = single_merges[0];
                eq_ctrls.push(next_c);
                eq_cur = next_c;
                continue;
            }
            break;
        }
        if eq_last == NO_NODE
            || eq_last == ne_last
            || eq_ctrls.iter().any(|&c| ctrl_has_jump_entered_pred(graph, c))
            || ne_chain.iter().any(|&c| ctrl_has_jump_entered_pred(graph, c))
        {
            continue;
        }
        let Some(ne_idx) = single_position(mn.inputs.as_slice(), ne_last) else {
            continue;
        };
        let Some(eq_idx) = single_position(mn.inputs.as_slice(), eq_last) else {
            continue;
        };
        if eq_idx == ne_idx {
            continue;
        }

        // Find the single Memory Phi on `merge` and identify `(cnt_st, st_zero)`.
        let mut mem_phi = NO_NODE;
        let mut cnt_st = NO_NODE;
        let mut st_zero = NO_NODE;
        let mut phis_ok = true;
        let mut val_phi: Option<(NodeId, NodeId, bool)> = None;
        let mut eq_ctrl_loads: FxHashSet<NodeId> = FxHashSet::default();
        for &u in users.get(merge as usize).map_or(&[][..], Vec::as_slice) {
            let Some(un) = graph.node_opt(u) else {
                continue;
            };
            if un.op == Op::Dead || un.op != Op::Phi || un.input_opt(0) != Some(merge) {
                continue;
            }
            if un.inputs.len() != 3 {
                phis_ok = false;
                break;
            }
            if un.ty == IrType::Memory {
                if mem_phi != NO_NODE {
                    phis_ok = false;
                    break;
                }
                mem_phi = u;
                cnt_st = un.inputs[1 + ne_idx];
                st_zero = un.inputs[1 + eq_idx];
            } else {
                let v_ne = un.inputs[1 + ne_idx];
                let v_eq = un.inputs[1 + eq_idx];
                if v_ne == v_eq {
                    continue;
                }
                if val_phi.is_some() || !matches!(un.ty, IrType::Int | IrType::Long) {
                    phis_ok = false;
                    break;
                }
                val_phi = Some((u, v_eq, un.ty == IrType::Long));
            }
        }
        if !phis_ok || mem_phi == NO_NODE {
            continue;
        }
        let (Some(cst), Some(zst)) = (graph.node_opt(cnt_st), graph.node_opt(st_zero)) else {
            continue;
        };
        if cst.op != Op::Store(MemKind::Int)
            || zst.op != Op::Store(MemKind::Int)
            || cst.inputs.len() < 5
            || zst.inputs.len() < 5
            || cst.inputs[0] != ctrl
            || !eq_ctrls.contains(&zst.inputs[0])
            || int_const_of(graph, zst.inputs[4]) != Some(0)
        {
            continue;
        }
        let (recv, count_idx, next_cnt) = (cst.inputs[2], cst.inputs[3], cst.inputs[4]);
        if zst.inputs[2] != recv || zst.inputs[3] != count_idx {
            continue;
        }
        let Some(ncn) = graph.node_opt(next_cnt) else {
            continue;
        };
        if ncn.op != Op::Add || ncn.ty != IrType::Int || ncn.inputs.len() != 2 {
            continue;
        }
        let cnt = if int_const_of(graph, ncn.inputs[1]) == Some(1) {
            ncn.inputs[0]
        } else if int_const_of(graph, ncn.inputs[0]) == Some(1) {
            ncn.inputs[1]
        } else {
            continue;
        };
        let Some(cnt_node) = graph.node_opt(cnt) else {
            continue;
        };
        if cnt_node.op != Op::Load(MemKind::Int)
            || cnt_node.inputs.len() < 4
            || cnt_node.inputs[2] != recv
            || cnt_node.inputs[3] != count_idx
        {
            continue;
        }
        // `cmp_lhs` must be `next_cnt` or a Load of `(recv, count_idx)` after `cnt_st`.
        let cmp_ok = cmp_lhs == next_cnt
            || graph.node_opt(cmp_lhs).is_some_and(|ln| {
                ln.op == Op::Load(MemKind::Int)
                    && ln.inputs.len() >= 4
                    && ln.inputs[0] == ctrl
                    && ln.inputs[1] == cnt_st
                    && ln.inputs[2] == recv
                    && ln.inputs[3] == count_idx
            });
        if !cmp_ok {
            continue;
        }
        // Verify `recv` is a non-escaping Op::New whose only writes to `(recv, count_idx)`
        // outside `{cnt_st, st_zero}` are in `[0, p)`.
        let Some(rn) = graph.node_opt(recv) else {
            continue;
        };
        if !matches!(rn.op, Op::New { .. }) {
            continue;
        }
        let mut recv_safe = true;
        for &ru in users.get(recv as usize).map_or(&[][..], Vec::as_slice) {
            let Some(run) = graph.node_opt(ru) else {
                continue;
            };
            match run.op {
                Op::Dead => {}
                Op::Load(_) | Op::ExactClassIs { .. } | Op::Guard { .. } => {}
                Op::Cmp(_) => {
                    if !run.inputs.iter().any(|&i| is_ref_null_const(graph, i)) {
                        recv_safe = false;
                        break;
                    }
                }
                Op::Store(_) => {
                    if run.inputs.len() < 5 || run.inputs[2] != recv || run.inputs[4] == recv {
                        recv_safe = false;
                        break;
                    }
                    if run.inputs[3] == count_idx && ru != cnt_st && ru != st_zero {
                        if !int_const_of(graph, run.inputs[4])
                            .is_some_and(|c| (0..i64::from(p)).contains(&c))
                        {
                            recv_safe = false;
                            break;
                        }
                    }
                }
                _ => {
                    recv_safe = false;
                    break;
                }
            }
        }
        if !recv_safe {
            continue;
        }
        // Check every node anchored on `eq_ctrls` is an allowed load/guard/`st_zero`.
        let mut eq_arm_nodes: Vec<NodeId> = Vec::new();
        let mut eq_arm_ok = true;
        for &ec in &eq_ctrls {
            for &u in users.get(ec as usize).map_or(&[][..], Vec::as_slice) {
                let Some(un) = graph.node_opt(u) else {
                    continue;
                };
                match un.op {
                    Op::Dead => {}
                    Op::Merge if eq_ctrls.contains(&u) || u == merge => {}
                    Op::Store(MemKind::Int) if u == st_zero => {}
                    Op::Load(MemKind::Int)
                        if un.inputs.len() >= 4
                            && un.inputs[2] == recv
                            && un.inputs[3] == count_idx =>
                    {
                        eq_ctrl_loads.insert(u);
                        eq_arm_nodes.push(u);
                    }
                    Op::Guard { .. } if un.inputs.len() >= 2 => {
                        let gc = un.inputs[1];
                        let guard_ok = int_const_of(graph, gc) == Some(1)
                            || graph.node_opt(gc).is_some_and(|gn| match gn.op {
                                Op::ExactClassIs { .. } => gn.inputs.first() == Some(&recv),
                                Op::Cmp(gcc) if gn.inputs.len() == 2 => {
                                    let (a, b) = (gn.inputs[0], gn.inputs[1]);
                                    match (int_const_of(graph, a), int_const_of(graph, b)) {
                                        (Some(av), Some(bv)) => cmp_holds(gcc, av as i32, bv as i32),
                                        (Some(0), None) => {
                                            matches!(gcc, CmpOp::Le | CmpOp::Lt)
                                                && (b == next_cnt || b == cmp_lhs || eq_ctrl_loads.contains(&b))
                                        }
                                        (None, Some(0)) => {
                                            matches!(gcc, CmpOp::Ge | CmpOp::Gt)
                                                && (a == next_cnt || a == cmp_lhs || eq_ctrl_loads.contains(&a))
                                        }
                                        _ if gcc == CmpOp::Ne => {
                                            (a == recv && is_ref_null_const(graph, b))
                                                || (b == recv && is_ref_null_const(graph, a))
                                        }
                                        _ => false,
                                    }
                                }
                                _ => false,
                            });
                        if !guard_ok {
                            eq_arm_ok = false;
                            break;
                        }
                        eq_arm_nodes.push(u);
                    }
                    _ => {
                        eq_arm_ok = false;
                        break;
                    }
                }
            }
            if !eq_arm_ok {
                break;
            }
        }
        if !eq_arm_ok {
            continue;
        }
        // Check that `val_phi` (if present) adds `P` (or the `eq` load/next_cnt) to `v_ne`.
        let final_val_phi = if let Some((phi, v_eq, is_long)) = val_phi {
            let Some(pn) = graph.node_opt(phi) else {
                continue;
            };
            let v_ne = pn.inputs[1 + ne_idx];
            let Some(addn) = graph.node_opt(v_eq) else {
                continue;
            };
            if addn.op != Op::Add || addn.inputs.len() != 2 {
                continue;
            }
            let step = if addn.inputs[0] == v_ne {
                addn.inputs[1]
            } else if addn.inputs[1] == v_ne {
                addn.inputs[0]
            } else {
                continue;
            };
            let unwrap_step = if is_long {
                graph.node_opt(step).and_then(|sn| {
                    (sn.op == Op::I2L && sn.inputs.len() == 1).then_some(sn.inputs[0])
                })
            } else {
                Some(step)
            };
            let step_ok = unwrap_step.is_some_and(|s| {
                s == next_cnt
                    || s == cmp_lhs
                    || eq_ctrl_loads.contains(&s)
                    || int_const_of(graph, s) == Some(i64::from(p))
            }) || (is_long
                && graph
                    .node_opt(step)
                    .is_some_and(|sn| sn.op == Op::Const(i64::from(p)) && sn.ty == IrType::Long));
            if !step_ok {
                continue;
            }
            eq_arm_nodes.push(v_eq);
            Some((phi, v_ne, is_long))
        } else {
            None
        };
        // No safepoint may name killed `eq_ctrl_loads` / `v_eq` unless we skip when named.
        let eq_loads_named_in_sp = graph.safepoints.iter().any(|sp| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|s| eq_ctrl_loads.contains(s))
        });
        if eq_loads_named_in_sp {
            continue;
        }
        used_merges.insert(merge);
        eq_arm_nodes.extend(eq_ctrls);
        eq_arm_nodes.push(st_zero);
        plans.push(Pow2ResetPlan {
            iff,
            ctrl,
            merge,
            eq_idx,
            p,
            next_cnt,
            cnt_st,
            st_zero,
            mem_phi,
            val_phi: final_val_phi,
            eq_kill: eq_arm_nodes,
            ne_kill: ne_chain,
        });
    }

    let count = plans.len();
    for plan in plans {
        let mask_cnt = int_const_node(graph, i64::from(plan.p - 1));
        let wrapped = graph.add(
            Op::And,
            IrType::Int,
            vec![plan.next_cnt, mask_cnt],
            graph.node_opt(plan.cnt_st).and_then(|n| n.bytecode_pc),
        );
        graph.set_input(plan.cnt_st, 4, wrapped);
        if let Some((phi, v_ne, is_long)) = plan.val_phi {
            let mask_p = int_const_node(graph, i64::from(plan.p));
            let inc_i = graph.add(Op::And, IrType::Int, vec![plan.next_cnt, mask_p], None);
            let inc = if is_long {
                graph.add(Op::I2L, IrType::Long, vec![inc_i], None)
            } else {
                inc_i
            };
            let new_acc = graph.add(
                Op::Add,
                if is_long { IrType::Long } else { IrType::Int },
                vec![v_ne, inc],
                None,
            );
            graph.replace_all_uses(phi, new_acc);
            graph.kill(phi);
        }
        let _ = (plan.eq_idx, plan.st_zero);
        graph.replace_all_uses(plan.mem_phi, plan.cnt_st);
        graph.kill(plan.mem_phi);
        graph.replace_all_uses(plan.merge, plan.ctrl);
        graph.kill(plan.merge);
        for k in plan.eq_kill {
            graph.kill(k);
        }
        for k in plan.ne_kill {
            graph.kill(k);
        }
        graph.kill(plan.iff);
    }
    if count > 0 {
        super::eliminate_dead_nodes(graph);
    }
    count
}

#[cfg(test)]
mod tests;
