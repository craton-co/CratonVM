// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::SafepointSnapshot;

#[test]
fn final_typecheck_rewrites_if_cmp_eq_exact_class_is_zero_and_swaps_projs() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let exact = g.add(
        Op::ExactClassIs { class_id: 42 },
        IrType::Int,
        vec![obj],
        Some(1),
    );
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let neg = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![exact, zero], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, neg], Some(2));
    let miss_proj = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let hit_proj = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![miss_proj, hit_proj],
        Some(3),
    );
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], None);
    let c20 = g.add(Op::Const(20), IrType::Int, vec![], None);
    let phi = g.add(Op::Phi, IrType::Int, vec![join, c10, c20], Some(3));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, phi], Some(4));

    let changed = final_typecheck_fold::final_typecheck_fold(&mut g);
    assert_eq!(changed, 1);
    assert_eq!(g.nodes[iff as usize].inputs[1], exact);
    assert_eq!(g.nodes[miss_proj as usize].op, Op::Proj(1));
    assert_eq!(g.nodes[hit_proj as usize].op, Op::Proj(0));
    assert_eq!(g.nodes[neg as usize].op, Op::Dead);
}

#[test]
fn final_typecheck_folds_ne_zero_and_keeps_snapshot_cond_intact() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let exact = g.add(
        Op::ExactClassIs { class_id: 77 },
        IrType::Int,
        vec![obj],
        Some(1),
    );
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![zero, exact], Some(2));
    let eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![zero, exact], Some(3));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, eq], Some(3));
    let p0 = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(3));
    let p1 = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(3));
    let join = g.add(Op::Merge, IrType::Control, vec![p0, p1], Some(4));
    g.push_safepoint(SafepointSnapshot::new(3, vec![eq], vec![], vec![]));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, ne], Some(5));

    let changed = final_typecheck_fold::final_typecheck_fold(&mut g);
    assert_eq!(
        changed, 1,
        "Cmp(Ne, 0, ExactClassIs) should fold to ExactClassIs"
    );
    assert_eq!(g.nodes[ne as usize].op, Op::Dead);
    assert_eq!(g.nodes[g.exit as usize].inputs[1], exact);
    // `eq` is referenced by a safepoint snapshot, so `If(eq)` must NOT be rewritten.
    assert_eq!(g.nodes[iff as usize].inputs[1], eq);
    assert_eq!(g.nodes[p0 as usize].op, Op::Proj(0));
    assert_eq!(g.nodes[p1 as usize].op, Op::Proj(1));
}

#[test]
fn fold_range_redundant_masks_drops_char_mask_on_bounded_nonneg_sum() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let i = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let k15 = g.add(Op::Const(15), IrType::Int, vec![], None);
    let ka = g.add(Op::Const(i64::from(b'a')), IrType::Int, vec![], None);
    let kffff = g.add(Op::Const(0xFFFF), IrType::Int, vec![], None);
    let masked_i = g.add(Op::And, IrType::Int, vec![i, k15], None);
    let sum = g.add(Op::Add, IrType::Int, vec![masked_i, ka], None);
    let char_mask = g.add(Op::And, IrType::Int, vec![sum, kffff], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, char_mask], None);

    assert!(fold_range_redundant_masks(&mut g));
    assert_eq!(g.nodes[char_mask as usize].op, Op::Dead);
    assert_eq!(g.nodes[g.exit as usize].inputs[1], sum);
}

#[test]
fn fold_range_redundant_masks_rejects_negative_or_unbounded_masks() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let i = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let k15 = g.add(Op::Const(15), IrType::Int, vec![], None);
    let ka = g.add(Op::Const(i64::from(b'a')), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let kneg16 = g.add(Op::Const(-16), IrType::Int, vec![], None);
    let kfffe = g.add(Op::Const(0xFFFE), IrType::Int, vec![], None);
    let kffff = g.add(Op::Const(0xFFFF), IrType::Int, vec![], None);

    let masked_i = g.add(Op::And, IrType::Int, vec![i, k15], None);
    let sum = g.add(Op::Add, IrType::Int, vec![masked_i, ka], None);
    let neg_lo = g.add(Op::Sub, IrType::Int, vec![masked_i, one], None);

    let and_neg_mask = g.add(Op::And, IrType::Int, vec![sum, kneg16], None);
    let and_hole_mask = g.add(Op::And, IrType::Int, vec![sum, kfffe], None);
    let and_neg_lo = g.add(Op::And, IrType::Int, vec![neg_lo, kffff], None);
    let and_unbounded = g.add(Op::And, IrType::Int, vec![i, kffff], None);

    let s1 = g.add(
        Op::Add,
        IrType::Int,
        vec![and_neg_mask, and_hole_mask],
        None,
    );
    let s2 = g.add(Op::Add, IrType::Int, vec![and_neg_lo, and_unbounded], None);
    let total = g.add(Op::Add, IrType::Int, vec![s1, s2], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, total], None);

    assert!(!fold_range_redundant_masks(&mut g));
    assert_eq!(g.nodes[and_neg_mask as usize].op, Op::And);
    assert_eq!(g.nodes[and_hole_mask as usize].op, Op::And);
    assert_eq!(g.nodes[and_neg_lo as usize].op, Op::And);
    assert_eq!(g.nodes[and_unbounded as usize].op, Op::And);
}

#[test]
fn wave2_exact_if_nonnull_folds_exact_class_is_to_null_cmp() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    g.exact_if_nonnull.insert(obj, 77);
    let exact = g.add(
        Op::ExactClassIs { class_id: 77 },
        IrType::Int,
        vec![obj],
        Some(1),
    );
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![ctrl, exact], Some(1));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, obj], Some(2));

    let changed = final_typecheck_fold::final_typecheck_fold(&mut g);
    assert_eq!(changed, 1);
    assert_eq!(g.nodes[exact as usize].op, Op::Cmp(CmpOp::Ne));
    assert_eq!(g.nodes[guard as usize].inputs[1], exact);
}

#[test]
fn wave2_late_unroll_admits_in_loop_guard_and_diamond_loops() {
    use crate::ir::SafepointSnapshot;

    // 1. Single-block counted loop with in-loop `Op::Guard(ExactClassIs)` and `Op::Unbox`
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(7), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![arr, n], vec![], vec![]));

    let region = g.add(Op::Region, IrType::Control, vec![c0], Some(1));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let sum = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(1));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(1));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(1));
    g.push_input(region, stay);

    let idx = g.add(Op::And, IrType::Int, vec![iv, mask], Some(2));
    let elem = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![stay, mem, arr, idx], Some(2));
    let exact = g.add(Op::ExactClassIs { class_id: 42 }, IrType::Int, vec![elem], Some(3));
    let guard = g.add(Op::Guard { bci: 3 }, IrType::Void, vec![stay, exact], Some(3));
    g.push_safepoint(SafepointSnapshot::new(3, vec![arr, n, iv, sum], vec![elem], vec![]));
    let si = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(guard, si);
    g.push_safepoint(SafepointSnapshot::new(2, vec![arr, n, iv, sum], vec![], vec![]));
    let si_arr = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(elem, si_arr);
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 42,
        },
        IrType::Int,
        vec![stay, elem, elem],
        Some(4),
    );
    g.push_safepoint(SafepointSnapshot::new(4, vec![arr, n, iv, sum], vec![elem], vec![]));
    let si_u = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(unbox, si_u);
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum, unbox], Some(4));
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(5));
    g.push_input(iv, next_iv);
    g.push_input(sum, next_sum);
    g.push_input(mem, unbox);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum], Some(6));

    assert!(unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true));
    assert!(g.nodes.iter().filter(|nd| matches!(nd.op, Op::Guard { .. })).count() >= 4);
    assert!(crate::ir_verify::verify_graph_at_phase(&g, "unroll_guard").is_ok());

    // 2. Diamond counted loop (`typeCheck`-style `If(ExactClassIs)` inside loop).
    let mut dg = Graph::empty(2);
    let ds = dg.add(Op::Start, IrType::Control, vec![], Some(0));
    dg.entry = ds;
    let dc0 = dg.add(Op::Proj(0), IrType::Control, vec![ds], Some(0));
    let dm0 = dg.add(Op::Proj(1), IrType::Memory, vec![ds], Some(0));
    let darr = dg.add(Op::Param(0), IrType::Ref, vec![ds], Some(0));
    let dn = dg.add(Op::Param(1), IrType::Int, vec![ds], Some(0));
    let dzero = dg.add(Op::Const(0), IrType::Int, vec![], None);
    let done = dg.add(Op::Const(1), IrType::Int, vec![], None);
    // A mask above 15: a small pow2-1 mask defers the loop to the main/post unroller.
    let dmask = dg.add(Op::Const(31), IrType::Int, vec![], None);

    let dregion = dg.add(Op::Region, IrType::Control, vec![dc0], Some(1));
    let div = dg.add(Op::Phi, IrType::Int, vec![dregion, dzero], Some(1));
    let dsum = dg.add(Op::Phi, IrType::Int, vec![dregion, dzero], Some(1));
    let dmem = dg.add(Op::Phi, IrType::Memory, vec![dregion, dm0], Some(1));
    let dcond = dg.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![div, dn], Some(1));
    let diff = dg.add(Op::If, IrType::Control, vec![dregion, dcond], Some(1));
    let dstay = dg.add(Op::Proj(0), IrType::Control, vec![diff], Some(1));
    let dexit = dg.add(Op::Proj(1), IrType::Control, vec![diff], Some(1));

    let didx = dg.add(Op::And, IrType::Int, vec![div, dmask], Some(2));
    let delem = dg.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![dstay, dmem, darr, didx], Some(2));
    dg.push_safepoint(SafepointSnapshot::new(2, vec![darr, dn, div, dsum], vec![], vec![]));
    let dsi2 = (dg.safepoints.len() - 1) as u32;
    dg.set_node_frame_snapshot(delem, dsi2);
    let dexact = dg.add(Op::ExactClassIs { class_id: 55 }, IrType::Int, vec![delem], Some(3));
    let biff = dg.add(Op::If, IrType::Control, vec![dstay, dexact], Some(3));
    let bhit = dg.add(Op::Proj(0), IrType::Control, vec![biff], Some(3));
    let bmiss = dg.add(Op::Proj(1), IrType::Control, vec![biff], Some(3));
    let dunbox = dg.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 55,
        },
        IrType::Int,
        vec![bhit, delem, delem],
        Some(4),
    );
    dg.push_safepoint(SafepointSnapshot::new(4, vec![darr, dn, div, dsum], vec![delem], vec![]));
    let dsi4 = (dg.safepoints.len() - 1) as u32;
    dg.set_node_frame_snapshot(dunbox, dsi4);
    let merge = dg.add(Op::Merge, IrType::Control, vec![bhit, bmiss], Some(5));
    let arm_val = dg.add(Op::Phi, IrType::Int, vec![merge, dunbox, done], Some(5));
    let arm_mem = dg.add(Op::Phi, IrType::Memory, vec![merge, dunbox, delem], Some(5));
    let dnext_sum = dg.add(Op::Add, IrType::Int, vec![dsum, arm_val], Some(5));
    let dnext_iv = dg.add(Op::Add, IrType::Int, vec![div, done], Some(6));
    dg.push_input(dregion, merge);
    dg.push_input(div, dnext_iv);
    dg.push_input(dsum, dnext_sum);
    dg.push_input(dmem, arm_mem);
    dg.exit = dg.add(Op::Return, IrType::Void, vec![dexit, dsum], Some(7));

    assert!(unroll_wide_pure::unroll_in_yielding_iota(&mut dg, None, true));
    assert!(!dg.partially_unrolled_headers.is_empty());
    assert!(crate::ir_verify::verify_graph_at_phase(&dg, "unroll_diamond").is_ok());
}

#[test]
fn wave2_diamond_unroll_handles_bimorphic_class_word_guard_and_rejects_stride_gt_1() {
    // 1. Bimorphic receiver splice shape (`virt2`): `ClassWordOf` -> `If(Cmp(Eq, cw, c1))`
    //    -> `Proj(0)` / `Proj(1)` with `Guard(Cmp(Eq, cw, c2))` -> `Merge`.
    let mut dg = Graph::empty(2);
    let ds = dg.add(Op::Start, IrType::Control, vec![], Some(0));
    dg.entry = ds;
    let dc0 = dg.add(Op::Proj(0), IrType::Control, vec![ds], Some(0));
    let dm0 = dg.add(Op::Proj(1), IrType::Memory, vec![ds], Some(0));
    let darr = dg.add(Op::Param(0), IrType::Ref, vec![ds], Some(0));
    let dn = dg.add(Op::Param(1), IrType::Int, vec![ds], Some(0));
    let dzero = dg.add(Op::Const(0), IrType::Int, vec![], None);
    let done = dg.add(Op::Const(1), IrType::Int, vec![], None);
    let dtwo = dg.add(Op::Const(2), IrType::Int, vec![], None);
    // A mask above 15: a small pow2-1 mask defers the loop to the main/post unroller.
    let dmask = dg.add(Op::Const(31), IrType::Int, vec![], None);
    let c1 = dg.add(Op::Const(55), IrType::Int, vec![], None);
    let c2 = dg.add(Op::Const(56), IrType::Int, vec![], None);

    let dregion = dg.add(Op::Region, IrType::Control, vec![dc0], Some(1));
    let div = dg.add(Op::Phi, IrType::Int, vec![dregion, dzero], Some(1));
    let dsum = dg.add(Op::Phi, IrType::Int, vec![dregion, dzero], Some(1));
    let dmem = dg.add(Op::Phi, IrType::Memory, vec![dregion, dm0], Some(1));
    let dcond = dg.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![div, dn], Some(1));
    let diff = dg.add(Op::If, IrType::Control, vec![dregion, dcond], Some(1));
    let dstay = dg.add(Op::Proj(0), IrType::Control, vec![diff], Some(1));
    let dexit = dg.add(Op::Proj(1), IrType::Control, vec![diff], Some(1));

    let didx = dg.add(Op::And, IrType::Int, vec![div, dmask], Some(2));
    let delem = dg.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![dstay, dmem, darr, didx], Some(2));
    dg.push_safepoint(SafepointSnapshot::new(2, vec![darr, dn, div, dsum], vec![], vec![]));
    let dsi2 = (dg.safepoints.len() - 1) as u32;
    dg.set_node_frame_snapshot(delem, dsi2);

    let cw = dg.add(Op::ClassWordOf, IrType::Int, vec![delem], Some(3));
    let cmp1 = dg.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, c1], Some(3));
    let biff = dg.add(Op::If, IrType::Control, vec![dstay, cmp1], Some(3));
    let bhit = dg.add(Op::Proj(0), IrType::Control, vec![biff], Some(3));
    let bmiss = dg.add(Op::Proj(1), IrType::Control, vec![biff], Some(3));

    let cmp2 = dg.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, c2], Some(3));
    let guard2 = dg.add(Op::Guard { bci: 3 }, IrType::Void, vec![bmiss, cmp2], Some(3));
    dg.push_safepoint(SafepointSnapshot::new(3, vec![darr, dn, div, dsum], vec![delem], vec![]));
    let dsi3 = (dg.safepoints.len() - 1) as u32;
    dg.set_node_frame_snapshot(guard2, dsi3);

    let arm1 = dg.add(Op::Add, IrType::Int, vec![div, done], Some(4));
    let arm2 = dg.add(Op::Add, IrType::Int, vec![div, dtwo], Some(4));
    let merge = dg.add(Op::Merge, IrType::Control, vec![bhit, bmiss], Some(5));
    let arm_val = dg.add(Op::Phi, IrType::Int, vec![merge, arm1, arm2], Some(5));
    let dnext_sum = dg.add(Op::Add, IrType::Int, vec![dsum, arm_val], Some(5));
    let dnext_iv = dg.add(Op::Add, IrType::Int, vec![div, done], Some(6));
    dg.push_input(dregion, merge);
    dg.push_input(div, dnext_iv);
    dg.push_input(dsum, dnext_sum);
    dg.push_input(dmem, delem);
    dg.exit = dg.add(Op::Return, IrType::Void, vec![dexit, dsum], Some(7));

    assert!(unroll_wide_pure::unroll_in_yielding_iota(&mut dg, None, true));
    assert!(!dg.partially_unrolled_headers.is_empty());
    // 4 main copies + 1 post-loop copy = 5 ClassWordOf and 5 Guard nodes.
    assert_eq!(
        dg.nodes.iter().filter(|nd| nd.op == Op::ClassWordOf).count(),
        5
    );
    assert_eq!(
        dg.nodes
            .iter()
            .filter(|nd| matches!(nd.op, Op::Guard { .. }))
            .count(),
        5
    );
    assert!(crate::ir_verify::verify_graph_at_phase(&dg, "unroll_diamond_bimorphic").is_ok());

    // 2. Stride > 1 must be refused to prevent signed IV wrap past INT_MAX.
    let mut sg = Graph::empty(2);
    let ss = sg.add(Op::Start, IrType::Control, vec![], Some(0));
    sg.entry = ss;
    let sc0 = sg.add(Op::Proj(0), IrType::Control, vec![ss], Some(0));
    let sm0 = sg.add(Op::Proj(1), IrType::Memory, vec![ss], Some(0));
    let sarr = sg.add(Op::Param(0), IrType::Ref, vec![ss], Some(0));
    let sn = sg.add(Op::Param(1), IrType::Int, vec![ss], Some(0));
    let szero = sg.add(Op::Const(0), IrType::Int, vec![], None);
    let sone = sg.add(Op::Const(1), IrType::Int, vec![], None);
    let stwo = sg.add(Op::Const(2), IrType::Int, vec![], None);
    // A mask above 15: a small pow2-1 mask defers the loop to the main/post unroller.
    let smask = sg.add(Op::Const(31), IrType::Int, vec![], None);
    let sregion = sg.add(Op::Region, IrType::Control, vec![sc0], Some(1));
    let siv = sg.add(Op::Phi, IrType::Int, vec![sregion, szero], Some(1));
    let ssum = sg.add(Op::Phi, IrType::Int, vec![sregion, szero], Some(1));
    let smem = sg.add(Op::Phi, IrType::Memory, vec![sregion, sm0], Some(1));
    let scond = sg.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![siv, sn], Some(1));
    let siff = sg.add(Op::If, IrType::Control, vec![sregion, scond], Some(1));
    let sstay = sg.add(Op::Proj(0), IrType::Control, vec![siff], Some(1));
    let sexit = sg.add(Op::Proj(1), IrType::Control, vec![siff], Some(1));
    let sidx = sg.add(Op::And, IrType::Int, vec![siv, smask], Some(2));
    let selem = sg.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![sstay, smem, sarr, sidx], Some(2));
    sg.push_safepoint(SafepointSnapshot::new(2, vec![sarr, sn, siv, ssum], vec![], vec![]));
    let ssi2 = (sg.safepoints.len() - 1) as u32;
    sg.set_node_frame_snapshot(selem, ssi2);
    let sexact = sg.add(Op::ExactClassIs { class_id: 55 }, IrType::Int, vec![selem], Some(3));
    let sbiff = sg.add(Op::If, IrType::Control, vec![sstay, sexact], Some(3));
    let sbhit = sg.add(Op::Proj(0), IrType::Control, vec![sbiff], Some(3));
    let sbmiss = sg.add(Op::Proj(1), IrType::Control, vec![sbiff], Some(3));
    let smerge = sg.add(Op::Merge, IrType::Control, vec![sbhit, sbmiss], Some(5));
    let sarm_val = sg.add(Op::Phi, IrType::Int, vec![smerge, sone, stwo], Some(5));
    let snext_sum = sg.add(Op::Add, IrType::Int, vec![ssum, sarm_val], Some(5));
    let snext_iv = sg.add(Op::Add, IrType::Int, vec![siv, stwo], Some(6));
    sg.push_input(sregion, smerge);
    sg.push_input(siv, snext_iv);
    sg.push_input(ssum, snext_sum);
    sg.push_input(smem, selem);
    sg.exit = sg.add(Op::Return, IrType::Void, vec![sexit, ssum], Some(7));

    assert!(!unroll_wide_pure::unroll_in_yielding_iota(&mut sg, None, true));
}

#[test]
fn wave3_fold_loop_iv_bit_parity_handles_positive_wrapping_and_rejects_bad_masks() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let neg3 = g.add(Op::Const(-3), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let two = g.add(Op::Const(2), IrType::Int, vec![], None);
    let three = g.add(Op::Const(3), IrType::Int, vec![], None);
    let four = g.add(Op::Const(4), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0], Some(1));
    let iv_even = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let iv_wrap = g.add(Op::Phi, IrType::Int, vec![region, neg3], Some(1));
    let iv_odd = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv_even, n], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(1));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(1));
    g.push_input(region, stay);

    let even_and1 = g.add(Op::And, IrType::Int, vec![iv_even, one], Some(2));
    let plus1 = g.add(Op::Add, IrType::Int, vec![iv_even, one], Some(2));
    let plus1_and1 = g.add(Op::And, IrType::Int, vec![plus1, one], Some(2));
    let plus2 = g.add(Op::Add, IrType::Int, vec![iv_even, two], Some(2));
    let keep_and3 = g.add(Op::And, IrType::Int, vec![plus2, three], Some(2));
    let keep_non_pow2 = g.add(Op::And, IrType::Int, vec![iv_even, two], Some(2));

    let wrap_plus1 = g.add(Op::Add, IrType::Int, vec![iv_wrap, one], Some(2));
    let wrap_and3 = g.add(Op::And, IrType::Int, vec![wrap_plus1, three], Some(2));
    let odd_and1 = g.add(Op::And, IrType::Int, vec![iv_odd, one], Some(2));

    let next_even = g.add(Op::Add, IrType::Int, vec![iv_even, two], Some(3));
    let next_wrap = g.add(Op::Add, IrType::Int, vec![iv_wrap, four], Some(3));
    let next_odd = g.add(Op::Add, IrType::Int, vec![iv_odd, three], Some(3));
    g.push_input(iv_even, next_even);
    g.push_input(iv_wrap, next_wrap);
    g.push_input(iv_odd, next_odd);

    let s1 = g.add(Op::Add, IrType::Int, vec![even_and1, plus1_and1], Some(4));
    let s2 = g.add(Op::Add, IrType::Int, vec![s1, keep_and3], Some(4));
    let s3 = g.add(Op::Add, IrType::Int, vec![s2, keep_non_pow2], Some(4));
    let s4 = g.add(Op::Add, IrType::Int, vec![s3, wrap_and3], Some(4));
    let s5 = g.add(Op::Add, IrType::Int, vec![s4, odd_and1], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s5], Some(5));
    // A killed `And` keeps `NO_NODE` inputs; the scan used to index them and panic.
    let _killed = g.add(Op::And, IrType::Int, vec![NO_NODE, NO_NODE], None);

    assert!(apply_loop_block_coarsening_in_place::fold_loop_iv_bit_parity(&mut g));
    assert_eq!(g.nodes[even_and1 as usize].op, Op::Const(0));
    assert_eq!(g.nodes[plus1_and1 as usize].op, Op::Const(1));
    assert_eq!(g.nodes[wrap_and3 as usize].op, Op::Const(2)); // (-3 + 1) & 3 == 2
    assert_eq!(g.nodes[keep_and3 as usize].op, Op::And); // stride 2 breaks & 3
    assert_eq!(g.nodes[keep_non_pow2 as usize].op, Op::And); // M=2 not pow2-1
    assert_eq!(g.nodes[odd_and1 as usize].op, Op::And); // stride 3 breaks & 1
}

#[test]
fn wave3_sb_append_ushr_upper_bound_and_trivial_guard_elimination() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let arr = g.add(Op::Const(0x1000), IrType::Ref, vec![], None);
    let c_a = g.add(Op::Const(97), IrType::Int, vec![], None);
    let m15 = g.add(Op::Const(15), IrType::Int, vec![], None);
    let m255 = g.add(Op::Const(255), IrType::Int, vec![], None);
    let sh8 = g.add(Op::Const(8), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);

    let masked15 = g.add(Op::And, IrType::Int, vec![x, m15], Some(1));
    let ch_ascii = g.add(Op::Add, IrType::Int, vec![c_a, masked15], Some(1));
    let hi_ascii = g.add(Op::UShr, IrType::Int, vec![ch_ascii, sh8], Some(1));
    let hi_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![hi_ascii, zero], Some(1));
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![c0, hi_eq0], Some(1));
    let load = g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![c0, m0, arr, masked15, guard], Some(2));

    let masked255 = g.add(Op::And, IrType::Int, vec![x, m255], Some(3));
    let ch_wide = g.add(Op::Add, IrType::Int, vec![c_a, masked255], Some(3));
    let hi_wide = g.add(Op::UShr, IrType::Int, vec![ch_wide, sh8], Some(3));
    let res = g.add(Op::Add, IrType::Int, vec![load, hi_wide], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, res], Some(4));

    apply_loop_block_coarsening_in_place::scalar_cleanup(&mut g);
    assert_eq!(g.nodes[guard as usize].op, Op::Dead);
    assert_eq!(g.nodes[load as usize].inputs.len(), 4);
    // Max 97 + 255 = 352 >= 256, so `hi_wide` must NOT fold to 0.
    assert_eq!(g.nodes[hi_wide as usize].op, Op::UShr);
}
