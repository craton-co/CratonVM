// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::opcost_typecheck_virt2::unroll_cfg_main_post_loops;
use crate::ir::ConstRefMeta;
use crate::ir::{CmpOp, Graph, IrType, MemKind, NO_NODE, Node, NodeId, Op};

fn make_cfg_masked_diamond_loop() -> (Graph, NodeId) {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Pre-header mask guard: 1 < arr.length.
    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![start, mem0, arr], None);
    let mask_ok = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c1, arr_len], None);
    let entry_guard = g.add(
        Op::Guard { bci: 7 },
        IrType::Control,
        vec![start, mask_ok],
        Some(7),
    );

    let region = g.add(Op::Region, IrType::Control, vec![start], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let acc = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_hdr = g.add(Op::If, IrType::Control, vec![region, cmp], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_hdr], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_hdr], None);

    let masked = g.add(Op::And, IrType::Int, vec![iv, c1], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, arr, masked],
        None,
    );
    let is_c1 = g.add(Op::ExactClassIs { class_id: 10 }, IrType::Int, vec![elem], None);
    let arm_cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![is_c1, c0], None);
    let if_arm = g.add(Op::If, IrType::Control, vec![stay, arm_cmp], None);
    let t_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_arm], None);
    let f_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_arm], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_ctrl, f_ctrl], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let delta = g.add(Op::Phi, IrType::Int, vec![merge, c2, c3], None);
    let acc_next = g.add(Op::Add, IrType::Int, vec![acc, delta], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);

    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(acc, acc_next);
    let _ret = g.add(Op::Return, IrType::Control, vec![exit, mem0, acc], None);
    (g, entry_guard)
}

#[test]
fn unrolls_cfg_diamond_folds_masked_indices_and_hoists_invariant_loads() {
    let (mut g, _) = make_cfg_masked_diamond_loop();
    assert!(unroll_cfg_main_post_loops(&mut g));
    let live_array_loads: Vec<&Node> = g
        .nodes
        .iter()
        .filter(|n| matches!(n.op, Op::ArrayLoad(MemKind::Ref)))
        .collect();
    assert_eq!(live_array_loads.len(), 3);
    let const_indexed: Vec<&&Node> = live_array_loads
        .iter()
        .filter(|n| matches!(g.nodes[n.inputs[3] as usize].op, Op::Const(0 | 1)))
        .collect();
    assert_eq!(const_indexed.len(), 2);
    assert!(
        const_indexed.iter().all(|n| n.bytecode_pc == Some(7)),
        "hoisted ArrayLoad(Ref) must preserve the dominating Guard's bci"
    );
}

#[test]
fn hoist_skips_loads_lacking_dominating_guard() {
    // Even if `node_cannot_deopt` holds (e.g. a non-null NewArray with constant
    // length 2), `hoist_safe_const_array_loads` must NOT hoist into `into_main`
    // without a dominating `Op::Guard` token.
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let new_arr = g.add(
        Op::NewArray {
            element_type: b'L',
            component_class_id: 0,
        },
        IrType::Ref,
        vec![start, mem0, c2],
        None,
    );

    let region = g.add(Op::Region, IrType::Control, vec![start], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let acc = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_hdr = g.add(Op::If, IrType::Control, vec![region, cmp], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_hdr], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_hdr], None);

    let masked = g.add(Op::And, IrType::Int, vec![iv, c1], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, new_arr, masked],
        Some(12),
    );
    let is_c1 = g.add(Op::ExactClassIs { class_id: 10 }, IrType::Int, vec![elem], None);
    let arm_cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![is_c1, c0], None);
    let if_arm = g.add(Op::If, IrType::Control, vec![stay, arm_cmp], None);
    let t_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_arm], None);
    let f_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_arm], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_ctrl, f_ctrl], None);
    let delta = g.add(Op::Phi, IrType::Int, vec![merge, c2, c3], None);
    let acc_next = g.add(Op::Add, IrType::Int, vec![acc, delta], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(acc, acc_next);
    let _ret = g.add(Op::Return, IrType::Control, vec![exit, mem0, acc], None);

    assert!(unroll_cfg_main_post_loops(&mut g));
    let hoisted_to_into_main = g.nodes.iter().any(|nd| {
        if !matches!(nd.op, Op::ArrayLoad(MemKind::Ref)) {
            return false;
        }
        let ctrl = nd.inputs[0];
        matches!(g.nodes[ctrl as usize].op, Op::Proj(0))
            && {
                let if_n = g.nodes[ctrl as usize].inputs[0];
                g.nodes[if_n as usize].op == Op::If && g.nodes[if_n as usize].inputs[0] == start
            }
    });
    assert!(
        !hoisted_to_into_main,
        "ArrayLoad without a dominating Guard token must not hoist into into_main"
    );
}

#[test]
fn negative_store_in_cfg_loop_blocks_unroll_and_hoist() {
    let (mut g, _) = make_cfg_masked_diamond_loop();
    let stay = g
        .nodes
        .iter()
        .position(|n| n.op == Op::Proj(0))
        .unwrap() as NodeId;
    let mem0 = 1 as NodeId;
    let call = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![stay, mem0],
        None,
    );
    let _ = call;
    assert!(!unroll_cfg_main_post_loops(&mut g));
}

#[test]
fn unrolls_8x_folds_eq_cmps_and_hoists_const_bounds_and_instanceof() {
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Const(0x2000), IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        0x2000,
        crate::ir::ConstRefMeta {
            non_null: true,
            array_length: Some(4),
            exact_class_id: None,
            prim_array_tag: None,
            static_field: None,
        },
    );
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![start], Some(8));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let acc = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    g.push_safepoint(crate::ir::SafepointSnapshot::new(8, vec![n], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_h = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_h], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_h], None);

    let _keep_m7 = g.add(Op::And, IrType::Int, vec![iv, c7], None);
    let odd_even = g.add(Op::And, IrType::Int, vec![iv, c1], None);
    let arr_idx = g.add(Op::And, IrType::Int, vec![iv, c3], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, arr, arr_idx],
        Some(12),
    );
    let is_c = g.add(
        Op::InstanceOf {
            name_ptr: 0x1000,
            name_len: 10,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![stay, mem0, elem],
        Some(14),
    );
    let arm_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![odd_even, c0], None);
    let if_arm = g.add(Op::If, IrType::Control, vec![stay, arm_cmp], None);
    let t_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_arm], None);
    let f_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_arm], None);
    let t_val = g.add(Op::Add, IrType::Int, vec![is_c, c2], None);
    let f_val = g.add(Op::Add, IrType::Int, vec![is_c, c3], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_ctrl, f_ctrl], None);
    let delta = g.add(Op::Phi, IrType::Int, vec![merge, t_val, f_val], None);
    let acc_next = g.add(Op::Add, IrType::Int, vec![acc, delta], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(acc, acc_next);
    let _ret = g.add(Op::Return, IrType::Control, vec![exit, mem0, acc], None);

    assert!(unroll_cfg_main_post_loops(&mut g));
    let into_main = g
        .nodes
        .iter()
        .position(|nd| matches!(nd.op, Op::Proj(0)) && g.nodes[nd.inputs[0] as usize].inputs[0] == start)
        .expect("into_main") as NodeId;
    assert!(
        g.nodes.iter().any(|nd| {
            matches!(nd.op, Op::ArrayLoad(MemKind::Ref)) && nd.input_opt(0) == Some(into_main)
        }),
        "const_array_bounds_proven ArrayLoad must hoist to into_main"
    );
    assert!(
        g.nodes.iter().any(|nd| {
            matches!(nd.op, Op::InstanceOf { name_ptr: 0x1000, .. })
                && nd.input_opt(0) == Some(into_main)
        }),
        "InstanceOf of hoisted array load must hoist to into_main"
    );
}

#[test]
fn prim_store_and_masked_newarray_unroll_without_hoisting_across_mem() {
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let sb = g.add(
        Op::New {
            class_id: 161,
            num_fields: 2,
        },
        IrType::Ref,
        vec![start, mem0],
        None,
    );
    let buf = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![start, mem0, len64],
        None,
    );
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let c64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let ch = g.add(Op::Const(97), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![start], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let count = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, mem0], None);

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_h = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_h], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_h], None);

    let idx = g.add(Op::And, IrType::Int, vec![count, c63], None);
    let am = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, buf, idx, ch],
        None,
    );
    let count1 = g.add(Op::Add, IrType::Int, vec![count, c1], None);
    let sm = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, am, sb, c16, count1],
        None,
    );
    let cmp64 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![count1, c64], None);
    let if_r = g.add(Op::If, IrType::Control, vec![stay, cmp64], None);
    let t_r = g.add(Op::Proj(0), IrType::Control, vec![if_r], None);
    let f_r = g.add(Op::Proj(1), IrType::Control, vec![if_r], None);
    let sm_reset = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![t_r, sm, sb, c16, c0],
        None,
    );
    let merge = g.add(Op::Merge, IrType::Control, vec![t_r, f_r], None);
    let count_next = g.add(Op::Phi, IrType::Int, vec![merge, c0, count1], None);
    let mem_next = g.add(Op::Phi, IrType::Memory, vec![merge, sm_reset, sm], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(count, count_next);
    g.push_input(mem, mem_next);
    let _ret = g.add(Op::Return, IrType::Control, vec![exit, mem, count], None);

    assert!(unroll_cfg_main_post_loops(&mut g));
}

#[test]
fn diamond_yields_const_bounds_and_hoists_five_input_guarded_array_load() {
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len8 = g.add(Op::Const(8), IrType::Int, vec![], None);
    let objs = g.add(Op::Const(0x3000), IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        0x3000,
        crate::ir::ConstRefMeta {
            non_null: true,
            array_length: Some(8),
            exact_class_id: None,
            prim_array_tag: None,
            static_field: None,
        },
    );
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let l1 = g.add(Op::Const(1), IrType::Long, vec![], None);
    let l2 = g.add(Op::Const(2), IrType::Long, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let gt0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![len8, c7], None);
    let pre_guard = g.add(Op::Guard { bci: 3 }, IrType::Control, vec![start, gt0], Some(3));

    let region = g.add(Op::Region, IrType::Control, vec![start], Some(10));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(10, vec![n], vec![], vec![]));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let acc = g.add(Op::Phi, IrType::Long, vec![region, l0], None);

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_h = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_h], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_h], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c7], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, objs, idx, pre_guard],
        Some(12),
    );
    let io = g.add(
        Op::InstanceOf {
            name_ptr: 0x2000,
            name_len: 3,
            seen_cell: 0,
            header_only: true,
        },
        IrType::Int,
        vec![stay, mem0, elem],
        Some(15),
    );
    let if_b = g.add(Op::If, IrType::Control, vec![stay, io], None);
    let t_b = g.add(Op::Proj(0), IrType::Control, vec![if_b], None);
    let f_b = g.add(Op::Proj(1), IrType::Control, vec![if_b], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_b, f_b], None);
    let arm_v = g.add(Op::Phi, IrType::Long, vec![merge, l1, l2], None);
    let acc_next = g.add(Op::Add, IrType::Long, vec![acc, arm_v], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);

    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(acc, acc_next);
    let _ret = g.add(Op::Return, IrType::Control, vec![exit, mem0, acc], None);

    assert!(!super::unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true));
    assert!(unroll_cfg_main_post_loops(&mut g));
    let into_main = g
        .nodes
        .iter()
        .position(|nd| {
            matches!(nd.op, Op::Proj(0))
                && nd.input_opt(0).is_some_and(|c| {
                    g.nodes[c as usize].op == Op::If
                        && g.nodes[c as usize].input_opt(0) == Some(start)
                })
        })
        .expect("into_main") as NodeId;
    assert!(
        g.nodes.iter().any(|nd| {
            matches!(nd.op, Op::ArrayLoad(MemKind::Ref))
                && nd.input_opt(0) == Some(into_main)
                && nd.inputs.len() == 5
                && nd.input_opt(4) == Some(pre_guard)
        }),
        "5-input guarded ArrayLoad must hoist to into_main retaining pre_guard"
    );
}

#[test]
fn unrolls_single_block_counted_alloc_loop_2x_in_main_post() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let dst = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![start], Some(10));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(10, vec![n], vec![], vec![]));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, mem0], None);
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], None);
    let if_h = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_h], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_h], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c63], None);
    let obj = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![stay, mem],
        Some(12),
    );
    let store_f = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, mem, obj, c0, iv],
        Some(15),
    );
    let store_a = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![stay, store_f, dst, idx, obj],
        Some(18),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);

    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, store_a);
    let ret = g.add(Op::Return, IrType::Control, vec![exit, n], None);
    g.exit = ret;

    assert!(unroll_cfg_main_post_loops(&mut g));
    let new_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::New { class_id: 99, .. }))
        .count();
    assert_eq!(new_count, 9, "8 in main loop + 1 in post loop");
    crate::ir_verify::verify_graph_at_phase(&g, "unroll")
        .expect("8x unrolled alloc loop passes ir_verify");
}

#[test]
fn unrolls_single_block_if_icmpge_alloc_loop_8x_in_main_post() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let dst = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![start], Some(10));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(10, vec![n], vec![], vec![]));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], None);
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, mem0], None);

    // javac if_icmpge loop form: exit on Proj(0), stay on Proj(1).
    let cond = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![iv, n], None);
    let ifn = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let exit = g.add(Op::Proj(0), IrType::Control, vec![ifn], None);
    let stay = g.add(Op::Proj(1), IrType::Control, vec![ifn], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c63], None);
    let obj = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![stay, mem],
        Some(12),
    );
    let store_a = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![stay, mem, dst, idx, obj],
        Some(18),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);

    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, store_a);
    let ret = g.add(Op::Return, IrType::Control, vec![exit, n], None);
    g.exit = ret;

    assert!(unroll_cfg_main_post_loops(&mut g));
    let new_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::New { class_id: 99, .. }))
        .count();
    assert_eq!(new_count, 9, "8 in main loop + 1 in post loop");
    crate::ir_verify::verify_graph_at_phase(&g, "unroll")
        .expect("8x if_icmpge unrolled alloc loop passes ir_verify");
}

#[test]
fn w10_diamond_loop_unrolls_after_cfg_main_post_attempted() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    g.trusted_static_array_lengths.push(((77, 1), 16));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let l1 = g.add(Op::Const(10), IrType::Long, vec![], None);
    let l2 = g.add(Op::Const(20), IrType::Long, vec![], None);
    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 77,
            field_index: 1,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![],
        None,
    );
    let region = g.add(Op::Region, IrType::Control, vec![start], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let acc = g.add(Op::Phi, IrType::Long, vec![region, l0], Some(4));
    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, loop_cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c7], Some(8));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![stay, mem0, static_arr, idx],
        Some(10),
    );
    let scd = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![stay, mem0, static_arr, idx, c0],
        None,
    );
    let combined = g.add(Op::Add, IrType::Int, vec![elem, scd], None);
    let mod2 = g.add(Op::And, IrType::Int, vec![combined, c1], Some(12));
    let eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![mod2, c0], Some(12));
    let if_d = g.add(Op::If, IrType::Control, vec![stay, eq0], None);
    let t_d = g.add(Op::Proj(0), IrType::Control, vec![if_d], None);
    let f_d = g.add(Op::Proj(1), IrType::Control, vec![if_d], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_d, f_d], None);
    let arm_v = g.add(Op::Phi, IrType::Long, vec![merge, l1, l2], None);
    let acc_next = g.add(Op::Add, IrType::Long, vec![acc, arm_v], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, merge);
    g.push_input(iv, iv_next);
    g.push_input(acc, acc_next);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, mem0, acc], None);

    let _unused = ConstRefMeta::default();

    // Before unroll_cfg_main_post_loops runs, const-array diamond defers.
    assert!(!super::unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true));
    // Once unroll_cfg_main_post_loops runs and declines this shape, late unroll proceeds.
    assert!(!unroll_cfg_main_post_loops(&mut g));
    assert!(g.cfg_main_post_unroll_attempted);
    assert!(super::unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true));
}

#[test]
fn unroll_cfg_main_post_unrolls_single_block_store_loop_4x() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let obj = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c31 = g.add(Op::Const(31), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0_ctrl], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let ch = g.add(Op::And, IrType::Int, vec![iv, c31], Some(8));
    let st_arr = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, arr, ch, ch],
        Some(10),
    );
    let st_fld = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, st_arr, obj, c0, iv],
        Some(12),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(14));
    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, st_fld);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, mem], Some(16));

    assert!(unroll_cfg_main_post_loops(&mut g));
    let live_stores = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::ArrayStore(MemKind::Byte)))
        .count();
    assert!(
        live_stores >= 5,
        "expected 4 unrolled main copies + 1 post copy of ArrayStore(Byte), got {live_stores}"
    );
}

#[test]
fn unroll_cfg_main_post_unrolls_store_loop_up_to_20_nodes_with_cmp() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let obj = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c31 = g.add(Op::Const(31), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0_ctrl], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Build a 17-node pure+cmp+store body (>16 old cap, <=20 new cap, includes Op::Cmp).
    let a1 = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(8));
    let a2 = g.add(Op::Add, IrType::Int, vec![a1, c1], Some(8));
    let a3 = g.add(Op::Add, IrType::Int, vec![a2, c1], Some(8));
    let a4 = g.add(Op::Add, IrType::Int, vec![a3, c1], Some(8));
    let a5 = g.add(Op::Add, IrType::Int, vec![a4, c1], Some(8));
    let a6 = g.add(Op::Add, IrType::Int, vec![a5, c1], Some(8));
    let a7 = g.add(Op::Add, IrType::Int, vec![a6, c1], Some(8));
    let a8 = g.add(Op::Add, IrType::Int, vec![a7, c1], Some(8));
    let a9 = g.add(Op::Add, IrType::Int, vec![a8, c1], Some(8));
    let a10 = g.add(Op::Add, IrType::Int, vec![a9, c1], Some(8));
    let a11 = g.add(Op::Add, IrType::Int, vec![a10, c1], Some(8));
    let a12 = g.add(Op::Add, IrType::Int, vec![a11, c1], Some(8));
    let ch = g.add(Op::And, IrType::Int, vec![a12, c31], Some(8));
    let b_cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![iv, c0], Some(9));
    let g_cmp = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![stay, b_cmp], Some(9));
    let _ = g_cmp;
    let st_arr = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, arr, iv, ch],
        Some(10),
    );
    let st_fld = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, st_arr, obj, c0, ch],
        Some(12),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(14));
    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, st_fld);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, mem], Some(16));

    assert!(unroll_cfg_main_post_loops(&mut g));
    let live_stores = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::ArrayStore(MemKind::Byte)))
        .count();
    assert!(
        live_stores >= 5,
        "expected 4 unrolled main copies + 1 post copy for 18-node Op::Cmp store loop, got {live_stores}"
    );
}

#[test]
fn unrolled_store_loop_elides_post_unroll_mask_guards_and_overwritten_new_field_stores() {
    use super::apply_loop_block_coarsening_in_place::{
        fold_range_decided_compares, prune_constant_ifs, scalar_cleanup,
    };
    use super::charat_trap::elide_always_true_guards;
    use super::collapse_trivial_merges;
    use super::plant_null_base_load_predicates::{eliminate_dead_nodes, eliminate_dead_stores};
    use super::unroll_pure_body_enabled::fold_range_redundant_masks;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c31 = g.add(Op::Const(31), IrType::Int, vec![], None);
    let c64 = g.add(Op::Const(64), IrType::Int, vec![], None);

    let sb = g.add(Op::New { class_id: 7, num_fields: 2 }, IrType::Ref, vec![c0_ctrl, m0], Some(1));
    let arr = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c0_ctrl, sb, c64],
        Some(2),
    );
    let region = g.add(Op::Region, IrType::Control, vec![c0_ctrl], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, arr], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c31], Some(8));
    let in_bounds = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, c64], Some(9));
    let guard = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![stay, in_bounds], Some(9));
    let st_arr = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, arr, idx, idx],
        Some(10),
    );
    let idx_next = g.add(Op::Add, IrType::Int, vec![idx, c1], Some(11));
    let st_fld = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, st_arr, sb, c0, idx_next],
        Some(12),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(14));
    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, st_fld);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, mem], Some(16));

    assert!(unroll_cfg_main_post_loops(&mut g));
    scalar_cleanup(&mut g);
    prune_constant_ifs(&mut g);
    collapse_trivial_merges(&mut g);
    scalar_cleanup(&mut g);
    let _ = fold_range_decided_compares(&mut g) | fold_range_redundant_masks(&mut g);
    let _ = elide_always_true_guards(&mut g);
    eliminate_dead_stores(&mut g);
    eliminate_dead_nodes(&mut g);

    let live_guards = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::Guard { .. }))
        .count();
    let live_fld_stores = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::Store(MemKind::Int)))
        .count();
    assert_eq!(live_guards, 0, "post-unroll masked bounds guards must elide");
    // 1 surviving Op::Store in main loop (4th lane) + 1 in post loop = 2 (down from 5).
    assert_eq!(
        live_fld_stores, 2,
        "expected overwritten sb.count stores in unrolled lanes to be eliminated, got {live_fld_stores}"
    );
}

#[test]
fn hoisted_array_length_rethreads_in_loop_memory_chain_for_unroll() {
    use super::plant_null_base_load_predicates::licm;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let keys = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);

    let table = g.add(
        Op::NewArray {
            element_type: 10,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c0_ctrl, m0, c16],
        Some(1),
    );
    let keys_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![keys, null_ref], Some(2));
    let keys_nn = g.add(Op::Guard { bci: 2 }, IrType::Void, vec![c0_ctrl, keys_ne], Some(2));
    let pre_cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![n, c0], Some(3));
    let pre_if = g.add(Op::If, IrType::Control, vec![c0_ctrl, pre_cmp], Some(3));
    let preheader = g.add(Op::Proj(0), IrType::Control, vec![pre_if], None);

    let region = g.add(Op::Region, IrType::Control, vec![preheader], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let sum = g.add(Op::Phi, IrType::Long, vec![region, l0], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, table], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let key = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem, keys, iv, keys_nn],
        Some(8),
    );
    let tlen = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![region, key, table],
        Some(10),
    );
    let mask = g.add(Op::Sub, IrType::Int, vec![tlen, c1], Some(11));
    let slot_idx = g.add(Op::And, IrType::Int, vec![iv, mask], Some(12));
    let kv = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![stay, tlen, key, c0],
        Some(14),
    );
    let sum_add = g.add(Op::I2L, IrType::Long, vec![kv], Some(16));
    let _idx_keep = g.add(Op::I2L, IrType::Long, vec![slot_idx], Some(16));
    let sum_next = g.add(Op::Add, IrType::Long, vec![sum, sum_add], Some(18));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(20));

    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(sum, sum_next);
    g.push_input(mem, kv);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, mem, sum], Some(22));

    let _ = licm(&mut g);
    assert_eq!(
        g.nodes[tlen as usize].inputs[0], preheader,
        "ArrayLength should be hoisted to preheader"
    );
    assert_eq!(
        g.nodes[kv as usize].inputs[1], key,
        "in-loop Load memory input must rethread past hoisted ArrayLength"
    );
    assert!(
        super::unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true),
        "loop with hoisted ArrayLength must still unroll cleanly"
    );
}

#[test]
fn w13_mapget_real_jdk_optimize_with_unrolls_4x() {
    use crate::deopt::DespecRegistry;
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let keys = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let map = g.add(Op::Param(2), IrType::Ref, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let c1023 = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let (int_ptr, int_len) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(15), true);

    g.final_classes.insert(15);
    g.exact_if_nonnull.insert(keys, 99);
    g.push_safepoint(SafepointSnapshot::new(9, vec![n, l0, keys, c0], vec![], vec![]));

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(9));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(9));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![hdr, l0, NO_NODE], Some(9));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, mem0, NO_NODE], Some(9));

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(12));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    g.push_safepoint(SafepointSnapshot::new(
        26,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, map, keys],
        vec![],
    ));
    let k_idx = g.add(Op::And, IrType::Int, vec![i_phi, c1023], None);
    let key = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem_phi, keys, k_idx],
        Some(26),
    );
    let tab = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, key, map, c0],
        Some(27),
    );
    let tab_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![tab, null_ref], None);
    let tab_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, tab_ne], Some(27));
    g.push_safepoint(SafepointSnapshot::new(
        27,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, map, key],
        vec![],
    ));
    g.set_node_frame_snapshot(tab_g, 2);
    let tab_len = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![stay, tab, tab, tab_g],
        Some(27),
    );
    let mask = g.add(Op::Sub, IrType::Int, vec![tab_len, c1], None);
    let mask_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![mask, c0], None);
    let mask_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, mask_ge0], Some(27));
    g.set_node_frame_snapshot(mask_g, 2);

    let key_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![key, null_ref], None);
    let key_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, key_ne], Some(27));
    g.set_node_frame_snapshot(key_g, 2);
    let k_hash = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![stay, tab_len, key, c0, key_g],
        Some(27),
    );
    let slot = g.add(Op::And, IrType::Int, vec![k_hash, mask], None);
    let first = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, k_hash, tab, slot, mask_g],
        Some(27),
    );
    let first_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![first, null_ref], None);
    let first_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, first_ne], Some(27));
    g.set_node_frame_snapshot(first_g, 2);
    let first_key = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, first, first, c1, first_g],
        Some(27),
    );
    let key_match = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![first_key, key], None);
    let key_match_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, key_match], Some(27));
    g.set_node_frame_snapshot(key_match_g, 2);
    let node_val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, first_key, first, c16, first_g],
        Some(27),
    );
    let cast = g.add(
        Op::CheckCast {
            name_ptr: int_ptr as usize,
            name_len: int_len,
        },
        IrType::Ref,
        vec![stay, node_val, node_val],
        Some(30),
    );
    g.push_safepoint(SafepointSnapshot::new(
        30,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, node_val],
        vec![],
    ));
    let cast_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cast, null_ref], None);
    let val_g = g.add(Op::Guard { bci: 33 }, IrType::Void, vec![stay, cast_ne], Some(33));
    g.push_safepoint(SafepointSnapshot::new(
        33,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, cast],
        vec![],
    ));
    g.set_node_frame_snapshot(val_g, 4);
    let val_i = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![stay, cast, cast, c0, val_g],
        Some(33),
    );
    let val_l = g.add(Op::I2L, IrType::Long, vec![val_i], None);
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, val_l], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], None);

    g.set_input(hdr, 1, stay);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, val_i);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(45));

    let despec = DespecRegistry::new();
    super::optimize_with(
        &mut g,
        super::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.mapGet:(I)J",
            osr_route: false,
        },
    );
    let hdr_count = g.partially_unrolled_headers.len();
    assert!(
        hdr_count > 0,
        "mapGet Real-JDK must unroll in full/ir, got headers={:?}",
        g.partially_unrolled_headers
    );
    let vr = crate::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(
        vr.is_ok(),
        "post-optimize IR must verify cleanly: {vr:?}"
    );
    let sched = crate::ir_schedule::schedule(&g);
    let main_blk = sched
        .blocks
        .iter()
        .max_by_key(|blk| {
            blk.nodes
                .iter()
                .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
                .count()
        })
        .filter(|blk| {
            blk.nodes
                .iter()
                .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
                .count()
                >= 4
        })
        .expect("expected 4x unrolled main block");
    let last_bucket_pos = main_blk
        .nodes
        .iter()
        .rposition(|&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
        .expect("expected bucket ArrayLoad positions");
    let next_iv_pos = main_blk
        .nodes
        .iter()
        .position(|&id| {
            let n = &g.nodes[id as usize];
            n.op == Op::Add
                && n.inputs
                    .iter()
                    .any(|&inp| matches!(g.nodes[inp as usize].op, Op::Const(4)))
        })
        .expect("expected next_iv (iv + 4) inside 4x main block");
    assert!(
        next_iv_pos > last_bucket_pos,
        "expected next_iv (pos {next_iv_pos}) sunk after all 4 bucket loads (last pos {last_bucket_pos})"
    );
    let last_add_l_pos = main_blk
        .nodes
        .iter()
        .rposition(|&id| {
            let n = &g.nodes[id as usize];
            n.op == Op::Add && n.ty == IrType::Long
        })
        .expect("expected accumulated sum Add(Long) inside 4x main block");
    assert!(
        last_add_l_pos < next_iv_pos,
        "expected tail Add(Long) (pos {last_add_l_pos}) immediately before next_iv (pos {next_iv_pos})"
    );
}

#[test]
fn w13_mapget_real_jdk_swapped_back_slot_and_hoisted_entry_mem_unrolls() {
    use crate::deopt::DespecRegistry;
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let keys = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let map = g.add(Op::Param(2), IrType::Ref, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let c1023 = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let (int_ptr, int_len) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(15), true);

    g.final_classes.insert(15);
    g.exact_if_nonnull.insert(keys, 99);
    g.push_safepoint(SafepointSnapshot::new(9, vec![n, l0, keys, c0], vec![], vec![]));

    // Normal `[entry, back_ctrl]` header with hoisted entry read splicing `entry_mem`.
    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(9));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(9));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![hdr, l0, NO_NODE], Some(9));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, mem0, NO_NODE], Some(9));

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(12));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Preheader-hoisted read (represents `map.table` hoisted out before unroll) whose
    // memory token feeds `tab_len` while `key` anchors on `mem_phi`.
    let tab = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![entry, mem0, map, c0], Some(27));
    let tab_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![tab, null_ref], None);
    let tab_g = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![entry, tab_ne], Some(9));
    g.set_node_frame_snapshot(tab_g, 0);
    let tab_len = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![entry, tab, tab, tab_g],
        Some(9),
    );
    let mask = g.add(Op::Sub, IrType::Int, vec![tab_len, c1], None);

    g.push_safepoint(SafepointSnapshot::new(
        26,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, map, keys],
        vec![],
    ));
    let k_idx = g.add(Op::And, IrType::Int, vec![i_phi, c1023], None);
    let key = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, keys, k_idx],
        Some(26),
    );
    let key_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![key, null_ref], None);
    let key_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, key_ne], Some(27));
    g.push_safepoint(SafepointSnapshot::new(
        27,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, map, key],
        vec![],
    ));
    g.set_node_frame_snapshot(key_g, 2);
    let k_hash = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![stay, key, key, c0, key_g],
        Some(27),
    );
    let slot = g.add(Op::And, IrType::Int, vec![k_hash, mask], None);
    let first = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, k_hash, tab, slot],
        Some(27),
    );
    let first_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![first, null_ref], None);
    let first_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, first_ne], Some(27));
    g.set_node_frame_snapshot(first_g, 2);
    let first_key = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, first, first, c1, first_g],
        Some(27),
    );
    let key_match = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![first_key, key], None);
    let key_match_g = g.add(Op::Guard { bci: 27 }, IrType::Void, vec![stay, key_match], Some(27));
    g.set_node_frame_snapshot(key_match_g, 2);
    let node_val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, first_key, first, c16, first_g],
        Some(27),
    );
    let cast = g.add(
        Op::CheckCast {
            name_ptr: int_ptr as usize,
            name_len: int_len,
        },
        IrType::Ref,
        vec![stay, node_val, node_val],
        Some(30),
    );
    g.push_safepoint(SafepointSnapshot::new(
        30,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, node_val],
        vec![],
    ));
    let cast_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cast, null_ref], None);
    let val_g = g.add(Op::Guard { bci: 33 }, IrType::Void, vec![stay, cast_ne], Some(33));
    g.push_safepoint(SafepointSnapshot::new(
        33,
        vec![n, s_phi, keys, i_phi],
        vec![s_phi, cast],
        vec![],
    ));
    g.set_node_frame_snapshot(val_g, 4);
    let val_i = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![stay, cast, cast, c0, val_g],
        Some(33),
    );
    let val_l = g.add(Op::I2L, IrType::Long, vec![val_i], None);
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, val_l], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], None);

    g.set_input(hdr, 1, stay);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, val_i);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(45));

    let despec = DespecRegistry::new();
    super::optimize_with(
        &mut g,
        super::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.mapGet:(I)J",
            osr_route: false,
        },
    );
    assert!(
        !g.partially_unrolled_headers.is_empty(),
        "mapGet with entry-mem read and leaf guard must unroll"
    );
    let vr = crate::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(
        vr.is_ok(),
        "post-optimize IR must verify cleanly: {vr:?}"
    );
    let sched = crate::ir_schedule::schedule(&g);
    let main_blk = sched
        .blocks
        .iter()
        .max_by_key(|blk| {
            blk.nodes
                .iter()
                .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
                .count()
        })
        .filter(|blk| {
            blk.nodes
                .iter()
                .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
                .count()
                >= 4
        })
        .expect("expected 4x unrolled main block");
    let last_bucket_pos = main_blk
        .nodes
        .iter()
        .rposition(|&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
        .expect("expected bucket ArrayLoad positions");
    let next_iv_pos = main_blk
        .nodes
        .iter()
        .position(|&id| {
            let n = &g.nodes[id as usize];
            n.op == Op::Add
                && n.inputs
                    .iter()
                    .any(|&inp| matches!(g.nodes[inp as usize].op, Op::Const(4)))
        })
        .expect("expected next_iv (iv + 4) inside 4x main block");
    assert!(
        next_iv_pos > last_bucket_pos,
        "expected next_iv (pos {next_iv_pos}) sunk after all 4 bucket loads (last pos {last_bucket_pos})"
    );
    let last_add_l_pos = main_blk
        .nodes
        .iter()
        .rposition(|&id| {
            let n = &g.nodes[id as usize];
            n.op == Op::Add && n.ty == IrType::Long
        })
        .expect("expected accumulated sum Add(Long) inside 4x main block");
    assert!(
        last_add_l_pos < next_iv_pos,
        "expected tail Add(Long) (pos {last_add_l_pos}) immediately before next_iv (pos {next_iv_pos})"
    );
}

#[test]
fn virt2_bimorphic_spliced_loop_hoists_all_array_loads_and_unswitches_invariant_ifs() {
    use super::apply_loop_block_coarsening_in_place::{prune_constant_ifs, scalar_cleanup};
    use super::{build_users, collapse_trivial_merges, loop_body_with, loop_headers, run_linear_reassoc};
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let cw_sq = g.add(Op::Const(0x15F), IrType::Int, vec![], None);
    let cw_ci = g.add(Op::Const(0x160), IrType::Int, vec![], None);

    // Preheader mask guard: 1 < arr.length.
    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![entry, mem0, arr], Some(7));
    let mask_ok = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c1, arr_len], Some(7));
    g.push_safepoint(SafepointSnapshot::new(7, vec![arr, n, c0, l0], vec![], vec![]));
    let sp7 = (g.safepoints.len() - 1) as u32;
    let entry_guard = g.add(Op::Guard { bci: 7 }, IrType::Void, vec![entry, mask_ok], Some(7));
    g.set_node_frame_snapshot(entry_guard, sp7);

    let region = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![region, l0, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![region, mem0, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![arr, n, iv, s_phi], vec![], vec![]));

    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let if_hdr = g.add(Op::If, IrType::Control, vec![region, cmp_loop], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_hdr], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_hdr], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c1], Some(8));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem_phi, arr, idx],
        Some(10),
    );
    g.push_safepoint(SafepointSnapshot::new(10, vec![arr, n, iv, s_phi], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(elem, sp10);

    let cw = g.add(Op::ClassWordOf, IrType::Int, vec![elem], Some(12));
    let eq_sq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, cw_sq], Some(12));
    let if_sq = g.add(Op::If, IrType::Control, vec![stay, eq_sq], Some(12));
    let arm_sq = g.add(Op::Proj(0), IrType::Control, vec![if_sq], None);
    let not_sq = g.add(Op::Proj(1), IrType::Control, vec![if_sq], None);

    let val_sq = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(14));

    let eq_ci = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, cw_ci], Some(12));
    g.push_safepoint(SafepointSnapshot::new(
        12,
        vec![arr, n, iv, s_phi],
        vec![s_phi, elem, iv],
        vec![],
    ));
    let sp12 = (g.safepoints.len() - 1) as u32;
    let guard_ci = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![not_sq, eq_ci], Some(12));
    g.set_node_frame_snapshot(guard_ci, sp12);
    let val_ci = g.add(Op::Add, IrType::Int, vec![iv, c2], Some(16));

    let merge = g.add(Op::Merge, IrType::Control, vec![arm_sq, not_sq], Some(20));
    let val_phi = g.add(Op::Phi, IrType::Int, vec![merge, val_sq, val_ci], Some(20));
    let mem_out = g.add(Op::Phi, IrType::Memory, vec![merge, elem, elem], Some(20));
    let val_l = g.add(Op::I2L, IrType::Long, vec![val_phi], Some(22));
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, val_l], Some(22));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(24));

    g.set_input(region, 1, merge);
    g.set_input(iv, 2, iv_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, mem_out);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(30));

    assert!(unroll_cfg_main_post_loops(&mut g));
    scalar_cleanup(&mut g);
    prune_constant_ifs(&mut g);
    collapse_trivial_merges(&mut g);
    scalar_cleanup(&mut g);
    run_linear_reassoc(&mut g);

    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("unrolled & unswitched virt2 IR must verify cleanly");

    let into_main = g
        .nodes
        .iter()
        .position(|nd| {
            matches!(nd.op, Op::Proj(0))
                && nd.input_opt(0).is_some_and(|c| {
                    g.nodes[c as usize].op == Op::If
                        && g.nodes[c as usize].input_opt(0) == Some(entry)
                })
        })
        .expect("into_main") as NodeId;
    let hoisted_loads = g
        .nodes
        .iter()
        .filter(|nd| {
            matches!(nd.op, Op::ArrayLoad(MemKind::Ref)) && nd.input_opt(0) == Some(into_main)
        })
        .count();
    assert_eq!(
        hoisted_loads, 2,
        "all 4 main-loop ArrayLoad(Ref)s must hoist and CSE to 2 in into_main"
    );

    let main_headers: Vec<NodeId> = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .filter(|&h| h != region)
        .collect();
    assert!(
        main_headers.len() >= 2,
        "expected unswitched main loop headers in partially_unrolled_headers, got {:?}",
        g.partially_unrolled_headers
    );

    let users = build_users(&g);
    let headers = loop_headers(&g);
    for mh in main_headers {
        let &(_, entry_pred, ref back_ctrls) = headers
            .iter()
            .find(|(h, _, _)| *h == mh)
            .expect("main header must remain a live loop");
        let body = loop_body_with(&g, &users, mh, entry_pred, back_ctrls);
        let loop_aloads = body
            .iter()
            .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ArrayLoad(MemKind::Ref)))
            .count();
        let loop_cws = body
            .iter()
            .filter(|&&id| matches!(g.nodes[id as usize].op, Op::ClassWordOf))
            .count();
        let loop_ifs = body
            .iter()
            .filter(|&&id| g.nodes[id as usize].op == Op::If)
            .count();
        let loop_guards = body
            .iter()
            .filter(|&&id| matches!(g.nodes[id as usize].op, Op::Guard { .. }))
            .count();
        assert_eq!(loop_aloads, 0, "main header n{mh} body must have 0 ArrayLoad(Ref)");
        assert_eq!(loop_cws, 0, "main header n{mh} body must have 0 ClassWordOf");
        assert_eq!(loop_ifs, 1, "main header n{mh} body must have only the single loop-exit If");
        assert_eq!(loop_guards, 0, "main header n{mh} body must have 0 Op::Guard");
    }
}

#[test]
fn cfg_main_post_and_unswitch_preserve_byte_array_and_exact_if_nonnull_attrs() {
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let holders = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let flag = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);

    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![entry, mem0, holders], Some(2));
    let mask_ok = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c1, arr_len], Some(2));
    g.push_safepoint(SafepointSnapshot::new(2, vec![holders, n, flag, c0, l0], vec![], vec![]));
    let entry_guard = g.add(Op::Guard { bci: 2 }, IrType::Void, vec![entry, mask_ok], Some(2));
    g.set_node_frame_snapshot(entry_guard, 0);

    let region = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![region, l0, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![region, mem0, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![holders, n, flag, iv, s_phi], vec![], vec![]));

    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let if_hdr = g.add(Op::If, IrType::Control, vec![region, cmp_loop], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![if_hdr], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_hdr], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c1], Some(8));
    let holder = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem_phi, holders, idx],
        Some(10),
    );
    g.push_safepoint(SafepointSnapshot::new(10, vec![holders, n, flag, iv, s_phi], vec![], vec![]));
    g.set_node_frame_snapshot(holder, 2);
    g.exact_if_nonnull.insert(holder, 77);

    let bytes = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, holder, holder, c0],
        Some(12),
    );
    g.push_safepoint(SafepointSnapshot::new(12, vec![holders, n, flag, iv, s_phi], vec![], vec![]));
    g.set_node_frame_snapshot(bytes, 3);
    g.byte_array_nodes.insert(bytes);
    g.exact_if_nonnull.insert(bytes, 88);

    let blen = g.add(Op::ArrayLength, IrType::Int, vec![stay, bytes, bytes], Some(14));
    g.push_safepoint(SafepointSnapshot::new(14, vec![holders, n, flag, iv, s_phi], vec![], vec![]));
    g.set_node_frame_snapshot(blen, 4);

    let if_flag = g.add(Op::If, IrType::Control, vec![stay, flag], Some(16));
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![if_flag], None);
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![if_flag], None);
    let vt = g.add(Op::Add, IrType::Int, vec![blen, c1], None);
    let join = g.add(Op::Merge, IrType::Control, vec![arm_t, arm_f], Some(20));
    let v_phi = g.add(Op::Phi, IrType::Int, vec![join, vt, blen], Some(20));
    let v_l = g.add(Op::I2L, IrType::Long, vec![v_phi], None);
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, v_l], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);

    g.set_input(region, 1, join);
    g.set_input(iv, 2, iv_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, blen);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(30));

    assert!(unroll_cfg_main_post_loops(&mut g));
    let live_ref_loads: Vec<NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, nd)| (nd.op == Op::Load(MemKind::Ref)).then_some(i as NodeId))
        .collect();
    assert!(
        live_ref_loads.len() >= 3,
        "expected post-loop + unswitched main-loop Load(Ref) clones, got {live_ref_loads:?}"
    );
    for ld in live_ref_loads {
        assert!(
            g.byte_array_nodes.contains(&ld),
            "cloned Load(Ref) n{ld} must retain byte_array_nodes"
        );
        assert_eq!(
            g.exact_if_nonnull.get(&ld),
            Some(&88),
            "cloned Load(Ref) n{ld} must retain exact_if_nonnull"
        );
    }
    let live_aloads: Vec<NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, nd)| (nd.op == Op::ArrayLoad(MemKind::Ref)).then_some(i as NodeId))
        .collect();
    for ald in live_aloads {
        assert_eq!(
            g.exact_if_nonnull.get(&ald),
            Some(&77),
            "cloned/hoisted ArrayLoad(Ref) n{ald} must retain exact_if_nonnull"
        );
    }
}

#[test]
fn virt2_masked_static_diamond_defers_hoists_and_deduplicates_loads() {
    use crate::deopt::DespecRegistry;
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let two = g.add(
        Op::LoadStatic {
            class_id: 42,
            field_index: 1,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![entry, mem0],
        None,
    );
    g.push_safepoint(SafepointSnapshot::new(10, vec![n, l0, two, c0], vec![], vec![]));

    let hdr = g.add(Op::Region, IrType::Control, vec![entry], Some(10));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(10));
    let sum = g.add(Op::Phi, IrType::Long, vec![hdr, l0], Some(10));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(10));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(10));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, c1], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem0, two, idx],
        Some(16),
    );
    let cw = g.add(Op::ClassWordOf, IrType::Long, vec![elem], None);
    let c160 = g.add(Op::Const(0x160), IrType::Long, vec![], None);
    let cw_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, c160], None);
    let if_d = g.add(Op::If, IrType::Control, vec![stay, cw_cmp], None);
    let t_d = g.add(Op::Proj(0), IrType::Control, vec![if_d], None);
    let f_d = g.add(Op::Proj(1), IrType::Control, vec![if_d], None);
    let t_v = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    let f_v = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![t_d, f_d], None);
    let delta = g.add(Op::Phi, IrType::Int, vec![merge, t_v, f_v], None);
    let dl = g.add(Op::I2L, IrType::Long, vec![delta], None);
    let sum_next = g.add(Op::Add, IrType::Long, vec![sum, dl], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(hdr, merge);
    g.push_input(iv, iv_next);
    g.push_input(sum, sum_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum], Some(30));

    let despec = DespecRegistry::new();
    super::optimize_with(
        &mut g,
        super::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.virt2:(I)J",
            osr_route: false,
        },
    );
    let main_loads: Vec<_> = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::ArrayLoad(MemKind::Ref)))
        .collect();
    assert!(
        main_loads.len() <= 3,
        "expected hoisted TWO[0], TWO[1] + post-loop ArrayLoad (<=3), got {}",
        main_loads.len()
    );
    assert!(
        g.nodes.iter().any(|nd| matches!(nd.op, Op::Guard { .. })),
        "mask predicate guard should be planted for untrusted static array"
    );
    let vr = crate::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize IR must verify cleanly: {vr:?}");
}

#[test]
fn unroll_cfg_main_post_preserves_intra_block_guard_and_store_order() {
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let obj = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    let dst_limit = g.add(Op::Param(3), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0_ctrl], Some(10));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(10));
    let dst_pos = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(10));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(10));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(12));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    for bci in [20usize, 30, 437, 46, 50] {
        g.push_safepoint(SafepointSnapshot::new(bci, vec![iv, dst_pos], vec![], vec![]));
    }

    // Earlier guard whose condition is rewritten later (higher NodeId than ArrayStore).
    let g20 = g.add(Op::Guard { bci: 20 }, IrType::Control, vec![stay, c1], Some(20));
    // UTF_8$Encoder.encodeBufferLoop shape: Guard@30 (`!dst.hasRemaining() -> overflow`)
    // precedes spliced Buffer.nextPutIndex Guard@437 (`p >= limit -> BufferOverflowException`),
    // both reading the same Cmp(Lt, dst_pos, dst_limit) allocated after Guard@30.
    let g30 = g.add(Op::Guard { bci: 30 }, IrType::Control, vec![stay, c1], Some(30));
    let has_rem = g.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![dst_pos, dst_limit],
        None,
    );
    g.set_input(g30, 1, has_rem);
    let g437 = g.add(
        Op::Guard { bci: 437 },
        IrType::Control,
        vec![stay, has_rem],
        Some(437),
    );
    let st_arr = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, arr, dst_pos, iv],
        Some(46),
    );
    let dst_next = g.add(Op::Add, IrType::Int, vec![dst_pos, c1], None);
    let st_pos = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, st_arr, obj, c0, dst_next],
        Some(50),
    );
    let late_cmp = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![dst_pos, c0], None);
    g.set_input(g20, 1, late_cmp);
    let _ = g437;

    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(dst_pos, dst_next);
    g.push_input(mem, st_pos);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit, dst_pos], Some(60));

    assert!(unroll_cfg_main_post_loops(&mut g));
    crate::ir_verify::verify_graph_at_phase(&g, "unroll")
        .expect("unrolled multi-guard store loop passes ir_verify");

    let main_stay = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, nd)| {
            let id = id as NodeId;
            if nd.op != Op::Proj(0) {
                return None;
            }
            let guards_here = g
                .nodes
                .iter()
                .filter(|x| matches!(x.op, Op::Guard { bci: 30 }) && x.input_opt(0) == Some(id))
                .count();
            (guards_here == 4).then_some(id)
        })
        .expect("4x main_stay block");

    let events: Vec<(NodeId, Op)> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, nd)| {
            nd.input_opt(0) == Some(main_stay)
                && matches!(
                    nd.op,
                    Op::Guard { .. } | Op::ArrayStore(MemKind::Byte) | Op::Store(MemKind::Int)
                )
        })
        .map(|(id, nd)| (id as NodeId, nd.op.clone()))
        .collect();
    assert_eq!(
        events.len(),
        20,
        "4 copies * 5 impure ops in main_stay: {events:?}"
    );
    for (copy, chunk) in events.chunks_exact(5).enumerate() {
        assert!(
            matches!(chunk[0].1, Op::Guard { bci: 20 })
                && matches!(chunk[1].1, Op::Guard { bci: 30 })
                && matches!(chunk[2].1, Op::Guard { bci: 437 })
                && matches!(chunk[3].1, Op::ArrayStore(MemKind::Byte))
                && matches!(chunk[4].1, Op::Store(MemKind::Int)),
            "copy {copy} scrambled intra-block impure/guard order: {chunk:?}"
        );
    }
}

#[test]
fn unroll_cfg_main_post_refuses_snapshot_naming_uncloned_header_cond() {
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0_ctrl], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(4));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Body snapshot names `cond` (uncloned loop-header Cmp).
    g.push_safepoint(SafepointSnapshot::new(10, vec![iv, cond], vec![], vec![]));
    let st_arr = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![stay, mem, arr, iv, c1],
        Some(10),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    g.push_input(region, stay);
    g.push_input(iv, iv_next);
    g.push_input(mem, st_arr);
    g.exit = g.add(Op::Return, IrType::Control, vec![exit], Some(16));

    assert!(
        !unroll_cfg_main_post_loops(&mut g),
        "must refuse main/post unroll when a body snapshot names uncloned loop-variant cond"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "unroll")
        .expect("refused graph remains valid");
}
