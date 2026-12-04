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
fn osr_entry_can_reach_entry0_matches_dfs_and_cache_works() {
    // Diamond + loop + unreachable block CFG:
    // 0 -> {1, 2}, 1 -> 3, 2 -> 3, 3 -> {4, 5}, 4 -> 3 (backedge), 5 -> exit, 6 unreachable.
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let c0 = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let cmp0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![c0, k0], None);
    let if0 = g.add(Op::If, IrType::Control, vec![ctrl0, cmp0], None);
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![if0], None);
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![if0], None);
    let merge_hdr = g.add(Op::Merge, IrType::Control, vec![arm_t, arm_f], None);
    let phi_i = g.add(Op::Phi, IrType::Int, vec![merge_hdr, k0, k1], None);
    let loop_m = g.add(Op::Merge, IrType::Control, vec![merge_hdr], None);
    let loop_phi = g.add(Op::Phi, IrType::Int, vec![loop_m, phi_i], None);
    let cmp_l = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![loop_phi, c0], None);
    let if_l = g.add(Op::If, IrType::Control, vec![loop_m, cmp_l], None);
    let body_c = g.add(Op::Proj(0), IrType::Control, vec![if_l], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![if_l], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![loop_phi, k1], None);
    g.nodes[loop_m as usize].inputs.push(body_c);
    g.nodes[loop_phi as usize].inputs.push(next_i);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, loop_phi], None);
    g.exit = ret;
    let _ = mem0;

    let sched = crate::ir_schedule::schedule(&g);
    let n = sched.blocks.len();
    assert!(n >= 5);

    // Without cache vs with scoped OSR reach cache: entry 0 & non-0 must match `osr_entry_runs_before_entering`.
    let _guard = Lowerer::enter_osr_reach_cache(&sched);
    for entry in 0..n {
        for avoid in [None].into_iter().chain((0..n).map(Some)) {
            let expected = Lowerer::osr_entry_runs_before_entering(&sched, entry, avoid);
            for target in 0..=n {
                let got = Lowerer::osr_entry_can_reach(&sched, entry, avoid, target, false);
                let exp = expected.get(target).copied().unwrap_or(false);
                assert_eq!(
                    got, exp,
                    "mismatch for entry={entry} avoid={avoid:?} target={target}"
                );
            }
        }
    }
}

#[test]
fn inplace_chain_handoffs_keep_unrolled_add_long_and_load_ref_chains_in_single_gpr() {
    // Construct a counted header-tested loop:
    // long s = 0; P p = init; for (int i = 0; i < n; i++) { s += (long)p.x; p = p.next; s += (long)p.x; p = p.next; } return s;
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_init = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let off_x = g.add(Op::Const(0), IrType::Int, vec![], None);
    let off_next = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, m0], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i], None);
    let s0 = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l], None);
    let p0 = g.add(Op::Phi, IrType::Ref, vec![hdr, p_init], None);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let branch = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![branch], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![branch], None);

    // Step 1: x0 = p0.x; s1 = s0 + (long)x0; p1 = p0.next
    let x0 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body, m_phi, p0, off_x], None);
    let x0_l = g.add(Op::I2L, IrType::Long, vec![x0], None);
    let s1 = g.add(Op::Add, IrType::Long, vec![s0, x0_l], None);
    let p1 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![body, m_phi, p0, off_next], None);

    // Step 2: x1 = p1.x; s2 = s1 + (long)x1; p2 = p1.next
    let x1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body, m_phi, p1, off_x], None);
    let x1_l = g.add(Op::I2L, IrType::Long, vec![x1], None);
    let s2 = g.add(Op::Add, IrType::Long, vec![s1, x1_l], None);
    let p2 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![body, m_phi, p1, off_next], None);

    // Step 3: x2 = p2.x; s3 = s2 + (long)x2; p3 = p2.next
    let x2 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body, m_phi, p2, off_x], None);
    let x2_l = g.add(Op::I2L, IrType::Long, vec![x2], None);
    let s3 = g.add(Op::Add, IrType::Long, vec![s2, x2_l], None);
    let p3 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![body, m_phi, p2, off_next], None);

    // Step 4: x3 = p3.x; s4 = s3 + (long)x3; p4 = p3.next
    let x3 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body, m_phi, p3, off_x], None);
    let x3_l = g.add(Op::I2L, IrType::Long, vec![x3], None);
    let s4 = g.add(Op::Add, IrType::Long, vec![s3, x3_l], None);
    let p4 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![body, m_phi, p3, off_next], None);

    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one_i], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[m_phi as usize].inputs.push(m_phi);
    g.nodes[i_phi as usize].inputs.push(i_next);
    g.nodes[s0 as usize].inputs.push(s4);
    g.nodes[p0 as usize].inputs.push(p4);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, s0], None);
    g.exit = ret;

    let sched = crate::ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let mut live = crate::regalloc::build_live_model(&g, &sched);
    let res = plan_register_residency_with(&g, &sched, &plan, &mut live, true, None)
        .expect("residency plan ok")
        .expect("residency admitted");

    // Both accumulator `s0..s4` and pointer `p0..p4` chains must each be resident and share one GPR!
    let rs0 = res.gp_reg_of[s0 as usize].expect("s0 resident");
    for (label, nid) in [("s1", s1), ("s2", s2), ("s3", s3), ("s4", s4)] {
        assert_eq!(
            res.gp_reg_of[nid as usize],
            Some(rs0),
            "{label} should hand off s0's GPR in place"
        );
    }
    let rp0 = res.gp_reg_of[p0 as usize].expect("p0 Op::Phi(Ref) resident");
    assert!(IR_LOWER_LS_GPRS.contains(&rp0));
    assert_ne!(rs0, rp0);
    for (label, nid) in [("p1", p1), ("p2", p2), ("p3", p3), ("p4", p4)] {
        assert_eq!(
            res.gp_reg_of[nid as usize],
            Some(rp0),
            "{label} should hand off p0's GPR in place"
        );
    }
    assert!(res.gp_reg_of[bound as usize].is_some(), "bound should remain resident");
}

#[test]
fn nonneg_i32_masked_carried_index_and_rcx_zx_skip_redundant_mov_ecx_ecx() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let h = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let mask = g.add(Op::Const(63), IrType::Int, vec![], None);
    let idx = g.add(Op::And, IrType::Int, vec![h, mask], None);
    let load = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![ctrl, mem, arr, idx], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], None);

    let (_g, mut lo) = mk_lowerer(g);
    lo.carry_of = vec![None; _g.nodes.len()];
    lo.carry_of[idx as usize] = Some((RCX, load));
    lo.deferred_rcx = Some((idx, load, 1));
    lo.cur_def = Some(load);
    lo.poison_int_high_on = false;

    let pos_before = lo.buf.pos();
    lo.gp_load_index_rcx(idx);
    lo.emit_array_null_bounds_guards_for(4, load);
    let bytes = &lo.buf.as_slice()[pos_before..lo.buf.pos()];
    assert!(
        !bytes.windows(2).any(|w| w == [0x89, 0xC9]),
        "carried nonneg-masked index should not emit redundant MOV ECX, ECX: {bytes:02x?}"
    );
}

#[test]
fn osr_gc_free_loop_preserves_invariant_ref_residency_and_preheader_hoist() {
    // Entry defines an exclusive callee-saved Ref array `arr`, then jumps into
    // a GC-free OSR-capable loop reading `arr[i]` every trip.
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, m0], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let sum0 = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let branch = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![branch], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![branch], None);

    let elem = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body, m_phi, arr, i_phi], None);
    let sum1 = g.add(Op::Add, IrType::Int, vec![sum0, elem], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[m_phi as usize].inputs.push(m_phi);
    g.nodes[i_phi as usize].inputs.push(i_next);
    g.nodes[sum0 as usize].inputs.push(sum1);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, sum0], None);
    g.exit = ret;

    let sched = crate::ir_schedule::schedule(&g);
    let hdr_blk = sched.node_to_block[hdr as usize];
    assert!(hdr_blk > 0);
    let pre_blk = hdr_blk - 1;

    let (_g, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 16;
    lo.defined_nodes = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    let rbx_reg = IR_LOWER_LS_GPRS[0];
    lo.gp_reg_of[arr as usize] = Some(rbx_reg);
    let _ = lo.alloc_slot(arr);

    // Preheader hoist: when `arr` became non-live in the preheader,
    // `emit_preheader_ref_invariant_hoists(pre_blk)` reloads RBX once and marks `arr` live.
    assert!(lo.gc_free_loop_blocks_if_osr_header(hdr_blk).is_some());
    lo.emit_preheader_ref_invariant_hoists(pre_blk);
    assert_eq!(lo.resident_gpr(arr), Some(rbx_reg));

    // `hdr_blk` is an OSR field-proof entry block, which counts as a call-free
    // GC-free loop header unless it is an opaque OSR arm, and `lower_block`
    // preserves exclusive loop-invariant `Ref` residency across its entry.
    assert!(lo.field_proof_entry_blocks().contains(&hdr_blk));
    lo.lower_block(hdr_blk);
    assert_eq!(lo.resident_gpr(arr), Some(rbx_reg));
}

#[test]
fn dominating_exact_class_and_facts_handle_if_arms_and_osr_reach() {
    const CID: u32 = 919;
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let exact = g.add(Op::ExactClassIs { class_id: CID }, IrType::Int, vec![obj], None);
    let if_n = g.add(Op::If, IrType::Control, vec![c0, exact], None);
    let t_arm = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let f_arm = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let r_t = g.add(Op::Return, IrType::Void, vec![t_arm, k1], None);
    let r_f = g.add(Op::Return, IrType::Void, vec![f_arm, k0], None);
    g.exit = r_t;
    let _ = r_f;

    let (_g, lo) = mk_lowerer(g);
    let t_blk = lo.schedule.node_to_block[t_arm as usize];
    let f_blk = lo.schedule.node_to_block[f_arm as usize];
    assert_eq!(lo.dominating_exact_class(obj, t_blk), Some(CID));
    assert_eq!(lo.dominating_exact_class(obj, f_blk), None);
}

#[test]
fn phi_long_handed_off_inplace_keeps_home_for_exit_block() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one_l = g.add(Op::Const(1), IrType::Long, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, m0], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i], None);
    let s0 = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l], None);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let branch = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![branch], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![branch], None);

    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body, m_phi, arr, i_phi],
        None,
    );
    let elem_l = g.add(Op::I2L, IrType::Long, vec![elem], None);
    let s1 = g.add(Op::Add, IrType::Long, vec![s0, elem_l], None);
    let s2 = g.add(Op::Add, IrType::Long, vec![s1, one_l], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one_i], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[m_phi as usize].inputs.push(m_phi);
    g.nodes[i_phi as usize].inputs.push(i_next);
    g.nodes[s0 as usize].inputs.push(s2);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, s0], None);
    g.exit = ret;

    let sched = crate::ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let mut live = crate::regalloc::build_live_model(&g, &sched);
    let res = plan_register_residency_with(&g, &sched, &plan, &mut live, true, None)
        .expect("residency plan ok")
        .expect("residency admitted");

    let rs0 = res.gp_reg_of[s0 as usize].expect("s0 resident");
    assert_eq!(res.gp_reg_of[s1 as usize], Some(rs0));
    assert_eq!(res.gp_reg_of[s2 as usize], Some(rs0));

    let (_g, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.phi_copy_regs_on = true;
    lo.gp_reg_of = res.gp_reg_of;
    lo.deopt_nameable = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    assert!(
        !lo.phi_home_droppable(s0),
        "shared-GPR Phi(Long) must keep its home slot so post-loop exit_block never bails out"
    );
}

#[test]
fn a_gc_free_loop_header_keeps_ref_residency_wholesale() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let used_arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let dead_arr = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, m0], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let sum0 = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let branch = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![branch], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![branch], None);

    let elem = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body, m_phi, used_arr, i_phi], None);
    let sum1 = g.add(Op::Add, IrType::Int, vec![sum0, elem], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[m_phi as usize].inputs.push(m_phi);
    g.nodes[i_phi as usize].inputs.push(i_next);
    g.nodes[sum0 as usize].inputs.push(sum1);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, sum0], None);
    g.exit = ret;

    let (_g, mut lo) = mk_lowerer(g);
    let hdr_blk = lo.schedule.node_to_block[hdr as usize];
    let in_loop = lo
        .gc_free_loop_blocks_if_osr_header(hdr_blk)
        .expect("GC-free OSR loop header");
    assert!(lo.node_used_in_blocks(used_arr, &in_loop));
    assert!(!lo.node_used_in_blocks(dead_arr, &in_loop));

    let n = lo.graph.nodes.len();
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 16;
    lo.defined_nodes = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of[used_arr as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.gp_reg_of[dead_arr as usize] = Some(IR_LOWER_LS_GPRS[1]);
    lo.mark_gp_reg_live(used_arr);
    lo.mark_gp_reg_live(dead_arr);

    // A call-free GC-free loop header keeps residency wholesale: nothing in
    // the loop can move or free a resident `Ref`, so even the dead-in-loop one
    // stays valid. The dead-in-loop filter applies to polling headers only.
    assert!(lo.is_call_free_gc_free_loop_header(hdr_blk));
    lo.lower_block(hdr_blk);
    assert_eq!(lo.resident_gpr(used_arr), Some(IR_LOWER_LS_GPRS[0]));
    assert_eq!(lo.resident_gpr(dead_arr), Some(IR_LOWER_LS_GPRS[1]));
}

#[test]
fn w4_ref_phi_latch_copy_stages_through_kept_gpr_without_rax_bounce() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p_init = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let p_next = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![hdr, p_init], None);
    let cmp = g.add(
        Op::Cmp(CmpOp::Eq),
        IrType::Int,
        vec![p_phi, p_next],
        None,
    );
    let if_n = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[p_phi as usize].inputs.push(p_next);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, p_phi], None);
    g.exit = ret;

    let (_g, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.reg_alloc_on = true;
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.phi_copy_scratch_slot_off = 32;
    let _ = lo.alloc_slot(p_phi);
    let _ = lo.alloc_slot(p_next);
    lo.gp_reg_of = vec![None; n];
    lo.home_dropped = vec![false; n];
    lo.gp_reg_of[p_phi as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.gp_reg_of[p_next as usize] = Some(IR_LOWER_LS_GPRS[1]);
    lo.mark_gp_reg_live(p_next);
    assert!(lo.w4_stages_kept_phi(p_phi));

    lo.reg_alloc_on = false;
    assert!(!lo.w4_stages_kept_phi(p_phi));
    lo.reg_alloc_on = true;

    let body_blk = lo.schedule.node_to_block[body as usize];
    let hdr_blk = lo.schedule.node_to_block[hdr as usize];
    let before = lo.buf.pos();
    lo.emit_value_phi_copies(body_blk, hdr_blk);
    assert_eq!(lo.reg_alloc_kept_phi_stages, 1);
    assert!(lo.buf.pos() > before);
}

#[test]
fn w4_non_rejoining_implicit_null_getfield_tail_preserves_ref_residency() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let load_x = g.add(Op::Load(MemKind::Int), IrType::Int, vec![c0, m0, obj], Some(5));
    let ret = g.add(Op::Return, IrType::Void, vec![c0, load_x], None);
    g.exit = ret;

    let (_g, mut lo) = mk_lowerer(g);
    let reg = IR_LOWER_LS_GPRS[0];
    let tail_with = |slow: Vec<usize>, legacy_patch: Option<usize>, implicit_nn_site: Option<usize>| {
        DeferredGetfieldTail {
            receiver_gpr: reg,
            result_gpr: None,
            cold_ref_reloads: Vec::new(),
            lazy_spills: Vec::new(),
            legacy_patch,
            slow,
            done: 0,
            ref_node: false,
            type_tag: 0,
            legacy_cell_off: 8,
            node_ty: IrType::Int,
            base_src: SelfCallArgSource::Reg(reg),
            arg2: 0,
            site_bci: 5,
            node_pc: Some(5),
            implicit_nn_site,
        }
    };

    lo.deferred_getfield_tails.push(tail_with(Vec::new(), None, Some(16)));
    assert!(
        lo.w4_node_lowered_without_gc(load_x, lo.buf.pos(), (0, 0, 0)),
        "implicit-null-only DeferredGetfieldTail must preserve Ref residency"
    );

    lo.deferred_getfield_tails.push(tail_with(vec![4], None, Some(20)));
    assert!(
        !lo.w4_node_lowered_without_gc(load_x, lo.buf.pos(), (1, 0, 0)),
        "tail with rejoining slow edge must invalidate Ref residency"
    );

    lo.deferred_getfield_tails.push(tail_with(Vec::new(), Some(8), Some(24)));
    assert!(
        !lo.w4_node_lowered_without_gc(load_x, lo.buf.pos(), (2, 0, 0)),
        "tail with legacy patch must invalidate Ref residency"
    );
}

#[test]
fn w4_dead_iv_add_pads_remat_across_scalar_tail_bci_and_reg_iv() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    let if0 = g.add(Op::If, IrType::Control, vec![c0, k1], None);
    let fast_enter = g.add(Op::Proj(0), IrType::Control, vec![if0], None);
    let tail_c = g.add(Op::Proj(1), IrType::Control, vec![if0], None);

    // Loop header `fast_hdr` holding `i_phi` so `i1 = Add(i_phi, k1)` is pinned with `load1`.
    let fast_hdr = g.add(Op::Merge, IrType::Control, vec![fast_enter], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![fast_hdr, k0], None);
    let i1 = g.add(Op::Add, IrType::Int, vec![i_phi, k1], None);
    let load1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![fast_hdr, m0, p_obj], Some(12));
    let i2 = g.add(Op::Add, IrType::Int, vec![i_phi, k2], None);
    let cmp_l = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i2, k2], None);
    let if_l = g.add(Op::If, IrType::Control, vec![fast_hdr, cmp_l], None);
    let back_c = g.add(Op::Proj(0), IrType::Control, vec![if_l], None);
    let exit_fast = g.add(Op::Proj(1), IrType::Control, vec![if_l], None);
    g.nodes[fast_hdr as usize].inputs.push(back_c);
    g.nodes[i_phi as usize].inputs.push(i2);

    // Scalar tail block sharing bytecode_pc=12 with frame_snapshot: None (blocks global lookup)
    let load_tail = g.add(Op::Load(MemKind::Int), IrType::Int, vec![tail_c, m0, p_obj], Some(12));
    let exit_m = g.add(Op::Merge, IrType::Control, vec![exit_fast, tail_c], None);
    let exit_v = g.add(Op::Phi, IrType::Int, vec![exit_m, load1, load_tail], None);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_m, exit_v], None);
    g.exit = ret;

    g.safepoints
        .push(SafepointSnapshot::new(12, vec![i1], Vec::new(), Vec::new()));
    g.nodes[load1 as usize].frame_snapshot = Some(0);

    let (_g, mut lo) = mk_lowerer(g);
    let n = lo.graph.nodes.len();
    lo.deopt_named = vec![false; n];
    lo.deopt_named[i1 as usize] = true;
    lo.test_and_remat = vec![false; n];
    lo.test_guard_cond = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[i_phi as usize] = true; // Simulate resident dropped-home IV
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[i_phi as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.use_count = vec![1; n];
    lo.use_count[i1 as usize] = 0;

    let fast_blk = lo.schedule.node_to_block[i1 as usize];
    assert_eq!(lo.schedule.node_to_block[load1 as usize], fast_blk);
    lo.w4_plan_dead_add_pad_remats_for_block(fast_blk);
    assert!(
        lo.test_and_remat[i1 as usize],
        "dead Add(iv, 1) must be planned for PadRemat despite scalar-tail bci sharing"
    );
    assert_eq!(lo.test_guard_cond[load1 as usize], Some((i1, 1, false)));
    assert_eq!(lo.graph.nodes[load_tail as usize].bytecode_pc, Some(12));
}

#[test]
fn w4_non_osr_conditional_and_multi_pred_gc_free_loops_hoist_and_preserve_refs() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Conditional non-OSR preheader branching to GC-free charAt loop vs early return
    let guard_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![zero, bound], None);
    let pre_if = g.add(Op::If, IrType::Control, vec![c0, guard_cmp], None);
    let enter_loop = g.add(Op::Proj(0), IrType::Control, vec![pre_if], None);
    let skip_loop = g.add(Op::Proj(1), IrType::Control, vec![pre_if], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![enter_loop], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], None);
    let exit_l = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);

    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, m0, value, i_phi, zero],
        None,
    );
    let sum1 = g.add(Op::Add, IrType::Int, vec![sum_phi, ch], None);
    let i1 = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[i_phi as usize].inputs.push(i1);
    g.nodes[sum_phi as usize].inputs.push(sum1);

    let exit_m = g.add(Op::Merge, IrType::Control, vec![exit_l, skip_loop], None);
    let exit_v = g.add(Op::Phi, IrType::Int, vec![exit_m, sum_phi, zero], None);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_m, exit_v], None);
    g.exit = ret;

    let (_g, mut lo) = mk_lowerer(g);
    let hdr_blk = lo.schedule.node_to_block[hdr as usize];
    let pre_edge_blk = lo.schedule.blocks[hdr_blk]
        .predecessors
        .iter()
        .copied()
        .find(|&p| p < hdr_blk)
        .expect("loop header has forward preheader");
    assert!(
        lo.w4_gc_free_loop_blocks(hdr_blk).is_some(),
        "non-OSR StrCharDecode loop must be recognized as GC-free"
    );

    let n = lo.graph.nodes.len();
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 16;
    lo.defined_nodes = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of[value as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.gp_reg_of[i_phi as usize] = Some(IR_LOWER_LS_GPRS[1]);
    let _ = lo.alloc_slot(value);

    // Hoist at the forward preheader `pre_edge_blk` before entering `hdr_blk`.
    lo.w4_emit_preheader_ref_invariant_hoists(pre_edge_blk);
    assert_eq!(lo.resident_gpr(value), Some(IR_LOWER_LS_GPRS[0]));

    // Loop header & StrCharDecode body preserve `value`'s Ref residency.
    lo.lower_block(hdr_blk);
    assert_eq!(lo.resident_gpr(value), Some(IR_LOWER_LS_GPRS[0]));
    let body_blk = lo.schedule.node_to_block[ch as usize];
    assert!(lo.w4_ref_node_never_runs_gc(ch));
    assert_ne!(body_blk, pre_edge_blk);
}

#[test]
fn w4_post_handoff_reservations_rescue_spilled_ref_and_carried_bound() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let if_n = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let elem = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body, m0, arr, i_phi], None);
    let elem2 = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body, m0, arr, i_phi], None);
    let sum = g.add(Op::Add, IrType::Int, vec![elem, elem2], None);
    let i1 = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[i_phi as usize].inputs.push(i1);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, sum], None);
    g.exit = ret;

    let sched = crate::ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let live = crate::regalloc::build_live_model(&g, &sched);
    let mut gp_reg_of = vec![None; g.nodes.len()];
    let split_managed = vec![false; g.nodes.len()];
    gp_reg_of[i_phi as usize] = Some(IR_LOWER_LS_GPRS[0]);
    let mut carried_reserved = 0usize;
    let regs = crate::regalloc::RegFile::from_specs(IR_LOWER_LS_GPRS.iter().map(|&r| {
        crate::regalloc::RegSpec {
            reg: crate::regalloc::PhysReg::gp(r),
            caller_saved: false,
        }
    }));
    let model = crate::regalloc::MachineModel::for_graph(&g, &sched, &live, regs);
    crate::ir_lower::w4_getfield_loop_opt::w4_post_handoff_reservations(
        &g,
        &sched,
        &plan,
        &live,
        &model,
        &[],
        &split_managed,
        &mut gp_reg_of,
        &mut carried_reserved,
    );
    assert!(
        gp_reg_of[bound as usize].is_some(),
        "post-handoff reservation must promote spilled carried bound"
    );
    if ir_ref_residency_enabled() {
        assert!(
            gp_reg_of[arr as usize].is_some(),
            "post-handoff reservation must promote spilled loop-carried Ref when ref residency is enabled"
        );
    }
}

#[test]
fn w4_non_adjacent_multi_pred_skips_preserve_when_one_pred_has_other_gpr_owner() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let other_ref = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let bound = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Two forward preheader arms `arm_a` and `arm_b` both jump to GC-free `hdr`.
    let cmp0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![bound, zero], None);
    let if0 = g.add(Op::If, IrType::Control, vec![c0, cmp0], None);
    let arm_a = g.add(Op::Proj(0), IrType::Control, vec![if0], None);
    let arm_b = g.add(Op::Proj(1), IrType::Control, vec![if0], None);
    let nop_a = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![bound, one], None);
    let _ = nop_a;

    let hdr = g.add(Op::Merge, IrType::Control, vec![arm_a, arm_b], None);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, zero], None);
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, zero], None);
    let cmp_l = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, bound], None);
    let if_l = g.add(Op::If, IrType::Control, vec![hdr, cmp_l], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_l], None);
    let exit_l = g.add(Op::Proj(1), IrType::Control, vec![if_l], None);
    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, m0, value, i_phi, zero],
        None,
    );
    let sum1 = g.add(Op::Add, IrType::Int, vec![sum_phi, ch], None);
    let i1 = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[i_phi as usize].inputs.push(i1);
    g.nodes[sum_phi as usize].inputs.push(sum1);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_l, sum_phi], None);
    g.exit = ret;

    let (_g, mut lo) = mk_lowerer(g);
    let hdr_blk = lo.schedule.node_to_block[hdr as usize];
    let fwd_preds: Vec<usize> = lo.schedule.blocks[hdr_blk]
        .predecessors
        .iter()
        .copied()
        .filter(|&p| p < hdr_blk)
        .collect();
    assert_eq!(fwd_preds.len(), 2);

    let n = lo.graph.nodes.len();
    let reg = IR_LOWER_LS_GPRS[0];
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 16;
    lo.defined_nodes = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of[value as usize] = Some(reg);
    lo.gp_reg_of[i_phi as usize] = Some(IR_LOWER_LS_GPRS[1]);
    let _ = lo.alloc_slot(value);

    // Pred 0 has `gp_reg_owner[reg] == Some(other_ref)`, so pred 0 skips hoisting `value`.
    lo.gp_reg_owner[reg as usize] = Some(other_ref);
    lo.w4_emit_preheader_ref_invariant_hoists(fwd_preds[0]);
    assert_eq!(
        lo.w4_preheader_hoisted_refs
            .get(&(fwd_preds[0], hdr_blk))
            .map(Vec::as_slice),
        Some(&[][..])
    );

    // Pred 1 has `gp_reg_owner[reg] == None` and hoists `value`.
    lo.gp_reg_owner[reg as usize] = None;
    lo.gp_reg_live[value as usize] = false;
    lo.w4_emit_preheader_ref_invariant_hoists(fwd_preds[1]);
    assert_eq!(
        lo.w4_preheader_hoisted_refs
            .get(&(fwd_preds[1], hdr_blk))
            .map(Vec::as_slice),
        Some(&[(value, reg)][..])
    );

    // `hdr_blk` MUST NOT preserve or mark `value` live because `fwd_preds[0]` skipped it.
    lo.gp_reg_live[value as usize] = false;
    let mask_fail = lo.w4_preserved_loop_refs_at_header(hdr_blk);
    assert_eq!(mask_fail, 0);
    assert_eq!(lo.resident_gpr(value), None);

    // Once `fwd_preds[0]` also records `(value, reg)` cleanly, `hdr_blk` preserves & marks it.
    lo.gp_reg_owner[reg as usize] = None;
    lo.gp_reg_live[value as usize] = false;
    lo.w4_emit_preheader_ref_invariant_hoists(fwd_preds[0]);
    lo.gp_reg_live[value as usize] = false;
    let mask_ok = lo.w4_preserved_loop_refs_at_header(hdr_blk);
    assert_eq!(mask_ok, 1u16 << reg);
    assert_eq!(lo.resident_gpr(value), Some(reg));
}

#[test]
fn w4_unrolled_main_post_shared_bci_drops_chain_add_homes() {
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_param = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n_param = g.add(Op::Param(0), IrType::Long, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Long, vec![], None);
    let k4 = g.add(Op::Const(4), IrType::Long, vec![], None);
    let cond_entry = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k4, n_param], None);
    let if_entry = g.add(Op::If, IrType::Control, vec![c0, cond_entry], None);
    let main_enter = g.add(Op::Proj(0), IrType::Control, vec![if_entry], None);
    let post_enter = g.add(Op::Proj(1), IrType::Control, vec![if_entry], None);

    // 4x-unrolled main loop header + chained Long accumulator `s0 -> s1 -> s2 -> s3 -> s4`
    // where each intermediate `s_k` is live across the next unrolled copy's Guard.
    let main_hdr = g.add(Op::Merge, IrType::Control, vec![main_enter], None);
    let i_main = g.add(Op::Phi, IrType::Long, vec![main_hdr, k0], None);
    let s_main = g.add(Op::Phi, IrType::Long, vec![main_hdr, k0], None);
    let x0 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![main_hdr, m0, p_param, k0], None);
    let s1 = g.add(Op::Add, IrType::Long, vec![s_main, x0], None);
    let cond_g1 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x0, n_param], None);
    let g_main_1 = g.add(Op::Guard { bci: 20 }, IrType::Control, vec![main_hdr, cond_g1], Some(20));
    let x1 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![g_main_1, m0, p_param, k1], None);
    let s2 = g.add(Op::Add, IrType::Long, vec![s1, x1], None);
    let cond_g2 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x1, n_param], None);
    let g_main_2 = g.add(Op::Guard { bci: 24 }, IrType::Control, vec![g_main_1, cond_g2], Some(24));
    let x2 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![g_main_2, m0, p_param, k1], None);
    let s3 = g.add(Op::Add, IrType::Long, vec![s2, x2], None);
    let cond_g3 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x2, n_param], None);
    let g_main_3 = g.add(Op::Guard { bci: 24 }, IrType::Control, vec![g_main_2, cond_g3], Some(24));
    let x3 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![g_main_3, m0, p_param, k1], None);
    let s4 = g.add(Op::Add, IrType::Long, vec![s3, x3], None);
    let i_main_next = g.add(Op::Add, IrType::Long, vec![i_main, k4], None);
    let cmp_main = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_main_next, n_param], None);
    let if_main = g.add(Op::If, IrType::Control, vec![main_hdr, cmp_main], None);
    let main_back = g.add(Op::Proj(0), IrType::Control, vec![if_main], None);
    let main_exit = g.add(Op::Proj(1), IrType::Control, vec![if_main], None);
    g.nodes[main_hdr as usize].inputs.push(main_back);
    g.nodes[i_main as usize].inputs.push(i_main_next);
    g.nodes[s_main as usize].inputs.push(s4);

    // Post scalar tail loop sharing the exact same bytecode PCs 20 and 24.
    let post_merge = g.add(Op::Merge, IrType::Control, vec![main_exit, post_enter], None);
    let s_post_init = g.add(Op::Phi, IrType::Long, vec![post_merge, s_main, k0], None);
    let post_hdr = g.add(Op::Merge, IrType::Control, vec![post_merge], None);
    let s_post = g.add(Op::Phi, IrType::Long, vec![post_hdr, s_post_init], None);
    let g_post = g.add(Op::Guard { bci: 20 }, IrType::Control, vec![post_hdr, cond_entry], Some(20));
    let g_post2 = g.add(Op::Guard { bci: 24 }, IrType::Control, vec![post_hdr, cond_entry], Some(24));
    let s_post_next = g.add(Op::Add, IrType::Long, vec![s_post, k1], None);
    let cmp_post = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![s_post_next, n_param], None);
    let if_post = g.add(Op::If, IrType::Control, vec![post_hdr, cmp_post], None);
    let post_back = g.add(Op::Proj(0), IrType::Control, vec![if_post], None);
    let post_exit = g.add(Op::Proj(1), IrType::Control, vec![if_post], None);
    g.nodes[post_hdr as usize].inputs.push(post_back);
    g.nodes[s_post as usize].inputs.push(s_post_next);
    let ret = g.add(Op::Return, IrType::Void, vec![post_exit, s_post], None);
    g.exit = ret;

    g.safepoints
        .push(SafepointSnapshot::new(20, vec![s1], Vec::new(), Vec::new()));
    g.safepoints
        .push(SafepointSnapshot::new(24, vec![s2], Vec::new(), Vec::new()));
    g.safepoints
        .push(SafepointSnapshot::new(24, vec![s3], Vec::new(), Vec::new()));
    g.safepoints
        .push(SafepointSnapshot::new(20, vec![s_post], Vec::new(), Vec::new()));
    g.nodes[g_main_1 as usize].frame_snapshot = Some(0);
    g.nodes[g_main_2 as usize].frame_snapshot = Some(1);
    g.nodes[g_main_3 as usize].frame_snapshot = Some(2);
    g.nodes[g_post as usize].frame_snapshot = Some(3);

    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = tests::lowerer_over(g, sched, plan, 4096);
    let mut live = crate::regalloc::build_live_model(g, sched);
    let n = g.nodes.len();
    let r_sum = IR_LOWER_LS_GPRS[0];

    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.deopt_regs_base = 64;
    lo.deopt_regs_bytes = 128;
    lo.ls_saved_gp[r_sum as usize] = true;
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.site_named = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.phi_coalesced_src[s1 as usize] = true;
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    for id in [s_main, s1, s2, s3, s4] {
        lo.gp_reg_of[id as usize] = Some(r_sum);
    }
    lo.site_live = SiteLive::extract(&live, sched, g, &lo.gp_reg_of);
    let _ = &mut live;

    let main_blk = sched.node_to_block[main_hdr as usize];
    assert_eq!(sched.node_to_block[s1 as usize], main_blk);
    assert_eq!(sched.node_to_block[s2 as usize], main_blk);
    assert_eq!(sched.node_to_block[s3 as usize], main_blk);
    assert_ne!(sched.node_to_block[g_post as usize], main_blk);
    assert!(!lo.deopt_image_never_read());

    lo.w4_drop_non_rejoining_chain_homes_for_block(main_blk);
    assert!(
        lo.home_dropped[s1 as usize] && lo.site_named[s1 as usize],
        "unrolled s1 in main loop must drop home and become site-named despite post-loop sharing bci 20"
    );
    assert!(
        lo.home_dropped[s2 as usize] && lo.site_named[s2 as usize],
        "unrolled s2 in main loop must drop home and become site-named despite post-loop sharing bci 24"
    );
    assert!(
        lo.home_dropped[s3 as usize] && lo.site_named[s3 as usize],
        "unrolled s3 in main loop must drop home and become site-named despite post-loop sharing bci 24"
    );
}

#[test]
fn w4_4x_getfield_loop_codegen_keeps_p_s_i_in_gprs_and_inspects_ref_homes() {
    // Model 4x-unrolled pointer-chasing `for i in 0..n: s += p.x; p = p.next;`.
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_init = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n_param = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let k0_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1_i = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2_i = g.add(Op::Const(2), IrType::Int, vec![], None);
    let k3_i = g.add(Op::Const(3), IrType::Int, vec![], None);
    let k4_i = g.add(Op::Const(4), IrType::Int, vec![], None);
    let k0_l = g.add(Op::Const(0), IrType::Long, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], None);
    let i0 = g.add(Op::Phi, IrType::Int, vec![hdr, k0_i], None);
    let s0 = g.add(Op::Phi, IrType::Long, vec![hdr, k0_l], None);
    let p0 = g.add(Op::Phi, IrType::Ref, vec![hdr, p_init], None);

    let x0 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr, m0, p0], Some(10));
    let s1 = g.add(Op::Add, IrType::Long, vec![s0, x0], None);
    let p1 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![hdr, m0, p0], Some(14));
    let i1 = g.add(Op::Add, IrType::Int, vec![i0, k1_i], None);

    let x1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr, m0, p1], Some(10));
    let s2 = g.add(Op::Add, IrType::Long, vec![s1, x1], None);
    let p2 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![hdr, m0, p1], Some(14));
    let i2 = g.add(Op::Add, IrType::Int, vec![i0, k2_i], None);

    let x2 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr, m0, p2], Some(10));
    let s3 = g.add(Op::Add, IrType::Long, vec![s2, x2], None);
    let p3 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![hdr, m0, p2], Some(14));
    let i3 = g.add(Op::Add, IrType::Int, vec![i0, k3_i], None);

    let x3 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr, m0, p3], Some(10));
    let s4 = g.add(Op::Add, IrType::Long, vec![s3, x3], None);
    let p4 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![hdr, m0, p3], Some(14));
    // Place latch `i4 = i0 + 4` in explicit latch block dominated by `hdr` so
    // `i4` cannot be scheduled above `x3` and clobber `r_i` before `x3`'s deopt pad.
    let latch_guard = g.add(Op::If, IrType::Control, vec![hdr, k1_i], None);
    let latch_c = g.add(Op::Proj(0), IrType::Control, vec![latch_guard], None);
    let dead_c = g.add(Op::Proj(1), IrType::Control, vec![latch_guard], None);
    let i4 = g.add(Op::Add, IrType::Int, vec![i0, k4_i], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i4, n_param], None);
    let if_l = g.add(Op::If, IrType::Control, vec![latch_c, cmp], None);
    let back = g.add(Op::Proj(0), IrType::Control, vec![if_l], None);
    let exit_l = g.add(Op::Proj(1), IrType::Control, vec![if_l], None);
    let exit_m = g.add(Op::Merge, IrType::Control, vec![exit_l, dead_c], None);
    let exit_s = g.add(Op::Phi, IrType::Long, vec![exit_m, s0, s0], None);
    g.nodes[hdr as usize].inputs.push(back);
    g.nodes[i0 as usize].inputs.push(i4);
    g.nodes[s0 as usize].inputs.push(s4);
    g.nodes[p0 as usize].inputs.push(p4);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_m, exit_s], None);
    g.exit = ret;

    for (k, &iv_step) in [i1, i2, i3].iter().enumerate() {
        g.safepoints
            .push(SafepointSnapshot::new(10, vec![iv_step], Vec::new(), Vec::new()));
        let load_ref = [x1, x2, x3][k];
        g.nodes[load_ref as usize].frame_snapshot = Some(k as u32);
    }

    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut live = crate::regalloc::build_live_model(g, sched);
    let regs = crate::regalloc::RegFile::from_specs(IR_LOWER_LS_GPRS.iter().map(|&r| {
        crate::regalloc::RegSpec {
            reg: crate::regalloc::PhysReg::gp(r),
            caller_saved: false,
        }
    }));
    let model = crate::regalloc::MachineModel::for_graph(g, sched, &live, regs);

    let mut lo = tests::lowerer_over(g, sched, plan, 8192);
    let n = g.nodes.len();
    let r_i = IR_LOWER_LS_GPRS[0];
    let r_s = IR_LOWER_LS_GPRS[1];
    let r_p = IR_LOWER_LS_GPRS[2];
    let mut gp_reg_of = vec![None; n];
    gp_reg_of[i0 as usize] = Some(r_i);
    // Keep `i4` in its own GPR here since `schedule` placed `i4` ahead of `x3`;
    // `coalesce_back_edge_phi_sources` only shares `r_i` with `i4` when no trapping node follows `i4`.
    gp_reg_of[i4 as usize] = Some(IR_LOWER_LS_GPRS[4]);
    gp_reg_of[s0 as usize] = Some(r_s);
    for id in [s1, s2, s3, s4] {
        gp_reg_of[id as usize] = Some(r_s);
    }
    gp_reg_of[p0 as usize] = Some(r_p);
    for id in [p1, p2, p3, p4] {
        gp_reg_of[id as usize] = Some(r_p);
    }
    let split_managed = vec![false; n];
    let mut carried_reserved = 0usize;
    crate::ir_lower::w4_getfield_loop_opt::w4_post_handoff_reservations(
        g,
        sched,
        plan,
        &live,
        &model,
        &[],
        &split_managed,
        &mut gp_reg_of,
        &mut carried_reserved,
    );
    let _ = &mut live;

    // `n_param` (`bound`) must be promoted into a freed callee-saved GPR.
    let r_n = gp_reg_of[n_param as usize].expect("bound n promoted into GPR");
    assert!(! [r_i, r_s, r_p].contains(&r_n));

    lo.reg_alloc_on = true;
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.gp_reg_of = gp_reg_of;
    lo.home_dropped = vec![false; n];
    lo.deopt_named = vec![false; n];
    for id in [i1, i2, i3] {
        lo.deopt_named[id as usize] = true;
    }
    lo.test_and_remat = vec![false; n];
    lo.test_guard_cond = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.use_count = vec![0; n];
    for node in &g.nodes {
        for &inp in &node.inputs {
            if inp != NO_NODE {
                lo.use_count[inp as usize] += 1;
            }
        }
    }
    lo.gp_reg_live = vec![false; n];
    for id in [i0, s0, p0, n_param] {
        lo.mark_gp_reg_live(id);
    }

    let hdr_blk = sched.node_to_block[hdr as usize];
    lo.w4_prepare_block(hdr_blk);
    for id in [i1, i2, i3] {
        assert!(
            lo.test_and_remat[id as usize],
            "dead IV step n{id} must be skipped in hot 4x getfield block"
        );
    }
    assert_eq!(lo.test_guard_cond[x1 as usize], Some((i1, 1, false)));
    assert_eq!(lo.test_guard_cond[x2 as usize], Some((i2, 2, false)));
    assert_eq!(lo.test_guard_cond[x3 as usize], Some((i3, 3, false)));

    // Keep Ref home stores for p1..p3 for GC oop-map / NPE safety, while `p` phi
    // latch copy stages directly through r_p without RAX bounce.
    assert!(!lo.home_dropped[p1 as usize]);
    assert!(!lo.home_dropped[p2 as usize]);
    assert!(!lo.home_dropped[p3 as usize]);
    assert!(lo.w4_stages_kept_phi(p0));

    let body_start = lo.buf.pos();
    for &p in &[p0, p1, p2, p3] {
        lo.mark_gp_reg_live(p);
        assert_eq!(lo.resident_gpr(p), Some(r_p));
        // Simulate non-rejoining implicit-null getfield on `p` before `p.next`.
        lo.deferred_getfield_tails.push(DeferredGetfieldTail {
            receiver_gpr: r_p,
            result_gpr: None,
            cold_ref_reloads: Vec::new(),
            lazy_spills: Vec::new(),
            legacy_patch: None,
            slow: Vec::new(),
            done: body_start,
            ref_node: false,
            type_tag: 0,
            legacy_cell_off: 8,
            node_ty: IrType::Int,
            base_src: SelfCallArgSource::Reg(r_p),
            arg2: 0,
            site_bci: 10,
            node_pc: Some(10),
            implicit_nn_site: Some(body_start + 1),
        });
        assert!(lo.w4_node_lowered_without_gc(x0, body_start, (lo.deferred_getfield_tails.len() - 1, 0, 0)));
    }
    let p0_slot = lo.alloc_slot(p0);
    let p4_slot = lo.alloc_slot(p4);
    lo.phi_copy_scratch_slot_off = 32;
    lo.mark_gp_reg_live(p4);
    let distinct_src_slot = p0_slot + 8;
    let mut src_node_of = std::collections::HashMap::new();
    src_node_of.insert(distinct_src_slot, p4);
    let mut phi_of_dst = std::collections::HashMap::new();
    phi_of_dst.insert(p0_slot, p0);
    let mut published = Vec::new();
    let copy_before = lo.buf.pos();
    lo.emit_copy_op(
        CopyOp::Move {
            from: crate::regalloc::ValueLoc::Slot(distinct_src_slot as u32),
            to: crate::regalloc::ValueLoc::Slot(p0_slot as u32),
        },
        &src_node_of,
        &phi_of_dst,
        &[],
        &mut published,
    )
    .expect("direct Ref phi latch copy");
    let copy_bytes = &lo.buf.as_slice()[copy_before..lo.buf.pos()];
    // Expect direct `store_abi_reg(r_p, p0_slot)` (one `[rbp - disp]` store, 0 RAX moves).
    assert_eq!(lo.reg_alloc_kept_phi_stages, 1);
    assert!(published.contains(&p0));
    assert!(
        copy_bytes.len() <= 7 && !copy_bytes.is_empty(),
        "expected single store_abi_reg(r_p, -slot) without RAX bounce (p4_slot={p4_slot}, p0_slot={p0_slot}, bytes={copy_bytes:?})"
    );
}





/// `int t = 1; for (lm < n) { for (v < t) { k1 = v + b; k2 = k1 + t; a[k1] = a[k2]; } t <<= 1; }`
/// -- BouncyCastle `HawkSigner.mq18433INTT`'s shape. `t` is an outer-loop phi
/// and `k2 = k1 + t` is its last use by position, but the inner loop's header
/// reads `t` again on its next iteration. The in-place handoff gave `k2` `t`'s
/// register, the inner bound became `k2`, and the loop indexed past the array.
#[test]
fn inplace_handoff_refuses_a_phi_still_read_by_an_inner_loop() {
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let arr = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let base = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Outer loop.
    let h1 = g.add(Op::Merge, IrType::Control, vec![c0], Some(2));
    let mem1 = g.add(Op::Phi, IrType::Memory, vec![h1, m0], None);
    let t = g.add(Op::Phi, IrType::Int, vec![h1, one], None);
    let lm = g.add(Op::Phi, IrType::Int, vec![h1, zero], None);
    let c1 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![lm, n], Some(4));
    let if1 = g.add(Op::If, IrType::Control, vec![h1, c1], Some(4));
    let body1 = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let exit1 = g.add(Op::Proj(1), IrType::Control, vec![if1], None);

    // Inner loop.
    let h2 = g.add(Op::Merge, IrType::Control, vec![body1], Some(10));
    let mem2 = g.add(Op::Phi, IrType::Memory, vec![h2, mem1], None);
    let v = g.add(Op::Phi, IrType::Int, vec![h2, zero], None);
    let c2 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![v, t], Some(12));
    let if2 = g.add(Op::If, IrType::Control, vec![h2, c2], Some(12));
    let body2 = g.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let exit2 = g.add(Op::Proj(1), IrType::Control, vec![if2], None);
    let k1 = g.add(Op::Add, IrType::Int, vec![v, base], Some(14));
    let k2 = g.add(Op::Add, IrType::Int, vec![k1, t], Some(16));
    let x = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body2, mem2, arr, k2],
        Some(18),
    );
    let st = g.add(
        Op::ArrayStore(MemKind::Int),
        IrType::Memory,
        vec![body2, mem2, arr, k1, x],
        Some(20),
    );
    let v_next = g.add(Op::Add, IrType::Int, vec![v, one], Some(22));
    g.nodes[h2 as usize].inputs.push(body2);
    g.nodes[mem2 as usize].inputs.push(st);
    g.nodes[v as usize].inputs.push(v_next);

    // Outer latch.
    let dt = g.add(Op::Shl, IrType::Int, vec![t, one], Some(24));
    let lm_next = g.add(Op::Add, IrType::Int, vec![lm, one], Some(26));
    g.nodes[h1 as usize].inputs.push(exit2);
    g.nodes[mem1 as usize].inputs.push(mem2);
    g.nodes[t as usize].inputs.push(dt);
    g.nodes[lm as usize].inputs.push(lm_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit1, mem1], None);

    let sched = crate::ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let mut live = crate::regalloc::build_live_model(&g, &sched);
    let res = plan_register_residency_with(&g, &sched, &plan, &mut live, true, None)
        .expect("residency plan ok")
        .expect("residency admitted");

    let rt = res.gp_reg_of[t as usize];
    let rk2 = res.gp_reg_of[k2 as usize];
    assert!(
        rt.is_none() || rk2 != rt,
        "k2 took t's register {rt:?} while the inner loop still reads t"
    );
}

#[test]
fn w14_spliced_per_copy_frame_snapshot_unblocks_plan_fused_index_ands() {
    // Model main_blk (copy 0 & copy 1 sharing spliced pc 500) + post_blk (sharing
    // spliced pc 500) where `guard_post` names `sp_post` (without `idx1`) and
    // `guard1` names `sp1` (naming `idx1`, `sp1.is_splice_state() && sp1.bci == 500`).
    // Fix 1 must NOT conflate `guard_post` with `sp1` via `splice_traps_by_bci[500]`,
    // so `plan_fused_index_ands` fuses `(i0 + 1) & 0x3FF` into `main_ld1`.
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let k2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(0x3FF), IrType::Int, vec![], None);

    let cmp_e = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k2, n], None);
    let if_e = g.add(Op::If, IrType::Control, vec![c0, cmp_e], None);
    let main_c = g.add(Op::Proj(0), IrType::Control, vec![if_e], None);
    let post_c = g.add(Op::Proj(1), IrType::Control, vec![if_e], None);

    let add1 = g.add(Op::Add, IrType::Int, vec![n, k1], None);
    let idx1 = g.add(Op::And, IrType::Int, vec![add1, mask], None);
    let g_main1 = g.add(Op::Guard { bci: 500 }, IrType::Control, vec![main_c, k1], Some(500));
    let ld1 = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![g_main1, m0, arr, idx1],
        Some(500),
    );
    let idx_p = g.add(Op::And, IrType::Int, vec![n, mask], None);
    let g_post = g.add(Op::Guard { bci: 500 }, IrType::Control, vec![post_c, k1], Some(500));
    let ldp = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![g_post, m0, arr, idx_p],
        Some(500),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![g_main1, g_post], None);
    let res = g.add(Op::Phi, IrType::Int, vec![join, ld1, ldp], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![join, res], None);

    let chain = std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 1,
                method_key: "Helper.get:(I)I".into(),
                bci: 10,
                code_len: 32,
                max_locals: 2,
                locals_len: 0,
                stack_len: 1,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 27,
                code_len: 0,
                max_locals: 0,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    });
    let mut sp_main = SafepointSnapshot::new(500, vec![idx1], vec![idx1, n], vec![]);
    sp_main.splice_scope = Some(chain.clone());
    let mut sp_post = SafepointSnapshot::new(500, vec![k0], vec![k0, n], vec![]);
    sp_post.splice_scope = Some(chain);
    g.safepoints.push(sp_main); // snapshot 0 (only used in main_c block)
    g.safepoints.push(sp_post); // snapshot 1 (only used in post_c block)
    g.nodes[g_main1 as usize].frame_snapshot = Some(0);
    g.nodes[ld1 as usize].frame_snapshot = Some(0);
    g.nodes[g_post as usize].frame_snapshot = Some(1);
    g.nodes[ldp as usize].frame_snapshot = Some(1);

    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = tests::lowerer_over(g, sched, plan, 4096);
    let nn = g.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.spliced_ranges = &[(480, 560, 27)];
    lo.deopt_named_reachable = vec![true; nn];
    lo.elide_reach = vec![true; nn];
    lo.elide_held = vec![false; nn];
    lo.elide_excluded = vec![false; nn];
    lo.home_dropped = vec![false; nn];
    lo.ls_managed = vec![false; nn];
    lo.phi_coalesced_src = vec![false; nn];
    lo.test_and_remat = vec![false; nn];
    lo.fused_test_and = vec![false; nn];
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[n as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.carry_of = vec![None; nn];
    lo.tail_carry_of = vec![None; nn];
    lo.carry_deferred = vec![false; nn];
    lo.use_count = vec![0; nn];
    for node in &g.nodes {
        for &inp in &node.inputs {
            if inp != NO_NODE {
                lo.use_count[inp as usize] += 1;
            }
        }
    }
    lo.plan_fused_index_ands();
    assert_eq!(
        lo.fused_index_and[idx1 as usize],
        Some((add1, 0x3FF)),
        "spliced per-copy frame_snapshot must let plan_fused_index_ands fuse idx1"
    );
    assert_eq!(lo.fused_index_add[add1 as usize], Some((n, 1)));
    lo.home_dropped[add1 as usize] = true;
    lo.home_dropped[idx1 as usize] = true;
    assert!(lo.frame_value_located(add1));
    assert!(lo.frame_value_located(idx1));
    lo.pending_putfield_rdx = Some(idx1);
    assert!(lo.frame_value_located(idx1));
}

#[test]
fn w14_w4_drop_non_rejoining_allows_shared_spill_bci_outside_block() {
    // Verify Fix 3: when `site_spill_bcis` contains `20` and `post_loop` also has
    // a node at bci `20`, `w4_drop_non_rejoining_chain_homes_for_block` still
    // drops `s1` (marking `w4_site_only_named[s1]`), preserves `20` in
    // `site_spill_bcis` for `post_loop`, and returns `FrameValue::RegisterLong`
    // for `s1` during `building_table_points = true`.
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_param = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n_param = g.add(Op::Param(0), IrType::Long, vec![start], None);
    let k0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let k1 = g.add(Op::Const(1), IrType::Long, vec![], None);
    let k4 = g.add(Op::Const(4), IrType::Long, vec![], None);
    let cond_entry = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![k4, n_param], None);
    let if_entry = g.add(Op::If, IrType::Control, vec![c0, cond_entry], None);
    let main_enter = g.add(Op::Proj(0), IrType::Control, vec![if_entry], None);
    let post_enter = g.add(Op::Proj(1), IrType::Control, vec![if_entry], None);

    let main_hdr = g.add(Op::Merge, IrType::Control, vec![main_enter], None);
    let i_main = g.add(Op::Phi, IrType::Long, vec![main_hdr, k0], None);
    let s_main = g.add(Op::Phi, IrType::Long, vec![main_hdr, k0], None);
    let x0 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![main_hdr, m0, p_param, k0], None);
    let s1 = g.add(Op::Add, IrType::Long, vec![s_main, x0], None);
    let cond_g1 = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![x0, n_param], None);
    let g_main_1 = g.add(Op::Guard { bci: 20 }, IrType::Control, vec![main_hdr, cond_g1], Some(20));
    let x1 = g.add(Op::ArrayLoad(MemKind::Long), IrType::Long, vec![g_main_1, m0, p_param, k1], None);
    let s4 = g.add(Op::Add, IrType::Long, vec![s1, x1], None);
    let i_main_next = g.add(Op::Add, IrType::Long, vec![i_main, k4], None);
    let cmp_main = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_main_next, n_param], None);
    let if_main = g.add(Op::If, IrType::Control, vec![main_hdr, cmp_main], None);
    let main_back = g.add(Op::Proj(0), IrType::Control, vec![if_main], None);
    let main_exit = g.add(Op::Proj(1), IrType::Control, vec![if_main], None);
    g.nodes[main_hdr as usize].inputs.push(main_back);
    g.nodes[i_main as usize].inputs.push(i_main_next);
    g.nodes[s_main as usize].inputs.push(s4);

    let post_merge = g.add(Op::Merge, IrType::Control, vec![main_exit, post_enter], None);
    let s_post_init = g.add(Op::Phi, IrType::Long, vec![post_merge, s_main, k0], None);
    let post_hdr = g.add(Op::Merge, IrType::Control, vec![post_merge], None);
    let s_post = g.add(Op::Phi, IrType::Long, vec![post_hdr, s_post_init], None);
    let g_post = g.add(Op::Guard { bci: 20 }, IrType::Control, vec![post_hdr, cond_entry], Some(20));
    let s_post_next = g.add(Op::Add, IrType::Long, vec![s_post, k1], None);
    let cmp_post = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![s_post_next, n_param], None);
    let if_post = g.add(Op::If, IrType::Control, vec![post_hdr, cmp_post], None);
    let post_back = g.add(Op::Proj(0), IrType::Control, vec![if_post], None);
    let post_exit = g.add(Op::Proj(1), IrType::Control, vec![if_post], None);
    g.nodes[post_hdr as usize].inputs.push(post_back);
    g.nodes[s_post as usize].inputs.push(s_post_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![post_exit, s_post], None);

    g.safepoints.push(SafepointSnapshot::new(20, vec![s1], vec![], vec![]));
    g.safepoints.push(SafepointSnapshot::new(20, vec![s_post], vec![], vec![]));
    g.nodes[g_main_1 as usize].frame_snapshot = Some(0);
    g.nodes[g_post as usize].frame_snapshot = Some(1);

    let g: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = tests::lowerer_over(g, sched, plan, 4096);
    let live = crate::regalloc::build_live_model(g, sched);
    let n = g.nodes.len();
    let r_sum = IR_LOWER_LS_GPRS[0];

    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.deopt_regs_base = 64;
    lo.deopt_regs_bytes = 128;
    lo.ls_saved_gp[r_sum as usize] = true;
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.site_named = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.phi_coalesced_src[s1 as usize] = true;
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    for id in [s_main, s1, s4] {
        lo.gp_reg_of[id as usize] = Some(r_sum);
    }
    lo.site_live = SiteLive::extract(&live, sched, g, &lo.gp_reg_of);
    lo.site_spill_bcis.insert(20);
    lo.site_spill_named.insert(20, vec![s_post]);

    let main_blk = sched.node_to_block[main_hdr as usize];
    lo.w4_drop_non_rejoining_chain_homes_for_block(main_blk);
    assert!(lo.home_dropped[s1 as usize]);
    assert!(lo.w4_site_only_named.get(s1 as usize).copied().unwrap_or(false));
    assert!(
        lo.site_spill_bcis.contains(&20),
        "bci 20 shared outside main_blk must stay in site_spill_bcis"
    );
    lo.building_table_points.set(true);
    lo.table_point_bci.set(Some(20));
    assert_eq!(
        lo.site_named_frame_value(s1, IrType::Long),
        FrameValue::RegisterLong(r_sum)
    );
    lo.building_table_points.set(false);
    lo.cur_bci = 20;
    lo.emit_fallthrough_poll_spills(main_blk);
    assert!(lo.take_latched_bailout().is_none());
}
