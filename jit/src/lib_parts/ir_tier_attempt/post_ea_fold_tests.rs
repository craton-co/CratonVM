// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn post_ea_fold_folds_newarray_length_cmp_and_true_guard_respecting_pins() {
    let mut g = ir::Graph::empty(16);
    let start = g.add(ir::Op::Start, ir::IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(ir::Op::Proj(0), ir::IrType::Control, vec![start], None);
    let mem = g.add(ir::Op::Proj(1), ir::IrType::Memory, vec![start], None);
    let cap = g.add(ir::Op::Const(16), ir::IrType::Int, vec![], None);
    let idx = g.add(ir::Op::Const(4), ir::IrType::Int, vec![], None);
    let arr = g.add(
        ir::Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        ir::IrType::Ref,
        vec![ctrl, mem, cap],
        Some(1),
    );
    let len = g.add(
        ir::Op::ArrayLength,
        ir::IrType::Int,
        vec![ctrl, arr, arr],
        Some(2),
    );
    let cmp = g.add(ir::Op::Cmp(ir::CmpOp::Lt), ir::IrType::Int, vec![idx, len], Some(3));
    let guard = g.add(
        ir::Op::Guard { bci: 3 },
        ir::IrType::Void,
        vec![ctrl, cmp],
        Some(3),
    );
    let pinned_cmp =
        g.add(ir::Op::Cmp(ir::CmpOp::Eq), ir::IrType::Int, vec![cap, cap], Some(4));
    g.exit = g.add(
        ir::Op::Return,
        ir::IrType::Void,
        vec![ctrl, pinned_cmp],
        Some(5),
    );

    let mut pinned = std::collections::HashSet::new();
    pinned.insert(pinned_cmp);

    let folded = fold_post_ea_constants_and_guards(&mut g, &pinned);
    assert_eq!(folded, 3, "len + cmp + true guard must all fold");
    assert_eq!(g.nodes[len as usize].op, ir::Op::Dead);
    assert_eq!(g.nodes[cmp as usize].op, ir::Op::Dead);
    assert_eq!(g.nodes[guard as usize].op, ir::Op::Dead);
    assert!(matches!(g.nodes[pinned_cmp as usize].op, ir::Op::Cmp(ir::CmpOp::Eq)));
}
