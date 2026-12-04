// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{IrBuilder, IrInlineSite, IrInlineTables, IrType, Op};

#[test]
fn bounds_catch_leaf_plan_matches_is_alpha_shape() {
    // static boolean isAlpha(int c):
    //   0: getstatic #2 (IS_ALPHA: [Z)
    //   3: iload_0
    //   4: baload
    //   5: ireturn
    //   6: astore_1
    //   7: iconst_0
    //   8: ireturn
    let code = [0xb2, 0x00, 0x02, 0x1a, 0x33, 0xac, 0x4c, 0x03, 0xac];
    let plan = bounds_catch_leaf_plan(&code, code.len(), 0, 6, 6);
    assert_eq!(
        plan,
        Some(BoundsCatchLeafPlan {
            load_pc: 4,
            fallback_const: 0,
        })
    );

    // Also when javac ends try_end right after baload (end_pc = 5).
    let plan2 = bounds_catch_leaf_plan(&code, code.len(), 0, 5, 6);
    assert_eq!(plan2, plan);
}

#[test]
fn bounds_catch_leaf_plan_matches_bipush_sipush_pop_and_astore_n() {
    // aload_0; iload_1; iaload; ireturn | pop; bipush -1; ireturn
    let code_bipush = [0x2a, 0x1b, 0x2e, 0xac, 0x57, 0x10, 0xff, 0xac];
    assert_eq!(
        bounds_catch_leaf_plan(&code_bipush, code_bipush.len(), 0, 4, 4),
        Some(BoundsCatchLeafPlan {
            load_pc: 2,
            fallback_const: -1,
        })
    );

    // aload_0; iload_1; aaload; areturn | astore 4; aconst_null; areturn
    let code_ref = [0x2a, 0x1b, 0x32, 0xb0, 0x3a, 0x04, 0x01, 0xb0];
    assert_eq!(
        bounds_catch_leaf_plan(&code_ref, code_ref.len(), 0, 4, 4),
        Some(BoundsCatchLeafPlan {
            load_pc: 2,
            fallback_const: 0,
        })
    );
}

#[test]
fn bounds_catch_leaf_plan_rejects_store_invoke_and_non_const_handler() {
    // try contains istore_2 (0x3d)
    let with_store = [0x2a, 0x1b, 0x3d, 0x1c, 0x2e, 0xac, 0x4c, 0x03, 0xac];
    assert_eq!(
        bounds_catch_leaf_plan(&with_store, with_store.len(), 0, 6, 6),
        None
    );

    // try contains invokestatic (0xb8)
    let with_invoke = [0xb8, 0x00, 0x01, 0x1a, 0x2e, 0xac, 0x4c, 0x03, 0xac];
    assert_eq!(
        bounds_catch_leaf_plan(&with_invoke, with_invoke.len(), 0, 6, 6),
        None
    );

    // handler returns a local (iload_0) instead of a constant
    let non_const_handler = [0x2a, 0x1b, 0x2e, 0xac, 0x4c, 0x1a, 0xac];
    assert_eq!(
        bounds_catch_leaf_plan(&non_const_handler, non_const_handler.len(), 0, 4, 4),
        None
    );
}

#[test]
fn bounds_catch_leaf_spliced_ir_lowering_emits_branching_fallback_without_throw() {
    // Caller: aload_0; iload_1; invokestatic #1; ireturn
    // Callee (base=7): aload_0; iload_1; baload; ireturn | astore_2; iconst_0; ireturn
    let caller = [0x2a, 0x1b, 0xb8, 0x00, 0x01, 0xac];
    let callee = [0x2a, 0x1b, 0x33, 0xac, 0x4d, 0x03, 0xac];
    let mut combined = caller.to_vec();
    let base = combined.len();
    combined.extend_from_slice(&callee);

    let mut tables = IrInlineTables::default();
    tables.sites.insert(
        2,
        IrInlineSite {
            base,
            code_len: callee.len(),
            num_args: 2,
            max_locals: 3,
            arg_local_slots: vec![0, 1],
            returns_value: true,
            receiver_is_arg0: false,
            method_key: "HttpParser.isAlpha:([ZI)Z".to_string(),
            class_id: 1,
        },
    );
    // load_pc = 2 inside callee -> combined pc = base + 2
    tables.bounds_catch_leaf_loads.insert(base + 2, 0);

    let mut b = IrBuilder::new(2, 2);
    b.apply_inline_tables(tables);
    let g = b.build(&combined, caller.len()).expect("IR build");

    assert!(g.nodes.iter().any(|n| n.op == Op::ArrayLength));
    assert!(g.nodes.iter().any(|n| n.op == Op::ArrayLoad(crate::ir::MemKind::Byte)));
    assert_eq!(g.nodes.iter().filter(|n| n.op == Op::If).count(), 2);
    assert!(g.nodes.iter().any(|n| n.op == Op::Phi && n.ty == IrType::Int));
    assert!(!g.nodes.iter().any(|n| matches!(n.op, Op::Throw)));

    let sched = crate::ir_schedule::schedule(&g);
    let checks = crate::ir_check_elim::analyze(&g, &sched);
    let load_id = g
        .nodes
        .iter()
        .position(|n| n.op == Op::ArrayLoad(crate::ir::MemKind::Byte))
        .unwrap() as u32;
    assert!(checks.null_elided(load_id));
    assert!(checks.bounds_elided(load_id));
}
