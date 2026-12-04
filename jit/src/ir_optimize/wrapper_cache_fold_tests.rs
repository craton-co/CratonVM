// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::wrapper_cache_fold::fold_wrapper_cache_diamonds;
use super::{optimize, scalar_cleanup};
use crate::ir::{
    CmpOp, Graph, IrInlineFrameSites, IrInlineSite, IrType, MemKind, Op, SafepointSnapshot, NO_NODE,
};
use crate::ir_verify::{verify_graph, VerifyOptions, PHASE_POST_OPTIMIZE};
use std::collections::HashMap;

fn box_sites(entries: &[(usize, usize, usize, &str, u32)]) -> IrInlineFrameSites {
    let mut map = HashMap::new();
    for &(caller_pc, base, code_len, key, class_id) in entries {
        map.insert(
            caller_pc,
            IrInlineSite {
                base,
                code_len,
                num_args: 1,
                max_locals: 2,
                arg_local_slots: vec![0],
                returns_value: true,
                receiver_is_arg0: false,
                method_key: key.to_string(),
                class_id,
            },
        );
    }
    IrInlineFrameSites::from_sites(&map)
}

#[test]
fn real_jdk_box_loop_diamond_folds_and_enables_vector_loop() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));

    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let thousand = g.add(Op::Const(1000), IrType::Int, vec![], None);
    let low = g.add(Op::Const(-128), IrType::Int, vec![], None);
    let high = g.add(Op::Const(127), IrType::Int, vec![], None);
    let off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let header = g.add(Op::Region, IrType::Control, vec![entry_ctrl, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero_i, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![header, zero_l, NO_NODE], Some(4));
    let m_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![header, entry_mem, NO_NODE],
        Some(4),
    );

    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff_loop = g.add(Op::If, IrType::Control, vec![header, cmp_loop], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff_loop], Some(6));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff_loop], Some(6));

    // Integer.valueOf(i + 1000) spliced 2-If diamond.
    let val = g.add(Op::Add, IrType::Int, vec![i_phi, thousand], Some(10));
    let cmp_lo = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![val, low], Some(12));
    let if_lo = g.add(Op::If, IrType::Control, vec![stay, cmp_lo], Some(12));
    let in_lo = g.add(Op::Proj(0), IrType::Control, vec![if_lo], Some(12));
    let miss_lo = g.add(Op::Proj(1), IrType::Control, vec![if_lo], Some(12));

    let cmp_hi = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![val, high], Some(14));
    let if_hi = g.add(Op::If, IrType::Control, vec![in_lo, cmp_hi], Some(14));
    let cache_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hi], Some(14));
    let miss_hi = g.add(Op::Proj(1), IrType::Control, vec![if_hi], Some(14));

    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![cache_ctrl, m_phi],
        Some(15),
    );
    let arr_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![static_arr, zero_i], Some(15));
    let arr_guard = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![cache_ctrl, arr_ne], Some(15));
    let arr_len = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![cache_ctrl, static_arr, static_arr, arr_guard],
        Some(15),
    );
    let idx = g.add(Op::Sub, IrType::Int, vec![val, low], Some(15));
    let idx_ok = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, arr_len], Some(15));
    let bounds_guard = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![cache_ctrl, idx_ok], Some(15));
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![cache_ctrl, static_arr, static_arr, idx, bounds_guard],
        Some(15),
    );

    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_lo, miss_hi], Some(16));
    let new_box = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![miss_merge, m_phi],
        Some(16),
    );
    let store_val = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![miss_merge, new_box, new_box, off, val],
        Some(40),
    );

    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![cache_ctrl, miss_merge],
        Some(17),
    );
    let join_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, cache_load, store_val],
        Some(17),
    );
    let box_phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_box],
        Some(17),
    );

    // Integer.intValue() null guard + value field load.
    let box_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![box_phi, zero_i], Some(20));
    let box_guard = g.add(Op::Guard { bci: 20 }, IrType::Void, vec![join, box_ne], Some(20));
    let read_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, join_mem, box_phi, off, box_guard],
        Some(20),
    );

    let ext = g.add(Op::I2L, IrType::Long, vec![read_val], Some(22));
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, ext], Some(23));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(24));

    assert!(g.set_input(header, 1, join));
    assert!(g.set_input(i_phi, 2, i_next));
    assert!(g.set_input(s_phi, 2, s_next));
    assert!(g.set_input(m_phi, 2, join_mem));

    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(30));
    let sites = box_sites(&[
        (10, 12, 5, "java/lang/Integer.valueOf:(I)Ljava/lang/Integer;", 11),
        (16, 40, 5, "java/lang/Integer.<init>:(I)V", 11),
    ]);
    g.init_box_metadata(Some(11), Some(12), &sites);
    assert!(g.box_value_of_pc_ranges.iter().any(|&(s, e, r, l)| s == 40 && e == 45 && r == 12 && !l));

    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        15,
        vec![n, i_phi, s_phi],
        vec![static_arr],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        20,
        vec![n, i_phi, s_phi],
        vec![box_phi],
        vec![],
    ));

    assert_eq!(fold_wrapper_cache_diamonds(&mut g), 1);
    scalar_cleanup(&mut g);

    assert_eq!(g.nodes[box_phi as usize].op, Op::Dead);
    assert_eq!(g.nodes[if_lo as usize].op, Op::Dead);
    assert_eq!(g.nodes[if_hi as usize].op, Op::Dead);
    assert_eq!(g.nodes[new_box as usize].op, Op::Dead);
    assert_eq!(g.nodes[cache_load as usize].op, Op::Dead);
    assert_eq!(g.nodes[read_val as usize].op, Op::Dead);
    assert_eq!(g.nodes[box_guard as usize].op, Op::Dead);
    assert!(
        verify_graph(&g, PHASE_POST_OPTIMIZE, VerifyOptions::for_phase(PHASE_POST_OPTIMIZE))
            .is_ok(),
        "graph must verify cleanly after early wrapper fold: {:?}",
        verify_graph(&g, PHASE_POST_OPTIMIZE, VerifyOptions::for_phase(PHASE_POST_OPTIMIZE))
    );

    optimize(&mut g);
    assert!(
        verify_graph(
            &g,
            PHASE_POST_OPTIMIZE,
            VerifyOptions::for_phase(PHASE_POST_OPTIMIZE)
        )
        .is_ok(),
        "graph must verify cleanly after full optimize"
    );
    // The folded `s += (long) (i + 1000)` is an accumulator loop: either the
    // vector pre-loop plans it, or `loop_retire` replaces it with its closed
    // form and no loop is left at all.
    let schedule = crate::ir_schedule::schedule(&g);
    let loop_left = schedule.blocks.iter().enumerate().any(|(h, b)| {
        matches!(g.nodes[b.ctrl as usize].op, Op::Region | Op::Merge)
            && b.predecessors.iter().any(|&p| schedule.dom.dominates(h, p))
    });
    assert!(
        !loop_left || !crate::ir_vector_loop::vector_loop_headers(&g).is_empty(),
        "folded box loop must be vectorized or retired, not left scalar"
    );
}

#[test]
fn snapshot_live_box_diamond_defers_to_ea_bridge() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let low = g.add(Op::Const(-128), IrType::Int, vec![], None);
    let high = g.add(Op::Const(127), IrType::Int, vec![], None);
    let off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let cmp_lo = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![x, low], Some(2));
    let if_lo = g.add(Op::If, IrType::Control, vec![ctrl, cmp_lo], Some(2));
    let in_lo = g.add(Op::Proj(0), IrType::Control, vec![if_lo], Some(2));
    let miss_lo = g.add(Op::Proj(1), IrType::Control, vec![if_lo], Some(2));

    let cmp_hi = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![x, high], Some(3));
    let if_hi = g.add(Op::If, IrType::Control, vec![in_lo, cmp_hi], Some(3));
    let cache_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hi], Some(3));
    let miss_hi = g.add(Op::Proj(1), IrType::Control, vec![if_hi], Some(3));

    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![cache_ctrl, mem],
        Some(4),
    );
    let idx = g.add(Op::Sub, IrType::Int, vec![x, low], Some(4));
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![cache_ctrl, static_arr, static_arr, idx],
        Some(4),
    );

    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_lo, miss_hi], Some(5));
    let new_box = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![miss_merge, mem],
        Some(5),
    );
    let store_val = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![miss_merge, new_box, new_box, off, x],
        Some(5),
    );

    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![cache_ctrl, miss_merge],
        Some(6),
    );
    let join_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, cache_load, store_val],
        Some(6),
    );
    let box_phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_box],
        Some(6),
    );

    let read_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, join_mem, box_phi, off],
        Some(8),
    );
    let after = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![join, join_mem],
        Some(10),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![after, read_val], Some(12));
    let sites = box_sites(&[(0, 2, 6, "java/lang/Integer.valueOf:(I)Ljava/lang/Integer;", 11)]);
    g.init_box_metadata(Some(11), None, &sites);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![box_phi],
        vec![read_val],
        vec![],
    ));

    assert_eq!(
        fold_wrapper_cache_diamonds(&mut g),
        0,
        "diamond with box_phi live in a surviving consultable snapshot must defer to ea_ir_bridge"
    );
    assert_ne!(g.nodes[box_phi as usize].op, Op::Dead);
}

fn build_single_integer_diamond_graph() -> (Graph, crate::ir::NodeId) {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let x = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let low = g.add(Op::Const(-128), IrType::Int, vec![], None);
    let high = g.add(Op::Const(127), IrType::Int, vec![], None);
    let off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let cmp_lo = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![x, low], Some(2));
    let if_lo = g.add(Op::If, IrType::Control, vec![ctrl, cmp_lo], Some(2));
    let in_lo = g.add(Op::Proj(0), IrType::Control, vec![if_lo], Some(2));
    let miss_lo = g.add(Op::Proj(1), IrType::Control, vec![if_lo], Some(2));

    let cmp_hi = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![x, high], Some(3));
    let if_hi = g.add(Op::If, IrType::Control, vec![in_lo, cmp_hi], Some(3));
    let cache_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hi], Some(3));
    let miss_hi = g.add(Op::Proj(1), IrType::Control, vec![if_hi], Some(3));

    let static_arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![cache_ctrl, mem],
        Some(4),
    );
    let idx = g.add(Op::Sub, IrType::Int, vec![x, low], Some(4));
    let cache_load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![cache_ctrl, static_arr, static_arr, idx],
        Some(4),
    );

    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_lo, miss_hi], Some(5));
    let new_box = g.add(
        Op::New {
            class_id: 11,
            num_fields: 1,
        },
        IrType::Ref,
        vec![miss_merge, mem],
        Some(5),
    );
    let store_val = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![miss_merge, new_box, new_box, off, x],
        Some(6),
    );
    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![cache_ctrl, miss_merge],
        Some(7),
    );
    let join_mem = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, cache_load, store_val],
        Some(7),
    );
    let box_phi = g.add(
        Op::Phi,
        IrType::Ref,
        vec![join, cache_load, new_box],
        Some(7),
    );
    let read_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![join, join_mem, box_phi, off],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![join, read_val], Some(9));
    (g, box_phi)
}

#[test]
fn custom_user_integer_cache_outside_value_of_pc_ranges_does_not_fold() {
    let (mut g, box_phi) = build_single_integer_diamond_graph();
    // User method has no spliced Integer.valueOf range covering the diamond (or only an unrelated one).
    g.box_class_ids = (Some(11), Some(12));
    assert_eq!(fold_wrapper_cache_diamonds(&mut g), 0);
    assert_ne!(g.nodes[box_phi as usize].op, Op::Dead);

    g.box_value_of_pc_ranges = vec![(50, 60, 50, false)];
    assert_eq!(fold_wrapper_cache_diamonds(&mut g), 0);
    assert_ne!(g.nodes[box_phi as usize].op, Op::Dead);
}

#[test]
fn box_diamond_with_mismatched_is_long_or_split_value_of_base_does_not_fold() {
    let (mut g_wrong_kind, phi_a) = build_single_integer_diamond_graph();
    g_wrong_kind.box_class_ids = (Some(11), Some(12));
    // Diamond allocates Integer (class_id 11), but range says Long.valueOf (is_long = true).
    g_wrong_kind.box_value_of_pc_ranges = vec![(2, 8, 2, true)];
    assert_eq!(fold_wrapper_cache_diamonds(&mut g_wrong_kind), 0);
    assert_ne!(g_wrong_kind.nodes[phi_a as usize].op, Op::Dead);

    let (mut g_split_base, phi_b) = build_single_integer_diamond_graph();
    g_split_base.box_class_ids = (Some(11), Some(12));
    // Cache/If ops come from one Integer.valueOf call (root_base = 2), New/Store from another (root_base = 5).
    g_split_base.box_value_of_pc_ranges = vec![(2, 5, 2, false), (5, 8, 5, false)];
    assert_eq!(fold_wrapper_cache_diamonds(&mut g_split_base), 0);
    assert_ne!(g_split_base.nodes[phi_b as usize].op, Op::Dead);
}
