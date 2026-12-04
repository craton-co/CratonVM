// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn opcost_getfield_and_typecheck_compile_compact() {
    use iced_x86::{Decoder, DecoderOptions};
    use std::collections::{HashMap, HashSet};

    // 1. Build OpCostRows.getfield
    let code: [u8; 37] = [
        0x09, 0x40, 0xb2, 0x00, 0x01, 0x4e, 0x03, 0x36, 0x04, 0x15, 0x04, 0x1a, 0xa2, 0x00,
        0x17, 0x1f, 0x2d, 0xb4, 0x00, 0x02, 0x85, 0x61, 0x40, 0x2d, 0xb4, 0x00, 0x03, 0x4e,
        0x84, 0x04, 0x01, 0xa7, 0xff, 0xea, 0x00, 0x1f, 0xad,
    ];
    let mut b = crate::ir::IrBuilder::new(1, 5);
    b.set_param_types(&[IrType::Int]);
    b.set_static_field_info(HashMap::from([(2usize, (9u32, 0usize, b'L', false))]));
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    let root_slot: &'static mut usize = Box::leak(Box::new(0x1000_0000usize));
    let mut folds = crate::ir::ConstFoldTables::default();
    folds
        .static_final_const_refs
        .insert((9u32, 0u32), (root_slot as *mut usize as usize, 10u32));
    b.set_const_folds(folds);
    b.set_field_info(HashMap::from([(17usize, (0usize, b'I')), (24usize, (1usize, b'L'))]));
    b.set_field_decl_classes(HashMap::from([(17usize, 10u32), (24usize, 10u32)]));
    let mut g = b.build(&code, code.len()).expect("IrBuilder builds getfield");
    g.proven_compact_withdrawn_pcs = Some(HashSet::new());
    crate::ir_optimize::optimize(&mut g);
    let sched = crate::ir_schedule::schedule(&g);

    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.getfield = 0x1000_0000usize;
    helpers.getstatic = 0x1000_0000usize;
    let rb_table: &'static [u64; 6] = Box::leak(Box::new([0u64; 6]));
    helpers.read_bounds_addr = rb_table.as_ptr() as usize;
    let mut gate_bytes = Box::new([0u8; 8]);
    let gate_addr = gate_bytes.as_mut_ptr() as usize;
    helpers.ref_store_pre_gate = gate_addr;
    helpers.ref_store_post_gate = gate_addr + 1;
    helpers.ref_store_post_young_floor = gate_addr + 2;
    helpers.safepoint_flag_addr = gate_addr + 4;
    helpers.safepoint_slow_path = 0x2000_0000usize;
    let mut compact_fields = HashMap::new();
    compact_fields.insert((17usize, false), (16u32, false, b'I'));
    compact_fields.insert((24usize, true), (8u32, true, b'L'));

    let cm = lower_inner_with_direct_helpers(
        &crate::DirectHelperTable::EMPTY,
        &g,
        &sched,
        1,
        5,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &crate::ir::IrInlineFrameSites::default(),
    )
    .expect("getfield compiles");
    let bytes = cm.code_bytes();
    let mut dec = Decoder::with_ip(64, bytes, bytes.as_ptr() as u64, DecoderOptions::NONE);
    let mut insn = iced_x86::Instruction::default();
    let mut count = 0usize;
    while dec.can_decode() {
        dec.decode_out(&mut insn);
        count += 1;
    }
    assert!(count > 0 && bytes.len() < 4096, "unexpected getfield code len {}", bytes.len());

    // 2. Build OpCostRows.typeCheck
    let tc_code: [u8; 82] = [
        0x09, 0x40, 0xb2, 0x00, 0x01, 0x4e, 0xb2, 0x00, 0x02, 0x3a, 0x04, 0x03, 0x36, 0x05,
        0x15, 0x05, 0x1a, 0xa2, 0x00, 0x3f, 0x15, 0x05, 0x04, 0x7e, 0x9a, 0x00, 0x0d, 0x2d,
        0x15, 0x05, 0x10, 0x07, 0x7e, 0x32, 0xa7, 0x00, 0x0a, 0x19, 0x04, 0x15, 0x05, 0x06,
        0x7e, 0x32, 0x3a, 0x06, 0x19, 0x06, 0xc1, 0x00, 0x03, 0x99, 0x00, 0x12, 0x1f, 0x19,
        0x06, 0xc0, 0x00, 0x03, 0xb4, 0x00, 0x04, 0x85, 0x61, 0x40, 0xa7, 0x00, 0x08, 0x1f,
        0x0a, 0x61, 0x40, 0x00, 0x84, 0x05, 0x01, 0xa7, 0xff, 0xc1, 0x1f, 0xad,
    ];
    let target: &'static str = Box::leak("OpCostRows$P".to_string().into_boxed_str());
    let mut b2 = crate::ir::IrBuilder::new(1, 7);
    b2.set_param_types(&[IrType::Int]);
    b2.set_static_field_info(HashMap::from([
        (2usize, (9u32, 0usize, b'[', false)),
        (6usize, (9u32, 1usize, b'[', false)),
    ]));
    b2.set_static_final_exact_classes(HashMap::from([
        ((9u32, 0u32), 11u32),
        ((9u32, 1u32), 12u32),
    ]));
    let slot0: &'static mut usize = Box::leak(Box::new(0x1000_0000usize));
    let slot1: &'static mut usize = Box::leak(Box::new(0x1000_1000usize));
    let mut folds2 = crate::ir::ConstFoldTables::default();
    folds2
        .static_final_const_refs
        .insert((9u32, 0u32), (slot0 as *mut usize as usize, 11u32));
    folds2
        .static_final_const_refs
        .insert((9u32, 1u32), (slot1 as *mut usize as usize, 12u32));
    b2.set_const_folds(folds2);
    b2.set_instanceof_info(HashMap::from([(48usize, (target.as_ptr() as usize, target.len()))]));
    b2.set_checkcast_info(HashMap::from([(57usize, (target.as_ptr() as usize, target.len()))]));
    b2.set_field_info(HashMap::from([(60usize, (0usize, b'I'))]));
    b2.set_field_decl_classes(HashMap::from([(60usize, 10u32)]));
    let mut g2 = b2.build(&tc_code, tc_code.len()).expect("IrBuilder builds typeCheck");
    g2.proven_compact_withdrawn_pcs = Some(HashSet::new());
    crate::ir_optimize::optimize(&mut g2);
    let sched2 = crate::ir_schedule::schedule(&g2);

    let mut tc_helpers = helpers;
    tc_helpers.instanceof_check = 0x1000_2000usize;
    tc_helpers.checkcast = 0x1000_3000usize;
    let mut tc_compact = HashMap::new();
    tc_compact.insert((60usize, false), (16u32, false, b'I'));

    let cm2 = lower_inner_with_direct_helpers(
        &crate::DirectHelperTable::EMPTY,
        &g2,
        &sched2,
        1,
        7,
        &tc_helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &tc_compact,
        &crate::ir::IrInlineFrameSites::default(),
    )
    .expect("typeCheck compiles");
    let bytes2 = cm2.code_bytes();
    assert!(!bytes2.is_empty() && bytes2.len() < 8192, "unexpected typeCheck code len {}", bytes2.len());
    drop(gate_bytes);
}

#[test]
fn cold_lazy_homes_admit_unbox_load_user_and_drop_hot_home_store() {
    use crate::ir::UnboxOp;

    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let keys = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));

    let key = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c, m, keys, idx], Some(10));
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 15,
        },
        IrType::Int,
        vec![c, key, key],
        Some(14),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![c, unbox], Some(18));
    g.entry = s;
    g.exit = ret;

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![keys, idx, key, unbox];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak = Box::leak(Box::new(plan));
    let mut lo = super::super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.proven_scope_on = true;
    lo.layout_proven.push((NO_NODE, 0));
    lo.layout_guard_deopt_on = true;
    lo.leaf_entry.plan.leaf_frame = false;
    lo.read_bounds_addr = 0x1000;
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);

    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_nameable = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.test_guard_cond = vec![None; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[key as usize] = Some(9); // R9
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;

    lo.opcost_prepare_fast_plans();
    assert!(lo.opcost_is_cold_lazy_home(key), "Ref in R9 feeding Op::Unbox must get cold lazy home");
    assert!(
        lo.lazy_ref_sites.get(&unbox).is_some_and(|v| v.contains(&key)),
        "Op::Unbox must hook Ref input key in lazy_ref_sites"
    );
    lo.opcost_reset_compile_guards();
}

#[test]
fn n2a_n2b_cold_lazy_homes_follow_fused_cmp_guard_and_exact_class_guard_compact_seed() {
    use std::collections::HashSet;

    let mut g = Graph::empty(0);
    let st = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![st], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![st], Some(0));
    let keys = g.add(Op::Param(0), IrType::Ref, vec![st], Some(0));
    let tab = g.add(Op::Param(1), IrType::Ref, vec![st], Some(0));
    let idx = g.add(Op::Param(2), IrType::Int, vec![st], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let off = g.add(Op::Const(8), IrType::Int, vec![], None);

    // Dominating ArrayLoads prove `(keys, idx)` and `(tab, idx)` non-null & bounds-elided.
    let k_pre = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, keys, idx], Some(2));
    let node_pre = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, tab, idx], Some(3));

    // k (R14) and node (R8), with Guard(ExactClassIs(HashMap$Node)(node)) seeding compact proof.
    let k = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, keys, idx], Some(4));
    let node = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, k, tab, idx], Some(6));
    let exact_node = g.add(Op::ExactClassIs { class_id: 42 }, IrType::Int, vec![node], Some(8));
    let grd_exact = g.add(Op::Guard { bci: 8 }, IrType::Control, vec![ctrl, exact_node], Some(8));
    // Also an And-zero guard in the span (test_guard_cond on its Cmp).
    let and_mask = g.add(Op::And, IrType::Int, vec![idx, one], Some(9));
    let cmp_and0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![and_mask, zero], Some(9));
    let grd_and0 = g.add(Op::Guard { bci: 9 }, IrType::Control, vec![grd_exact, cmp_and0], Some(9));

    let n_hash = g.add(Op::Load(MemKind::Int), IrType::Int, vec![grd_and0, node, node, off], Some(10));
    let n_key = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![grd_and0, n_hash, node, off], Some(12));
    let cmp_key = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![n_key, k], Some(14));
    let grd_key = g.add(Op::Guard { bci: 14 }, IrType::Control, vec![grd_and0, cmp_key], Some(14));
    let n_val = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![grd_key, n_key, node, off], Some(16));

    // Negative N2a case: a value whose fused Cmp feeds block terminator Op::If must NOT drop home.
    let k_term = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![grd_key, n_val, keys, idx], Some(18));
    let cmp_term = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![k_term, zero], Some(20));
    let if_term = g.add(Op::If, IrType::Control, vec![grd_key, cmp_term], Some(20));
    let exit_t = g.add(Op::Proj(0), IrType::Control, vec![if_term], Some(22));
    let exit_f = g.add(Op::Proj(1), IrType::Control, vec![if_term], Some(24));
    g.entry = st;
    let ret_t = g.add(Op::Return, IrType::Void, vec![exit_t, n_val, k_pre, node_pre], Some(22));
    let _ret_f = g.add(Op::Return, IrType::Void, vec![exit_f, zero], Some(24));
    g.exit = ret_t;
    g.proven_compact_withdrawn_pcs = Some(HashSet::new());

    let sp_exact = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(8, vec![k, node], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(grd_exact, sp_exact));
    let sp_key = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(14, vec![k, node], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(grd_key, sp_key));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![
        keys, tab, idx, zero, one, off, k_pre, node_pre, k, node, exact_node, grd_exact,
        and_mask, cmp_and0, grd_and0, n_hash, n_key, cmp_key, grd_key, n_val, k_term,
        cmp_term,
    ];
    sched.blocks[0].terminator = Some(if_term);
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    sched.node_to_block[if_term as usize] = 0;
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak = Box::leak(Box::new(plan));
    let mut lo = super::super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.proven_scope_on = true;
    lo.layout_proven.push((NO_NODE, 0));
    lo.layout_guard_deopt_on = true;
    lo.leaf_entry.plan.leaf_frame = false;
    lo.getfield = 0x1000;
    lo.read_bounds_addr = 0x1000;
    lo.g1_barrier_addr = 0x2000;
    lo.compact_fields.insert((10, false), (12, false, b'I'));
    lo.compact_fields.insert((12, true), (16, true, b'L'));
    lo.compact_fields.insert((16, true), (24, true, b'L'));
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    assert!(lo.check_elision.null_elided(k) && lo.check_elision.bounds_elided(k));
    assert!(lo.check_elision.null_elided(node) && lo.check_elision.bounds_elided(node));

    lo.deopt_named = vec![false; n];
    lo.deopt_named[k as usize] = true;
    lo.deopt_named[node as usize] = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named_reachable[k as usize] = true;
    lo.deopt_named_reachable[node as usize] = true;
    lo.deopt_nameable = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.test_guard_cond = vec![None; n];
    lo.test_guard_cond[cmp_and0 as usize] = Some((idx, 1, false));
    lo.fused_cmp = vec![false; n];
    lo.fused_cmp[cmp_key as usize] = true;
    lo.fused_cmp[cmp_term as usize] = true;
    lo.fused_cmp[exact_node as usize] = true;
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[k as usize] = Some(14); // R14
    lo.gp_reg_of[node as usize] = Some(8); // R8 (is_cs)
    lo.gp_reg_of[k_term as usize] = Some(13); // R13 (used by terminator via fused Cmp)
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;

    lo.opcost_prepare_fast_plans();
    assert!(
        lo.opcost_is_cold_lazy_home(k),
        "k (R14) must follow fused Cmp to Guard(node.key == k) and drop hot home"
    );
    assert!(
        lo.lazy_ref_sites.get(&grd_key).is_some_and(|v| v.contains(&k)),
        "Guard(node.key == k) must hook k in lazy_ref_sites"
    );
    assert!(
        lo.opcost_is_cold_lazy_home(node),
        "node (R8) must drop hot home across Guard(ExactClassIs) -> Loads"
    );
    assert!(
        lo.lazy_ref_sites.get(&n_hash).is_some_and(|v| v.contains(&node)),
        "n_hash must hook node in lazy_ref_sites"
    );
    assert!(
        !lo.opcost_is_cold_lazy_home(k_term),
        "k_term feeding fused Cmp of block terminator Op::If must NOT drop hot home"
    );
    lo.opcost_reset_compile_guards();
}

#[test]
fn n2c_unbox_i2l_add_drops_home_when_acc_is_in_memory() {
    use crate::ir::UnboxOp;

    let mut g = Graph::empty(0);
    let st = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![st], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![st], Some(0));
    let recv0 = g.add(Op::Param(0), IrType::Ref, vec![st], Some(0));
    let recv1 = g.add(Op::Param(1), IrType::Ref, vec![st], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let acc = g.add(Op::Add, IrType::Long, vec![c0, c0], Some(2));
    let acc_dropped = g.add(Op::Add, IrType::Long, vec![c0, c0], Some(3));

    let unbox0 = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 15,
        },
        IrType::Int,
        vec![ctrl, mem, recv0],
        Some(4),
    );
    let i2l0 = g.add(Op::I2L, IrType::Long, vec![unbox0], Some(6));
    let sum1 = g.add(Op::Add, IrType::Long, vec![acc, i2l0], Some(8));

    // Negative case: acc_dropped has home_dropped == true and no GPR -> must NOT fuse/drop.
    let unbox1 = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 15,
        },
        IrType::Int,
        vec![ctrl, unbox0, recv1],
        Some(10),
    );
    let i2l1 = g.add(Op::I2L, IrType::Long, vec![unbox1], Some(12));
    let sum2 = g.add(Op::Add, IrType::Long, vec![acc_dropped, i2l1], Some(14));
    g.entry = st;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum1, sum2], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![
        recv0, recv1, c0, acc, acc_dropped, unbox0, i2l0, sum1, unbox1, i2l1, sum2,
    ];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak = Box::leak(Box::new(plan));
    let mut lo = super::super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.phi_copy_regs_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.operand_in_place_on = true;
    lo.proven_fields_on = true;
    lo.proven_scope_on = true;
    lo.layout_proven.push((NO_NODE, 0));
    lo.layout_guard_deopt_on = true;
    lo.poison_int_high_on = false;
    lo.leaf_entry.plan.leaf_frame = false;

    lo.use_count = vec![1; n];
    lo.use_count[unbox0 as usize] = 2; // memory token edge to unbox1
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_nameable = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[acc_dropped as usize] = true;
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.test_guard_cond = vec![None; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];

    lo.opcost_prepare_fast_plans();
    assert!(lo.fused_i2l[i2l0 as usize], "i2l0 must fuse when acc is in memory");
    assert!(lo.home_dropped[unbox0 as usize], "unbox0 must drop home store when acc is in memory");
    assert_eq!(lo.carry_of[unbox0 as usize], Some((RAX, sum1)));
    assert!(!lo.home_dropped[unbox1 as usize], "unbox1 must NOT drop home when acc has dropped home");
    assert_eq!(lo.carry_of[unbox1 as usize], None);

    let _acc_slot = lo.alloc_slot(acc);
    let _u0_slot = lo.alloc_slot(unbox0);
    let s1_slot = lo.alloc_slot(sum1);
    lo.cur_lower_block = 0;
    lo.defined_nodes = vec![true; n];
    lo.note_fused_exact_class_guard_proven(recv0, 15);
    lo.cur_def = Some(unbox0);
    lo.lower_data_node(unbox0);
    assert_eq!(lo.def_home_stores, 0, "unbox0 must emit zero hot home stores");
    assert!(lo.carry_stores_dropped >= 1);
    lo.cur_def = Some(sum1);
    let before_alus = lo.operand_in_place_alus;
    assert!(lo.try_emit_fused_add_i2l(sum1, s1_slot));
    assert!(lo.operand_in_place_alus > before_alus, "try_emit_fused_add_i2l must add acc from memory frame");
    lo.opcost_reset_compile_guards();
}
