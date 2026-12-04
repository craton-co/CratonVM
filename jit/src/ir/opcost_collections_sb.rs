// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! IR-level facts for final-component reference arrays (`Integer[]`,
//! `String[]`) and collection / `StringBuilder` streamlining.

use super::*;

fn checkcast_name_eq(graph: &Graph, node: NodeId, expected: &[u8]) -> bool {
    matches!(
        graph.node_opt(node).map(|n| &n.op),
        Some(&Op::CheckCast { name_ptr, name_len })
            if name_ptr != 0
                && name_len == expected.len()
                // SAFETY: `Op::CheckCast` carries a VM-lifetime constant-pool slice.
                && unsafe { std::slice::from_raw_parts(name_ptr as *const u8, name_len) }
                    == expected
    )
}

impl IrBuilder {
    /// Returns the runtime element class id if `array` is known at compile time
    /// to have a `final` component type (`Integer[]` or `String[]`).
    pub(in crate::ir) fn nullable_exact_elem_class_of_array(
        &self,
        array: NodeId,
        depth: u8,
    ) -> Option<u32> {
        if depth > 4 || array == NO_NODE {
            return None;
        }
        let col = crate::ir_collection_layouts_current();
        let int_arr_cid = col.map_or(0, |c| c.integer_array_class_id);
        let int_cid = col
            .and_then(|c| c.hash_map)
            .map_or(0, |h| h.integer_class_id);
        if int_cid != 0
            && ((int_arr_cid != 0 && self.static_final_exact_class_of(array) == Some(int_arr_cid))
                || checkcast_name_eq(&self.graph, array, b"[Ljava/lang/Integer;")
                || matches!(
                    self.graph.node_opt(array).map(|n| &n.op),
                    Some(&Op::NewArray {
                        element_type: 0,
                        component_class_id,
                    }) if component_class_id == int_cid
                ))
        {
            return Some(int_cid);
        }
        let str_cid = self.string_layout.map_or(0, |s| s.string_class_id);
        if str_cid != 0
            && (checkcast_name_eq(&self.graph, array, b"[Ljava/lang/String;")
                || matches!(
                    self.graph.node_opt(array).map(|n| &n.op),
                    Some(&Op::NewArray {
                        element_type: 0,
                        component_class_id,
                    }) if component_class_id == str_cid
                ))
        {
            return Some(str_cid);
        }
        if let Some(n) = self.graph.node_opt(array) {
            if n.op == Op::Phi && n.inputs.len() > 1 {
                let mut agreed: Option<u32> = None;
                for &inp in &n.inputs[1..] {
                    if inp == NO_NODE || inp == array {
                        continue;
                    }
                    let elem = self.nullable_exact_elem_class_of_array(inp, depth + 1)?;
                    match agreed {
                        None => agreed = Some(elem),
                        Some(prev) if prev != elem => return None,
                        _ => {}
                    }
                }
                return agreed;
            }
        }
        None
    }

    /// Records splice-local load alias facts and element exact-class facts for
    /// `Op::ArrayLoad(MemKind::Ref)`.
    pub(in crate::ir) fn note_aaload_element_facts(&mut self, load: NodeId, array: NodeId) {
        self.note_splice_local_load(load, array);
        if self
            .graph
            .node_opt(load)
            .is_some_and(|n| n.op == Op::ArrayLoad(MemKind::Ref))
        {
            if let Some(elem_cid) = self.nullable_exact_elem_class_of_array(array, 0) {
                self.graph.exact_if_nonnull.insert(load, elem_cid);
            }
        }
    }

    /// Returns `true` when `checkcast` on `obj` to `(name_ptr, name_len)` is
    /// statically satisfied either by a box call or by `exact_if_nonnull`
    /// (e.g. from `Integer[]` or `String[]`).
    pub(in crate::ir) fn box_or_nullable_exact_passes_checkcast(
        &self,
        obj: NodeId,
        name_ptr: usize,
        name_len: usize,
    ) -> bool {
        if self.box_call_passes_checkcast(obj, name_ptr, name_len) {
            return true;
        }
        let Some(target_cid) = crate::typecheck_target_for_site(name_ptr as *const u8) else {
            return false;
        };
        self.exact_if_nonnull_of(obj) == Some(target_cid)
    }
}

/// Propagates `Graph::exact_if_nonnull` through reference `Phi`s and
/// folds `CheckCast`, `ExactClassIs`, and `InstanceOf` nodes on those values.
pub fn propagate_and_fold_nullable_exact_typechecks(graph: &mut Graph) -> usize {
    if graph.exact_if_nonnull.is_empty() {
        return 0;
    }
    let anchors = exception_edge_anchors(graph);
    let mut mem_users: Vec<Vec<(NodeId, usize)>> = vec![Vec::new(); graph.nodes.len()];
    for (u, un) in graph.nodes.iter().enumerate() {
        if un.op == Op::Dead {
            continue;
        }
        for (k, &inp) in un.inputs.iter().enumerate() {
            if is_memory_token_slot(un, k) {
                if let Some(list) = mem_users.get_mut(inp as usize) {
                    list.push((u as NodeId, k));
                }
            }
        }
    }
    let mut folded = 0usize;
    let node_len = graph.nodes.len();
    for id in 0..node_len {
        let nid = id as NodeId;
        let op = graph.nodes[id].op.clone();
        match op {
            Op::ExactClassIs { class_id } => {
                let Some(obj) = graph.nodes[id].input_opt(0) else {
                    continue;
                };
                if exact_if_nonnull_in_graph(graph, obj, 0) == Some(class_id) {
                    let null_ref = graph.add(Op::Const(0), IrType::Ref, vec![], None);
                    graph.nodes[id].op = Op::Cmp(CmpOp::Ne);
                    graph.nodes[id].inputs = vec![obj, null_ref].into();
                    folded += 1;
                }
            }
            Op::CheckCast { name_ptr, .. } if !anchors.contains(&nid) => {
                let (Some(mem), Some(obj)) =
                    (graph.nodes[id].input_opt(1), graph.nodes[id].input_opt(2))
                else {
                    continue;
                };
                let Some(target) = crate::typecheck_target_for_site(name_ptr as *const u8) else {
                    continue;
                };
                if exact_if_nonnull_in_graph(graph, obj, 0) == Some(target) {
                    let token_uses = std::mem::take(&mut mem_users[id]);
                    graph.replace_all_uses(nid, obj);
                    for &(u, k) in &token_uses {
                        graph.set_input(u, k, mem);
                        if let Some(dst) = mem_users.get_mut(mem as usize) {
                            dst.push((u, k));
                        }
                    }
                    graph.kill(nid);
                    folded += 1;
                }
            }
            Op::InstanceOf { name_ptr, .. } if !anchors.contains(&nid) => {
                let (Some(mem), Some(obj)) =
                    (graph.nodes[id].input_opt(1), graph.nodes[id].input_opt(2))
                else {
                    continue;
                };
                let Some(target) = crate::typecheck_target_for_site(name_ptr as *const u8) else {
                    continue;
                };
                if exact_if_nonnull_in_graph(graph, obj, 0) == Some(target) {
                    let bci = graph.nodes[id].bytecode_pc;
                    let token_uses = std::mem::take(&mut mem_users[id]);
                    let null_ref = graph.add(Op::Const(0), IrType::Ref, vec![], None);
                    let cmp = graph.add(
                        Op::Cmp(CmpOp::Ne),
                        IrType::Int,
                        vec![obj, null_ref],
                        bci,
                    );
                    graph.replace_all_uses(nid, cmp);
                    for &(u, k) in &token_uses {
                        graph.set_input(u, k, mem);
                        if let Some(dst) = mem_users.get_mut(mem as usize) {
                            dst.push((u, k));
                        }
                    }
                    graph.kill(nid);
                    folded += 1;
                }
            }
            _ => {}
        }
    }
    folded
}
