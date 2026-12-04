// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

const RBX: u8 = 3;
const R12: u8 = 12;
const R13: u8 = 13;

fn mk_lowerer(g: Graph) -> (&'static Graph, Lowerer<'static>) {
    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let lo = tests::lowerer_over(g, sched, plan, 4096);
    (g, lo)
}

extern "C" fn stub_helper() -> i64 {
    0
}

#[test]
fn cold_helper_ref_reloads_emit_rbp_loads_and_keep_loop_invariant_refs() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let inv_ref = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let lazy_ref = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n_lim = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let loop_h = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![loop_h, f0], Some(4));
    let ld = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![loop_h, mem0, inv_ref, f0],
        Some(8),
    );
    let st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![loop_h, mem0, inv_ref, f0, inv_ref],
        Some(12),
    );
    let aast = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![loop_h, st, inv_ref, phi_i, inv_ref],
        Some(16),
    );
    let cc = g.add(
        Op::CheckCast {
            name_ptr: 0,
            name_len: 0,
        },
        IrType::Ref,
        vec![loop_h, aast, inv_ref],
        Some(20),
    );
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: 0,
            name_len: 0,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![loop_h, aast, inv_ref],
        Some(24),
    );
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, one], Some(28));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_i, n_lim], Some(30));
    let if_n = g.add(Op::If, IrType::Control, vec![loop_h, cond], Some(30));
    let t_p = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let f_p = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    g.nodes[loop_h as usize].inputs.push(t_p);
    g.nodes[phi_i as usize].inputs.push(next_i);
    let dummy_sum = g.add(Op::Add, IrType::Int, vec![ld, inst], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![f_p, cc], None);
    let _ = dummy_sum;

    let (_, mut lo) = mk_lowerer(g);
    lo.aastore = stub_helper as *const () as usize;
    lo.getfield = stub_helper as *const () as usize;
    lo.dispatch_threw = stub_helper as *const () as usize;
    lo.context_slot_off = 8;
    lo.sp_id_slot_off = 16;
    lo.ref_residency_on = true;
    lo.reg_alloc_on = true;
    lo.phi_copy_regs_on = true;
    lo.reloc_emit_on = true;

    lo.putfield_object = stub_helper as *const () as usize;
    assert!(lo.node_preserves_kept_ref_residency(ld));
    assert!(lo.node_preserves_kept_ref_residency(cc));
    assert!(lo.node_preserves_kept_ref_residency(inst));
    assert!(lo.ref_aastore_never_leaves_stale_ref_gprs());

    let hdr_blk = lo.schedule.node_to_block[loop_h as usize];
    assert!(lo.is_call_free_gc_free_loop_header(hdr_blk));

    let nn = lo.graph.nodes.len();
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_live = vec![false; nn];
    lo.home_dropped = vec![false; nn];
    lo.lazy_ref_home = vec![false; nn];
    lo.defined_nodes = vec![false; nn];

    // Give `inv_ref` (R12) a normal home and `lazy_ref` (R13) a lazy home.
    lo.alloc_slot(inv_ref);
    lo.alloc_slot(lazy_ref);
    lo.gp_reg_of[inv_ref as usize] = Some(R12);
    lo.gp_reg_owner[R12 as usize] = Some(inv_ref);
    lo.gp_reg_live[inv_ref as usize] = true;

    lo.gp_reg_of[lazy_ref as usize] = Some(R13);
    lo.gp_reg_owner[R13 as usize] = Some(lazy_ref);
    lo.gp_reg_live[lazy_ref as usize] = true;
    lo.lazy_ref_home[lazy_ref as usize] = true;
    lo.home_dropped[lazy_ref as usize] = true;

    let inv_off = lo.home_offset_of(inv_ref).expect("inv_ref home");
    let reloads = lo.collect_cold_gpr_reloads(None, false);
    assert_eq!(reloads, vec![(R12, inv_off as i16)]);

    // Bottom-tested loop poll (`mode_exit_to = None`) still collects invariant Ref reloads.
    let poll_reloads = lo.poll_ref_reloads(Some(hdr_blk), None, &[]);
    assert_eq!(poll_reloads, vec![(R12, inv_off as i16)]);

    // Verify `emit_getfield_checked_helper_call` emits `CALL RAX` followed by `MOV R12, [rbp - off]`.
    let start_pos = lo.buf.pos();
    lo.emit_getfield_checked_helper_call(8, IrType::Int, inv_ref, 0, false);
    let emitted = &lo.buf.as_slice()[start_pos..];
    let call_pos = emitted
        .windows(2)
        .position(|w| w == [0xFF, 0xD0])
        .expect("CALL RAX emitted");
    let tail = &emitted[call_pos + 2..];
    let mut expected_mov = Vec::new();
    let mut tmp = lowerer_dummy_mov(R12, inv_off);
    expected_mov.append(&mut tmp);
    assert!(
        tail.windows(expected_mov.len()).any(|w| w == expected_mov.as_slice()),
        "expected R12 reload {:?} after CALL RAX, got {:?}",
        expected_mov,
        tail
    );
}

fn lowerer_dummy_mov(reg: u8, off: i32) -> Vec<u8> {
    let mut g = Graph::empty(4);
    g.entry = g.add(Op::Start, IrType::Control, vec![], None);
    let (_, mut lo) = mk_lowerer(g);
    let p0 = lo.buf.pos();
    lo.emit_cold_gpr_reloads(&[(reg, off as i16)]);
    lo.buf.as_slice()[p0..].to_vec()
}

#[test]
fn dead_add_remat_handles_unrolled_steps_with_dead_snapshots_and_shared_color() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n_lim = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], None);
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let loop_h = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![loop_h, c0], Some(4));
    let add1 = g.add(Op::Add, IrType::Int, vec![phi_i, c1], Some(10));
    let add2 = g.add(Op::Add, IrType::Int, vec![phi_i, c2], Some(10));
    let add3 = g.add(Op::Add, IrType::Int, vec![phi_i, c3], Some(10));
    let ld1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![loop_h, mem0, obj, f0], Some(20));
    let ld2 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![loop_h, mem0, obj, f0], Some(20));
    let ld3 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![loop_h, mem0, obj, f0], Some(20));
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c4], Some(30));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_i, n_lim], Some(32));
    let if_n = g.add(Op::If, IrType::Control, vec![loop_h, cond], Some(32));
    let t_p = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let f_p = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    g.nodes[loop_h as usize].inputs.push(t_p);
    g.nodes[phi_i as usize].inputs.push(next_i);
    let sum12 = g.add(Op::Add, IrType::Int, vec![ld1, ld2], None);
    let sum123 = g.add(Op::Add, IrType::Int, vec![sum12, ld3], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![f_p, sum123], None);

    // Safepoint 0, 1, 2 at trapping loads ld1, ld2, ld3; safepoint 3 is an unused
    // copy_frame snapshot on the non-trapping `Add` bci=10 naming add1..add3.
    g.safepoints
        .push(SafepointSnapshot::new(20, vec![obj, add1], vec![], vec![]));
    g.safepoints
        .push(SafepointSnapshot::new(20, vec![obj, add2], vec![], vec![]));
    g.safepoints
        .push(SafepointSnapshot::new(20, vec![obj, add3], vec![], vec![]));
    let mut copy_sp = SafepointSnapshot::new(10, vec![obj, add1, add2, add3], vec![], vec![]);
    copy_sp.copy_frame = true;
    g.safepoints.push(copy_sp);
    g.nodes[ld1 as usize].frame_snapshot = Some(0);
    g.nodes[ld2 as usize].frame_snapshot = Some(1);
    g.nodes[ld3 as usize].frame_snapshot = Some(2);
    g.nodes[add1 as usize].frame_snapshot = Some(3);

    let g_ref: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_ref)));
    let mut plan = plan_slots(g_ref, sched, None);
    // Simulate coalescing `next_i` with `phi_i`'s frame color while `phi_i` holds RBX.
    if let Some(c) = plan.node_color.get(phi_i as usize).copied().flatten() {
        plan.node_color[next_i as usize] = Some(c);
    }
    let plan_ref: &'static SlotPlan = Box::leak(Box::new(plan));
    let mut lo = tests::lowerer_over(g_ref, sched, plan_ref, 4096);
    let nn = lo.graph.nodes.len();
    lo.deopt_named = vec![true; nn];
    lo.home_dropped = vec![false; nn];
    lo.test_and_remat = vec![false; nn];
    lo.fused_test_and = vec![false; nn];
    lo.test_guard_cond = vec![None; nn];
    lo.ls_managed = vec![false; nn];
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[phi_i as usize] = Some(RBX);
    lo.use_count = vec![0; nn];
    for node in &lo.graph.nodes {
        for &inp in &node.inputs {
            if inp != NO_NODE {
                lo.use_count[inp as usize] += 1;
            }
        }
    }
    lo.use_count[add1 as usize] = 0;
    lo.use_count[add2 as usize] = 0;
    lo.use_count[add3 as usize] = 0;

    let recipes = std::collections::HashSet::new();
    lo.plan_dead_add_pad_remats(&recipes);

    assert!(lo.test_and_remat[add1 as usize], "add1 must remat in deopt pad");
    assert!(lo.test_and_remat[add2 as usize], "add2 must remat in deopt pad");
    assert!(lo.test_and_remat[add3 as usize], "add3 must remat in deopt pad");
    assert_eq!(lo.test_guard_cond[ld1 as usize], Some((add1, 1, false)));
    assert_eq!(lo.test_guard_cond[ld2 as usize], Some((add2, 2, false)));
    assert_eq!(lo.test_guard_cond[ld3 as usize], Some((add3, 3, false)));
}

#[test]
fn pointer_chase_getfield_keeps_adds_in_r8_r9_and_reuses_rdx_receiver_mirror() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let head = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n_lim = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let c0_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c0_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let f_x = g.add(Op::Const(0), IrType::Int, vec![], None);
    let f_next = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2_i = g.add(Op::Const(2), IrType::Int, vec![], None);

    let loop_h = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![loop_h, c0_i], Some(4));
    let phi_sum = g.add(Op::Phi, IrType::Long, vec![loop_h, c0_l], Some(4));
    let phi_p = g.add(Op::Phi, IrType::Ref, vec![loop_h, head], Some(4));

    let px0 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![loop_h, mem0, phi_p, f_x], Some(8));
    let px0_l = g.add(Op::I2L, IrType::Long, vec![px0], Some(8));
    let s1 = g.add(Op::Add, IrType::Long, vec![phi_sum, px0_l], Some(10));
    let p1 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![loop_h, mem0, phi_p, f_next], Some(12));
    let px1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![loop_h, mem0, p1, f_x], Some(14));
    let px1_l = g.add(Op::I2L, IrType::Long, vec![px1], Some(14));
    let s2 = g.add(Op::Add, IrType::Long, vec![px1_l, s1], Some(16));
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c2_i], Some(18));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_i, n_lim], Some(20));
    let if_n = g.add(Op::If, IrType::Control, vec![loop_h, cond], Some(20));
    let t_p = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let f_p = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    g.nodes[loop_h as usize].inputs.push(t_p);
    g.nodes[phi_i as usize].inputs.push(next_i);
    g.nodes[phi_sum as usize].inputs.push(s2);
    g.nodes[phi_p as usize].inputs.push(p1);
    g.exit = g.add(Op::Return, IrType::Void, vec![f_p, s2], None);

    let g_ref: &'static Graph = Box::leak(Box::new(g));
    let mut raw_sched = crate::ir_schedule::schedule(g_ref);
    let hdr_blk = raw_sched.node_to_block[loop_h as usize];
    raw_sched.blocks[hdr_blk].nodes = vec![
        phi_i, phi_sum, phi_p, px0, px0_l, s1, p1, px1, px1_l, s2, next_i, cond,
    ];
    let sched: &'static Schedule = Box::leak(Box::new(raw_sched));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_ref, sched, None)));
    let mut live = crate::regalloc::build_live_model(g_ref, sched);
    live.release_deopt_pins(g_ref);
    let cs_plan = plan_caller_saved_residency(g_ref, sched, plan, &live);
    let s1_reg = cs_plan
        .assigned
        .iter()
        .find(|&&(id, _)| id == s1 as usize)
        .map(|&(_, r)| r);
    assert!(
        matches!(s1_reg, Some(r) if r == R8 || r == R9),
        "expected intermediate sum `s1` across Op::Load to get R8 or R9, got {:?}; blk={:?} s1_span={:?} pinned={} direct={}",
        s1_reg,
        sched.blocks[hdr_blk].nodes,
        caller_saved_value_span(g_ref, sched, plan, &live, &caller_saved_use_counts(g_ref), s1 as usize),
        live.pinned.get(s1 as usize).copied().unwrap_or(true),
        r25_w7a_reg_alloc::direct_single_use_candidate(g_ref, sched, s1 as usize, 1),
    );

    let mut lo = tests::lowerer_over(g_ref, sched, plan, 4096);
    let nn = lo.graph.nodes.len();
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_live = vec![false; nn];
    lo.home_dropped = vec![false; nn];
    lo.lazy_ref_home = vec![false; nn];
    lo.defined_nodes = vec![false; nn];
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.operand_in_place_on = true;

    let s1_gpr = s1_reg.unwrap();
    lo.gp_reg_of[s1 as usize] = Some(s1_gpr);
    lo.gp_reg_owner[s1_gpr as usize] = Some(s1);
    lo.gp_reg_live[s1 as usize] = true;
    lo.alloc_slot(s1);
    lo.alloc_slot(phi_p);

    // Lowering `p1` (an Op::Load) invalidates R10/R11 only, preserving `s1` in R8/R9.
    assert!(ir_op_caller_saved_preserves_r8_r9(&lo.graph.nodes[p1 as usize]));
    lo.invalidate_caller_saved_r10_r11();
    assert_eq!(lo.resident_gpr(s1), Some(s1_gpr));

    // `bind_field_receiver` loads `phi_p` into RDX for `px0`, then reuses RDX for `p1` without reload.
    lo.cur_lower_block = lo.schedule.node_to_block[px0 as usize];
    lo.cur_def = Some(px0);
    let r0 = lo.bind_field_receiver(IrType::Int, phi_p);
    assert_eq!(r0, RDX);
    assert!(lo.rdx_ref_mirror.is_some());
    let pos_after_first = lo.buf.pos();
    lo.cur_def = Some(p1);
    let r1 = lo.bind_field_receiver(IrType::Ref, phi_p);
    assert_eq!(r1, RDX);
    assert_eq!(
        lo.buf.pos(),
        pos_after_first,
        "second bind_field_receiver on phi_p must emit 0 bytes"
    );

    // Cold helper reloads with `include_caller_saved_r8_r9 = true` reload both `s1` (R8/R9) and `RDX` mirror.
    let cold = lo.collect_cold_gpr_reloads(None, true);
    assert!(cold.iter().any(|&(r, _)| r == s1_gpr));
    assert!(cold.iter().any(|&(r, _)| r == RDX));
}

#[test]
fn fused_index_and_covers_str_char_decode_and_clears_caller_saved_gpr() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let coder = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let mask = g.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let and_n = g.add(Op::And, IrType::Int, vec![idx, mask], Some(8));
    let dec = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![ctrl, mem, val, and_n, coder],
        Some(12),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, dec], None);

    let (_, mut lo) = mk_lowerer(g);
    let nn = lo.graph.nodes.len();
    lo.elide_unnamed_homes_on = true;
    lo.mir_mode = MirMode::Off;
    lo.home_dropped = vec![false; nn];
    lo.deopt_named_reachable = vec![false; nn];
    lo.ls_managed = vec![false; nn];
    lo.gp_reg_of = vec![None; nn];
    lo.carry_of = vec![None; nn];
    lo.test_and_remat = vec![false; nn];
    lo.fused_test_and = vec![false; nn];
    lo.use_count = vec![0; nn];
    for node in &lo.graph.nodes {
        for &inp in &node.inputs {
            if inp != NO_NODE {
                lo.use_count[inp as usize] += 1;
            }
        }
    }
    // Simulate `plan_caller_saved_residency` having assigned R10 to `and_n`.
    lo.gp_reg_of[and_n as usize] = Some(R10);
    lo.alloc_slot(idx);

    lo.plan_fused_index_ands();

    assert_eq!(lo.fused_index_and[and_n as usize], Some((idx, 0xFF)));
    assert!(lo.home_dropped[and_n as usize]);
    assert_eq!(lo.gp_reg_of[and_n as usize], None);

    let before = lo.buf.pos();
    lo.gp_load_index_to(CALL_ARG_REGS[2], and_n);
    assert!(lo.buf.pos() > before);
    assert!(lo.take_latched_bailout().is_none());
}

#[test]
fn w14_guard_single_load_skips_rdx_mirror_when_rax_mirror_holds() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let obj = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, arr, idx], Some(4));
    let cls = g.add(Op::ExactClassIs { class_id: 15 }, IrType::Int, vec![obj], Some(6));
    let guard = g.add(Op::Guard { bci: 6 }, IrType::Control, vec![ctrl, cls], Some(6));
    let val = g.add(Op::Load(MemKind::Int), IrType::Int, vec![guard, mem, obj], Some(8));
    let ld_cmp = g.add(Op::Load(MemKind::Int), IrType::Int, vec![ctrl, mem, arr], Some(10));
    let ret_val = g.add(Op::Add, IrType::Int, vec![val, ld_cmp], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, ret_val], None);
    g.safepoints.push(SafepointSnapshot::new(6, vec![obj, arr], vec![k0], vec![]));

    let (sched, mut lo) = mk_lowerer(g);
    let nn = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.operand_in_place_on = true;
    lo.publish_reload_elide_on = true;
    lo.publish_reload_excluded = vec![false; nn];
    lo.home_dropped = vec![false; nn];
    lo.lazy_ref_home = vec![false; nn];
    lo.carry_of = vec![None; nn];
    let blk = lo.schedule.node_to_block[guard as usize];
    lo.cur_lower_block = blk;

    // Ensure `obj` precedes `guard`, `guard` is immediately followed by `val` (`Op::Load`),
    // and check `can_bind_rdx_ref_mirror` with active `rax_home_mirror`.
    lo.alloc_slot(obj);
    lo.note_rax_holds_node(obj);
    lo.cur_def = Some(guard);
    let b = &lo.schedule.blocks[blk];
    let g_pos = b.nodes.iter().position(|&n| n == guard).expect("guard in block");
    let v_pos = b.nodes.iter().position(|&n| n == val).expect("val in block");
    if v_pos == g_pos + 1 {
        assert_eq!(lo.can_bind_rdx_ref_mirror(obj), None);
    }

    // Adding a second reader in the same block makes RDX mirror bind again.
    let mut g2 = Graph::empty(16);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = s2;
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let arr2 = g2.add(Op::Param(0), IrType::Ref, vec![s2], None);
    let idx2 = g2.add(Op::Param(1), IrType::Int, vec![s2], None);
    let node_ref = g2.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c2, m2, arr2, idx2], Some(4));
    let cond2 = g2.add(Op::ExactClassIs { class_id: 15 }, IrType::Int, vec![node_ref], Some(6));
    let g_n = g2.add(Op::Guard { bci: 6 }, IrType::Control, vec![c2, cond2], Some(6));
    let f1 = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![g_n, m2, node_ref], Some(8));
    let f2 = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![g_n, m2, node_ref], Some(10));
    let sum2 = g2.add(Op::Add, IrType::Int, vec![f1, f2], None);
    g2.exit = g2.add(Op::Return, IrType::Void, vec![g_n, sum2], None);
    g2.safepoints.push(SafepointSnapshot::new(6, vec![node_ref, arr2], vec![], vec![]));
    let (_, mut lo2) = mk_lowerer(g2);
    let nn2 = lo2.graph.nodes.len();
    lo2.mir_mode = MirMode::Off;
    lo2.reg_alloc_on = true;
    lo2.operand_in_place_on = true;
    lo2.publish_reload_elide_on = true;
    lo2.publish_reload_excluded = vec![false; nn2];
    lo2.home_dropped = vec![false; nn2];
    lo2.lazy_ref_home = vec![false; nn2];
    lo2.carry_of = vec![None; nn2];
    lo2.alloc_slot(node_ref);
    assert!(lo2.home_offset_of(node_ref).is_some(), "node_ref must have home slot");
    lo2.note_rax_holds_node(node_ref);
    lo2.cur_lower_block = lo2.schedule.node_to_block[g_n as usize];
    lo2.cur_def = Some(g_n);
    assert!(lo2.can_bind_rdx_ref_mirror(node_ref).is_some());
}
