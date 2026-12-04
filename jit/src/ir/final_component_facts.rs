// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Inference of `exact_if_nonnull` facts for `FinalClass[]` element loads.
//!
//! A `FinalClass[]` array (where `FinalClass` is `final`, non-interface,
//! non-array) can only hold `null` or instances of exact class `FinalClass`.
//! Tracking this without marking elements non-null lets callers, typechecks,
//! and collection intrinsics replace full class-word checks with null-only checks.

use super::*;

impl IrBuilder {
    /// Cached query for whether `array_cid` is `[L<FinalClass>;`.
    pub(in crate::ir) fn final_component_of_array_class(&mut self, array_cid: u32) -> Option<u32> {
        if array_cid == 0 {
            return None;
        }
        if let Some(&cached) = self.final_component_arrays.get(&array_cid) {
            return cached;
        }
        let ans = self
            .vh_fresh_helpers
            .as_ref()
            .and_then(|h| crate::ir_lower::typecheck_final_array_component(h, array_cid));
        self.final_component_arrays.insert(array_cid, ans);
        ans
    }

    /// Cached query for whether `class_id` is a `final`, non-interface, non-array class.
    pub(in crate::ir) fn class_is_final_instance(&mut self, class_id: u32) -> bool {
        if class_id == 0 {
            return false;
        }
        if let Some(&cached) = self.final_component_classes.get(&class_id) {
            return cached;
        }
        let ans = self
            .vh_fresh_helpers
            .as_ref()
            .is_some_and(|h| crate::ir_lower::typecheck_class_is_final_instance(h, class_id));
        self.final_component_classes.insert(class_id, ans);
        ans
    }

    /// Infer the `final` component class of `array` if `array` is known to be a
    /// `FinalClass[]` (from `anewarray`, `static_final_exact_classes`, or
    /// `const_ref_meta`, looking through `CheckCast` / uniform `Phi`).
    fn final_array_component_of(&mut self, array: NodeId, depth: u8) -> Option<u32> {
        if array == NO_NODE || depth > 4 {
            return None;
        }
        let op = self.graph.nodes.get(array as usize)?.op.clone();
        match op {
            Op::NewArray {
                element_type: 0,
                component_class_id,
            } => self
                .class_is_final_instance(component_class_id)
                .then_some(component_class_id),
            Op::LoadStatic { .. } | Op::IndyRootRef { .. } => {
                let arr_cid = self.static_final_exact_class_of(array)?;
                self.final_component_of_array_class(arr_cid)
            }
            Op::CheckCast { name_ptr, .. } if name_ptr != 0 => {
                let target_cid = crate::typecheck_target_for_site(name_ptr as *const u8)?;
                self.final_component_of_array_class(target_cid)
            }
            Op::Phi => {
                let inputs: Vec<NodeId> = self
                    .graph
                    .nodes
                    .get(array as usize)?
                    .inputs
                    .iter()
                    .skip(1)
                    .copied()
                    .collect();
                let mut found: Option<u32> = None;
                for inp in inputs {
                    if inp == array {
                        continue;
                    }
                    let cid = self.final_array_component_of(inp, depth + 1)?;
                    match found {
                        None => found = Some(cid),
                        Some(prev) if prev == cid => {}
                        Some(_) => return None,
                    }
                }
                found
            }
            _ => None,
        }
    }

    /// Record `exact_if_nonnull` for `load` (`Op::ArrayLoad(MemKind::Ref)`) when
    /// `array` is a `FinalClass[]`.
    pub(in crate::ir) fn note_array_load_exact_if_nonnull(&mut self, load: NodeId, array: NodeId) {
        if let Some(cid) = self.final_array_component_of(array, 0) {
            self.graph.exact_if_nonnull.insert(load, cid);
        }
    }

    /// Resolve a field's declared `final` non-interface, non-array reference
    /// type (`L<FinalClass>;`) from `(decl_class_id, field_index, is_static)`.
    pub(in crate::ir) fn field_final_class_of(
        &self,
        decl_class_id: u32,
        field_index: u32,
        is_static: bool,
    ) -> Option<u32> {
        if decl_class_id == 0 || field_index >= 0x4000 {
            return None;
        }
        let helpers = self.vh_fresh_helpers.as_ref()?;
        let tag_bit: u16 = if is_static { 0x4000 } else { 0x8000 };
        let ans = crate::ir_lower::vh_const_ask(
            helpers,
            crate::ir_lower::vh_const_query(
                crate::ir_lower::WELL_KNOWN_TYPECHECK_FINAL_CLASS_TAG,
                decl_class_id,
                tag_bit | (field_index as u16),
            ),
        );
        u32::try_from(ans)
            .ok()
            .and_then(|a| a.checked_sub(1))
            .filter(|&cid| cid != 0)
    }

    /// Record declaring class and (for reference loads) declared `final` type
    /// `exact_if_nonnull` for `getfield` (`Op::Load`).
    pub(in crate::ir) fn note_field_decl_and_exact_class(
        &mut self,
        pc: usize,
        load: NodeId,
        mem_kind: MemKind,
        field_index: usize,
    ) {
        self.note_field_decl_class(pc, load);
        if mem_kind != MemKind::Ref {
            return;
        }
        let Ok(fidx) = u32::try_from(field_index) else {
            return;
        };
        if let Some(&decl) = self.graph.field_decl_class.get(&load) {
            if let Some(cid) = self.field_final_class_of(decl, fidx, false) {
                self.graph.exact_if_nonnull.insert(load, cid);
            }
        }
    }

    /// Record declared `final` type `exact_if_nonnull` on a `getstatic` node.
    pub(in crate::ir) fn note_static_load_exact_if_nonnull(
        &mut self,
        load: NodeId,
        class_id: u32,
        field_index: u32,
    ) {
        if let Some(cid) = self.field_final_class_of(class_id, field_index, true) {
            self.graph.exact_if_nonnull.insert(load, cid);
        }
    }

    /// Emit folded `static final` value with `bytecode_pc` preserved on
    /// `IndyRootRef` and declared `final` type `exact_if_nonnull` recorded.
    pub(in crate::ir) fn try_emit_static_final_fold_at(
        &mut self,
        pc: usize,
        class_id: u32,
        field_index: u32,
        type_tag: u8,
    ) -> Option<NodeId> {
        let v = self.try_emit_static_final_fold(class_id, field_index, type_tag)?;
        if let Some(nd) = self.graph.nodes.get_mut(v as usize) {
            if nd.bytecode_pc.is_none() && matches!(nd.op, Op::IndyRootRef { .. }) {
                nd.bytecode_pc = Some(pc);
            }
        }
        if matches!(type_tag, b'L' | b'[') {
            self.note_static_load_exact_if_nonnull(v, class_id, field_index);
        }
        Some(v)
    }

    /// Record `exact_if_nonnull` (when `ty == IrType::Ref`) and memoize static load.
    pub(in crate::ir) fn record_static_load_and_exact_class(
        &mut self,
        class_id: u32,
        field_index: u32,
        ty: IrType,
        load: NodeId,
        is_volatile: bool,
    ) {
        if ty == IrType::Ref {
            self.note_static_load_exact_if_nonnull(load, class_id, field_index);
        }
        self.static_load_memo_record(class_id, field_index, load, is_volatile);
    }

    /// Return `Some(class_id)` if `node` is proven to have exact class
    /// `class_id` whenever non-null (`Graph::exact_if_nonnull`, looking through
    /// uniform `Phi`s and `CheckCast`s).
    pub(in crate::ir) fn exact_if_nonnull_of(&self, node: NodeId) -> Option<u32> {
        exact_if_nonnull_in_graph(&self.graph, node, 0)
    }
}

/// Pure graph query for `exact_if_nonnull` (through uniform `Op::Phi` cycles).
pub(crate) fn exact_if_nonnull_in_graph(graph: &Graph, node: NodeId, depth: u8) -> Option<u32> {
    let mut visited = [NO_NODE; 8];
    exact_if_nonnull_rec(graph, node, depth, &mut visited, 0)
}

fn exact_if_nonnull_rec(
    graph: &Graph,
    node: NodeId,
    depth: u8,
    visited: &mut [NodeId; 8],
    vis_len: usize,
) -> Option<u32> {
    if node == NO_NODE || depth > 4 || vis_len >= visited.len() {
        return None;
    }
    if let Some(&cid) = graph.exact_if_nonnull.get(&node) {
        return Some(cid);
    }
    let n = graph.nodes.get(node as usize)?;
    if n.op == Op::Phi {
        if visited[..vis_len].contains(&node) {
            return None;
        }
        visited[vis_len] = node;
        let next_len = vis_len + 1;
        let mut found: Option<u32> = None;
        for &inp in n.inputs.iter().skip(1) {
            if inp == node || visited[..next_len].contains(&inp) {
                continue;
            }
            let cid = exact_if_nonnull_rec(graph, inp, depth + 1, visited, next_len)?;
            match found {
                None => found = Some(cid),
                Some(prev) if prev == cid => {}
                Some(_) => return None,
            }
        }
        return found;
    }
    None
}
