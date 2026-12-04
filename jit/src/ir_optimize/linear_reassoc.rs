// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! j27 wave 1 (lane LOOPCG; page
//! `docs/feature-designs/jit-ir-optimizations.md`,
//! "Reassociation of an unrolled accumulation"): rewrite an `int` / `long`
//! tree of adds, subtracts, negations and constant scalings as its linear form
//! `sum(k_j * leaf_j) + c`, when that form takes fewer nodes
//! (`CRATONVM_JIT_IR_LINEAR_REASSOC`, default ON, `=0` kill).
//!
//! # Why
//!
//! A loop the unroller copies four times carries `acc + i + (i+1) + (i+2) +
//! (i+3)` per main trip: seven adds, three of whose results the accumulator
//! lowering homes and reloads (`counterInt`'s body on the page, ~27
//! instructions for four iterations). Its linear form is `acc + (i << 2) + 6`,
//! three nodes. `COUNTER += 3` four times is `c + 12`. The round-17 affine
//! pass (`super::reassociate_affine`, `CRATONVM_JIT_REASSOC`, opt-in) handles
//! ONE root only and runs before the unroller, so it never sees either shape.
//! C2 reassociates the same sums (`AddNode::Ideal`'s constant pulling and its
//! loop-invariant reassociation).
//!
//! # The tree
//!
//! A *linear node* is an `int` / `long` `Add`, `Sub`, `Neg`, a `Mul` with
//! exactly one `Const` operand, or a `Shl` by a `Const` count. A linear node
//! is INTERIOR -- folded into its reader's form -- when its only reader (one
//! input slot in the whole graph) is a linear node of the same type that
//! expands that operand, and no safepoint snapshot names it. Every other
//! linear node is the TOP of its own tree; every other operand is a leaf
//! (constants fold into `c`). So the trees are disjoint, and a tree's interior
//! nodes are read by nothing outside it.
//!
//! # Why it is exact
//!
//! Java `int` / `long` `+`, `-`, unary `-` and `*` are arithmetic modulo
//! 2^32 / 2^64 (JLS 15.17.1, 15.18.2, 15.15.4), a commutative ring, and `x <<
//! s` is `x * 2^(s & 31)` (resp. `& 63`) in that ring (JLS 15.19). Every
//! coefficient and the constant are computed in the same ring (`w_add` /
//! `w_mul` / `w_neg` wrap at the type's width), so the rebuilt tree computes
//! the same value for every input. None of these ops can trap, read memory
//! or deopt, so their order and count are unobservable.
//!
//! # Why the frames stay right
//!
//! The top's readers, snapshot slots included, move to the rebuilt value
//! (`Graph::replace_all_uses`), which is the same value at every program
//! point the top was. An interior node is named by no snapshot (that is part
//! of the definition) and read by nothing outside the tree, so killing it
//! loses nothing a deopt or another node could ask for. A snapshot-named
//! intermediate -- every bytecode-level `x + 1` the builder's operand-stack
//! snapshots record -- stays a leaf and stays alive.
//!
//! # Why it never costs
//!
//! A tree is rewritten only when the rebuilt form needs strictly fewer
//! non-constant nodes than the tree's interior plus its top, so a simple
//! induction step `i + 4` (one node either way) or a one-use index `i + k` is
//! never touched, and the node-count side of the acceptance gate only ever
//! falls. Constants are interned (`ConstIntern`).

use super::{int_width, w_add, w_mul, w_neg, ConstIntern, FxHashMap};
use crate::ir::{CmpOp, Graph, IrType, NodeId, Op, NO_NODE};
use rustc_hash::FxHashSet;

/// At most this many distinct leaves per tree; a wider tree is left alone.
const MAX_TERMS: usize = 64;
/// At most this many linear nodes per tree (top included).
const MAX_TREE_NODES: usize = 256;

/// `CRATONVM_JIT_IR_LINEAR_REASSOC` (j27 wave 1, lane LOOPCG; performance,
/// **default ON**, `=0` kill): run [`reassociate_linear_trees`] after the loop
/// transforms. No `static`; read per compile.
pub(super) fn linear_reassoc_enabled() -> bool {
    true
}

/// What [`reassociate_linear_trees`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LinearReassocCensus {
    /// Trees rewritten.
    pub(super) trees: usize,
    /// Linear nodes those trees held (killed).
    pub(super) removed: usize,
    /// Non-constant nodes their rebuilt forms added.
    pub(super) added: usize,
}

/// One linear node, by its operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lin {
    Add(NodeId, NodeId),
    Sub(NodeId, NodeId),
    Neg(NodeId),
    /// `x * k` (a `Mul` by a constant, or a `Shl` by a constant count).
    Scale(NodeId, i64),
}

impl Lin {
    /// The operands this node's form expands.
    fn operands(self) -> ([NodeId; 2], usize) {
        match self {
            Lin::Add(a, b) | Lin::Sub(a, b) => ([a, b], 2),
            Lin::Neg(a) | Lin::Scale(a, _) => ([a, NO_NODE], 1),
        }
    }

    /// The coefficient each operand of [`Self::operands`] carries when the
    /// node itself carries `k`.
    fn coefs(self, k: i64, is_int: bool) -> [i64; 2] {
        match self {
            Lin::Add(..) => [k, k],
            Lin::Sub(..) => [k, w_neg(is_int, k)],
            Lin::Neg(_) => [w_neg(is_int, k), 0],
            Lin::Scale(_, s) => [w_mul(is_int, k, s), 0],
        }
    }
}

/// The value of an integer `Const` node, wrapped to the width (`is_int`).
fn const_of(graph: &Graph, id: NodeId, is_int: bool) -> Option<i64> {
    match graph.node_opt(id)?.op {
        // Cast: an `int` constant is its low 32 bits.
        Op::Const(v) => Some(if is_int { i64::from(v as i32) } else { v }),
        _ => None,
    }
}

/// `v` wrapped to the width.
fn wrap(is_int: bool, v: i64) -> i64 {
    if is_int {
        // Cast: an `int` value is its low 32 bits.
        i64::from(v as i32)
    } else {
        v
    }
}

/// `id` as a linear node, with its width (`true` = `int`), or `None`.
fn classify(graph: &Graph, id: NodeId) -> Option<(Lin, bool)> {
    let n = graph.node_opt(id)?;
    let is_int = int_width(n.ty)?;
    let ins = n.inputs.as_slice();
    let lin = plain_lin(&n.op, ins).or_else(|| scaled_lin(graph, &n.op, ins, is_int))?;
    Some((lin, is_int))
}

/// `Add` / `Sub` / `Neg` as a linear node.
fn plain_lin(op: &Op, ins: &[NodeId]) -> Option<Lin> {
    match (op, ins) {
        (Op::Add, &[a, b]) => Some(Lin::Add(a, b)),
        (Op::Sub, &[a, b]) => Some(Lin::Sub(a, b)),
        (Op::Neg, &[a]) => Some(Lin::Neg(a)),
        _ => None,
    }
}

/// A `Mul` by a constant or a `Shl` by a constant count as a linear node.
fn scaled_lin(graph: &Graph, op: &Op, ins: &[NodeId], is_int: bool) -> Option<Lin> {
    match (op, ins) {
        (Op::Mul, &[a, b]) => mul_scale(graph, a, b, is_int),
        (Op::Shl, &[a, s]) => shl_scale(graph, a, s, is_int),
        _ => None,
    }
}

/// `a * b` with exactly one constant operand.
fn mul_scale(graph: &Graph, a: NodeId, b: NodeId, is_int: bool) -> Option<Lin> {
    match (const_of(graph, a, is_int), const_of(graph, b, is_int)) {
        (None, Some(k)) => Some(Lin::Scale(a, k)),
        (Some(k), None) => Some(Lin::Scale(b, k)),
        _ => None,
    }
}

/// `a << s` with a constant count: `a * 2^(s & mask)`. JLS 15.19: only the
/// low five (`int`) / six (`long`) bits count; the count is an `int` at both
/// widths, read raw.
fn shl_scale(graph: &Graph, a: NodeId, s: NodeId, is_int: bool) -> Option<Lin> {
    let Op::Const(s) = graph.node_opt(s)?.op else {
        return None;
    };
    let mask = if is_int { 31 } else { 63 };
    // Cast: masked to 0..=63.
    let sh = (s & mask) as u32;
    Some(Lin::Scale(a, wrap(is_int, 1i64.wrapping_shl(sh))))
}

/// Non-wrapping constant offset range `[lo_k, hi_k]` (and non-negativity proof)
/// for `iv + k` inside `region`'s loop `body`, where `iv` is an `int` or `long`
/// induction `Phi`.
struct I2lRangeProof {
    lo_k: i64,
    hi_k: i64,
    nonneg: bool,
    is_int: bool,
    region: NodeId,
    body: FxHashSet<NodeId>,
}

/// Returns `Some((d, guarded_nonneg))` when `entry_pred` is `Proj(0, If(cond))` where
/// `cond` is either `Cmp(Lt, bound, n)` or `And(Cmp(Lt, bound, n), Cmp(Ge, init_val, 0))`
/// and `bound == Sub(n, Const(d))` with `d >= 0`, as `main_post_unroll_loop` builds.
fn main_post_licenced_diff(
    graph: &Graph,
    entry_pred: NodeId,
    bound: NodeId,
    init_val: NodeId,
) -> Option<(i64, bool)> {
    let ep = graph.node_opt(entry_pred)?;
    if ep.op != Op::Proj(0) {
        return None;
    }
    let iff = graph.node_opt(ep.input_opt(0)?)?;
    if iff.op != Op::If {
        return None;
    }
    let raw_cond = iff.input_opt(1)?;
    let raw_node = graph.node_opt(raw_cond)?;
    let (lt_id, guarded_nonneg) = if raw_node.op == Op::And && raw_node.inputs.len() == 2 {
        let a = raw_node.inputs[0];
        let b = raw_node.inputs[1];
        let check_ge0 = |cid: NodeId| -> bool {
            let Some(cn) = graph.node_opt(cid) else {
                return false;
            };
            match (&cn.op, cn.inputs.as_slice()) {
                (&Op::Cmp(CmpOp::Ge), &[lhs, rhs]) => {
                    lhs == init_val && super::const_i64(graph, rhs) == Some(0)
                }
                (&Op::Cmp(CmpOp::Le), &[lhs, rhs]) => {
                    rhs == init_val && super::const_i64(graph, lhs) == Some(0)
                }
                _ => false,
            }
        };
        if check_ge0(b) {
            (a, true)
        } else if check_ge0(a) {
            (b, true)
        } else {
            return None;
        }
    } else {
        (raw_cond, false)
    };
    let cmp = graph.node_opt(lt_id)?;
    let (n, ok_cmp) = match (&cmp.op, cmp.inputs.as_slice()) {
        (&Op::Cmp(CmpOp::Lt), &[lhs, rhs]) if lhs == bound => (rhs, true),
        _ => (NO_NODE, false),
    };
    if !ok_cmp {
        return None;
    }
    let bn = graph.node_opt(bound)?;
    if bn.op != Op::Sub
        || !matches!(bn.ty, IrType::Int | IrType::Long)
        || bn.input_opt(0) != Some(n)
    {
        return None;
    }
    let d = super::const_i64(graph, bn.input_opt(1)?)?;
    (d >= 0).then_some((d, guarded_nonneg))
}

/// Collect `int` and `long` induction `Phi`s whose `iv + k` cannot wrap on `k in [lo_k, hi_k]`.
fn collect_iv_range_proofs(
    graph: &Graph,
    users: &[Vec<NodeId>],
) -> FxHashMap<NodeId, I2lRangeProof> {
    let mut out = FxHashMap::default();
    let headers = super::loop_headers(graph);
    let mut entry_pred_of_region: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    for &(r, ep, _) in &headers {
        entry_pred_of_region.insert(r, ep);
    }
    for (region, entry_pred, back_ctrls) in headers {
        let Some(entry_slot) = graph
            .node_opt(region)
            .and_then(|r| r.inputs.iter().position(|&p| p == entry_pred))
            .map(|p| p + 1)
        else {
            continue;
        };
        let back_slot = if entry_slot == 1 { 2 } else { 1 };
        let body = super::loop_body_with(graph, users, region, entry_pred, &back_ctrls);
        let Some(stay_ctrl) = super::mask_predicate::header_stay_edge(graph, region, &body) else {
            continue;
        };
        let Some(stay_proj) = graph.node_opt(stay_ctrl) else {
            continue;
        };
        let Op::Proj(which) = stay_proj.op else {
            continue;
        };
        let Some(if_node) = stay_proj.input_opt(0).and_then(|id| graph.node_opt(id)) else {
            continue;
        };
        let Some(cond) = if_node.input_opt(1).and_then(|id| graph.node_opt(id)) else {
            continue;
        };
        let Op::Cmp(cmp_op) = cond.op else {
            continue;
        };
        let [ca, cb] = cond.inputs.as_slice() else {
            continue;
        };
        // Read through `Cmp(cc, LCmp(a, b), 0)` for `long` loops too!
        let (eff_a, eff_b) = super::lcmp_operands_of_zero_test(graph, *ca, *cb)
            .map_or((*ca, *cb), |[la, lb]| (la, lb));
        for cand in super::anchored_at(graph, region) {
            let Some(pn) = graph.node_opt(cand) else {
                continue;
            };
            if pn.op != Op::Phi
                || !matches!(pn.ty, IrType::Int | IrType::Long)
                || pn.inputs.len() != 3
            {
                continue;
            }
            let is_int = pn.ty == IrType::Int;
            let (iv_left, bound) = if eff_a == cand {
                (true, eff_b)
            } else if eff_b == cand {
                (false, eff_a)
            } else {
                continue;
            };
            if body.contains(&bound) || graph.node_opt(bound).map(|n| n.ty) != Some(pn.ty) {
                continue;
            }
            let mut cont = if which == 0 { cmp_op } else { cmp_op.negate() };
            if !iv_left {
                cont = cont.swapped();
            }
            let (entry, back) = (pn.inputs[entry_slot], pn.inputs[back_slot]);
            let Some(bn) = graph.node_opt(back) else {
                continue;
            };
            let stride = match (bn.op.clone(), bn.inputs.as_slice()) {
                (Op::Add, &[a, b]) if a == cand => super::const_i64(graph, b),
                (Op::Add, &[a, b]) if b == cand => super::const_i64(graph, a),
                (Op::Sub, &[a, b]) if a == cand => {
                    super::const_i64(graph, b).and_then(i64::checked_neg)
                }
                _ => None,
            };
            let Some(s) = stride.filter(|&s| s != 0) else {
                continue;
            };
            let is_strip_inner = graph.strip_mined_inner_headers.contains(&region);
            let (init, licence_ep) = if is_strip_inner {
                if let Some(en) = graph
                    .node_opt(entry)
                    .filter(|en| en.op == Op::Phi && en.inputs.len() >= 2)
                {
                    let outer_r = en.inputs[0];
                    let outer_ep = entry_pred_of_region
                        .get(&outer_r)
                        .copied()
                        .unwrap_or(entry_pred);
                    (en.inputs[1], outer_ep)
                } else {
                    (entry, entry_pred)
                }
            } else {
                (entry, entry_pred)
            };
            let type_min = if is_int { i64::from(i32::MIN) } else { i64::MIN };
            let type_max = if is_int { i64::from(i32::MAX) } else { i64::MAX };
            let (lo_k, hi_k, nonneg) = if s > 0 && cont == CmpOp::Lt {
                let const_init = super::const_i64(graph, init);
                let lo = const_init
                    .and_then(|iv0| type_min.checked_sub(iv0))
                    .unwrap_or(0);
                let mut hi = 0i64;
                if is_int {
                    hi = 1;
                }
                if let Some(bv) = super::const_i64(graph, bound) {
                    if let Some(rem) = bv.checked_sub(1).and_then(|b1| type_max.checked_sub(b1)) {
                        hi = hi.max(rem);
                    }
                }
                if is_strip_inner {
                    // `strip_mine` clamps `lim2 <= MAX - s + 1`, so `iv + s <= MAX`!
                    hi = hi.max(s);
                }
                let mut nonneg_ok = const_init.is_some_and(|iv0| iv0 >= 0);
                if let Some((d, guarded_nn)) =
                    main_post_licenced_diff(graph, licence_ep, bound, init)
                {
                    hi = hi.max(d.saturating_add(1));
                    if guarded_nn {
                        nonneg_ok = true;
                    }
                } else if is_strip_inner {
                    // Under `strip_mine`, `bound` is `slim`, while `licence_ep` (`into_main`)
                    // is `Proj(0, If(And(Cmp(Lt, lim, n), Cmp(Ge, init, 0))))`!
                    if let Some(ep_n) = graph.node_opt(licence_ep).filter(|n| n.op == Op::Proj(0)) {
                        if let Some(iff) = ep_n.input_opt(0).and_then(|i| graph.node_opt(i)) {
                            if let Some(and_n) = iff
                                .input_opt(1)
                                .and_then(|c| graph.node_opt(c))
                                .filter(|n| n.op == Op::And && n.inputs.len() == 2)
                            {
                                for &arm in &and_n.inputs {
                                    if let Some(cn) = graph.node_opt(arm) {
                                        if (cn.op == Op::Cmp(CmpOp::Ge)
                                            && cn.input_opt(0) == Some(init)
                                            && cn.input_opt(1).and_then(|z| super::const_i64(graph, z))
                                                == Some(0))
                                            || (cn.op == Op::Cmp(CmpOp::Le)
                                                && cn.input_opt(1) == Some(init)
                                                && cn.input_opt(0)
                                                    .and_then(|z| super::const_i64(graph, z))
                                                    == Some(0))
                                        {
                                            nonneg_ok = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                (lo, hi, nonneg_ok)
            } else if is_int && s < 0 && cont == CmpOp::Gt {
                let mut lo = -1i64;
                if let Some(bv) = super::const_i64(graph, bound) {
                    lo = lo.min(i64::from(i32::MIN) - (bv + 1));
                }
                let hi = super::const_i64(graph, init).map_or(0, |iv0| i64::from(i32::MAX) - iv0);
                (lo, hi, false)
            } else {
                continue;
            };
            out.insert(
                cand,
                I2lRangeProof {
                    lo_k,
                    hi_k,
                    nonneg,
                    is_int,
                    region,
                    body: body.clone(),
                },
            );
        }
    }
    out
}

/// True when `top` is evaluated only inside `proof`'s loop body (so `iv` satisfies
/// the loop's entry test wherever `top` runs).
fn top_inside_loop(
    graph: &Graph,
    users: &[Vec<NodeId>],
    named: &FxHashSet<NodeId>,
    top: NodeId,
    proof: &I2lRangeProof,
) -> bool {
    let us = &users[top as usize];
    !us.is_empty()
        && !named.contains(&top)
        && us.iter().all(|&u| {
            proof.body.contains(&u)
                || graph
                    .node_opt(u)
                    .is_some_and(|n| n.op == Op::Phi && n.input_opt(0) == Some(proof.region))
        })
}

/// Match `I2L(iv)` or non-wrapping `I2L(iv +/- Const(k))` for `top`, returning `(iv, k, kill_i2l)`.
fn match_i2l_iv_term(
    graph: &Graph,
    users: &[Vec<NodeId>],
    counts: &[u32],
    named: &FxHashSet<NodeId>,
    iv_proofs: &FxHashMap<NodeId, I2lRangeProof>,
    top: NodeId,
    id: NodeId,
) -> Option<(NodeId, i64, bool)> {
    let n = graph.node_opt(id)?;
    if n.op != Op::I2L || n.ty != IrType::Long || n.inputs.len() != 1 {
        return None;
    }
    let inner = n.inputs[0];
    if let Some(proof) = iv_proofs.get(&inner).filter(|p| p.is_int) {
        if top_inside_loop(graph, users, named, top, proof) {
            return Some((inner, 0, false));
        }
    }
    let in_node = graph.node_opt(inner)?;
    if in_node.ty != IrType::Int || in_node.inputs.len() != 2 {
        return None;
    }
    let [a, b] = in_node.inputs.as_slice() else {
        return None;
    };
    let (iv, k) = match in_node.op {
        Op::Add => {
            if let Some(kv) = const_of(graph, *b, true)
                .filter(|_| iv_proofs.get(a).is_some_and(|p| p.is_int))
            {
                (*a, kv)
            } else if let Some(kv) = const_of(graph, *a, true)
                .filter(|_| iv_proofs.get(b).is_some_and(|p| p.is_int))
            {
                (*b, kv)
            } else {
                return None;
            }
        }
        Op::Sub => {
            let kv = const_of(graph, *b, true)
                .filter(|_| iv_proofs.get(a).is_some_and(|p| p.is_int))?;
            (*a, -kv)
        }
        _ => return None,
    };
    let proof = &iv_proofs[&iv];
    if k < proof.lo_k || k > proof.hi_k || !top_inside_loop(graph, users, named, top, proof) {
        return None;
    }
    Some((iv, k, single_unnamed_reader(counts, named, id)))
}

#[derive(Clone, Copy, Debug)]
struct DivRemCand {
    is_rem: bool,
    iv: NodeId,
    d: i64,
    r: i64,
    k: i64,
    node_id: NodeId,
}

/// Match single-use unnamed `Div(iv + r, Const(d))` / `Rem(iv + r, Const(d))` (`2 <= d <= 32`)
/// where `iv` is proven non-negative and `iv + r` cannot wrap inside `top`'s loop!
fn match_nonneg_div_rem_cand(
    graph: &Graph,
    users: &[Vec<NodeId>],
    counts: &[u32],
    named: &FxHashSet<NodeId>,
    iv_proofs: &FxHashMap<NodeId, I2lRangeProof>,
    top: NodeId,
    is_int: bool,
    ty: IrType,
    id: NodeId,
    k: i64,
) -> Option<DivRemCand> {
    if k == 0 || !single_unnamed_reader(counts, named, id) {
        return None;
    }
    let n = graph.node_opt(id)?;
    let is_rem = match n.op {
        Op::Div => false,
        Op::Rem => true,
        _ => return None,
    };
    if n.ty != ty || n.inputs.len() < 2 {
        return None;
    }
    let num = n.inputs[0];
    let den = n.inputs[1];
    let d = const_of(graph, den, is_int)?;
    if !(2..=32).contains(&d) {
        return None;
    }
    let (iv, r) = if iv_proofs.get(&num).is_some_and(|p| p.is_int == is_int) {
        (num, 0i64)
    } else {
        let num_n = graph.node_opt(num)?;
        if num_n.op != Op::Add || num_n.ty != ty || num_n.inputs.len() != 2 {
            return None;
        }
        let [na, nb] = num_n.inputs.as_slice() else {
            return None;
        };
        if let Some(rv) = const_of(graph, *nb, is_int)
            .filter(|_| iv_proofs.get(na).is_some_and(|p| p.is_int == is_int))
        {
            (*na, rv)
        } else if let Some(rv) = const_of(graph, *na, is_int)
            .filter(|_| iv_proofs.get(nb).is_some_and(|p| p.is_int == is_int))
        {
            (*nb, rv)
        } else {
            return None;
        }
    };
    let proof = iv_proofs.get(&iv)?;
    if !proof.nonneg
        || r < 0
        || r > proof.hi_k
        || !top_inside_loop(graph, users, named, top, proof)
    {
        return None;
    }
    Some(DivRemCand {
        is_rem,
        iv,
        d,
        r,
        k,
        node_id: id,
    })
}

/// One tree: its linear nodes (top first) and its form.
struct Tree {
    nodes: Vec<NodeId>,
    terms: Vec<(NodeId, i64)>,
    existing_i2l: FxHashMap<NodeId, NodeId>,
    div_rem_cands: Vec<DivRemCand>,
    folded_div_rem: bool,
    c: i64,
}

/// The walk [`collect`] runs.
struct Collector<'a> {
    graph: &'a Graph,
    users: &'a [Vec<NodeId>],
    counts: &'a [u32],
    named: &'a FxHashSet<NodeId>,
    iv_proofs: &'a FxHashMap<NodeId, I2lRangeProof>,
    top: NodeId,
    is_int: bool,
    ty: IrType,
    interior: &'a [bool],
    tree: Tree,
    seen: FxHashSet<NodeId>,
    stack: Vec<(NodeId, i64)>,
}

/// Collect the tree topped by `top`, or `None` when it is too wide, holds a
/// dangling operand, or is not a tree after all.
fn collect(
    graph: &Graph,
    users: &[Vec<NodeId>],
    counts: &[u32],
    named: &FxHashSet<NodeId>,
    iv_proofs: &FxHashMap<NodeId, I2lRangeProof>,
    top: NodeId,
    is_int: bool,
    interior: &[bool],
) -> Option<Tree> {
    let mut c = Collector {
        graph,
        users,
        counts,
        named,
        iv_proofs,
        top,
        is_int,
        ty: graph.node_opt(top)?.ty,
        interior,
        tree: Tree {
            nodes: Vec::new(),
            terms: Vec::new(),
            existing_i2l: FxHashMap::default(),
            div_rem_cands: Vec::new(),
            folded_div_rem: false,
            c: 0,
        },
        seen: FxHashSet::default(),
        stack: vec![(top, 1)],
    };
    while let Some((id, k)) = c.stack.pop() {
        if c.is_tree_node(id) {
            c.expand(id, k)?;
        } else {
            c.add_leaf(id, k)?;
        }
    }
    c.resolve_div_rem_cands()?;
    c.tree.terms.retain(|&(_, k)| k != 0);
    Some(c.tree)
}

impl Collector<'_> {
    fn is_tree_node(&self, id: NodeId) -> bool {
        id == self.top || self.interior.get(id as usize).copied().unwrap_or(false)
    }

    /// Record tree node `id` (carrying `k`) and queue its operands.
    fn expand(&mut self, id: NodeId, k: i64) -> Option<()> {
        // A tree node is reached once (its single reader); a second visit
        // means the "tree" is not one, so leave it alone.
        if !self.seen.insert(id) || self.tree.nodes.len() >= MAX_TREE_NODES {
            return None;
        }
        let (lin, w) = classify(self.graph, id)?;
        if w != self.is_int || self.graph.node_opt(id)?.ty != self.ty {
            return None;
        }
        self.tree.nodes.push(id);
        let (ops, n) = lin.operands();
        let ks = lin.coefs(k, self.is_int);
        // Pushed right-first so the left operand's leaves come first.
        for j in (0..n).rev() {
            self.stack.push((ops[j], ks[j]));
        }
        Some(())
    }

    /// Fold leaf `id` (carrying `k`) into the form.
    fn add_leaf(&mut self, id: NodeId, k: i64) -> Option<()> {
        if self.graph.node_opt(id)?.op == Op::Dead {
            return None;
        }
        let is_int = self.is_int;
        if let Some(v) = const_of(self.graph, id, is_int) {
            self.tree.c = w_add(is_int, self.tree.c, w_mul(is_int, k, v));
            return Some(());
        }
        if !is_int {
            if let Some((iv, off, kill_i2l)) = match_i2l_iv_term(
                self.graph,
                self.users,
                self.counts,
                self.named,
                self.iv_proofs,
                self.top,
                id,
            ) {
                if off == 0 {
                    self.tree.existing_i2l.entry(iv).or_insert(id);
                } else if kill_i2l && self.seen.insert(id) {
                    if self.tree.nodes.len() >= MAX_TREE_NODES {
                        return None;
                    }
                    self.tree.nodes.push(id);
                }
                self.tree.c = w_add(false, self.tree.c, w_mul(false, k, off));
                return self.add_term(iv, k);
            }
        }
        // Hermite's identity candidate: `Div(iv + r, d)` or `Rem(iv + r, d)` for non-negative `iv`.
        if let Some(cand) = match_nonneg_div_rem_cand(
            self.graph,
            self.users,
            self.counts,
            self.named,
            self.iv_proofs,
            self.top,
            is_int,
            self.ty,
            id,
            k,
        ) {
            self.tree.div_rem_cands.push(cand);
            return Some(());
        }
        // Ring distributivity on unnamed shared `base +/- Const(off)` (`(i + r) * 3` when
        // `i + r` is also read by `(i + r) / 2` or `(i + r) % 7`!): `k * (base + off) = k * base + k * off`!
        if !self.named.contains(&id) {
            if let Some(ln) = self.graph.node_opt(id).filter(|n| n.ty == self.ty && n.inputs.len() == 2) {
                let [la, lb] = ln.inputs.as_slice() else {
                    return self.add_term(id, k);
                };
                let split = match ln.op {
                    Op::Add => const_of(self.graph, *lb, is_int)
                        .map(|off| (*la, off))
                        .or_else(|| const_of(self.graph, *la, is_int).map(|off| (*lb, off))),
                    Op::Sub => const_of(self.graph, *lb, is_int)
                        .map(|off| (*la, w_neg(is_int, off))),
                    _ => None,
                };
                if let Some((base, off)) = split {
                    if self.graph.node_opt(base).is_some_and(|bn| bn.op != Op::Dead && const_of(self.graph, base, is_int).is_none()) {
                        self.tree.c = w_add(is_int, self.tree.c, w_mul(is_int, k, off));
                        return self.add_term(base, k);
                    }
                }
            }
        }
        self.add_term(id, k)
    }

    /// Fold complete contiguous residue groups `r0 .. r0 + d - 1` of `Div(iv + r, d)`
    /// (`sum = d? no, sum_{j=0}^{d-1} floor((iv + r0 + j)/d) = iv + r0`!) and `Rem(iv + r, d)`
    /// (`sum_{j=0}^{d-1} ((iv + r0 + j) % d) = d * (d - 1) / 2`!), returning leftover
    /// candidates as ordinary leaves!
    fn resolve_div_rem_cands(&mut self) -> Option<()> {
        if self.tree.div_rem_cands.is_empty() {
            return Some(());
        }
        let is_int = self.is_int;
        let mut cands = std::mem::take(&mut self.tree.div_rem_cands);
        cands.sort_unstable_by_key(|c| (c.is_rem, c.iv, c.d, c.k, c.r, c.node_id));

        let mut used = vec![false; cands.len()];
        let mut i = 0usize;
        while i < cands.len() {
            let mut j = i + 1;
            while j < cands.len()
                && cands[j].is_rem == cands[i].is_rem
                && cands[j].iv == cands[i].iv
                && cands[j].d == cands[i].d
                && cands[j].k == cands[i].k
            {
                j += 1;
            }
            let d = cands[i].d as usize;
            let group = &cands[i..j];
            if group.len() >= d {
                // Greedily extract disjoint runs of `d` consecutive residues `r0 .. r0 + d - 1`.
                let mut local_used = vec![false; group.len()];
                for start in 0..group.len() {
                    if local_used[start] {
                        continue;
                    }
                    let r0 = group[start].r;
                    let mut picked = Vec::with_capacity(d);
                    picked.push(start);
                    for step in 1..(d as i64) {
                        let want_r = r0 + step;
                        if let Some(pos) = (start + 1..group.len())
                            .find(|&p| !local_used[p] && group[p].r == want_r)
                        {
                            picked.push(pos);
                        } else {
                            break;
                        }
                    }
                    if picked.len() == d {
                        // Verify all `node_id`s are distinct and fit `MAX_TREE_NODES`.
                        let mut ok_ids = true;
                        for &p_idx in &picked {
                            if self.seen.contains(&group[p_idx].node_id) {
                                ok_ids = false;
                                break;
                            }
                        }
                        if ok_ids && self.tree.nodes.len() + d <= MAX_TREE_NODES {
                            for &p_idx in &picked {
                                local_used[p_idx] = true;
                                used[i + p_idx] = true;
                                let nid = group[p_idx].node_id;
                                self.seen.insert(nid);
                                self.tree.nodes.push(nid);
                            }
                            let k = group[start].k;
                            let d_i64 = cands[i].d;
                            if cands[i].is_rem {
                                let rem_sum = (d_i64 * (d_i64 - 1)) / 2;
                                self.tree.c = w_add(is_int, self.tree.c, w_mul(is_int, k, rem_sum));
                            } else {
                                // Hermite's identity: `sum_{m=0}^{d-1} floor((iv + r0 + m) / d) == iv + r0`!
                                self.tree.c = w_add(is_int, self.tree.c, w_mul(is_int, k, r0));
                                self.add_term(cands[i].iv, k)?;
                            }
                            self.tree.folded_div_rem = true;
                        }
                    }
                }
            }
            i = j;
        }
        for (idx, cand) in cands.into_iter().enumerate() {
            if !used[idx] {
                self.add_term(cand.node_id, cand.k)?;
            }
        }
        Some(())
    }

    /// `k * id` into the term list, merged with an earlier term of `id`.
    fn add_term(&mut self, id: NodeId, k: i64) -> Option<()> {
        let is_int = self.is_int;
        if let Some((_, coef)) = self.tree.terms.iter_mut().find(|(n, _)| *n == id) {
            *coef = w_add(is_int, *coef, k);
            return Some(());
        }
        if self.tree.terms.len() >= MAX_TERMS {
            return None;
        }
        self.tree.terms.push((id, k));
        Some(())
    }
}

/// How one term is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TermShape {
    /// The leaf itself.
    Plain,
    /// `leaf << s`.
    Shl(i64),
    /// `leaf * k`.
    Mul(i64),
}

/// A term as built: the node, its shape, and whether it is subtracted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlannedTerm {
    leaf: NodeId,
    shape: TermShape,
    negated: bool,
}

/// `Some(s)` when `k` (wrapped) is `2^s` with `1 <= s < width - 1`, i.e. a
/// positive power of two other than 1.
fn pos_pow2(is_int: bool, k: i64) -> Option<i64> {
    let k = wrap(is_int, k);
    if k > 1 && k.count_ones() == 1 {
        Some(i64::from(k.trailing_zeros()))
    } else {
        None
    }
}

/// How `k * leaf` is built: the leaf, `+/- leaf << s`, or `leaf * k`.
fn plan_term(leaf: NodeId, k: i64, is_int: bool) -> PlannedTerm {
    let neg = w_neg(is_int, k);
    let (shape, negated) = if k == 1 {
        (TermShape::Plain, false)
    } else if neg == 1 {
        (TermShape::Plain, true)
    } else if let Some(s) = pos_pow2(is_int, k) {
        (TermShape::Shl(s), false)
    } else if let Some(s) = pos_pow2(is_int, neg) {
        (TermShape::Shl(s), true)
    } else {
        (TermShape::Mul(k), false)
    };
    PlannedTerm {
        leaf,
        shape,
        negated,
    }
}

/// The `Add` / `Sub` nodes joining `terms` and the constant `c`, as
/// [`Emit::build`] emits them.
fn combine_cost(terms: &[PlannedTerm], c: i64) -> usize {
    let pos = terms.iter().filter(|t| !t.negated).count();
    let neg = terms.len() - pos;
    if pos > 0 {
        // First positive term is the accumulator; every other term one
        // `Add` / `Sub`; the constant one `Add`.
        (pos - 1) + neg + usize::from(c != 0)
    } else {
        // `c - t0 - t1 ...`: one `Sub` per term (none for a pure constant).
        neg
    }
}

/// The rebuilt form's terms, and how many non-constant nodes building it
/// adds ([`Emit::build`] adds exactly that many).
fn plan(graph: &Graph, tree: &Tree, is_int: bool) -> (Vec<PlannedTerm>, usize) {
    let out: Vec<PlannedTerm> = tree
        .terms
        .iter()
        .map(|&(leaf, k)| plan_term(leaf, k, is_int))
        .collect();
    let shaped = out.iter().filter(|t| t.shape != TermShape::Plain).count();
    let widen = out
        .iter()
        .filter(|t| {
            !is_int
                && graph.nodes[t.leaf as usize].ty == IrType::Int
                && !tree.existing_i2l.contains_key(&t.leaf)
        })
        .count();
    let cost = shaped + widen + combine_cost(&out, tree.c);
    (out, cost)
}

/// Emits a planned form at one type and bytecode pc.
struct Emit<'a> {
    graph: &'a mut Graph,
    consts: &'a mut ConstIntern,
    existing_i2l: &'a FxHashMap<NodeId, NodeId>,
    ty: IrType,
    pc: Option<usize>,
}

impl Emit<'_> {
    fn node(&mut self, op: Op, a: NodeId, b: NodeId) -> NodeId {
        self.graph.add(op, self.ty, vec![a, b], self.pc)
    }

    fn konst(&mut self, v: i64, ty: IrType) -> NodeId {
        self.consts.get_or_add(self.graph, v, ty)
    }

    fn term(&mut self, t: &PlannedTerm) -> NodeId {
        let ty = self.ty;
        let leaf = if ty == IrType::Long && self.graph.nodes[t.leaf as usize].ty == IrType::Int {
            self.existing_i2l
                .get(&t.leaf)
                .copied()
                .unwrap_or_else(|| self.graph.add(Op::I2L, IrType::Long, vec![t.leaf], self.pc))
        } else {
            t.leaf
        };
        match t.shape {
            TermShape::Plain => leaf,
            TermShape::Shl(s) => {
                // The count is an `int` at both widths (`ishl` / `lshl`).
                let sc = self.konst(s, IrType::Int);
                self.node(Op::Shl, leaf, sc)
            }
            TermShape::Mul(k) => {
                let kc = self.konst(k, ty);
                self.node(Op::Mul, leaf, kc)
            }
        }
    }

    /// Fold `vals` into a balanced binary `Op::Add` tree (`O(log N)` depth) using
    /// the exact same `vals.len() - 1` `Add` nodes as a left-leaning chain.
    fn balanced_sum(&mut self, mut vals: Vec<NodeId>) -> Option<NodeId> {
        if vals.is_empty() {
            return None;
        }
        while vals.len() > 1 {
            let mut next = Vec::with_capacity((vals.len() + 1) / 2);
            let mut i = 0;
            while i + 1 < vals.len() {
                let sum = self.node(Op::Add, vals[i], vals[i + 1]);
                next.push(sum);
                i += 2;
            }
            if i < vals.len() {
                next.push(vals[i]);
            }
            vals = next;
        }
        vals.first().copied()
    }

    /// `acc` (or the constant `c` when `None`) minus each negated term.
    fn subtract_negatives(
        &mut self,
        terms: &[PlannedTerm],
        mut acc: Option<NodeId>,
        c: i64,
    ) -> Option<NodeId> {
        let ty = self.ty;
        for t in terms.iter().filter(|t| t.negated) {
            let v = self.term(t);
            let a = match acc {
                Some(a) => a,
                None => self.konst(c, ty),
            };
            acc = Some(self.node(Op::Sub, a, v));
        }
        acc
    }

    /// Build the planned form; answers the node that computes it.
    ///
    /// Positive `Op::Phi` terms (loop-carried accumulators such as `sum`) are
    /// combined LAST after folding all non-`Phi` terms, negated terms, and the
    /// constant `c` into a balanced loop-iteration delta, keeping the loop-carried
    /// recurrence latency to a single `Op::Add` while emitting the exact node count
    /// predicted by [`combine_cost`].
    fn build(&mut self, terms: &[PlannedTerm], c: i64) -> NodeId {
        let ty = self.ty;
        let mut non_phi_pos = Vec::new();
        let mut phi_pos = Vec::new();
        for t in terms.iter().filter(|t| !t.negated) {
            let is_phi = matches!(
                self.graph.nodes.get(t.leaf as usize).map(|n| &n.op),
                Some(Op::Phi)
            );
            let v = self.term(t);
            if is_phi {
                phi_pos.push(v);
            } else {
                non_phi_pos.push(v);
            }
        }
        let non_phi_acc = self.balanced_sum(non_phi_pos);
        let phi_acc = self.balanced_sum(phi_pos);
        match (non_phi_acc, phi_acc) {
            (Some(np), Some(pa)) => {
                let mut delta = self.subtract_negatives(terms, Some(np), c).unwrap_or(np);
                if c != 0 {
                    let cc = self.konst(c, ty);
                    delta = self.node(Op::Add, delta, cc);
                }
                self.node(Op::Add, pa, delta)
            }
            (Some(pos), None) | (None, Some(pos)) => {
                match self.subtract_negatives(terms, Some(pos), c) {
                    Some(a) if c != 0 => {
                        let cc = self.konst(c, ty);
                        self.node(Op::Add, a, cc)
                    }
                    Some(a) => a,
                    None => self.konst(c, ty),
                }
            }
            (None, None) => match self.subtract_negatives(terms, None, c) {
                Some(a) => a,
                None => self.konst(c, ty),
            },
        }
    }
}

/// Every node a safepoint snapshot names.
fn snapshot_named(graph: &Graph) -> FxHashSet<NodeId> {
    graph
        .safepoints
        .iter()
        .flat_map(|sp| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
        })
        .copied()
        .filter(|&v| v != NO_NODE)
        .collect()
}

/// Is `x` read by one input slot only and named by no snapshot?
fn single_unnamed_reader(counts: &[u32], named: &FxHashSet<NodeId>, x: NodeId) -> bool {
    counts.get(x as usize).copied() == Some(1) && !named.contains(&x)
}

/// Does linear operand `x` of linear node `u` fold into `u`'s form?
fn folds_into(
    graph: &Graph,
    counts: &[u32],
    named: &FxHashSet<NodeId>,
    u: usize,
    x: NodeId,
) -> bool {
    let xi = x as usize;
    x != NO_NODE
        && xi < graph.nodes.len()
        && xi != u
        && single_unnamed_reader(counts, named, x)
        && graph.nodes[xi].ty == graph.nodes[u].ty
        && classify(graph, x).is_some()
}

/// Which linear nodes fold into their single reader's form.
fn interior_nodes(graph: &Graph, counts: &[u32], named: &FxHashSet<NodeId>) -> Vec<bool> {
    let mut interior = vec![false; graph.nodes.len()];
    for u in 0..graph.nodes.len() {
        // Cast: an arena index is a node id.
        let Some((lin, _)) = classify(graph, u as NodeId) else {
            continue;
        };
        let (ops, n) = lin.operands();
        for &x in &ops[..n] {
            if folds_into(graph, counts, named, u, x) {
                interior[x as usize] = true;
            }
        }
    }
    interior
}

/// Rewrite the tree topped by `top` when its rebuilt form is smaller;
/// answers `(nodes removed, nodes added)`.
#[allow(clippy::too_many_arguments)]
fn rewrite_tree(
    graph: &mut Graph,
    consts: &mut ConstIntern,
    users: &[Vec<NodeId>],
    counts: &[u32],
    named: &FxHashSet<NodeId>,
    iv_proofs: &FxHashMap<NodeId, I2lRangeProof>,
    top: NodeId,
    interior: &[bool],
) -> Option<(usize, usize, bool)> {
    let (_, is_int) = classify(graph, top)?;
    let tree = collect(
        graph, users, counts, named, iv_proofs, top, is_int, interior,
    )?;
    let (terms, cost) = plan(graph, &tree, is_int);
    if cost >= tree.nodes.len() {
        return None;
    }
    let (ty, pc) = {
        let n = &graph.nodes[top as usize];
        (n.ty, n.bytecode_pc)
    };
    let new = Emit {
        graph: &mut *graph,
        consts,
        existing_i2l: &tree.existing_i2l,
        ty,
        pc,
    }
    .build(&terms, tree.c);
    if new == top {
        return None;
    }
    graph.replace_all_uses(top, new);
    for &id in &tree.nodes {
        graph.kill(id);
    }
    Some((tree.nodes.len(), cost, tree.folded_div_rem))
}

/// The pass. See the module doc.
pub(super) fn reassociate_linear_trees(graph: &mut Graph) -> LinearReassocCensus {
    let counts = graph.use_counts();
    let named = snapshot_named(graph);
    let interior = interior_nodes(graph, &counts, &named);
    let users = super::build_users(graph);
    let iv_proofs = collect_iv_range_proofs(graph, &users);
    let mut consts = ConstIntern::new();
    let mut census = LinearReassocCensus::default();
    let mut any_div_rem_folded = false;
    for (u, &is_interior) in interior.iter().enumerate() {
        if is_interior {
            continue;
        }
        // Cast: an arena index is a node id.
        if let Some((removed, added, folded_dr)) = rewrite_tree(
            graph,
            &mut consts,
            &users,
            &counts,
            &named,
            &iv_proofs,
            u as NodeId,
            &interior,
        ) {
            census.trees += 1;
            census.removed += removed;
            census.added += added;
            any_div_rem_folded |= folded_dr;
        }
    }
    if any_div_rem_folded {
        super::eliminate_dead_nodes(graph);
    }
    census
}

#[cfg(test)]
mod tests;
