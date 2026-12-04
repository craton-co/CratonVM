// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{Graph, IrType, MemKind, NodeId, Op};
use crate::ir::{exception_edge_anchors, is_memory_token_slot};

/// Expose known-width, non-escaping `Character.toChars` results to ordinary
/// array scalar replacement, including its deoptimization recipes.
///
/// # Safety
///
/// Each live call's info pointer belongs to the current compilation.
pub(crate) unsafe fn expose_local_arrays(
    graph: &mut Graph,
    resolved_static: impl Fn(usize) -> bool,
) -> Vec<NodeId> {
    let calls: Vec<_> = graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(id, node)| {
            let Op::Call { info_ptr } = node.op else {
                return None;
            };
            if info_ptr == 0 || node.ty != IrType::Ref || node.inputs.len() != 3 {
                return None;
            }
            // SAFETY: non-zero `info_ptr` on an IR `Call` node points to a live `JitInvokeInfo` for this compile.
            let info = unsafe { &*(info_ptr as *const crate::JitInvokeInfo) };
            if (
                info.class_name,
                info.method_name,
                info.descriptor,
                info.invoke_kind,
            ) != ("java/lang/Character", "toChars", "(I)[C", 3)
            {
                return None;
            }
            let pc = node.bytecode_pc?;
            resolved_static(pc).then_some((id as NodeId, pc, node.inputs[2]))
        })
        .collect();
    if calls.is_empty() {
        return Vec::new();
    }
    let anchors = exception_edge_anchors(graph);
    let ranges = crate::range_analysis::analyze_graph(graph);
    let mut exposed = Vec::new();
    for (id, pc, cp) in calls {
        let range = ranges.of(cp);
        let width = match (range.lo(), range.hi()) {
            (Some(lo), Some(hi)) if lo >= 0 && hi <= 0xffff => 1,
            (Some(lo), Some(hi)) if lo >= 0x10000 && hi <= 0x10ffff => 2,
            _ => continue,
        };
        let users = graph.users_of(id);
        if anchors.contains(&id)
            || users.is_empty()
            || !users.iter().all(|&user| {
                let node = &graph.nodes[user as usize];
                node.inputs.iter().enumerate().all(|(slot, &input)| {
                    if input != id || is_memory_token_slot(node, slot) {
                        return true;
                    }
                    if slot != 2 || anchors.contains(&user) {
                        return false;
                    }
                    match node.op {
                        Op::ArrayLength => true,
                        Op::ArrayLoad(MemKind::Char) => node
                            .inputs
                            .get(3)
                            .and_then(|&index| graph.node_opt(index))
                            .is_some_and(
                                |index| matches!(index.op, Op::Const(i) if (0..width).contains(&i)),
                            ),
                        _ => false,
                    }
                })
            })
        {
            continue;
        }

        let ctrl = graph.nodes[id as usize].inputs[0];
        let mem = graph.nodes[id as usize].inputs[1];
        let len = int_const(graph, width);
        graph.nodes[id as usize].op = Op::NewArray {
            element_type: 5,
            component_class_id: 0,
        };
        graph.set_input(id, 2, len);
        for idx in 0..graph.safepoints.len() {
            if graph.safepoints[idx].post_call_of == id {
                graph.safepoints[idx].post_call_of = crate::ir::NO_NODE;
                graph.safepoints[idx].post_call_only = false;
            }
        }
        let zero = int_const(graph, 0);
        let char_mask = int_const(graph, 0xffff);
        let memory = if width == 1 {
            let value = graph.add(Op::And, IrType::Int, vec![cp, char_mask], Some(pc));
            store_char(graph, ctrl, mem, id, zero, value, pc)
        } else {
            let shift = int_const(graph, 10);
            let mask = int_const(graph, 0x3ff);
            let high_bias = int_const(graph, 0xd7c0);
            let low_bias = int_const(graph, 0xdc00);
            let high = graph.add(Op::UShr, IrType::Int, vec![cp, shift], Some(pc));
            let low = graph.add(Op::And, IrType::Int, vec![cp, mask], Some(pc));
            let high = graph.add(Op::Add, IrType::Int, vec![high, high_bias], Some(pc));
            let low = graph.add(Op::Add, IrType::Int, vec![low, low_bias], Some(pc));
            let high = graph.add(Op::And, IrType::Int, vec![high, char_mask], Some(pc));
            let low = graph.add(Op::And, IrType::Int, vec![low, char_mask], Some(pc));
            let one = int_const(graph, 1);
            let memory = store_char(graph, ctrl, mem, id, zero, high, pc);
            store_char(graph, ctrl, memory, id, one, low, pc)
        };
        for user in users {
            let node = &graph.nodes[user as usize];
            for slot in 0..node.inputs.len() {
                let node = &graph.nodes[user as usize];
                if node.inputs[slot] == id && is_memory_token_slot(node, slot) {
                    graph.set_input(user, slot, memory);
                }
            }
        }
        exposed.push(id);
    }
    exposed
}

fn int_const(graph: &mut Graph, value: i64) -> NodeId {
    graph.add(Op::Const(value), IrType::Int, vec![], None)
}

fn store_char(
    graph: &mut Graph,
    ctrl: NodeId,
    mem: NodeId,
    array: NodeId,
    index: NodeId,
    value: NodeId,
    pc: usize,
) -> NodeId {
    graph.add(
        Op::ArrayStore(MemKind::Char),
        IrType::Memory,
        vec![ctrl, mem, array, index, value],
        Some(pc),
    )
}

#[cfg(test)]
mod tests;
