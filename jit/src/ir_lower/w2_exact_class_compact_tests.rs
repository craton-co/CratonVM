// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

fn mk_lowerer(g: Graph) -> (&'static Graph, Lowerer<'static>) {
    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let lo = tests::lowerer_over(g, sched, plan, 4096);
    (g, lo)
}

#[test]
fn cha_leaf_instanceof_class_id_accepts_cha_leaf_and_rejects_array() {
    let (leaf_ptr, leaf_len) =
        crate::intern_typecheck_target_with_finality("w2/LowerChaLeaf", Some(411), false);
    let (arr_ptr, arr_len) =
        crate::intern_typecheck_target_with_finality("[Lw2/LowerChaLeaf;", Some(412), false);

    let op_leaf = Op::InstanceOf {
        name_ptr: leaf_ptr as usize,
        name_len: leaf_len,
        seen_cell: 0,
        header_only: false,
    };
    let op_arr = Op::InstanceOf {
        name_ptr: arr_ptr as usize,
        name_len: arr_len,
        seen_cell: 0,
        header_only: false,
    };

    assert_eq!(Lowerer::final_instanceof_class_id(&op_leaf), None);

    let mut g = Graph::empty(4);
    g.cha_leaf_classes.insert(411);
    g.cha_leaf_classes.insert(412);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, k0], None);

    let (_, lo) = mk_lowerer(g);
    assert_eq!(lo.final_or_cha_leaf_instanceof_class_id(&op_leaf), Some(411));
    assert_eq!(lo.final_or_cha_leaf_instanceof_class_id(&op_arr), None);
}

#[test]
fn array_load_exact_elem_class_and_null_uncertainty() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let len = g.add(Op::Const(8), IrType::Int, vec![], None);

    let slot_final = 0x1234_0000usize;
    let arr_final = g.add(Op::IndyRootRef { slot_addr: slot_final }, IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        slot_final,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(501),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(501, 502);
    g.final_classes.insert(502);
    let elem_final = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr_final, idx],
        Some(10),
    );

    let arr_leaf = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 503,
        },
        IrType::Ref,
        vec![ctrl, mem, len],
        Some(11),
    );
    g.cha_leaf_classes.insert(503);
    let elem_leaf = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr_leaf, idx],
        Some(12),
    );

    let slot_obj = 0x1235_0000usize;
    let arr_obj = g.add(Op::IndyRootRef { slot_addr: slot_obj }, IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        slot_obj,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(504),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(504, 505);
    let elem_obj = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr_obj, idx],
        Some(13),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, elem_final], Some(14));

    let (_, lo) = mk_lowerer(g);
    assert_eq!(lo.array_load_exact_elem_class(elem_final), Some(502));
    assert_eq!(lo.array_load_exact_elem_class(elem_leaf), Some(503));
    assert_eq!(lo.array_load_exact_elem_class(elem_obj), None);
    assert!(
        !lo.value_known_non_null_at(elem_final, 0),
        "reference array element can still be null"
    );
}

#[test]
fn exact_class_branch_to_miss_elides_null_and_class_checks() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);

    let slot_final = 0x1236_0000usize;
    let arr_final = g.add(Op::IndyRootRef { slot_addr: slot_final }, IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        slot_final,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(511),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(511, 512);
    g.final_classes.insert(512);
    let elem_final = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr_final, idx],
        Some(10),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, elem_final], Some(11));

    let (_, mut lo) = mk_lowerer(g);
    lo.alloc_slot(p0);
    lo.alloc_slot(elem_final);

    let mut misses_full = Vec::new();
    lo.emit_exact_class_branch_to_miss(p0, 512, 0, &mut misses_full);
    assert_eq!(misses_full.len(), 3, "null + kind + class_id");

    lo.note_receiver_non_null(p0);
    let mut misses_nn = Vec::new();
    lo.emit_exact_class_branch_to_miss(p0, 512, 0, &mut misses_nn);
    assert_eq!(misses_nn.len(), 2, "kind + class_id when known non-null");

    let mut misses_arr = Vec::new();
    lo.emit_exact_class_branch_to_miss(elem_final, 512, 0, &mut misses_arr);
    assert_eq!(
        misses_arr.len(),
        1,
        "exact-component array element only emits null branch"
    );

    lo.note_receiver_non_null(elem_final);
    let pos_before = lo.buf.pos();
    let mut misses_both = Vec::new();
    lo.emit_exact_class_branch_to_miss(elem_final, 512, 0, &mut misses_both);
    assert!(misses_both.is_empty());
    assert_eq!(lo.buf.pos(), pos_before);
}

#[test]
fn try_elide_proven_checkcast_keeps_null_check_on_array_elem() {
    let (ptr, len) =
        crate::intern_typecheck_target_with_finality("w2/FinalElem", Some(522), true);
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx = g.add(Op::Param(0), IrType::Int, vec![start], None);

    let slot_final = 0x1237_0000usize;
    let arr_final = g.add(Op::IndyRootRef { slot_addr: slot_final }, IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        slot_final,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(521),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(521, 522);
    g.final_classes.insert(522);
    let elem_final = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr_final, idx],
        Some(10),
    );
    let cast = g.add(
        Op::CheckCast {
            name_ptr: ptr as usize,
            name_len: len,
        },
        IrType::Ref,
        vec![ctrl, elem_final, elem_final],
        Some(11),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, cast], Some(12));

    let (_, mut lo) = mk_lowerer(g);
    let slot = lo.alloc_slot(cast);
    lo.defined_nodes = vec![true; lo.graph.nodes.len()];
    assert!(lo.try_elide_proven_checkcast(cast, elem_final, slot, true, 522));
    assert!(!lo.receiver_already_non_null(elem_final));
    assert!(!lo.receiver_already_non_null(cast));
    assert!(lo.unbox_exact_if_non_null(elem_final, 522, false));
}

#[test]
fn dominating_guard_exact_class_and_compact_proven_respects_epoch() {
    const TEST_CID: u32 = 98_502;
    if cratonvm_types::compact_field_count(TEST_CID).is_none() {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            TEST_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8],
                is_ref: vec![false],
                field_kinds: vec![K::Int],
                ref_disps: vec![],
                total_size: 16,
            }),
        );
    }

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let cond = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let exact = g.add(Op::ExactClassIs { class_id: TEST_CID }, IrType::Int, vec![p0], Some(1));
    let _guard = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![ctrl, exact], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(2));
    let b1_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let b2_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ld = g.add(Op::Load(MemKind::Int), IrType::Int, vec![b1_ctrl, mem, p0, f0], Some(3));
    let join = g.add(Op::Merge, IrType::Control, vec![b1_ctrl, b2_ctrl], Some(4));
    let phi = g.add(Op::Phi, IrType::Int, vec![join, ld, f0], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, phi], Some(5));

    let (_, mut lo) = mk_lowerer(g);
    let ld_blk = lo.schedule.node_to_block[ld as usize];
    assert_ne!(ld_blk, 0);
    assert_eq!(lo.dominating_exact_class(p0, ld_blk), Some(TEST_CID));
    assert!(lo.dominating_guard_proves_non_null(p0, ld_blk));

    // Without layout_proven on entry, compact_proven must NOT be granted.
    assert!(!lo.exact_class_compact_proven(TEST_CID, ld_blk));

    let (addr, live) = cratonvm_types::layout_replace_epoch_guard();
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.layout_proven.push((NO_NODE, 0));
    lo.cur_lower_block = ld_blk;
    lo.propagate_dominating_exact_class_facts(ld_blk);
    if !addr.is_null()
        && crate::compile_baked_layout_epoch(live) == 0
        && cratonvm_types::compact_ref_fields_enabled()
        && cratonvm_types::single_layout_domain()
    {
        assert!(!lo.exact_class_compact_proven(TEST_CID, ld_blk));
        assert!(!lo.compact_proven.contains(&(p0, ld_blk)));
    }
}

#[test]
fn ref_node_never_runs_gc_true_for_inline_unbox_ops() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let u_int = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 1,
        },
        IrType::Int,
        vec![ctrl, mem, p0],
        Some(1),
    );
    let u_fref = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::FieldRef(1),
            class_id: 2,
        },
        IrType::Ref,
        vec![ctrl, mem, p0],
        Some(2),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, u_int], Some(3));

    let (_, lo) = mk_lowerer(g);
    assert!(lo.ref_node_never_runs_gc(u_int));
    assert!(lo.ref_node_never_runs_gc(u_fref));
}

#[test]
fn entry_epoch_guard_handles_bci0_gap_and_unroll_preheader_end() {
    const TEST_CID: u32 = 98_503;
    if cratonvm_types::compact_field_count(TEST_CID).is_none() {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            TEST_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8],
                is_ref: vec![false],
                field_kinds: vec![K::Int],
                ref_disps: vec![],
                total_size: 16,
            }),
        );
    }

    // Case A: entry block has no bci=0 safepoint; first safepoint at bci=2 with Param-only frame.
    let mut g1 = Graph::empty(16);
    let start1 = g1.add(Op::Start, IrType::Control, vec![], None);
    g1.entry = start1;
    let ctrl1 = g1.add(Op::Proj(0), IrType::Control, vec![start1], None);
    let mem1 = g1.add(Op::Proj(1), IrType::Memory, vec![start1], None);
    let p0_1 = g1.add(Op::Param(0), IrType::Ref, vec![start1], None);
    g1.push_safepoint(crate::ir::SafepointSnapshot::new(2, vec![p0_1], vec![], vec![]));
    let root1 = g1.add(Op::IndyRootRef { slot_addr: 0x2234_0000 }, IrType::Ref, vec![], Some(2));
    let reg1 = g1.add(Op::Region, IrType::Control, vec![ctrl1, NO_NODE], None);
    let mphi1 = g1.add(Op::Phi, IrType::Memory, vec![reg1, mem1, NO_NODE], None);
    let f0_1 = g1.add(Op::Const(0), IrType::Int, vec![], None);
    let ld1 = g1.add(Op::Load(MemKind::Int), IrType::Int, vec![reg1, mphi1, root1, f0_1], Some(5));
    let c1_1 = g1.add(Op::Const(1), IrType::Int, vec![], None);
    let iff1 = g1.add(Op::If, IrType::Control, vec![reg1, c1_1], Some(6));
    let loop_edge1 = g1.add(Op::Proj(0), IrType::Control, vec![iff1], Some(6));
    let exit_edge1 = g1.add(Op::Proj(1), IrType::Control, vec![iff1], Some(6));
    g1.set_input(reg1, 1, loop_edge1);
    g1.set_input(mphi1, 2, ld1);
    g1.exit = g1.add(Op::Return, IrType::Void, vec![exit_edge1, ld1], Some(7));

    let (_, mut lo1) = mk_lowerer(g1);
    let loop_blk1 = lo1.schedule.node_to_block[ld1 as usize];
    lo1.layout_guard_deopt_on = true;
    lo1.proven_scope_on = true;
    lo1.proven_preheader_on = true;
    lo1.emit_entry_layout_epoch_guard_if_needed();
    let (addr, live) = cratonvm_types::layout_replace_epoch_guard();
    if !addr.is_null() {
        assert!(lo1.layout_proven.contains(&(NO_NODE, 0)));
        assert!(lo1.epoch_proof_holds(loop_blk1));
    }

    // Case B: c0 defines `arr` (in bci=2 safepoint), branches via pc-less `into_main` to loop.
    let mut g2 = Graph::empty(16);
    let start2 = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = start2;
    let ctrl2 = g2.add(Op::Proj(0), IrType::Control, vec![start2], None);
    let mem2 = g2.add(Op::Proj(1), IrType::Memory, vec![start2], None);
    let p0_2 = g2.add(Op::Param(0), IrType::Int, vec![start2], None);
    let arr2 = g2.add(Op::IndyRootRef { slot_addr: 0x2235_0000 }, IrType::Ref, vec![], Some(2));
    g2.push_safepoint(crate::ir::SafepointSnapshot::new(
        2,
        vec![p0_2, arr2],
        vec![],
        vec![],
    ));
    let min_trips = g2.add(Op::If, IrType::Control, vec![ctrl2, p0_2], Some(3));
    let into_main = g2.add(Op::Proj(0), IrType::Control, vec![min_trips], None);
    let skip_main = g2.add(Op::Proj(1), IrType::Control, vec![min_trips], None);
    let reg2 = g2.add(Op::Region, IrType::Control, vec![into_main, NO_NODE], None);
    let mphi2 = g2.add(Op::Phi, IrType::Memory, vec![reg2, mem2, NO_NODE], None);
    let f0_2 = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let exact2 = g2.add(Op::ExactClassIs { class_id: TEST_CID }, IrType::Int, vec![arr2], Some(5));
    let _g2 = g2.add(Op::Guard { bci: 5 }, IrType::Void, vec![reg2, exact2], Some(5));
    let ld2 = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![reg2, mphi2, arr2, f0_2], Some(6));
    let c1_2 = g2.add(Op::Const(1), IrType::Int, vec![], None);
    let iff2 = g2.add(Op::If, IrType::Control, vec![reg2, c1_2], Some(7));
    let loop_edge2 = g2.add(Op::Proj(0), IrType::Control, vec![iff2], Some(7));
    let exit_edge2 = g2.add(Op::Proj(1), IrType::Control, vec![iff2], Some(7));
    g2.set_input(reg2, 1, loop_edge2);
    g2.set_input(mphi2, 2, ld2);
    let join2 = g2.add(Op::Merge, IrType::Control, vec![skip_main, exit_edge2], Some(8));
    let ret2 = g2.add(Op::Phi, IrType::Int, vec![join2, f0_2, ld2], Some(8));
    g2.exit = g2.add(Op::Return, IrType::Void, vec![join2, ret2], Some(9));

    let (_, mut lo2) = mk_lowerer(g2);
    let loop_blk2 = lo2.schedule.node_to_block[ld2 as usize];
    lo2.alloc_slot(p0_2);
    lo2.alloc_slot(arr2);
    lo2.layout_guard_deopt_on = true;
    lo2.proven_scope_on = true;
    lo2.proven_preheader_on = true;
    lo2.emit_entry_layout_epoch_guard_if_needed();
    if !addr.is_null() {
        assert!(
            !lo2.layout_proven.contains(&(NO_NODE, 0)),
            "safepoint referencing block-0 IndyRootRef must wait for end of preheader"
        );
        assert_eq!(lo2.preheader_tail_epoch_guards.get(&0), Some(&2));
        lo2.emit_preheader_layout_epoch_guard(0);
        assert!(
            !lo2.epoch_proof_holds(0),
            "top-of-preheader must defer to tail-of-preheader"
        );
        lo2.emit_preheader_tail_layout_epoch_guard(0);
        assert!(lo2.epoch_proof_holds(loop_blk2));
        if crate::compile_baked_layout_epoch(live) == 0
            && cratonvm_types::compact_ref_fields_enabled()
            && cratonvm_types::single_layout_domain()
        {
            lo2.cur_lower_block = loop_blk2;
            lo2.propagate_dominating_exact_class_facts(loop_blk2);
            lo2.note_exact_class_compact_proven(arr2, TEST_CID, loop_blk2);
            assert!(!lo2.exact_class_compact_proven(TEST_CID, loop_blk2));
            assert!(!lo2.compact_proven.contains(&(arr2, loop_blk2)));
        }
    }
}

#[test]
fn emit_exact_class_guard_branches_notes_proven_on_early_return() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let slot = 0x2236_0000usize;
    let arr = g.add(Op::IndyRootRef { slot_addr: slot }, IrType::Ref, vec![], None);
    g.const_ref_meta.insert(
        slot,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(531),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(531, 532);
    g.final_classes.insert(532);
    let elem = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, arr, idx], Some(1));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, elem], Some(2));

    let (_, mut lo) = mk_lowerer(g);
    lo.note_receiver_non_null(elem);
    let pos_before = lo.buf.pos();
    lo.emit_exact_class_guard_branches(elem, 532, false, 0);
    assert_eq!(lo.buf.pos(), pos_before);
    assert!(lo.checkcast_null_or_exact_proven.contains(&(elem, 532)));
}

#[test]
fn loop_header_ref_phi_preserves_residency_after_block_entry_invalidation() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let reg = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
    let rphi = g.add(Op::Phi, IrType::Ref, vec![reg, p0, NO_NODE], None);
    let iff = g.add(Op::If, IrType::Control, vec![reg, c1], Some(5));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(5));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(5));
    g.set_input(reg, 1, back);
    g.set_input(mphi, 2, mphi);
    g.set_input(rphi, 2, rphi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, rphi], Some(6));

    let (_, mut lo) = mk_lowerer(g);
    let loop_blk = lo.schedule.node_to_block[rphi as usize];
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    const RBX_REG: u8 = 3;
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_live = vec![false; lo.graph.nodes.len()];
    lo.gp_reg_of[rphi as usize] = Some(RBX_REG);
    lo.mark_gp_reg_live(rphi);
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.lower_block(loop_blk);
    assert_eq!(lo.resident_gpr(rphi), Some(RBX_REG));
}

#[test]
fn entry_epoch_guard_synthesizes_from_params_when_blk0_safepoints_pruned() {
    let build_graph = |osr: bool| {
        let mut g = Graph::empty(16);
        g.osr_compile = osr;
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let p0 = g.add(Op::Param(0), IrType::Int, vec![start], None);
        let p1 = g.add(Op::Param(1), IrType::Ref, vec![start], None);
        let root = g.add(
            Op::IndyRootRef {
                slot_addr: 0x3344_0000,
            },
            IrType::Ref,
            vec![],
            Some(2),
        );
        let iff0 = g.add(Op::If, IrType::Control, vec![ctrl, p0], Some(4));
        let into = g.add(Op::Proj(0), IrType::Control, vec![iff0], Some(4));
        let skip = g.add(Op::Proj(1), IrType::Control, vec![iff0], Some(4));
        let reg = g.add(Op::Region, IrType::Control, vec![into, NO_NODE], None);
        let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
        let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
        let ld = g.add(
            Op::Load(MemKind::Ref),
            IrType::Ref,
            vec![reg, mphi, root, f0],
            Some(8),
        );
        let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
        let loop_if = g.add(Op::If, IrType::Control, vec![reg, c1], Some(10));
        let back = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(10));
        let exit_l = g.add(Op::Proj(1), IrType::Control, vec![loop_if], Some(10));
        g.set_input(reg, 1, back);
        g.set_input(mphi, 2, ld);
        let merge = g.add(Op::Merge, IrType::Control, vec![skip, exit_l], Some(12));
        let rphi = g.add(Op::Phi, IrType::Ref, vec![merge, p1, ld], Some(12));
        g.exit = g.add(Op::Return, IrType::Void, vec![merge, rphi], Some(14));
        g.push_safepoint(crate::ir::SafepointSnapshot::new(
            8,
            vec![p0, p1],
            vec![],
            vec![],
        ));
        (g, ld)
    };

    let (addr, _) = cratonvm_types::layout_replace_epoch_guard();
    let (g_entry, ld_entry) = build_graph(false);
    let (_, mut lo_entry) = mk_lowerer(g_entry);
    lo_entry.num_params = 2;
    lo_entry.num_locals = 3;
    lo_entry.layout_guard_deopt_on = true;
    lo_entry.proven_scope_on = true;
    lo_entry.proven_preheader_on = true;
    let loop_blk = lo_entry.schedule.node_to_block[ld_entry as usize];
    lo_entry.emit_entry_layout_epoch_guard_if_needed();
    if !addr.is_null() {
        assert!(lo_entry.layout_proven.contains(&(NO_NODE, 0)));
        assert!(lo_entry.epoch_proof_holds(loop_blk));
        let dp = lo_entry
            .deopt_boxes
            .last()
            .expect("synthesized entry deopt point");
        assert_eq!(dp.bci, 0);
        assert_eq!(dp.reason, DeoptReason::ClassLoading);
        assert_eq!(dp.frame_state.locals.len(), 3);
        assert!(matches!(
            dp.frame_state.locals[0],
            crate::deopt::FrameValue::StackSlot(_)
        ));
        assert!(matches!(
            dp.frame_state.locals[1],
            crate::deopt::FrameValue::StackSlotRef(_) | crate::deopt::FrameValue::StackSlot(_)
        ));
        assert!(matches!(
            dp.frame_state.locals[2],
            crate::deopt::FrameValue::Undefined
        ));
    }

    // OSR compiles must NOT synthesize a method-entry bci=0 guard.
    let (g_osr, _) = build_graph(true);
    let (_, mut lo_osr) = mk_lowerer(g_osr);
    lo_osr.num_params = 2;
    lo_osr.num_locals = 3;
    lo_osr.layout_guard_deopt_on = true;
    lo_osr.proven_scope_on = true;
    lo_osr.proven_preheader_on = true;
    lo_osr.emit_entry_layout_epoch_guard_if_needed();
    assert!(!lo_osr.layout_proven.contains(&(NO_NODE, 0)));
}

#[test]
fn phi_recurrence_coinductive_exact_class_and_establish_vs_proven() {
    const P_CID: u32 = 98_511;
    if cratonvm_types::compact_field_count(P_CID).is_none() {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            P_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8, 12],
                is_ref: vec![true, false],
                field_kinds: vec![K::Reference, K::Int],
                ref_disps: vec![8],
                total_size: 16,
            }),
        );
    }

    extern "C" fn mock_well_known(ctx: i64, _which: i64) -> i64 {
        ctx
    }
    let row = Box::leak(Box::new(VhConstRefRow {
        flags: 0,
        type_class_id: P_CID,
        name_ptr: 0,
        name_len: 0,
    }));

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let ring = g.add(
        Op::IndyRootRef {
            slot_addr: 0x4455_0000,
        },
        IrType::Ref,
        vec![],
        None,
    );
    g.const_ref_meta.insert(
        0x4455_0000,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(P_CID),
            non_null: true,
            ..Default::default()
        },
    );
    g.final_classes.insert(P_CID);

    let reg = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![reg, ring, NO_NODE], None);
    let f_next = g.add(Op::Const(0), IrType::Int, vec![], None);
    let p_next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![reg, mphi, p_phi, f_next],
        Some(5),
    );
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let iff = g.add(Op::If, IrType::Control, vec![reg, c1], Some(8));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(8));
    g.set_input(reg, 1, back);
    g.set_input(mphi, 2, p_next);
    g.set_input(p_phi, 2, p_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, p_phi], Some(10));
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());

    let (_, mut lo) = mk_lowerer(g);
    lo.direct_helpers.static_base_resolver_ctx = row as *const VhConstRefRow as usize;
    lo.direct_helpers.well_known_class_id = mock_well_known as *const () as usize;
    lo.direct_helpers.static_base_resolver_ctx = row as *const VhConstRefRow as usize;

    let loop_blk = lo.schedule.node_to_block[p_next as usize];
    assert_eq!(
        lo.exact_class_if_non_null(ring, loop_blk),
        Some(P_CID),
        "ring exact class"
    );
    assert_eq!(
        vh_const_ref_facts(&lo.direct_helpers, P_CID, 0).map(|f| (f.unchecked, f.type_class_id)),
        Some((false, P_CID)),
        "mock vh_const_ref_facts"
    );
    assert_eq!(lo.exact_class_if_non_null(p_phi, loop_blk), Some(P_CID));
    assert_eq!(lo.exact_class_if_non_null(p_next, loop_blk), Some(P_CID));

    let (addr, live) = cratonvm_types::layout_replace_epoch_guard();
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;
    lo.proven_fields_on = true;
    lo.cur_lower_block = loop_blk;
    lo.cur_def = Some(p_next);
    lo.layout_proven.push((NO_NODE, 0));

    // Before p_phi is proven non-null, mode stays Establish (null check kept!).
    assert_eq!(
        lo.proven_receiver_mode(p_phi, 5, true),
        Some(ProvenReceiverMode::Establish)
    );
    if !addr.is_null()
        && crate::compile_baked_layout_epoch(live) == 0
        && cratonvm_types::compact_ref_fields_enabled()
        && cratonvm_types::single_layout_domain()
    {
        assert!(!lo.exact_class_compact_proven(P_CID, loop_blk));
        // Even once p_phi is known non-null, exact_class_if_non_null does not
        // prove per-object compactness (synthetic/native allocations can be legacy),
        // so the site keeps Establish rather than skipping the compact check.
        lo.note_receiver_non_null(p_phi);
        assert_eq!(
            lo.proven_receiver_mode(p_phi, 5, true),
            Some(ProvenReceiverMode::Establish)
        );
    }
}

#[test]
fn fused_exact_class_cmp_and_class_word_of_nonnull_residency() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let exact = g.add(
        Op::ExactClassIs { class_id: 717 },
        IrType::Int,
        vec![p0],
        Some(1),
    );
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cmp_eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![exact, k0], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp_eq], Some(2));
    let miss_c = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let hit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let join = g.add(Op::Merge, IrType::Control, vec![miss_c, hit_c], Some(3));
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let ret_phi = g.add(Op::Phi, IrType::Int, vec![join, k0, k1], Some(3));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, ret_phi], Some(4));

    let (_, mut lo) = mk_lowerer(g);
    let use_count = vec![1; lo.graph.nodes.len()];
    let deopt_named = vec![false; lo.graph.nodes.len()];
    let mut fused_cmp = vec![false; lo.graph.nodes.len()];
    lo.fuse_final_instanceof_sites(&use_count, &deopt_named, &mut fused_cmp);
    assert!(fused_cmp[cmp_eq as usize]);
    assert!(fused_cmp[exact as usize]);
    lo.fused_cmp = fused_cmp;
    assert_eq!(
        lo.fused_final_instanceof_cmp_info(cmp_eq),
        Some((p0, 717, true))
    );
    assert_eq!(
        lo.exact_class_from_branch_cond(&lo.graph.nodes[cmp_eq as usize], 1),
        Some((p0, 717))
    );

    // Unfused ClassWordOf skips null check (48 85 C0) when value_known_non_null_at
    // and publishes directly into assigned integer GPR.
    const RBX_REG: u8 = 3;
    let mut g2 = Graph::empty(8);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = s2;
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let r2 = g2.add(Op::Param(0), IrType::Ref, vec![s2], None);
    let cw = g2.add(Op::ClassWordOf, IrType::Int, vec![r2], Some(1));
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, cw], Some(2));
    let (_, mut lo2) = mk_lowerer(g2);
    lo2.reg_alloc_on = true;
    lo2.publish_at_def_on = true;
    lo2.gp_reg_of = vec![None; lo2.graph.nodes.len()];
    lo2.gp_reg_live = vec![false; lo2.graph.nodes.len()];
    lo2.gp_reg_of[cw as usize] = Some(RBX_REG);
    lo2.note_receiver_non_null(r2);
    lo2.cur_def = Some(cw);
    let pos0 = lo2.buf.pos();
    let slot = lo2.alloc_slot(cw);
    lo2.emit_class_word_of_to(slot, r2);
    let emitted = &lo2.buf.as_slice()[pos0..];
    assert!(
        !emitted.windows(3).any(|w| w == [0x48, 0x85, 0xC0]),
        "non-null ClassWordOf must skip TEST RAX, RAX"
    );
    assert_eq!(lo2.resident_gpr(cw), Some(RBX_REG));
}

#[test]
fn zgc_has_later_ref_load_and_array_load_publishes_gpr() {
    const RBX_REG: u8 = 3;
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let arr = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ld1 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, p0, idx],
        Some(1),
    );
    let ld2 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, ld1, p0, idx],
        Some(2),
    );
    let al = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, ld2, arr, idx],
        Some(3),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, al], Some(4));

    let (_, mut lo) = mk_lowerer(g);
    let b0 = lo.schedule.node_to_block[ld1 as usize];
    assert_eq!(lo.schedule.node_to_block[ld2 as usize], b0);
    lo.cur_lower_block = b0;
    lo.cur_def = Some(ld1);
    assert!(lo.has_later_ref_load_in_block());
    lo.cur_def = Some(ld2);
    assert!(!lo.has_later_ref_load_in_block());

    lo.ref_residency_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_live = vec![false; lo.graph.nodes.len()];
    lo.gp_reg_of[al as usize] = Some(RBX_REG);
    let slot = lo.alloc_slot(al);
    lo.cur_def = Some(al);
    lo.finish_array_load_result(MemKind::Ref, slot, None);
    assert_eq!(lo.resident_gpr(al), Some(RBX_REG));
}

#[test]
fn unsigned_byte_load_i2l_sign_ext_and_fused_index_and_win() {
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr_b = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let obj_p = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k255 = g.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let k1023 = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let k1024 = g.add(Op::Const(1024), IrType::Int, vec![], None);
    let km1 = g.add(Op::Const(-1), IrType::Int, vec![], None);

    let arr_r = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 502,
        },
        IrType::Ref,
        vec![ctrl, mem, k1024],
        Some(4),
    );
    let add_i = g.add(Op::Add, IrType::Int, vec![idx, k1], None);
    let and_idx = g.add(Op::And, IrType::Int, vec![add_i, k1023], None);
    let mid_load = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, arr_r, obj_p, k0],
        Some(5),
    );
    let elem_ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mid_load, arr_r, and_idx],
        Some(6),
    );
    let byte_raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![ctrl, elem_ld, arr_b, idx],
        Some(7),
    );
    let byte_mask = g.add(Op::And, IrType::Int, vec![byte_raw, k255], None);
    let ushr_16 = g.add(Op::UShr, IrType::Int, vec![idx, k16], None);
    let ushr_0 = g.add(Op::UShr, IrType::Int, vec![idx, k0], None);
    let and_neg = g.add(Op::And, IrType::Int, vec![idx, km1], None);
    let sum = g.add(Op::Add, IrType::Int, vec![byte_mask, mid_load], None);
    let sum2 = g.add(Op::Add, IrType::Int, vec![sum, ushr_16], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum2], Some(8));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.use_count = vec![1; n];
    lo.use_count[byte_raw as usize] = 1;
    lo.use_count[and_idx as usize] = 1;
    lo.deopt_named = vec![true; n]; // unreachable safepoint noise must not block
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    // Simulate carried raw byte load -> And(0xFF) -> consumer, with byte_raw home dropped.
    lo.tail_carry_of[byte_raw as usize] = Some(byte_mask);
    lo.home_dropped[byte_raw as usize] = true;
    lo.tail_carry_of[byte_mask as usize] = Some(sum);
    lo.home_dropped[byte_mask as usize] = true;
    lo.prepare_unsigned_byte_array_loads();
    assert!(lo.unsigned_byte_array_loads[byte_raw as usize]);
    assert_eq!(lo.elided_byte_mask_ands.get(&byte_mask), Some(&byte_raw));

    assert!(lo.int_already_sign_extended(and_idx));
    assert!(lo.int_already_sign_extended(byte_mask));
    assert!(lo.int_already_sign_extended(ushr_16));
    assert!(!lo.int_already_sign_extended(ushr_0));
    assert!(!lo.int_already_sign_extended(and_neg));

    // Fused index and: admit bounds-elided array load even across an in-block Op::Load,
    // clear assigned_gpr on idx, and clear tail_carry_of[add_i] pointing to idx.
    lo.gp_reg_of[add_i as usize] = Some(3);
    lo.gp_reg_of[and_idx as usize] = Some(RCX);
    lo.tail_carry_of[add_i as usize] = Some(and_idx);
    lo.check_elision = crate::ir_check_elim::analyze(&lo.graph, lo.schedule);
    assert!(lo.check_elision.bounds_elided(elem_ld));
    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[and_idx as usize], Some((add_i, 1023)));
    assert_eq!(lo.gp_reg_of[and_idx as usize], None);
    assert_eq!(lo.tail_carry_of[add_i as usize], None);
}

#[test]
fn callee_saved_loop_invariants_keep_refs_in_store_and_arraystore_loops() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val_obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let arr_inv = g.add(
        Op::IndyRootRef {
            slot_addr: 0x5566_0000,
        },
        IrType::Ref,
        vec![],
        None,
    );
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let reg = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![reg, c0, NO_NODE], None);
    let astore = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![reg, mphi, arr_inv, iv, val_obj],
        Some(4),
    );
    let fstore = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![reg, astore, val_obj, c0, iv],
        Some(5),
    );
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, c1], None);
    let iff = g.add(Op::If, IrType::Control, vec![reg, c1], Some(6));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(6));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(6));
    g.set_input(reg, 1, back);
    g.set_input(mphi, 2, fstore);
    g.set_input(iv, 2, next_iv);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, iv], Some(7));

    let sched = crate::ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let mut live = crate::regalloc::build_live_model(&g, &sched);
    live.weight[arr_inv as usize] = 1;
    let mut gp_reg_of = vec![None; g.nodes.len()];
    let reg_of = vec![None; g.nodes.len()];
    let split_managed = vec![false; g.nodes.len()];
    assign_free_callee_saved_loop_invariants(
        &g,
        &sched,
        &plan,
        &live,
        &[],
        &[],
        &mut gp_reg_of,
        &reg_of,
        &split_managed,
    );
    if ir_ref_residency_enabled() {
        assert!(
            gp_reg_of[arr_inv as usize].is_some(),
            "loop-invariant Ref array must get callee-saved GPR across Store/ArrayStore(Ref) loop"
        );
    }
}

#[test]
fn establish_exact_compact_skip_sets_implicit_nn_site_at_field_mov_after_prechecks() {
    const P_CID: u32 = 98_512;
    if cratonvm_types::compact_field_count(P_CID).is_none() {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            P_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8],
                is_ref: vec![true],
                field_kinds: vec![K::Reference],
                ref_disps: vec![8],
                total_size: 16,
            }),
        );
    }

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(
        Op::IndyRootRef {
            slot_addr: 0x6677_0000,
        },
        IrType::Ref,
        vec![],
        None,
    );
    g.const_ref_meta.insert(
        0x6677_0000,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(P_CID + 1),
            non_null: true,
            ..Default::default()
        },
    );
    g.exact_array_components.insert(P_CID + 1, P_CID);
    g.final_classes.insert(P_CID);

    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let recv = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr, k0],
        Some(1),
    );
    let ld1 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, recv, recv, k0],
        Some(2),
    );
    let ld2 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, ld1, recv, k1],
        Some(3),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ld2], Some(4));
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());

    let (_, mut lo) = mk_lowerer(g);
    let (addr, live) = cratonvm_types::layout_replace_epoch_guard();
    if addr.is_null()
        || crate::compile_baked_layout_epoch(live) != 0
        || !cratonvm_types::compact_ref_fields_enabled()
        || !cratonvm_types::single_layout_domain()
        || !crate::implicit_null::active()
    {
        return;
    }

    let b0 = lo.schedule.node_to_block[ld1 as usize];
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;
    lo.proven_fields_on = true;
    lo.cur_lower_block = b0;
    lo.cur_bci = 2;
    lo.cur_node_pc = Some(2);
    lo.cur_def = Some(ld1);
    lo.layout_proven.push((NO_NODE, 0));
    lo.alloc_slot(recv);
    let slot = lo.alloc_slot(ld1);

    // Enable ZGC plain-mode gate (or read_bounds_live_check via zero addresses) so
    // `emit_zgc_unarmed_deopt(pc)` runs BEFORE the field MOV when `exact_compact_cid`
    // skipped `emit_compact_receiver_trap_at`.
    static ZGC_GATE: u8 = 0;
    lo.zgc_fused_gate = Some(&ZGC_GATE as *const u8 as usize);
    lo.emit_proven_receiver_getfield(
        ProvenReceiverMode::Establish,
        2,
        IrType::Ref,
        recv,
        0,
        slot,
        b'L',
        8,
        false,
        None,
    );

    let fault_site = lo
        .deferred_getfield_tails
        .last()
        .and_then(|t| t.implicit_nn_site)
        .or_else(|| lo.page_poll_sites.last().map(|&(site, _)| site))
        .expect("Establish with try_implicit_nn must record implicit_nn_site");
    let slice = lo.buf.as_slice();
    // Skip REX prefix (0x48..0x4F) and assert the faulting instruction opcode is MOV (0x8B)
    // referencing [receiver + disp], NOT the earlier CMP (0x80 / 0x41 0x80).
    let mut off = fault_site;
    if (slice[off] & 0xF0) == 0x40 {
        off += 1;
    }
    // Since the class-level compact proof went (unsound), Establish tests the
    // receiver's compact flag first: `TEST BYTE [recv+disp], imm8` (0xF6) is
    // then the first dereference of `recv`, and so the faulting instruction.
    assert!(
        matches!(slice[off], 0x8B | 0xF6),
        "implicit_nn_site must point at the first [recv+disp] access, got {:02X?}",
        &slice[fault_site..slice.len().min(fault_site + 8)]
    );
    // And verify no slow-path helper call exists inline (cold-tail deferred cleanly).
    assert!(
        !lo.deferred_getfield_tails.is_empty(),
        "zgc_keep_unarmed_cse must still allow deferred_getfield_tails"
    );
}

#[test]
fn instance_field_type_class_query_proves_load_ref_phi_and_cha_leaf() {
    const P_CID: u32 = 98_521;
    const ROOT_CID: u32 = 98_522;
    const LEAF_CID: u32 = 98_523;
    extern "C" fn mock_well_known(_ctx: i64, which: i64) -> i64 {
        let Some((tag, cid, idx)) = vh_const_query_decode(which) else {
            return 0;
        };
        if tag != WELL_KNOWN_FIELD_TYPE_CLASS_TAG {
            return 0;
        }
        match (cid, idx) {
            (P_CID, 0) => i64::from(P_CID) + 1 + (1i64 << 32), // concrete final P
            (ROOT_CID, 1) => i64::from(LEAF_CID) + 1,          // non-final CHA leaf
            _ => 0,
        }
    }

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let base_param = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let ring = g.add(
        Op::IndyRootRef {
            slot_addr: 0x7788_0000,
        },
        IrType::Ref,
        vec![],
        None,
    );
    g.const_ref_meta.insert(
        0x7788_0000,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(P_CID),
            non_null: true,
            ..Default::default()
        },
    );
    // Intentionally leave P_CID out of `g.final_classes` to prove VM finality bit works.
    let reg = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![reg, ring, NO_NODE], None);
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let f1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let p_next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![reg, mphi, p_phi, f0],
        Some(5),
    );
    let leaf_ld = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![reg, p_next, base_param, f1],
        Some(7),
    );
    g.field_decl_class.insert(leaf_ld, ROOT_CID);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let iff = g.add(Op::If, IrType::Control, vec![reg, c1], Some(9));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(9));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(9));
    g.set_input(reg, 1, back);
    g.set_input(mphi, 2, leaf_ld);
    g.set_input(p_phi, 2, p_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, p_phi], Some(10));

    let (_, mut lo) = mk_lowerer(g);
    lo.direct_helpers.static_base_resolver_ctx = 1;
    lo.direct_helpers.well_known_class_id = mock_well_known as *const () as usize;
    let loop_blk = lo.schedule.node_to_block[p_next as usize];
    assert_eq!(lo.exact_class_if_non_null(p_phi, loop_blk), Some(P_CID));
    assert_eq!(lo.exact_class_if_non_null(p_next, loop_blk), Some(P_CID));
    // Non-final field target must be rejected unless registered in cha_leaf_classes.
    assert_eq!(lo.exact_class_if_non_null(leaf_ld, loop_blk), None);
    lo.cha_leaf_classes.insert(LEAF_CID);
    assert_eq!(lo.exact_class_if_non_null(leaf_ld, loop_blk), Some(LEAF_CID));
}

#[test]
fn entry_epoch_guard_with_blk0_safepoint_fallback_and_opaque_osr_scope() {
    // 1. Entry block has a safepoint at bci=2 referencing a site_named value (so both
    //    earliest_entry_block_layout_epoch_bci and plan_preheader_layout_epoch_guards decline).
    //    emit_entry_layout_epoch_guard_if_needed must still emit via param fallback.
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_this = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let p_n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let root = g.add(
        Op::IndyRootRef {
            slot_addr: 0x7799_0000,
        },
        IrType::Ref,
        vec![],
        Some(2),
    );
    g.push_safepoint(crate::ir::SafepointSnapshot::new(
        2,
        vec![p_this, p_n, root],
        vec![],
        vec![],
    ));
    let reg = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, mem, NO_NODE], None);
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ld = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![reg, mphi, p_this, f0],
        Some(6),
    );
    let iff = g.add(Op::If, IrType::Control, vec![reg, p_n], Some(8));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(8));
    g.set_input(reg, 1, back);
    g.set_input(mphi, 2, ld);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, ld], Some(10));

    let (_, mut lo) = mk_lowerer(g);
    lo.num_params = 2;
    lo.num_locals = 2;
    lo.alloc_slot(p_this);
    lo.alloc_slot(p_n);
    lo.alloc_slot(root);
    lo.site_named = vec![false; lo.graph.nodes.len()];
    lo.site_named[root as usize] = true; // force preheader_flat_safepoint_ready -> false
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;

    let (addr, _) = cratonvm_types::layout_replace_epoch_guard();
    lo.emit_entry_layout_epoch_guard_if_needed();
    if !addr.is_null() {
        assert!(lo.layout_proven.contains(&(NO_NODE, 0)));
        assert!(lo.preheader_epoch_guards.is_empty());
        let loop_blk = lo.schedule.node_to_block[ld as usize];
        assert!(lo.epoch_proof_holds(loop_blk));
    }

    // 2. Opaque OSR arm between entry and loop must NOT poison epoch_proof_reaches
    //    after field_proof_reaches caches a receiver refusal in field_proof_scope_cache.
    let mut g2 = Graph::empty(16);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = s2;
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let recv = g2.add(Op::Param(0), IrType::Ref, vec![s2], None);
    let flag = g2.add(
        Op::OsrEntryFlag { header_bci: 5 },
        IrType::Int,
        vec![],
        Some(3),
    );
    let osr_if = g2.add(Op::If, IrType::Control, vec![c2, flag], Some(3));
    let osr_arm = g2.add(Op::Proj(0), IrType::Control, vec![osr_if], Some(3));
    let entry_arm = g2.add(Op::Proj(1), IrType::Control, vec![osr_if], Some(3));
    let merge = g2.add(Op::Merge, IrType::Control, vec![entry_arm, osr_arm], Some(5));
    let k0 = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let ld2 = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![merge, m2, recv, k0], Some(6));
    g2.exit = g2.add(Op::Return, IrType::Void, vec![merge, ld2], Some(8));

    let (_, lo2) = mk_lowerer(g2);
    let ld_blk = lo2.schedule.node_to_block[ld2 as usize];
    assert!(
        !lo2.field_proof_reaches(recv, 0, ld_blk, true),
        "field_proof_reaches must refuse bypass through opaque OSR arm"
    );
    assert!(
        lo2.epoch_proof_reaches(0, ld_blk),
        "epoch_proof_reaches must still allow bypass with OsrCheckInsn::LayoutEpoch"
    );
}

#[test]
fn unsigned_byte_and_fused_index_and_handle_carry_and_direct_i2l_add() {
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx_in = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let acc_in = g.add(Op::Param(1), IrType::Long, vec![start], None);
    let len64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 8, // T_BYTE
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len64],
        Some(1),
    );
    let cond = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(2));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let skip_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let kff = g.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let add_i = g.add(Op::Add, IrType::Int, vec![idx_in, k1], Some(2));
    let and_idx = g.add(Op::And, IrType::Int, vec![add_i, k63], Some(3));
    let byte_raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![body_ctrl, arr, arr, and_idx],
        Some(4),
    );
    let byte_mask = g.add(Op::And, IrType::Int, vec![byte_raw, kff], Some(4));
    let wid = g.add(Op::I2L, IrType::Long, vec![byte_mask], Some(5));
    let sum = g.add(Op::Add, IrType::Long, vec![acc_in, wid], Some(6));
    let merge = g.add(Op::Merge, IrType::Control, vec![body_ctrl, skip_ctrl], Some(7));
    let ret_phi = g.add(Op::Phi, IrType::Long, vec![merge, sum, acc_in], Some(7));
    g.exit = g.add(Op::Return, IrType::Void, vec![merge, ret_phi], Some(7));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];

    // byte_mask dropped via carry_of into I2L, add_i dropped via carry_of into and_idx.
    lo.carry_of[byte_mask as usize] = Some((RAX, wid));
    lo.home_dropped[byte_mask as usize] = true;
    lo.carry_of[add_i as usize] = Some((RAX, and_idx));
    lo.home_dropped[add_i as usize] = true;
    lo.alloc_slot(add_i);
    lo.check_elision = crate::ir_check_elim::analyze(&lo.graph, lo.schedule);
    assert!(lo.check_elision.bounds_elided(byte_raw));

    lo.prepare_unsigned_byte_array_loads();
    assert!(lo.unsigned_byte_array_loads[byte_raw as usize]);
    assert_eq!(lo.elided_byte_mask_ands.get(&byte_mask), Some(&byte_raw));

    lo.plan_fused_index_ands();
    assert_eq!(
        lo.fused_index_and[and_idx as usize],
        Some((add_i, 63)),
        "slot={:?} blocks={:?} colors={:?}",
        lo.planned_slot_off(add_i),
        lo.schedule.blocks.iter().map(|b| &b.nodes).collect::<Vec<_>>(),
        lo.slot_plan.node_color.get(add_i as usize),
    );
    assert_eq!(lo.fused_index_add[add_i as usize], Some((idx_in, 1)));
    assert_eq!(lo.carry_of[add_i as usize], None);
    assert!(lo.home_dropped[add_i as usize]);

    // Test non-Add carrier (`Op::Sub`) still preserves x_restore_home when fused into index-and.
    let mut g_sub = Graph::empty(16);
    let s2 = g_sub.add(Op::Start, IrType::Control, vec![], None);
    g_sub.entry = s2;
    let c2 = g_sub.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let m2 = g_sub.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let idx2 = g_sub.add(Op::Param(0), IrType::Int, vec![s2], None);
    let l64 = g_sub.add(Op::Const(64), IrType::Int, vec![], None);
    let arr2 = g_sub.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c2, m2, l64],
        Some(1),
    );
    let sk1 = g_sub.add(Op::Const(1), IrType::Int, vec![], None);
    let sk63 = g_sub.add(Op::Const(63), IrType::Int, vec![], None);
    let sub_i = g_sub.add(Op::Sub, IrType::Int, vec![idx2, sk1], Some(2));
    let and_sub = g_sub.add(Op::And, IrType::Int, vec![sub_i, sk63], Some(3));
    let ld_sub = g_sub.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![c2, arr2, arr2, and_sub],
        Some(4),
    );
    g_sub.exit = g_sub.add(Op::Return, IrType::Void, vec![c2, ld_sub], Some(5));
    let (_, mut lo_sub) = mk_lowerer(g_sub);
    let ns = lo_sub.graph.nodes.len();
    lo_sub.mir_mode = MirMode::Off;
    lo_sub.reg_alloc_on = true;
    lo_sub.publish_at_def_on = true;
    lo_sub.elide_unnamed_homes_on = true;
    lo_sub.use_count = vec![1; ns];
    lo_sub.deopt_named = vec![false; ns];
    lo_sub.deopt_named_reachable = vec![false; ns];
    lo_sub.home_dropped = vec![false; ns];
    lo_sub.site_named = vec![false; ns];
    lo_sub.ls_managed = vec![false; ns];
    lo_sub.carry_of = vec![None; ns];
    lo_sub.tail_carry_of = vec![None; ns];
    lo_sub.fused_test_and = vec![false; ns];
    lo_sub.test_and_remat = vec![false; ns];
    lo_sub.gp_reg_of = vec![None; ns];
    lo_sub.gp_reg_live = vec![false; ns];
    lo_sub.carry_of[sub_i as usize] = Some((RAX, and_sub));
    lo_sub.home_dropped[sub_i as usize] = true;
    lo_sub.alloc_slot(sub_i);
    lo_sub.check_elision = crate::ir_check_elim::analyze(&lo_sub.graph, lo_sub.schedule);
    lo_sub.plan_fused_index_ands();
    assert_eq!(lo_sub.fused_index_and[and_sub as usize], Some((sub_i, 63)));
    assert_eq!(lo_sub.fused_index_add[sub_i as usize], None);
    assert_eq!(lo_sub.carry_of[sub_i as usize], Some((RAX, ld_sub)));
    assert!(lo_sub.home_dropped[sub_i as usize]);

    // Test direct ADD dst, rx in try_emit_fused_add_i2l (both d != r_acc and d == r_acc).
    const RBX_REG: u8 = 3;
    const R12_REG: u8 = 12;
    const R13_REG: u8 = 13;
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l[wid as usize] = true;
    lo.home_dropped[sum as usize] = true;
    lo.gp_reg_of[acc_in as usize] = Some(RBX_REG);
    lo.mark_gp_reg_live(acc_in);
    lo.gp_reg_of[byte_mask as usize] = Some(R12_REG);
    lo.mark_gp_reg_live(byte_mask);
    lo.gp_reg_of[sum as usize] = Some(R13_REG);
    lo.cur_def = Some(sum);
    let slot = lo.alloc_slot(sum);
    let before = lo.buf.pos();
    assert!(lo.try_emit_fused_add_i2l(sum, slot));
    let bytes = &lo.buf.as_slice()[before..];
    // LEA R13, [RBX + R12] (4 bytes: 4E 8D 2C 23), zero stack stores.
    assert_eq!(bytes, &[0x4E, 0x8D, 0x2C, 0x23], "expected 1-insn LEA, got {bytes:02X?}");

    // d == r_acc: single 3-byte ADD RBX, R12.
    lo.gp_reg_of[sum as usize] = Some(RBX_REG);
    let before2 = lo.buf.pos();
    assert!(lo.try_emit_fused_add_i2l(sum, slot));
    let bytes2 = &lo.buf.as_slice()[before2..];
    assert_eq!(bytes2.len(), 3, "expected 1-insn ADD, got {bytes2:02X?}");
}

#[test]
fn fused_index_add_lea_encodings_and_frame_fallback() {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let idx_in = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let k63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let disps = [0i32, 1i32, -5i32, 1000i32];
    let mut pairs = Vec::with_capacity(disps.len());
    let mut sum_acc = idx_in;
    for (idx, &disp) in disps.iter().enumerate() {
        let k = g.add(Op::Const(disp as i64), IrType::Int, vec![], None);
        let add_n = g.add(Op::Add, IrType::Int, vec![idx_in, k], Some(idx + 1));
        let and_n = g.add(Op::And, IrType::Int, vec![add_n, k63], Some(idx + 1));
        sum_acc = g.add(Op::Add, IrType::Int, vec![sum_acc, and_n], Some(idx + 1));
        pairs.push((disp, add_n, and_n));
    }
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum_acc], Some(10));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.fused_index_and = vec![None; n];
    lo.fused_index_add = vec![None; n];

    for &(disp, add_n, and_n) in &pairs {
        lo.fused_index_add[add_n as usize] = Some((idx_in, disp));
        lo.fused_index_and[and_n as usize] = Some((add_n, 63));
    }

    let reg_cases = [
        (3u8, Register::RBX),
        (6u8, Register::RSI),
        (12u8, Register::R12),
        (13u8, Register::R13),
    ];
    for &(reg_id, expected_base) in &reg_cases {
        lo.gp_reg_of[idx_in as usize] = Some(reg_id);
        lo.mark_gp_reg_live(idx_in);
        for &(disp, _add_n, and_n) in &pairs {
            let start_pos = lo.buf.pos();
            lo.gp_load_index_rcx(and_n);
            let bytes = &lo.buf.as_slice()[start_pos..];
            let mut dec = Decoder::with_ip(64, bytes, 0x1000, DecoderOptions::NONE);
            let insns: Vec<_> = dec.iter().collect();
            assert_eq!(
                insns.len(),
                2,
                "reg={reg_id} disp={disp}: expected LEA ECX + AND ECX,63, got {insns:?} ({bytes:02X?})"
            );
            let insn = insns[0];
            assert_eq!(insn.mnemonic(), Mnemonic::Lea);
            assert_eq!(insn.op0_register(), Register::ECX);
            assert_eq!(insn.op1_kind(), OpKind::Memory);
            assert_eq!(insn.memory_base(), expected_base);
            assert_eq!(insn.memory_index(), Register::None);
            assert_eq!(
                insn.memory_displacement64() as i32,
                disp,
                "reg={reg_id} disp={disp}: wrong displacement"
            );
            assert_eq!(insns[1].mnemonic(), Mnemonic::And);
            assert_eq!(insns[1].op0_register(), Register::ECX);
            assert_eq!(insns[1].immediate8() as i32, 63);
        }
    }

    // Frame-resident fallback: clear register residency and force planned slot on idx_in.
    lo.gp_reg_live[idx_in as usize] = false;
    lo.gp_reg_of[idx_in as usize] = None;
    let base_slot = lo.alloc_slot(idx_in);
    for &(disp, _add_n, and_n) in &pairs {
        let start_pos = lo.buf.pos();
        lo.gp_load_index_rcx(and_n);
        let bytes = &lo.buf.as_slice()[start_pos..];
        let mut dec = Decoder::with_ip(64, bytes, 0x1000, DecoderOptions::NONE);
        let insns: Vec<_> = dec.iter().collect();
        if disp == 0 {
            assert_eq!(insns.len(), 2, "disp=0 frame fallback should skip ADD: {insns:?}");
            assert_eq!(insns[0].mnemonic(), Mnemonic::Mov);
            assert_eq!(insns[0].op0_register(), Register::ECX);
            assert_eq!(insns[0].op1_kind(), OpKind::Memory);
            assert_eq!(insns[0].memory_base(), Register::RBP);
            assert_eq!(insns[0].memory_displacement64() as i32, -base_slot);
            assert_eq!(insns[1].mnemonic(), Mnemonic::And);
            assert_eq!(insns[1].op0_register(), Register::ECX);
            assert_eq!(insns[1].immediate8() as i32, 63);
        } else {
            assert_eq!(insns.len(), 3, "disp={disp} frame fallback should emit MOV+ADD+AND: {insns:?}");
            assert_eq!(insns[0].mnemonic(), Mnemonic::Mov);
            assert_eq!(insns[0].op0_register(), Register::ECX);
            assert_eq!(insns[0].memory_base(), Register::RBP);
            assert_eq!(insns[0].memory_displacement64() as i32, -base_slot);
            assert_eq!(insns[1].mnemonic(), Mnemonic::Add);
            assert_eq!(insns[1].op0_register(), Register::ECX);
            let imm = if insns[1].op1_kind() == OpKind::Immediate8to32 {
                insns[1].immediate8to32()
            } else {
                insns[1].immediate32() as i32
            };
            assert_eq!(imm, disp);
            assert_eq!(insns[2].mnemonic(), Mnemonic::And);
            assert_eq!(insns[2].op0_register(), Register::ECX);
            assert_eq!(insns[2].immediate8() as i32, 63);
        }
    }
}

#[test]
fn fused_index_add_unrolled_15_zero_home_spills() {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx_in = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let len64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 10, // T_INT
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len64],
        Some(1),
    );
    let k63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let mut sum = g.add(Op::Const(0), IrType::Int, vec![], None);
    let mut add_nodes = Vec::with_capacity(15);
    let mut and_nodes = Vec::with_capacity(15);
    for k in 1i32..=15 {
        let bci = (k + 1) as usize;
        let c = g.add(Op::Const(k as i64), IrType::Int, vec![], None);
        let add_n = g.add(Op::Add, IrType::Int, vec![idx_in, c], Some(bci));
        let and_n = g.add(Op::And, IrType::Int, vec![add_n, k63], Some(bci));
        let elem = g.add(
            Op::ArrayLoad(MemKind::Int),
            IrType::Int,
            vec![ctrl, arr, arr, and_n],
            Some(bci),
        );
        sum = g.add(Op::Add, IrType::Int, vec![sum, elem], Some(bci));
        add_nodes.push((k, add_n));
        and_nodes.push(and_n);
    }
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(20));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    const RBX_REG: u8 = 3;
    const R12_REG: u8 = 12;
    lo.gp_reg_of[idx_in as usize] = Some(RBX_REG);
    lo.mark_gp_reg_live(idx_in);
    lo.gp_reg_of[arr as usize] = Some(R12_REG);
    lo.mark_gp_reg_live(arr);

    lo.check_elision = crate::ir_check_elim::analyze(&lo.graph, lo.schedule);
    lo.plan_fused_index_ands();
    for (&(k, add_n), &and_n) in add_nodes.iter().zip(&and_nodes) {
        assert_eq!(lo.fused_index_and[and_n as usize], Some((add_n, 63)), "step {k}");
        assert_eq!(lo.fused_index_add[add_n as usize], Some((idx_in, k)), "step {k}");
        assert!(lo.home_dropped[add_n as usize], "step {k} home must be dropped");
    }

    let body_blk = lo.schedule.node_to_block[add_nodes[0].1 as usize];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    let before = lo.buf.pos();
    lo.lower_block(body_blk);
    let bytes = &lo.buf.as_slice()[before..];

    for &(k, add_n) in &add_nodes {
        assert!(
            lo.node_slot[add_n as usize].is_none(),
            "step {k} fused add_n={add_n} must never allocate or spill a home slot"
        );
    }

    let mut dec = Decoder::with_ip(64, bytes, 0x2000, DecoderOptions::NONE);
    let mut lea_disps = Vec::new();
    let mut and_ecx_63_count = 0usize;
    for insn in dec.iter() {
        if insn.mnemonic() == Mnemonic::Lea
            && insn.op0_register() == Register::ECX
            && insn.op1_kind() == OpKind::Memory
            && insn.memory_base() == Register::RBX
            && insn.memory_index() == Register::None
        {
            lea_disps.push(insn.memory_displacement64() as i32);
        }
        if insn.mnemonic() == Mnemonic::And
            && insn.op0_register() == Register::ECX
            && insn.op1_kind() == OpKind::Immediate8to32
            && insn.immediate8to32() == 63
        {
            and_ecx_63_count += 1;
        }
        // Assert no standalone ADD stores or loads any [rbp - slot] by immediate 1..=15.
        if insn.mnemonic() == Mnemonic::Add && insn.op0_kind() == OpKind::Memory {
            panic!("unexpected memory ADD for fused add/and home: {insn}");
        }
    }
    let expected_disps: Vec<i32> = (1..=15).collect();
    assert_eq!(
        lea_disps, expected_disps,
        "expected 15 LEA ECX, [RBX + 1..=15] with zero home spills"
    );
    assert_eq!(and_ecx_63_count, 15, "expected 15 fused AND ECX, 63");
}

#[test]
fn fused_index_add_rejects_cross_block_add() {
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx_in = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let cond = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let len64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 10, // T_INT
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len64],
        Some(1),
    );
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(2));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let skip_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let add_n = g.add(Op::Add, IrType::Int, vec![idx_in, k1], Some(3));
    let and_n = g.add(Op::And, IrType::Int, vec![add_n, k63], Some(3));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, arr, arr, and_n],
        Some(4),
    );
    let merge = g.add(Op::Merge, IrType::Control, vec![body_ctrl, skip_ctrl], Some(5));
    let phi = g.add(Op::Phi, IrType::Int, vec![merge, elem, cond], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![merge, phi], Some(6));

    let g_ref: &'static Graph = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_ref);
    let blk0 = sched.node_to_block[iff as usize];
    let body_blk = sched.node_to_block[and_n as usize];
    assert_ne!(blk0, body_blk);
    // Force add_n to live in blk0 (earlier block than and_n) before iff.
    if sched.node_to_block[add_n as usize] != blk0 {
        let old_blk = sched.node_to_block[add_n as usize];
        sched.blocks[old_blk as usize].nodes.retain(|&id| id != add_n);
        sched.blocks[blk0 as usize].nodes.push(add_n);
        sched.node_to_block[add_n as usize] = blk0;
    }
    let sched_ref: &'static Schedule = Box::leak(Box::new(sched));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_ref, sched_ref, None)));
    let mut lo = tests::lowerer_over(g_ref, sched_ref, plan, 4096);

    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.alloc_slot(add_n);
    lo.check_elision = crate::ir_check_elim::analyze(&lo.graph, lo.schedule);
    lo.plan_fused_index_ands();

    assert_eq!(
        lo.fused_index_add[add_n as usize], None,
        "cross-block Op::Add must NOT fuse into fused_index_add"
    );
    assert_eq!(lo.fused_index_and[and_n as usize], Some((add_n, 63)));
    assert!(!lo.home_dropped[add_n as usize]);
}

#[test]
fn fused_index_and_runtime_mask_and_unelided_bounds_no_reload() {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr_byte = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let arr_tab = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let idx_in = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let hash_in = g.add(Op::Param(3), IrType::Int, vec![start], None);
    let _ = hash_in;
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k63 = g.add(Op::Const(63), IrType::Int, vec![], None);

    // Unelided bounds: Param byte[] with (idx_in + 1) & 63,
    // followed by runtime mask (ld_byte & (arr_tab.length - 1)) feeding ArrayLoad right after.
    let add_n = g.add(Op::Add, IrType::Int, vec![idx_in, k1], Some(1));
    let and_const = g.add(Op::And, IrType::Int, vec![add_n, k63], Some(1));
    let ld_byte = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![ctrl, mem, arr_byte, and_const],
        Some(2),
    );
    let len_tab = g.add(Op::ArrayLength, IrType::Int, vec![ctrl, ld_byte, arr_tab], Some(3));
    let mask_var = g.add(Op::Sub, IrType::Int, vec![len_tab, k1], Some(3));
    let and_var = g.add(Op::And, IrType::Int, vec![ld_byte, mask_var], Some(3));
    let ld_tab = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, len_tab, arr_tab, and_var],
        Some(4),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![ld_byte, ld_tab], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(6));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[idx_in as usize] = Some(3); // RBX
    lo.mark_gp_reg_live(idx_in);
    lo.gp_reg_of[arr_byte as usize] = Some(12); // R12
    lo.mark_gp_reg_live(arr_byte);
    lo.gp_reg_of[arr_tab as usize] = Some(13); // R13
    lo.mark_gp_reg_live(arr_tab);

    lo.check_elision = crate::ir_check_elim::analyze(&lo.graph, lo.schedule);
    assert!(!lo.check_elision.bounds_elided(ld_byte));
    lo.plan_fused_index_ands();

    assert_eq!(lo.fused_index_and[and_const as usize], Some((add_n, 63)));
    assert_eq!(lo.fused_index_add[add_n as usize], Some((idx_in, 1)));
    assert!(lo.home_dropped[and_const as usize]);
    assert_eq!(
        lo.carry_of[and_var as usize],
        Some((RCX, ld_tab)),
        "and_var={and_var} ld_tab={ld_tab} blocks={:?}",
        lo.schedule.blocks.iter().map(|b| &b.nodes).collect::<Vec<_>>()
    );
    assert!(lo.home_dropped[and_var as usize]);

    let blk = lo.schedule.node_to_block[and_var as usize];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    let before = lo.buf.pos();
    lo.lower_block(blk);
    let bytes = &lo.buf.as_slice()[before..];

    assert!(lo.node_slot[and_const as usize].is_none());
    assert!(lo.node_slot[add_n as usize].is_none());
    // and_var is lowered via store_rax(slot), whose home store is dropped.
    let mut dec = Decoder::with_ip(64, bytes, 0x3000, DecoderOptions::NONE);
    let insns: Vec<_> = dec.iter().collect();
    let has_lea_rbx_1 = insns.iter().any(|i| {
        i.mnemonic() == Mnemonic::Lea
            && i.op0_register() == Register::ECX
            && i.memory_base() == Register::RBX
            && i.memory_displacement64() == 1
    });
    assert!(has_lea_rbx_1, "expected LEA ECX, [RBX + 1] even with unelided bounds");
    assert_eq!(lo.carry_stores_dropped, 1, "runtime-mask Op::And store must be dropped");
    assert_eq!(lo.carries_read, 1, "ArrayLoad must consume runtime-mask Op::And from RCX");
    if let Some(var_slot) = lo.node_slot[and_var as usize] {
        let disp = -(i32::try_from(var_slot.get()).unwrap());
        let reloaded = insns.iter().any(|i| {
            i.mnemonic() == Mnemonic::Mov
                && i.op0_register() == Register::ECX
                && i.op1_kind() == OpKind::Memory
                && i.memory_base() == Register::RBP
                && i.memory_displacement64() as i32 == disp
        });
        assert!(!reloaded, "runtime-mask Op::And [rbp{disp:+}] must not be reloaded into ECX");
    }
}

#[test]
fn try_emit_fused_add_i2l_carried_x_and_emit_add_lea_reg_reg_direct() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let acc_in = g.add(Op::Param(0), IrType::Long, vec![start], None);
    let arr = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let b = g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![ctrl, arr, arr, idx], Some(1));
    let wid = g.add(Op::I2L, IrType::Long, vec![b], Some(2));
    let sum = g.add(Op::Add, IrType::Long, vec![acc_in, wid], Some(3));
    let fld = g.add(Op::Param(3), IrType::Long, vec![start], None);
    let sum2 = g.add(Op::Add, IrType::Long, vec![acc_in, fld], Some(4));
    let ret_sum = g.add(Op::Add, IrType::Long, vec![sum, sum2], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ret_sum], Some(6));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l[wid as usize] = true;
    lo.home_dropped = vec![false; n];
    lo.home_dropped[sum as usize] = true;
    lo.home_dropped[sum2 as usize] = true;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];

    const R12_REG: u8 = 12;
    const R14_REG: u8 = 14;
    const R15_REG: u8 = 15;
    lo.gp_reg_of[acc_in as usize] = Some(R12_REG);
    lo.mark_gp_reg_live(acc_in);
    lo.gp_reg_of[sum as usize] = Some(R12_REG);
    lo.live_carry = Some((b, sum, RAX, lo.buf.pos()));
    lo.cur_def = Some(sum);
    let slot = lo.alloc_slot(sum);
    let p0 = lo.buf.pos();
    assert!(lo.try_emit_fused_add_i2l(sum, slot));
    let b0 = &lo.buf.as_slice()[p0..];
    // ADD R12, RAX = [49, 01, C4] (1 instruction, zero MOVSXD / RCX / LEA).
    assert_eq!(b0, &[0x49, 0x01, 0xC4], "expected 1-insn ADD R12, RAX, got {b0:02X?}");

    // emit_add_lea_reg_reg when dst == base: 3-byte ADD R14, R15 instead of 4-byte LEA.
    lo.live_carry = None;
    lo.gp_reg_of[acc_in as usize] = Some(R14_REG);
    lo.mark_gp_reg_live(acc_in);
    lo.gp_reg_of[fld as usize] = Some(R15_REG);
    lo.mark_gp_reg_live(fld);
    lo.gp_reg_of[sum2 as usize] = Some(R14_REG);
    lo.cur_def = Some(sum2);
    let slot2 = lo.alloc_slot(sum2);
    let p1 = lo.buf.pos();
    assert!(matches!(
        lo.emit_add_lea_reg_reg(sum2, slot2, acc_in, fld, true),
        AddForm::Done
    ));
    let b1 = &lo.buf.as_slice()[p1..];
    assert_eq!(b1, &[0x4D, 0x01, 0xFE], "expected 3-byte ADD R14, R15, got {b1:02X?}");
}

#[test]
fn intra_block_rax_preserved_across_fused_exact_class_guard() {
    let cid = 901u32;
    let (ptr, len) = crate::intern_typecheck_target_with_finality("w4/BoxedInt", Some(cid), true);
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let cond = g.add(
        Op::InstanceOf {
            name_ptr: ptr as usize,
            name_len: len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem, obj],
        Some(1),
    );
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Control, vec![ctrl, cond], Some(1));
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, obj], Some(2));

    let (_, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.publish_reload_elide_on = true;
    lo.publish_reload_excluded = vec![false; n];
    lo.publish_reload_elided = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.alloc_slot(obj);

    let saved = lo.rax_home_mirror;
    let pos_before = lo.buf.pos();
    // Simulate guard keeping RAX valid across pure TEST/CMP/Jcc:
    lo.note_rax_holds_node(obj);
    assert!(lo.rax_home_mirror.is_some());
    // Emit a pure CMP/TEST + preserve:
    lo.buf.emit(&[0x48, 0x85, 0xC0]);
    lo.preserve_rax_home_mirror_from(lo.rax_home_mirror, lo.rax_home_mirror_node, lo.buf.pos() - 3);
    let before_load = lo.buf.pos();
    lo.gp_load_value(RAX, obj);
    assert_eq!(
        lo.buf.pos(),
        before_load,
        "gp_load_value(RAX, obj) must emit 0 bytes when rax_home_mirror preserved"
    );

    // bind_field_receiver falls back to RAX when resident in CALL_ARG_REGS[0]
    // (or when reg_alloc_on && operand_in_place_on are both false).
    lo.reg_alloc_on = true;
    lo.gp_reg_of[obj as usize] = Some(CALL_ARG_REGS[0]);
    lo.mark_gp_reg_live(obj);
    assert!(
        !lo.field_receiver_stays_in_gpr(obj),
        "CALL_ARG_REGS[0] must NOT be treated as preserved across bind_field_receiver"
    );
    lo.gp_reg_of[obj as usize] = Some(3); // RBX
    lo.mark_gp_reg_live(obj);
    assert!(lo.field_receiver_stays_in_gpr(obj));
    lo.reg_alloc_on = false;
    lo.operand_in_place_on = false;
    assert!(!lo.field_receiver_stays_in_gpr(obj));
    let _ = (saved, pos_before);
}
