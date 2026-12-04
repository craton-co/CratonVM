// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, IrType};
use crate::ir_lower::{ScalarReplacementMap, VirtualObjectInfo};

#[test]
fn post_ea_dce_kills_orphaned_add_in_vector_loop() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let _mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n_param = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let c0_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c1000_i = g.add(Op::Const(1000), IrType::Int, vec![], None);
    let c128_i = g.add(Op::Const(128), IrType::Int, vec![], None);
    let c0_l = g.add(Op::Const(0), IrType::Long, vec![], None);

    let lp = g.add(Op::Merge, IrType::Control, vec![ctrl0], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![lp, c0_i], Some(4));
    let acc = g.add(Op::Phi, IrType::Long, vec![lp, c0_l], Some(4));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n_param], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![lp, cond], Some(5));
    let body_proj = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit_proj = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(5));

    let val_plus_1000 = g.add(Op::Add, IrType::Int, vec![iv, c1000_i], Some(9));
    // Dead `(i + 1000) + 128` leftover from inlined `IntegerCache.cache` indexing.
    let dead_cache_idx = g.add(Op::Add, IrType::Int, vec![val_plus_1000, c128_i], Some(10));
    let widened = g.add(Op::I2L, IrType::Long, vec![val_plus_1000], Some(11));
    let acc_next = g.add(Op::Add, IrType::Long, vec![acc, widened], Some(12));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c1_i], Some(13));

    g.nodes[lp as usize].inputs.push(body_proj);
    g.nodes[iv as usize].inputs.push(iv_next);
    g.nodes[acc as usize].inputs.push(acc_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_proj, acc], Some(15));

    let killed = eliminate_dead_nodes_post_ea(&mut g, None);
    assert!(killed >= 2, "expected dead_cache_idx and Const(128) killed");
    assert_eq!(g.nodes[dead_cache_idx as usize].op, Op::Dead);
    assert_eq!(g.nodes[c128_i as usize].op, Op::Dead);
    assert_ne!(g.nodes[val_plus_1000 as usize].op, Op::Dead);

    if crate::x64::has_avx2() && crate::ir_vector_loop::ir_vector_loop_enabled() {
        let headers = crate::ir_vector_loop::vector_loop_headers(&g);
        assert!(
            headers.contains(&lp),
            "post-EA DCE should admit iota reduction loop header {lp}, got {headers:?}"
        );
    }
}

#[test]
fn post_ea_dce_preserves_scalar_replacement_field_values() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let sr_field_val = g.add(Op::Add, IrType::Int, vec![p0, c1], Some(1));
    let sr_store_val = g.add(Op::Add, IrType::Int, vec![p0, c2], Some(2));
    let dead_unrelated = g.add(Op::Add, IrType::Int, vec![c1, c2], Some(3));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, p0], Some(4));

    let mut sr_map = ScalarReplacementMap::default();
    sr_map.objects.insert(
        99,
        VirtualObjectInfo {
            class_id: 7,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![Some(sr_field_val)],
            new_ctrl: ctrl,
            store_ctrls: vec![ctrl],
            store_nodes: vec![100],
            store_fields: vec![Some((0, Some(sr_store_val)))],
            loop_phis: None,
            non_null_cond: None,
        },
    );

    let killed = eliminate_dead_nodes_post_ea(&mut g, Some(&sr_map));
    assert_eq!(killed, 1);
    assert_eq!(g.nodes[dead_unrelated as usize].op, Op::Dead);
    assert_ne!(g.nodes[sr_field_val as usize].op, Op::Dead);
    assert_ne!(g.nodes[sr_store_val as usize].op, Op::Dead);
}

#[test]
fn post_ea_dce_preserves_scalar_replaced_snapshot_objects() {
    use crate::ir::SafepointSnapshot;

    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let new_obj = g.add(
        Op::New { class_id: 7, num_fields: 1 },
        IrType::Ref,
        vec![ctrl, mem],
        Some(1),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, p0], Some(2));
    g.push_safepoint(SafepointSnapshot::new(2, vec![new_obj], vec![], vec![]));
    g.kill(new_obj);

    let mut sr_map = ScalarReplacementMap::default();
    sr_map.objects.insert(
        new_obj,
        VirtualObjectInfo {
            class_id: 7,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![None],
            new_ctrl: ctrl,
            store_ctrls: vec![],
            store_nodes: vec![],
            store_fields: vec![],
            loop_phis: None,
            non_null_cond: None,
        },
    );

    eliminate_dead_nodes_post_ea(&mut g, Some(&sr_map));

    assert_eq!(g.nodes[new_obj as usize].op, Op::Dead);
    assert_eq!(g.safepoints[0].locals, vec![new_obj]);
}

#[test]
fn post_ea_dce_preserves_sb_virtual_nodes() {
    use crate::ir::{SafepointSnapshot, SbVirtualBuilder, SbVirtualPart};
    use crate::sb_chain_fuse::SbAppendKind;

    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let sb_val = g.add(Op::Add, IrType::Int, vec![p0, c1], Some(1));
    let dead_other = g.add(Op::Add, IrType::Int, vec![c1, c1], Some(2));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, p0], Some(3));

    let mut sp = SafepointSnapshot::new(3, vec![], vec![], vec![]);
    sp.sb_virtual_builders.push(SbVirtualBuilder {
        id: 0,
        local_slot: Some(0),
        stack_slot: None,
        parts: vec![SbVirtualPart::Value {
            kind: SbAppendKind::Int,
            val: sb_val,
        }],
    });
    g.push_safepoint(sp);

    let killed = eliminate_dead_nodes_post_ea(&mut g, None);
    assert_eq!(killed, 1);
    assert_eq!(g.nodes[dead_other as usize].op, Op::Dead);
    assert_ne!(g.nodes[sb_val as usize].op, Op::Dead);
}
