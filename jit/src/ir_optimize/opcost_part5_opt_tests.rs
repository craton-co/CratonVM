// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::deopt::DespecRegistry;
use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot, NO_NODE};

#[test]
fn late_retire_accumulator_loop_retires_before_late_unroll() {
    // Counting loop that carries a redundant in-loop Guard(ExactClassIs) which
    // `w7_trap_free_preheader` hoists out in the late pipeline, leaving a pure
    // linear accumulator loop. It must retire to closed form instead of being
    // 16x-unrolled by the late `unroll_in_yielding_iota`.
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let one_l = g.add(Op::Const(1), IrType::Long, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![c0, NO_NODE], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero_i, NO_NODE], Some(10));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![header, zero_l, NO_NODE], Some(10));
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![obj, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(header, sp10);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(12));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // In-body invariant guard over `obj`: blocks early `retire_accumulator_loops`,
    // then `w7_trap_free_preheader` hoists it to `c0` before late `unroll_in_yielding_iota`.
    let exact = g.add(
        Op::ExactClassIs { class_id: 42 },
        IrType::Int,
        vec![obj],
        Some(15),
    );
    let guard = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![body, exact], Some(15));
    g.push_safepoint(SafepointSnapshot::new(
        15,
        vec![obj, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let sp15 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(guard, sp15);

    let next_s = g.add(Op::Add, IrType::Long, vec![s_phi, one_l], Some(18));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one_i], Some(20));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, next_i);
    g.set_input(s_phi, 2, next_s);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(25));

    let despec = DespecRegistry::default();
    optimize_with(
        &mut g,
        OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.throwCatch:(I)J",
            osr_route: false,
        },
    );

    assert!(
        loop_headers(&g).is_empty(),
        "expected simplified counting loop to retire completely with zero loop headers, got {:?}",
        loop_headers(&g)
    );
    crate::ir_verify::verify_graph_at_phase(&g, "late_retire_before_unroll")
        .expect("IR must verify after late loop retirement");
}

fn build_ref_store_loop(use_array_store: bool, chain_memory: bool) -> (Graph, NodeId, NodeId) {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let dst = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let src = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let f_off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![dst, src, n, i_phi],
        vec![],
        vec![],
    ));
    let sp4 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(header, sp4);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(6));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx_dst = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(10));
    let idx_src = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(12));

    let store_node = if use_array_store {
        let val = g.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![body, mem_phi, src, idx_src],
            Some(14),
        );
        g.push_safepoint(SafepointSnapshot::new(
            14,
            vec![dst, src, n, i_phi],
            vec![],
            vec![],
        ));
        let sp14 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(val, sp14);

        let st_mem = if chain_memory { val } else { mem_phi };
        let st = g.add(
            Op::ArrayStore(MemKind::Ref),
            IrType::Memory,
            vec![body, st_mem, dst, idx_dst, val],
            Some(16),
        );
        g.push_safepoint(SafepointSnapshot::new(
            16,
            vec![dst, src, n, i_phi],
            vec![val],
            vec![],
        ));
        let sp16 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(st, sp16);
        st
    } else {
        let recv = g.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![body, mem_phi, dst, idx_dst],
            Some(14),
        );
        g.push_safepoint(SafepointSnapshot::new(
            14,
            vec![dst, src, n, i_phi],
            vec![],
            vec![],
        ));
        let sp14 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(recv, sp14);

        let val = g.add(
            Op::ArrayLoad(MemKind::Ref),
            IrType::Ref,
            vec![body, recv, src, idx_src],
            Some(15),
        );
        g.push_safepoint(SafepointSnapshot::new(
            15,
            vec![dst, src, n, i_phi],
            vec![recv],
            vec![],
        ));
        let sp15 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(val, sp15);

        let st_mem = if chain_memory { val } else { mem_phi };
        let st = g.add(
            Op::Store(MemKind::Ref),
            IrType::Memory,
            vec![body, st_mem, recv, f_off, val],
            Some(16),
        );
        g.push_safepoint(SafepointSnapshot::new(
            16,
            vec![dst, src, n, i_phi],
            vec![recv, val],
            vec![],
        ));
        let sp16 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(st, sp16);
        st
    };

    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(20));
    g.set_input(header, 1, body);
    g.set_input(mem_phi, 2, store_node);
    g.set_input(i_phi, 2, next_i);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(25));
    (g, header, mem_phi)
}

#[test]
fn main_post_unrolls_putref_and_aastore_single_block_loops_cleanly() {
    for (use_array_store, label) in [(false, "putRef"), (true, "aastore")] {
        let (mut g, _hdr, _mem_phi) = build_ref_store_loop(use_array_store, true);
        let unrolled = unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true);
        assert!(unrolled, "{label}: single-block ref-store loop must unroll");
        assert_eq!(
            g.partially_unrolled_headers.len(),
            2,
            "{label}: expected [post, main] headers"
        );

        let main_hdr = g.partially_unrolled_headers[1];
        let main_mem_phi = g
            .nodes
            .iter()
            .enumerate()
            .find_map(|(id, n)| {
                (n.op == Op::Phi && n.ty == IrType::Memory && n.input_opt(0) == Some(main_hdr))
                    .then_some(id as NodeId)
            })
            .expect("main loop must carry a Memory phi");

        // Verify linear memory chain around the 4x unrolled main loop:
        // main_mem_phi <- back <- ... <- main_mem_phi.
        let mut chain_len = 0usize;
        let mut cur = g.nodes[main_mem_phi as usize].inputs[2];
        while cur != main_mem_phi {
            let n = &g.nodes[cur as usize];
            assert!(
                n.frame_snapshot.is_some(),
                "{label}: main-loop memory node n{cur} ({:?}) must carry per-copy frame_snapshot",
                n.op
            );
            let slot = crate::ir::memory_token_slot(n).expect("memory node must have token slot");
            cur = n.inputs[slot];
            chain_len += 1;
            assert!(chain_len <= 16, "{label}: cycle in main memory chain");
        }
        let expected_chain = if use_array_store { 8 } else { 12 };
        assert_eq!(
            chain_len, expected_chain,
            "{label}: expected 4x unrolled single memory chain length"
        );

        crate::ir_verify::verify_graph_at_phase(&g, label)
            .unwrap_or_else(|e| panic!("{label}: IR verification failed: {e:?}"));
    }
}

#[test]
fn main_post_refuses_store_loop_with_off_chain_deopt_node() {
    let (mut g, header, mem_phi) = build_ref_store_loop(true, false);
    // Add an unserialized deopt-capable ArrayLoad(Int) reading `mem_phi` and
    // feeding its own loop-carried sum Phi rather than feeding the store chain.
    let i_phi = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, n)| {
            (n.op == Op::Phi && n.ty == IrType::Int && n.input_opt(0) == Some(header))
                .then_some(id as NodeId)
        })
        .expect("iv phi");
    let iff = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, n)| (n.op == Op::If && n.input_opt(0) == Some(header)).then_some(id as NodeId))
        .expect("header if");
    let body = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, n)| (n.op == Op::Proj(0) && n.input_opt(0) == Some(iff)).then_some(id as NodeId))
        .expect("body proj");
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let extra_arr = g.add(Op::Param(3), IrType::Ref, vec![g.entry], None);
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let extra_idx = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(15));
    let off_chain_read = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body, mem_phi, extra_arr, extra_idx],
        Some(15),
    );
    let n_param = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, n)| (n.op == Op::Param(2)).then_some(id as NodeId))
        .expect("param 2");
    g.push_safepoint(SafepointSnapshot::new(
        15,
        vec![extra_arr, n_param, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    let sp15 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(off_chain_read, sp15);
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, off_chain_read], Some(15));
    g.set_input(sum_phi, 2, next_sum);
    g.set_input(g.exit, 1, sum_phi);

    let unrolled = unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true);
    assert!(
        !unrolled,
        "aastore loop with unserialized off-chain deopt-capable ArrayLoad must be refused safely"
    );
}

#[test]
fn trap_free_unrolled_main_loop_drops_copy_snapshots_and_dead_iv_offsets() {
    // Build a `charAt`-style loop whose in-body Guard(idx & 63 < len >> coder)
    // is present when early/late unroll runs, OR hoisted by `w7` later:
    // verify both at unroll-time (trap-free `Add`/`StrCharDecode` clones carry
    // no copy frames) and after `w7` + `drop_unnamed_copy_frames` + DCE (all
    // copy snapshots holding `iv + 1/2/3` and dead `iv + k` nodes vanish).
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let coder = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![val, n],
        vec![],
        vec![],
    ));
    let sp10 = (g.safepoints.len() - 1) as u32;
    let region = g.add(Op::Merge, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, sp10);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(12));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Pre-unroll trap-capable Guard at bci 16, plus trap-free StrCharDecode at bci 18.
    let neg1 = g.add(Op::Const(-1), IrType::Int, vec![], None);
    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(16));
    let cmp_bnd = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![idx_mask, neg1], Some(16));
    let g_bnd = g.add(
        Op::Guard { bci: 16 },
        IrType::Void,
        vec![body, cmp_bnd],
        Some(16),
    );
    g.push_safepoint(SafepointSnapshot::new(
        16,
        vec![val, n, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    let sp16 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(g_bnd, sp16);

    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, val, val, idx_mask, coder, g_bnd],
        Some(18),
    );
    g.push_safepoint(SafepointSnapshot::new(
        18,
        vec![val, n, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    let sp18 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(ch, sp18);

    // Also keep a `sum += alen` style accumulation or `ch` accumulation.
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, ch], Some(20));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(22));
    g.set_input(region, 1, body);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum_phi], Some(30));

    // Unroll at late round BEFORE w7 runs (simulating `optimize_context` line 300).
    assert!(unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true));
    // StrCharDecode is `op_cannot_deopt`, so bci 18 must NOT have received copy frames,
    // while Guard at bci 16 still carries copy frames prior to w7 hoisting.
    assert_eq!(
        g.safepoints.iter().filter(|sp| sp.copy_frame && sp.bci == 18).count(),
        0,
        "trap-free StrCharDecode copies must not emit copy snapshots"
    );
    let pre_hoist_guard_copies = g
        .safepoints
        .iter()
        .filter(|sp| sp.copy_frame && sp.bci == 16)
        .count();
    assert!(
        pre_hoist_guard_copies > 0,
        "expected Guard at bci 16 to carry copy frames before becoming trap-free"
    );

    // Now simulate w7 hoisting `Guard`s out of the main loop (`Const(1)`).
    let true_c = g.add(Op::Const(1), IrType::Int, vec![], None);
    for id in 0..g.nodes.len() {
        if matches!(g.nodes[id].op, Op::Guard { .. }) && g.nodes[id].input_opt(0) != Some(c0) {
            g.set_input(id as NodeId, 1, true_c);
        }
    }
    scalar_cleanup(&mut g);
    let _ = drop_unnamed_copy_frames(&mut g);
    eliminate_dead_nodes(&mut g);

    assert_eq!(
        g.safepoints.iter().filter(|sp| sp.copy_frame).count(),
        0,
        "all copy snapshots must be stripped in trap-free unrolled loop"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "trap_free_charat_copy_frames_stripped")
        .expect("IR must verify after stripping copy frames from trap-free unrolled loop");
}

#[test]
fn hoist_loop_indy_root_refs_lets_retire_accumulator_loop_succeed() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n_param = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let l1 = g.add(Op::Const(1), IrType::Long, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(4));
    let sum = g.add(Op::Phi, IrType::Long, vec![region, l0], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n_param], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(4));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(4));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(4));
    let _indy = g.add(
        Op::IndyRootRef {
            slot_addr: 0x1000_0000,
        },
        IrType::Ref,
        vec![back],
        None,
    );
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(10));
    let next_sum = g.add(Op::Add, IrType::Long, vec![sum, l1], Some(12));
    g.set_inputs(region, vec![ctrl0, back]);
    g.set_inputs(iv, vec![region, c0, next_iv]);
    g.set_inputs(sum, vec![region, l0, next_sum]);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum], Some(20));
    g.entry = start;

    assert_eq!(
        loop_retire::retire_accumulator_loops(&mut g, None),
        0,
        "IndyRootRef hanging on back edge must block retirement before hoist"
    );
    assert_eq!(hoist_loop_indy_root_refs(&mut g, false), 1);
    assert_eq!(
        loop_retire::retire_accumulator_loops(&mut g, None),
        1,
        "loop must retire once IndyRootRef is hoisted to preheader"
    );
    assert_eq!(g.nodes[region as usize].op, Op::Dead);
}
