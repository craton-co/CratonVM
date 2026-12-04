// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! External integration tests for wave-3 OpCost IR/optimizer fixes:
//! - `Op::IndyRootRef` array length constant folding
//! - `Op::InstanceOf` on loaded final class strengthened to `Op::ExactClassIs`
//!   and dominated `CheckCast` dropped across `Op::Merge`
//! - `throwCatch` bounded non-negative IV compare fold (`i >= 0` -> `1`) +
//!   post-prune `Guard(ClassInitTest)` hoisting
//! - `getfield` pointer-chasing `Op::Load` deopt unrolling (`4x`)

use cratonvm_jit::ir::{
    with_guard_token, CmpOp, ConstRefMeta, Graph, IrType, MemKind, NodeId, Op, SafepointSnapshot,
    NO_NODE,
};
use cratonvm_jit::ir_optimize::optimize;

#[test]
fn indy_root_ref_array_length_folds_to_const_in_optimize() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let slot_addr = 0xBEEF_4000;
    let arr = g.add(
        Op::IndyRootRef { slot_addr },
        IrType::Ref,
        vec![ctrl],
        Some(1),
    );
    g.const_ref_meta.insert(
        slot_addr,
        ConstRefMeta {
            non_null: true,
            exact_class_id: Some(88),
            prim_array_tag: None,
            array_length: Some(12),
            static_field: Some((99, 1)),
        },
    );
    let len = g.add(Op::ArrayLength, IrType::Int, vec![ctrl, mem, arr], Some(2));
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, len], Some(3));
    g.exit = ret;

    optimize(&mut g);
    let ret_val = g.nodes[ret as usize].inputs[1];
    assert_eq!(g.nodes[ret_val as usize].op, Op::Const(12));
}

#[test]
fn final_instanceof_strengthens_and_drops_checkcast_across_merge() {
    let (name_ptr, name_len) = cratonvm_jit::intern_typecheck_target_with_finality(
        "com/example/Wave3FinalP",
        Some(0x6001_0001),
        true,
    );
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let io = g.add(
        Op::InstanceOf {
            name_ptr: name_ptr as usize,
            name_len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem, obj],
        Some(1),
    );
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![io, zero], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(2));
    let hit = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let miss = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let merge_hit = g.add(Op::Merge, IrType::Control, vec![hit], Some(3));
    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![merge_hit, mem, obj],
        Some(4),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![merge_hit, miss], Some(5));
    let hit_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![merge_hit, mem, cast, zero],
        Some(4),
    );
    let r_phi = g.add(Op::Phi, IrType::Int, vec![join, hit_val, zero], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, r_phi], Some(6));

    optimize(&mut g);
    assert!(
        g.nodes.iter().any(|n| matches!(
            n.op,
            Op::ExactClassIs {
                class_id: 0x6001_0001
            }
        )),
        "loaded final class InstanceOf should strengthen to ExactClassIs"
    );
    assert!(
        !g.nodes
            .iter()
            .any(|n| matches!(n.op, Op::InstanceOf { .. })),
        "original Op::InstanceOf must be replaced"
    );
    assert!(
        !g.nodes.iter().any(|n| matches!(n.op, Op::CheckCast { .. })),
        "dominated CheckCast across Merge must be eliminated"
    );
}

#[test]
fn throw_catch_loop_folds_iv_nonneg_branch_and_hoists_class_init_guard() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let _mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let hundred = g.add(Op::Const(100), IrType::Int, vec![], None);
    let nz = g.add(
        Op::Cmp(CmpOp::Ne),
        IrType::Int,
        vec![hundred, zero],
        Some(1),
    );
    let div_g = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![entry, nz], Some(1));
    let bound = g.add(
        Op::Div,
        IrType::Int,
        with_guard_token(vec![n, hundred], div_g),
        Some(1),
    );

    let header = g.add(Op::Region, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));

    // `if (i >= 0)` at loop header (executes before loop exit check) with
    // `Guard(ClassInitTest)` on true arm.
    let cmp_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![i_phi, zero], Some(7));
    let if_ge0 = g.add(Op::If, IrType::Control, vec![header, cmp_ge0], Some(7));
    let t_arm = g.add(Op::Proj(0), IrType::Control, vec![if_ge0], None);
    let f_arm = g.add(Op::Proj(1), IrType::Control, vec![if_ge0], None);

    let ev_test = g.add(
        Op::ClassInitTest {
            state_addr: 0xDEAD_7000,
            initialized: 0,
        },
        IrType::Int,
        vec![t_arm],
        Some(8),
    );
    let ev_guard = g.add(
        Op::Guard { bci: 8 },
        IrType::Void,
        vec![t_arm, ev_test],
        Some(8),
    );
    let s_throw = g.add(Op::Add, IrType::Int, vec![s_phi, one], Some(9));
    let arm_merge = g.add(Op::Merge, IrType::Control, vec![t_arm, f_arm], Some(10));
    let s_next = g.add(
        Op::Phi,
        IrType::Int,
        vec![arm_merge, s_throw, s_phi],
        Some(10),
    );
    let cmp_loop = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![i_phi, bound], Some(5));
    let if_loop = g.add(Op::If, IrType::Control, vec![arm_merge, cmp_loop], Some(5));
    let exit_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_loop], None);
    let body_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_loop], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(11));

    g.set_input(header, 1, body_ctrl);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, s_phi], Some(12));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let ev_si = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(header, ev_si);
    g.set_node_frame_snapshot(ev_guard, ev_si);

    optimize(&mut g);
    let has_in_body_ev_guard = g.nodes.iter().any(|n| {
        n.op != Op::Dead
            && matches!(
                n.op,
                Op::ClassInitTest {
                    state_addr: 0xDEAD_7000,
                    ..
                }
            )
            && n.inputs.first().copied() != Some(entry)
    });
    assert!(
        !has_in_body_ev_guard,
        "after i >= 0 folds & prunes, ClassInitTest event guard must hoist to preheader"
    );
}

#[test]
fn pointer_chasing_getfield_loop_unrolls_via_deopt_reads() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let head = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let off_x = g.add(Op::Const(16), IrType::Int, vec![], None);
    let off_next = g.add(Op::Const(24), IrType::Int, vec![], None);

    let header = g.add(Op::Region, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![header, head, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, mem0, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let ld_x = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, mem_phi, p_phi, off_x],
        Some(7),
    );
    let ld_next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, ld_x, p_phi, off_next],
        Some(8),
    );
    let s_next = g.add(Op::Add, IrType::Int, vec![s_phi, ld_x], Some(9));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(10));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(p_phi, 2, ld_next);
    g.set_input(mem_phi, 2, ld_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(11));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        7,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        8,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![],
        vec![],
    ));
    let _ = with_guard_token;

    optimize(&mut g);
    let live_loads = g
        .nodes
        .iter()
        .filter(|n| n.op != Op::Dead && matches!(n.op, Op::Load(_)))
        .count();
    assert!(
        live_loads > 2,
        "pointer-chasing Op::Load loop should main/post unroll (live loads: {live_loads})"
    );
}

#[test]
fn throw_catch_invariant_class_init_and_instanceof_ifs_hoist_and_retire() {
    let (name_ptr, name_len) =
        cratonvm_jit::intern_typecheck_target_with_finality("java/lang/RuntimeException", None, false);
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let hundred = g.add(Op::Const(100), IrType::Int, vec![], None);
    let nz = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![hundred, zero], Some(1));
    let div_g = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![entry, nz], Some(1));
    let bound = g.add(
        Op::Div,
        IrType::Int,
        with_guard_token(vec![n, hundred], div_g),
        Some(1),
    );

    let header = g.add(Op::Region, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));

    let cmp_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![i_phi, zero], Some(7));
    let if_ge0 = g.add(Op::If, IrType::Control, vec![header, cmp_ge0], Some(7));
    let t_arm = g.add(Op::Proj(0), IrType::Control, vec![if_ge0], None);
    let f_arm = g.add(Op::Proj(1), IrType::Control, vec![if_ge0], None);

    let ex = g.add(
        Op::IndyRootRef {
            slot_addr: 0xDEAD_8000,
        },
        IrType::Ref,
        vec![t_arm],
        Some(8),
    );
    let ev_test = g.add(
        Op::ClassInitTest {
            state_addr: 0xDEAD_7000,
            initialized: 0,
        },
        IrType::Int,
        vec![t_arm],
        Some(8),
    );
    let cmp_ev = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ev_test, zero], Some(8));
    let if_ev = g.add(Op::If, IrType::Control, vec![t_arm, cmp_ev], Some(8));
    let t_ev = g.add(Op::Proj(0), IrType::Control, vec![if_ev], None);
    let f_ev = g.add(Op::Proj(1), IrType::Control, vec![if_ev], None);
    let _throw_ev = g.add(Op::Throw, IrType::Void, vec![f_ev, mem0, ex], Some(8));

    let inst = g.add(
        Op::InstanceOf {
            name_ptr: name_ptr as usize,
            name_len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![t_ev, mem0, ex],
        Some(9),
    );
    let cmp_inst = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![inst, zero], Some(9));
    let if_inst = g.add(Op::If, IrType::Control, vec![t_ev, cmp_inst], Some(9));
    let t_inst = g.add(Op::Proj(0), IrType::Control, vec![if_inst], None);
    let f_inst = g.add(Op::Proj(1), IrType::Control, vec![if_inst], None);
    let _throw_inst = g.add(Op::Throw, IrType::Void, vec![f_inst, mem0, ex], Some(9));

    let s_throw = g.add(Op::Add, IrType::Int, vec![s_phi, one], Some(10));
    let arm_merge = g.add(Op::Merge, IrType::Control, vec![t_inst, f_arm], Some(11));
    let s_next = g.add(
        Op::Phi,
        IrType::Int,
        vec![arm_merge, s_throw, s_phi],
        Some(11),
    );
    let cmp_loop = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![i_phi, bound], Some(5));
    let if_loop = g.add(Op::If, IrType::Control, vec![arm_merge, cmp_loop], Some(5));
    let exit_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_loop], None);
    let body_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_loop], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(12));

    g.set_input(header, 1, body_ctrl);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, s_phi], Some(13));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let si = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(header, si);
    g.set_node_frame_snapshot(if_ev, si);
    g.set_node_frame_snapshot(if_inst, si);

    let despec = cratonvm_jit::deopt::DespecRegistry::new();
    cratonvm_jit::ir_optimize::optimize_with(
        &mut g,
        cratonvm_jit::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.throwCatch:(I)I",
            osr_route: false,
        },
    );
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Region),
        "invariant ClassInitTest + InstanceOf exit-ifs must hoist to preheader so counting loop retires"
    );
}

#[test]
fn putref_store_loop_unrolls_4x_with_per_copy_frames_and_chained_mem() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let ps = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let o = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let off_ref = g.add(Op::Const(1), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, mem0, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx1 = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(10));
    let ps_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, ps, idx1],
        Some(14),
    );
    let idx2 = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(18));
    let o_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, ps_elem, o, idx2],
        Some(21),
    );
    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![body, o_elem, ps_elem, off_ref, o_elem],
        Some(22),
    );
    g.field_rows.insert(store, (16, true, b'L'));
    g.synthetic_field_access_pcs.insert(22);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(mem_phi, 2, store);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![ps, o, n, i_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        14,
        vec![ps, o, n, i_phi],
        vec![ps, idx1],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        21,
        vec![ps, o, n, i_phi],
        vec![ps_elem, o, idx2],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        22,
        vec![ps, o, n, i_phi],
        vec![ps_elem, o_elem],
        vec![],
    ));

    optimize(&mut g);

    assert_eq!(
        g.partially_unrolled_headers.len(),
        2,
        "putRef loop must unroll into [post, main]: {:?}",
        g.partially_unrolled_headers
    );
    assert!(
        g.strip_mined_inner_headers.is_empty(),
        "store loop must not be strip-mined"
    );
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main loop header");

    let main_iv = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::Phi && nd.ty == IrType::Int && nd.input_opt(0) == Some(main_header))
        .expect("main IV phi");
    let step_node = &g.nodes[main_iv.inputs[2] as usize];
    assert_eq!(step_node.op, Op::Add);
    assert!(
        step_node
            .inputs
            .iter()
            .any(|&x| g.node_opt(x).is_some_and(|c| c.op == Op::Const(4))),
        "putRef loop must unroll 4x (got step inputs {:?})",
        step_node.inputs
    );

    let main_mem_phi_id = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, nd)| {
            (nd.op == Op::Phi && nd.ty == IrType::Memory && nd.input_opt(0) == Some(main_header))
                .then_some(id as NodeId)
        })
        .expect("main memory phi");

    // Walk backward from main_mem_phi's back edge and confirm all 4 stores are
    // strictly chained with distinct per-copy snapshots and preserved rows.
    let mut chain_stores = Vec::new();
    let mut cur = g.nodes[main_mem_phi_id as usize].inputs[2];
    while cur != main_mem_phi_id {
        let nd = &g.nodes[cur as usize];
        if nd.op == Op::Store(MemKind::Ref) {
            assert_eq!(nd.bytecode_pc, Some(22));
            assert_eq!(g.field_rows.get(&cur).copied(), Some((16, true, b'L')));
            chain_stores.push(cur);
        }
        cur = nd.inputs[1];
    }
    assert_eq!(chain_stores.len(), 4, "expected 4 chained stores in main");
    let snaps: Vec<u32> = chain_stores
        .iter()
        .map(|s| g.nodes[*s as usize].frame_snapshot.expect("per-copy frame"))
        .collect();
    let uniq: std::collections::HashSet<u32> = snaps.iter().copied().collect();
    assert_eq!(uniq.len(), 4, "each store copy needs its own snapshot");
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-putref").is_ok());
}

#[test]
fn aastore_loop_unrolls_4x_with_chained_mem_and_per_copy_frames() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let dst = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let o = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, mem0, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx2 = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(10));
    let o_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, o, idx2],
        Some(14),
    );
    let idx1 = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(18));
    let astore = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![body, o_elem, dst, idx1, o_elem],
        Some(22),
    );
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(mem_phi, 2, astore);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![dst, o, n, i_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        14,
        vec![dst, o, n, i_phi],
        vec![o, idx2],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        22,
        vec![dst, o, n, i_phi],
        vec![dst, idx1, o_elem],
        vec![],
    ));

    optimize(&mut g);

    assert_eq!(g.partially_unrolled_headers.len(), 2);
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main loop header");
    let main_mem_phi_id = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, nd)| {
            (nd.op == Op::Phi && nd.ty == IrType::Memory && nd.input_opt(0) == Some(main_header))
                .then_some(id as NodeId)
        })
        .expect("main memory phi");

    let mut chain_stores = Vec::new();
    let mut cur = g.nodes[main_mem_phi_id as usize].inputs[2];
    while cur != main_mem_phi_id {
        let nd = &g.nodes[cur as usize];
        if nd.op == Op::ArrayStore(MemKind::Ref) {
            chain_stores.push(cur);
        }
        cur = nd.inputs[1];
    }
    assert_eq!(chain_stores.len(), 4, "expected 4 chained aastores in main");
    let snaps: std::collections::HashSet<u32> = chain_stores
        .iter()
        .map(|s| g.nodes[*s as usize].frame_snapshot.expect("per-copy frame"))
        .collect();
    assert_eq!(snaps.len(), 4);
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-aastore").is_ok());
}

#[test]
fn non_null_store_loop_keeps_pc_and_unrolls_4x_not_16x() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let off_ref = g.add(Op::Const(0), IrType::Int, vec![], None);
    let obj = g.add(
        Op::ConstClass {
            holder_class_id: 7,
            cp_idx: 5,
            slot_addr: 0,
        },
        IrType::Ref,
        vec![entry, mem0],
        Some(1),
    );

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, obj, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![body, mem_phi, obj, off_ref, val],
        Some(12),
    );
    g.field_rows.insert(store, (8, true, b'L'));
    g.synthetic_field_access_pcs.insert(12);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(15));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(mem_phi, 2, store);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(20));

    g.push_safepoint(SafepointSnapshot::new(1, vec![val, n], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![val, n, obj, i_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        12,
        vec![val, n, obj, i_phi],
        vec![obj, val],
        vec![],
    ));

    optimize(&mut g);

    assert_eq!(g.partially_unrolled_headers.len(), 2);
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main header");
    let main_iv = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::Phi && nd.ty == IrType::Int && nd.input_opt(0) == Some(main_header))
        .expect("main IV phi");
    assert!(
        g.nodes[main_iv.inputs[2] as usize]
            .inputs
            .iter()
            .any(|&x| g.node_opt(x).is_some_and(|c| c.op == Op::Const(4))),
        "store loop must unroll 4x even when store_cannot_deopt is true"
    );
    let live_stores: Vec<NodeId> = g
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(id, nd)| {
            (nd.op == Op::Store(MemKind::Ref)).then_some(id as NodeId)
        })
        .collect();
    assert_eq!(live_stores.len(), 5, "4 main stores + 1 post store");
    for s in live_stores {
        assert_eq!(
            g.nodes[s as usize].bytecode_pc,
            Some(12),
            "every cloned store must keep its pc so inline gated putfield admits it"
        );
        assert_eq!(g.field_rows.get(&s).copied(), Some((8, true, b'L')));
    }
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-nonnull-store").is_ok());
}

#[test]
fn serial_whole_heap_putfield_and_aastore_execute_inline_and_outline_legacy() {
    use cratonvm_jit::ir_lower::lower;
    use cratonvm_jit::ir_schedule::schedule;
    use cratonvm_jit_api::JitRuntimeHelpers;
    use cratonvm_types::{
        ARRAY_DATA_OFFSET, ARRAY_LENGTH_OFFSET, CARD_SHIFT, COMPACT_HEADER_SIZE,
        FIELD_CELL_PAYLOAD64_OFFSET, FIELD_CELL_TAG_OBJECT, GC_FLAGS_BYTE_OFFSET,
        GC_FLAG_COMPACT, GC_FLAG_OLD_GEN, HEADER_SIZE, NUM_SLOTS_OFFSET, SLOT_SIZE,
    };
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

    #[repr(align(16))]
    struct FakeHullView([usize; 32]);

    #[repr(C, align(512))]
    struct AlignedHeap {
        cards: [u8; 64],
        obj_compact_old: [u64; 8],
        obj_legacy_old: [u64; 8],
        obj_compact_young: [u64; 8],
        arr_old: [u64; 8],
        val: [u64; 4],
    }

    static PRE_GATE: AtomicU8 = AtomicU8::new(0);
    static POST_GATE: AtomicU8 = AtomicU8::new(1);
    static HELPER_CALLS: AtomicUsize = AtomicUsize::new(0);
    static WIDE_OPEN: [AtomicUsize; 6] = [
        AtomicUsize::new(0x1000),
        AtomicUsize::new(usize::MAX),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ];

    unsafe extern "C" fn count_helper(_vm: i64, _a: i64, _b: i64, _c: i64) {
        HELPER_CALLS.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn type_check_ok(_vm: i64, _a: i64, _v: i64) -> i64 {
        0
    }
    unsafe extern "C" fn write_barrier_ok(_vm: i64, _mark: i64, _v: i64) {}
    unsafe extern "C" fn record_throw_bci(_bci: i64) {}
    unsafe extern "C" fn zero_stub(_vm: i64) -> i64 {
        0
    }
    unsafe extern "C" fn stack_floor_stub() -> i64 {
        0
    }
    unsafe extern "C" fn deopt_stub(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        i64::MIN
    }
    unsafe extern "C" fn unexpected_stub() {
        panic!("unexpected runtime helper call in serial_whole_heap test");
    }

    let mut heap = Box::new(AlignedHeap {
        cards: [0; 64],
        obj_compact_old: [0; 8],
        obj_legacy_old: [0; 8],
        obj_compact_young: [0; 8],
        arr_old: [0; 8],
        val: [0; 4],
    });
    let hull_lo = (&heap.obj_compact_old as *const _ as usize) & !((1usize << CARD_SHIFT) - 1);
    let cards_ptr = heap.cards.as_mut_ptr();
    let mut view = Box::new(FakeHullView([0; 32]));
    view.0[0] = 0x5745_4956_4452_4143; // CARD_VIEW_MAGIC
    view.0[32 / 8] = 8; // CARD_VIEW_FLAG_WHOLE_HEAP
    view.0[152 / 8] = hull_lo; // CARD_VIEW_HULL_LO
    view.0[160 / 8] = 64usize << CARD_SHIFT; // CARD_VIEW_HULL_LEN
    view.0[168 / 8] = (cards_ptr as usize).wrapping_neg(); // CARD_VIEW_HULL_BUF_NEG

    let unexp = unexpected_stub as *const () as usize;
    let helpers = JitRuntimeHelpers {
        putfield_object: count_helper as *const () as usize,
        aastore: count_helper as *const () as usize,
        aastore_type_check: type_check_ok as *const () as usize,
        write_barrier: write_barrier_ok as *const () as usize,
        satb_pre_write_barrier: unexp,
        throw_aioobe: unexp,
        throw_exception: unexp,
        jit_npe_with_action: unexp,
        dispatch_threw: unexp,
        tlab_cursor_offset_in_thread: 0,
        tlab_end_offset_in_thread: 8,
        class_id_offset_in_obj: 0,
        self_call_stack_guard: zero_stub as *const () as usize,
        region_bounds_addr: WIDE_OPEN.as_ptr() as usize,
        read_bounds_addr: WIDE_OPEN.as_ptr() as usize,
        native_stack_floor_fn: stack_floor_stub as *const () as usize,
        service_callee_deopt: deopt_stub as *const () as usize,
        set_throw_bci: record_throw_bci as *const () as usize,
        jit_card_table_addr: (&*view as *const FakeHullView) as usize,
        jit_card_old_base: hull_lo,
        jit_card_old_end: hull_lo + (64usize << CARD_SHIFT),
        ref_store_pre_gate: (&PRE_GATE as *const AtomicU8) as usize,
        ref_store_post_gate: (&POST_GATE as *const AtomicU8) as usize,
        ref_store_post_young_floor: 0,
        ref_store_post_skip_mask: usize::from(GC_FLAG_OLD_GEN),
        ..Default::default()
    };
    let dummy_vm = [0u64; 16];
    let call_jit = |m: &cratonvm_jit::CompiledMethod, args: &[i64]| unsafe {
        if m.needs_context() {
            m.try_call_with_context(dummy_vm.as_ptr() as i64, args)
        } else {
            m.try_call(args)
        }
    };

    // 1. Putfield graph (synthetic pc -> field_rows -> emits putfield_card_arm with outlined legacy_shape).
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let base = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let val = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let off = g.add(Op::Const(0), IrType::Int, vec![], None);
    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem, base, off, val],
        Some(10),
    );
    g.field_rows
        .insert(store, (COMPACT_HEADER_SIZE as u32, true, b'L'));
    g.synthetic_field_access_pcs.insert(10);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(14));
    g.push_safepoint(SafepointSnapshot::new(0, vec![base, val], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(10, vec![base, val], vec![base, val], vec![]));
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "pre-lower").is_ok());

    let sched = schedule(&g);
    let compiled_put = lower(&g, &sched, 2, 2, &helpers).expect("lower putfield");

    if !cratonvm_types::narrow_oop::narrow_oops_enabled() {
        unsafe {
            let p_compact = heap.obj_compact_old.as_mut_ptr() as *mut u8;
            *p_compact.add(GC_FLAGS_BYTE_OFFSET) = GC_FLAG_COMPACT | GC_FLAG_OLD_GEN;
            let p_legacy = heap.obj_legacy_old.as_mut_ptr() as *mut u8;
            *p_legacy.add(GC_FLAGS_BYTE_OFFSET) = GC_FLAG_OLD_GEN;
            std::ptr::write_unaligned(p_legacy.add(NUM_SLOTS_OFFSET) as *mut u32, 2);
            let p_young = heap.obj_compact_young.as_mut_ptr() as *mut u8;
            *p_young.add(GC_FLAGS_BYTE_OFFSET) = GC_FLAG_COMPACT;

            let val_addr = heap.val.as_ptr() as usize as u64;
            HELPER_CALLS.store(0, Ordering::SeqCst);

            // Compact old receiver: stores inline, marks card, zero helper calls.
            let c_idx = ((p_compact as usize) - hull_lo) >> CARD_SHIFT;
            heap.cards[c_idx] = 0;
            assert!(call_jit(&compiled_put, &[p_compact as i64, val_addr as i64]).is_ok());
            assert_eq!(HELPER_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(
                std::ptr::read_unaligned(p_compact.add(COMPACT_HEADER_SIZE) as *const u64),
                val_addr
            );
            assert_eq!(heap.cards[c_idx], 1);

            // Legacy old receiver: runs outlined legacy_shape, stores Value cell, marks card.
            let l_idx = ((p_legacy as usize) - hull_lo) >> CARD_SHIFT;
            heap.cards[l_idx] = 0;
            assert!(call_jit(&compiled_put, &[p_legacy as i64, val_addr as i64]).is_ok());
            assert_eq!(HELPER_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(
                std::ptr::read_unaligned(p_legacy.add(HEADER_SIZE) as *const u64),
                u64::from(FIELD_CELL_TAG_OBJECT)
            );
            assert_eq!(
                std::ptr::read_unaligned(
                    p_legacy.add(HEADER_SIZE + FIELD_CELL_PAYLOAD64_OFFSET) as *const u64
                ),
                val_addr
            );
            assert_eq!(heap.cards[l_idx], 1);

            // Young compact receiver: stores inline, leaves young card untouched.
            let y_idx = ((p_young as usize) - hull_lo) >> CARD_SHIFT;
            heap.cards[y_idx] = 0;
            assert!(call_jit(&compiled_put, &[p_young as i64, val_addr as i64]).is_ok());
            assert_eq!(HELPER_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(
                std::ptr::read_unaligned(p_young.add(COMPACT_HEADER_SIZE) as *const u64),
                val_addr
            );
            assert_eq!(heap.cards[y_idx], 0);
            let _ = SLOT_SIZE;
        }
    }

    // 2. Aastore graph with whole-heap serial barrier.
    let mut ga = Graph::empty(3);
    let start = ga.add(Op::Start, IrType::Control, vec![], None);
    ga.entry = start;
    let ctrl = ga.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = ga.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = ga.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = ga.add(Op::Param(1), IrType::Int, vec![start], None);
    let val = ga.add(Op::Param(2), IrType::Ref, vec![start], None);
    let _ast = ga.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem, arr, idx, val],
        Some(10),
    );
    ga.exit = ga.add(Op::Return, IrType::Void, vec![ctrl], Some(14));
    ga.push_safepoint(SafepointSnapshot::new(0, vec![arr, idx, val], vec![], vec![]));
    ga.push_safepoint(SafepointSnapshot::new(
        10,
        vec![arr, idx, val],
        vec![arr, idx, val],
        vec![],
    ));
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&ga, "pre-lower").is_ok());
    let sched_a = schedule(&ga);
    let compiled_aa = lower(&ga, &sched_a, 3, 3, &helpers).expect("lower aastore");

    if !cratonvm_types::narrow_oop::narrow_oops_enabled() {
        unsafe {
            let p_arr = heap.arr_old.as_mut_ptr() as *mut u8;
            *p_arr.add(GC_FLAGS_BYTE_OFFSET) = GC_FLAG_OLD_GEN;
            std::ptr::write_unaligned(p_arr.add(ARRAY_LENGTH_OFFSET) as *mut u32, 4);
            let val_addr = heap.val.as_ptr() as usize as u64;
            let a_idx = ((p_arr as usize) - hull_lo) >> CARD_SHIFT;
            heap.cards[a_idx] = 0;
            HELPER_CALLS.store(0, Ordering::SeqCst);
            assert!(call_jit(&compiled_aa, &[p_arr as i64, 1, val_addr as i64]).is_ok());
            assert_eq!(HELPER_CALLS.load(Ordering::SeqCst), 0);
            assert_eq!(
                std::ptr::read_unaligned(p_arr.add(ARRAY_DATA_OFFSET + 8) as *const u64),
                val_addr
            );
            assert_eq!(heap.cards[a_idx], 1);
        }
    }

    drop(view);
}

#[test]
fn box_safepoint_only_pure_add_loop_unrolls_16x() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c1000 = g.add(Op::Const(1000), IrType::Int, vec![], None);
    let c128 = g.add(Op::Const(128), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // `v` feeds `s_next` AND safepoint-only `idx = v + 128` (and `tag = v ^ 128`),
    // matching spliced `Integer.valueOf(i + 1000)` frame leftovers.
    let v = g.add(Op::Add, IrType::Int, vec![i_phi, c1000], Some(10));
    let idx = g.add(Op::Add, IrType::Int, vec![v, c128], Some(12));
    let tag = g.add(Op::Xor, IrType::Int, vec![v, c128], Some(12));
    let s_next = g.add(Op::Add, IrType::Int, vec![s_phi, v], Some(14));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(18));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(22));

    g.push_safepoint(SafepointSnapshot::new(4, vec![n, i_phi, s_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(
        12,
        vec![n, i_phi, s_phi],
        vec![idx, tag],
        vec![],
    ));

    optimize(&mut g);

    assert_eq!(
        g.partially_unrolled_headers.len(),
        2,
        "pure loop with safepoint-only Add/Xor must unroll into [post, main]: {:?}",
        g.partially_unrolled_headers
    );
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main loop header");
    let main_iv = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::Phi && nd.ty == IrType::Int && nd.input_opt(0) == Some(main_header))
        .expect("main IV phi");
    assert!(
        g.nodes[main_iv.inputs[2] as usize]
            .inputs
            .iter()
            .any(|&x| g.node_opt(x).is_some_and(|c| c.op == Op::Const(16))),
        "expected 16x unroll factor, got step {:?}",
        g.nodes[main_iv.inputs[2] as usize].inputs
    );
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-box-16x").is_ok());
}

#[test]
fn listget_guard_licensing_load_unrolls_4x_with_per_copy_frames() {
    let build_listget = |license_load: bool| {
        let mut g = Graph::empty(2);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
        let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
        let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
        let one = g.add(Op::Const(1), IrType::Int, vec![], None);
        let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
        let off_val = g.add(Op::Const(16), IrType::Int, vec![], None);

        let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
        let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
        let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
        let mem_phi = g.add(
            Op::Phi,
            IrType::Memory,
            vec![header, mem0, NO_NODE],
            Some(4),
        );
        let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
        let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
        let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
        let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

        let idx = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(8));
        let elem = g.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![body, mem_phi, arr, idx],
            Some(10),
        );
        let exact = g.add(
            Op::ExactClassIs { class_id: 7 },
            IrType::Int,
            vec![elem],
            Some(14),
        );
        let guard = g.add(Op::Guard { bci: 14 }, IrType::Void, vec![body, exact], Some(14));
        let ld_inputs = if license_load {
            vec![body, elem, elem, off_val, guard]
        } else {
            vec![body, elem, elem, off_val]
        };
        let ld_val = g.add(Op::Load(MemKind::Int), IrType::Int, ld_inputs, Some(18));
        let sum_next = g.add(Op::Add, IrType::Int, vec![sum_phi, ld_val], Some(22));
        let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
        g.set_input(header, 1, body);
        g.set_input(i_phi, 2, i_next);
        g.set_input(sum_phi, 2, sum_next);
        g.set_input(mem_phi, 2, ld_val);
        g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum_phi], Some(30));

        g.push_safepoint(SafepointSnapshot::new(
            4,
            vec![arr, n, i_phi, sum_phi],
            vec![],
            vec![],
        ));
        g.push_safepoint(SafepointSnapshot::new(
            10,
            vec![arr, n, i_phi, sum_phi],
            vec![arr, idx],
            vec![],
        ));
        let g_snap = g.safepoints.len() as u32;
        g.push_safepoint(SafepointSnapshot::new(
            14,
            vec![arr, n, i_phi, sum_phi, elem],
            vec![elem],
            vec![],
        ));
        g.set_node_frame_snapshot(guard, g_snap);
        g.push_safepoint(SafepointSnapshot::new(
            18,
            vec![arr, n, i_phi, sum_phi, elem],
            vec![elem],
            vec![],
        ));
        g
    };

    // Licensed Guard(ExactClassIs) -> Load(Int) unrolls 4x with per-copy frames.
    let mut g = build_listget(true);
    optimize(&mut g);
    assert_eq!(g.partially_unrolled_headers.len(), 2);
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main loop header");
    let main_iv = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::Phi && nd.ty == IrType::Int && nd.input_opt(0) == Some(main_header))
        .expect("main IV phi");
    assert!(
        g.nodes[main_iv.inputs[2] as usize]
            .inputs
            .iter()
            .any(|&x| g.node_opt(x).is_some_and(|c| c.op == Op::Const(4))),
        "listGet guard loop must unroll 4x"
    );
    let main_mem_phi_id = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, nd)| {
            (nd.op == Op::Phi && nd.ty == IrType::Memory && nd.input_opt(0) == Some(main_header))
                .then_some(id as NodeId)
        })
        .expect("main memory phi");
    let mut chain_loads = Vec::new();
    let mut chain_guards = Vec::new();
    let mut cur = g.nodes[main_mem_phi_id as usize].inputs[2];
    while cur != main_mem_phi_id {
        let nd = &g.nodes[cur as usize];
        if nd.op == Op::Load(MemKind::Int) {
            let guard_id = nd.inputs[4];
            assert_eq!(g.nodes[guard_id as usize].op, Op::Guard { bci: 14 });
            assert_eq!(g.nodes[guard_id as usize].bytecode_pc, Some(14));
            chain_guards.push(guard_id);
            chain_loads.push(cur);
        }
        cur = nd.inputs[1];
    }
    assert_eq!(chain_loads.len(), 4);
    let guard_snaps: std::collections::HashSet<u32> = chain_guards
        .iter()
        .map(|&gid| {
            g.nodes[gid as usize]
                .frame_snapshot
                .expect("guard snapshot")
        })
        .collect();
    assert_eq!(
        guard_snaps.len(),
        4,
        "each Guard copy needs its own snapshot"
    );
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-listget-guard").is_ok());

    // An unlicensed Guard unrolls too: in a reads-only loop a Guard off the
    // memory chain is admitted (each copy deopts with its own frame and there
    // is no write to replay); the graph must still verify.
    let mut g_unlicensed = build_listget(false);
    optimize(&mut g_unlicensed);
    assert!(
        !g_unlicensed.partially_unrolled_headers.is_empty(),
        "a reads-only loop's unlicensed Guard unrolls in deopt_mpu"
    );
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(
        &g_unlicensed,
        "wave3-listget-unlicensed"
    )
    .is_ok());
}

#[test]
fn tiny_readonly_load_loop_unrolls_8x_with_per_copy_frames() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let head = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let off_v = g.add(Op::Const(16), IrType::Int, vec![], None);
    let off_next = g.add(Op::Const(24), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![header, head, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, mem0, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let ld_v = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, mem_phi, p_phi, off_v],
        Some(10),
    );
    let ld_next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, ld_v, p_phi, off_next],
        Some(14),
    );
    let s_next = g.add(Op::Add, IrType::Int, vec![s_phi, ld_v], Some(18));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(20));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(p_phi, 2, ld_next);
    g.set_input(mem_phi, 2, ld_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(24));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![p_phi],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        14,
        vec![head, n, i_phi, s_phi, p_phi],
        vec![p_phi],
        vec![],
    ));

    optimize(&mut g);

    assert_eq!(g.partially_unrolled_headers.len(), 2);
    let main_header = g
        .partially_unrolled_headers
        .iter()
        .copied()
        .find(|&h| g.nodes[h as usize].bytecode_pc.is_none())
        .expect("main loop header");
    let main_iv = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::Phi && nd.ty == IrType::Int && nd.input_opt(0) == Some(main_header))
        .expect("main IV phi");
    assert!(
        g.nodes[main_iv.inputs[2] as usize]
            .inputs
            .iter()
            .any(|&x| g.node_opt(x).is_some_and(|c| c.op == Op::Const(8))),
        "tiny read-only Op::Load loop must unroll 8x (got {:?})",
        g.nodes[main_iv.inputs[2] as usize].inputs
    );
    let main_mem_phi_id = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, nd)| {
            (nd.op == Op::Phi && nd.ty == IrType::Memory && nd.input_opt(0) == Some(main_header))
                .then_some(id as NodeId)
        })
        .expect("main memory phi");
    let mut chained_ref_loads = Vec::new();
    let mut cur = g.nodes[main_mem_phi_id as usize].inputs[2];
    while cur != main_mem_phi_id {
        let nd = &g.nodes[cur as usize];
        if nd.op == Op::Load(MemKind::Ref) {
            chained_ref_loads.push(cur);
        }
        cur = nd.inputs[1];
    }
    assert_eq!(chained_ref_loads.len(), 8);
    let snaps: std::collections::HashSet<u32> = chained_ref_loads
        .iter()
        .map(|&lid| g.nodes[lid as usize].frame_snapshot.expect("per-copy snap"))
        .collect();
    assert_eq!(snaps.len(), 8);
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "wave3-getfield-8x").is_ok());
}

#[test]
fn sync_coarsened_per_copy_static_loads_and_stores_collapse_without_orphaning_snapshots() {
    let mut g = Graph::empty(128);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n_param = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.direct_static_fields = vec![(9, 0)];

    // Base unnamed snapshots at bci 13 and bci 18 (e.g. post-loop remainder).
    g.push_safepoint(SafepointSnapshot::new(13, vec![n_param], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(18, vec![n_param], vec![], vec![]));

    let mut mem = mem0;
    for copy in 0..16usize {
        let ld = g.add(
            Op::LoadStatic {
                class_id: 9,
                field_index: 0,
                type_tag: b'I',
                is_volatile: false,
            },
            IrType::Int,
            vec![entry, mem],
            Some(13),
        );
        let ld_sp = g.safepoints.len() as u32;
        g.push_safepoint(SafepointSnapshot::new(
            13,
            vec![n_param, zero],
            vec![],
            vec![],
        ));
        assert!(g.set_node_frame_snapshot(ld, ld_sp));

        let sum = g.add(Op::Add, IrType::Int, vec![ld, one], Some(15));
        let st = g.add(
            Op::StoreStatic {
                class_id: 9,
                field_index: 0,
                type_tag: b'I',
                is_volatile: false,
            },
            IrType::Memory,
            vec![entry, ld, sum],
            Some(18),
        );
        let st_sp = g.safepoints.len() as u32;
        g.push_safepoint(SafepointSnapshot::new(
            18,
            vec![n_param, sum],
            vec![],
            vec![],
        ));
        assert!(g.set_node_frame_snapshot(st, st_sp));
        mem = st;
        let _ = copy;
    }
    // Separate post-loop block keeping bci 13 and 18 emitted in `node_bcis`.
    let cond = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![n_param, zero], None);
    let iff = g.add(Op::If, IrType::Control, vec![entry, cond], None);
    let p_true = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let p_false = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let post_ld = g.add(
        Op::LoadStatic {
            class_id: 9,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![p_false, mem],
        Some(13),
    );
    let post_st = g.add(
        Op::StoreStatic {
            class_id: 9,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Memory,
        vec![p_false, post_ld, zero],
        Some(18),
    );
    let _ = post_st;
    let join = g.add(Op::Merge, IrType::Control, vec![p_true, p_false], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![join, n_param], Some(30));

    optimize(&mut g);

    let result = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(
        result.is_ok(),
        "collapsed coarsened static stores must prune orphaned per-copy frames: {result:?}"
    );
}

#[test]
fn lambda_all_linear_loop_retires_before_unroll_when_class_predicate_plants_none() {
    let (name_ptr, name_len) =
        cratonvm_jit::intern_typecheck_target_with_finality("T$LambdaInc", Some(77), true);
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let func = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![header, zero_l, NO_NODE], Some(4));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, mem0, NO_NODE],
        Some(4),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![body, mem_phi, func],
        Some(8),
    );
    let inc = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(12));
    let wide = g.add(Op::I2L, IrType::Long, vec![inc], Some(14));
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, wide], Some(15));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(18));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, cast);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(22));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![func, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        8,
        vec![func, n, i_phi, s_phi],
        vec![func],
        vec![],
    ));

    let despec = cratonvm_jit::deopt::DespecRegistry::default();
    cratonvm_jit::ir_optimize::optimize_with(
        &mut g,
        cratonvm_jit::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "T.lambda(I)J",
            osr_route: false,
        },
    );

    assert!(
        g.partially_unrolled_headers.is_empty(),
        "lambda loop must retire rather than 16x unroll: {:?}",
        g.partially_unrolled_headers
    );
    assert!(
        !g.nodes.iter().any(|nd| nd.op == Op::Phi),
        "lambda accumulator loop must collapse to closed form"
    );
    assert!(cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize").is_ok());
}

#[test]
fn sb_append_hoists_metadata_forwards_count_and_elides_reset_bounds_checks() {
    let mut g = Graph::empty(40);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let eight = g.add(Op::Const(8), IrType::Int, vec![], None);
    let fifteen = g.add(Op::Const(15), IrType::Int, vec![], None);
    let sixty_four = g.add(Op::Const(64), IrType::Int, vec![], None);
    let ninety_seven = g.add(Op::Const(97), IrType::Int, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let f_val = g.add(Op::Const(0), IrType::Int, vec![], None);
    let f_cnt = g.add(Op::Const(1), IrType::Int, vec![], None);
    let f_cod = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Pre-loop `new StringBuilder(64)` triggers `preheader_may_trap` in the generic length arm.
    let sb = g.add(
        Op::New {
            class_id: 24,
            num_fields: 3,
        },
        IrType::Ref,
        vec![entry, mem0],
        Some(2),
    );
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![sb, n, zero, zero_l],
        vec![],
        vec![],
    ));

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(10));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(10));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, sb, NO_NODE], Some(10));

    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, loop_cmp], Some(12));
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(14));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], Some(30));

    g.push_safepoint(SafepointSnapshot::new(
        14,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));

    let sb_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![sb, null_ref], None);
    let sb_ng = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, sb_ne],
        Some(14),
    );
    g.set_node_frame_snapshot(sb_ng, 1);
    let sb_ex = g.add(Op::ExactClassIs { class_id: 24 }, IrType::Int, vec![sb], None);
    let sb_eg = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, sb_ex],
        Some(14),
    );
    g.set_node_frame_snapshot(sb_eg, 1);

    let masked_i = g.add(Op::And, IrType::Int, vec![i_phi, fifteen], None);
    let ch_raw = g.add(Op::Add, IrType::Int, vec![ninety_seven, masked_i], None);
    let ch = g.add(Op::I2C, IrType::Int, vec![ch_raw], None);
    let hi = g.add(Op::UShr, IrType::Int, vec![ch, eight], None);
    let hi_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![hi, zero], None);
    let hi_g = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, hi_eq0],
        Some(14),
    );
    g.set_node_frame_snapshot(hi_g, 1);

    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, mem_phi, sb, f_cod, sb_eg],
        Some(14),
    );
    let c_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], None);
    let cg = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, c_eq0],
        Some(14),
    );
    g.set_node_frame_snapshot(cg, 1);

    let val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, sb, f_val, sb_eg],
        Some(14),
    );
    let v_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null_ref], None);
    let vg = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, v_ne],
        Some(14),
    );
    g.set_node_frame_snapshot(vg, 1);

    let cnt = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, mem_phi, sb, f_cnt, sb_eg],
        Some(14),
    );
    let cap = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![body, mem_phi, val, vg],
        Some(14),
    );
    let cnt_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![cnt, zero], None);
    let ge0_g = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, cnt_ge0],
        Some(14),
    );
    g.set_node_frame_snapshot(ge0_g, 1);
    let cnt_lt_cap = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![cnt, cap], None);
    let lt_cap_g = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, cnt_lt_cap],
        Some(14),
    );
    g.set_node_frame_snapshot(lt_cap_g, 1);

    let arr_st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body, mem_phi, val, cnt, ch],
        Some(14),
    );
    g.set_node_frame_snapshot(arr_st, 1);
    let next_cnt = g.add(Op::Add, IrType::Int, vec![cnt, one], None);
    let cnt_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![body, arr_st, sb, f_cnt, next_cnt],
        Some(14),
    );
    g.set_node_frame_snapshot(cnt_st, 1);

    let len1 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, cnt_st, sb, f_cnt, sb_eg],
        Some(18),
    );
    let len_ne_64 = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![len1, sixty_four], None);
    let reset_if = g.add(Op::If, IrType::Control, vec![body, len_ne_64], Some(18));
    let arm_keep = g.add(Op::Proj(0), IrType::Control, vec![reset_if], None);
    let arm_reset = g.add(Op::Proj(1), IrType::Control, vec![reset_if], None);

    g.push_safepoint(SafepointSnapshot::new(
        22,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let len2 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![arm_reset, cnt_st, sb, f_cnt, sb_eg],
        Some(22),
    );
    let len2_l = g.add(Op::I2L, IrType::Long, vec![len2], None);
    let s_true = g.add(Op::Add, IrType::Long, vec![s_phi, len2_l], None);
    let cnt2 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![arm_reset, cnt_st, sb, f_cnt, sb_eg],
        Some(22),
    );
    let ge0_2 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![cnt2, zero], None);
    let ge0_2_g = g.add(
        Op::Guard { bci: 22 },
        IrType::Void,
        vec![arm_reset, ge0_2],
        Some(22),
    );
    g.set_node_frame_snapshot(ge0_2_g, 2);
    let rst_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![arm_reset, cnt_st, sb, f_cnt, zero],
        Some(22),
    );
    g.set_node_frame_snapshot(rst_st, 2);

    let join = g.add(Op::Merge, IrType::Control, vec![arm_keep, arm_reset], Some(26));
    let s_join = g.add(Op::Phi, IrType::Long, vec![join, s_phi, s_true], Some(26));
    let mem_join = g.add(Op::Phi, IrType::Memory, vec![join, cnt_st, rst_st], Some(26));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(28));

    g.push_safepoint(SafepointSnapshot::new(
        2,
        vec![n, zero, zero_l],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        18,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));

    g.set_input(hdr, 1, join);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_join);
    g.set_input(mem_phi, 2, mem_join);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(30));

    let despec = cratonvm_jit::deopt::DespecRegistry::default();
    cratonvm_jit::ir_optimize::optimize_with(
        &mut g,
        cratonvm_jit::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "T.sbAppend(I)J",
            osr_route: false,
        },
    );

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(
        vr.is_ok(),
        "sbAppend optimized graph must pass ir_verify: {:?}",
        vr.err()
    );
    let stray_loads: Vec<_> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, nd)| matches!(nd.op, Op::Load(_)) && nd.input_opt(0) != Some(entry))
        .map(|(id, nd)| (id, nd.op.clone(), nd.inputs.to_vec()))
        .collect();
    assert!(
        stray_loads.is_empty(),
        "all StringBuilder metadata and count loads must be hoisted/forwarded out of the loop, found: {:?}",
        stray_loads
    );
    assert!(
        !g.nodes
            .iter()
            .any(|nd| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) != Some(entry)),
        "all in-loop StringBuilder guards (< 0, < 64, coder == 0, hi == 0, val != null) must be eliminated"
    );
    let arr_store = g
        .nodes
        .iter()
        .find(|nd| nd.op == Op::ArrayStore(MemKind::Byte))
        .expect("ArrayStore remains");
    let store_idx = g
        .node_opt(arr_store.inputs[3])
        .expect("store index node");
    assert_eq!(
        store_idx.op,
        Op::And,
        "ArrayStore index must be masked by 63 for check_elim"
    );
    assert!(
        store_idx
            .inputs
            .iter()
            .any(|&inp| g.node_opt(inp).is_some_and(|n| n.op == Op::Const(63))),
        "ArrayStore index mask must be 63"
    );
}

#[test]
fn merge_switch_phi_consts_full_jump_threads_and_removes_switch() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));

    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let km1 = g.add(Op::Const(-1), IrType::Int, vec![], None);
    let k10 = g.add(Op::Const(10), IrType::Int, vec![], None);
    let k20 = g.add(Op::Const(20), IrType::Int, vec![], None);
    let k99 = g.add(Op::Const(99), IrType::Int, vec![], None);

    let cmp1 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p0, k1], Some(1));
    let if1 = g.add(Op::If, IrType::Control, vec![ctrl, cmp1], Some(1));
    let t0 = g.add(Op::Proj(0), IrType::Control, vec![if1], Some(1));
    let f0 = g.add(Op::Proj(1), IrType::Control, vec![if1], Some(1));

    let cmp2 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p1, k2], Some(2));
    let if2 = g.add(Op::If, IrType::Control, vec![f0, cmp2], Some(2));
    let t1 = g.add(Op::Proj(0), IrType::Control, vec![if2], Some(2));
    let f1 = g.add(Op::Proj(1), IrType::Control, vec![if2], Some(2));

    let merge = g.add(Op::Merge, IrType::Control, vec![t0, t1, f1], Some(3));
    let sel = g.add(Op::Phi, IrType::Int, vec![merge, k0, k1, km1], Some(3));
    let sw = g.add(
        Op::Switch { low: 0, high: 1 },
        IrType::Control,
        vec![merge, sel],
        Some(4),
    );
    let sw0 = g.add(Op::Proj(0), IrType::Control, vec![sw], Some(4));
    let sw1 = g.add(Op::Proj(1), IrType::Control, vec![sw], Some(4));
    let sw_def = g.add(Op::Proj(2), IrType::Control, vec![sw], Some(4));

    let v0 = g.add(Op::Add, IrType::Int, vec![p0, k10], Some(5));
    let v1 = g.add(Op::Add, IrType::Int, vec![p0, k20], Some(6));
    let vdef = g.add(Op::Add, IrType::Int, vec![p1, k99], Some(7));

    let ret_m = g.add(Op::Merge, IrType::Control, vec![sw0, sw1, sw_def], Some(8));
    let ret_v = g.add(Op::Phi, IrType::Int, vec![ret_m, v0, v1, vdef], Some(8));
    let ret = g.add(Op::Return, IrType::Void, vec![ret_m, ret_v], Some(9));
    g.exit = ret;

    optimize(&mut g);

    assert!(
        cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize").is_ok(),
        "post-optimize graph must pass ir_verify after full switch jump-threading"
    );
    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op != Op::Dead && matches!(n.op, Op::Switch { .. })),
        "Op::Switch must be eliminated when all Merge edges supply constant selectors"
    );
    assert_eq!(g.nodes[ret as usize].op, Op::Return);
}

#[test]
fn merge_switch_phi_consts_preserves_memory_and_value_phis_and_shared_targets() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));

    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let km1 = g.add(Op::Const(-1), IrType::Int, vec![], None);
    let k10 = g.add(Op::Const(10), IrType::Int, vec![], None);
    let k20 = g.add(Op::Const(20), IrType::Int, vec![], None);
    let k55 = g.add(Op::Const(55), IrType::Int, vec![], None);
    let k99 = g.add(Op::Const(99), IrType::Int, vec![], None);

    let cmp1 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p0, k1], Some(1));
    let if1 = g.add(Op::If, IrType::Control, vec![ctrl, cmp1], Some(1));
    let t0 = g.add(Op::Proj(0), IrType::Control, vec![if1], Some(1));
    let f0 = g.add(Op::Proj(1), IrType::Control, vec![if1], Some(1));

    // Busy arm on `t0`: store anchored before the join; both `t0` and `t1` jump to case 0.
    let st0 = g.add(
        Op::StoreStatic {
            class_id: 77,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Memory,
        vec![t0, mem, k10],
        Some(10),
    );
    let v0 = g.add(Op::Add, IrType::Int, vec![p0, k10], Some(10));

    let cmp2 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p1, k2], Some(2));
    let if2 = g.add(Op::If, IrType::Control, vec![f0, cmp2], Some(2));
    let t1 = g.add(Op::Proj(0), IrType::Control, vec![if2], Some(2));
    let f1 = g.add(Op::Proj(1), IrType::Control, vec![if2], Some(2));
    let v1 = g.add(Op::Add, IrType::Int, vec![p0, k20], Some(11));

    let merge = g.add(Op::Merge, IrType::Control, vec![t0, t1, f1], Some(15));
    let sel = g.add(Op::Phi, IrType::Int, vec![merge, k0, k0, km1], Some(15));
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![merge, st0, mem, mem],
        Some(15),
    );
    let val_phi = g.add(Op::Phi, IrType::Int, vec![merge, v0, v1, k99], Some(15));

    let sw = g.add(
        Op::Switch { low: 0, high: 1 },
        IrType::Control,
        vec![merge, sel],
        Some(20),
    );
    let sw0 = g.add(Op::Proj(0), IrType::Control, vec![sw], Some(20));
    let sw1 = g.add(Op::Proj(1), IrType::Control, vec![sw], Some(20));
    let sw_def = g.add(Op::Proj(2), IrType::Control, vec![sw], Some(20));

    let st_case0 = g.add(
        Op::StoreStatic {
            class_id: 78,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Memory,
        vec![sw0, mem_phi, val_phi],
        Some(30),
    );

    let rejoin = g.add(Op::Merge, IrType::Control, vec![sw0, sw1, sw_def], Some(40));
    let mem_post = g.add(
        Op::Phi,
        IrType::Memory,
        vec![rejoin, st_case0, mem_phi, mem_phi],
        Some(40),
    );
    let val_post = g.add(
        Op::Phi,
        IrType::Int,
        vec![rejoin, val_phi, k55, val_phi],
        Some(40),
    );
    let ld_post = g.add(
        Op::LoadStatic {
            class_id: 77,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![rejoin, mem_post],
        Some(50),
    );
    let res = g.add(Op::Add, IrType::Int, vec![ld_post, val_post], Some(50));
    let ret = g.add(Op::Return, IrType::Void, vec![rejoin, res], Some(60));
    g.exit = ret;

    g.push_safepoint(SafepointSnapshot::new(10, vec![p0, p1], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(
        20,
        vec![p0, p1, sel, val_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        30,
        vec![p0, val_phi, sel],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        50,
        vec![p0, val_phi],
        vec![],
        vec![],
    ));

    optimize(&mut g);

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize ir_verify failed: {:?}", vr.err());
    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op != Op::Dead && matches!(n.op, Op::Switch { .. })),
        "Op::Switch must be eliminated when all edges map to case 0 / default"
    );
    assert!(
        g.nodes.iter().any(|n| n.op != Op::Dead
            && matches!(n.op, Op::StoreStatic { class_id: 78, .. })),
        "case-0 StoreStatic must stay live"
    );
    assert!(
        g.nodes.iter().any(|n| n.op != Op::Dead
            && matches!(n.op, Op::LoadStatic { class_id: 77, .. })),
        "post-rejoin LoadStatic must stay live reading merged memory"
    );
}

#[test]
fn merge_switch_phi_consts_partial_threads_constants_leaving_residual_switch() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let p_dyn = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));

    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let k3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let k100 = g.add(Op::Const(100), IrType::Int, vec![], None);
    let k200 = g.add(Op::Const(200), IrType::Int, vec![], None);
    let k300 = g.add(Op::Const(300), IrType::Int, vec![], None);

    let cmp1 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p0, k1], Some(1));
    let if1 = g.add(Op::If, IrType::Control, vec![ctrl, cmp1], Some(1));
    let t0 = g.add(Op::Proj(0), IrType::Control, vec![if1], Some(1));
    let f0 = g.add(Op::Proj(1), IrType::Control, vec![if1], Some(1));

    let cmp2 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p1, k2], Some(2));
    let if2 = g.add(Op::If, IrType::Control, vec![f0, cmp2], Some(2));
    let t1 = g.add(Op::Proj(0), IrType::Control, vec![if2], Some(2));
    let f1 = g.add(Op::Proj(1), IrType::Control, vec![if2], Some(2));

    let merge = g.add(Op::Merge, IrType::Control, vec![t0, t1, f1], Some(3));
    let sel = g.add(Op::Phi, IrType::Int, vec![merge, k0, k1, p_dyn], Some(3));
    let val = g.add(
        Op::Phi,
        IrType::Int,
        vec![merge, k100, k200, k300],
        Some(3),
    );
    let sw = g.add(
        Op::Switch { low: 0, high: 1 },
        IrType::Control,
        vec![merge, sel],
        Some(4),
    );
    let sw0 = g.add(Op::Proj(0), IrType::Control, vec![sw], Some(4));
    let sw1 = g.add(Op::Proj(1), IrType::Control, vec![sw], Some(4));
    let sw_def = g.add(Op::Proj(2), IrType::Control, vec![sw], Some(4));

    let v0 = g.add(Op::Add, IrType::Int, vec![val, k1], Some(5));
    let v1 = g.add(Op::Add, IrType::Int, vec![val, k2], Some(6));
    let v2 = g.add(Op::Add, IrType::Int, vec![val, k3], Some(7));

    let ret_m = g.add(Op::Merge, IrType::Control, vec![sw0, sw1, sw_def], Some(8));
    let ret_v = g.add(Op::Phi, IrType::Int, vec![ret_m, v0, v1, v2], Some(8));
    let ret = g.add(Op::Return, IrType::Void, vec![ret_m, ret_v], Some(9));
    g.exit = ret;

    optimize(&mut g);

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize ir_verify failed: {:?}", vr.err());
    let live_sw = g
        .nodes
        .iter()
        .find(|n| n.op != Op::Dead && matches!(n.op, Op::Switch { .. }))
        .expect("residual Op::Switch must survive for non-constant Param edge");
    assert_eq!(
        live_sw.inputs[1], p_dyn,
        "residual Op::Switch selector must fold directly to Param(2)"
    );
    assert!(
        g.nodes.iter().any(|n| n.op == Op::Merge
            && n.inputs.contains(&t0)
            && n.inputs.contains(&sw0)),
        "constant edge t0 must jump-thread into a landing Merge with case 0"
    );
    assert!(
        g.nodes.iter().any(|n| n.op == Op::Merge
            && n.inputs.contains(&t1)
            && n.inputs.contains(&sw1)),
        "constant edge t1 must jump-thread into a landing Merge with case 1"
    );
}

#[test]
fn schedule_clusters_unrolled_array_load_mask_i2l_add_chains() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let i = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let acc0 = g.add(Op::Param(2), IrType::Long, vec![start], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let mask_ff = g.add(Op::Const(0xFF), IrType::Int, vec![], None);

    let idx0 = g.add(Op::Add, IrType::Int, vec![i, c2], Some(1));
    let idx1 = g.add(Op::Add, IrType::Int, vec![i, c3], Some(2));
    let ld0 = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![entry, mem0, arr, idx0],
        Some(1),
    );
    let m0 = g.add(Op::And, IrType::Int, vec![ld0, mask_ff], Some(1));
    let w0 = g.add(Op::I2L, IrType::Long, vec![m0], Some(1));
    let sum0 = g.add(Op::Add, IrType::Long, vec![acc0, w0], Some(1));

    let ld1 = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![entry, mem0, arr, idx1],
        Some(2),
    );
    let m1 = g.add(Op::And, IrType::Int, vec![ld1, mask_ff], Some(2));
    let w1 = g.add(Op::I2L, IrType::Long, vec![m1], Some(2));
    let sum1 = g.add(Op::Add, IrType::Long, vec![sum0, w1], Some(2));

    let ret = g.add(Op::Return, IrType::Void, vec![entry, sum1], Some(3));
    g.exit = ret;

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "pre-schedule");
    assert!(vr.is_ok(), "pre-schedule ir_verify failed: {:?}", vr.err());

    let sched = cratonvm_jit::ir_schedule::schedule(&g);
    let blk_idx = sched.node_to_block[ld0 as usize];
    assert_eq!(sched.node_to_block[ld1 as usize], blk_idx);
    let order = &sched.blocks[blk_idx].nodes;
    let pos = |n: NodeId| {
        order
            .iter()
            .position(|&x| x == n)
            .unwrap_or_else(|| panic!("node {n} missing from block {blk_idx}: {order:?}"))
    };
    assert!(
        pos(ld0) < pos(m0) && pos(m0) < pos(w0) && pos(w0) < pos(sum0),
        "copy 0 chain must execute in order: {order:?}"
    );
    assert!(
        pos(sum0) < pos(ld1),
        "copy 0 pure kill chain must drain before copy 1 ArrayLoad(Byte): {order:?}"
    );
    assert!(
        pos(ld0) < pos(idx1) && pos(idx1) < pos(ld1),
        "zero-kill copy 1 index op must defer past copy 0 ArrayLoad: {order:?}"
    );
    assert!(
        pos(ld1) < pos(m1) && pos(m1) < pos(w1) && pos(w1) < pos(sum1),
        "copy 1 chain must execute in order: {order:?}"
    );
}

#[test]
fn schedule_sinks_header_body_only_pure_ops_into_loop_body() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let arr = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(1023), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let b_body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let b_exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(12));

    let masked = g.add(Op::And, IrType::Int, vec![i_phi, mask], Some(8));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![b_body, mem0, arr, masked],
        Some(8),
    );
    let sum_next = g.add(Op::Add, IrType::Int, vec![sum_phi, elem], Some(8));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], Some(8));

    g.set_input(hdr, 1, b_body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(sum_phi, 2, sum_next);

    let ret = g.add(Op::Return, IrType::Void, vec![b_exit, sum_phi], Some(12));
    g.exit = ret;

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![n, arr, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        8,
        vec![n, arr, i_phi, sum_phi],
        vec![],
        vec![],
    ));

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "pre-schedule");
    assert!(vr.is_ok(), "pre-schedule ir_verify failed: {:?}", vr.err());

    let sched = cratonvm_jit::ir_schedule::schedule(&g);
    let hdr_blk = sched.node_to_block[hdr as usize];
    let body_blk = sched.node_to_block[b_body as usize];
    assert_ne!(hdr_blk, body_blk, "header and loop body must be distinct blocks");
    assert_eq!(
        sched.node_to_block[cmp as usize], hdr_blk,
        "header branch compare must remain in header block"
    );
    assert_eq!(
        sched.node_to_block[masked as usize], body_blk,
        "body-only header pure mask op must sink from header into loop body"
    );
    assert_eq!(
        sched.node_to_block[i_next as usize], body_blk,
        "body-only header IV increment feeding back-edge must sink into loop body"
    );
}

#[test]
fn canonicalize_commutative_consts_moves_constants_to_rhs() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let z = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let k_61 = g.add(Op::Const(0x61), IrType::Int, vec![], None);
    let k_13 = g.add(Op::Const(13), IrType::Int, vec![], None);
    let k_xor = g.add(Op::Const(0x55), IrType::Int, vec![], None);
    let k_or = g.add(Op::Const(0x100), IrType::Int, vec![], None);

    let add_c_lhs = g.add(Op::Add, IrType::Int, vec![k_61, x], Some(1));
    let mul_c_lhs = g.add(Op::Mul, IrType::Int, vec![k_13, z], Some(2));
    let xor_c_lhs = g.add(Op::Xor, IrType::Int, vec![k_xor, add_c_lhs], Some(3));
    let or_c_lhs = g.add(Op::Or, IrType::Int, vec![k_or, mul_c_lhs], Some(4));
    let combined = g.add(Op::Add, IrType::Int, vec![xor_c_lhs, or_c_lhs], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![entry, combined], Some(6));

    optimize(&mut g);

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize ir_verify failed: {:?}", vr.err());

    let mut saw_rhs_61 = false;
    for nd in &g.nodes {
        if nd.op == Op::Dead || !matches!(nd.ty, IrType::Int | IrType::Long) {
            continue;
        }
        if matches!(nd.op, Op::Add | Op::Mul | Op::And | Op::Or | Op::Xor) && nd.inputs.len() == 2 {
            let lhs_const = matches!(g.nodes[nd.inputs[0] as usize].op, Op::Const(_));
            let rhs_const = matches!(g.nodes[nd.inputs[1] as usize].op, Op::Const(_));
            assert!(
                !(lhs_const && !rhs_const),
                "commutative binop {:?} still has Const on LHS: {:?}",
                nd.op,
                nd.inputs
            );
            if nd.op == Op::Add
                && matches!(g.nodes[nd.inputs[1] as usize].op, Op::Const(0x61))
                && !lhs_const
            {
                saw_rhs_61 = true;
            }
        }
    }
    assert!(
        saw_rhs_61,
        "expected Op::Add(_, Const(0x61)) after commutative constant canonicalization"
    );
}

#[test]
fn main_post_unroll_partially_unrolls_single_block_guarded_unbox_loop() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let arr_refs = g.add(Op::Param(1), IrType::Ref, vec![start], None);

    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let c5 = g.add(Op::Const(5), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let c11 = g.add(Op::Const(11), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(1023), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let b_body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(10));
    let b_exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

    let masked_idx = g.add(Op::And, IrType::Int, vec![i_phi, mask], Some(10));
    let elem_ref = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![b_body, mem0, arr_refs, masked_idx],
        Some(10),
    );
    let cls = g.add(
        Op::ExactClassIs { class_id: 7 },
        IrType::Int,
        vec![elem_ref],
        Some(12),
    );
    let _guard = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![b_body, cls], Some(12));
    let unboxed = g.add(
        Op::Unbox {
            op: cratonvm_jit::ir::UnboxOp::IntValue,
            class_id: 7,
        },
        IrType::Int,
        vec![b_body, mem0, elem_ref],
        Some(14),
    );
    let t1 = g.add(Op::Add, IrType::Int, vec![unboxed, c3], Some(14));
    let t2 = g.add(Op::Mul, IrType::Int, vec![t1, c5], Some(14));
    let t3 = g.add(Op::Xor, IrType::Int, vec![t2, masked_idx], Some(14));
    let t4 = g.add(Op::Add, IrType::Int, vec![t3, c7], Some(14));
    let t5 = g.add(Op::Mul, IrType::Int, vec![t4, c11], Some(14));
    let t6 = g.add(Op::Xor, IrType::Int, vec![t5, i_phi], Some(14));
    let sum_next = g.add(Op::Add, IrType::Int, vec![sum_phi, t6], Some(14));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], Some(16));

    g.set_input(hdr, 1, b_body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(sum_phi, 2, sum_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![b_exit, sum_phi], Some(20));

    for bci in [4, 10, 12, 14] {
        g.push_safepoint(SafepointSnapshot::new(
            bci,
            vec![n, arr_refs, i_phi, sum_phi],
            vec![],
            vec![],
        ));
    }

    let despec = cratonvm_jit::deopt::DespecRegistry::default();
    cratonvm_jit::ir_optimize::optimize_with(
        &mut g,
        cratonvm_jit::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "T.guardedUnboxLoop(I[Ljava/lang/Integer;)I",
            osr_route: false,
        },
    );

    let vr = cratonvm_jit::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize ir_verify failed: {:?}", vr.err());
    assert!(
        !g.partially_unrolled_headers.is_empty(),
        "guarded Unbox+ArrayLoad loop must main/post partial-unroll"
    );
    let guard_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::Guard { .. }))
        .count();
    let unbox_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::Unbox { .. }))
        .count();
    assert!(
        guard_count >= 5 && unbox_count >= 5,
        "expected 4x unrolled main loop + post loop (guards={guard_count}, unboxes={unbox_count})"
    );
}
