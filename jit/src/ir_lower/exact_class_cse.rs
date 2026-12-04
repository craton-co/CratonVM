// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Lowering-side exact-class CSE and plain-compact layout provenance helpers.

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// True when standalone `Op::ExactClassIs` at `id` needs no emission because
    /// it was fused into a branch/guard or every live graph user is an elided
    /// `Op::Guard` and no reachable safepoint names it.
    pub(in crate::ir_lower) fn skip_exact_class_is(&self, id: NodeId) -> bool {
        if self.fused_cmp.get(id as usize).copied().unwrap_or(false) {
            return true;
        }
        let named = if self.elide_unnamed_homes_on {
            self.deopt_named_reachable
                .get(id as usize)
                .copied()
                .unwrap_or(true)
        } else {
            self.deopt_named.get(id as usize).copied().unwrap_or(true)
        };
        if named {
            return false;
        }
        self.graph.nodes.iter().enumerate().all(|(uid, u)| {
            if u.op == Op::Dead || !u.inputs.contains(&id) {
                return true;
            }
            let uid = uid as NodeId;
            matches!(u.op, Op::Guard { .. })
                && self.check_elision.guard_elided(uid)
                && !self.implicit_throw_plans.contains_key(&uid)
        })
    }

    /// True when `class_id` is a registered compact plain class in a single
    /// compact-ref-fields domain, so every live instance carries
    /// `GC_FLAG_COMPACT`.
    pub(in crate::ir_lower) fn exact_class_is_plain_compact(&self, _class_id: u32) -> bool {
        // Class-level layout eligibility never proves per-instance GC_FLAG_COMPACT:
        // native/synthetic allocators (e.g. create_method_object, ModuleDescriptor)
        // can allocate legacy 16-byte-cell instances without GC_FLAG_COMPACT even
        // when the class has a compact layout.
        false
    }

    /// True when `base` has a dominating exact-class proof (or is proven non-null
    /// with `exact_if_nonnull` provenance) whose class is a registered plain
    /// compact class in the active layout domain.
    pub(in crate::ir_lower) fn dominating_exact_class_is_plain_compact(&self, base: NodeId) -> bool {
        if let Some(cid) = self
            .field_proof_block()
            .and_then(|b| self.dominating_exact_class(base, b))
        {
            return self.exact_class_is_plain_compact(cid);
        }
        let non_null = self
            .cur_def
            .is_some_and(|def| self.check_elision.null_elided(def))
            || self.receiver_already_non_null(base)
            || self.block_guard_proves_non_null(base)
            || self
                .field_proof_block()
                .is_some_and(|b| self.dominating_instanceof_proves_non_null(base, b));
        if non_null {
            let canon = self.field_proof_canon(base);
            if let Some(cid) = crate::ir::exact_if_nonnull_in_graph(self.graph, base, 0)
                .or_else(|| crate::ir::exact_if_nonnull_in_graph(self.graph, canon, 0))
            {
                return self.exact_class_is_plain_compact(cid);
            }
        }
        false
    }

    /// Resolve the compact field row `(offset, is_ref, type_tag)` for a synthetic
    /// `Op::Store` at a `Graph::synthetic_field_access_pcs` pc from either
    /// `Graph::field_rows` or `Graph::field_row_pcs`.
    pub(in crate::ir_lower) fn resolve_store_compact_row(
        &self,
        id: NodeId,
        is_ref: bool,
    ) -> Option<(u32, bool, u8)> {
        self.graph
            .field_rows
            .get(&id)
            .copied()
            .filter(|&(_, r, _)| r == is_ref)
            .or_else(|| {
                let src = *self.graph.field_row_pcs.get(&id)?;
                if self.graph.synthetic_field_access_pcs.contains(&src) {
                    return None;
                }
                self.compact_fields.get(&(src, is_ref)).copied()
            })
    }

    /// Exact class implied by a non-null `Cmp` condition on a value with
    /// `exact_if_nonnull` provenance (`Cmp(Ne, obj, null)` or `Cmp(Eq, obj,
    /// null)` when `want_true == false`).
    pub(in crate::ir_lower) fn exact_class_from_nonnull_cmp(
        &self,
        cond: &Node,
        want_true: bool,
    ) -> Option<(NodeId, u32)> {
        let Op::Cmp(op) = cond.op else {
            return None;
        };
        if cond.inputs.len() != 2 {
            return None;
        }
        let proves_ne = match op {
            CmpOp::Ne => want_true,
            CmpOp::Eq => !want_true,
            _ => return None,
        };
        if !proves_ne {
            return None;
        }
        let is_null = |id: NodeId| {
            self.graph
                .nodes
                .get(id as usize)
                .is_some_and(|n| n.op == Op::Const(0) && n.ty == IrType::Ref)
        };
        let obj = if is_null(cond.inputs[1]) {
            cond.inputs[0]
        } else if is_null(cond.inputs[0]) {
            cond.inputs[1]
        } else {
            return None;
        };
        let cid = crate::ir::exact_if_nonnull_in_graph(self.graph, obj, 0)?;
        Some((obj, cid))
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "exact_class_cse_tests.rs"]
mod exact_class_cse_tests;
