// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The bridge between the production IR graph and the escape-analysis
//! connection graph: conversion in, plan formation, and application out.
//!
//! Split out of `lib.rs` on 2026-09-16, following `jfr_compile_decision`. This
//! is the one boundary on the escape-analysis path that was never drawn, and
//! the reason it was never drawn is exactly why it needed drawing.
//!
//! `escape_analysis.rs` is deliberately IR-agnostic: it knows its own node and
//! op vocabulary and nothing about `ir::Graph`, which is what lets it be tested
//! and reasoned about on tiny hand-built graphs. `ir.rs` is deliberately
//! escape-agnostic: a node has no idea whether the object it allocates escapes.
//! Both of those are properties worth keeping. But something has to speak both
//! languages at once, and that something belongs to neither module -- so it
//! ended up in `lib.rs` by default rather than by decision.
//!
//! That translator is what lives here, in the three directions it runs:
//!
//!   1. IN -- [`escape_analysis_from_ir`] and its op/edge decoders
//!      (`ir_op_to_ea_op`, `ir_load_store_field_index`, the cold-control
//!      marking fed from branch hints). This half decides what the connection
//!      graph is even allowed to see, and every over-approximation the analysis
//!      is accused of starts here.
//!   2. PLAN -- `plan_scalar_replacement` and
//!      [`build_scalar_replacement_map_with_plans`] turn an EA result into a
//!      concrete per-victim rewrite, including the deopt-describability check
//!      that decides whether an elided object can be reconstituted at an exit.
//!   3. OUT -- [`apply_ea_to_ir_planned`] (and its test-only wrappers
//!      `apply_ea_to_ir_pinned` and `apply_ea_to_ir`) mutates the real
//!      graph: kill the allocation, splice the memory-token chain, rewrite the
//!      frame states.
//!
//! The snapshot and dead-local pruning passes travelled with it rather than
//! staying behind, and that is not padding. They exist because the EA rewrite
//! is what makes a snapshot unconsumable or a local dead, and each of them runs
//! inside this same window of the pipeline. Splitting them from the rewrite
//! that creates their work would have left two files that can only be read
//! together. [`ir_verify_reject`] came along for the same reason: it is how
//! each of these mutating passes re-proves the graph before the next one runs.
//!
//! The scalar-replacement and lock-coarsening census counters are declared here
//! too, because this module is the only place that can increment them
//! truthfully -- they count plans OFFERED against plans APPLIED, and only the
//! translator sees both numbers.
//!
//! Glob-re-exported from the crate root, so every path a caller used before the
//! split still resolves -- the code moved, the API did not.

use std::collections::HashMap;

use crate::{
    bailout, deopt, escape_analysis, ir, ir_lower, ir_stage_reporting, ir_verify, metrics,
    scalar_deopt_descriptor_available, CompiledMethod, JitInvokeInfo,
};

// ---------------------------------------------------------------------------
// Escape analysis: IR graph → EA graph conversion
// ---------------------------------------------------------------------------

/// The instance-field index a full-layout `Op::Load`/`Op::Store` accesses,
/// recovered from its `Const(field_index)` offset operand (input[3]). Returns
/// `None` for a compact / malformed node (no constant offset), letting the
/// caller fall back to the `MemKind`-derived index. This is the single place
/// the EA bridge interprets a production field access's index.
///
/// `plan_scalar_replacement` no longer *forwards* through this index — it asks
/// `escape_analysis::ScalarReplacementInfo::load_value`, which is keyed by node
/// rather than by field — but it still calls this as an agreement check, and
/// `virtual_object_info_for` still indexes `field_values` by it. So the rule
/// stands: the field index the EA graph keyed its edges by and the one the
/// consumers recover here must be the same index.
fn ir_load_store_field_index(ir_graph: &ir::Graph, node_id: ir::NodeId) -> Option<usize> {
    let node = ir_graph.nodes.get(node_id as usize)?;
    let offset_node = *node.inputs.get(3)?;
    match ir_graph.nodes.get(offset_node as usize)?.op {
        ir::Op::Const(v) if v >= 0 => Some(v as usize),
        _ => None,
    }
}

/// The constant element index of an `Op::ArrayLoad` / `Op::ArrayStore`, or
/// `None` when the index is not a compile-time constant.
///
/// The array analogue of [`ir_load_store_field_index`], and it has to be a
/// separate function because the operand sits at a different slot: an array
/// access is `[ctrl, mem, array, index, (value)]`, so the index is input 3 for
/// both — but the *base* is input 2 rather than the field node's `offset` being
/// at 3. Keeping them apart is what stops a field index and an element index
/// being read out of each other's slot.
fn ir_array_const_index(ir_graph: &ir::Graph, node_id: ir::NodeId) -> Option<usize> {
    let node = ir_graph.nodes.get(node_id as usize)?;
    if !matches!(node.op, ir::Op::ArrayLoad(_) | ir::Op::ArrayStore(_)) {
        return None;
    }
    let index_node = *node.inputs.get(3)?;
    match ir_graph.nodes.get(index_node as usize)?.op {
        ir::Op::Const(v) if v >= 0 => Some(v as usize),
        _ => None,
    }
}

/// The constant length of an `Op::NewArray` (`[ctrl, mem, length]`), or `None`.
///
/// A negative constant is `None` rather than a length: `newarray -1` throws
/// `NegativeArraySizeException`, and deleting the allocation would delete the
/// throw.
fn ir_new_array_const_length(ir_graph: &ir::Graph, node_id: ir::NodeId) -> Option<usize> {
    let node = ir_graph.nodes.get(node_id as usize)?;
    if !matches!(node.op, ir::Op::NewArray { .. }) {
        return None;
    }
    let len_node = *node.inputs.get(2)?;
    match ir_graph.nodes.get(len_node as usize)?.op {
        ir::Op::Const(v) if v >= 0 => Some(v as usize),
        _ => None,
    }
}

/// Convert an `ir::Graph` to an `escape_analysis::Graph` for standalone
/// escape analysis.  The two modules define independent `Op` / `Node` /
/// `Graph` types, so we translate node-by-node.  Returns both the EA graph
/// and the id_map (`ir::NodeId` index → `escape_analysis::NodeId` value)
/// so callers can map EA results back to IR node IDs.
pub(crate) fn escape_analysis_from_ir(
    ir_graph: &ir::Graph,
) -> (escape_analysis::Graph, Vec<escape_analysis::NodeId>) {
    let mut ea = escape_analysis::Graph::new();

    // Map from ir::NodeId → ea::NodeId.  Start/Return are pre-created as
    // ea nodes 0 and 1, matching the IR entry/exit.
    let ir_node_count = ir_graph.nodes.len();
    let mut id_map: Vec<escape_analysis::NodeId> = Vec::with_capacity(ir_node_count);

    // EA graph already has nodes 0 (Start) and 1 (Return).
    // Map IR entry and exit to those, everything else gets added below.
    for i in 0..ir_node_count {
        let ir_id = i as ir::NodeId;
        if ir_id == ir_graph.entry {
            id_map.push(0); // EA Start
        } else if ir_id == ir_graph.exit {
            id_map.push(1); // EA Return
        } else {
            // Placeholder — filled in the second pass.
            id_map.push(usize::MAX);
        }
    }

    // IR nodes this bridge classified as `escape_analysis::Op::IdentityHash`.
    // Recorded in the first pass and consulted in the second, so the op choice
    // and the operand re-packing can never disagree about which calls are
    // intrinsics (an `IdentityHash` whose input 0 is the CONTROL edge would
    // attribute the observation to the wrong node — or to none).
    let mut identity_hash_calls: std::collections::HashSet<usize> =
        std::collections::HashSet::new();

    // First pass: create EA nodes for everything except entry/exit.
    for i in 0..ir_node_count {
        let ir_id = i as ir::NodeId;
        if ir_id == ir_graph.entry || ir_id == ir_graph.exit {
            continue;
        }
        let ir_node = &ir_graph.nodes[i];
        // The production builder emits full-layout `Op::Load`/`Op::Store`
        // (`[ctrl, mem, base, offset, (value)]`) carrying a `MemKind`, but the
        // EA graph keys field edges by a real **field index**. Recover it from
        // the `Const(field_index)` offset operand (input[3]); fall back to the
        // `MemKind`-derived index (`ir_op_to_ea_op`) only when the offset isn't
        // a constant (a malformed/compact node EA already treats
        // conservatively).
        let ea_op = match &ir_node.op {
            ir::Op::Load(_) => match ir_load_store_field_index(ir_graph, i as ir::NodeId) {
                Some(f) => escape_analysis::Op::Load(f),
                None => ir_op_to_ea_op(&ir_node.op),
            },
            ir::Op::Store(_) => match ir_load_store_field_index(ir_graph, i as ir::NodeId) {
                Some(f) => escape_analysis::Op::Store(f),
                None => ir_op_to_ea_op(&ir_node.op),
            },
            // ── Identity observations (docs/jit/escape-analysis.md §4, §6.2) ──
            //
            // Both arms below were previously fail-closed *by accident*: an
            // `ir::Op::Cmp` hit `ir_op_to_ea_op`'s `Op::Other` catch-all and an
            // identity-hash call hit `EaOp::Call`, whose rule escapes every
            // reference argument. The outcome was right and the reason was not
            // — it was unmeasurable, and it would silently become WRONG if
            // `Op::Other` were relaxed or `Op::Call` ever gained an "inlined
            // intrinsic, does not escape" arm.
            //
            // `EaOp::RefCompare` observes ALL its inputs and `EaOp::IdentityHash`
            // observes input 0 (`escape_analysis::find_identity_observations`),
            // and neither escapes anything — so misclassifying a node INTO
            // either variant would be a relaxation. Both predicates are
            // therefore written to fire only on a shape that provably is one.
            // ── Array element access ──────────────────────────────────
            //
            // An element access with a CONSTANT index is a field access on the
            // array: slot `i` of an N-slot allocation. Mapping it that way is
            // what lets a small constant-length array be scalar-replaced at
            // all, and it is sound in both directions:
            //
            //   * the array is an allocation of THIS graph -> the analysis
            //     resolves the holder, `field_in_range` checks `i < len`
            //     against the array's own proven length, and an out-of-range
            //     constant index is refused (its `ArrayIndexOutOfBounds` throw
            //     must survive);
            //   * the array is anything else (a `Param`, a call result) -> the
            //     holder resolves to no allocation, `field_in_range` answers
            //     false, and the access takes the same conservative path a
            //     field access on an unknown holder takes.
            //
            // A NON-constant index keeps the old `EaOp::Call` mapping, which
            // arg-escapes the array reference. That is the fail-closed answer:
            // the access names a slot the analysis cannot identify, so no slot
            // may be folded and the array must stay on the heap. It also means
            // an array with even ONE unresolvable access is refused as a whole,
            // which is exactly right.
            ir::Op::ArrayLoad(mk) => {
                // Wide chunk reads on a narrower array (e.g. `String.equals` reading
                // `MemKind::Int`/`Long` out of `byte[]`) span multiple element slots,
                // so model them as opaque `Call` escapes rather than single-slot loads.
                let mismatch = ir_node
                    .inputs
                    .get(2)
                    .and_then(|&arr| ir_graph.node_opt(arr))
                    .is_some_and(|an| {
                        matches!(
                            (an.op.clone(), mk),
                            (
                                ir::Op::NewArray { element_type, .. },
                                _
                            ) if !matches!(
                                (element_type, mk),
                                (0, ir::MemKind::Ref)
                                    | (4 | 8, ir::MemKind::Byte)
                                    | (5, ir::MemKind::Char)
                                    | (9, ir::MemKind::Short)
                                    | (6, ir::MemKind::Float)
                                    | (10, ir::MemKind::Int)
                                    | (7, ir::MemKind::Double)
                                    | (11, ir::MemKind::Long)
                            )
                        )
                    });
                if mismatch {
                    escape_analysis::Op::Call
                } else {
                    match ir_array_const_index(ir_graph, i as ir::NodeId) {
                        Some(idx) => escape_analysis::Op::Load(idx),
                        None => escape_analysis::Op::Call,
                    }
                }
            }
            ir::Op::ArrayStore(_) => match ir_array_const_index(ir_graph, i as ir::NodeId) {
                Some(idx) => escape_analysis::Op::Store(idx),
                None => escape_analysis::Op::Call,
            },
            // A `newarray` whose length is a compile-time constant has a slot
            // count, which is the one fact array scalar replacement needs.
            ir::Op::NewArray { element_type, .. } => escape_analysis::Op::NewArray {
                element_type: *element_type,
                length: ir_new_array_const_length(ir_graph, i as ir::NodeId),
            },
            ir::Op::Cmp(_) if ir_cmp_is_ref_compare(ir_graph, ir_node) => {
                escape_analysis::Op::RefCompare
            }
            ir::Op::Call { info_ptr } if ir_call_is_identity_hash(ir_node, *info_ptr) => {
                identity_hash_calls.insert(i);
                escape_analysis::Op::IdentityHash
            }
            // JIT round 20 wave 12 (lane qLoop, W4L3-6): a fence of a fresh
            // finalizer-free allocation is a non-escaping use. Every other
            // fence keeps `ir_op_to_ea_op`'s `EaOp::Call`.
            ir::Op::KeepAlive if ir_keepalive_is_local_use(ir_graph, ir_node) => {
                escape_analysis::Op::KeepAlive
            }
            // JIT round 20 wave 12 (lane hFin): an allocation of a class the
            // compile resolved WITH a finalizer or reference registration
            // (`ir::Graph::finalizable_new_classes`) is never a candidate. The
            // VM registers a finalizable object, and a `java.lang.ref`
            // reference for discovery, at its ALLOCATION; a scalar-replaced
            // `new` makes no allocation, so `finalize()` would never run, and a
            // scalar `Reference` would hold its referent in a frame slot -- a
            // STRONG root -- so `get()` after a collection answers the object
            // HotSpot cleared. HotSpot's C2 marks both kinds `GlobalEscape`
            // (`ConnectionGraph::add_call_node`). The constructor-elision
            // predicate (`is_elidable_construction`) and the splice resolver's
            // constructor screen refuse a finalizable class, but the latter
            // asks only `has_finalizer`, not the reference kind, and a spliced
            // body never asks the former; this screen covers every path. An
            // `EaOp::Call` result is an object the analysis cannot name: a
            // value stored into it escapes globally (the referent too), its
            // loads are unknown, and its monitors are not elided.
            ir::Op::New { class_id, .. } if ir_graph.finalizable_new_classes.contains(class_id) => {
                escape_analysis::Op::Call
            }
            _ => ir_op_to_ea_op(&ir_node.op),
        };
        // Don't wire inputs yet — we need all id_map entries populated.
        let ea_id = ea.add_node(ea_op, vec![]);
        id_map[i] = ea_id;
    }

    // Block side table (`escape_analysis::Graph::blocks`). Only the ops whose
    // control is pinned at input 0 get an entry, and only when that input names
    // a real control node — a compact or malformed node contributes nothing and
    // is then simply not eligible for the one-block dominance proof.
    //
    // `Op::Guard` is deliberately absent from the "is this a block boundary"
    // question: it produces no control token (`ir::Op::is_control`), so a null
    // or bounds check does not end a block and the accesses either side of it
    // still name the same control node.
    for i in 0..ir_node_count {
        let ir_node = &ir_graph.nodes[i];
        if !matches!(
            ir_node.op,
            ir::Op::Load(_)
                | ir::Op::Store(_)
                | ir::Op::ArrayLoad(_)
                | ir::Op::ArrayStore(_)
                | ir::Op::New { .. }
                | ir::Op::NewArray { .. }
        ) {
            continue;
        }
        let Some(&ctrl) = ir_node.inputs.first() else {
            continue;
        };
        let Some(ctrl_node) = ir_graph.nodes.get(ctrl as usize) else {
            continue;
        };
        if !ctrl_node.op.is_control() {
            continue;
        }
        let (ea_id, ea_ctrl) = (id_map[i], id_map[ctrl as usize]);
        if ea_id != usize::MAX && ea_ctrl != usize::MAX {
            ea.blocks.insert(ea_id, ea_ctrl);
        }
    }

    // Second pass: wire inputs (skip Start/Return whose inputs are already set).
    for i in 0..ir_node_count {
        let ir_id = i as ir::NodeId;
        if ir_id == ir_graph.entry {
            continue;
        }
        let ea_id = id_map[i];
        let ir_node = &ir_graph.nodes[i];
        // The EA graph reads memory-access operands positionally in a *compact*
        // layout (`Store [holder, value]`, `Load [holder]`); the full-layout IR
        // node places the holder at input[2] and the store value at input[4].
        // Translate those two shapes; everything else is forwarded verbatim.
        // (A node whose expected operand is missing yields an empty input list,
        // which EA's `store_holder`/`load_holder` treat conservatively.)
        let map_id = |inp: ir::NodeId| -> escape_analysis::NodeId {
            id_map.get(inp as usize).copied().unwrap_or(usize::MAX)
        };
        let ea_inputs: Vec<escape_analysis::NodeId> = match &ir_node.op {
            ir::Op::Store(_) if ir_node.inputs.len() >= 5 => {
                vec![map_id(ir_node.inputs[2]), map_id(ir_node.inputs[4])]
            }
            ir::Op::Load(_) if ir_node.inputs.len() >= 3 => vec![map_id(ir_node.inputs[2])],
            // Array element access, re-packed into the same compact layout the
            // EA graph reads field access in: `Store [holder, value]`,
            // `Load [holder]`. The array reference is input 2 and the stored
            // value input 4; the index is NOT an EA operand at all -- it was
            // folded into the `Op::Load(i)` / `Op::Store(i)` payload above.
            // Forwarding verbatim would make the CONTROL edge the holder.
            //
            // Guarded on the node still being classified as a field op: an
            // access whose index was not constant kept the `EaOp::Call`
            // mapping, and a `Call` must keep ALL its reference operands or the
            // arg-escape rule stops seeing the array.
            ir::Op::ArrayStore(_)
                if ir_node.inputs.len() >= 5
                    && matches!(ea.nodes[ea_id].op, escape_analysis::Op::Store(_)) =>
            {
                vec![map_id(ir_node.inputs[2]), map_id(ir_node.inputs[4])]
            }
            ir::Op::ArrayLoad(_)
                if ir_node.inputs.len() >= 4
                    && matches!(ea.nodes[ea_id].op, escape_analysis::Op::Load(_)) =>
            {
                vec![map_id(ir_node.inputs[2])]
            }
            // EA layout contract: the locked reference is input 0. The IR node
            // carries `[ctrl, mem, obj]`, exactly like `Load`/`Store`, so
            // forwarding verbatim would attribute the monitor to the MEMORY
            // TOKEN and every lock decision would be made about the wrong node.
            ir::Op::MonitorEnter | ir::Op::MonitorExit if ir_node.inputs.len() >= 3 => {
                vec![map_id(ir_node.inputs[2])]
            }
            // `escape_analysis::Op::IdentityHash` reads the observed reference
            // at input 0 — the same slot `Op::MonitorEnter` uses, so the two
            // agree about which object a header read names. The IR call carries
            // `[ctrl, mem, args…]`, so the observed reference is input 2.
            // Forwarding verbatim would attribute the observation to the
            // CONTROL edge and let the real receiver slip through unobserved.
            // `ir_call_is_identity_hash` already required the arity.
            ir::Op::Call { .. } if identity_hash_calls.contains(&i) => {
                vec![map_id(ir_node.inputs[2])]
            }
            // W4L3-6: `escape_analysis::Op::KeepAlive` reads its referent at
            // input 0; the IR node is `[ctrl, ref]` (the predicate required
            // the arity). Forwarding verbatim would make the CONTROL edge the
            // fenced object.
            ir::Op::KeepAlive if matches!(ea.nodes[ea_id].op, escape_analysis::Op::KeepAlive) => {
                vec![map_id(ir_node.inputs[1])]
            }
            // `Op::Cmp` → `Op::RefCompare` needs NO re-packing: the IR node's
            // inputs are `[left, right]` and `find_identity_observations` reads
            // every input of a `RefCompare`.
            //
            // Everything else is forwarded verbatim EXCEPT its incoming memory
            // token (r9-ea). A token is an ordering edge naming the previous
            // memory operation, not a value the node reads — and the builder
            // threads every `getfield` onto the chain (`self.mem = load`), so
            // the token of a call, `ldc`, `getstatic`, `checkcast`,
            // `instanceof`, `athrow` or non-constant array access is often a
            // field `Op::Load`. `is_ref_producer` accepts a `Load`, so the
            // `Call` / `Other` / `Throw` escape rules escaped it, and through
            // its field edges every allocation that load could read:
            // `Box b = pair.box; foo();` escaped `b`'s allocation for no reason
            // but the order the two instructions ran in.
            //
            // Dropping the slot removes no real edge — nothing can reach an
            // object through an ordering token — and `ir::memory_token_slot` is
            // the canonical answer for which slot that is (arity-guarded, so a
            // compact hand-built node keeps every input). A memory-typed `Op::Phi`
            // has no single token slot and keeps its inputs; it is used only as
            // another node's token, which this arm now drops.
            _ => {
                let token = ir::memory_token_slot(ir_node);
                ir_node
                    .inputs
                    .iter()
                    .enumerate()
                    .filter(|&(k, _)| Some(k) != token)
                    .map(|(_, &inp)| map_id(inp))
                    .collect()
            }
        };
        ea.nodes[ea_id].inputs = ea_inputs.clone();
        // The load's memory token, for `escape_analysis::Graph::load_mem_tokens`
        // (r9-ea): the chain order the dominance stand-ins cross-check their
        // id order against. Only for a node the first pass classified as an EA
        // field/element `Load`; a token that did not map is simply not recorded,
        // which leaves that load to the id order alone.
        //
        // And, for every memory operation, its link in the chain itself
        // (`escape_analysis::Graph::mem_pred`, round 11 wave 2), which the
        // analysis walks instead of comparing token ids.
        let token = ir::memory_token_slot(ir_node).and_then(|slot| ir_node.inputs.get(slot));
        if let Some(&tok) = token {
            let ea_tok = map_id(tok);
            if ea_tok != usize::MAX {
                ea.mem_pred.insert(ea_id, ea_tok);
                if matches!(ea.nodes[ea_id].op, escape_analysis::Op::Load(_)) {
                    ea.load_mem_tokens.insert(ea_id, ea_tok);
                }
            }
        }
        // Rebuild use-edges for the targets.
        for &inp_ea in &ea_inputs {
            if inp_ea < ea.nodes.len() {
                ea.nodes[inp_ea].uses.push(ea_id);
            }
        }
    }

    mark_null_guarded_phis(ir_graph, &id_map, &mut ea);
    (ea, id_map)
}

/// Mark EA `Op::Phi` nodes whose every field/array access in `ir_graph` is
/// dominated by a non-null check (`phi != null` or `is_non_null_phi != 0`), so
/// `escape_analysis` can scalar-replace allocations merged with `Const(0)`.
fn mark_null_guarded_phis(
    ir_graph: &ir::Graph,
    id_map: &[usize],
    ea: &mut escape_analysis::Graph,
) {
    let users = crate::ir_optimize::build_users(ir_graph);
    let is_const = |id: ir::NodeId, ty: ir::IrType, val: i64| {
        ir_graph
            .node_opt(id)
            .is_some_and(|n| n.op == ir::Op::Const(val) && n.ty == ty)
    };
    // Map `is_non_null_phi` (Int) -> matching `Ref` Phi at the same Merge.
    let int_phi_matches_ref_phi = |int_phi: ir::NodeId, ref_phi: ir::NodeId| -> bool {
        let (Some(ip), Some(rp)) = (ir_graph.node_opt(int_phi), ir_graph.node_opt(ref_phi)) else {
            return false;
        };
        if ip.op != ir::Op::Phi
            || ip.ty != ir::IrType::Int
            || rp.op != ir::Op::Phi
            || rp.ty != ir::IrType::Ref
            || ip.inputs.len() != rp.inputs.len()
            || ip.inputs.first() != rp.inputs.first()
        {
            return false;
        }
        ip.inputs[1..]
            .iter()
            .zip(rp.inputs[1..].iter())
            .all(|(&iv, &rv)| {
                if is_const(rv, ir::IrType::Ref, 0) {
                    is_const(iv, ir::IrType::Int, 0)
                } else {
                    !is_const(iv, ir::IrType::Int, 0)
                }
            })
    };

    let mut guards_by_phi: HashMap<ir::NodeId, Vec<ir::NodeId>> = HashMap::new();
    for (iff_idx, iff) in ir_graph.nodes.iter().enumerate() {
        let is_guard = matches!(iff.op, ir::Op::Guard { .. });
        if (iff.op != ir::Op::If && !is_guard) || iff.inputs.len() != 2 {
            continue;
        }
        let cond_id = iff.inputs[1];
        let Some(cond) = ir_graph.node_opt(cond_id) else {
            continue;
        };
        let (cc, lhs, is_ref) = match cond.op {
            ir::Op::Cmp(cc) if matches!(cc, ir::CmpOp::Eq | ir::CmpOp::Ne) && cond.inputs.len() == 2 => {
                let (a, b) = (cond.inputs[0], cond.inputs[1]);
                if is_const(b, ir::IrType::Ref, 0) {
                    (cc, a, true)
                } else if is_const(a, ir::IrType::Ref, 0) {
                    (cc, b, true)
                } else if is_const(b, ir::IrType::Int, 0) {
                    (cc, a, false)
                } else if is_const(a, ir::IrType::Int, 0) {
                    (cc, b, false)
                } else {
                    continue;
                }
            }
            ir::Op::Phi if cond.ty == ir::IrType::Int => (ir::CmpOp::Ne, cond_id, false),
            _ => continue,
        };
        let non_null_proj = if is_guard {
            if cc != ir::CmpOp::Ne { continue; }
            iff_idx as ir::NodeId
        } else {
            let mut projs = [ir::NO_NODE; 2];
            for &u in &users[iff_idx] {
                match ir_graph.node_opt(u).map(|n| &n.op) {
                    Some(ir::Op::Proj(0)) => projs[0] = u,
                    Some(ir::Op::Proj(1)) => projs[1] = u,
                    _ => {}
                }
            }
            let p = if cc == ir::CmpOp::Ne { projs[0] } else { projs[1] };
            if p == ir::NO_NODE { continue; }
            p
        };
        if is_ref {
            if matches!(
                ir_graph.node_opt(lhs).map(|n| (&n.op, n.ty)),
                Some((ir::Op::Phi, ir::IrType::Ref))
            ) {
                guards_by_phi.entry(lhs).or_default().push(non_null_proj);
            }
        } else if let Some(merge) = ir_graph
            .node_opt(lhs)
            .filter(|n| n.op == ir::Op::Phi && n.ty == ir::IrType::Int)
            .and_then(|n| n.inputs.first().copied())
        {
            for &u in users.get(merge as usize).into_iter().flatten() {
                if int_phi_matches_ref_phi(lhs, u) {
                    guards_by_phi.entry(u).or_default().push(non_null_proj);
                }
            }
        }
    }

    if guards_by_phi.is_empty() {
        return;
    }

    let mut not_dom_cache: HashMap<ir::NodeId, rustc_hash::FxHashSet<ir::NodeId>> = HashMap::new();
    for (ref_phi, projs) in guards_by_phi {
        let Some(ea_phi) = id_map.get(ref_phi as usize).copied().filter(|&x| x != usize::MAX) else {
            continue;
        };
        let mut all_guarded = true;
        for &u in users.get(ref_phi as usize).into_iter().flatten() {
            let Some(un) = ir_graph.node_opt(u) else {
                continue;
            };
            let needs_guard = match &un.op {
                ir::Op::Load(_) | ir::Op::Store(_) => un.inputs.get(2) == Some(&ref_phi),
                ir::Op::ArrayLength => un.inputs.get(1) == Some(&ref_phi),
                _ => false,
            };
            if !needs_guard {
                continue;
            }
            let Some(&ctrl) = un.inputs.first() else {
                all_guarded = false;
                break;
            };
            let dominated = projs.iter().any(|&p| {
                if matches!(ir_graph.node_opt(p).map(|n| &n.op), Some(ir::Op::Guard { .. })) {
                    let g_ctrl = ir_graph.nodes[p as usize].inputs.first().copied();
                    if g_ctrl == Some(ctrl) && u > p {
                        return true;
                    }
                }
                let not_dom = not_dom_cache
                    .entry(p)
                    .or_insert_with(|| crate::ir_optimize::control_not_dominated_by(ir_graph, &users, p));
                !not_dom.contains(&ctrl)
            });
            if !dominated {
                all_guarded = false;
                break;
            }
        }
        if all_guarded {
            ea.null_guarded_phis.insert(ea_phi);
        }
    }
    // Propagate null-guardedness backwards to input Phis whose only live users
    // are already null-guarded Phis (e.g. a callee return Phi feeding an outer Phi).
    let mut ir_guarded: rustc_hash::FxHashSet<ir::NodeId> = ir_graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(idx, n)| {
            if n.op == ir::Op::Phi && n.ty == ir::IrType::Ref {
                let ea_id = *id_map.get(idx)?;
                if ea_id != usize::MAX && ea.null_guarded_phis.contains(&ea_id) {
                    return Some(idx as ir::NodeId);
                }
            }
            None
        })
        .collect();
    let mut changed = !ir_guarded.is_empty();
    while changed {
        changed = false;
        let snapshot: Vec<ir::NodeId> = ir_guarded.iter().copied().collect();
        for rp in snapshot {
            let Some(rnode) = ir_graph.node_opt(rp) else { continue };
            for &inp in rnode.inputs.iter().skip(1) {
                if ir_guarded.contains(&inp) {
                    continue;
                }
                let Some(inode) = ir_graph.node_opt(inp) else { continue };
                if inode.op != ir::Op::Phi || inode.ty != ir::IrType::Ref {
                    continue;
                }
                let all_users_guarded = users.get(inp as usize).into_iter().flatten().all(|&u| {
                    let Some(un) = ir_graph.node_opt(u) else { return true };
                    un.op == ir::Op::Dead || ir_guarded.contains(&u)
                });
                if all_users_guarded {
                    if let Some(&ea_id) = id_map.get(inp as usize).filter(|&&x| x != usize::MAX) {
                        ea.null_guarded_phis.insert(ea_id);
                    }
                    ir_guarded.insert(inp);
                    changed = true;
                }
            }
        }
    }
}

/// True when `node` (an `ir::Op::Cmp`) is an `if_acmpeq`/`if_acmpne` — a
/// comparison of two object *addresses*, which is one of the three ways the JVM
/// observes an object's identity without publishing it.
///
/// Two shapes are deliberately excluded, because neither observes an address:
///
/// * a comparison with a non-`Ref` operand — an `if_icmp*` or a `lcmp`/`fcmp`
///   result test, which never sees a reference at all;
/// * **`ifnull` / `ifnonnull`**. The builder lowers those to the same
///   `Op::Cmp` against `aconst_null`, which is an `Op::Const(0)` typed
///   `IrType::Ref` — so a pure "both operands are `Ref`" test would classify
///   every null check in the program as an identity observation and refuse
///   scalar replacement for every object that is ever null-checked. A fresh
///   allocation is non-null by construction, so `o == null` reads no address;
///   it is answerable without the object existing. Only the *null literal* is
///   excluded, not `Op::Const` in general — an interned constant oop, if one is
///   ever introduced, must keep being treated as a real reference.
fn ir_cmp_is_ref_compare(ir_graph: &ir::Graph, node: &ir::Node) -> bool {
    if node.inputs.len() < 2 {
        return false;
    }
    node.inputs[..2].iter().all(|&inp| {
        ir_graph
            .nodes
            .get(inp as usize)
            .is_some_and(|n| n.ty == ir::IrType::Ref && n.op != ir::Op::Const(0))
    })
}



/// True when `node` is an `ir::Op::KeepAlive` (`[ctrl, ref]`) whose referent
/// is DIRECTLY an `ir::Op::New` of a class this compile resolved with no
/// finalizer (`ir::Graph::finalizer_free_new_classes`), and the switch is on.
/// Such a fence is mapped to `escape_analysis::Op::KeepAlive`, a use that
/// escapes nothing; see that variant for the soundness argument. The class
/// gate is the finalizer half of it: a finalizable object is registered at its
/// allocation, so eliding the allocation would drop the registration, and the
/// fence is exactly the idiom such classes use. (`is_elidable_construction`
/// refuses those classes' constructors too, but a spliced constructor does not
/// ask it.) A φ or any other referent shape keeps the `EaOp::Call` mapping.
///
/// The same predicate picks the fences the scalar-replacement plan retires
/// with the allocation (`plan_scalar_replacement`), so the analysis and the
/// applier cannot disagree about which fences are local uses.
fn ir_keepalive_is_local_use(ir_graph: &ir::Graph, node: &ir::Node) -> bool {
    if node.op != ir::Op::KeepAlive || node.inputs.len() != 2 {
        return false;
    }
    let finalizer_free = match ir_graph.node_opt(node.inputs[1]).map(|n| &n.op) {
        Some(ir::Op::New { class_id, .. }) => {
            ir_graph.finalizer_free_new_classes.contains(class_id)
                && !ir_graph.finalizable_new_classes.contains(class_id)
        }
        _ => false,
    };
    finalizer_free
}

/// True when an `ir::Op::Call` is a **resolved** identity-hash intrinsic, whose
/// argument's address is therefore observed.
///
/// This is a *relaxation* — it stops the call escaping its reference arguments
/// through the `escape_analysis::Op::Call` rule — so it fires only where the
/// target is provably `Object`'s header-derived hash, never on a virtual call
/// that could dispatch to an override:
///
/// * `System.identityHashCode` is `static`: its answer is the header hash of
///   whatever it is handed, whatever that object's class does with `hashCode`.
///   It is the ONLY shape accepted.
/// * `Object.hashCode()` is NOT accepted, not even as an `invokespecial`
///   (r9-ea). This arm used to take `invokespecial java/lang/Object.hashCode()I`
///   on the reasoning that a non-virtual call "provably lands on `Object`'s
///   implementation". It does not: under `ACC_SUPER` (set by every modern
///   compiler) an `invokespecial` naming a SUPERCLASS of the current class
///   selects starting at the current class's DIRECT superclass (JVMS §6.5
///   `invokespecial`), so it runs the nearest override between the two —
///   arbitrary Java that may publish its receiver. javac names `Object` there
///   only when `Object` IS the direct superclass, but a spliced body from
///   another compiler need not, and classifying that call as an escape-free
///   identity observation lets lock elision delete a monitor on an object the
///   override just handed to another thread. A *virtual* `hashCode()` was
///   already refused for the same reason. The cost: a `super.hashCode()`
///   receiver now arg-escapes through the ordinary `EaOp::Call` rule, and it
///   was refused scalar replacement either way.
///
/// The arity check is load-bearing: the second pass re-packs the observed
/// reference from input 2 into `EaOp::IdentityHash`'s input 0, and an
/// `IdentityHash` with no input observes *nothing* while also no longer
/// escaping the receiver.
///
/// SAFETY / contract: `info_ptr` is the address of a `JitInvokeInfo` kept alive
/// for the whole compile by the `CompiledMethod`'s `_jit_invoke_infos` arena —
/// the same contract `ir_lower`'s `Op::Call` arm relies on when it reads
/// `invoke_kind`. A hand-built test graph that wants an `Op::Call` must use
/// `info_ptr: 0` (rejected here without a dereference) or a real interned info.
fn ir_call_is_identity_hash(node: &ir::Node, info_ptr: usize) -> bool {
    // `[ctrl, mem, arg0]` — the observed reference is arg0.
    if info_ptr == 0 || node.inputs.len() < 3 {
        return false;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see this function's contract.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    match (info.class_name, info.method_name, info.descriptor) {
        // invoke_kind 3 = static.
        ("java/lang/System", "identityHashCode", "(Ljava/lang/Object;)I") => info.invoke_kind == 3,
        // `Object.hashCode()` deliberately absent, even as `invokespecial` --
        // see this function's doc.
        _ => false,
    }
}

// ── The monitor half of the bridge (docs/jit/lock-elimination.md §6.2) ──
//
// WIRED. `ir::Op::MonitorEnter`/`MonitorExit` exist, and both passes of
// `escape_analysis_from_ir` map them: the op choice in `ir_op_to_ea_op`, and the
// operand re-packing that forwards `inputs[2]`, the locked reference. (The IR
// node carries `[ctrl, mem, obj]`; forwarding it verbatim would attribute the
// monitor to the memory token.) `apply_ea_to_ir`'s elision loop is
// all-or-nothing per object, the precondition `lock-elimination.md` §6.1 sets.
//
// `Object.wait`/`notify`/`notifyAll` ⇒ `EaOp::MonitorWait`/`MonitorNotify` are
// still NOT wired. Those mappings are relaxations (they stop escaping the
// receiver through the `Op::Call` rule), so they must land together with a test
// that a waited-on receiver is refused elision (`waits_or_notifies_on`, the `E3`
// refusal), not before.
//
// `athrow` ⇒ `EaOp::Throw` — WIRED, cov-07. `ir::Op::Throw` now exists
// (`IrBuilder::build`'s `0xbf` arm) and maps below with NO operand
// re-packing: its `[ctrl, mem, exc]` layout is forwarded verbatim by the
// second pass's default arm, exactly like `Op::Return`'s `[ctrl, val]` — the
// escape rule at `escape_analysis::Op::Return | Op::Throw` iterates every
// input and filters by `is_ref_producer`, so the extra non-ref `ctrl`/`mem`
// inputs are harmless.
//
// `escape_analysis::program_order_proves_dominance` was NOT given a
// `may_throw` term, and does not need one: `Op::Throw` always LEAVES the
// frame (the compiled body never branches to an in-method handler — see
// `Op::Throw`'s own doc comment in `ir.rs`), so it cannot create a control
// edge back to a lower-id load, which is the only thing that predicate
// guards against. See `cov-07-athrow-RETIRED-*.md`.

/// Map a single `ir::Op` variant to its `escape_analysis::Op` counterpart.
fn ir_op_to_ea_op(op: &ir::Op) -> escape_analysis::Op {
    use escape_analysis::Op as EaOp;
    match op {
        ir::Op::Start => EaOp::Start,
        ir::Op::Return => EaOp::Return,
        ir::Op::If => EaOp::If,
        // A switch diverges control exactly as an `If` does, and the EA side
        // has no other way to learn that. As `Other` it was invisible to
        // `escape_analysis::program_order_proves_dominance`, and once
        // `collapse_trivial_merges` (LICM, unroll) had removed the single-input
        // merge at each case target, a method whose cases all return carried
        // no `If`, `Merge` or multi-input φ at all: `switch (k) { case 0:
        // o.x = 5; return 100; default: o.y = 1; return o.x; }` forwarded the
        // case-0 store to the default arm's load and returned 5 (round 11).
        // Its `[ctrl, key]` layout is the `If`'s `[ctrl, cond]`, and the key is
        // never a reference.
        ir::Op::Switch { .. } => EaOp::If,
        // A loop-header join is a join. It used to fall into `Other`, which
        // `program_order_proves_dominance` does not refuse (round 11 wave 2).
        ir::Op::Merge | ir::Op::Region => EaOp::Merge,
        ir::Op::Phi => EaOp::Phi,
        ir::Op::Const(v) => EaOp::Const(*v),
        ir::Op::Param(idx) => EaOp::Param(*idx),
        ir::Op::Add => EaOp::Add,
        ir::Op::Sub => EaOp::Sub,
        ir::Op::Mul => EaOp::Mul,
        ir::Op::Load(mk) => EaOp::Load(*mk as usize),
        ir::Op::Store(mk) => EaOp::Store(*mk as usize),
        // Monitors: the variants now exist, so lock elision and coarsening can
        // finally see the operations they were written for. Operand re-packing
        // is in the second pass — forwarding `[ctrl, mem, obj]` verbatim would
        // attribute the monitor to the memory token.
        ir::Op::MonitorEnter => EaOp::MonitorEnter,
        ir::Op::MonitorExit => EaOp::MonitorExit,
        // cov-07. No re-packing needed — see the section comment above.
        ir::Op::Throw => EaOp::Throw,
        ir::Op::New {
            class_id,
            num_fields,
        } => EaOp::New {
            class_id: *class_id,
            num_fields: *num_fields,
        },
        // No graph to ask, so no length: `None` is the fail-closed answer and
        // makes the array a non-candidate. `escape_analysis_from_ir` fills the
        // length itself for the nodes it bridges.
        ir::Op::NewArray { element_type, .. } => EaOp::NewArray {
            element_type: *element_type,
            length: None,
        },
        ir::Op::Call { .. } => EaOp::Call,
        // cov-01. `EaOp::Call` is the conservative mapping and the honest one:
        // all three lower to a runtime helper that can run arbitrary Java, and
        // their memory shape in `ir::Op::memory_shape` is already
        // `MemAccess::Opaque` for that reason — the two classifications must
        // not disagree. None of the three has a reference INPUT, so the
        // arg-escape half of the `Call` rule is a no-op; what matters is that
        // the reference each PRODUCES is treated like a call result rather than
        // like a fresh allocation, because none of them is one. An interned
        // literal, a class mirror and a static field's referent are all
        // pre-existing objects that other threads can already see.
        ir::Op::ConstString { .. } | ir::Op::ConstClass { .. } | ir::Op::LoadStatic { .. } => {
            EaOp::Call
        }
        // nio21 wave 15 (lane L3): a deferred `new` runs the resolving helper
        // (a user class loader, `<clinit>`: arbitrary Java), and its result has
        // no compile-time layout, so it is never a scalar-replacement candidate.
        // `EaOp::Call`, for the reason the three above are.
        ir::Op::NewCp { .. } => EaOp::Call,
        // `putstatic` (round 11 wave 10). A static write publishes the stored
        // reference to every thread, so the honest state is `GlobalEscape`,
        // which is what `EaOp::Other`'s rule gives its reference operands --
        // `EaOp::Call` would say only `ArgEscape` ("reaches a callee"), and put
        // the object on the (test-only) `stack_allocatable` list. Both refuse
        // scalar replacement and lock elision; stated here rather than left
        // to the catch-all so the choice is visible. The memory token is
        // dropped by the second pass, so the value is the only operand EA sees.
        ir::Op::StoreStatic { .. } => EaOp::Other,
        ir::Op::ArrayLength => EaOp::ArrayLength,
        // Array element access, for the callers that have no graph to ask.
        // `escape_analysis_from_ir` no longer reaches this arm: it classifies
        // an access with a CONSTANT index as a field access on the array (see
        // its first pass), which is what makes a small constant-length array
        // replaceable. Everything else — a non-constant index, and every
        // caller of this graph-free function — keeps `EaOp::Call`, whose
        // handling marks every reference input `ArgEscape` and so refuses the
        // array. That is the fail-closed answer for an access naming a slot
        // nobody could identify.
        ir::Op::ArrayLoad(_) | ir::Op::ArrayStore(_) => EaOp::Call,
        // Round 11 wave 14 (lane osrmerge): the opaque OSR merge. Stated, not
        // left to the catch-all, because the design page suggested
        // `EaOp::Param` for `OsrLocal` and that would be wrong here: a
        // `Param(idx)` is an ARGUMENT index to this analysis, and an OSR local
        // is a JVM local slot. `Other` is the fail-closed answer on every
        // consumer that matters — a φ merging an allocation with it fails the
        // scalar-replacement singleton test, and `ref_operand_origin` answers
        // `Unknown` for it, so no lock on such a φ is elided. The flag and the
        // memory state carry no reference at all.
        ir::Op::OsrLocal(_) | ir::Op::OsrEntryFlag { .. } | ir::Op::OsrMemory => EaOp::Other,
        // JIT round 19 wave 3 (lane eager3): an `Int` test of a class's init
        // word; it carries no reference.
        ir::Op::ClassInitTest { .. } => EaOp::Other,
        // nio21 wave 19 (lane L3): the current thread's `Thread` mirror, a
        // reference of unknown origin (never an allocation of this compile).
        ir::Op::CurrentThreadMirror { .. } | ir::Op::VthreadBoundaryTest { .. } => EaOp::Other,
        // JIT round 20 wave 11 (lane pIndy, SPLICE19-1): a VM root word's
        // object (a call site, a handle), never an allocation of this compile.
        ir::Op::IndyRootRef { .. } => EaOp::Other,
        // JIT round 19 wave 5 (lane handler5, SPLICE4-1): the compiled handler
        // entry. The caught throwable is a reference of unknown origin (the
        // callee built it), so `Other`, for `OsrLocal`'s reason; the flag
        // carries no reference.
        ir::Op::CatchEntryFlag { .. } | ir::Op::CaughtException => EaOp::Other,
        // nio20 L2: the `reachabilityFence` keep-alive `[ctrl, ref]`. Mapped as
        // the call it replaces, so its referent stays `ArgEscape` -- never
        // scalar-replaced out from under the live range the node exists for.
        ir::Op::KeepAlive => EaOp::Call,
        // nio21 wave 3 L2: a call-site exception edge. Stated, not left to
        // the catch-all. The flag reads no reference (its call input is an
        // ordering edge; `Other` would at most mark a call RESULT escaping,
        // which no allocation is). The caught throwable is an object the
        // callee published -- never an allocation of this graph -- so
        // `Other` is the fail-closed origin: `Unknown` for
        // `ref_operand_origin`, and a φ merging it fails the
        // scalar-replacement singleton test. The edge's `If` is classified
        // like every other `If`.
        ir::Op::CallThrew { .. } => EaOp::Other,
        ir::Op::Dead => EaOp::Dead,
        // Any control op not named above is one this mapping has not been
        // taught. `program_order_proves_dominance` is a denylist over EA ops,
        // so mapping it to `Other` would let it split control unseen, which is
        // how `Switch` reopened the id-order hole. `If` makes the analysis
        // refuse to read id order as dominance instead. (A `Proj` only names
        // one output of a control op that is already classified.)
        other if other.is_control() && !matches!(other, ir::Op::Proj(_)) => EaOp::If,
        // All other IR ops (Proj, ConstF, conversions, bitwise, Cmp, Div, Rem,
        // Neg, etc.) have no EA-specific behaviour.
        _ => EaOp::Other,
    }
}

// ---------------------------------------------------------------------------
// Escape analysis: apply EA results to the IR graph
// ---------------------------------------------------------------------------

// ── Memory-token chain surgery (EA-local twin of `ir_optimize`'s) ────
//
// Every memory-effecting node carries an incoming *memory token* naming the
// previous writer and hands itself on as the token for the next one. That chain
// is the only ordering relation the IR has between two writes. Marking such a
// node `Op::Dead` without first rewiring its token consumers leaves the
// surviving memory operation's token slot pointing into the hole: it has lost
// the transitive ordering edge to everything written before the deleted node,
// and the scheduler is then free to hoist it above those writes. That is the
// defect `ir_optimize::eliminate_dead_stores` was fixed for in f00cc5dd8; this
// pass had exactly the same hole — for its stores, its loads AND its `Op::New`.
//
// The token predicates are not copies: `ea_memory_token_slot` /
// `ea_is_memory_token_slot` below delegate to `ir::memory_token_slot` /
// `ir::is_memory_token_slot`, the single table `ir_optimize` delegates to as
// well. (This note used to call them private twins of `ir_optimize`'s, at line
// numbers long gone; the second one still carried its own φ arm.) The *kill*
// helper,
// `kill_store_splicing_memory_chain`, is deliberately NOT reused even if it
// were public: it is `Op::Store`-only, and it refuses any node a safepoint slot
// names — whereas an eliminated `Op::New` must KEEP being named by its snapshot
// slots, because that slot is the virtual-object descriptor
// `ir_lower::resolve_frame_state` resolves through `ScalarReplacementMap`.

// ---------------------------------------------------------------------------
// Escape analysis: cold-path information
// ---------------------------------------------------------------------------

/// The control-flow predecessors of `node`, as input indices.
///
/// This is the verifier's table, `ir_verify::control_input_indices`, not a
/// copy of it: a control edge this function does not see is a path
/// `ea_cold_control_nodes` will not consider when deciding a merge is cold,
/// and the hand-kept copy that used to live here had already fallen behind
/// once (`Switch`, the monitor ops, `InstanceOf`/`CheckCast`/`Unbox` and the
/// production `ArrayLength` form). `Start` and every floating pure node answer
/// empty: a node with no control input has no fixed position, so it is never
/// cold.
fn ea_control_preds(node: &ir::Node) -> &[ir::NodeId] {
    // The range is always within `inputs` (the verifier builds it from
    // `inputs.len()`); `get` keeps a disagreement a no-edge answer, not a panic.
    node.inputs
        .get(crate::ir_verify::control_input_indices(node))
        .unwrap_or(&[])
}

/// Every IR node that executes only on a profiled-cold path.
///
/// This is the producer `escape_analysis::Graph::cold_nodes` never had. Without
/// it `EscapeAnalysisResult::partial_escapes` is always empty and the
/// `EscapeState::PartialEscape` lattice level is dead code — see
/// `docs/jit/escape-analysis.md` §2 and §6.3.
///
/// # What "cold" means here, exactly
///
/// `hints` is the `ir_branch_hints` map: keyed by a conditional branch's
/// bytecode PC (`Node::bytecode_pc` on the `Op::If`), value `true` = usually
/// TAKEN, `false` = usually NOT taken. The builder gives `Op::If` a `Proj(0)`
/// true edge that goes to the branch target and a `Proj(1)` false edge that
/// falls through, so the *cold* projection is `Proj(1)` for a usually-taken
/// branch and `Proj(0)` for a usually-not-taken one.
///
/// `profile::BranchCounts` decides "usually" at 90/10 with ≥ 20 samples, so this
/// is a **bias, not a proof of never**. That is why it may only ever feed the
/// reported-only `PartialEscape` classification: an object reported partial has
/// still escaped for real, and every *acting* consumer (`find_scalar_replacements`,
/// `find_lock_elisions`) tests the connection graph's unrefined state. A future
/// partial-escape applier that actually sinks an allocation should tighten this
/// source to a never-observed edge before relying on it.
///
/// # Why over-marking is safe and under-marking is the default
///
/// `Graph::mark_cold` is additive and monotone: more cold nodes can only move
/// an allocation from `ArgEscape`/`GlobalEscape` to the reported
/// `PartialEscape`, which no consumer acts on. The propagation below is
/// nevertheless deliberately conservative in the *under*-marking direction:
///
/// * a `Merge`/`Region` is cold only when EVERY predecessor is cold;
/// * consequently a loop whose header is entered coldly never converges to
///   cold, because its back edge is only cold once the header is — a precision
///   loss, not a soundness one;
/// * a node with no control input (a floating `Const`/`Add`/`Phi`) is never
///   cold, because it has no fixed position to be cold at.
pub(crate) fn ea_cold_control_nodes(
    ir_graph: &ir::Graph,
    hints: &HashMap<usize, bool>,
) -> std::collections::HashSet<ir::NodeId> {
    let mut cold: std::collections::HashSet<ir::NodeId> = std::collections::HashSet::new();
    if hints.is_empty() {
        return cold;
    }

    // Seed: the never-taken projection of each profiled `Op::If`. One pass over
    // the projections (each names its `If` at input 0) rather than a node scan
    // per `If`, which was O(#If × N).
    let mut worklist: Vec<ir::NodeId> = Vec::new();
    for (pidx, p) in ir_graph.nodes.iter().enumerate() {
        let k = match p.op {
            ir::Op::Proj(k @ (0 | 1)) => k,
            _ => continue,
        };
        let Some(branch) = p.inputs.first().and_then(|&b| ir_graph.node_opt(b)) else {
            continue;
        };
        if branch.op != ir::Op::If {
            continue;
        }
        let usually_taken = match branch.bytecode_pc.and_then(|pc| hints.get(&pc)) {
            Some(&t) => t,
            None => continue, // inconclusive profile — nothing is cold here
        };
        let cold_proj = if usually_taken { 1u16 } else { 0u16 };
        if k == cold_proj && cold.insert(pidx as ir::NodeId) {
            worklist.push(pidx as ir::NodeId);
        }
    }
    if cold.is_empty() {
        return cold;
    }

    // Forward closure: a live node is cold once every control predecessor is.
    // A worklist over control successors reaches the same least fixed point as
    // re-sweeping every node until nothing changes, in O(N + E) instead of up
    // to N sweeps of N nodes.
    let mut succs: Vec<Vec<ir::NodeId>> = vec![Vec::new(); ir_graph.nodes.len()];
    for (idx, n) in ir_graph.nodes.iter().enumerate() {
        if n.op == ir::Op::Dead {
            continue;
        }
        for &p in ea_control_preds(n) {
            if let Some(list) = succs.get_mut(p as usize) {
                list.push(idx as ir::NodeId);
            }
        }
    }
    while let Some(c) = worklist.pop() {
        let Some(users) = succs.get(c as usize) else {
            continue;
        };
        for &u in users {
            if cold.contains(&u) {
                continue;
            }
            let Some(n) = ir_graph.node_opt(u) else {
                continue;
            };
            if ea_control_preds(n).iter().all(|p| cold.contains(p)) {
                cold.insert(u);
                worklist.push(u);
            }
        }
    }
    cold
}

/// Feed the profiled cold paths into an EA graph built by
/// [`escape_analysis_from_ir`], translating IR ids through the same `id_map`
/// the results are read back through.
///
/// Call it between the bridge and `escape_analysis::analyze_escapes`; with an
/// empty `hints` map (profiling off — the default) it marks nothing and the
/// analysis is byte-identical to what it was before.
pub(crate) fn ea_mark_cold_from_branch_hints(
    ea: &mut escape_analysis::Graph,
    ir_graph: &ir::Graph,
    id_map: &[escape_analysis::NodeId],
    hints: &HashMap<usize, bool>,
) {
    for ir_id in ea_cold_control_nodes(ir_graph, hints) {
        // A node the bridge did not translate (`usize::MAX`) names nothing in
        // the EA graph; skipping it only under-marks, which is the safe way to
        // be wrong here.
        if let Some(&ea_id) = id_map.get(ir_id as usize) {
            if ea_id != usize::MAX {
                ea.mark_cold(ea_id);
            }
        }
    }
}

/// The input slot carrying `node`'s incoming memory token, or `None` when this
/// op does not consume one.
///
/// Mirrors `ir_optimize::memory_token_slot`, arity guard included: the compact
/// hand-built `[base, value]` `Store` layout's slot 1 is a *value*, not a token,
/// so only the documented full `[ctrl, mem, …]` form has one.
fn ea_memory_token_slot(node: &ir::Node) -> Option<usize> {
    // Delegates to the single table (`ir::Op::memory_shape`). This was the
    // third hand-maintained copy of the arity list; the moment monitors joined
    // the table the copies started answering `None` for a real token slot — and
    // this is the copy `apply_ea_to_ir`'s `value_used` check is built on, so a
    // stale answer here is what would let the EA applier treat a monitor's
    // ordering edge as a value it may rewrite.
    ir::memory_token_slot(node)
}

/// True when input `idx` of `node` is a memory *token* — an ordering edge
/// naming the previous writer — rather than a value the node reads. A
/// memory-typed φ is the one op whose token edges are every value input rather
/// than a single slot. Delegates to `ir::is_memory_token_slot`, which answers
/// exactly that.
pub(crate) fn ea_is_memory_token_slot(node: &ir::Node, idx: usize) -> bool {
    ir::is_memory_token_slot(node, idx)
}

/// Whether `victim` can be spliced out of the memory-token chain: either
/// nothing names it as a token, or it has an incoming token of its own to hand
/// on to whoever does.
///
/// Same bias as `ir_optimize::kill_store_splicing_memory_chain`: a node we
/// decline to delete is a missed optimization, a node deleted out of a chain we
/// could not repair is wrong code.
fn ea_splice_feasible(ir_graph: &ir::Graph, victim: ir::NodeId) -> bool {
    let named_as_token = ir_graph.nodes.iter().any(|n| {
        n.op != ir::Op::Dead
            && n.inputs
                .iter()
                .enumerate()
                .any(|(i, &inp)| inp == victim && ea_is_memory_token_slot(n, i))
    });
    if !named_as_token {
        return true;
    }
    ir_graph
        .node_opt(victim)
        .and_then(|n| ea_memory_token_slot(n).and_then(|s| n.input_opt(s)))
        .is_some()
}

/// True when some safepoint snapshot slot names `id` — a local, an operand-stack
/// entry, or a held monitor.
///
/// A CHAIN snapshot (round 13 wave 3, `ir::SpliceScopeChain`) that no node
/// names does not count ([`ea_snapshot_pins`]).
fn ea_snapshot_names(ir_graph: &ir::Graph, id: ir::NodeId) -> bool {
    let claimed = ea_claimed_chain_snapshots(ir_graph);
    ir_graph.safepoints.iter().enumerate().any(|(si, sp)| {
        ea_snapshot_pins(sp, si, &claimed)
            && sp
                .locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&v| v == id)
    })
}

/// May snapshot `si` keep an allocation it names from being scalar-replaced?
///
/// Every frame of the compiling method may. A chain snapshot recorded inside a
/// spliced body (round 13 wave 3, lane framestate) may not, unless a node names
/// it (`claimed`: an unrolled copy's per-iteration frame, which `ir_lower`
/// REQUIRES and could not replace). The unnamed ones are an alternative the
/// lowerer PREFERS to the flat frame at the outermost `invoke` -- and falls
/// back from whenever a slot holds a scalar-replaced or removed object
/// (`deopt::inlined_chain_refusal`). The flat frame never names an object the
/// spliced body allocated (it did not exist at the `invoke`), so letting the
/// chain pin one would take scalar replacement away from exactly the splices
/// that exist for it and buy nothing. [`ir_prune_unconsumable_snapshots`]
/// drops such a chain snapshot once escape analysis has removed an object it
/// names, so the install verifier never meets its dead slot.
fn ea_snapshot_pins(
    sp: &ir::SafepointSnapshot,
    si: usize,
    claimed: &std::collections::HashSet<u32>,
) -> bool {
    !sp.is_splice_state() || claimed.contains(&(si as u32))
}

/// Round 13 wave 6 (lane chain2): must an allocation stay an allocation
/// because a chain snapshot the lowerer REQUIRES ([`ea_claimed_chain_snapshots`])
/// names it, and that chain could not describe it once removed?
///
/// [`ea_snapshot_pins`] makes such a snapshot pin like a flat frame, and a flat
/// frame's pin is lifted by a virtual-object recipe ("rescued"). A chain's is
/// not, unless `CRATONVM_JIT_SPLICE_CHAIN_VIRTUALS` lets the chain carry that
/// recipe (`deopt::inlined_chain_refusal`): with the switch off the rescued
/// allocation left a required chain naming a scalar-replaced object, and the
/// lowerer refused the whole compile (`a spliced guard's required caller chain
/// cannot be published`), or the prune dropped the stale chain and the
/// lowerer refused it for having none. Keeping the allocation keeps the
/// compile. `false` at once on a graph with no chain snapshot, and with the
/// switch on (the recipe rescues it exactly as for a flat frame).
fn ea_required_chain_names(ir_graph: &ir::Graph, id: ir::NodeId) -> bool {
    if !ir_graph.safepoints.iter().any(|sp| sp.is_splice_state()) {
        return false;
    }
    let claimed = ea_claimed_chain_snapshots(ir_graph);
    if claimed.is_empty() {
        return false;
    }
    let named: Vec<usize> = claimed
        .iter()
        .map(|&si| si as usize)
        .filter(|&si| {
            ir_graph.safepoints.get(si).is_some_and(|sp| {
                sp.locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .any(|&v| v == id)
            })
        })
        .collect();
    if named.is_empty() {
        return false;
    }
    // Only a chain some deopt consults: its own node's, or one at a pc a live
    // node can deopt at. The others are pruned after escape analysis
    // (`ir_prune_unconsumable_snapshots`) and pin nothing.
    let by_node = ir_claimed_snapshots(ir_graph, &std::collections::HashSet::new());
    let consulted = ea_chain_pcs_consulted(ir_graph);
    let pins = named.iter().any(|&si| {
        let consulted_here = by_node.contains(&(si as u32))
            || ir_graph
                .safepoints
                .get(si)
                .is_some_and(|sp| consulted.contains(&sp.bci));
        if !consulted_here {
            return false;
        }
        !crate::deopt::chain_virtuals_enabled()
            || ir_graph.safepoints.get(si).is_some_and(|sp| {
                !sp.monitors.is_empty()
                    || sp
                        .splice_scope
                        .as_deref()
                        .is_some_and(|c| c.scopes.len() > crate::deopt::MAX_SCOPE_CHAIN)
            })
    });
    pins
}

/// The raw (combined-buffer) pcs a chain snapshot can be consulted at: every
/// live node that can deopt, at its own pc, and every `Op::Guard` at its `bci`
/// -- the chain half of [`ir_consumable_snapshot_bcis`], which keeps a chain
/// snapshot exactly when its pc is one of these (or a node names it).
fn ea_chain_pcs_consulted(ir_graph: &ir::Graph) -> std::collections::HashSet<usize> {
    let mut out: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for n in &ir_graph.nodes {
        if n.op == ir::Op::Dead
            || matches!(n.op, ir::Op::Merge | ir::Op::Region)
            || ir_lower::op_cannot_deopt(&n.op)
        {
            continue;
        }
        if let Some(pc) = n.bytecode_pc {
            out.insert(pc);
        }
        if let ir::Op::Guard { bci } = n.op {
            out.insert(bci);
        }
    }
    out
}

/// Round 13 wave 6 (lane chain2): does ANY chain snapshot, claimed or not,
/// name `id`?
///
/// For a rewrite that leaves no recipe behind (the box fold): an unclaimed
/// chain does not pin an allocation because the prune drops it once the
/// object is dead (a guard there takes the flat frame), but a rewrite that
/// CLEARS the slot to `NO_NODE` leaves a live-looking chain that says
/// "undefined" for a reference the resumed callee frame reads -- a null (or an
/// int 0) where an object was.
fn ea_any_chain_snapshot_names(ir_graph: &ir::Graph, id: ir::NodeId) -> bool {
    ir_graph.safepoints.iter().any(|sp| {
        sp.is_splice_state()
            && sp
                .locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&v| v == id)
    })
}

/// The chain snapshots some live node names (`Node::frame_snapshot`). Empty,
/// without a scan, on every graph that has none.
///
/// EVERY chain snapshot when the graph relies on its chains
/// (`Graph::splice_chains_required`, W5-3 stage 3): the lowerer then has no
/// flat frame to fall back to, so an object a chain names must stay an object.
fn ea_claimed_chain_snapshots(ir_graph: &ir::Graph) -> std::collections::HashSet<u32> {
    if !ir_graph.safepoints.iter().any(|sp| sp.is_splice_state()) {
        return std::collections::HashSet::new();
    }
    if ir_graph.splice_chains_required {
        return ir_graph
            .safepoints
            .iter()
            .enumerate()
            .filter(|(_, sp)| sp.is_splice_state())
            .map(|(si, _)| si as u32)
            .collect();
    }
    ir_graph
        .nodes
        .iter()
        .filter(|n| n.op != ir::Op::Dead)
        .filter_map(|n| n.frame_snapshot)
        .filter(|&si| {
            ir_graph
                .safepoints
                .get(si as usize)
                .is_some_and(|sp| sp.is_splice_state())
        })
        .collect()
}

// ── Which snapshots a deopt can consult (#49) ────────────────────────
//
// `IrBuilder::build` records a snapshot at EVERY bytecode boundary, because the
// builder's own trap planting and the String/unbox intrinsics ask "is there a
// snapshot at this pc" mid-walk. Most of those snapshots describe program
// points nothing can resume at, and every one of them used to pin whatever it
// named: a fresh `new`'s reference sits on the stack or in a local at several of
// them, so escape analysis could forward its field loads but never remove the
// allocation itself (`allocation-elision-never-fires-by-default-FIXED-20260912.md`).
//
// Three narrowings, each sound on its own:
//
// 1. `ir_prune_dead_snapshot_locals_scoped` — a local the bytecode cannot read again
//    before writing it is not part of the frame an interpreter resumes into.
// 2. `ea_consumable_snapshot_names` — the allocation planner asks only about
//    snapshots at a program point a deopt can arrive at.
// 3. `ir_prune_unconsumable_snapshots` — after escape analysis, the rest are
//    dropped, so no deopt point is ever built from one.

/// The bytecode indices at which a deopt of `ir_graph` can consult a snapshot,
/// with the nodes in `ignore` treated as already gone.
///
/// A snapshot is consultable at:
///
/// * every bci a node that can transfer to the interpreter
///   (`!ir_lower::op_cannot_deopt`) resumes at — its `bytecode_pc` mapped
///   through `spliced_ranges` exactly as `ir_lower`'s `resume_bci` maps it, plus
///   an `Op::Guard`'s own `bci` field. Every deopt stub and every exceptional
///   exit the lowerer emits is emitted while lowering such a node, at its bci;
/// * every `Op::Merge` / `Op::Region` bci — a join is where an optimizing OSR
///   entry is planned and where `ir_lower` treats a loop header as trapping.
///
/// `None` means "cannot be attributed; treat EVERY snapshot as consultable":
/// some node that can deopt carries no `bytecode_pc`, or — when
/// `spliced_ranges` is not known (`None`) — resumes at a pc no snapshot
/// describes, which is what a relocated callee pc looks like before mapping.
fn ir_consumable_snapshot_bcis(
    ir_graph: &ir::Graph,
    spliced_ranges: Option<&[(usize, usize, usize)]>,
    ignore: &std::collections::HashSet<ir::NodeId>,
) -> Option<std::collections::HashSet<usize>> {
    // Frames of the compiling method only. A chain snapshot recorded inside a
    // spliced body (round 13 wave 3, lane framestate: `ir::SpliceScopeChain`)
    // is consulted by a guard at ITS OWN pc, in addition to the flat frame at
    // the outermost invoke that the guard falls back to -- so a spliced
    // trapping pc keeps both, and without `spliced_ranges` such a pc stays
    // unattributable exactly as it was before those snapshots existed.
    let snapshot_bcis: std::collections::HashSet<usize> = ir_graph
        .safepoints
        .iter()
        .filter(|sp| !sp.is_splice_state())
        .map(|sp| sp.bci)
        .collect();
    let chain_bcis: std::collections::HashSet<usize> = ir_graph
        .safepoints
        .iter()
        .filter(|sp| sp.is_guard_splice_state())
        .map(|sp| sp.bci)
        .collect();
    let resume = |pc: usize| -> usize {
        match spliced_ranges {
            Some(ranges) => ranges
                .iter()
                .find(|&&(start, end, _)| pc >= start && pc < end)
                .map_or(pc, |&(_, _, invoke)| invoke),
            None => pc,
        }
    };
    let mut out: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (idx, n) in ir_graph.nodes.iter().enumerate() {
        if n.op == ir::Op::Dead {
            continue;
        }
        if matches!(n.op, ir::Op::Merge | ir::Op::Region) {
            if let Some(pc) = n.bytecode_pc {
                out.insert(resume(pc));
            }
            continue;
        }
        if ir_lower::op_cannot_deopt(&n.op) {
            continue;
        }
        // Attribution is checked BEFORE `ignore`: an unattributable victim is
        // as good a sign as any that this graph was not built from bytecode.
        let pc = n.bytecode_pc?;
        let at = resume(pc);
        if spliced_ranges.is_none() && !snapshot_bcis.contains(&at) {
            return None;
        }
        if ignore.contains(&(idx as ir::NodeId)) {
            continue;
        }
        out.insert(at);
        if chain_bcis.contains(&pc) {
            out.insert(pc);
        }
        if let ir::Op::Guard { bci } = n.op {
            out.insert(resume(bci));
            if chain_bcis.contains(&bci) {
                out.insert(bci);
            }
        }
    }
    Some(out)
}

/// Snapshot indices a live node outside `ignore` names through
/// `Node::frame_snapshot` — consulted by that node's own deopt whatever its bci.
fn ir_claimed_snapshots(
    ir_graph: &ir::Graph,
    ignore: &std::collections::HashSet<ir::NodeId>,
) -> std::collections::HashSet<u32> {
    ir_graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(idx, n)| n.op != ir::Op::Dead && !ignore.contains(&(*idx as ir::NodeId)))
        .filter_map(|(_, n)| n.frame_snapshot)
        .collect()
}

/// [`ea_snapshot_names`], asked only of the snapshots a deopt can consult once
/// the nodes in `ignore` (the candidate's own allocation, stores and loads, all
/// of which the plan retires) are gone.
///
/// Falls back to [`ea_snapshot_names`] when the graph cannot be attributed. The
/// answer is never narrower than what [`ir_prune_unconsumable_snapshots`] keeps
/// after the plans are applied: that pass sees the same graph minus every
/// plan's victims, with the spliced ranges known.
fn ea_consumable_snapshot_names(
    ir_graph: &ir::Graph,
    id: ir::NodeId,
    ignore: &std::collections::HashSet<ir::NodeId>,
) -> bool {
    let Some(consumable) = ir_consumable_snapshot_bcis(ir_graph, None, ignore) else {
        return ea_snapshot_names(ir_graph, id);
    };
    let claimed = ir_claimed_snapshots(ir_graph, ignore);
    let claimed_chains = ea_claimed_chain_snapshots(ir_graph);
    ir_graph.safepoints.iter().enumerate().any(|(si, sp)| {
        (consumable.contains(&sp.bci) || claimed.contains(&(si as u32)))
            && ea_snapshot_pins(sp, si, &claimed_chains)
            && sp
                .locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&v| v == id)
    })
}

/// Drop every snapshot no deopt of the finished graph can consult. Returns how
/// many were dropped.
///
/// Runs after escape analysis, which is the last pass that mutates the graph
/// before scheduling. A dropped snapshot would otherwise still become a
/// `DeoptimizationPoint` (at whatever native offset its bci's nodes produced)
/// naming the allocations the planner just removed. A graph that cannot be
/// attributed keeps every snapshot.
#[cfg(test)]
pub(crate) fn ir_prune_unconsumable_snapshots(
    ir_graph: &mut ir::Graph,
    spliced_ranges: &[(usize, usize, usize)],
) -> usize {
    ir_prune_unconsumable_snapshots_described(ir_graph, spliced_ranges, None)
}

/// Drops unconsultable snapshots and, when any were dropped and no surviving
/// snapshot references a scalar-replaced object in `described`, runs dead-node
/// elimination and closed-form accumulator loop retirement so dead reads (such
/// as `EX` in `local_throw`) do not survive into lowering or block retirement.
pub(crate) fn ir_prune_unconsumable_snapshots_and_cleanup(
    ir_graph: &mut ir::Graph,
    spliced_ranges: &[(usize, usize, usize)],
    described: Option<&ir_lower::ScalarReplacementMap>,
) -> usize {
    let pruned = ir_prune_unconsumable_snapshots_described(ir_graph, spliced_ranges, described);
    let safe_for_cleanup = described.is_none_or(|m| {
        !ir_graph.safepoints.iter().any(|sp| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|id| m.objects.contains_key(id))
        })
    });
    if pruned > 0 && safe_for_cleanup {
        crate::ir_optimize::post_snapshot_prune_cleanup(ir_graph);
    }
    pruned
}

/// [`ir_prune_unconsumable_snapshots`] told which removed allocations the
/// lowerer will be able to describe: `described` is the scalar-replacement map
/// it will be handed (round 13 wave 6, lane chain2;
/// `r13w5-resume-ea-chain-virtuals-producer-patch` item 2).
///
/// With `CRATONVM_JIT_SPLICE_CHAIN_VIRTUALS` on, an unclaimed chain snapshot
/// whose every removed slot is an object of that map is KEPT: the lowerer
/// describes it as `VirtualObject` / `VirtualObjectRef` (chain-wide ids) and
/// the VM re-allocates it (`deopt_resume::materialise_chain_virtuals`), so the
/// guard publishes the callee's own frame instead of the flat one -- or, under
/// the chain fences, instead of refusing the compile for want of any. A chain
/// naming any other removed node is dropped exactly as before, and with the
/// switch off (or `None`) this is [`ir_prune_unconsumable_snapshots`].
pub(crate) fn ir_prune_unconsumable_snapshots_described(
    ir_graph: &mut ir::Graph,
    spliced_ranges: &[(usize, usize, usize)],
    described: Option<&ir_lower::ScalarReplacementMap>,
) -> usize {
    let nothing_ignored: std::collections::HashSet<ir::NodeId> = std::collections::HashSet::new();
    let claimed = ir_claimed_snapshots(ir_graph, &nothing_ignored);
    // Round 13 wave 3 (lane framestate): an unnamed chain snapshot that names
    // a node escape analysis removed is dropped whatever its bci -- it never
    // pinned the object ([`ea_snapshot_pins`]), the lowerer would refuse to
    // publish it anyway (`deopt::inlined_chain_refusal`), and kept it would
    // hand the install verifier a slot naming a dead node. A guard there takes
    // the flat frame at the outermost `invoke`, which cannot name an object
    // the spliced body allocated.
    let is_removed = |v: ir::NodeId| {
        v != ir::NO_NODE
            && ir_graph
                .nodes
                .get(v as usize)
                .is_none_or(|n| n.op == ir::Op::Dead)
    };
    let names_removed = |sp: &ir::SafepointSnapshot| {
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .any(|&v| is_removed(v))
    };
    // Round 13 wave 6 (lane chain2): ...unless every removed slot is an object
    // the lowerer will describe and chains may carry it (see the doc). The
    // switch is read once, and only when some chain would otherwise go.
    let mut virtuals_on: Option<bool> = None;
    let mut describes_every_removed = |sp: &ir::SafepointSnapshot| -> bool {
        let Some(map) = described else {
            return false;
        };
        if !*virtuals_on.get_or_insert_with(crate::deopt::chain_virtuals_enabled) {
            return false;
        }
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| !is_removed(v) || map.objects.contains_key(&v))
    };
    let stale_chain: Vec<bool> = ir_graph
        .safepoints
        .iter()
        .enumerate()
        .map(|(si, sp)| {
            sp.is_splice_state()
                && !claimed.contains(&(si as u32))
                && names_removed(sp)
                && !describes_every_removed(sp)
        })
        .collect();
    let mut consumable =
        ir_consumable_snapshot_bcis(ir_graph, Some(spliced_ranges), &nothing_ignored);
    // Interpreter round i2 wave 57 (lane L2): a join INSIDE a spliced body
    // keeps its chain snapshot while the spliced-header poll exits are on, so
    // a loop there can leave through a caller chain
    // (`ir_lower::Lowerer::spliced_back_edge_mode_exit_state`). Before, it was
    // kept only when a node that can deopt sat at the header's own pc, which
    // a javac loop header (`iload`) seldom is. Asked once per prune, only of
    // a graph that spliced something; the EA planner's view
    // (`ea_consumable_snapshot_names`) is unchanged, and a kept chain naming a
    // node it removed is dropped below as stale.
    if let Some(c) = consumable.as_mut() {
        if !spliced_ranges.is_empty()
            && (crate::ir::ir_spliced_header_poll_exits_enabled()
                || crate::ir::ir_entry_spliced_header_poll_exits_enabled())
        {
            for n in &ir_graph.nodes {
                if !matches!(n.op, ir::Op::Merge | ir::Op::Region) {
                    continue;
                }
                if let Some(pc) = n.bytecode_pc {
                    if spliced_ranges
                        .iter()
                        .any(|&(start, end, _)| pc >= start && pc < end)
                    {
                        c.insert(pc);
                    }
                }
            }
        }
    }
    if consumable.is_none() && !stale_chain.iter().any(|&s| s) {
        return 0;
    }
    let keep: Vec<bool> = ir_graph
        .safepoints
        .iter()
        .enumerate()
        .map(|(si, sp)| {
            let consulted = consumable
                .as_ref()
                .is_none_or(|c| c.contains(&sp.bci) || claimed.contains(&(si as u32)))
                // A post-call chain snapshot (interpreter round i1 wave 47,
                // lane L3): its call's exit consults it.
                || sp.post_call_of != ir::NO_NODE;
            consulted && !stale_chain[si]
        })
        .collect();
    // A pruned frame can be the last reader of a pure comparison. Remove it
    // before scheduling so its inputs need not stay live for a dead SETcc.
    fn frame_values(sp: &ir::SafepointSnapshot) -> impl Iterator<Item = &ir::NodeId> {
        sp.locals.iter().chain(sp.stack.iter()).chain(sp.monitors.iter())
    }
    let mut orphaned: rustc_hash::FxHashSet<_> = ir_graph
        .safepoints
        .iter()
        .zip(&keep)
        .filter(|&(_, keep)| !*keep)
        .flat_map(|(sp, _)| frame_values(sp).copied())
        .filter(|&id| ir_graph.node_opt(id).is_some_and(|n| matches!(n.op, ir::Op::Cmp(_))))
        .collect();
    let removed = ir_graph.retain_safepoints(&keep);
    if orphaned.is_empty() {
        return removed;
    }
    for sp in &ir_graph.safepoints {
        for v in frame_values(sp) {
            orphaned.remove(v);
        }
    }
    // Recipes and wide entry values can be read without a graph input edge.
    for v in described.into_iter().flat_map(ir_lower::scalar_replacement_field_values) {
        orphaned.remove(&v);
    }
    for v in ir_graph.wide_entry.values() {
        orphaned.remove(v);
    }
    if !orphaned.is_empty() {
        let uses = ir_graph.use_counts();
        for id in orphaned {
            if uses[id as usize] == 0 {
                ir_graph.kill(id);
            }
        }
    }
    removed
}

/// One instruction as local-variable liveness sees it.
struct IrLivenessInsn {
    pc: usize,
    succs: Vec<usize>,
    uses: Vec<usize>,
    defs: Vec<usize>,
}

/// Decode `code[..code_len]` for [`body_local_liveness`]. `None` for
/// anything liveness cannot model soundly: subroutines (`jsr`/`ret`), `wide
/// ret`, a malformed switch, or a branch that leaves the method.
fn decode_for_local_liveness(
    code: &[u8],
    code_len: usize,
    athrow_reads_locals: Option<usize>,
) -> Option<Vec<IrLivenessInsn>> {
    let byte = |p: usize| -> Option<u8> {
        if p < code_len {
            code.get(p).copied()
        } else {
            None
        }
    };
    let u16_at = |p: usize| -> Option<usize> {
        Some(usize::from(u16::from_be_bytes([byte(p)?, byte(p + 1)?])))
    };
    // The explicit target of an offset branch, inside the method.
    let branch_target = |pc: usize| -> Option<usize> {
        crate::bytecode_analysis::offset_branch_target(&code[..code_len.min(code.len())], pc)
            .filter(|&t| t < code_len)
    };
    let mut out: Vec<IrLivenessInsn> = Vec::new();
    let mut pc = 0usize;
    while pc < code_len {
        let op = byte(pc)?;
        let len = crate::bytecode_analysis::step(code, pc);
        if len == 0 || pc.checked_add(len)? > code_len {
            return None;
        }
        let next = pc + len;
        let mut uses: Vec<usize> = Vec::new();
        let mut defs: Vec<usize> = Vec::new();
        let mut succs: Vec<usize> = Vec::new();
        let mut falls_through = true;
        match op {
            // Loads. `lload`/`dload` read both halves of a category-2 value.
            0x15 | 0x17 | 0x19 => uses.push(usize::from(byte(pc + 1)?)),
            0x16 | 0x18 => {
                let i = usize::from(byte(pc + 1)?);
                uses.extend([i, i + 1]);
            }
            0x1a..=0x1d => uses.push(usize::from(op - 0x1a)),
            0x1e..=0x21 => {
                let i = usize::from(op - 0x1e);
                uses.extend([i, i + 1]);
            }
            0x22..=0x25 => uses.push(usize::from(op - 0x22)),
            0x26..=0x29 => {
                let i = usize::from(op - 0x26);
                uses.extend([i, i + 1]);
            }
            0x2a..=0x2d => uses.push(usize::from(op - 0x2a)),
            // Stores.
            0x36 | 0x38 | 0x3a => defs.push(usize::from(byte(pc + 1)?)),
            0x37 | 0x39 => {
                let i = usize::from(byte(pc + 1)?);
                defs.extend([i, i + 1]);
            }
            0x3b..=0x3e => defs.push(usize::from(op - 0x3b)),
            0x3f..=0x42 => {
                let i = usize::from(op - 0x3f);
                defs.extend([i, i + 1]);
            }
            0x43..=0x46 => defs.push(usize::from(op - 0x43)),
            0x47..=0x4a => {
                let i = usize::from(op - 0x47);
                defs.extend([i, i + 1]);
            }
            0x4b..=0x4e => defs.push(usize::from(op - 0x4b)),
            // `iinc` reads its slot. Its write is not modelled as a kill, which
            // can only keep the slot live longer.
            0x84 => uses.push(usize::from(byte(pc + 1)?)),
            0xc4 => {
                let widened = byte(pc + 1)?;
                let i = u16_at(pc + 2)?;
                match widened {
                    0x15 | 0x17 | 0x19 | 0x84 => uses.push(i),
                    0x16 | 0x18 => uses.extend([i, i + 1]),
                    0x36 | 0x38 | 0x3a => defs.push(i),
                    0x37 | 0x39 => defs.extend([i, i + 1]),
                    _ => return None,
                }
            }
            0x99..=0xa6 | 0xc6 | 0xc7 => succs.push(branch_target(pc)?),
            0xa7 | 0xc8 => {
                succs.push(branch_target(pc)?);
                falls_through = false;
            }
            // Subroutines make local liveness path-dependent.
            0xa8 | 0xa9 | 0xc9 => return None,
            0xaa | 0xab => {
                // Strict: a malformed table, or one with a target outside the
                // method, makes the whole method unmodelled.
                let table = crate::bytecode_analysis::switch_table(code, code_len, pc)?;
                succs.extend(table.targets());
                falls_through = false;
            }
            0xac..=0xb1 => falls_through = false,
            // An `athrow` in a RELOCATED (spliced) body ends a cold throw arm
            // whose construction the resolver masked out of this copy
            // (`ir::mask_cold_throw_arms`: `aconst_null; nop..; athrow`). The
            // interpreter a deopt resumes into runs the ORIGINAL arm
            // (`new X; dup; aload k; invokestatic ..`), which reads whatever
            // locals the masked bytes no longer show, so the arm -- and every
            // path into it -- must keep every local live. Reading none of
            // them here made a callee argument the throw arm uses look dead
            // at the branch, the prune cleared it from the chain snapshot,
            // and the resumed arm received `null`.
            0xbf => {
                falls_through = false;
                if let Some(n) = athrow_reads_locals {
                    uses.extend(0..n);
                }
            }
            _ => {}
        }
        if falls_through && next < code_len {
            succs.push(next);
        }
        out.push(IrLivenessInsn {
            pc,
            succs,
            uses,
            defs,
        });
        pc = next;
    }
    Some(out)
}

/// Local-variable liveness of ONE method body -- the compiling method's own
/// code, or one spliced callee's relocated body -- as the snapshot prune reads
/// it. Round 13 wave 12 (lane snapliv): factored out of the prune so that each
/// scope of a chain snapshot can ask its own body, and given exception edges.
struct BodyLocalLiveness {
    /// pc -> instruction index; `usize::MAX` for a pc that starts none.
    index_of: Vec<usize>,
    /// `words` bitsets per instruction: the locals live on entry to it.
    live_in: Vec<u64>,
    words: usize,
    num_locals: usize,
    /// Every target of a backward branch.
    loop_headers: std::collections::HashSet<usize>,
}

impl BodyLocalLiveness {
    /// Is local `k` provably dead on entry to `bci` -- no path from there, the
    /// exception edges included, reads it before writing it? `false` whenever
    /// there is no answer: a pc that starts no instruction, a slot past the
    /// analysed width.
    fn dead_at(&self, bci: usize, k: usize) -> bool {
        if k >= self.num_locals {
            return false;
        }
        let Some(&i) = self.index_of.get(bci) else {
            return false;
        };
        if i == usize::MAX {
            return false;
        }
        i.checked_mul(self.words)
            .and_then(|at| at.checked_add(k / 64))
            .and_then(|at| self.live_in.get(at))
            .is_some_and(|w| w & (1u64 << (k % 64)) == 0)
    }

    fn is_loop_header(&self, bci: usize) -> bool {
        self.loop_headers.contains(&bci)
    }
}

/// JVMS local-variable liveness over `code[..code_len]`, `num_locals` slots
/// wide.
///
/// `handlers` is the body's exception table as `(start_pc, end_pc,
/// handler_pc)`. Every instruction in `[start_pc, end_pc)` gains an EXCEPTION
/// edge to `handler_pc`, and the handler's live-in joins the instruction's own
/// live-in AFTER the instruction's stores are killed: the throw can happen
/// before the instruction takes effect, so a store never hides a local the
/// handler reads (the rule `regalloc::live_locals_per_pc_all` applies through
/// `handler_live_mask`). A deopt that rethrows at a bci inside the range, or
/// resumes a frame whose callee then throws into it, therefore finds every
/// local the handler reads.
///
/// `relocated`: the body was appended to the combined buffer at an offset
/// that need not be 4-aligned, so a `tableswitch` / `lookupswitch` (padding
/// measured from the method start) proves nothing. The inline resolver
/// refuses both in a spliced body anyway.
///
/// `None` -- prune nothing -- for anything it cannot model soundly: what
/// [`decode_for_local_liveness`] refuses, a branch into the middle of an
/// instruction, a local index at or past `num_locals`, a malformed handler row,
/// or a fixed point that does not converge in `MAX_ROUNDS`.
fn body_local_liveness(
    code: &[u8],
    code_len: usize,
    num_locals: usize,
    handlers: &[(usize, usize, usize)],
    relocated: bool,
) -> Option<BodyLocalLiveness> {
    const MAX_LOCALS: usize = 1024;
    const MAX_ROUNDS: usize = 64;
    if code_len == 0 || code_len > code.len() || num_locals == 0 || num_locals > MAX_LOCALS {
        return None;
    }
    let insns = decode_for_local_liveness(code, code_len, relocated.then_some(num_locals))?;
    let mut index_of: Vec<usize> = vec![usize::MAX; code_len];
    for (i, insn) in insns.iter().enumerate() {
        *index_of.get_mut(insn.pc)? = i;
    }
    let is_insn = |pc: usize| index_of.get(pc).is_some_and(|&i| i != usize::MAX);
    let mut loop_headers: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for insn in &insns {
        if relocated && matches!(code.get(insn.pc).copied(), Some(0xaa | 0xab)) {
            return None;
        }
        for &s in &insn.succs {
            // A branch into the middle of an instruction: the decode and the
            // method disagree, so prove nothing.
            if !is_insn(s) {
                return None;
            }
            if s <= insn.pc {
                loop_headers.insert(s);
            }
        }
        if insn
            .uses
            .iter()
            .chain(insn.defs.iter())
            .any(|&l| l >= num_locals)
        {
            return None;
        }
    }
    // Exception edges, as instruction indices. Empty (and never read) for a
    // body without handlers.
    let mut exc: Vec<Vec<usize>> = if handlers.is_empty() {
        Vec::new()
    } else {
        vec![Vec::new(); insns.len()]
    };
    for &(start, end, handler) in handlers {
        // JVMS 4.7.3: `start_pc` and `handler_pc` start instructions, `end_pc`
        // starts one or is the code length. Anything else proves nothing.
        if start >= end
            || end > code_len
            || !is_insn(start)
            || !is_insn(handler)
            || (end < code_len && !is_insn(end))
        {
            return None;
        }
        let h = *index_of.get(handler)?;
        for (i, insn) in insns.iter().enumerate() {
            if insn.pc >= start && insn.pc < end {
                let row = exc.get_mut(i)?;
                if !row.contains(&h) {
                    row.push(h);
                }
            }
        }
    }
    let words = num_locals.div_ceil(64);
    let n = insns.len();
    let mut live_in: Vec<u64> = vec![0; n.checked_mul(words)?];
    let mut scratch: Vec<u64> = vec![0; words];
    let mut converged = false;
    for _ in 0..MAX_ROUNDS {
        let mut changed = false;
        for i in (0..n).rev() {
            scratch.iter_mut().for_each(|w| *w = 0);
            for &s in &insns[i].succs {
                let si = index_of[s];
                for w in 0..words {
                    scratch[w] |= live_in[si * words + w];
                }
            }
            for &d in &insns[i].defs {
                scratch[d / 64] &= !(1u64 << (d % 64));
            }
            for &u in &insns[i].uses {
                scratch[u / 64] |= 1u64 << (u % 64);
            }
            // After the kill: see the doc.
            if let Some(targets) = exc.get(i) {
                for &h in targets {
                    for w in 0..words {
                        scratch[w] |= live_in[h * words + w];
                    }
                }
            }
            let row = &mut live_in[i * words..(i + 1) * words];
            if row[..] != scratch[..] {
                row.copy_from_slice(&scratch);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    converged.then_some(BodyLocalLiveness {
        index_of,
        live_in,
        words,
        num_locals,
        loop_headers,
    })
}







/// Where one scope of a chain snapshot keeps its locals, and which body and
/// bci its liveness is asked at.
#[derive(Clone, Copy, Debug)]
struct ChainScopeSpan {
    /// `(base, code_len, max_locals)` of the spliced body this scope runs;
    /// `None` for the compiling method (the last scope).
    body: Option<(usize, usize, usize)>,
    /// The scope's own bci. Scope 0: the instruction the snapshot was taken
    /// at, which a deopt re-executes. Every other scope: its `invoke`, which
    /// the frame resumes AFTER -- the invoke reads and writes no local, so its
    /// live-in is the successor's plus whatever a handler covering it reads
    /// (a throw out of the callee lands there).
    bci: usize,
    /// `None`: the snapshot's `locals`. `Some((start, len))`:
    /// `stack[start .. start + len]` (see `ir::SpliceScopeChain`'s layout).
    in_stack: Option<(usize, usize)>,
}

/// The scopes of chain snapshot `sp`, checked against the spliced-body table
/// `bodies` scope by scope (method key, body length, the bci each scope is
/// parked at, the layout of `stack`), or `None` -- prune nothing in it -- for
/// any disagreement: a chain that could be read against the wrong body is
/// worse than a chain pruned by nothing.
///
/// `self_key`: the compiling method's key when it has an exception table. A
/// spliced copy of itself would then carry handlers its relocated body's
/// liveness does not model (the inline resolver refuses a callee with an
/// exception table, so no such chain exists; this is the belt).
fn chain_scope_spans(
    sp: &ir::SafepointSnapshot,
    bodies: &ir::IrInlineFrameSites,
    code_len: usize,
    self_key: Option<&str>,
) -> Option<Vec<ChainScopeSpan>> {
    let chain = sp.splice_scope.as_deref()?;
    let n = chain.scopes.len();
    let enclosing = bodies.bodies_enclosing(sp.bci);
    if n < 2 || enclosing.len() + 1 != n {
        return None;
    }
    // The layout check the lowerer makes before it publishes the chain.
    chain.split(&sp.locals, &sp.stack)?;
    let mut out: Vec<ChainScopeSpan> = Vec::with_capacity(n);
    let mut at = sp.bci;
    let mut stack_at = 0usize;
    for (i, scope) in chain.scopes.iter().enumerate() {
        let bci = usize::try_from(scope.bci).ok()?;
        let locals_len = usize::try_from(scope.locals_len).ok()?;
        let stack_len = usize::try_from(scope.stack_len).ok()?;
        let in_stack = if i == 0 {
            None
        } else {
            let start = stack_at;
            stack_at = stack_at.checked_add(locals_len)?;
            Some((start, locals_len))
        };
        stack_at = stack_at.checked_add(stack_len)?;
        let body = match enclosing.get(i) {
            Some(&(base, len, caller_pc, key)) => {
                if scope.method_key != key
                    || self_key == Some(key)
                    || usize::try_from(scope.code_len).ok()? != len
                    || at.checked_sub(base)? != bci
                    || bci >= len
                {
                    return None;
                }
                at = caller_pc;
                Some((base, len, usize::try_from(scope.max_locals).ok()?))
            }
            None => {
                if i + 1 != n || at != bci || bci >= code_len {
                    return None;
                }
                None
            }
        };
        out.push(ChainScopeSpan {
            body,
            bci,
            in_stack,
        });
    }
    (stack_at == sp.stack.len()).then_some(out)
}

/// What the prune may cut in one snapshot.
enum SnapshotCut {
    /// A frame of the compiling method: its locals, by the method's liveness.
    Flat,
    /// A chain snapshot: exactly the slots marked, `(locals, stack)`.
    Chain(Vec<bool>, Vec<bool>),
    /// Nothing.
    Keep,
}

/// Clear every safepoint-snapshot LOCAL the bytecode can no longer read, and
/// return how many were cleared.
///
/// A local that is not live-in at a bci (JVMS local-variable liveness: no path
/// from here reads it before writing it) is not part of the frame an
/// interpreter resumes into there. Resuming with `Undefined` in its place — the
/// value every resume sink turns into `Int(0)` — is exactly as correct as
/// resuming with the old value, because nothing reads it. HotSpot's
/// `MethodLiveness` makes the same cut for its debug info.
///
/// The cut is what lets an allocation stored in a local stop being named by
/// every later snapshot: `Foo o = new Foo(); int v = o.x; ... guard` no longer
/// holds `o` in the guard's frame once `o` is never read again.
///
/// `code` is the buffer the build walked (the method's own code, then every
/// spliced body), `code_len` the method's own length, `handlers` its exception
/// table as `(start_pc, end_pc, handler_pc)`, and `bodies` the spliced-body
/// table the build used. `chains_allowed == false` (`lib.rs`: a debugger may
/// read locals) leaves every chain snapshot whole: the discard check for such
/// compiles (`ir_lower::ir_artifact_hides_an_assigned_local`) asks only a
/// chain's OUTERMOST scope, so a callee local cut here would reach JDWP as 0.
/// Round 13 wave 13 (lane jitfix): `ir_lower::ir_artifact_hides_an_assigned_local_scoped`
/// asks every scope; once `lib.rs` calls it (patch page
/// `r13w13-jitfix-lib-debugger-discard-asks-chain-scopes-patch-FIXED-20260929.md`)
/// the caller passes `true` here under a debugger too.
///
/// * **Frames of the compiling method** are cut by its liveness, handler edges
///   included (round 13 wave 12, lane snapliv, W2-1; before, a method with an
///   exception table was not pruned at all). Kill switch
///   `CRATONVM_JIT_IR_PRUNE_HANDLER_METHOD_LOCALS=0`.
/// * **Chain snapshots** (a frame taken inside a spliced body, round 13 wave
///   3) are cut per scope (CH5-1): the innermost scope's locals by its own
///   body's liveness at its own bci, every caller scope's -- which ride in
///   `stack` -- by its body's liveness at its `invoke`. Before, their bci (a
///   combined-buffer pc) kept every local of every scope alive for the length
///   of the body. Kill switch `CRATONVM_JIT_IR_PRUNE_CHAIN_SNAPSHOT_LOCALS=0`.
/// * **Loop headers** of the compiling method are left untouched unless
///   `CRATONVM_JIT_IR_PRUNE_LOOP_HEADER_LOCALS=1` (see its reader for why).
///   Under it, a header slot naming a value that some snapshot this prune
///   could NOT analyse still names is kept, so the header never stops naming
///   a value a later frame in the loop reads through such a snapshot.
///
/// Conservative in every other direction: any construct liveness cannot model
/// ([`body_local_liveness`]) prunes nothing in that body, a chain that
/// disagrees with `bodies` ([`chain_scope_spans`]) prunes nothing in that
/// snapshot, and the operand stack and the monitors are never cut (a caller
/// scope's operand stack included).
pub(crate) fn ir_prune_dead_snapshot_locals_scoped(
    ir_graph: &mut ir::Graph,
    code: &[u8],
    code_len: usize,
    handlers: &[(usize, usize, usize)],
    bodies: &ir::IrInlineFrameSites,
    chains_allowed: bool,
) -> usize {
    use std::collections::HashSet;
    if ir_graph.safepoints.is_empty() || code_len == 0 || code_len > code.len() {
        return 0;
    }
    let headers_on = true;
    let chains_on = chains_allowed
        && !bodies.is_empty()
        && ir_graph.safepoints.iter().any(|sp| sp.is_splice_state());
    let self_key: Option<&str> = (!handlers.is_empty() && !ir_graph.scope_method_key.is_empty())
        .then_some(ir_graph.scope_method_key.as_str());
    let spans: Vec<Option<Vec<ChainScopeSpan>>> = ir_graph
        .safepoints
        .iter()
        .map(|sp| {
            if chains_on && sp.is_splice_state() {
                chain_scope_spans(sp, bodies, code_len, self_key)
            } else {
                None
            }
        })
        .collect();
    // The compiling method's width: its own frames', and the outermost scope
    // of every chain.
    let num_locals = ir_graph
        .safepoints
        .iter()
        .filter(|sp| !sp.is_splice_state())
        .map(|sp| sp.locals.len())
        .chain(
            spans
                .iter()
                .flatten()
                .filter_map(|scopes| scopes.last())
                .filter_map(|s| s.in_stack.map(|(_, len)| len)),
        )
        .max()
        .unwrap_or(0);
    let method = if handlers.is_empty() || true {
        code.get(..code_len)
            .and_then(|body| body_local_liveness(body, code_len, num_locals, handlers, false))
    } else {
        None
    };
    // One analysis per spliced body. A spliced body has no exception table:
    // the inline resolver refuses such a callee (`callee-exception-table`),
    // except a fence `finally` (round nio20 wave 1, lane L1), which it admits
    // only when every local that handler reads is already live at every pc it
    // covers (`ir::strip_fence_finally_handler`), so modelling no handler
    // here cuts nothing the interpreter's real handler would read.
    //
    // JIT round 21 wave 3 (lane keepset): ...and a callee admitted with real
    // handlers (`CRATONVM_JIT_IR_SPLICE_CALLEE_HANDLERS`, rows in
    // `IrInlineFrameSites::handler_rows`). Its handlers are masked in the
    // spliced copy but run in the interpreter after any deopt inside a covered
    // range (a guard re-executes there, then throws into the callee's own
    // table), so the handler edges are modelled on the ORIGINAL body: a local
    // a handler reads stays in every covered pc's frame. A body with rows and
    // no original copy, or rows that did not rebase (`Some(&[])`), prunes
    // nothing.
    let mut callees: HashMap<(usize, usize), Option<BodyLocalLiveness>> = HashMap::new();
    for s in spans.iter().flatten().flatten() {
        if let Some((base, len, max_locals)) = s.body {
            callees.entry((base, max_locals)).or_insert_with(|| {
                if let Some(rows) = bodies.handler_rows(base) {
                    if rows.is_empty() {
                        return None;
                    }
                    let original = bodies.original_body(base)?;
                    return body_local_liveness(original, len, max_locals, rows, false);
                }
                if let Some(original) = bodies.original_body(base) {
                    return body_local_liveness(original, len, max_locals, &[], false);
                }
                base.checked_add(len)
                    .and_then(|end| code.get(base..end))
                    .and_then(|body| body_local_liveness(body, len, max_locals, &[], true))
            });
        }
    }
    // What each snapshot may lose, and (only when headers are pruned) every
    // value a snapshot this prune cannot analyse keeps naming.
    let mut protected: HashSet<ir::NodeId> = HashSet::new();
    let mut cuts: Vec<SnapshotCut> = Vec::with_capacity(spans.len());
    for (sp, scopes) in ir_graph.safepoints.iter().zip(spans.iter()) {
        if !sp.is_splice_state() {
            if sp.bci < code_len && method.is_some() {
                cuts.push(SnapshotCut::Flat);
            } else {
                if headers_on {
                    protected.extend(sp.locals.iter().copied());
                }
                cuts.push(SnapshotCut::Keep);
            }
            continue;
        }
        let Some(scopes) = scopes else {
            if headers_on {
                protected.extend(sp.locals.iter().chain(sp.stack.iter()).copied());
            }
            cuts.push(SnapshotCut::Keep);
            continue;
        };
        let mut dead_locals = vec![false; sp.locals.len()];
        let mut dead_stack = vec![false; sp.stack.len()];
        for s in scopes {
            let liveness: Option<&BodyLocalLiveness> = match s.body {
                None => method.as_ref(),
                Some((base, _, max_locals)) => {
                    callees.get(&(base, max_locals)).and_then(|l| l.as_ref())
                }
            };
            let (values, dead): (&[ir::NodeId], &mut [bool]) = match s.in_stack {
                None => (&sp.locals[..], &mut dead_locals[..]),
                Some((start, len)) => {
                    let Some(end) = start.checked_add(len) else {
                        continue;
                    };
                    match (sp.stack.get(start..end), dead_stack.get_mut(start..end)) {
                        (Some(values), Some(dead)) => (values, dead),
                        _ => continue,
                    }
                }
            };
            match liveness {
                Some(liveness) => {
                    for (k, d) in dead.iter_mut().enumerate() {
                        *d = liveness.dead_at(s.bci, k);
                    }
                }
                None => {
                    if headers_on {
                        protected.extend(values.iter().copied());
                    }
                }
            }
        }
        cuts.push(SnapshotCut::Chain(dead_locals, dead_stack));
    }
    let (mut flat_cleared, mut header_cleared, mut chain_cleared) = (0usize, 0usize, 0usize);
    // Through the tracked clearer: it REMOVES references only, which the
    // def-use lists tolerate as a stale superset (see `ir::UseLists`), and a
    // write through `ir_graph.safepoints` would bump the edge epoch (round 11
    // wave 18) and cost the next pass a rebuild.
    // Round 15 wave 1 (lane sync, SS8-2): a self-locking body's frames hand
    // the method monitor over only when local 0 names the receiver it locks
    // (`deopt::handed_method_monitor_index` compares the two), so local 0 is
    // never cut from its compiling method's frames, dead or not.
    // Round 15 wave 3 (lane sync2, S15-3): an instance body's only; a static
    // self-locking body's monitor is its class mirror, and its local 0 an
    // ordinary argument the prune may cut like any other.
    let keeps_receiver = ir_graph.method_self_lock.is_some() && ir_graph.receiver_param == Some(0);
    let cleared = ir_graph.clear_safepoint_slots_where(|slot, bci, v| {
        let k = slot.slot as usize;
        if keeps_receiver && k == 0 && slot.kind == ir::SafepointSlotKind::Local {
            return false;
        }
        match cuts.get(slot.snapshot as usize) {
            Some(SnapshotCut::Flat) => {
                if slot.kind != ir::SafepointSlotKind::Local {
                    return false;
                }
                let Some(liveness) = method.as_ref() else {
                    return false;
                };
                let header = liveness.is_loop_header(bci);
                if header && (!headers_on || protected.contains(&v)) {
                    return false;
                }
                let dead = liveness.dead_at(bci, k);
                if dead {
                    flat_cleared += 1;
                    header_cleared += usize::from(header);
                }
                dead
            }
            Some(SnapshotCut::Chain(dead_locals, dead_stack)) => {
                let dead = match slot.kind {
                    ir::SafepointSlotKind::Local => dead_locals.get(k).copied().unwrap_or(false),
                    ir::SafepointSlotKind::Stack => dead_stack.get(k).copied().unwrap_or(false),
                    ir::SafepointSlotKind::Monitor | ir::SafepointSlotKind::SbVirtual => false,
                };
                chain_cleared += usize::from(dead);
                dead
            }
            Some(SnapshotCut::Keep) | None => false,
        }
    });
    if cleared > 0 && ir_stage_reporting() {
        eprintln!(
            "[ir] snapshot liveness: {cleared} slot(s) cleared -- {flat_cleared} in the \
             method's own frames ({header_cleared} at loop headers), {chain_cleared} in \
             chain snapshots"
        );
    }
    cleared
}

/// [`ir_prune_dead_snapshot_locals_scoped`] for a method with no exception
/// table and nothing spliced: the unit tests' entry point.
#[cfg(test)]
pub(crate) fn ir_prune_dead_snapshot_locals(
    ir_graph: &mut ir::Graph,
    code: &[u8],
    code_len: usize,
) -> usize {
    ir_prune_dead_snapshot_locals_scoped(
        ir_graph,
        code,
        code_len,
        &[],
        &ir::IrInlineFrameSites::default(),
        true,
    )
}

#[cfg(test)]
mod r15w1_sync_self_lock_prune_tests;

/// Fold `o == null` / `o != null` where `o` is a fresh `Op::New` or
/// `Op::NewArray` to the constant it must be. Returns how many compares folded.
///
/// Sound because an allocation never yields null: it either produces an object
/// or throws before producing anything (OOM, or a negative array length). Run
/// before escape analysis for two reasons. The live `Op::Cmp` is a VALUE use of
/// the allocation, which `plan_scalar_replacement` refuses to strand; and the
/// null literal makes the bridge classify the compare `EaOp::Other`, which the
/// analysis treats as a global escape. Either alone pinned the allocation.
///
/// Also runs [`ir_fold_unbox_of_fresh_box`] first (round 9 wave 10,
/// collect10): this is the one pre-optimize hook `lib.rs` calls on every IR
/// compile, and the box fold wants the same window -- after the dead-local
/// snapshot pruning, before the optimizer. Its count is not part of this
/// function's return value, which still counts compares only.
///
/// Test-only since round 14 wave 3: the compile calls
/// [`ir_fold_null_checks_on_fresh_allocations_with`] with its literal hashes.
#[cfg(test)]
pub(crate) fn ir_fold_null_checks_on_fresh_allocations(ir_graph: &mut ir::Graph) -> usize {
    ir_fold_null_checks_on_fresh_allocations_with(ir_graph, &HashMap::new())
}

/// [`ir_fold_null_checks_on_fresh_allocations`], also folding
/// `"literal".hashCode()` for every `ldc` site `literal_hashes` names
/// (`(holder_class_id, cp_idx)` -> the literal's `String.hashCode()`; see
/// [`ir_fold_hash_code_of_string_literal`]). An empty map folds no string hash.
pub(crate) fn ir_fold_null_checks_on_fresh_allocations_with(
    ir_graph: &mut ir::Graph,
    literal_hashes: &HashMap<(u32, u16), i32>,
) -> usize {
    // Round 13 wave 8 (lane iropt7): first, so that a box whose hashCode was
    // its only non-unbox reader can then fold away whole.
    let hash_folds = ir_fold_hash_code_of_integer_box(ir_graph)
        + box_diamond_fold::fold_spliced_box_field_loads_and_unboxes(ir_graph);
    if hash_folds > 0 && ir_stage_reporting() {
        eprintln!("[ir] box-hash fold: {hash_folds} valueOf(v).hashCode() call(s) folded to v");
    }
    // Round 14 wave 3 (lane calls, I7-4).
    let literal_hash_folds = ir_fold_hash_code_of_string_literal(ir_graph, literal_hashes);
    if literal_hash_folds > 0 && ir_stage_reporting() {
        eprintln!(
            "[ir] string-literal hash fold: {literal_hash_folds} \"literal\".hashCode() call(s) folded"
        );
    }
    // Round 14 wave 3 (lane calls, I7-4): an `ldc <String>` result is never
    // null either -- its lowering sends a failed resolution to the exception
    // exit before any reader sees the value -- so a spliced `HashMap.hash`'s
    // `key == null` on a literal key folds too. Same switch as the hash fold.
    let literal_non_null = true;
    // Round 13 wave 8 (lane iropt7): a `valueOf` result is never null either
    // (`HashMap.hash`'s `key == null` on a boxed key). Same switch as the
    // hash fold.
    let box_non_null = true;
    let mut folds: Vec<(ir::NodeId, i64)> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        let is_fresh = |id: ir::NodeId| {
            g.node_opt(id).is_some_and(|n| match n.op {
                ir::Op::New { .. } | ir::Op::NewArray { .. } => true,
                ir::Op::ConstString { .. } => literal_non_null && n.ty == ir::IrType::Ref,
                ir::Op::Call { info_ptr } => {
                    box_non_null
                        && n.ty == ir::IrType::Ref
                        && ir_call_box_value_of(n, info_ptr).is_some()
                }
                ir::Op::Phi if box_non_null && n.ty == ir::IrType::Ref => {
                    box_diamond_fold::detect_spliced_box_diamond(g, id).is_some()
                }
                _ => false,
            })
        };
        let is_null = |id: ir::NodeId| {
            g.node_opt(id)
                .is_some_and(|n| n.op == ir::Op::Const(0) && n.ty == ir::IrType::Ref)
        };
        for (idx, n) in g.nodes.iter().enumerate() {
            let ir::Op::Cmp(cc) = &n.op else {
                continue;
            };
            if n.inputs.len() < 2 {
                continue;
            }
            let (a, b) = (n.inputs[0], n.inputs[1]);
            let fresh_vs_null = (is_fresh(a) && is_null(b)) || (is_fresh(b) && is_null(a));
            if !fresh_vs_null {
                continue;
            }
            let value = match cc {
                ir::CmpOp::Eq => 0,
                ir::CmpOp::Ne => 1,
                _ => continue,
            };
            folds.push((idx as ir::NodeId, value));
        }
    }
    for &(cmp, value) in &folds {
        let c = ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None);
        ir_graph.replace_all_uses(cmp, c);
        ir_graph.kill(cmp);
    }
    // After the null compares: a box whose last non-unbox reader was its own
    // `!= null` test (a spliced `Objects.requireNonNull`) folds whole.
    let box_folds = ir_fold_unbox_of_fresh_box(ir_graph);
    if box_folds > 0 && ir_stage_reporting() {
        eprintln!("[ir] box-unbox fold: {box_folds} valueOf site(s) folded into their unbox");
    }
    folds.len()
}

/// JIT round 21 wave 2 (lane ea, EA21-1; `CRATONVM_JIT_EA_REF_COMPARE_FOLD`,
/// default ON since 2026-10-25): fold every reference compare escape analysis proved compares a
/// confined allocation with a reference that can never be it
/// (`escape_analysis::find_confined_ref_compare_folds`, the soundness argument)
/// to the constant it must be: `==` is `0`, `!=` is `1`. Returns how many
/// compares folded.
///
/// `folds` is `EscapeAnalysisResult::ref_compare_folds` of the EA graph built
/// from THIS `ir_graph` by `escape_analysis_from_ir`, whose `id_map` is passed
/// alongside. Each compare is re-checked here as a live `Op::Cmp(Eq | Ne)` the
/// bridge classifies as a reference compare (`ir_cmp_is_ref_compare`), so a
/// stale or mismatched entry folds nothing.
///
/// Why it pays: a live `acmp` on an allocation is an identity observation, and
/// `escape_analysis::find_scalar_replacements` refuses the object for it
/// (`ScalarRefusal::IdentityObserved`). `this == o` at the top of a spliced
/// `equals`, `k == key` in a spliced `HashMap.getNode` with a fresh key, or
/// `a == b` of two locals each kept an otherwise replaceable object on the
/// heap; HotSpot folds all three. The compile loop counts the folds as applied
/// work, so the next escape-analysis round sees the object without the compare.
pub(crate) fn ir_fold_confined_ref_compares(
    ir_graph: &mut ir::Graph,
    id_map: &[escape_analysis::NodeId],
    folds: &[(escape_analysis::NodeId, escape_analysis::NodeId)],
) -> usize {
    if folds.is_empty() {
        return 0;
    }
    let wanted: std::collections::HashSet<escape_analysis::NodeId> =
        folds.iter().map(|&(cmp, _)| cmp).collect();
    let mut rewrites: Vec<(ir::NodeId, i64)> = Vec::new();
    for (ir_idx, &ea_id) in id_map.iter().enumerate() {
        if ea_id == usize::MAX || !wanted.contains(&ea_id) {
            continue;
        }
        let Some(n) = ir_graph.nodes.get(ir_idx) else {
            continue;
        };
        let ir::Op::Cmp(cc) = &n.op else {
            continue;
        };
        if !ir_cmp_is_ref_compare(ir_graph, n) {
            continue;
        }
        let value = match cc {
            ir::CmpOp::Eq => 0,
            ir::CmpOp::Ne => 1,
            _ => continue,
        };
        rewrites.push((ir_idx as ir::NodeId, value));    }
    for &(cmp, value) in &rewrites {
        let c = ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None);
        ir_graph.replace_all_uses(cmp, c);
        ir_graph.kill(cmp);
    }
    if !rewrites.is_empty() && ir_stage_reporting() {
        eprintln!(
            "[ir] ea ref-compare fold: {} compare(s) of a confined allocation folded",
            rewrites.len()
        );
    }
    rewrites.len()
}

// ── Fresh-allocation type checks (JIT round 21 wave 3, lane ea, EA21-4) ──
//
// `ir::Op::CheckCast` / `Op::InstanceOf` map to `EaOp::Other`, whose rule makes
// every reference operand GlobalEscape: `(Foo) holder.value` read back from a
// confined holder kept the fresh `Foo` on the heap, where C2 folds the test of
// an exact allocation type and replaces both. When every definition of the
// tested reference is an `Op::New` of ONE class (its exact class: an allocation
// is never null and never a subclass instance), the answer is fixed at compile
// time when it PASSES: the target IS that class (same resolved id), or the VM's
// subclass predicate (`CompileRequest::class_is_subclass_resolver`:
// `is_subclass_of` by id, interfaces included, both classes loaded) says it is a
// supertype. Then
//   * `instanceof` folds to `1`;
//   * a passing `checkcast` folds to its operand (it can neither throw nor
//     change the reference).
// A MISS is never folded: the VM admits `cratonvm/internal/Unmodifiable*` stamp
// receivers as instances of their (possibly final) display class, which no
// compile-time hierarchy answer sees (review rev-ir item 1; the run-time screen
// the final-miss arm uses is `CRATONVM_JIT_INSTANCEOF_FINAL_MISS_VERDICT`).
// The folded node is spliced out of the memory chain. Run at the top of every
// escape-analysis round, so a reference a round forwards to an allocation (the
// read-back above) folds in the next one.

/// `CRATONVM_JIT_EA_FRESH_TYPECHECK_FOLD` (EA21-4; perf, default OFF). Read
/// once per call.
pub(crate) fn ea_fresh_typecheck_fold_enabled() -> bool {
    false
}

/// The one class every definition of `id` allocates: `id` is an `Op::New`, or
/// a reference φ whose every value input is (transitively) an `Op::New` of that
/// class. `None` for anything else -- a null, a parameter, a load, a call
/// result, a deferred `new`, two classes.
fn ir_exact_new_class(g: &ir::Graph, id: ir::NodeId) -> Option<u32> {
    let mut work = vec![id];
    let mut seen: std::collections::HashSet<ir::NodeId> = std::collections::HashSet::new();
    let mut class: Option<u32> = None;
    while let Some(n) = work.pop() {
        if !seen.insert(n) {
            continue;
        }
        if seen.len() > 64 {
            return None;
        }
        let node = g.node_opt(n)?;
        match &node.op {
            ir::Op::New { class_id, .. } if *class_id != 0 => match class {
                None => class = Some(*class_id),
                Some(c) if c != *class_id => return None,
                Some(_) => {}
            },
            ir::Op::Phi if node.ty == ir::IrType::Ref && node.inputs.len() >= 2 => {
                for &inp in node.inputs.iter().skip(1) {
                    work.push(inp);
                }
            }
            _ => return None,
        }
    }
    class
}

/// Fold every `instanceof` / passing `checkcast` of a reference whose exact
/// class is one allocation's (see the section comment). `is_subclass` is the
/// compile's `class_is_subclass_resolver`; `None` decides only the exact-class
/// case. Only passes fold. Returns how many nodes folded.
fn fold_exact_class_is_of_fresh_allocations(ir_graph: &mut ir::Graph) -> usize {
    fn is_null_or_fresh(
        g: &ir::Graph,
        id: ir::NodeId,
        target_class: u32,
        seen: &mut std::collections::HashSet<ir::NodeId>,
    ) -> bool {
        if seen.len() > 64 {
            return false;
        }
        let Some(node) = g.node_opt(id) else { return false };
        match &node.op {
            ir::Op::Const(0) => true,
            ir::Op::New { class_id, .. } if *class_id != 0 => true,
            ir::Op::Phi if node.ty == ir::IrType::Ref && node.inputs.len() >= 2 => {
                if !seen.insert(id) {
                    return true; // back-edge to self-phi
                }
                node.inputs[1..].iter().all(|&inp| is_null_or_fresh(g, inp, target_class, seen))
            }
            _ => false,
        }
    }
    fn rewrite_phi(
        g: &mut ir::Graph,
        id: ir::NodeId,
        target_class: u32,
        c0: ir::NodeId,
        c1: ir::NodeId,
        memo: &mut std::collections::HashMap<ir::NodeId, ir::NodeId>,
    ) -> ir::NodeId {
        if let Some(&mapped) = memo.get(&id) {
            return mapped;
        }
        let op = g.nodes[id as usize].op.clone();
        match op {
            ir::Op::Const(0) => c0,
            ir::Op::New { class_id, .. } => if class_id == target_class { c1 } else { c0 },
            ir::Op::Phi => {
                let merge = g.nodes[id as usize].inputs[0];
                let val_inps: Vec<ir::NodeId> = g.nodes[id as usize].inputs[1..].to_vec();
                let pc = g.nodes[id as usize].bytecode_pc;
                // Pre-allocate placeholder phi to break cycles
                let phi_id = g.add(ir::Op::Phi, ir::IrType::Int, vec![merge], pc);
                memo.insert(id, phi_id);
                for inp in val_inps {
                    let mapped = rewrite_phi(g, inp, target_class, c0, c1, memo);
                    g.nodes[phi_id as usize].inputs.push(mapped);
                }
                phi_id
            }
            _ => unreachable!(),
        }
    }
    let mut targets: Vec<(ir::NodeId, ir::NodeId, u32)> = Vec::new();
    for (idx, n) in ir_graph.nodes.iter().enumerate() {
        let ir::Op::ExactClassIs { class_id } = n.op else { continue };
        let Some(obj) = n.input_opt(0) else { continue };
        let mut seen = std::collections::HashSet::new();
        if is_null_or_fresh(ir_graph, obj, class_id, &mut seen) {
            targets.push((idx as ir::NodeId, obj, class_id));
        }
    }
    let count = targets.len();
    if count == 0 {
        return 0;
    }
    let c0 = ir_graph.add(ir::Op::Const(0), ir::IrType::Int, vec![], None);
    let c1 = ir_graph.add(ir::Op::Const(1), ir::IrType::Int, vec![], None);
    for (eid, obj, class_id) in targets {
        let mut memo = std::collections::HashMap::new();
        let new_id = rewrite_phi(ir_graph, obj, class_id, c0, c1, &mut memo);
        for node in &mut ir_graph.nodes {
            for inp in &mut node.inputs {
                if *inp == eid {
                    *inp = new_id;
                }
            }
        }
        ir_graph.nodes[eid as usize].op = ir::Op::Dead;
        ir_graph.nodes[eid as usize].inputs.clear();
    }
    count
}

pub(crate) fn ir_fold_typechecks_of_fresh_allocations(
    ir_graph: &mut ir::Graph,
    is_subclass: Option<&dyn Fn(u32, u32) -> Option<bool>>,
) -> usize {
    let exact_folded = fold_exact_class_is_of_fresh_allocations(ir_graph);
    if !ea_fresh_typecheck_fold_enabled() {
        return exact_folded;
    }
    // A type check an implicit throw edge is anchored on (`Op::CallThrew`'s
    // input 1) keeps its node: the edge asks whether THAT node threw.
    let anchored: std::collections::HashSet<ir::NodeId> = ir_graph
        .nodes
        .iter()
        .filter(|n| matches!(n.op, ir::Op::CallThrew { .. }))
        .filter_map(|n| n.input_opt(1))
        .collect();
    // `(node, Some(operand))` for a passing checkcast; `(node, None, answer)`
    // for an instanceof.
    let mut plans: Vec<(ir::NodeId, Option<ir::NodeId>, i64)> = Vec::new();
    for (idx, n) in ir_graph.nodes.iter().enumerate() {
        let id = idx as ir::NodeId;
        let (name_ptr, is_checkcast) = match &n.op {
            ir::Op::CheckCast { name_ptr, .. } => (*name_ptr, true),
            ir::Op::InstanceOf {
                name_ptr,
                seen_cell: 0,
                ..            } => (*name_ptr, false),
            _ => continue,
        };
        if name_ptr == 0 || n.inputs.len() != 3 || anchored.contains(&id) {
            continue;
        }
        let (Some(_), Some(obj)) = (n.input_opt(1), n.input_opt(2)) else {
            continue;
        };
        let Some(target) =
            crate::typecheck_target_for_site(name_ptr as *const u8).filter(|&t| t != 0)
        else {
            continue;
        };
        let Some(class) = ir_exact_new_class(ir_graph, obj) else {
            continue;
        };
        // Only a PASS is folded (r21 review rev-ir, item 1). The interpreter
        // and `jit_typecheck_resolve` also ADMIT some receivers the hierarchy
        // does not (`cratonvm/internal/Unmodifiable*` stamps against their
        // display class, `typecheck_miss_is_hierarchy_only` = 0), and nothing
        // at compile time can tell a stamp class id from another; a miss
        // folded from the hierarchy would answer `0` where the interpreter
        // answers `1`. A hierarchy pass is a pass under that rule too: the
        // admission only ever adds instances.
        let passes = class == target || is_subclass.and_then(|f| f(class, target)) == Some(true);
        if !passes {
            // A miss, a failing checkcast or an undecided test stays.
            continue;
        }
        if is_checkcast {
            plans.push((id, Some(obj), 0));
        } else {
            plans.push((id, None, 1));
        }
    }
    let mut folded = 0usize;
    for (id, obj, value) in plans {
        // Read at retire time: an earlier fold may have been this node's token.
        let Some(token) = ir_graph.node_opt(id).and_then(|n| n.input_opt(1)) else {
            continue;
        };
        let replacement = match obj {
            Some(o) => o,
            None => ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None),
        };
        ir_retire_folded_node(ir_graph, id, token, Some(replacement));
        folded += 1;
    }
    if folded > 0 && ir_stage_reporting() {
        eprintln!(
            "[ir] ea fresh typecheck fold: {folded} instanceof/checkcast of an exact allocation folded"
        );
    }
    folded
}

// ── Null compares of fresh allocations, per EA round (t1 wave 8, lane EA) ──
//
// `ir_fold_null_checks_on_fresh_allocations_with` folds `o == null` on a fresh
// `new` ONCE, before the optimizer. An escape-analysis round creates that shape
// after it: replacing a holder forwards each load of its field to the value
// stored there, so `Optional.of(new Foo()).get()` -- whose spliced `get()` asks
// `value == null` -- leaves `Cmp(New Foo, null)` behind once the `Optional` is
// gone. A null compare is not an `EaOp::RefCompare` (the null literal is
// excluded, `ir_cmp_is_ref_compare`); it maps to `EaOp::Other`, whose rule
// escapes the operand GLOBALLY, so the next round refused `Foo`
// (`Escapes(GlobalEscape)`). C2 answers `CmpP(alloc, NULL)` from the
// allocation's NotNull type and replaces both objects. The same holds for a φ
// whose every value input is a fresh allocation (`c ? new A() : new B()`),
// which the pre-optimize fold never took. r9 EA review, proposal 5
// (`docs/feature-designs/jit-ir-optimizations.md`).
//
// Sound for the reason the pre-optimize fold is: an allocation never yields
// null (`ir_check_elim::definitely_non_null`: it produces an object or takes
// its exception edge before any use), and a φ of allocations only ever carries
// one of them. Run at the top of every escape-analysis round, beside the
// typecheck fold, and counted as applied work so the next round looks again.

/// `CRATONVM_JIT_EA_ROUND_NULL_COMPARE_FOLD` (t1 wave 8, lane EA; perf,
/// default ON since j27 2026-10-28, `=0` / `CRATONVM_JIT=-ea-round-null-compare-fold`
/// kills). Read once per call.
pub(crate) fn ea_round_null_compare_fold_enabled() -> bool {
    // WARNING j27-user-flip-20261028 (default ON; =0 restores the old default)
    true
}

/// Is every definition of `id` a fresh `Op::New` / `Op::NewArray` -- `id`
/// itself, or reference φs whose every value input is (transitively) one? A
/// φ's self-edge contributes nothing; at least one allocation must be reached.
/// Any other leaf (a null, a parameter, a load, a call, an OSR local, a
/// missing input) answers `false`.
fn ir_fresh_allocation_on_every_path(g: &ir::Graph, id: ir::NodeId) -> bool {
    let mut work = vec![id];
    let mut seen: std::collections::HashSet<ir::NodeId> = std::collections::HashSet::new();
    let mut reached_allocation = false;
    while let Some(n) = work.pop() {
        if !seen.insert(n) {
            continue;
        }
        if seen.len() > 64 {
            return false;
        }
        let Some(node) = g.node_opt(n) else {
            return false;
        };
        match &node.op {
            ir::Op::New { .. } | ir::Op::NewArray { .. } if node.ty == ir::IrType::Ref => {
                reached_allocation = true;
            }
            ir::Op::Phi if node.ty == ir::IrType::Ref && node.inputs.len() >= 2 => {
                for &inp in node.inputs.iter().skip(1) {
                    if inp == ir::NO_NODE {
                        return false;
                    }
                    work.push(inp);
                }
            }
            _ => return false,
        }
    }
    reached_allocation
}

/// Fold every `x == null` / `x != null` whose `x` is a fresh allocation on
/// every path ([`ir_fresh_allocation_on_every_path`]) to `0` / `1` (see the
/// section comment). Returns how many compares folded; `0` with the switch
/// off.
pub(crate) fn ir_fold_null_compares_of_fresh_allocations_in_ea_round(
    ir_graph: &mut ir::Graph,
) -> usize {
    if !ea_round_null_compare_fold_enabled() {
        return 0;
    }
    let mut folds: Vec<(ir::NodeId, i64)> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        let is_null = |id: ir::NodeId| {
            g.node_opt(id)
                .is_some_and(|n| n.op == ir::Op::Const(0) && n.ty == ir::IrType::Ref)
        };
        for (idx, n) in g.nodes.iter().enumerate() {
            let ir::Op::Cmp(cc) = &n.op else {
                continue;
            };
            if n.inputs.len() != 2 {
                continue;
            }
            let (a, b) = (n.inputs[0], n.inputs[1]);
            let operand = if is_null(b) {
                a            } else if is_null(a) {
                b            } else {
                continue;
            };
            let value = match cc {
                ir::CmpOp::Eq => 0,
                ir::CmpOp::Ne => 1,
                _ => continue,
            };
            if ir_fresh_allocation_on_every_path(g, operand) {
                folds.push((idx as ir::NodeId, value));
            }
        }
    }
    for &(cmp, value) in &folds {
        let c = ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None);
        ir_graph.replace_all_uses(cmp, c);
        ir_graph.kill(cmp);
    }
    if !folds.is_empty() && ir_stage_reporting() {
        eprintln!(
            "[ir] ea round null-compare fold: {} null compare(s) of a fresh allocation folded",
            folds.len()
        );
    }
    folds.len()
}

// ── Boxed accumulators through φs (JIT round 21 wave 3, lane ea, EA21-2) ──
//
// `Integer s = 0; for (...) s += i;` builds `φ(valueOf(0), valueOf(add))` read
// back only by `intValue()`. `ir_fold_unbox_of_fresh_box` takes a `valueOf`
// whose DIRECT readers are unboxes, so the loop paid a `valueOf` (an allocation
// past the cache) per iteration. A BOX WEB is a set of `Integer.valueOf(I)`
// (or `Long.valueOf(J)`) calls and reference φs closed under "φ input" and
// "value user": every φ input is a member, and every value user of a member is
// a member φ or an unbox of the same width reading it as its receiver. Nothing
// then compares, publishes, locks or passes a box on, so its identity is
// unobservable to compiled code; each member is replaced by a primitive (a
// call by its argument, a φ by a new primitive φ over its inputs' primitives)
// and each unbox by its member's primitive (`Integer.valueOf(v).intValue() ==
// v` by the JLS, cached or not).
//
// The one other reader is a deopt. A snapshot slot naming a member is
// re-pointed at a recipe key (a dead node with a `VirtualObjectInfo` in
// `sr_map`) whose atype is `deopt::AUTO_BOX_{INTEGER,LONG}_ATYPE` and whose one
// field is the member's primitive (a φ member is described through its
// primitive φ as a loop φ, `loop_phis`, so a loop header can name it). The
// materialiser rebuilds it with the wrapper's own `valueOf`, so a cached value
// comes back as THE cached instance (HotSpot's `get_cached_box`). Two members
// named by one snapshot that may be the same object (their φ-input closures
// meet) refuse the web: two recipes would make two objects of one. A monitor
// slot or a chain snapshot naming a member refuses it too.

pub(crate) use box_diamond_fold::{
    collapse_empty_box_diamonds, ir_box_phi_web_fold_enabled, ir_fold_box_phi_webs,
};

// ── Box/unbox fold (round 9 wave 10, collect10) ──────────────────────
//
// `Integer x = i; ... x.intValue()` -- and the same shape after a generic
// helper is inlined -- builds `Op::Call(Integer.valueOf)` feeding an
// `Op::Unbox { IntValue }`. The call is the whole cost: `valueOf` is a
// dispatch to `jit_integer_value_of_direct`, which either allocates a fresh
// box through the helper TLAB path or, for `-128..=127`, runs the canonical
// native under `safe_native_call` for the identity cache. MEASURED on the w9b
// binary (`BoxProbe bu`, `for (i < 10M) { Integer a = i + 1000; s +=
// a.intValue(); }`, IR/OSR body): ~650 ms, against ~2 ms on HotSpot, whose C2
// removes the box. The unbox is then a guarded load of a field whose value the
// graph already holds.
//
// When every VALUE use of the box is such an unbox, the box's identity is
// unobservable -- nothing compares it, publishes it, locks it or passes it on
// -- so whether `valueOf` would have answered a cached or a fresh object does
// not matter, and each unbox is exactly the primitive `valueOf` was given
// (`Integer.valueOf(v).intValue() == v` by the JLS, whatever the cache holds).
// The fold forwards each unbox to that primitive and deletes the call.
//
// The one other reader is a deopt: a snapshot naming the box as a local or a
// stack slot. The fold uses the same test the scalar-replacement planner uses
// -- [`ea_consumable_snapshot_names`], with the call and its unboxes treated as
// gone -- and refuses a site whose box is live at any point a deopt can still
// resume at. The remaining snapshot slots naming the box -- all of them in
// snapshots no deopt can consult, by that test -- are cleared to `NO_NODE`
// (which `ir_optimize`'s dead-slot normalisation would do anyway, since this
// runs before it), and `ir_prune_unconsumable_snapshots` drops those snapshots
// after escape analysis. Inlined code is safe under the same test with no
// spliced ranges: the builder records no snapshot inside a splice, so a
// deoptable node at a relocated pc makes `ir_consumable_snapshot_bcis` answer
// "unattributable" and the test falls back to "any snapshot names the box",
// which refuses.
//
// Kill switch: `CRATONVM_NO_IR_BOX_UNBOX_FOLD=1`.

/// The unbox that reads back exactly what `node` -- an `Op::Call` carrying
/// `info_ptr` -- boxed: `IntValue` for `Integer.valueOf(I)`, `LongValue` for
/// `Long.valueOf(J)`; `None` for any other call.
///
/// Same `info_ptr` contract as [`ir_call_is_identity_hash`]: `0` is refused
/// without a dereference, anything else addresses an interned `JitInvokeInfo`.
fn ir_call_box_value_of(node: &ir::Node, info_ptr: usize) -> Option<ir::UnboxOp> {
    // `[ctrl, mem, value]`.
    if info_ptr == 0 || node.inputs.len() != 3 {
        return None;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see `ir_call_is_identity_hash`.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    // invoke_kind 3 = static. Both are `static` in the JDK; a site that
    // reached here any other way is not the method this fold reasons about.
    if info.invoke_kind != 3 {
        return None;
    }
    match (info.class_name, info.method_name, info.descriptor) {
        ("java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;") => Some(ir::UnboxOp::IntValue),
        ("java/lang/Long", "valueOf", "(J)Ljava/lang/Long;") => Some(ir::UnboxOp::LongValue),
        _ => None,
    }
}

/// Does the call built for `info_ptr` carry the first-execution guard of a
/// call site the compile door found unresolved (`Graph::first_call_cells`;
/// interpreter round i1 wave 50, lane L1)? The box folds below keep such a
/// call: removing it would run the site, the first time, with no resolution
/// -- and so with no record of its owner for the class's loader, which
/// HotSpot's uncommon trap at such a site makes (2026-10-07, item 2 of
/// `interpreter-L5-getinitiatedclasses-residual-recording-differences-FIXED-20261007`).
fn ir_call_guards_a_first_call(g: &ir::Graph, info_ptr: usize) -> bool {
    !g.first_call_cells.is_empty() && g.first_call_cells.iter().any(|&(info, _)| info == info_ptr)
}

/// Every live node that reads the box `boxed` as a VALUE, when each of them is
/// an `Op::Unbox { op: uop }` taking it as its receiver; `None` as soon as one
/// is anything else. Memory-token edges naming `boxed` are not reads and are
/// skipped (they are spliced when the call goes). Ascending node order.
fn ir_box_readers(g: &ir::Graph, boxed: ir::NodeId, uop: ir::UnboxOp) -> Option<Vec<ir::NodeId>> {
    let mut readers: Vec<ir::NodeId> = Vec::new();
    for (uid, u) in g.nodes.iter().enumerate() {
        if u.op == ir::Op::Dead {
            continue;
        }
        for (i, &inp) in u.inputs.iter().enumerate() {
            // A call-site exception flag's `call` input is an ordering edge,
            // never a value read (`Op::CallThrew`); a retired call never threw.
            if inp != boxed || ea_is_memory_token_slot(u, i) || matches!(u.op, ir::Op::CallThrew { .. }) {
                continue;
            }
            // `[ctrl, mem, receiver]`: the box must be the RECEIVER (slot 2),
            // the unbox must have a token of its own to hand on, and it must
            // read back the width that was boxed.
            let reads_back = i == 2
                && u.inputs.len() == 3
                && u.input_opt(1).is_some()
                && u.ty == uop.result_type()
                && matches!(&u.op, ir::Op::Unbox { op, .. } if *op == uop);
            if !reads_back {
                return None;
            }
            let uid = uid as ir::NodeId;
            if !readers.contains(&uid) {
                readers.push(uid);
            }
        }
    }
    Some(readers)
}

/// One `valueOf` site [`ir_fold_unbox_of_fresh_box`] retires.
struct BoxFoldPlan {
    call: ir::NodeId,
    uop: ir::UnboxOp,
    /// The primitive the call boxed (`inputs[2]`).
    value: ir::NodeId,
    /// Its `Op::Unbox` readers, ascending.
    unboxes: Vec<ir::NodeId>,
}

/// Retire `victim`: memory-token edges naming it follow the chain to `token`,
/// value edges and snapshot slots move to `value` (`NO_NODE` when `None`, which
/// the planner only allows where no value edge remains), then the node dies.
fn ir_retire_folded_node(
    g: &mut ir::Graph,
    victim: ir::NodeId,
    token: ir::NodeId,
    value: Option<ir::NodeId>,
) {
    let replacement = value.unwrap_or(ir::NO_NODE);
    let mut edits: Vec<(ir::NodeId, usize, ir::NodeId)> = Vec::new();
    for (uid, n) in g.nodes.iter().enumerate() {
        if n.op == ir::Op::Dead {
            continue;
        }
        for (i, &inp) in n.inputs.iter().enumerate() {
            if inp != victim {
                continue;
            }
            let new = if ea_is_memory_token_slot(n, i) {
                token
            } else {
                replacement
            };
            edits.push((uid as ir::NodeId, i, new));
        }
    }
    for (user, slot, new) in edits {
        g.set_input(user, slot, new);
    }
    for s in g.safepoint_users_of(victim) {
        g.set_safepoint_slot(s.snapshot as usize, s.kind, s.slot as usize, replacement);
    }
    g.kill(victim);
}

/// Retire a box call no value reads any more: its call-site exception flags
/// (`Op::CallThrew`) become the constant "never threw" (a call that does not
/// run cannot throw), and it leaves the memory chain. `false` (nothing done)
/// when it has no incoming token.
fn ir_retire_box_call(g: &mut ir::Graph, call: ir::NodeId) -> bool {
    let Some(token) = g.node_opt(call).and_then(|n| n.input_opt(1)) else {
        return false;
    };
    let flags: Vec<ir::NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.op, ir::Op::CallThrew { .. }) && n.inputs.get(1) == Some(&call))
        .map(|(id, _)| id as ir::NodeId)
        .collect();
    if !flags.is_empty() {
        let never = g.add(ir::Op::Const(0), ir::IrType::Int, vec![], None);
        for flag in flags {
            g.replace_all_uses(flag, never);
            g.kill(flag);
        }
    }
    ir_retire_folded_node(g, call, token, None);
    true
}

/// Fold `Integer.valueOf(v)` / `Long.valueOf(v)` whose only value readers are
/// `intValue()` / `longValue()` unboxes: forward every unbox to `v` and delete
/// the call. Returns how many `valueOf` sites were removed. See the section
/// comment above for why this is sound and what it refuses.
pub(crate) fn ir_fold_unbox_of_fresh_box(ir_graph: &mut ir::Graph) -> usize {
    if false {
        return 0;
    }
    let mut plans: Vec<BoxFoldPlan> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        for (idx, n) in g.nodes.iter().enumerate() {
            let ir::Op::Call { info_ptr } = &n.op else {
                continue;
            };
            let Some(uop) = ir_call_box_value_of(n, *info_ptr) else {
                continue;
            };
            // A site the compile door found unresolved keeps its call, whose
            // first-execution guard resolves it (and records its owner for
            // the class's loader) when it first runs (2026-10-07).
            if ir_call_guards_a_first_call(g, *info_ptr) {
                continue;
            }
            let call = idx as ir::NodeId;
            // An incoming memory token to splice onto, and the boxed value.
            let (Some(_), Some(value)) = (n.input_opt(1), n.input_opt(2)) else {
                continue;
            };
            if g.type_of(value) != Some(uop.result_type()) {
                continue;
            }
            let Some(unboxes) = ir_box_readers(g, call, uop) else {
                continue;
            };
            let mut ignore: std::collections::HashSet<ir::NodeId> =
                unboxes.iter().copied().collect();
            ignore.insert(call);
            if ea_consumable_snapshot_names(g, call, &ignore) {
                continue;
            }
            // Round 13 wave 6 (lane chain2): nor one a chain snapshot names.
            // Retiring the call clears that slot to `NO_NODE`, and a guard
            // publishing the chain would resume the spliced callee with the
            // box's reference slot undefined (`ea_any_chain_snapshot_names`).
            if ea_any_chain_snapshot_names(g, call) {
                continue;
            }
            plans.push(BoxFoldPlan {
                call,
                uop,
                value,
                unboxes,
            });
        }
    }
    if plans.is_empty() {
        return 0;
    }

    // `forwarded[u]` = the primitive an already-retired unbox now stands for.
    // A later plan's boxed value can be an earlier plan's unbox
    // (`Integer.valueOf(Integer.valueOf(v).intValue())`).
    let mut forwarded: HashMap<ir::NodeId, ir::NodeId> = HashMap::new();
    let mut folded = 0usize;
    for plan in &plans {
        let mut value = plan.value;
        let mut hops = 0usize;
        while let Some(&next) = forwarded.get(&value) {
            value = next;
            hops += 1;
            if hops > plans.len() {
                break;
            }
        }
        // Re-validate on the live graph: an earlier plan only ever rewires
        // edges onto primitives and tokens, but a plan is applied whole or not
        // at all, so check rather than assume.
        let call_live = ir_graph
            .node_opt(plan.call)
            .is_some_and(|n| matches!(n.op, ir::Op::Call { .. }) && n.input_opt(1).is_some());
        let value_live = ir_graph
            .node_opt(value)
            .is_some_and(|n| n.op != ir::Op::Dead && n.ty == plan.uop.result_type());
        if !call_live
            || !value_live
            || ir_box_readers(ir_graph, plan.call, plan.uop).as_ref() != Some(&plan.unboxes)
        {
            continue;
        }
        for &u in &plan.unboxes {
            // Read at retire time: an earlier unbox of this plan may have been
            // this one's token, and has already been spliced out.
            let Some(token) = ir_graph.node_opt(u).and_then(|n| n.input_opt(1)) else {
                continue;
            };
            ir_retire_folded_node(ir_graph, u, token, Some(value));
            forwarded.insert(u, value);
        }
        if !ir_retire_box_call(ir_graph, plan.call) {
            continue;
        }
        folded += 1;
    }
    folded
}

// ── Box hashCode fold (round 13 wave 8, lane iropt7) ─────────────────
//
// `map.put(i, v)` / `map.get(i)` box the key with `Integer.valueOf(i)`, and the
// spliced `HashMap.hash(key)` asks it `key == null` and `key.hashCode()`. Both
// answers are known from the call that made the box: `valueOf` never returns
// null (it answers a cached box or a new one, or throws), and whichever box it
// answers holds exactly `i`, so `Integer.valueOf(i).hashCode() == i` (JLS
// `Integer.hashCode()`; the same argument `ir_fold_unbox_of_fresh_box` makes
// for `intValue()`, and the one C2's box elimination makes). `Integer` is
// final, so an `invokevirtual hashCode` on such a receiver can only select
// `Integer.hashCode()`.
//
// The call used to stay: the lowerer answered it inline through the
// box-hash-equals prefix (class test, layout guard, payload load), but in the
// graph it was an opaque `Op::Call` -- a memory barrier for load CSE and LICM,
// a safepoint, and an escape of the key box. The fold forwards the call's
// value (and every snapshot slot naming it) to `i` and splices it out of the
// memory chain. The box itself is untouched: it is still stored into the map.
//
// Not folded: `invokespecial` (`super.hashCode()` selects `Object`'s identity
// hash) and any other receiver. `Long` (round 13 wave 10, lane iropt8, I7-7):
// its hash is `(int)(v ^ v >>> 32)`, built here from `UShr` / `Xor` / `L2I`
// (`Long` is final too); `CRATONVM_JIT_IR_LONG_BOX_HASH_FOLD=0` keeps its call.
//
// Kill switch: `CRATONVM_JIT_IR_BOX_HASH_FOLD=0` (also restores the null
// compare of a `valueOf` result in `ir_fold_null_checks_on_fresh_allocations`).



/// Is `node` -- an `Op::Call` carrying `info_ptr` -- `recv.hashCode()` through
/// `invokevirtual` on `Object`, `Number` or `Integer`? Same `info_ptr` contract
/// as [`ir_call_is_identity_hash`].
fn ir_call_is_virtual_hash_code(node: &ir::Node, info_ptr: usize) -> bool {
    // `[ctrl, mem, receiver]`.
    if info_ptr == 0 || node.inputs.len() != 3 || node.ty != ir::IrType::Int {
        return false;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see `ir_call_is_identity_hash`.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    // invoke_kind 0 = invokevirtual. Never 1: `invokespecial Object.hashCode`
    // is the identity hash whatever the receiver is.
    info.invoke_kind == 0
        && info.method_name == "hashCode"
        && info.descriptor == "()I"
        && matches!(
            info.class_name,
            "java/lang/Object" | "java/lang/Number" | "java/lang/Integer" | "java/lang/Long"
        )
}

/// The declared class of the `invokevirtual hashCode` `node` carries, when it
/// is the box's own class (the site the verifier types as `Integer` / `Long`)
/// rather than `Object` / `Number`. Same `info_ptr` contract as
/// [`ir_call_is_identity_hash`].
fn ir_hash_code_declared_box(node: &ir::Node, info_ptr: usize) -> Option<ir::UnboxOp> {
    if info_ptr == 0 || !matches!(node.op, ir::Op::Call { .. }) {
        return None;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see `ir_call_is_identity_hash`.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    match info.class_name {
        "java/lang/Integer" => Some(ir::UnboxOp::IntValue),
        "java/lang/Long" => Some(ir::UnboxOp::LongValue),
        _ => None,
    }
}



/// The primitive `id` boxed and which box it is, when `id` is a live
/// `Integer.valueOf(I)` or `Long.valueOf(J)` call.
fn ir_box_payload(g: &ir::Graph, id: ir::NodeId) -> Option<(ir::NodeId, ir::UnboxOp)> {
    let n = g.node_opt(id)?;
    let ir::Op::Call { info_ptr } = n.op else {
        return box_diamond_fold::detect_spliced_box_diamond(g, id).map(|d| (d.value, d.uop));
    };
    let uop = ir_call_box_value_of(n, info_ptr)?;
    // A guarded `valueOf` keeps its call (`ir_call_guards_a_first_call`).
    if ir_call_guards_a_first_call(g, info_ptr) {
        return None;
    }
    let value = n.input_opt(2)?;
    let live = g.node_opt(value).is_some_and(|v| v.op != ir::Op::Dead);
    (live && g.type_of(value) == Some(uop.result_type())).then_some((value, uop))
}

/// Fold `Integer.valueOf(v).hashCode()` to `v`, and (round 13 wave 10,
/// `CRATONVM_JIT_IR_LONG_BOX_HASH_FOLD`) `Long.valueOf(v).hashCode()` to
/// `(int) (v ^ (v >>> 32))` (see the section comment). Returns how many calls
/// were removed.
pub(crate) fn ir_fold_hash_code_of_integer_box(ir_graph: &mut ir::Graph) -> usize {
    let long_too = true;
    // The box `recv` is, when `n` (an `invokevirtual hashCode`) may be folded
    // on it: a live `valueOf` of a kind this compile folds, and -- when the
    // site names a box class rather than `Object` / `Number` -- that class.
    let foldable = |g: &ir::Graph,
                    n: &ir::Node,
                    info_ptr: usize,
                    recv: ir::NodeId|
     -> Option<(ir::NodeId, ir::UnboxOp)> {
        if !ir_call_is_virtual_hash_code(n, info_ptr) || ir_call_guards_a_first_call(g, info_ptr) {
            return None;
        }
        let (value, uop) = ir_box_payload(g, recv)?;
        if uop == ir::UnboxOp::LongValue && !long_too {
            return None;
        }
        match ir_hash_code_declared_box(n, info_ptr) {
            Some(declared) if declared != uop => None,
            _ => Some((value, uop)),
        }
    };
    let mut calls: Vec<ir::NodeId> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        for (idx, n) in g.nodes.iter().enumerate() {
            let ir::Op::Call { info_ptr } = n.op else {
                continue;
            };
            let (Some(_), Some(recv)) = (n.input_opt(1), n.input_opt(2)) else {
                continue;
            };
            if foldable(g, n, info_ptr, recv).is_some() {
                calls.push(idx as ir::NodeId);
            }
        }
    }
    let mut folded = 0usize;
    for call in calls {
        // Re-read on the live graph: an earlier fold may have rewired the
        // boxed value (`valueOf(x.hashCode()).hashCode()`).
        let Some(n) = ir_graph.node_opt(call) else {
            continue;
        };
        let ir::Op::Call { info_ptr } = n.op else {
            continue;
        };
        let (Some(token), Some(recv)) = (n.input_opt(1), n.input_opt(2)) else {
            continue;
        };
        let Some((value, uop)) = foldable(&*ir_graph, n, info_ptr, recv) else {
            continue;
        };
        let hash = match uop {
            ir::UnboxOp::LongValue => {
                // `Long.hashCode(long)`: `(int) (v ^ (v >>> 32))`, in the node
                // shapes `lushr` / `lxor` / `l2i` build (a `long` shifted by an
                // `int` count).
                let c32 = ir_graph.add(ir::Op::Const(32), ir::IrType::Int, vec![], None);
                let hi = ir_graph.add(ir::Op::UShr, ir::IrType::Long, vec![value, c32], None);
                let x = ir_graph.add(ir::Op::Xor, ir::IrType::Long, vec![value, hi], None);
                ir_graph.add(ir::Op::L2I, ir::IrType::Int, vec![x], None)
            }
            _ => value,
        };
        ir_retire_folded_node(ir_graph, call, token, Some(hash));
        folded += 1;
    }
    folded
}

// ── String literal hashCode fold (round 14 wave 3, lane calls, I7-4) ──
//
// `map.get("name")` with the map's `get` / `hash` spliced asks the literal
// `key == null` and `key.hashCode()`. Both answers are fixed by the class file:
// `ldc <String>` yields the interned `String` whose chars are the constant's
// text (JVMS 5.1), `String` is final so an `invokevirtual hashCode` on it --
// declared `String` or `Object` -- selects `String.hashCode()`, and that is
// `s[0]*31^(n-1) + ... + s[n-1]` over the UTF-16 units with `int` wrap (its
// specification; the cached `hash` field only memoises it). The graph cannot
// see the text (`Op::ConstString` carries the SITE), so the compile hands the
// hashes in, keyed by site: `literal_hashes`, built by the VM from the constant
// pool the `ldc` resolver read (`vm_exec::java_string_hash`, over the literal's
// UTF-16 units).
//
// The call is forwarded to the constant and spliced out of the memory chain;
// the `Op::ConstString` stays (its resolution may still be the first, and the
// literal may have other readers). Not folded: `invokespecial` (never a
// `hashCode` of `String` from outside it) and any receiver that is not an
// `ldc` result.
//
// Kill switch: `CRATONVM_JIT_IR_STRING_LITERAL_HASH_FOLD=0` (also keeps the
// null compare of an `ldc <String>` result).



/// Is `node` -- an `Op::Call` carrying `info_ptr` -- `recv.hashCode()` through
/// `invokevirtual` on `String` or `Object`? Same `info_ptr` contract as
/// [`ir_call_is_identity_hash`].
fn ir_call_is_string_hash_code(node: &ir::Node, info_ptr: usize) -> bool {
    // `[ctrl, mem, receiver]`.
    if info_ptr == 0 || node.inputs.len() != 3 || node.ty != ir::IrType::Int {
        return false;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see `ir_call_is_identity_hash`.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    info.invoke_kind == 0
        && info.method_name == "hashCode"
        && info.descriptor == "()I"
        && matches!(info.class_name, "java/lang/Object" | "java/lang/String")
}

/// Fold `"literal".hashCode()` to the literal's hash for every `ldc` site in
/// `literal_hashes` (see the section comment). Returns how many calls were
/// removed.
pub(crate) fn ir_fold_hash_code_of_string_literal(
    ir_graph: &mut ir::Graph,
    literal_hashes: &HashMap<(u32, u16), i32>,
) -> usize {
    if literal_hashes.is_empty() {
        return 0;
    }
    let literal_hash = |g: &ir::Graph, recv: ir::NodeId| -> Option<i32> {
        let r = g.node_opt(recv)?;
        match r.op {
            ir::Op::ConstString {
                holder_class_id,
                cp_idx,
                ..
            } if r.ty == ir::IrType::Ref => literal_hashes.get(&(holder_class_id, cp_idx)).copied(),
            _ => None,
        }
    };
    let mut plans: Vec<(ir::NodeId, i32)> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        for (idx, n) in g.nodes.iter().enumerate() {
            let ir::Op::Call { info_ptr } = n.op else {
                continue;
            };
            if !ir_call_is_string_hash_code(n, info_ptr) {
                continue;
            }
            let (Some(_), Some(recv)) = (n.input_opt(1), n.input_opt(2)) else {
                continue;
            };
            if let Some(hash) = literal_hash(g, recv) {
                plans.push((idx as ir::NodeId, hash));
            }
        }
    }
    let mut folded = 0usize;
    for (call, hash) in plans {
        // Read at retire time: an earlier fold may have been this call's token.
        let Some(token) = ir_graph.node_opt(call).and_then(|n| n.input_opt(1)) else {
            continue;
        };
        let c = ir_graph.add(
            ir::Op::Const(i64::from(hash)),
            ir::IrType::Int,
            vec![],
            None,
        );
        ir_retire_folded_node(ir_graph, call, token, Some(c));
        folded += 1;
    }
    folded
}

// ── String literal query folds (round 14 wave 4, lane calls2, C14W3-4) ──
//
// The I7-4 argument (section above) with the literal's TEXT, not only its
// hash: `ldc <String>` yields the interned `String` whose UTF-16 units are the
// constant's text, and `String` is final, so on such a receiver
//
// * `length()` is the unit count, `isEmpty()` whether it is zero;
// * `charAt(k)` for a constant `0 <= k < length` is unit `k` (zero-extended;
//   an out-of-range `k` keeps its call, which throws);
// * `equals(o)` (declared `String` or `Object`) is `true` for the same node,
//   `false` for `null`, and the texts' equality for another literal (two
//   literals with equal text are the same interned object, and `equals`
//   compares units).
//
// None of them can throw on a non-null String, so the call goes (spliced out of
// the memory chain as the hash fold does) and the `Op::ConstString` stays.
// `length`/`isEmpty`/`charAt` are folded both as calls (inside a splice, where
// the string access expansion refuses, or with it switched off) and, for
// `length`/`isEmpty`, in the expansion's own shape (`IrBuilder::
// try_string_access_intrinsic`): its `char_count` is `value.length >>> coder`
// read off the receiver, `UShr(ArrayLength(Load<Ref>(r)), Load<Int>(r))`.
// `value` is `String`'s only instance reference field, so an `ArrayLength` of
// a `Load<Ref>` of a String is `value.length`, and `value.length >>> coder` is
// `length()` whatever the VM's compact-strings setting; the loads and guards
// stay (they are what the expansion ordered), only the count becomes the
// constant, which the optimizer then carries into `isEmpty`'s compare and
// `charAt`'s bounds guard. The expansion's `charAt` decode is not folded.
//
// The texts come from the compile (`(holder_class_id, cp_idx)` -> UTF-16
// units), exactly the literals whose hash the I7-4 map carries; an empty map
// folds nothing. Input patch: `r14w4-calls2-literal-text-plumbing-patch-FIXED-20260929.md`.
//
// Kill switch: `CRATONVM_JIT_IR_STRING_LITERAL_QUERY_FOLD=0`.



/// Which literal query an `Op::Call` asks (see the section comment).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StringLiteralQuery {
    Length,
    IsEmpty,
    CharAt,
    Equals,
}

/// The query `node` -- an `Op::Call` carrying `info_ptr` -- asks of its
/// receiver, when it is one of the four. Same `info_ptr` contract as
/// [`ir_call_is_identity_hash`]: `0` is refused without a dereference.
fn ir_call_string_literal_query(node: &ir::Node, info_ptr: usize) -> Option<StringLiteralQuery> {
    if info_ptr == 0 || node.ty != ir::IrType::Int {
        return None;
    }
    // SAFETY: `info_ptr` is non-zero here and addresses an interned `JitInvokeInfo`; see `ir_call_is_identity_hash`.
    let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
    // `invokevirtual` on `String`, or `invokeinterface` on `CharSequence`
    // (which a String receiver answers with `String`'s own method).
    let accessor = (info.invoke_kind == 0 && info.class_name == "java/lang/String")
        || (info.invoke_kind == 2 && info.class_name == "java/lang/CharSequence");
    // `[ctrl, mem, receiver, args...]`.
    match (info.method_name, info.descriptor, node.inputs.len()) {
        ("length", "()I", 3) if accessor => Some(StringLiteralQuery::Length),
        ("isEmpty", "()Z", 3) if accessor => Some(StringLiteralQuery::IsEmpty),
        ("charAt", "(I)C", 4) if accessor => Some(StringLiteralQuery::CharAt),
        ("equals", "(Ljava/lang/Object;)Z", 4)
            if info.invoke_kind == 0
                && matches!(info.class_name, "java/lang/String" | "java/lang/Object") =>
        {
            Some(StringLiteralQuery::Equals)
        }
        _ => None,
    }
}

/// Fold the literal queries of the section comment for every `ldc` site
/// `literal_texts` names (`(holder_class_id, cp_idx)` -> the literal's UTF-16
/// units). Returns how many calls and expansion counts were folded.
pub(crate) fn ir_fold_string_literal_queries(
    ir_graph: &mut ir::Graph,
    literal_texts: &HashMap<(u32, u16), Vec<u16>>,
) -> usize {
    if literal_texts.is_empty() {
        return 0;
    }
    /// The UTF-16 units of the literal `id` is, when it is a named `ldc` site.
    fn text_of<'t>(
        g: &ir::Graph,
        literal_texts: &'t HashMap<(u32, u16), Vec<u16>>,
        id: ir::NodeId,
    ) -> Option<&'t [u16]> {
        let n = g.node_opt(id)?;
        match n.op {
            ir::Op::ConstString {
                holder_class_id,
                cp_idx,
                ..
            } if n.ty == ir::IrType::Ref => literal_texts
                .get(&(holder_class_id, cp_idx))
                .map(|t| t.as_slice()),
            _ => None,
        }
    }
    /// Cast: a class-file string constant has at most 65 535 UTF-8 bytes, so
    /// its unit count fits `i64` (and `int`).
    fn len_of(text: &[u16]) -> i64 {
        text.len() as i64
    }
    // `(call, value)` pairs retire the call; `(count, value)` pairs replace a
    // pure expansion count.
    let mut calls: Vec<(ir::NodeId, i64)> = Vec::new();
    let mut counts: Vec<(ir::NodeId, i64)> = Vec::new();
    {
        let g: &ir::Graph = ir_graph;
        for (idx, n) in g.nodes.iter().enumerate() {
            match n.op {
                ir::Op::Call { info_ptr } => {
                    let Some(query) = ir_call_string_literal_query(n, info_ptr) else {
                        continue;
                    };
                    let (Some(_), Some(recv)) = (n.input_opt(1), n.input_opt(2)) else {
                        continue;
                    };
                    let Some(text) = text_of(g, literal_texts, recv) else {
                        continue;
                    };
                    let value: Option<i64> = match query {
                        StringLiteralQuery::Length => Some(len_of(text)),
                        StringLiteralQuery::IsEmpty => Some(i64::from(text.is_empty())),
                        StringLiteralQuery::CharAt => n
                            .input_opt(3)
                            .and_then(|index| g.node_opt(index))
                            .and_then(|index| match index.op {
                                ir::Op::Const(at) if (0..len_of(text)).contains(&at) => {
                                    usize::try_from(at).ok()
                                }
                                _ => None,
                            })
                            .and_then(|at| text.get(at))
                            .map(|&unit| i64::from(unit)),
                        StringLiteralQuery::Equals => match n.input_opt(3) {
                            Some(arg) if arg == recv => Some(1),
                            Some(arg) => match g.node_opt(arg) {
                                Some(a) if a.op == ir::Op::Const(0) && a.ty == ir::IrType::Ref => {
                                    Some(0)
                                }
                                Some(_) => text_of(g, literal_texts, arg)
                                    .map(|other| i64::from(other == text)),
                                None => None,
                            },
                            None => None,
                        },
                    };
                    if let Some(value) = value {
                        calls.push((idx as ir::NodeId, value));
                    }
                }
                ir::Op::UShr if n.ty == ir::IrType::Int && n.inputs.len() == 2 => {
                    let (byte_len, coder) = (n.inputs[0], n.inputs[1]);
                    // `Load<Int>(recv)`: the coder read, `[ctrl, mem, recv, idx, ..]`.
                    let coder_recv = g.node_opt(coder).and_then(|c| match c.op {
                        ir::Op::Load(ir::MemKind::Int) => c.input_opt(2),
                        _ => None,
                    });
                    // `ArrayLength(Load<Ref>(recv))`: `value.length`.
                    let value_recv = g
                        .node_opt(byte_len)
                        .and_then(|l| match l.op {
                            ir::Op::ArrayLength => l.input_opt(2),
                            _ => None,
                        })
                        .and_then(|v| g.node_opt(v))
                        .and_then(|v| match v.op {
                            ir::Op::Load(ir::MemKind::Ref) => v.input_opt(2),
                            _ => None,
                        });
                    match (coder_recv, value_recv) {
                        (Some(a), Some(b)) if a == b => {
                            if let Some(text) = text_of(g, literal_texts, a) {
                                counts.push((idx as ir::NodeId, len_of(text)));
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    let mut folded = 0usize;
    for (call, value) in calls {
        // Read at retire time: an earlier fold may have been this call's token.
        let Some(token) = ir_graph.node_opt(call).and_then(|n| n.input_opt(1)) else {
            continue;
        };
        let c = ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None);
        ir_retire_folded_node(ir_graph, call, token, Some(c));
        folded += 1;
    }
    for (count, value) in counts {
        let c = ir_graph.add(ir::Op::Const(value), ir::IrType::Int, vec![], None);
        ir_graph.replace_all_uses(count, c);
        ir_graph.kill(count);
        folded += 1;
    }
    if folded > 0 && ir_stage_reporting() {
        eprintln!("[ir] string-literal query fold: {folded} length/isEmpty/charAt/equals answer(s) folded");    }
    folded
}

/// Does a lowered artifact carry a deopt point that names an allocation escape
/// analysis removed but the lowerer could not describe?
///
/// The backstop for the rule [`scalar_deopt_descriptor_available`] documents:
/// the planner elides an allocation a consultable snapshot names only when a
/// recipe will exist, and the lowerer can still refuse that recipe at a
/// particular point (`MaterializationRequired` with an allocation cause). Such
/// a point is unresumable, and the sink falls back to re-running the method.
pub(crate) fn ir_artifact_names_an_undescribable_elided_object(cm: &CompiledMethod) -> bool {
    cm.deopt_points
        .iter()
        .any(|p| frame_state_names_an_undescribable_elided_object(&p.frame_state))
        || cm
            ._deopt_point_boxes
            .iter()
            .any(|p| frame_state_names_an_undescribable_elided_object(&p.frame_state))
}

/// Does any scope of `fs` name a scalar-replaced object the lowerer could not
/// describe (`MaterializationRequired` for an eliminated allocation, at the top
/// level or as a field of a described one)? The per-point question of
/// [`ir_artifact_names_an_undescribable_elided_object`].
pub(crate) fn frame_state_names_an_undescribable_elided_object(fs: &deopt::FrameState) -> bool {
    fn value_names_one(v: &deopt::FrameValue) -> bool {
        match v {
            deopt::FrameValue::MaterializationRequired(e) => matches!(
                e.cause,
                deopt::EliminationCause::ScalarReplacedObject
                    | deopt::EliminationCause::NestedVirtualObject
            ),
            deopt::FrameValue::VirtualObject(state) => {
                state.field_values.iter().any(value_names_one)
            }
            _ => false,
        }
    }
    fn state_names_one(fs: &deopt::FrameState) -> bool {
        let mut scope = Some(fs);
        let mut depth = 0usize;
        while let Some(s) = scope {
            if s.locals.iter().chain(s.stack.iter()).any(value_names_one)
                || s.monitors.iter().any(|m| value_names_one(&m.object))
            {
                return true;
            }
            depth += 1;
            // Deeper than any inliner builds: treat a malformed chain as
            // naming one rather than walk it further.
            if depth > 256 {
                return true;
            }
            scope = s.caller.as_deref();
        }
        false
    }
    state_names_one(fs)
}

/// How [`apply_ea_to_ir_planned`] retires one node.
#[derive(Clone, Copy)]
enum EaVictimKind {
    /// Every *non-token* reference — node input and safepoint snapshot slot
    /// alike — is rewired to this replacement value before the node is killed.
    /// Used for a scalar-replaced field `Op::Load`, whose value is known.
    Forwarded(ir::NodeId),
    /// Killed outright. Planning has already proved that the only references
    /// left are memory tokens (spliced at kill time) and — for an eliminated
    /// `Op::New` — safepoint slots that deliberately keep naming it.
    Eliminated,
}

/// One scalar-replacement candidate's decided edit, computed without touching
/// the graph so a refusal costs nothing and can never leave a half-applied
/// object behind.
///
/// `pub(crate)` only so [`build_scalar_replacement_map_with_plans`] can hand
/// its plans to [`apply_ea_to_ir_planned`] through the `lib.rs` EA block
/// (round 11 wave 7); the fields stay private to this module.
pub(crate) struct EaScalarPlan {
    /// `(load node, replacement value)` per field load to forward. The value is
    /// `None` for a never-stored field until the shared zero default is made.
    loads: Vec<(ir::NodeId, Option<ir::NodeId>)>,
    /// The allocation and its field stores — killed only when `elide_alloc`.
    new_node: ir::NodeId,
    stores: Vec<ir::NodeId>,
    /// Whether the allocation itself (and its initialising stores) may go.
    elide_alloc: bool,
    /// `(load node, value φ index)` per field load answered by a value φ
    /// (`escape_analysis::LoadResolution::Phi`). The applier creates the φs
    /// in `value_phis` and then forwards these loads like the others.
    phi_loads: Vec<(ir::NodeId, usize)>,
    /// The value φs `phi_loads` name, in IR terms.
    value_phis: Vec<PlannedValuePhi>,
    /// W4L3-6: the `reachabilityFence`s (`ir::Op::KeepAlive`) of the
    /// allocation that `ir_keepalive_is_local_use` admits, retired with it
    /// when `elide_alloc` (a fence of a deleted node would name `Op::Dead`).
    fences: Vec<ir::NodeId>,
    /// Null-guarded `Op::Phi` nodes aliasing `new_node` (and `Const(0)`)
    /// that die with `new_node` when `elide_alloc`.
    transparent_phis: Vec<ir::NodeId>,
    /// `(ref_phi, is_non_null_phi)` pairs for `transparent_phis` that have a
    /// matching `Int` `0`/`1` φ at the same `Merge`, for conditional deopt
    /// materialization.
    transparent_phi_conds: Vec<(ir::NodeId, ir::NodeId)>,
}

/// One value φ a plan asks the applier to create
/// (`escape_analysis::ValuePhi`, mapped onto the IR graph).
pub(crate) struct PlannedValuePhi {
    /// The field this φ carries.
    field: usize,
    /// The region the φ joins at (the memory φ's input 0).
    region: ir::NodeId,
    /// The memory φ it shadows; its `pc` is reused for the value φ.
    mem_phi: ir::NodeId,
    /// The value type: the type of the loads of this field.
    ty: ir::IrType,
    /// Per incoming edge, in the region's predecessor order.
    inputs: Vec<PlannedPhiInput>,
}

/// One input of a [`PlannedValuePhi`].
#[derive(Clone, Copy)]
pub(crate) enum PlannedPhiInput {
    /// A live IR value.
    Node(ir::NodeId),
    /// The field's zero default (a typed zero the applier makes).
    Zero,
    /// Another value φ of the same plan.
    Phi(usize),
}

/// Whether forwarding `value` from an array store straight to a load of
/// element kind `load_kind` gives the load the value it would have read.
///
/// Wide element kinds (int, long, float, double, reference) store the value
/// whole, so any value fits. A narrow kind truncates on store and re-extends on
/// load, so the value must already be in range: a constant in range, the
/// builder's own `i2b`/`i2s` (`(x << k) >> k`) or `i2c` (`x & 0xFFFF`) shape, or
/// a load of the same narrow kind. A `boolean[]` (newarray atype 4) stores
/// `value & 1`, so only 0/1 constants and compare results fit it.
///
/// Round 12 wave 3 (iropt proposal W2-6): a φ fits when every value input
/// fits. A φ only ever yields a value one of its inputs produced, so if each
/// non-φ leaf reachable through φ edges fits the slot, so does every value the
/// φ can take; a φ reached again through a loop edge adds no new value, and is
/// skipped. That is what `z[0] = v > 0` compiles to (`φ(iconst_1, iconst_0)`),
/// which used to refuse scalar replacement of every such `boolean[]`. An
/// undefined edge refuses. `CRATONVM_JIT_IR_EA_NARROW_PHI=0` restores the
/// leaf-only answer.
pub(crate) fn narrow_array_value_fits(
    graph: &ir::Graph,
    value: ir::NodeId,
    load_kind: ir::MemKind,
    array_atype: Option<u8>,
) -> bool {
    let is_phi = |id: ir::NodeId| matches!(graph.node_opt(id), Some(n) if n.op == ir::Op::Phi);
    let widened = true;
    // Switched off, a φ gets the leaf answer it always got: `true` for a wide
    // slot, `false` for a narrow one.
    if !is_phi(value) || !widened {
        return narrow_array_leaf_fits(graph, value, load_kind, array_atype, widened);
    }
    // A bounded walk: a φ web wider than this is refused, not searched.
    const MAX_PHIS: usize = 32;
    let mut seen: Vec<ir::NodeId> = vec![value];
    let mut work: Vec<ir::NodeId> = vec![value];
    while let Some(phi) = work.pop() {
        let Some(node) = graph.node_opt(phi) else {
            return false;
        };
        for input in node.phi_value_inputs() {
            let Some(v) = input else {
                return false;
            };
            if seen.contains(&v) {
                continue;
            }
            if is_phi(v) {
                if seen.len() >= MAX_PHIS {
                    return false;
                }
                seen.push(v);
                work.push(v);
            } else if !narrow_array_leaf_fits(graph, v, load_kind, array_atype, widened) {
                return false;
            }
        }
    }
    true
}

/// [`narrow_array_value_fits`] for one non-φ value. `widened` admits the
/// round-12 wave-3 leaves (the explicit narrowing ops and a compare).
fn narrow_array_leaf_fits(
    graph: &ir::Graph,
    value: ir::NodeId,
    load_kind: ir::MemKind,
    array_atype: Option<u8>,
    widened: bool,
) -> bool {
    use ir::{MemKind, Op};
    let Some(node) = graph.node_opt(value) else {
        return false;
    };
    let const_of = |id: ir::NodeId| match graph.node_opt(id).map(|n| &n.op) {
        Some(Op::Const(c)) => Some(*c),
        _ => None,
    };
    if array_atype == Some(4) {
        return match &node.op {
            Op::Const(c) => matches!(*c, 0 | 1),
            Op::Cmp(_) => true,
            _ => false,
        };
    }
    let (lo, hi, shift) = match load_kind {
        MemKind::Byte => (i64::from(i8::MIN), i64::from(i8::MAX), Some(24)),
        MemKind::Short => (i64::from(i16::MIN), i64::from(i16::MAX), Some(16)),
        MemKind::Char => (0, i64::from(u16::MAX), None),
        _ => return true,
    };
    match &node.op {
        Op::Const(c) => (lo..=hi).contains(c),
        Op::ArrayLoad(mk) => *mk == load_kind,
        // `(x << k) >> k`: sign-extend the low 32 - k bits.
        Op::Shr => shift.is_some_and(|k| {
            node.inputs.len() >= 2
                && const_of(node.inputs[1]) == Some(k)
                && graph.node_opt(node.inputs[0]).is_some_and(|shl| {
                    matches!(shl.op, Op::Shl)
                        && shl.inputs.len() >= 2
                        && const_of(shl.inputs[1]) == Some(k)
                })
        }),
        // `x & 0xFFFF`.
        Op::And => {
            load_kind == MemKind::Char
                && node.inputs.len() >= 2
                && (const_of(node.inputs[1]) == Some(0xFFFF)
                    || const_of(node.inputs[0]) == Some(0xFFFF))
        }
        // Round 12 wave 3 (W2-6): the explicit narrowing ops, should a
        // producer emit them, and a compare's 0/1, which fits every kind.
        // `i2b` is in `short` range too; `i2c` is unsigned and fits only `char`.
        Op::I2B => widened && matches!(load_kind, MemKind::Byte | MemKind::Short),
        Op::I2S => widened && load_kind == MemKind::Short,
        Op::I2C => widened && load_kind == MemKind::Char,
        Op::Cmp(_) => widened,
        _ => false,
    }
}

/// Decide what may be done to one scalar-replacement candidate. It never
/// mutates `ir_graph`. `None` refuses the object entirely (it stays allocated,
/// its stores stay, its loads stay).
///
/// `note_census` says whether to count this decision in
/// `cratonvm_types::scalar_deopt_census`. Each candidate is planned ONCE per
/// round on the production path (round 11 wave 7): by
/// [`build_scalar_replacement_map_with_plans`] when descriptors are on, which
/// hands its plans to [`apply_ea_to_ir_planned`], and by the applier itself
/// otherwise. Whichever plans counts. The test-only wrappers that still plan
/// twice count only in the applier; the census used to count every
/// allocation twice.
/// Do the field accesses escape analysis attributed to one object describe one
/// field per index? A field index is an absolute slot of the object, so every
/// access that can really reach the object agrees on the slot's declaring class
/// and on the type stored there. An access inlined behind a type guard for
/// ANOTHER class (`this.count++` of a different visitor, reached through the
/// same reference) shares the index but not the field: attributing it made a
/// reference field's loop-carried φ carry an `int` counter, so the deopt rebuilt
/// the reference as a truncated, boxed integer. Such an object is refused.
fn field_accesses_agree(
    ir_graph: &ir::Graph,
    loads: &[(ir::NodeId, escape_analysis::NodeId)],
    stores: &[ir::NodeId],
    field_index: &dyn Fn(ir::NodeId) -> Option<usize>,
) -> bool {
    let mut decl: HashMap<usize, u32> = HashMap::new();
    let mut stored_ty: HashMap<usize, ir::IrType> = HashMap::new();
    for &id in loads.iter().map(|(l, _)| l).chain(stores) {
        let Some(f) = field_index(id) else { return false };
        if let Some(&c) = ir_graph.field_decl_class.get(&id) {
            if *decl.entry(f).or_insert(c) != c {
                return false;
            }
        }
    }
    for &s in stores {
        let Some(f) = field_index(s) else { return false };
        let ty = ir_graph
            .node_opt(s)
            .and_then(|n| n.inputs.get(4).copied())
            .and_then(|v| ir_graph.node_opt(v))
            .map(|v| v.ty);
        if let Some(ty) = ty {
            if *stored_ty.entry(f).or_insert(ty) != ty {
                return false;
            }
        }
    }
    true
}

fn plan_scalar_replacement(
    ir_graph: &ir::Graph,
    reverse_map: &HashMap<escape_analysis::NodeId, ir::NodeId>,
    info: &escape_analysis::ScalarReplacementInfo,
    deopt_descriptor_available: bool,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
    note_census: bool,
) -> Option<EaScalarPlan> {
    let new_node = *reverse_map.get(&info.alloc_node)?;
    // An array candidate names an `Op::NewArray` and its slots are reached by
    // `Op::ArrayLoad` / `Op::ArrayStore`; an object candidate names an
    // `Op::New` and its fields by `Op::Load` / `Op::Store`. The two node kinds
    // are checked against `info.array_element_type` rather than accepted
    // interchangeably, so a candidate whose EA-side and IR-side shapes disagree
    // is refused instead of half-applied.
    let is_array = info.array_element_type.is_some();
    let alloc_op_matches = match &ir_graph.node_opt(new_node)?.op {
        ir::Op::New { .. } => !is_array,
        ir::Op::NewArray { .. } => is_array,
        _ => false,
    };
    if !alloc_op_matches {
        return None;
    }

    // The slot index a load/store accesses. Must match the index the EA bridge
    // keyed its edges by: for a field, the real index from the `Const` offset
    // operand of a full-layout production node, falling back to the
    // `MemKind`-derived index for a compact / hand-built one; for an array
    // element, the `Const` index operand.
    let field_index = |id: ir::NodeId| -> Option<usize> {
        if is_array {
            return ir_array_const_index(ir_graph, id);
        }
        if let Some(f) = ir_load_store_field_index(ir_graph, id) {
            return Some(f);
        }
        match &ir_graph.node_opt(id)?.op {
            ir::Op::Load(mk) | ir::Op::Store(mk) => Some(*mk as usize),
            _ => None,
        }
    };
    let load_op_matches = |id: ir::NodeId| -> bool {
        match ir_graph.node_opt(id).map(|n| &n.op) {
            Some(ir::Op::Load(_)) => !is_array,
            Some(ir::Op::ArrayLoad(_)) => is_array,
            _ => false,
        }
    };
    let store_op_matches = |id: ir::NodeId| -> bool {
        match ir_graph.node_opt(id).map(|n| &n.op) {
            Some(ir::Op::Store(_)) => !is_array,
            Some(ir::Op::ArrayStore(_)) => is_array,
            _ => false,
        }
    };

    // Each load is kept with the EA node it came from, because the per-load
    // answer below is keyed by EA id — no forward `id_map` lookup is needed,
    // the EA id is already in hand here.
    let mut loads: Vec<(ir::NodeId, escape_analysis::NodeId)> = Vec::new();
    for &ea_load in &info.replaced_loads {
        // An EA node with no IR counterpart names nothing we can kill.
        let l = match reverse_map.get(&ea_load) {
            Some(&l) => l,
            None => continue,
        };
        if !load_op_matches(l) {
            return None;
        }
        // Bridge/analysis agreement check. The index itself is no longer used
        // to pick the forwarded value (`info.load_value` answers that), but a
        // node whose field index cannot be recovered is one the bridge and the
        // analysis disagree about — refuse rather than guess.
        if field_index(l).is_none() {
            return None;
        }
        loads.push((l, ea_load));
    }
    let mut stores: Vec<ir::NodeId> = Vec::new();
    for &ea_store in &info.eliminated_stores {
        let s = match reverse_map.get(&ea_store) {
            Some(&s) => s,
            None => continue,
        };
        if !store_op_matches(s) {
            return None;
        }
        if field_index(s).is_none() {
            return None;
        }
        stores.push(s);
    }
    if !is_array && !field_accesses_agree(ir_graph, &loads, &stores, &field_index) {
        return None;
    }

    // ── Per-load resolution (NOT `field_values`) ─────────────────────
    //
    // `info.field_values[f]` is the value of the LAST store to `f` in program
    // order. Forwarding *every* replaced load of `f` to it folds
    // `Foo o = new Foo(); int a = o.x; o.x = 42;` to `a == 42` — a value from
    // the load's own future. This pass used to do exactly that, and guarded it
    // with an id-comparison refusal ("refuse the object if any store to the
    // loaded field has a higher node id than the load"). That guard was correct
    // but pessimistic, and it did nothing for the branchy variant
    // (`if (c) o.x = 1; else o.x = 2; int a = o.x;`), where no store has a
    // higher id than the load yet `field_values[f]` is still the wrong answer
    // on one path.
    //
    // `escape_analysis::ScalarReplacementInfo::load_value` replaces both. It is
    // three-valued on purpose — collapsing `ZeroDefault` and `Unknown` into one
    // `Option<NodeId>` is precisely how a load-before-store gets a value from
    // its future — and it is gated on
    // `escape_analysis::program_order_proves_dominance`, so the branchy graph
    // above answers `Unknown` and is refused here rather than mis-forwarded.
    // See `docs/jit/escape-analysis.md` §3 and §6.1.
    let mut load_plans: Vec<(ir::NodeId, Option<ir::NodeId>)> = Vec::with_capacity(loads.len());
    let mut phi_loads: Vec<(ir::NodeId, usize)> = Vec::new();
    for &(l, ea_load) in &loads {
        let value = match info.load_value(ea_load) {
            // A loop-carried value (`ea_loop_carried_fields_enabled`): the
            // applier creates the φ, see `plan_value_phis` below.
            escape_analysis::LoadResolution::Phi(k) => {
                if is_array {
                    return None;
                }
                phi_loads.push((l, k));
                continue;
            }
            escape_analysis::LoadResolution::Value(ea_val) => match reverse_map.get(&ea_val) {
                Some(&v) if ir_graph.node_opt(v).is_some_and(|n| n.op != ir::Op::Dead) => Some(v),
                // The stored value has no live IR node, so this load cannot be
                // described. REFUSE — the previous code killed the load anyway
                // and left its consumers reading an `Op::Dead` node.
                _ => return None,
            },
            // No store precedes the load: it reads the freshly-allocated
            // object's zero default (`None` here; the caller materialises one
            // shared `Const(0)`). Soundness rests on the object being genuinely
            // zero-initialised — the front end only admits allocations whose
            // constructor sets no non-zero field.
            escape_analysis::LoadResolution::ZeroDefault => None,
            // Not provable (a branchy graph, or a load this candidate does not
            // describe at all). The analysis already refuses such an object
            // outright, so this is unreachable — but it is the one answer that
            // must never be guessed at, so fail closed rather than assume.
            escape_analysis::LoadResolution::Unknown => return None,
        };
        // A narrow array slot stores a TRUNCATED value: `bastore` keeps the low
        // byte (and `& 1` for a `boolean[]`), `castore`/`sastore` the low 16
        // bits, and the matching load re-extends. Forwarding the stored node to
        // the load skips both halves, so `sipush 300; bastore; ...; baload`
        // read back 300 instead of 44. javac always narrows first (`i2b`,
        // `i2c`, `i2s`), but other compilers need not; refuse unless the value
        // provably already fits the slot.
        if is_array {
            let load_kind = match &ir_graph.node_opt(l)?.op {
                ir::Op::ArrayLoad(mk) => *mk,
                _ => return None,
            };
            let kind_matches_atype = matches!(
                (info.array_element_type, load_kind),
                (Some(0), ir::MemKind::Ref)
                    | (Some(4 | 8), ir::MemKind::Byte)
                    | (Some(5), ir::MemKind::Char)
                    | (Some(9), ir::MemKind::Short)
                    | (Some(6), ir::MemKind::Float)
                    | (Some(10), ir::MemKind::Int)
                    | (Some(7), ir::MemKind::Double)
                    | (Some(11), ir::MemKind::Long)
            );
            if !kind_matches_atype {
                return None;
            }
            if let Some(v) = value {
                if !narrow_array_value_fits(ir_graph, v, load_kind, info.array_element_type) {
                    return None;
                }
            }
        }
        load_plans.push((l, value));
    }
    for &(l, _) in &load_plans {
        if !ea_splice_feasible(ir_graph, l) {
            return None;
        }
    }
    if phi_loads
        .iter()
        .any(|&(l, _)| !ea_splice_feasible(ir_graph, l))
    {
        return None;
    }
    let value_phis = if info.value_phis.is_empty() {
        Vec::new()
    } else {
        plan_value_phis(ir_graph, reverse_map, info, &loads, &field_index)?
    };

    // ── May the ALLOCATION itself go? ────────────────────────────────
    //
    // Killing the `Op::New` removes the object from the machine frame, so a
    // deopt snapshot slot that names it can only be reconstructed from the
    // virtual-object descriptor (`ir_lower::ScalarReplacementMap` →
    // `FrameValue::VirtualObject`). When that descriptor will NOT be emitted —
    // the flags are off, or `build_scalar_replacement_map` would omit this
    // object — the slot resolves to `FrameValue::Undefined`, which every resume
    // sink turns into `Value::Int(0)`: a NULL where a live object was. That is
    // precisely the silent wrong-reconstruction `deopt`'s
    // `FrameValue::MaterializationRequired` exists to make impossible, and a
    // `SafepointSnapshot` slot — a bare `NodeId` — cannot spell it.
    //
    // So keep the allocation AND its initialising stores. The object is then a
    // real, correctly-initialised heap object at the safepoint whose slot
    // resolves the ordinary way (`StackSlotRef`), and the load forwarding above
    // still applies: this costs the elided allocation, not the optimization.
    let concrete_frame = ir_graph.safepoints.iter().any(|sp| {
        sp.preserve_allocations
            && sp
                .locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|&value| value == new_node)
    });
    let mut elide_alloc = !concrete_frame;
    // The first reason the allocation is kept, for `CRATONVM_DBG_SCALAR_NEW`.
    let mut kept_why: Option<&'static str> = concrete_frame.then_some("moved-loop-entry-frame");
    // A LOAD A RECIPE NAMES (round 11 wave 2). `descriptor_pinned` holds every
    // field value an accumulated recipe names, loads included, and the caller
    // merges recipes across rounds without rewriting the earlier ones. A later
    // round that forwarded and killed such a load left that recipe naming a
    // dead node: the lowerer answers it `MaterializationRequired`, and the
    // whole optimized artifact is discarded. So a pinned load is left in place
    // as an ordinary load, which is only sound if the object it reads stays
    // allocated. The other loads are still forwarded.
    if load_plans
        .iter()
        .any(|(l, _)| descriptor_pinned.contains(l))
        || phi_loads.iter().any(|(l, _)| descriptor_pinned.contains(l))
    {
        load_plans.retain(|(l, _)| !descriptor_pinned.contains(l));
        phi_loads.retain(|(l, _)| !descriptor_pinned.contains(l));
        elide_alloc = false;
        kept_why.get_or_insert("pinned-load");
    }
    // PINNED BY AN EARLIER ROUND'S DESCRIPTOR. Escape analysis is iterated
    // (scalar replacement exposes scalar replacement), and a descriptor built
    // in an earlier round can name this allocation as another object's FIELD
    // VALUE. Deleting it WITHOUT LEAVING A RECIPE OF ITS OWN would strand that
    // reference: the enclosing object's field would resolve to a node the
    // lowerer cannot answer, and `frame_value_for_object` would refuse the
    // whole enclosing object -- turning a resumable deopt point into an
    // unresumable one.
    //
    // Leaving a recipe of its own is the escape hatch, and it is the normal
    // case: the enclosing object's field then resolves to a NESTED virtual
    // object, which the materializer has always supported (it walks the field
    // graph and allocates a shell per distinct id). So the pin only bites when
    // this allocation cannot be described at all.
    // Engagement census. These two gates are the ONLY thing
    // `CRATONVM_SCALAR_DEOPT` changes, so they are the only place that can say
    // whether the flag reached a workload — see
    // `cratonvm_types::scalar_deopt_census`. Counted once per allocation
    // (`descriptor_decided`), not once per gate: an allocation can be both
    // pinned by an earlier round and named by a snapshot, and counting it twice
    // would inflate an engagement number a soak is about to reason from.
    let mut descriptor_rescued = false;
    let mut descriptor_blocked = false;
    if descriptor_pinned.contains(&new_node) {
        if deopt_descriptor_available
            && virtual_object_info_for(ir_graph, reverse_map, info).is_some()
        {
            descriptor_rescued = true;
        } else {
            descriptor_blocked = true;
            elide_alloc = false;
            kept_why.get_or_insert("pinned-by-earlier-recipe");
        }
    }
    if stores.iter().any(|&s| ea_snapshot_names(ir_graph, s)) {
        // A snapshot naming a `Store` is already malformed — a store produces no
        // value a frame can be rebuilt from — but it is not this pass's business
        // to silently retarget it.
        elide_alloc = false;
        kept_why.get_or_insert("snapshot-names-store");
    }
    // Only a snapshot a deopt can CONSULT pins the allocation (#49). The
    // candidate's own allocation, stores and loads are retired by this very
    // plan, so a snapshot that is consultable only because of one of them is
    // not. `ir_prune_unconsumable_snapshots` drops the rest after the plans are
    // applied, so no deopt point is ever built from one that names a dead node.
    //
    // The rule for one that IS consultable: keep the allocation unless a
    // virtual-object recipe will exist, which is exactly when precise resume is
    // on (`scalar_deopt_descriptor_available`). Never "elide and fall back to
    // re-running the method".
    let own_victims: std::collections::HashSet<ir::NodeId> = std::iter::once(new_node)
        .chain(stores.iter().copied())
        .chain(load_plans.iter().map(|&(l, _)| l))
        .chain(phi_loads.iter().map(|&(l, _)| l))
        .collect();
    if ea_consumable_snapshot_names(ir_graph, new_node, &own_victims) {
        if deopt_descriptor_available
            && virtual_object_info_for(ir_graph, reverse_map, info).is_some()
        {
            descriptor_rescued = true;
        } else {
            descriptor_blocked = true;
            elide_alloc = false;
            kept_why.get_or_insert("consumable-snapshot-no-recipe");
        }
    }
    // Never elide an allocation still named by a safepoint when no virtual-object
    // descriptor can be built: if the snapshot survives pruning, post-EA DCE
    // would clear the slot to NO_NODE and deopt would resume with null.
    if elide_alloc
        && ea_snapshot_names(ir_graph, new_node)
        && !(deopt_descriptor_available
            && virtual_object_info_for(ir_graph, reverse_map, info).is_some())
    {
        descriptor_blocked = true;
        elide_alloc = false;
        kept_why.get_or_insert("snapshot-no-recipe");
    }
    // Round 13 wave 6 (lane chain2): a recipe does not rescue an allocation a
    // REQUIRED chain names while chains cannot carry recipes; see
    // `ea_required_chain_names`.
    if elide_alloc && ea_required_chain_names(ir_graph, new_node) {
        descriptor_blocked = true;
        elide_alloc = false;
        kept_why.get_or_insert("required-chain");
    }
    // BLOCKED wins over RESCUED: an allocation that hit both gates and failed
    // either one is kept, so reporting it as engagement would be a lie in the
    // direction that flatters the flag.
    // (Not counted on the map builder's dry run: the applier counts this same
    // decision.)
    if note_census {
        if descriptor_blocked {
            cratonvm_types::scalar_deopt_census::note_blocked();
        } else if descriptor_rescued {
            cratonvm_types::scalar_deopt_census::note_rescued();
        }
    }
    if !ea_splice_feasible(ir_graph, new_node)
        || stores.iter().any(|&s| !ea_splice_feasible(ir_graph, s))
    {
        elide_alloc = false;
        kept_why.get_or_insert("splice-infeasible");
    }
    // A loop-carried object (value φs) is described at a deopt point by each
    // field's reaching definition (`VirtualObjectInfo::loop_phis`, filled in by
    // the applier), so the rescue rules above apply to it unchanged -- except
    // in an OSR body. It is live at every guard in its loop, and the OSR door
    // resumes a guard exit IN PLACE, which cannot materialise an object
    // (`osr_exit::guard_exit_fact` withdraws the fact, the body gets no OSR
    // entry, and the loop runs single-pass). There it stays allocated, and
    // only its loads become value φs. Since the for-each residual round the
    // transfer re-allocates it (`CRATONVM_JIT_OSR_GUARD_EXIT_VIRTUALS`), and the
    // keep is the kill switch's.
    if elide_alloc
        && ir_graph.osr_compile
        && !info.value_phis.is_empty()
        && !crate::deopt::osr_guard_exit_virtuals_enabled()
    {
        elide_alloc = false;
        kept_why.get_or_insert("osr-body-loop-carried");
    }
    // W4L3-6: the fences of this allocation the analysis read as local uses
    // (`ir_keepalive_is_local_use`, the bridge's own predicate). They are the
    // allocation's own nodes for the check below and die with it.
    let fences: Vec<ir::NodeId> = ir_graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            n.op == ir::Op::KeepAlive
                && n.inputs.get(1).copied() == Some(new_node)
                && ir_keepalive_is_local_use(ir_graph, n)
        })
        .map(|(idx, _)| idx as ir::NodeId)
        .collect();
    let mut transparent_phis: Vec<ir::NodeId> = Vec::new();
    let mut transparent_set: std::collections::HashSet<ir::NodeId> =
        std::collections::HashSet::new();
    transparent_set.insert(new_node);
    loop {
        let mut added = false;
        for (idx, n) in ir_graph.nodes.iter().enumerate() {
            let id = idx as ir::NodeId;
            if n.op == ir::Op::Phi
                && n.ty == ir::IrType::Ref
                && n.inputs.len() >= 2
                && !transparent_set.contains(&id)
                && n.inputs[1..].iter().all(|&inp| {
                    transparent_set.contains(&inp)
                        || ir_graph
                            .node_opt(inp)
                            .is_some_and(|c| c.op == ir::Op::Const(0) && c.ty == ir::IrType::Ref)
                })
            {
                transparent_set.insert(id);
                transparent_phis.push(id);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    let mut transparent_phi_conds: Vec<(ir::NodeId, ir::NodeId)> = Vec::new();
    for &phi in &transparent_phis {
        if let Some(cond) = find_is_non_null_phi_for(ir_graph, phi) {
            transparent_phi_conds.push((phi, cond));
        }
    }
    if elide_alloc
        && transparent_phis.iter().any(|&phi| {
            ea_consumable_snapshot_names(ir_graph, phi, &own_victims)
                && (!deopt_descriptor_available
                    || virtual_object_info_for(ir_graph, reverse_map, info).is_none()
                    || !transparent_phi_conds.iter().any(|&(p, _)| p == phi))
        })
    {
        elide_alloc = false;
        kept_why.get_or_insert("consumable-snapshot-phi");
    }
    // Nothing outside the object's own (about to be killed) nodes may still read
    // the allocation or one of its stores as a VALUE. EA's escape rule should
    // already guarantee that; this is the belt-and-braces check that keeps a
    // bridge gap from turning into a live use of a removed node.
    if elide_alloc {
        'outer: for (idx, n) in ir_graph.nodes.iter().enumerate() {
            let id = idx as ir::NodeId;
            if n.op == ir::Op::Dead
                || id == new_node
                || stores.contains(&id)
                || load_plans.iter().any(|&(l, _)| l == id)
                || phi_loads.iter().any(|&(l, _)| l == id)
                || fences.contains(&id)
                || transparent_set.contains(&id)
            {
                continue;
            }
            for (i, &inp) in n.inputs.iter().enumerate() {
                let names_victim = inp == new_node
                    || stores.contains(&inp)
                    || transparent_set.contains(&inp);
                if names_victim && !ea_is_memory_token_slot(n, i) {
                    elide_alloc = false;
                    kept_why.get_or_insert("live-value-use");
                    if note_census
                        && false
                    {
                        eprintln!(
                            "[cratonvm-scalarnew]   plan ir new {new_node}: live use by node {id} {:?} input {i} pc={:?} inputs={:?}",
                            n.op, n.bytecode_pc, n.inputs,
                        );
                    }
                    break 'outer;
                }
            }
        }
    }

    if false {
        eprintln!(
            "[cratonvm-scalarnew]   plan ir new {new_node}: loads={} phi_loads={} value_phis={} elide={elide_alloc} kept_why={kept_why:?}",
            load_plans.len(),
            phi_loads.len(),
            value_phis.len(),
        );
    }
    // W4L3-6 positive control: a fence this plan retires with its allocation.
    if note_census
        && elide_alloc
        && !fences.is_empty()
        && false
    {
        eprintln!(
            "[cratonvm-scalarnew]   plan ir new {new_node}: fence-local-use retired={}",
            fences.len(),
        );
    }
    if load_plans.is_empty() && phi_loads.is_empty() && !elide_alloc {
        return None; // nothing left to do for this object
    }
    Some(EaScalarPlan {
        loads: load_plans,
        new_node,
        stores,
        elide_alloc,
        phi_loads,
        value_phis,
        fences,
        transparent_phis,
        transparent_phi_conds,
    })
}

fn find_is_non_null_phi_for(ir_graph: &ir::Graph, ref_phi: ir::NodeId) -> Option<ir::NodeId> {
    let rp = ir_graph.node_opt(ref_phi)?;
    if rp.op != ir::Op::Phi || rp.ty != ir::IrType::Ref || rp.inputs.len() < 2 {
        return None;
    }
    let merge = rp.inputs[0];
    let is_const = |id: ir::NodeId, ty: ir::IrType, val: i64| {
        ir_graph
            .node_opt(id)
            .is_some_and(|n| n.op == ir::Op::Const(val) && n.ty == ty)
    };
    for (idx, ip) in ir_graph.nodes.iter().enumerate() {
        if ip.op != ir::Op::Phi
            || ip.ty != ir::IrType::Int
            || ip.inputs.len() != rp.inputs.len()
            || ip.inputs.first() != Some(&merge)
        {
            continue;
        }
        let matches = ip.inputs[1..]
            .iter()
            .zip(rp.inputs[1..].iter())
            .all(|(&iv, &rv)| {
                if is_const(rv, ir::IrType::Ref, 0) {
                    is_const(iv, ir::IrType::Int, 0)
                } else {
                    !is_const(iv, ir::IrType::Int, 0)
                }
            });
        if matches {
            return Some(idx as ir::NodeId);
        }
    }
    None
}

/// Map a candidate's value φs (`escape_analysis::ScalarReplacementInfo::value_phis`)
/// onto the IR graph. `None` refuses the object: a region or memory φ with no
/// live IR node, an input value with no live IR node, an arity that does not
/// match the memory φ's, or a field whose loads are gone and whose stored
/// values disagree about their type (no type to give the φ).
///
/// See `ea-loop-carried-fields-and-chain-virtuals-block-iterator-scalar-replacement-20261006.md`.
/// The deopt side: the object's recipe names these φs as definitions
/// (`VirtualObjectInfo::loop_phis`), which `apply_ea_to_ir_planned_described`
/// fills in once it has created them.
fn plan_value_phis(
    ir_graph: &ir::Graph,
    reverse_map: &HashMap<escape_analysis::NodeId, ir::NodeId>,
    info: &escape_analysis::ScalarReplacementInfo,
    loads: &[(ir::NodeId, escape_analysis::NodeId)],
    field_index: &dyn Fn(ir::NodeId) -> Option<usize>,
) -> Option<Vec<PlannedValuePhi>> {
    let live = |n: ir::NodeId| ir_graph.node_opt(n).is_some_and(|x| x.op != ir::Op::Dead);
    let mut out = Vec::with_capacity(info.value_phis.len());
    for vp in &info.value_phis {
        let region = *reverse_map.get(&vp.region)?;
        let mem_phi = *reverse_map.get(&vp.mem_phi)?;
        let mem_node = ir_graph.node_opt(mem_phi)?;
        if !live(region)
            || !ir_graph.node_opt(region)?.op.is_control()
            || mem_node.op != ir::Op::Phi
            || mem_node.ty != ir::IrType::Memory
            || mem_node.inputs.first().copied() != Some(region)
            || mem_node.inputs.len() != vp.inputs.len() + 1
        {
            return None;
        }
        // The loads' type; a field only stored (a recipe φ) takes its stored
        // values' type, which must then agree.
        let ty = match loads
            .iter()
            .find(|&&(l, _)| field_index(l) == Some(vp.field))
            .and_then(|&(l, _)| ir_graph.node_opt(l).map(|n| n.ty))
        {
            Some(t) => t,
            None => {
                let mut tys = info.field_stores.get(vp.field)?.iter().map(|fs| {
                    reverse_map
                        .get(&fs.value)
                        .and_then(|&v| ir_graph.node_opt(v))
                        .map(|n| n.ty)
                });
                let first = tys.next()??;
                if !tys.all(|t| t == Some(first)) {
                    return None;
                }
                first
            }
        };
        let mut inputs = Vec::with_capacity(vp.inputs.len());
        for inp in &vp.inputs {
            inputs.push(match *inp {
                escape_analysis::LoadResolution::Value(ea) => {
                    let v = *reverse_map.get(&ea)?;
                    if !live(v) {
                        return None;
                    }
                    PlannedPhiInput::Node(v)
                }
                escape_analysis::LoadResolution::ZeroDefault => PlannedPhiInput::Zero,
                escape_analysis::LoadResolution::Phi(k) if k < info.value_phis.len() => {
                    PlannedPhiInput::Phi(k)
                }
                _ => return None,
            });
        }
        out.push(PlannedValuePhi {
            field: vp.field,
            region,
            mem_phi,
            ty,
            inputs,
        });
    }
    Some(out)
}

/// The zero a never-stored slot load of type `ty` reads, or `None` for a type
/// it cannot be spelled in. The applier makes it and the map builder asks it,
/// so a plan the applier keeps always gets its recipe.
fn zero_default_op(ty: ir::IrType) -> Option<ir::Op> {
    match ty {
        ir::IrType::Int | ir::IrType::Long => Some(ir::Op::Const(0)),
        // A reference array's never-stored slot: the null the builder spells
        // (`aconst_null`, a `Ref`-typed zero).
        ir::IrType::Ref => Some(ir::Op::Const(0)),
        // +0.0's bits are 0 for both widths.
        ir::IrType::Float | ir::IrType::Double => Some(ir::Op::ConstF(0)),
        _ => None,
    }
}

/// Whether every zero a plan's value φs need has a spelling (a primitive
/// type). The applier drops a plan that fails this, and the map builder must
/// agree.
fn value_phi_zeros_spellable(plan: &EaScalarPlan) -> bool {
    plan.value_phis.iter().all(|vp| {
        !vp.inputs.iter().any(|i| matches!(i, PlannedPhiInput::Zero))
            || matches!(
                vp.ty,
                ir::IrType::Int | ir::IrType::Long | ir::IrType::Float | ir::IrType::Double
            )
    })
}

/// Value φs `apply_ea_to_ir_planned` created for loop-carried fields
/// (`escape_analysis::ea_loop_carried_fields_enabled`): the engagement count.
static LOOP_CARRIED_VALUE_PHIS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many loop-carried value φs scalar replacement created in this process.
pub fn loop_carried_value_phi_census() -> u64 {
    LOOP_CARRIED_VALUE_PHIS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Apply escape analysis results back onto the IR graph.
///
/// Maps EA node IDs back to IR node IDs using the reverse of `id_map`, then
/// performs scalar replacement (forward each field load to the stored value,
/// kill the stores and the allocation) and lock elision, by marking nodes as
/// `ir::Op::Dead`.
///
/// It runs after `ir_optimize::optimize` and is the last mutator before
/// `ir_schedule::schedule` / `ir_lower::lower_inner`, so the two invariants it
/// used to break are ones nothing downstream repairs:
///
/// * **the memory-token chain** — every node killed here is first *spliced* out
///   of the chain (consumers naming it as a token are rewired to its own
///   incoming token), exactly as `ir_optimize::eliminate_dead_stores` does. It
///   previously killed loads, stores and the `Op::New` with a plain
///   `op = Op::Dead`, leaving the next memory operation's token slot pointing at
///   a removed node — and, worse, rewrote token slots naming a forwarded load to
///   that load's *data* replacement, so an ordering edge became a data edge.
/// * **safepoint snapshots** — `graph.safepoints` were never touched. A slot
///   naming a forwarded load now follows the value (it used to keep naming the
///   killed load ⇒ `FrameValue::Undefined` ⇒ a wrong value at deopt), and the
///   allocation is only elided when a slot naming it can still be described.
///   See `plan_scalar_replacement` for that rule.
///
/// Test-only (round 11 wave 4): production calls [`apply_ea_to_ir_planned`]
/// directly; this wrapper serves `jit/src/tests.rs` and this module's tests.
#[cfg(test)]
pub(crate) fn apply_ea_to_ir(
    ir_graph: &mut ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
) {
    apply_ea_to_ir_pinned(
        ir_graph,
        id_map,
        ea_result,
        &std::collections::HashSet::new(),
    );
}

/// `apply_ea_to_ir` with the set of allocations an earlier round's deopt
/// descriptor already names as a field value, and a count of the plans it
/// applied.
///
/// The count is the iteration's stopping condition: a round that applies
/// nothing has reached the fixed point and the next round would see the same
/// graph.
///
/// Test-only since round 11 wave 7: it plans every candidate itself, which
/// is [`apply_ea_to_ir_planned`] given `None`. `jit/src/tests.rs` and this
/// module's tests call it.
#[cfg(test)]
pub(crate) fn apply_ea_to_ir_pinned(
    ir_graph: &mut ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
) -> usize {
    apply_ea_to_ir_planned(ir_graph, id_map, ea_result, descriptor_pinned, None)
}

/// `apply_ea_to_ir_pinned` with the scalar-replacement plans optionally
/// decided already: the production entry (round 11 wave 7,
/// `r11-iropt-ea-compile-time-work-per-round`).
///
/// `planned` is `Some` exactly when the caller ran
/// [`build_scalar_replacement_map_with_plans`] on this same graph, with this
/// same `ea_result`, this round: its plans are used as they are and Phase 1
/// below does not re-plan. Each plan used to be computed twice per round (the
/// builder's dry run, then here), and each run scans the whole graph
/// (`ea_splice_feasible`, the value-use check). `None` plans here, as before.
///
/// Handing the builder's plans over is sound although the caller pins this
/// round's recipe values between the two calls: the argument is written out on
/// `r11-iropt-ea-compile-time-work-per-round` (wave 6). The pins can only make
/// a re-plan forward LESS in one corner, and a handed-over plan also matches
/// the recipe the builder wrote exactly, which a re-plan did not promise.
///
/// Test-only since JIT round 22 wave 7 (lane review): `lib.rs`'s EA block calls
/// [`apply_ea_to_ir_planned_described`]; this form serves the tests.
#[cfg(test)]
pub(crate) fn apply_ea_to_ir_planned(
    ir_graph: &mut ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
    planned: Option<Vec<EaScalarPlan>>,
) -> usize {
    apply_ea_to_ir_planned_described(
        ir_graph,
        id_map,
        ea_result,
        descriptor_pinned,
        planned,
        None,
    )
}

/// [`apply_ea_to_ir_planned`], also completing this round's recipes in
/// `sr_map` with the value φs it creates for loop-carried objects
/// (`ir_lower::VirtualObjectInfo::loop_phis`). The production path passes the
/// accumulated map; a loop-carried recipe left without its φs refuses every
/// deopt point it is asked about.
pub(crate) fn apply_ea_to_ir_planned_described(
    ir_graph: &mut ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
    planned: Option<Vec<EaScalarPlan>>,
    mut sr_map: Option<&mut ir_lower::ScalarReplacementMap>,
) -> usize {
    // Build reverse map: EA NodeId → IR NodeId
    let mut reverse_map: HashMap<escape_analysis::NodeId, ir::NodeId> = HashMap::new();
    for (ir_id, &ea_id) in id_map.iter().enumerate() {
        if ea_id != usize::MAX {
            reverse_map.insert(ea_id, ir_id as ir::NodeId);
        }
    }

    // Will the lowerer be handed a `ScalarReplacementMap` at all? This MUST be
    // the same predicate the caller uses to decide whether to call
    // `build_scalar_replacement_map_with_plans` (the EA block in `ir_tier`); if
    // the two ever disagree, an elided allocation loses its deopt descriptor.
    let deopt_descriptor_available = scalar_deopt_descriptor_available();

    // ── Phase 1: plan (no mutation) ──────────────────────────────────
    //
    // The two counters below are the pair, for the same reason lock coarsening
    // has one: either number alone is unreadable. A zero `CANDIDATES` is a
    // statement about escape analysis -- it found nothing to replace. A
    // non-zero `CANDIDATES` with a zero `PLANS` is a statement about this
    // planner, and sends the reader to the refusal arms rather than to the
    // analysis. `Transform::ScalarReplacement` (bumped in phase 2) is the
    // third number, the allocations actually elided.
    SCALAR_REPLACEMENT_CANDIDATES.fetch_add(
        ea_result.scalar_replaceable.len() as u64,
        std::sync::atomic::Ordering::Relaxed,
    );
    let mut plans: Vec<EaScalarPlan> = match planned {
        Some(plans) => plans,
        None => {
            let mut plans = Vec::new();
            for info in &ea_result.scalar_replaceable {
                if let Some(plan) = plan_scalar_replacement(
                    ir_graph,
                    &reverse_map,
                    info,
                    deopt_descriptor_available,
                    descriptor_pinned,
                    true,
                ) {
                    plans.push(plan);
                }
            }
            plans
        }
    };
    SCALAR_REPLACEMENT_PLANS.fetch_add(plans.len() as u64, std::sync::atomic::Ordering::Relaxed);

    // Materialise ONE shared zero default PER VALUE TYPE for every never-stored
    // slot load. One shared `Const(0)` typed `Int` was right as long as the only
    // candidates were objects whose admitted `<init>` shapes read int-shaped
    // fields; it is not right in general, and array scalar replacement makes
    // the general case reachable -- a never-stored `long[]` slot forwarded to an
    // `Int`-typed node is a 32-bit value where a 64-bit one belongs.
    //
    // The load node's own `ty` is the authority: it is what the consumer of the
    // load expects, and forwarding must produce exactly that. `Long` uses
    // `Op::Const`, `Float`/`Double` the FP constant node (`Op::ConstF`, whose
    // payload is raw bits -- and +0.0's bits are 0 for both widths).
    //
    // A type this does not know how to spell a zero for (`Ref`, and the
    // non-value types) leaves the load alone: the plan is dropped rather than
    // answered with a guess. That is why `Op::NewArray` candidates are
    // restricted to primitive element types -- see `MAX_SCALAR_ARRAY_LEN`'s
    // neighbourhood in `escape_analysis`.
    let mut zero_defaults: HashMap<ir::IrType, ir::NodeId> = HashMap::new();
    for plan in plans.iter_mut() {
        for (load, value) in plan.loads.iter_mut() {
            if value.is_some() {
                continue;
            }
            let ty = match ir_graph.node_opt(*load).map(|n| n.ty) {
                Some(t) => t,
                None => continue,
            };
            let z = match zero_defaults.get(&ty) {
                Some(&z) => Some(z),
                None => {
                    let made = zero_default_op(ty).map(|op| ir_graph.add(op, ty, vec![], None));
                    if let Some(z) = made {
                        zero_defaults.insert(ty, z);
                    }
                    made
                }
            };
            *value = z;
        }
    }
    // A load whose zero default could not be spelled leaves its plan
    // unanswerable; drop the whole plan rather than apply it in part.
    plans.retain(|p| p.loads.iter().all(|(_, v)| v.is_some()));

    // Value φs (`ea_loop_carried_fields_enabled`). Created before the victim
    // splice below builds its user lists, so a φ input naming a load this
    // round forwards is rewritten with the load's other users. A plan whose
    // φ needs a zero this pass cannot spell is dropped whole.
    plans.retain(value_phi_zeros_spellable);
    for plan in plans.iter_mut() {
        if plan.value_phis.is_empty() {
            continue;
        }
        // Which φs to create: all of them when the allocation goes (its recipe
        // names them), otherwise only those the forwarded loads reach. A φ
        // nothing reads would still be given a home and edge copies.
        let mut needed = vec![plan.elide_alloc; plan.value_phis.len()];
        if !plan.elide_alloc {
            let mut stack: Vec<usize> = plan.phi_loads.iter().map(|&(_, k)| k).collect();
            while let Some(k) = stack.pop() {
                if k >= needed.len() || needed[k] {
                    continue;
                }
                needed[k] = true;
                for inp in &plan.value_phis[k].inputs {
                    if let PlannedPhiInput::Phi(j) = *inp {
                        stack.push(j);
                    }
                }
            }
        }
        if !needed.iter().any(|&n| n) {
            continue;
        }
        let mut made: Vec<ir::NodeId> = Vec::with_capacity(plan.value_phis.len());
        for (k, vp) in plan.value_phis.iter().enumerate() {
            if !needed[k] {
                made.push(ir::NO_NODE);
                continue;
            }
            let pc = ir_graph.node_opt(vp.mem_phi).and_then(|n| n.bytecode_pc);
            let mut inputs = vec![vp.region];
            inputs.resize(vp.inputs.len() + 1, ir::NO_NODE);
            made.push(ir_graph.add(ir::Op::Phi, vp.ty, inputs, pc));
        }
        for (k, vp) in plan.value_phis.iter().enumerate() {
            if !needed[k] {
                continue;
            }
            for (slot, inp) in vp.inputs.iter().enumerate() {
                let v = match *inp {
                    PlannedPhiInput::Node(v) => v,
                    PlannedPhiInput::Phi(j) => made[j],
                    PlannedPhiInput::Zero => {
                        *zero_defaults.entry(vp.ty).or_insert_with(|| match vp.ty {
                            ir::IrType::Float | ir::IrType::Double => {
                                ir_graph.add(ir::Op::ConstF(0), vp.ty, vec![], None)
                            }
                            _ => ir_graph.add(ir::Op::Const(0), vp.ty, vec![], None),
                        })
                    }
                };
                ir_graph.set_input(made[k], slot + 1, v);
            }
        }
        let phi_loads = std::mem::take(&mut plan.phi_loads);
        // The recipe of this object, and of any other object whose field value
        // names one of these loads, learns the φs.
        if let Some(map) = sr_map.as_deref_mut() {
            let new_defs: Vec<(usize, ir::NodeId)> = plan
                .value_phis
                .iter()
                .zip(made.iter())
                .filter(|&(_, &m)| m != ir::NO_NODE)
                .map(|(vp, &m)| (vp.field, m))
                .collect();
            if let Some(vo) = map.objects.get_mut(&plan.new_node) {
                if let Some(defs) = vo.loop_phis.as_mut() {
                    defs.extend(new_defs.iter().copied());
                }
            }
            for &(phi, _) in &plan.transparent_phi_conds {
                if let Some(vo) = map.objects.get_mut(&phi) {
                    if let Some(defs) = vo.loop_phis.as_mut() {
                        defs.extend(new_defs.iter().copied());
                    }
                }
            }
            for vo in map.objects.values_mut() {
                for &(l, k) in &phi_loads {
                    for slot in vo.field_values.iter_mut().flatten() {
                        if *slot == l {
                            *slot = made[k];
                        }
                    }
                    for v in vo
                        .store_fields
                        .iter_mut()
                        .flatten()
                        .filter_map(|(_, v)| v.as_mut())
                    {
                        if *v == l {
                            *v = made[k];
                        }
                    }
                }
            }
        }
        for (l, k) in phi_loads {
            plan.loads.push((l, Some(made[k])));
        }
        LOOP_CARRIED_VALUE_PHIS.fetch_add(
            made.iter().filter(|&&m| m != ir::NO_NODE).count() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    // ── Phase 2: collect victims, then apply in ascending node id ────
    //
    // Ascending order matters for the splice: a victim's incoming token is an
    // earlier (smaller-id) node, so by the time we reach a victim, every token
    // it could name has already been rewritten or recorded in `spliced`.
    let mut victims: Vec<(ir::NodeId, EaVictimKind)> = Vec::new();
    for plan in &plans {
        for &(load, value) in &plan.loads {
            if let Some(v) = value {
                victims.push((load, EaVictimKind::Forwarded(v)));
            }
        }
        if plan.elide_alloc {
            // The census note belongs HERE, not on
            // `escape_analysis::apply_scalar_replacement`, which is where it
            // was until 2026-09-16. That function has no production caller at
            // all -- every call site is one of its own unit tests -- because
            // the shipping path plans on the EA graph and applies on the IR
            // graph through `plan_scalar_replacement` and the victim splice
            // below. A counter on the unreachable applier reads zero whether
            // or not scalar replacement is happening, which is worse than no
            // counter: it answers the question wrongly instead of not at all.
            crate::ir_evidence::note(crate::ir_evidence::Transform::ScalarReplacement);
            for &store in &plan.stores {
                victims.push((store, EaVictimKind::Eliminated));
            }
            // W4L3-6: the allocation's local-use fences go with it.
            for &fence in &plan.fences {
                victims.push((fence, EaVictimKind::Eliminated));
            }
            for &phi in &plan.transparent_phis {
                victims.push((phi, EaVictimKind::Eliminated));
            }
            victims.push((plan.new_node, EaVictimKind::Eliminated));
        }
    }

    // ── Lock elision: ALL-OR-NOTHING PER OBJECT ──────────────────────
    //
    // This reads `ea_result.lock_elisions` (grouped per object), NOT the flat
    // `ea_result.elide_locks`. The two carry the same monitors, but only the
    // grouped view is *correct*: a monitor sequence is balanced as a whole, so
    // dropping one node out of it leaves a `monitorexit` whose `monitorenter`
    // was elided (`IllegalMonitorStateException`) or a monitor held past the end
    // of the frame. The previous per-node loop applied exactly that partial
    // filter — see `docs/jit/lock-elimination.md` §4 and §6.1.
    //
    // Each of the three refusals below is per NODE but decides the whole GROUP:
    //
    //   * a safepoint snapshot slot names the monitor —
    //     `deopt::EliminationCause::ElidedLock` has no representation in a
    //     `SafepointSnapshot`, so the elision would be undescribable;
    //   * its memory-token chain cannot be spliced;
    //   * some non-token input still reads its value.
    //
    // `escape_analysis_from_ir` bridges `ir::Op::MonitorEnter`/`MonitorExit`,
    // so a graph whose builder emitted a monitor pair reaches this loop with
    // real plans. The loop is all-or-nothing per object on purpose: eliding
    // one half of a pair is what turns a latent hazard into a thrown
    // `IllegalMonitorStateException`.
    for plan in &ea_result.lock_elisions {
        let mut group: Vec<ir::NodeId> = Vec::with_capacity(plan.monitors.len());
        let mut ok = true;
        for &ea_lock in &plan.monitors {
            let ir_lock = match reverse_map.get(&ea_lock) {
                Some(&id) => id,
                // A monitor with no IR counterpart cannot be killed, and the
                // group is only sound applied whole — so refuse the object.
                None => {
                    ok = false;
                    break;
                }
            };
            // Round 15 wave 1 (lane sync, SS8-2): never a self-locking body's
            // method monitor op (`ir::Graph::method_self_lock`); its object is
            // a parameter, so no plan should name it, and `ir_lower` refuses
            // the body if one ever went missing.
            if ir_graph.node_opt(ir_lock).is_none()
                || ir_graph
                    .method_self_lock
                    .as_ref()
                    .is_some_and(|lock| lock.names_op(ir_lock))
                || ea_snapshot_names(ir_graph, ir_lock)
                || !ea_splice_feasible(ir_graph, ir_lock)
            {
                ok = false;
                break;
            }
            let value_used = ir_graph.nodes.iter().any(|n| {
                n.op != ir::Op::Dead
                    && n.inputs
                        .iter()
                        .enumerate()
                        .any(|(i, &inp)| inp == ir_lock && !ea_is_memory_token_slot(n, i))
            });
            if value_used {
                ok = false;
                break;
            }
            group.push(ir_lock);
        }
        if ok {
            victims.extend(group.into_iter().map(|id| (id, EaVictimKind::Eliminated)));
        }
    }

    // How many NODES this call actually retires. The iteration in
    // `try_compile_inner` stops when a round retires nothing -- which is the
    // honest fixed-point signal. Counting PLANS is not: a plan whose
    // `elide_alloc` was refused and whose loads were already forwarded by an
    // earlier round retires nothing, and counting it would spin the loop to its
    // bound on a graph that stopped changing.
    let applied = victims.len();
    victims.sort_by_key(|&(id, _)| id);
    victims.dedup_by_key(|&mut (id, _)| id);

    // `spliced[v]` = the live memory token `v` handed on when it was killed;
    // `forwarded[v]` = the value a killed load resolved to. Both are followed
    // transitively so a chain of kills never lands on an already-dead node.
    let mut spliced: HashMap<ir::NodeId, ir::NodeId> = HashMap::new();
    let mut forwarded: HashMap<ir::NodeId, ir::NodeId> = HashMap::new();
    let node_count = ir_graph.nodes.len();

    // Who names each victim, built once (round 11 wave 4, lane mid,
    // `r11-iropt-ea-compile-time-work-per-round`). The loop below used to sweep
    // every node and every snapshot slot per victim, O(victims × (nodes +
    // slots)). A node or slot can only name a victim if it did so here, or if
    // the loop itself rewired it to one, and every such rewiring is recorded
    // as it happens. So each victim visits exactly the references the full
    // sweep would have found, in a different order. The rewrite of one
    // reference does not depend on any other, so the result is the same.
    // Duplicate entries are harmless: a second visit finds nothing still
    // naming the victim.
    let victim_ids: std::collections::HashSet<ir::NodeId> =
        victims.iter().map(|&(id, _)| id).collect();
    let mut users: HashMap<ir::NodeId, Vec<ir::NodeId>> = HashMap::new();
    for (id, n) in ir_graph.nodes.iter().enumerate() {
        if n.op == ir::Op::Dead {
            continue;
        }
        for &inp in n.inputs.iter() {
            if victim_ids.contains(&inp) {
                users.entry(inp).or_default().push(id as ir::NodeId);
            }
        }
    }
    let mut slot_refs: HashMap<ir::NodeId, Vec<(usize, ir::SafepointSlotKind, usize)>> =
        HashMap::new();
    for (si, sp) in ir_graph.safepoints.iter().enumerate() {
        let halves = [
            (ir::SafepointSlotKind::Local, &sp.locals),
            (ir::SafepointSlotKind::Stack, &sp.stack),
            (ir::SafepointSlotKind::Monitor, &sp.monitors),
        ];
        for (slot_kind, half) in halves {
            for (k, &slot) in half.iter().enumerate() {
                if victim_ids.contains(&slot) {
                    slot_refs.entry(slot).or_default().push((si, slot_kind, k));
                }
            }
        }
    }

    for (victim, kind) in victims {
        // The token this victim hands on, followed through earlier splices so a
        // run of chained kills closes onto a LIVE node instead of relocating the
        // break one link along.
        let mut token = ir_graph
            .node_opt(victim)
            .and_then(|n| ea_memory_token_slot(n).and_then(|s| n.input_opt(s)));
        let mut hops = 0usize;
        while let Some(t) = token {
            if ir_graph.node_opt(t).is_some_and(|n| n.op != ir::Op::Dead) {
                break;
            }
            token = spliced.get(&t).copied();
            hops += 1;
            if hops > node_count {
                token = None;
                break;
            }
        }
        // Likewise for the replacement value: a load can resolve to a value that
        // is itself a load this pass retires.
        let kind = match kind {
            EaVictimKind::Forwarded(v) => {
                let mut r = v;
                let mut steps = 0usize;
                while let Some(&next) = forwarded.get(&r) {
                    r = next;
                    steps += 1;
                    if steps > node_count {
                        break;
                    }
                }
                EaVictimKind::Forwarded(r)
            }
            k => k,
        };

        let mut renamed: Vec<(ir::NodeId, ir::NodeId)> = Vec::new();
        for u in users.remove(&victim).unwrap_or_default() {
            let Some(n) = ir_graph.nodes.get_mut(u as usize) else {
                continue;
            };
            if n.op == ir::Op::Dead {
                continue;
            }
            let mem_phi = matches!(n.op, ir::Op::Phi) && n.ty == ir::IrType::Memory;
            let token_slot = ea_memory_token_slot(n);
            for (i, inp) in n.inputs.iter_mut().enumerate() {
                if *inp != victim {
                    continue;
                }
                let is_token = if mem_phi {
                    i >= 1
                } else {
                    token_slot == Some(i)
                };
                let new = if is_token {
                    // An ordering edge follows the CHAIN, never the data
                    // replacement — the bug the old blanket rewrite had.
                    token
                } else if let EaVictimKind::Forwarded(v) = kind {
                    Some(v)
                } else {
                    None
                };
                if let Some(t) = new {
                    *inp = t;
                    if victim_ids.contains(&t) {
                        renamed.push((t, u));
                    }
                }
            }
        }
        for (t, u) in renamed {
            users.entry(t).or_default().push(u);
        }
        // Safepoint snapshots are references too: a slot naming a forwarded load
        // must follow the value, exactly as `ir::Graph::replace_all_uses` does.
        // A slot naming an eliminated `Op::New` is deliberately LEFT in place —
        // that slot is the "materialise this virtual object" descriptor, and
        // planning has already refused the elision when no descriptor will exist.
        //
        // The install goes through `Graph::set_safepoint_slot`, never a write
        // through the public `safepoints` field: installing a node id is the
        // one snapshot edit the def-use lists cannot notice, and this used to
        // be correct only because the `inputs` writes above happened to bump
        // the edge epoch first.
        if let EaVictimKind::Forwarded(v) = kind {
            forwarded.insert(victim, v);
            for (si, slot_kind, k) in slot_refs.remove(&victim).unwrap_or_default() {
                let names_victim = ir_graph.safepoints.get(si).and_then(|sp| match slot_kind {
                    ir::SafepointSlotKind::Local => sp.locals.get(k).copied(),
                    ir::SafepointSlotKind::Stack => sp.stack.get(k).copied(),
                    ir::SafepointSlotKind::Monitor => sp.monitors.get(k).copied(),
                    ir::SafepointSlotKind::SbVirtual => sp.sb_virtual_slot(k),
                }) == Some(victim);
                if names_victim
                    && ir_graph.set_safepoint_slot(si, slot_kind, k, v)
                    && victim_ids.contains(&v)
                {
                    slot_refs.entry(v).or_default().push((si, slot_kind, k));
                }
            }
        }
        if let Some(t) = token {
            spliced.insert(victim, t);
        }
        let idx = victim as usize;
        ir_graph.nodes[idx].op = ir::Op::Dead;
        ir_graph.nodes[idx].inputs.clear();
    }

    // ── Lock COARSENING, after every elision victim is dead ──────────
    //
    // `escape_analysis::find_lock_coarsening_plans` has produced these since it
    // landed and **nothing has ever applied one**: `apply_lock_coarsening` was
    // written, re-verifying and unit-tested, with its only callers in
    // `escape_analysis.rs`'s own test module. `escape_analysis.rs`'s header
    // said so outright — "`lock_coarsening` | offered, no consumer yet" — and
    // this is the consumer.
    //
    // # Why AFTER the victims, and not beside the elision loop
    //
    // Coarsening merges two adjacent monitor regions on one object by deleting
    // the inner `monitorexit`/`monitorenter` pair. Elision may already have
    // removed some of those nodes, and the two transforms disagreeing is the
    // shape that produces an unbalanced monitor sequence — a held lock at frame
    // exit, or an `IllegalMonitorStateException` from an exit whose enter is
    // gone. `apply_lock_coarsening` re-verifies all four nodes against the
    // graph as it now stands and drops the plan whole if the structure it
    // proved no longer exists, so running it on the POST-elision graph is what
    // makes the re-verification mean something. Running it first would verify
    // against a graph that is about to change.
    //
    // # Default OFF, and this is not a soak
    //
    // `CRATONVM_JIT_LOCK_COARSEN=1` opts in. Wiring a transform is not evidence
    // that it should be on: a coarsened region holds a lock for longer, which
    // is a throughput trade and not a free win, and nothing here has measured
    // one. What the wiring buys today is that the capability is REACHABLE and
    // countable instead of being dead code that reads as a feature.
    //
    // The count is deliberately not folded into `applied`. `applied` is the
    // fixed-point signal `try_compile_inner` iterates on — "did this round
    // retire a node" — and a coarsening kills nodes the same way, so it is
    // added; but it is also counted separately so a census can tell the two
    // apart. See `lock_coarsenings_applied`.
    let mut coarsened = 0usize;
    if lock_coarsening_enabled() && !ea_result.lock_coarsening.is_empty() {
        LOCK_COARSENING_PLANS_OFFERED.fetch_add(
            ea_result.lock_coarsening.len() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        for plan in &ea_result.lock_coarsening {
            // `escape_analysis::apply_lock_coarsening` operates on the EA-side
            // `Graph`, which is a DIFFERENT type from `ir::Graph` — the two
            // have similar names and distinct node numbering, bridged by
            // `reverse_map`. So this does not call the EA applier; it performs
            // the same deletion on the IR graph, through the same translation
            // and the same refusals the elision loop above uses. (The EA
            // applier keeps its unit tests and its own re-verification; it is
            // the EA-side form of this.)
            //
            // ALL-OR-NOTHING, for the reason the elision loop states at
            // length: a monitor sequence is balanced as a whole, so deleting
            // the inner `exit` without the inner `enter` leaves a lock held
            // past the end of the frame, and the reverse throws
            // `IllegalMonitorStateException`. Both or neither.
            let inner = [plan.removed_exit(), plan.removed_enter()];
            // Round 14 wave 3 (lane fixup, SS-4's EA twin): both halves of a
            // synchronized splice's window or neither; `ir_lower` pairs a
            // window only with another window and refuses the method's
            // compile for a half merged with a bytecode monitor op.
            if ea_coarsening_splits_a_sync_window(ir_graph, &reverse_map, inner) {
                continue;
            }
            let outer = [plan.surviving_enter(), plan.surviving_exit()];
            // The survivors must still BE there. Elision runs first and may
            // have removed the outer pair; deleting the inner pair then
            // produces an unbalanced sequence this pass did not create, which
            // `apply_lock_coarsening`'s own doc names as the case to refuse.
            let outer_ok = outer.iter().all(|ea| {
                reverse_map
                    .get(ea)
                    .and_then(|&ir| ir_graph.node_opt(ir))
                    .is_some_and(|n| matches!(n.op, ir::Op::MonitorEnter | ir::Op::MonitorExit))
            });
            if !outer_ok {
                continue;
            }
            let mut group: Vec<ir::NodeId> = Vec::with_capacity(inner.len());
            let mut ok = true;
            for ea_lock in inner {
                let Some(&ir_lock) = reverse_map.get(&ea_lock) else {
                    ok = false;
                    break;
                };
                // The same three refusals the elision loop applies, and for the
                // same reasons: an undescribable safepoint slot, an
                // unspliceable memory token, or a surviving non-token reader.
                if ir_graph.node_opt(ir_lock).is_none()
                    || ea_snapshot_names(ir_graph, ir_lock)
                    || !ea_splice_feasible(ir_graph, ir_lock)
                {
                    ok = false;
                    break;
                }
                let value_used = ir_graph.nodes.iter().any(|n| {
                    n.op != ir::Op::Dead
                        && n.inputs
                            .iter()
                            .enumerate()
                            .any(|(i, &inp)| inp == ir_lock && !ea_is_memory_token_slot(n, i))
                });
                if value_used {
                    ok = false;
                    break;
                }
                group.push(ir_lock);
            }
            if !ok || group.len() != inner.len() {
                continue;
            }
            // Splice each out of the memory chain, then kill it — the same two
            // steps the victim loop above performs, done here because the
            // victim list was consumed before this point.
            //
            // Through `replace_all_uses`, which reaches every slot naming the
            // node (round 11 wave 9). The hand-written rewrite this replaces
            // asked `ea_memory_token_slot`, which answers `None` for a memory
            // φ, so a join whose incoming token was the removed `monitorenter`
            // kept naming a dead node. `value_used` above already proved every
            // remaining reference is a token slot (a memory φ's value inputs
            // are all tokens), so rewriting all of them is exactly the splice.
            // The token is read AFTER the previous kill rewired it: the removed
            // exit's users include the removed enter.
            for ir_lock in group {
                let token = ir_graph
                    .node_opt(ir_lock)
                    .and_then(|n| ea_memory_token_slot(n).and_then(|s| n.input_opt(s)));
                if let Some(t) = token {
                    ir_graph.replace_all_uses(ir_lock, t);
                }
                ir_graph.kill(ir_lock);
                coarsened += 1;
            }
        }
        if coarsened > 0 {
            LOCK_COARSENINGS_APPLIED
                .fetch_add(coarsened as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
    applied + coarsened
}

/// Would deleting the inner pair `[exit, enter]` of a coarsening plan remove
/// one half of a synchronized splice's window (`Graph::sync_splice_windows`)
/// and a monitor op outside every window? `ir_lower::sync_splice_window_refusal`
/// can re-pair two merged windows but not a window with a bytecode monitor op,
/// so such a merge only ever cost the method its optimizing compile. The
/// IR-side twin is `ir_optimize::coarsenable_monitor_pair` (SS-4).
fn ea_coarsening_splits_a_sync_window(
    ir_graph: &ir::Graph,
    reverse_map: &HashMap<escape_analysis::NodeId, ir::NodeId>,
    inner: [escape_analysis::NodeId; 2],
) -> bool {
    let in_window = |ea: escape_analysis::NodeId| {
        reverse_map.get(&ea).is_some_and(|&ir| {
            ir_graph
                .sync_splice_windows
                .iter()
                .any(|w| w.enter == ir || w.exit == ir)
        })
    };
    in_window(inner[0]) != in_window(inner[1])
}

/// Apply `escape_analysis`'s lock-coarsening plans. `CRATONVM_JIT_LOCK_COARSEN=1`.
///
/// Default OFF. The plans have been computed on every EA run since the pass
/// landed and never applied; this is the switch that makes them reachable. It
/// is not on by default because coarsening holds a lock for longer, which is a
/// throughput trade nobody here has measured — see the call site.
///
/// `escape_analysis::analyze_escapes` also reads it: with the switch off it
/// does not compute the plans at all (round 11 wave 4).
pub(crate) fn lock_coarsening_enabled() -> bool {
    false
}

/// Coarsening plans offered by escape analysis, and plans actually applied.
/// Scalar-replacement candidates escape analysis OFFERED, process-wide.
///
/// Paired with [`SCALAR_REPLACEMENT_PLANS`]; see the comment at the phase-1
/// loop for why one number without the other cannot be read. Added 2026-09-16
/// after a probe built specifically to be scalar-replaceable reported zero
/// replacements and nothing in the tree could say which half was responsible.
static SCALAR_REPLACEMENT_CANDIDATES: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Candidates that survived `plan_scalar_replacement`'s refusals.
static SCALAR_REPLACEMENT_PLANS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `(candidates, plans)` for the scalar-replacement funnel.
pub fn scalar_replacement_census() -> (u64, u64) {
    (
        SCALAR_REPLACEMENT_CANDIDATES.load(std::sync::atomic::Ordering::Relaxed),
        SCALAR_REPLACEMENT_PLANS.load(std::sync::atomic::Ordering::Relaxed),
    )
}

static LOCK_COARSENING_PLANS_OFFERED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
static LOCK_COARSENINGS_APPLIED: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// `(offered, applied)` lock-coarsening plans this process has seen.
///
/// Both numbers, because either alone is unreadable. A zero `offered` means
/// escape analysis found no adjacent monitor regions — a statement about the
/// workload. A non-zero `offered` with a zero `applied` means every plan was
/// refused by `apply_lock_coarsening`'s re-verification, which is a statement
/// about the interaction with lock elision and is the reading that would send
/// someone to look at the order these two run in.
pub fn lock_coarsening_census() -> (u64, u64) {
    (
        LOCK_COARSENING_PLANS_OFFERED.load(std::sync::atomic::Ordering::Relaxed),
        LOCK_COARSENINGS_APPLIED.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Build the [`ir_lower::ScalarReplacementMap`] that drives guard-surviving
/// scalar replacement (Front 3.2): for each scalar-replaced object, capture the
/// metadata the deopt producer needs to emit a `FrameValue::VirtualObject`
/// (`class_id`/`num_fields`/per-field value nodes/eliminated stores), keyed by
/// the IR `NodeId` of the eliminated `Op::New`. Sourced entirely from
/// `ea_result` + `id_map`, so it is order-independent w.r.t. `apply_ea_to_ir`
/// (which only mutates the graph). An object whose `Op::New` or any *stored*
/// field value cannot be mapped to an IR node is **omitted** — the producer then
/// leaves its slot `Undefined` (safe whole-method re-run) rather than emit a
/// partial/garbage object. Only called when
/// `scalar_deopt_descriptor_available()`.
///
/// Also omitted: any candidate `apply_ea_to_ir` will *refuse* to elide. Those
/// keep a real allocation, and a `VirtualObject` recipe for a live object would
/// have a deopt materialize a second one — see the loop body.
///
/// Test-only since round 11 wave 7: production calls
/// [`build_scalar_replacement_map_with_plans`], which also returns the plans
/// it decided. This one plans without counting the census, as the dry run
/// always did, because its callers then let the applier plan again.
#[cfg(test)]
pub(crate) fn build_scalar_replacement_map(
    ir_graph: &ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
) -> ir_lower::ScalarReplacementMap {
    scalar_replacement_map_and_plans(ir_graph, id_map, ea_result, descriptor_pinned, false).0
}

/// The production form of `build_scalar_replacement_map` (round 11 wave 7):
/// the same map, plus every plan it decided, in candidate order, for
/// [`apply_ea_to_ir_planned`] to apply as they are. Each candidate is planned
/// once per round instead of twice, and counted in the scalar-deopt census
/// here, since the applier no longer plans it.
pub(crate) fn build_scalar_replacement_map_with_plans(
    ir_graph: &ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
) -> (ir_lower::ScalarReplacementMap, Vec<EaScalarPlan>) {
    scalar_replacement_map_and_plans(ir_graph, id_map, ea_result, descriptor_pinned, true)
}

/// The body of the two map builders above. `note_census` is passed through to
/// `plan_scalar_replacement`.
fn scalar_replacement_map_and_plans(
    ir_graph: &ir::Graph,
    id_map: &[escape_analysis::NodeId],
    ea_result: &escape_analysis::EscapeAnalysisResult,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
    note_census: bool,
) -> (ir_lower::ScalarReplacementMap, Vec<EaScalarPlan>) {
    // Every plan decided, `Some` ones only, in `scalar_replaceable` order: the
    // list the applier's own Phase 1 would build.
    let mut plans: Vec<EaScalarPlan> = Vec::new();
    let mut reverse_map: HashMap<escape_analysis::NodeId, ir::NodeId> = HashMap::new();
    for (ir_id, &ea_id) in id_map.iter().enumerate() {
        if ea_id != usize::MAX {
            reverse_map.insert(ea_id, ir_id as ir::NodeId);
        }
    }
    // The predicate `apply_ea_to_ir` will compute for itself. Recomputed rather
    // than passed in so the two cannot drift apart at the call site.
    let deopt_descriptor_available = scalar_deopt_descriptor_available();
    let mut objects: HashMap<ir::NodeId, ir_lower::VirtualObjectInfo> = HashMap::new();
    // IR load → the value `apply_ea_to_ir` will forward it to, for every load
    // this round retires. See the rewrite below.
    let mut forwarded: HashMap<ir::NodeId, ir::NodeId> = HashMap::new();
    // Loads this round retires to a zero default. `apply_ea_to_ir_pinned`
    // materialises that `Const` only later, so they have no entry in
    // `forwarded`; a recipe field naming one describes a zero (`None`).
    let mut zero_loads: std::collections::HashSet<ir::NodeId> = std::collections::HashSet::new();
    let mut elided_infos: Vec<&escape_analysis::ScalarReplacementInfo> = Vec::new();
    for info in &ea_result.scalar_replaceable {
        // Only objects `apply_ea_to_ir` will actually ELIDE may be described. A
        // candidate it refuses (its allocation survives — see
        // `plan_scalar_replacement`) must NOT get a `VirtualObject` recipe: the
        // JIT frame holds the real reference, and materializing the recipe at a
        // deopt would create a SECOND object with the same field values, so the
        // resumed interpreter frame would hold a different identity than the
        // compiled frame did. `plan_scalar_replacement` is pure and runs on this
        // same pre-apply graph, so the two answers are the same answer.
        let Some(plan) = plan_scalar_replacement(
            ir_graph,
            &reverse_map,
            info,
            deopt_descriptor_available,
            descriptor_pinned,
            note_census,
        ) else {
            continue;
        };
        // `apply_ea_to_ir_planned` drops a whole plan when one of its zero
        // defaults has a type it cannot spell (`plans.retain`); such a plan
        // forwards nothing, so none of its loads may be rewritten here either.
        let applied = plan.loads.iter().all(|&(l, v)| {
            v.is_some() || ir_graph.node_opt(l).is_some_and(|n| zero_default_op(n.ty).is_some())
        }) && value_phi_zeros_spellable(&plan);
        if applied {
            for &(l, v) in &plan.loads {
                match v {
                    Some(v) => {
                        forwarded.insert(l, v);
                    }
                    None => {
                        zero_loads.insert(l);
                    }
                }
            }
        }
        // A dropped plan elides nothing either: its allocation survives, and a
        // recipe for a surviving object is exactly the second-identity
        // materialization the comment above forbids (round 11 — this used to
        // test `plan.elide_alloc` alone).
        if applied && plan.elide_alloc {
            elided_infos.push(info);
        }
        plans.push(plan);
    }
    for info in elided_infos {
        if let Some((ir_new, mut vo)) = virtual_object_info_for(ir_graph, &reverse_map, info) {
            // A field whose recorded value is a LOAD this same round forwards
            // (`b.v = p.x` with `p` replaced too) would name a node the victim
            // splice is about to kill, and the lowerer answers a dead field
            // value with `MaterializationRequired`: the whole object becomes
            // undescribable, and `ir_artifact_names_an_undescribable_elided_object`
            // discards the IR artifact. Name the load's replacement instead
            // (r9-ea) — the value that load reads, which is what the field
            // holds. A chain ending in a zero-default load describes a zero
            // (`None`): that load is killed too, and naming it made the whole
            // object `MaterializationRequired` (round 11 wave 2). It also keeps
            // the caller from pinning a load this round retires, which
            // `plan_scalar_replacement` would then refuse to forward.
            for slot in vo.field_values.iter_mut() {
                if let Some(fv) = slot.as_mut() {
                    let mut hops = 0usize;
                    while let Some(&next) = forwarded.get(&*fv) {
                        *fv = next;
                        hops += 1;
                        if hops > forwarded.len() {
                            break;
                        }
                    }
                }
                if matches!(*slot, Some(v) if zero_loads.contains(&v)) {
                    *slot = None;
                }
            }
            // The per-store values get the same forwarding and zero-load
            // rewrite as the per-field values above.
            for entry in vo.store_fields.iter_mut() {
                if let Some((_, value)) = entry.as_mut() {
                    if let Some(v) = value.as_mut() {
                        let mut hops = 0usize;
                        while let Some(&next) = forwarded.get(&*v) {
                            *v = next;
                            hops += 1;
                            if hops > forwarded.len() {
                                break;
                            }
                        }
                    }
                    if matches!(*value, Some(v) if zero_loads.contains(&v)) {
                        *value = None;
                    }
                }
            }
            objects.insert(ir_new, vo);
        }
    }
    for plan in &plans {
        if !plan.elide_alloc || plan.transparent_phi_conds.is_empty() {
            continue;
        }
        let Some(base_vo) = objects.get(&plan.new_node).cloned() else {
            continue;
        };
        for &(phi, cond) in &plan.transparent_phi_conds {
            let Some(merge) = ir_graph
                .node_opt(phi)
                .and_then(|n| n.inputs.first().copied())
            else {
                continue;
            };
            let mut phi_vo = base_vo.clone();
            phi_vo.new_ctrl = merge;
            phi_vo.store_ctrls.clear();
            phi_vo.store_nodes.clear();
            phi_vo.store_fields.clear();
            phi_vo.non_null_cond = Some(cond);
            objects.insert(phi, phi_vo);
        }
    }
    (ir_lower::ScalarReplacementMap { objects }, plans)
}

/// The [`ir_lower::VirtualObjectInfo`] describing one scalar-replacement
/// candidate, keyed by the IR `NodeId` of its `Op::New`, or `None` when the
/// object cannot be described to the deopt producer at all.
///
/// Split out of [`build_scalar_replacement_map_with_plans`] so [`plan_scalar_replacement`]
/// can ask the *same* question — "will this object have a virtual-object
/// descriptor?" — before it decides whether eliding the allocation is safe. Two
/// copies of this admission rule would mean an object the map omits could still
/// have its `Op::New` killed, and its snapshot slot would then resolve to
/// `FrameValue::Undefined` (a silent null).
///
/// MUST be called on the pre-`apply_ea_to_ir` graph: it reads the control
/// inputs of nodes that pass clears.
fn virtual_object_info_for(
    ir_graph: &ir::Graph,
    reverse_map: &HashMap<escape_analysis::NodeId, ir::NodeId>,
    info: &escape_analysis::ScalarReplacementInfo,
) -> Option<(ir::NodeId, ir_lower::VirtualObjectInfo)> {
    // Control input (slot 0) of a node, used to recover a node's block for the
    // dominance gate AFTER the node itself is marked `Op::Dead` (its inputs are
    // cleared then, but the captured control node stays live).
    let ctrl_of = |n: ir::NodeId| -> Option<ir::NodeId> {
        ir_graph
            .nodes
            .get(n as usize)
            .and_then(|node| node.inputs.first().copied())
            .filter(|&c| c != ir::NO_NODE)
    };
    let ir_new = *reverse_map.get(&info.alloc_node)?;
    // Control of the allocation — bail (omit) if it has none (hand-built /
    // malformed), so the producer can't emit without a dominance anchor.
    let new_ctrl = ctrl_of(ir_new)?;
    // Per-field IR value node. A `None` EA entry is a never-stored field
    // (zero default). A `Some(ea)` that fails to map back to an IR node means
    // we cannot reconstruct that field — omit the whole object (safe).
    let mut field_values: Vec<Option<ir::NodeId>> = Vec::with_capacity(info.field_values.len());
    for fv in &info.field_values {
        match fv {
            None => field_values.push(None),
            Some(ea) => field_values.push(Some(*reverse_map.get(ea)?)),
        }
    }
    // Capture each eliminated store's control node (its block) and the store's
    // own id (its position within that block — see
    // `ir_lower::Lowerer::eliminated_node_precedes_deopt`). A store with no
    // resolvable control omits the object (can't prove dominance).
    let mut store_ctrls: Vec<ir::NodeId> = Vec::with_capacity(info.eliminated_stores.len());
    let mut store_nodes: Vec<ir::NodeId> = Vec::with_capacity(info.eliminated_stores.len());
    // Which field each eliminated store writes, and with what value, so the
    // deopt producer can rebuild an object some of whose stores ran and some
    // did not (r11w5-lower-virtual-object-store-fields-patch). Data only here.
    let mut field_of_store: HashMap<escape_analysis::NodeId, (usize, escape_analysis::NodeId)> =
        HashMap::new();
    for (field, stores) in info.field_stores.iter().enumerate() {
        for fs in stores {
            field_of_store.insert(fs.store, (field, fs.value));
        }
    }
    let mut store_fields: Vec<Option<(usize, Option<ir::NodeId>)>> =
        Vec::with_capacity(info.eliminated_stores.len());
    for ea in &info.eliminated_stores {
        let ir_store = match reverse_map.get(ea) {
            Some(&id) => id,
            None => continue, // a store with no IR node can't have executed observably
        };
        store_ctrls.push(ctrl_of(ir_store)?);
        store_nodes.push(ir_store);
        store_fields.push(
            field_of_store
                .get(ea)
                .and_then(|&(field, v)| reverse_map.get(&v).map(|&irv| (field, Some(irv)))),
        );
    }
    Some((
        ir_new,
        ir_lower::VirtualObjectInfo {
            // Loop-carried: described by reaching definitions; the
            // applier fills in the φs it creates.
            loop_phis: (!info.value_phis.is_empty()).then(Vec::new),
            // An array is described by its element type and its LENGTH
            // (`num_fields`); a reference array's `class_id` is its component
            // class (the deopt materialiser allocates it by that), a primitive
            // one's is not read.
            array_element_type: info.array_element_type,
            class_id: match ir_graph.node_opt(ir_new).map(|n| &n.op) {
                Some(&ir::Op::NewArray { element_type: 0, component_class_id }) => component_class_id,
                _ => info.class_id,
            },
            num_fields: info.num_fields,
            field_values,
            new_ctrl,
            store_ctrls,
            store_nodes,
            store_fields,
            non_null_cond: None,
        },
    ))
}

/// Verify `graph` and, on failure, record a structured bailout.
///
/// Returns `true` when the graph must **not** be lowered. The caller's
/// response to `true` is to do nothing — the IR pipeline's failure path is
/// "fall out of the `if let Some(graph)` arm and let the single-pass backend
/// below compile the method", which is always semantically valid because the
/// optimizing tier is an optimization, never a requirement.
///
/// This is the adapter the P0 "JIT correctness" lane of
/// `deep-research-vm-c2.md` asks for: `verify_graph` returns
/// `Result`, the compile path returns `Option`, and rather than change the
/// signature of anything already in the pipeline the conversion happens here,
/// at the call site. The bailout is *counted* (`bailout::bailout_counts`) so
/// "how often does the verifier reject a graph, and for what?" is answerable
/// without parsing debug logs — the review's "measure compilation quality"
/// item. It is only *printed* under the existing `ir_stage_reporting()` flag,
/// because a bailout is a quality signal, not a fault.
pub(crate) fn ir_verify_reject(
    graph: &ir::Graph,
    phase: &str,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
) -> bool {
    ir_verify_reject_inner(graph, phase, None, class_name, method_name, descriptor)
}

/// [`ir_verify_reject`] for the `"pre-lower"` hook, which runs after escape
/// analysis and after `ir_prune_unconsumable_snapshots`: hands the verifier the
/// ids of the allocations EA scalar-replaced (`sr_map`'s keys, every round's),
/// so the frame-state lane can tell a virtual-object descriptor slot from a
/// stranded one (`ir_verify::verify_graph_with_scalar_replaced`, round 11
/// wave 18; `r11-irback-release-builds-verify-structure-only`, the `sr_map`
/// hand-off).
///
/// `None` (no map: EA replaced nothing, or precise resume is off) is the EMPTY
/// set, not "unknown". `plan_scalar_replacement` elides an allocation a
/// consultable snapshot names only when a descriptor will exist, which is only
/// when `scalar_deopt_descriptor_available()`, and then the map describes it
/// (`scalar_replacement_map_and_plans` describes every elided object);
/// `ir_prune_unconsumable_snapshots` has dropped every snapshot no deopt can
/// consult, with an attribution at least as precise as the planner's. So at
/// this hook a retained slot naming a removed node that is NOT a key is a
/// defect whichever way the map came out.
pub(crate) fn ir_verify_reject_pre_lower(
    graph: &ir::Graph,
    sr_map: Option<&ir_lower::ScalarReplacementMap>,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
) -> bool {
    let scalar_replaced: std::collections::HashSet<ir::NodeId> = sr_map
        .map(|m| m.objects.keys().copied().collect())
        .unwrap_or_default();
    ir_verify_reject_inner(
        graph,
        "pre-lower",
        Some(&scalar_replaced),
        class_name,
        method_name,
        descriptor,
    )
}

fn ir_verify_reject_inner(
    graph: &ir::Graph,
    phase: &str,
    scalar_replaced: Option<&std::collections::HashSet<ir::NodeId>>,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
) -> bool {
    // `metrics::current_phase` charges this verification run to whichever
    // compilation is innermost on this thread. A thread-local hook rather than
    // a new parameter precisely because this function has three call sites in
    // `try_compile_inner` and the task's constraint is "do not change any
    // signature". It is a no-op (and reads no clock) unless
    // `CRATONVM_JIT_METRICS=1`.
    let _metrics_phase = metrics::current_phase(metrics::Phase::Verify);
    // `for_phase`, not `from_env`: the environment can only ADD lanes, and each
    // pipeline point runs every lane that is known clean there. At
    // `PHASE_POST_OPTIMIZE` that is the frame-state and memory-chain lanes
    // (`ir_optimize` roots snapshots in DCE and splices the chain in DSE); after
    // `apply_ea_to_ir` it is whatever `ir_verify::APPLY_EA_SPLICES_MEMORY_CHAIN`
    // and `ir_verify::APPLY_EA_ROUTES_ALL_SAFEPOINTS` say. Flipping those two
    // constants is what turns the lanes on at `"post-escape-analysis"` and
    // `"pre-lower"` — see this function's callers.
    let opts = ir_verify::VerifyOptions::for_phase(phase);
    let verdict = match scalar_replaced {
        Some(sr) => ir_verify::verify_graph_with_scalar_replaced(graph, phase, opts, sr),
        None => ir_verify::verify_graph(graph, phase, opts),
    };
    match verdict {
        Ok(()) => false,
        Err(b) => {
            bailout::record_bailout(&b);
            // Attribution, not duplication: `record_bailout` above owns the
            // process-wide category counters; this attaches the same bailout to
            // *this* method and *this* phase in the per-compilation report.
            metrics::note_current_bailout(&b, phase);
            if ir_stage_reporting() {
                eprintln!("[ir] verifier rejected {class_name}.{method_name}{descriptor}: {b}");
            }
            true
        }
    }
}

#[cfg(test)]
mod r9_ea_bridge_tests;

#[cfg(test)]
mod field_access_agreement_tests;

#[cfg(test)]
mod r11w2_mid_ea_bridge_tests;

// ── Round 11 wave 7 (lane mid) ───────────────────────────────────────

#[cfg(test)]
mod r11w7_mid_ea_bridge_tests;

// ── Round 11 wave 9 (lane mid): lock elision on real monitor ops ─────

#[cfg(test)]
mod r11w9_mid_ea_bridge_tests;

// ── JIT round 20 wave 12 (lane qLoop, W4L3-6): a fence is a local use ──

#[cfg(test)]
mod r20w12_qloop_fence_local_use_tests;

// ── JIT round 20 wave 12 (lane hFin): finalizable / Reference allocations ──

#[cfg(test)]
mod r20w12_hfin_finalizable_new_tests;

// ── Round 11 wave 10 (lane irstatic): `putstatic` publishes ──────────

#[cfg(test)]
mod r11w10_irstatic_ea_bridge_tests;

/// Round 12 wave 3 (lane iropt2): W2-6, a φ of fitting values fits a narrow
/// array slot.
#[cfg(test)]
mod r12w3_iropt2_narrow_phi_tests;

/// Round 13 wave 3 (lane framestate): chain snapshots (`ir::SpliceScopeChain`,
/// recorded inside a spliced body) and escape analysis.
#[cfg(test)]
mod r13w3_framestate_ea_tests;

/// Round 13 wave 6 (lane chain2): escape analysis and the chain snapshots it
/// must respect (`r13w5-resume-ea-chain-virtuals-producer-patch`).
#[cfg(test)]
mod r13w6_chain2_ea_tests;

#[cfg(test)]
mod r13w8_iropt7_box_hash_tests;

#[cfg(test)]
mod r13w10_iropt8_long_box_hash_tests;

#[cfg(test)]
mod r14w3_calls_string_literal_hash_tests;

include!("ea_ir_bridge/edge_sink.rs");

/// JIT round 21 wave 3 (lane ea, EA21-2): `ir_fold_box_phi_webs`.
/// t1 wave 8, lane EA (`CRATONVM_JIT_EA_ROUND_NULL_COMPARE_FOLD`):
/// `ir_fold_null_compares_of_fresh_allocations_in_ea_round`.
mod box_diamond_fold;
#[cfg(test)]
mod concrete_predicate_frame_tests;
#[cfg(test)]
mod pruned_snapshot_compare_tests;
#[cfg(test)]
mod r16_alloc_edge_sink_tests;
/// JIT round 21 wave 3 (lane ea, EA21-4): `ir_fold_typechecks_of_fresh_allocations`.
#[cfg(test)]
mod r21_ea_fresh_typecheck_fold_tests;
/// JIT round 21 wave 2 (lane ea, EA21-1): `ir_fold_confined_ref_compares`.
#[cfg(test)]
mod r21_ea_ref_compare_fold_bridge_tests;
