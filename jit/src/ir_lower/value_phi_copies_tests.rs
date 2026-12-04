use super::*;


#[test]
fn single_use_caller_saved_ref_home_allows_r9_for_putfield_under_serial_only() {
    let run = |with_zgc: bool| -> Option<u8> {
        let mut g = Graph::empty(0);
        let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
        let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
        let ps_arr = g.add(Op::Param(0), IrType::Ref, vec![s], Some(0));
        let o_arr = g.add(Op::Param(1), IrType::Ref, vec![s], Some(0));
        let i_idx = g.add(Op::Param(2), IrType::Int, vec![s], Some(0));
        let f_off = g.add(Op::Const(16), IrType::Int, vec![], None);
        let p = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c, m, ps_arr, i_idx], Some(4));
        let o = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c, m, o_arr, i_idx], Some(8));
        let put = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c, m, p, f_off, o], Some(12));
        g.entry = s;
        g.exit = g.add(Op::Return, IrType::Void, vec![c, put], Some(16));

        let g_leak = Box::leak(Box::new(g));
        let mut sched = crate::ir_schedule::schedule(g_leak);
        sched.blocks[0].nodes = vec![ps_arr, o_arr, i_idx, f_off, p, o, put];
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
        let mut lo = crate::ir_lower::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
        let n = g_leak.nodes.len();
        lo.mir_mode = MirMode::Off;
        lo.reg_alloc_on = true;
        lo.ls_caller_saved_on = true;
        lo.publish_at_def_on = true;
        lo.elide_unnamed_homes_on = true;
        lo.phi_copy_regs_on = true;
        lo.ref_residency_on = true;
        lo.proven_fields_on = true;
        lo.putfield_object = 0x1000;
        lo.ref_store_gates = Some((0x2000, 0x2008, 0x2010));
        lo.zgc_fused_gate = with_zgc.then_some(0x3000);
        lo.compact_fields.insert((12, true), (16, true, b'L'));
        lo.deopt_regs_base = 8;
        lo.deopt_regs_bytes = 128;
        lo.deopt_named_reachable = vec![false; n];
        lo.home_dropped = vec![false; n];
        lo.defined_nodes = vec![false; n];
        lo.ls_managed = vec![false; n];
        lo.phi_coalesced_src = vec![false; n];
        lo.gp_reg_of = vec![None; n];
        lo.gp_reg_live = vec![false; n];
        lo.gp_reg_of[ps_arr as usize] = Some(12);
        lo.gp_reg_of[o_arr as usize] = Some(13);
        // Occupy R8 across `o`'s span so only R9 is available for `o`.
        lo.gp_reg_of[i_idx as usize] = Some(8);
        lo.gp_reg_of[p as usize] = Some(14);
        lo.plan_lazy_ref_homes();
        lo.gp_reg_of[o as usize]
    };
    assert_eq!(run(false), Some(9));
    assert_eq!(run(true), None);
}

#[test]
fn post_fusion_caller_saved_ref_homes_reclaims_fused_add_registers() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let ps_arr = g.add(Op::Param(0), IrType::Ref, vec![s], Some(0));
    let o_arr = g.add(Op::Param(1), IrType::Ref, vec![s], Some(0));
    let iv = g.add(Op::Param(2), IrType::Int, vec![s], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let two = g.add(Op::Const(2), IrType::Int, vec![], None);
    let f_off = g.add(Op::Const(16), IrType::Int, vec![], None);
    let add1 = g.add(Op::Add, IrType::Int, vec![iv, one], None);
    let add2 = g.add(Op::Add, IrType::Int, vec![iv, two], None);
    let p = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c, m, ps_arr, add1], Some(4));
    let o = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c, m, o_arr, add2], Some(8));
    let put = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c, m, p, f_off, o], Some(12));
    let keep_live = g.add(Op::Add, IrType::Int, vec![add1, add2], None);
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![c, put, keep_live], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![
        ps_arr, o_arr, iv, one, two, f_off, add1, add2, p, o, put, keep_live,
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
    let mut lo = crate::ir_lower::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.putfield_object = 0x1000;
    lo.ref_store_gates = Some((0x2000, 0x2008, 0x2010));
    lo.compact_fields.insert((12, true), (16, true, b'L'));
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.fused_index_add = vec![None; n];
    lo.fused_index_and = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[ps_arr as usize] = Some(12);
    lo.gp_reg_of[o_arr as usize] = Some(13);
    lo.gp_reg_of[p as usize] = Some(14);
    // Before fusion, R8 and R9 are held by add1 and add2.
    lo.gp_reg_of[add1 as usize] = Some(8);
    lo.gp_reg_of[add2 as usize] = Some(9);
    lo.plan_lazy_ref_homes();
    assert_eq!(lo.gp_reg_of[o as usize], None);

    // After prepare_fusion_tables marks add1/add2 fused & home_dropped, post-fusion pass reclaims R8.
    lo.fused_index_add[add1 as usize] = Some((iv, 1));
    lo.fused_index_add[add2 as usize] = Some((iv, 2));
    lo.home_dropped[add1 as usize] = true;
    lo.home_dropped[add2 as usize] = true;
    lo.plan_post_fusion_caller_saved_ref_homes();
    assert_eq!(lo.gp_reg_of[o as usize], Some(8));
    assert!(lo.is_cold_spill_only(o));
}

#[test]
fn wave_m3_putref_4x_unrolled_val_gets_caller_saved_and_direct_mov() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot};
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, Register};

    #[repr(align(16))]
    struct TestHullView([usize; 32]);

    let mut cards = vec![0u8; 64];
    let mut summary = vec![0u8; 4];
    let mut view = Box::new(TestHullView([0; 32]));
    view.0[0] = 0x5745_4956_4452_4143;
    view.0[32 / 8] = 8 | 2; // CARD_VIEW_FLAG_WHOLE_HEAP | CARD_VIEW_FLAG_SUMMARY
    view.0[152 / 8] = 0x1000_0000usize;
    view.0[160 / 8] = cards.len() << cratonvm_types::CARD_SHIFT;
    view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg();
    view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg();
    let view_addr = (&*view as *const TestHullView) as usize;
    let mut satb_gate: u8 = 0;
    let mut post_gate: u8 = 0;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.get_current_thread = 0x1000_0010;
    helpers.monitor_block_offset_in_thread = 0x100;
    helpers.getfield = 0x1000_0040;
    helpers.putfield_object = 0x1000_0048;
    helpers.getstatic = 0x1000_0050;
    helpers.throw_aioobe = 0x1000_00A0;
    helpers.ref_store_pre_gate = (&raw mut satb_gate) as usize;
    helpers.ref_store_post_gate = (&raw mut post_gate) as usize;
    helpers.ref_store_post_skip_mask = cratonvm_types::GC_FLAG_OLD_GEN as usize;
    helpers.jit_card_table_addr = view_addr;
    helpers.jit_card_old_base = 0x1000_0000usize;
    helpers.jit_card_old_end = 0x2000_0000usize;
    helpers.write_barrier = 0x1000_00C0;

    let dh = crate::DirectHelperTable::EMPTY;
    let empty_hints = std::collections::HashMap::new();
    let no_direct = std::collections::HashMap::new();
    let no_ic = std::collections::HashMap::new();
    let no_cells = std::collections::HashMap::new();
    let no_reach = std::collections::HashSet::new();

    // 1. 4x unrolled putRef lowered end-to-end: must emit zero `mov rdx, rax`.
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
    let two = g.add(Op::Const(2), IrType::Int, vec![], None);
    let three = g.add(Op::Const(3), IrType::Int, vec![], None);
    let four = g.add(Op::Const(4), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let f_off = g.add(Op::Const(16), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![dst, src, n, i_phi], vec![], vec![]));
    let sp4 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(header, sp4);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(6));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let mut cur_mem = mem_phi;
    for (k, add_c) in [None, Some(one), Some(two), Some(three)].into_iter().enumerate() {
        let iv_k = match add_c {
            None => i_phi,
            Some(c) => g.add(Op::Add, IrType::Int, vec![i_phi, c], Some(10 + k * 10)),
        };
        let idx_dst = g.add(Op::And, IrType::Int, vec![iv_k, mask63], Some(10 + k * 10));
        let idx_src = g.add(Op::And, IrType::Int, vec![iv_k, mask7], Some(12 + k * 10));
        let recv = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![body, cur_mem, dst, idx_dst], Some(14 + k * 10));
        g.push_safepoint(SafepointSnapshot::new(14 + k * 10, vec![dst, src, n, i_phi], vec![], vec![]));
        let sp14 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(recv, sp14);

        let val = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![body, cur_mem, src, idx_src], Some(15 + k * 10));
        g.push_safepoint(SafepointSnapshot::new(15 + k * 10, vec![dst, src, n, i_phi], vec![recv], vec![]));
        let sp15 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(val, sp15);

        let st = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![body, cur_mem, recv, f_off, val], Some(16 + k * 10));
        g.push_safepoint(SafepointSnapshot::new(16 + k * 10, vec![dst, src, n, i_phi], vec![recv, val], vec![]));
        let sp16 = (g.safepoints.len() - 1) as u32;
        g.set_node_frame_snapshot(st, sp16);
        cur_mem = st;
    }
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, four], Some(60));
    g.set_input(header, 1, body);
    g.set_input(mem_phi, 2, cur_mem);
    g.set_input(i_phi, 2, next_i);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(70));
    g.scope_method_key = "OpCostRows.putRef4x:(I)V".to_string();

    let sched = crate::ir_schedule::schedule(&g);
    let mut compact = std::collections::HashMap::new();
    for k in 0..4 {
        compact.insert((16 + k * 10, true), (16u32, true, b'L'));
    }
    let cm = crate::ir_lower::lower_inner_with_cycle_cells(
        &dh, &g, &sched, 3, 4, &helpers, &empty_hints, &[], None,
        &no_direct, &no_ic, &compact, &crate::ir::IrInlineFrameSites::default(),
        &no_cells, &no_reach,
    ).unwrap_or_else(|| panic!("putRef4x failed: {:?}", crate::ir_lower::last_lower_bail()));
    let mut dec = Decoder::with_ip(64, cm.code_bytes(), 0, DecoderOptions::NONE);
    let mut mov_rdx_rax = 0usize;
    for insn in &mut dec {
        if insn.mnemonic() == Mnemonic::Mov && insn.op0_register() == Register::RDX && insn.op1_register() == Register::RAX {
            mov_rdx_rax += 1;
        }
    }
    assert_eq!(mov_rdx_rax, 0, "4x unrolled putRef must not stage val through RAX->RDX");

    // 2. Single-use planner admits unassigned `val` -> R8/R9 even across a trap-free
    //    inline `ArrayLoad(Ref)` (`recv` scheduled after `val`), AND when `!coloured`
    //    leaves `slot_plan.range` whole-method while another block holds R8.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m0 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let dst2 = g2.add(Op::Param(0), IrType::Ref, vec![s2], Some(0));
    let src2 = g2.add(Op::Param(1), IrType::Ref, vec![s2], Some(0));
    let idx2 = g2.add(Op::Param(2), IrType::Int, vec![s2], Some(0));
    let other_blk_val = g2.add(Op::Add, IrType::Int, vec![idx2, idx2], Some(1));
    let f_off2 = g2.add(Op::Const(16), IrType::Int, vec![], None);
    let zero2 = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let cmp2 = g2.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![idx2, zero2], Some(2));
    let if2 = g2.add(Op::If, IrType::Control, vec![c0, cmp2], Some(2));
    let arm_t = g2.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let arm_f = g2.add(Op::Proj(1), IrType::Control, vec![if2], None);
    let recv_dom = g2.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![arm_t, m0, dst2, idx2], Some(4));
    let val2 = g2.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![arm_t, m0, src2, idx2], Some(6));
    let recv2 = g2.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![arm_t, m0, dst2, idx2], Some(8));
    let put2 = g2.add(Op::Store(MemKind::Ref), IrType::Memory, vec![arm_t, m0, recv2, f_off2, val2], Some(12));
    let mrg2 = g2.add(Op::Merge, IrType::Control, vec![arm_t, arm_f], Some(14));
    let ret_phi = g2.add(Op::Phi, IrType::Ref, vec![mrg2, recv_dom, dst2], Some(14));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![mrg2, ret_phi], Some(16));
    g2.field_decl_class.insert(put2, 1);

    let g2_leak = Box::leak(Box::new(g2));
    let sched2 = crate::ir_schedule::schedule(g2_leak);
    let arm_t_blk = sched2.node_to_block[put2 as usize];
    let b0 = sched2.node_to_block[other_blk_val as usize];
    assert_ne!(arm_t_blk, b0);
    let sched2_leak = Box::leak(Box::new(sched2));
    let mut plan2 = plan_slots(g2_leak, sched2_leak, None);
    let total_pos = plan2.pos_of.iter().flatten().max().copied().unwrap_or(16) + 2;
    for (i, r) in plan2.range.iter_mut().enumerate() {
        if r.is_some() {
            // Simulate `!coloured` (`pinned-ref`) whole-method ranges.
            *r = Some(crate::ir_lower::LiveRange { lo: 0, hi: total_pos });
            if plan2.node_color[i].is_none() {
                plan2.node_color[i] = Some(10 + i as u32);
            }
        }
    }
    let plan2_leak = Box::leak(Box::new(plan2));
    let mut lo2 = crate::ir_lower::tests::lowerer_over(g2_leak, sched2_leak, plan2_leak, 16384);
    let n2 = g2_leak.nodes.len();
    lo2.mir_mode = MirMode::Off;
    lo2.reg_alloc_on = true;
    lo2.ls_caller_saved_on = true;
    lo2.publish_at_def_on = true;
    lo2.elide_unnamed_homes_on = true;
    lo2.phi_copy_regs_on = true;
    lo2.ref_residency_on = true;
    lo2.operand_in_place_on = true;
    lo2.proven_fields_on = true;
    lo2.layout_guard_deopt_on = true;
    lo2.zgc_fused_gate = None;
    lo2.putfield_object = 0x1000;
    lo2.ref_store_gates = Some(((&raw mut satb_gate) as usize, (&raw mut post_gate) as usize, 0));
    lo2.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo2.ir_card_view = Some((view_addr, false));
    lo2.compact_fields.insert((12, true), (16, true, b'L'));
    lo2.deopt_regs_base = 8;
    lo2.deopt_regs_bytes = 128;
    lo2.deopt_named_reachable = vec![false; n2];
    lo2.home_dropped = vec![false; n2];
    lo2.ls_managed = vec![false; n2];
    lo2.phi_coalesced_src = vec![false; n2];
    lo2.gp_reg_of = vec![None; n2];
    lo2.gp_reg_live = vec![false; n2];
    lo2.check_elision.force_elide_for_test(val2, true, true);
    lo2.check_elision.force_elide_for_test(recv2, true, true);
    lo2.gp_reg_of[dst2 as usize] = Some(12);
    lo2.gp_reg_of[src2 as usize] = Some(13);
    lo2.gp_reg_of[recv2 as usize] = Some(14);
    // Occupy R8 in block 0 (`other_blk_val`) with whole-method slot range.
    lo2.gp_reg_of[other_blk_val as usize] = Some(8);
    lo2.plan_lazy_ref_homes();

    assert!(
        matches!(lo2.gp_reg_of[val2 as usize], Some(8 | 9)),
        "unassigned val2 across inline ArrayLoad(Ref) & off-block R8 must get R8/R9, got {:?}",
        lo2.gp_reg_of[val2 as usize]
    );
    assert!(lo2.is_cold_spill_only(val2));

    // Verify `try_emit_allocated_whole_heap_ref_putfield` emits direct `[r14+16], r8/r9`.
    let val_reg = lo2.gp_reg_of[val2 as usize].expect("val2 reg");
    lo2.cur_lower_block = arm_t_blk;
    lo2.cur_def = Some(put2);
    lo2.gp_reg_live[recv2 as usize] = true;
    lo2.gp_reg_owner[14] = Some(recv2);
    lo2.gp_reg_live[val2 as usize] = true;
    lo2.gp_reg_owner[val_reg as usize] = Some(val2);
    let _ = lo2.alloc_slot(recv2);
    let _ = lo2.alloc_slot(val2);
    lo2.opcost_set_compact_latch_for_test(1, sched2_leak.blocks.len());
    lo2.block_cse_mark_layout_epoch_checked();
    let emit_start = lo2.buf.pos();
    assert!(lo2.try_emit_allocated_whole_heap_ref_putfield(
        put2, 12, Some(12), recv2, val2, 2, false
    ));
    let emitted = &lo2.buf.as_slice()[emit_start..];
    assert!(
        !emitted.windows(3).any(|w| w == [0x4C, 0x89, 0xF0] || w == [0x48, 0x89, 0xC2]),
        "allocated whole-heap putfield must not emit `mov rax, r14` / `mov rdx, rax`"
    );
    lo2.emit_deferred_card_tails();
    lo2.opcost_reset_compile_guards();
    drop(summary);
    drop(view);
}

#[test]
fn wave_m3_mapget_node_key_load_cmp_gets_caller_saved_r8_r9() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot};

    let mut helpers = JitRuntimeHelpers::default();
    helpers.get_current_thread = 0x1000_0010;
    helpers.monitor_block_offset_in_thread = 0x100;
    helpers.getfield = 0x1000_0040;
    helpers.throw_aioobe = 0x1000_00A0;
    let dh = crate::DirectHelperTable::EMPTY;
    let empty_hints = std::collections::HashMap::new();
    let no_direct = std::collections::HashMap::new();
    let no_ic = std::collections::HashMap::new();
    let no_cells = std::collections::HashMap::new();
    let no_reach = std::collections::HashSet::new();

    // Loop mirroring `mapGet` (`node = tab[idx]; key = node.key; Guard(key == target_k)`):
    // previously bailed with `"cold spill pad missing home slot"` when `!deopt_named`
    // dropped `key`'s home in `prepare_fusion_tables` while `extra_dead_add_remats` kept `(key, 0, true)`.
    let mut gm = Graph::empty(4);
    let sm = gm.add(Op::Start, IrType::Control, vec![], None);
    gm.entry = sm;
    let em = gm.add(Op::Proj(0), IrType::Control, vec![sm], None);
    let mm = gm.add(Op::Proj(1), IrType::Memory, vec![sm], None);
    let tab = gm.add(Op::Param(0), IrType::Ref, vec![sm], None);
    let target_k = gm.add(Op::Param(1), IrType::Ref, vec![sm], None);
    let nm = gm.add(Op::Param(2), IrType::Int, vec![sm], None);
    let zm = gm.add(Op::Const(0), IrType::Int, vec![], None);
    let om = gm.add(Op::Const(1), IrType::Int, vec![], None);
    let m63 = gm.add(Op::Const(63), IrType::Int, vec![], None);
    let koff = gm.add(Op::Const(16), IrType::Int, vec![], None);
    let voff = gm.add(Op::Const(24), IrType::Int, vec![], None);
    let hm = gm.add(Op::Merge, IrType::Control, vec![em, NO_NODE], Some(4));
    let mpm = gm.add(Op::Phi, IrType::Memory, vec![hm, mm, NO_NODE], Some(4));
    let ipm = gm.add(Op::Phi, IrType::Int, vec![hm, zm, NO_NODE], Some(4));
    let spm = gm.add(Op::Phi, IrType::Int, vec![hm, zm, NO_NODE], Some(4));
    gm.push_safepoint(SafepointSnapshot::new(4, vec![tab, target_k, nm, ipm, spm], vec![], vec![]));
    let spm4 = (gm.safepoints.len() - 1) as u32;
    gm.set_node_frame_snapshot(hm, spm4);
    let cmpm = gm.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![ipm, nm], Some(6));
    let ifm = gm.add(Op::If, IrType::Control, vec![hm, cmpm], Some(6));
    let bodym = gm.add(Op::Proj(0), IrType::Control, vec![ifm], None);
    let exitm = gm.add(Op::Proj(1), IrType::Control, vec![ifm], None);
    let idm = gm.add(Op::And, IrType::Int, vec![ipm, m63], Some(10));
    let node_m = gm.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![bodym, mpm, tab, idm], Some(12));
    gm.push_safepoint(SafepointSnapshot::new(12, vec![tab, target_k, nm, ipm, spm], vec![], vec![]));
    let spm12 = (gm.safepoints.len() - 1) as u32;
    gm.set_node_frame_snapshot(node_m, spm12);
    let key_m = gm.add(Op::Load(MemKind::Ref), IrType::Ref, vec![bodym, mpm, node_m, koff], Some(14));
    gm.push_safepoint(SafepointSnapshot::new(14, vec![tab, target_k, nm, ipm, spm], vec![node_m], vec![]));
    let spm14 = (gm.safepoints.len() - 1) as u32;
    gm.set_node_frame_snapshot(key_m, spm14);
    let keq = gm.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![key_m, target_k], Some(16));
    let kg = gm.add(Op::Guard { bci: 16 }, IrType::Control, vec![bodym, keq], Some(16));
    gm.push_safepoint(SafepointSnapshot::new(16, vec![tab, target_k, nm, ipm, spm], vec![node_m], vec![]));
    let spm16 = (gm.safepoints.len() - 1) as u32;
    gm.set_node_frame_snapshot(kg, spm16);
    let val_m = gm.add(Op::Load(MemKind::Int), IrType::Int, vec![kg, mpm, node_m, voff], Some(18));
    gm.push_safepoint(SafepointSnapshot::new(18, vec![tab, target_k, nm, ipm, spm], vec![node_m], vec![]));
    let spm18 = (gm.safepoints.len() - 1) as u32;
    gm.set_node_frame_snapshot(val_m, spm18);
    let next_sm = gm.add(Op::Add, IrType::Int, vec![spm, val_m], Some(20));
    let next_im = gm.add(Op::Add, IrType::Int, vec![ipm, om], Some(22));
    gm.set_input(hm, 1, bodym);
    gm.set_input(mpm, 2, mpm);
    gm.set_input(ipm, 2, next_im);
    gm.set_input(spm, 2, next_sm);
    gm.exit = gm.add(Op::Return, IrType::Void, vec![exitm, spm], Some(25));
    gm.scope_method_key = "OpCostRows.mapGet:(I)I".to_string();

    use crate::ir_optimize::{optimize_with, OptimizeContext};
    let despec = crate::deopt::DespecRegistry::new();
    optimize_with(&mut gm, OptimizeContext { despec: Some(&despec), method_key: "OpCostRows.mapGet:(I)I", osr_route: false });
    let gm_leak = Box::leak(Box::new(gm));
    let sched_m = Box::leak(Box::new(crate::ir_schedule::schedule(gm_leak)));
    let mut compact_m = std::collections::HashMap::new();
    compact_m.insert((14usize, true), (16u32, true, b'L'));
    compact_m.insert((18usize, false), (24u32, false, b'I'));
    let cmm = crate::ir_lower::lower_inner_with_cycle_cells(
        &dh, gm_leak, sched_m, 3, 4, &helpers, &empty_hints, &[], None,
        &no_direct, &no_ic, &compact_m, &crate::ir::IrInlineFrameSites::default(),
        &no_cells, &no_reach,
    ).unwrap_or_else(|| panic!("mapGet must lower cleanly: {:?}", crate::ir_lower::last_lower_bail()));
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};
    let mut dec = Decoder::with_ip(64, cmm.code_bytes(), 0, DecoderOptions::NONE);
    let mut cmp_uses_r8_r9 = false;
    for insn in &mut dec {
        if insn.mnemonic() == Mnemonic::Cmp {
            for op in 0..insn.op_count() {
                if insn.op_kind(op) == OpKind::Register
                    && matches!(insn.op_register(op), Register::R8 | Register::R9)
                {
                    cmp_uses_r8_r9 = true;
                }
            }
        }
    }
    assert!(cmp_uses_r8_r9, "mapGet node.key->Cmp must compare in R8/R9 without spilling to [rbp-...]");
}

#[test]
fn wave_m3_lazy_ref_home_rejects_non_straight_line_clobber_and_unpub_load() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    use crate::ir::{CmpOp, Graph, IrType, MemKind, Op};

    // 1. `n135` (ArrayLoad(Ref) in R14) defined before `Op::If`, used by `ArrayLoad(Int)`
    //    and `ArrayLength` in the non-straight-line arm (block 2, `preds = [0]`, `0 + 1 != 2`).
    //    `plan_lazy_ref_homes` must NOT drop `n135`'s home or bail out at `scoped_raw_tail` / `ArrayLength`.
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let outer_arr = g.add(Op::Param(0), IrType::Ref, vec![s], Some(0));
    let flag = g.add(Op::Param(1), IrType::Int, vec![s], Some(0));
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let arr135 = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c0, m0, outer_arr, idx], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![flag, idx], Some(6));
    let br = g.add(Op::If, IrType::Control, vec![c0, cmp], Some(6));
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let alen_t = g.add(Op::ArrayLength, IrType::Int, vec![arm_t, m0, arr135], Some(8));
    let elem_t = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![arm_t, m0, arr135, idx], Some(9));
    let sum_t = g.add(Op::Add, IrType::Int, vec![alen_t, elem_t], Some(9));
    let alen = g.add(Op::ArrayLength, IrType::Int, vec![arm_f, m0, arr135], Some(10));
    let elem142 = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![arm_f, m0, arr135, idx], Some(12));
    let sum_f = g.add(Op::Add, IrType::Int, vec![alen, elem142], Some(14));
    let mrg = g.add(Op::Merge, IrType::Control, vec![arm_t, arm_f], Some(16));
    let res = g.add(Op::Phi, IrType::Int, vec![mrg, sum_t, sum_f], Some(16));
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![mrg, res], Some(18));

    let g_leak = Box::leak(Box::new(g));
    let sched = crate::ir_schedule::schedule(g_leak);
    assert!(
        sched.node_to_block[elem_t as usize] == 2 || sched.node_to_block[elem142 as usize] == 2,
        "at least one arm using n135 must land in non-straight-line block 2"
    );
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for (i, slot) in plan.node_color.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(10 + i as u32);
        }
    }
    let plan_leak = Box::leak(Box::new(plan));
    let mut lo = crate::ir_lower::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.throw_aioobe = 0x1000;
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[outer_arr as usize] = Some(12);
    lo.gp_reg_of[arr135 as usize] = Some(14);
    lo.prealloc_phi_slots().expect("phi slots");
    lo.plan_lazy_ref_homes();
    assert!(!lo.home_dropped[arr135 as usize], "non-straight-line If arm must not drop n135's home");
    assert!(!lo.lazy_ref_home[arr135 as usize]);
    for b in 0..sched_leak.blocks.len() {
        lo.lower_block(b);
    }
    assert_eq!(lo.take_latched_bailout(), None, "lowering n135->ArrayLength/ArrayLoad must not bail");
    lo.opcost_reset_compile_guards();

    // 2. Same-block R14 clobber (`w` in R14 inside n135's range) and unpublishable `Op::Load(Ref)`
    //    (no inline compact row) must both be rejected by `plan_lazy_ref_homes`.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let p0 = g2.add(Op::Param(0), IrType::Ref, vec![s2], Some(0));
    let k0 = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let a_ref = g2.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c2, m2, p0, k0], Some(4));
    let clobber_w = g2.add(Op::Add, IrType::Int, vec![k0, k0], Some(6));
    let use_w = g2.add(Op::Add, IrType::Int, vec![clobber_w, k0], Some(8));
    let a_elem = g2.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![c2, m2, a_ref, k0], Some(10));
    let ld_unpub = g2.add(Op::Load(MemKind::Ref), IrType::Ref, vec![c2, m2, p0, k0], Some(12));
    let use_ld = g2.add(Op::ArrayLength, IrType::Int, vec![c2, m2, ld_unpub], Some(14));
    let ret_sum = g2.add(Op::Add, IrType::Int, vec![a_elem, use_ld], Some(16));
    let ret_all = g2.add(Op::Add, IrType::Int, vec![ret_sum, use_w], Some(18));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, ret_all], Some(20));
    let g2_leak = Box::leak(Box::new(g2));
    let mut sched2 = crate::ir_schedule::schedule(g2_leak);
    sched2.blocks[0].nodes = vec![p0, k0, a_ref, clobber_w, use_w, a_elem, ld_unpub, use_ld, ret_sum, ret_all];
    for &nid in &sched2.blocks[0].nodes {
        sched2.node_to_block[nid as usize] = 0;
    }
    let sched2_leak = Box::leak(Box::new(sched2));
    let mut plan2 = plan_slots(g2_leak, sched2_leak, None);
    for slot in &mut plan2.node_color {
        if slot.is_none() {
            let c = plan2.slots;
            plan2.slots += 1;
            *slot = Some(c as u32);
        }
    }
    let plan2_leak = Box::leak(Box::new(plan2));
    let mut lo2 = crate::ir_lower::tests::lowerer_over(g2_leak, sched2_leak, plan2_leak, 16384);
    let n2 = g2_leak.nodes.len();
    lo2.mir_mode = MirMode::Off;
    lo2.reg_alloc_on = true;
    lo2.publish_at_def_on = true;
    lo2.elide_unnamed_homes_on = true;
    lo2.phi_copy_regs_on = true;
    lo2.ref_residency_on = true;
    lo2.getfield = 0x1000;
    lo2.throw_aioobe = 0x1000;
    lo2.context_slot_off = 8;
    lo2.deopt_named_reachable = vec![false; n2];
    lo2.home_dropped = vec![false; n2];
    lo2.defined_nodes = vec![false; n2];
    lo2.ls_managed = vec![false; n2];
    lo2.phi_coalesced_src = vec![false; n2];
    lo2.gp_reg_of = vec![None; n2];
    lo2.gp_reg_live = vec![false; n2];
    lo2.gp_reg_of[p0 as usize] = Some(12);
    lo2.gp_reg_of[a_ref as usize] = Some(14);
    lo2.gp_reg_of[clobber_w as usize] = Some(14);
    lo2.gp_reg_of[ld_unpub as usize] = Some(15);
    lo2.plan_lazy_ref_homes();
    assert!(!lo2.home_dropped[a_ref as usize], "R14 clobber in span must block lazy_ref_home");
    assert!(!lo2.home_dropped[ld_unpub as usize], "Op::Load without inline row must block lazy_ref_home");
    lo2.lower_block(0);
    assert_eq!(lo2.take_latched_bailout(), None);
    lo2.opcost_reset_compile_guards();
}
