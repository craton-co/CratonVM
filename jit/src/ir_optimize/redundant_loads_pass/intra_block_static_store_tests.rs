// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn eight_coarsened_load_add1_store_static_collapse_to_single_load_add8_store() {
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.direct_static_fields = vec![(9, 0)];

    let mut mem = mem0;
    for step in 0..8usize {
        let ld = g.add(
            Op::LoadStatic {
                class_id: 9,
                field_index: 0,
                type_tag: b'I',
                is_volatile: false,
            },
            IrType::Int,
            vec![ctrl, mem],
            Some(10 + step),
        );
        let sum = g.add(Op::Add, IrType::Int, vec![ld, one], Some(10 + step));
        mem = g.add(
            Op::StoreStatic {
                class_id: 9,
                field_index: 0,
                type_tag: b'I',
                is_volatile: false,
            },
            IrType::Memory,
            vec![ctrl, ld, sum],
            Some(10 + step),
        );
    }
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(99));

    assert!(forward_intra_block_static_stores(&mut g));
    super::scalar_cleanup(&mut g);
    super::run_linear_reassoc(&mut g);

    let loads: Vec<NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.op, Op::LoadStatic { .. }))
        .map(|(i, _)| i as NodeId)
        .collect();
    let stores: Vec<NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| matches!(n.op, Op::StoreStatic { .. }))
        .map(|(i, _)| i as NodeId)
        .collect();
    assert_eq!(loads.len(), 1, "expected 1 LoadStatic after collapse: {loads:?}");
    assert_eq!(stores.len(), 1, "expected 1 StoreStatic after collapse: {stores:?}");

    let st_val = g.nodes[stores[0] as usize].inputs[2];
    assert_eq!(g.nodes[st_val as usize].op, Op::Add);
    let rhs_const = g.nodes[st_val as usize]
        .inputs
        .iter()
        .filter_map(|&inp| match g.nodes[inp as usize].op {
            Op::Const(v) => Some(v),
            _ => None,
        })
        .next();
    assert_eq!(rhs_const, Some(8), "8x Add(1) must reassociate to Add(8)");
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("collapsed static store chain must verify");
}

/// A base tested against two exact classes (a bimorphic splice's receiver
/// checks) licenses no late read-hoist: the read's offset is right for one of
/// them only (`CompositeByteBuf.getBytes`, buffer surefire SIGSEGV). One class,
/// however often it is tested, still does.
#[test]
fn a_base_tested_against_two_exact_classes_is_typed_ambiguously() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let pre = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let base = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let is_a = g.add(Op::ExactClassIs { class_id: 1797 }, IrType::Int, vec![base], None);
    g.add(Op::Guard { bci: 4 }, IrType::Void, vec![pre, is_a], Some(4));
    let again = g.add(Op::ExactClassIs { class_id: 1797 }, IrType::Int, vec![base], None);
    g.add(Op::Guard { bci: 6 }, IrType::Void, vec![pre, again], Some(6));
    assert!(!base_typed_ambiguously(&g, base));
    let is_b = g.add(Op::ExactClassIs { class_id: 1716 }, IrType::Int, vec![base], None);
    g.add(Op::Guard { bci: 9 }, IrType::Void, vec![pre, is_b], Some(9));
    assert!(base_typed_ambiguously(&g, base));
}
