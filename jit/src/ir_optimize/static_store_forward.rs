// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Intra-block non-volatile `LoadStatic` forwarding to an earlier
//! `StoreStatic` or `LoadStatic` of the same initialized static field.
//!
//! Collapses coarsened static increment sequences (`LoadStatic -> Add ->
//! StoreStatic`) inside a single block so `eliminate_overwritten_static_stores`
//! and `run_linear_reassoc` reduce them to one load, one add, and one store.

use crate::ir::{
    exception_edge_anchors, is_memory_token_slot, memory_token_slot, Graph, IrType, NodeId, Op,
    NO_NODE,
};

const MAX_MEM_WALK: usize = 64;

fn find_earlier_static_value(
    graph: &Graph,
    load_id: NodeId,
    ctrl: NodeId,
    mut cur: NodeId,
    class_id: u32,
    field_index: u32,
    type_tag: u8,
    load_ty: IrType,
) -> Option<NodeId> {
    for _ in 0..MAX_MEM_WALK {
        if cur == NO_NODE || cur == load_id {
            return None;
        }
        let cn = graph.node_opt(cur)?;
        if cn.op == Op::Dead || cn.input_opt(0) != Some(ctrl) || cn.is_volatile_access() {
            return None;
        }
        match cn.op {
            Op::StoreStatic {
                class_id: c,
                field_index: f,
                type_tag: t,
                is_volatile: false,
            } => {
                if c == class_id && f == field_index {
                    if t == type_tag
                        && matches!(type_tag, b'I' | b'J' | b'F' | b'D' | b'L' | b'[')
                    {
                        let val = cn.input_opt(2)?;
                        if val != NO_NODE
                            && val != load_id
                            && graph
                                .node_opt(val)
                                .is_some_and(|v| v.op != Op::Dead && v.ty == load_ty)
                        {
                            return Some(val);
                        }
                    }
                    return None;
                }
                if graph.direct_static_fields.contains(&(c, f)) {
                    cur = cn.input_opt(1)?;
                } else {
                    return None;
                }
            }
            Op::LoadStatic {
                class_id: c,
                field_index: f,
                type_tag: t,
                is_volatile: false,
            } => {
                if c == class_id && f == field_index {
                    if t == type_tag && cn.ty == load_ty {
                        return Some(cur);
                    }
                    return None;
                }
                if graph.direct_static_fields.contains(&(c, f)) {
                    cur = cn.input_opt(1)?;
                } else {
                    return None;
                }
            }
            Op::Load(_)
            | Op::ArrayLoad(_)
            | Op::ArrayLength
            | Op::StrCharDecode
            | Op::CheckCast { .. }
            | Op::Store(_)
            | Op::ArrayStore(_)
            | Op::ByteArrayCopy => {
                let slot = memory_token_slot(cn)?;
                cur = cn.input_opt(slot)?;
            }
            _ => return None,
        }
    }
    None
}

/// Forward non-volatile direct `LoadStatic` nodes to an earlier same-block
/// `StoreStatic` value or `LoadStatic` on the memory chain, splicing their
/// memory token users back to `load.inputs[1]`.
pub(in crate::ir_optimize) fn forward_intra_block_static_loads(graph: &mut Graph) -> bool {
    if graph.direct_static_fields.is_empty() {
        return false;
    }
    let anchors = exception_edge_anchors(graph);
    let mut changed = false;
    for idx in 0..graph.nodes.len() {
        // Cast: arena index is a `NodeId`.
        let load_id = idx as NodeId;
        if anchors.contains(&load_id) {
            continue;
        }
        let (class_id, field_index, type_tag, load_ty, ctrl, mem_in) = {
            let n = &graph.nodes[idx];
            let Op::LoadStatic {
                class_id,
                field_index,
                type_tag,
                is_volatile: false,
            } = n.op
            else {
                continue;
            };
            if n.inputs.len() < 2
                || !graph
                    .direct_static_fields
                    .contains(&(class_id, field_index))
            {
                continue;
            }
            let ctrl = n.inputs[0];
            let mem_in = n.inputs[1];
            if ctrl == NO_NODE || mem_in == NO_NODE {
                continue;
            }
            (class_id, field_index, type_tag, n.ty, ctrl, mem_in)
        };
        let Some(replacement) = find_earlier_static_value(
            graph,
            load_id,
            ctrl,
            mem_in,
            class_id,
            field_index,
            type_tag,
            load_ty,
        ) else {
            continue;
        };

        let mut mem_users: Vec<(NodeId, usize)> = Vec::new();
        for (u, un) in graph.nodes.iter().enumerate() {
            if un.op == Op::Dead {
                continue;
            }
            for (k, &inp) in un.inputs.iter().enumerate() {
                if inp == load_id && is_memory_token_slot(un, k) {
                    // Cast: arena index is a `NodeId`.
                    mem_users.push((u as NodeId, k));
                }
            }
        }

        graph.replace_all_uses(load_id, replacement);
        for (u, k) in mem_users {
            graph.set_input(u, k, mem_in);
        }
        if graph.users_of(load_id).is_empty() && graph.safepoint_users_of(load_id).is_empty() {
            graph.kill(load_id);
        }
        changed = true;
    }
    changed
}
