// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot, NO_NODE};
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

#[repr(align(16))]
struct FakeSummaryHullView([usize; 32]);

fn fake_summary_hull_view(
    hull_lo: usize,
    cards: &mut [u8],
    summary: &mut [u8],
) -> Box<FakeSummaryHullView> {
    let mut view = Box::new(FakeSummaryHullView([0; 32]));
    view.0[0] = 0x5745_4956_4452_4143; // CARD_VIEW_MAGIC
    view.0[32 / 8] = 8 | IR_CARD_VIEW_FLAG_SUMMARY;
    view.0[152 / 8] = hull_lo;
    view.0[160 / 8] = cards.len() << cratonvm_types::CARD_SHIFT;
    view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg();
    view.0[crate::x64::CARD_VIEW_HULL_SUMMARY_NEG as usize / 8] =
        (summary.as_mut_ptr() as usize).wrapping_neg();
    view
}

fn decode_insns(bytes: &[u8]) -> Vec<iced_x86::Instruction> {
    let mut dec = Decoder::new(64, bytes, DecoderOptions::NONE);
    let mut out = Vec::new();
    while dec.can_decode() {
        out.push(dec.decode());
    }
    out
}

fn bare_lowerer() -> Lowerer<'static> {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(0));
    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    super::tests::lowerer_over(g_leak, schedule, plan, 16384)
}

#[test]
fn fused_add_i2l_plans_with_unreachable_deopt_and_emits_lea_without_rax_rcx() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let acc = g.add(Op::Param(0), IrType::Long, vec![start], Some(0));
    let recv = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let px = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, recv, off],
        Some(4),
    );
    let wid = g.add(Op::I2L, IrType::Long, vec![px], Some(7));
    let sum = g.add(Op::Add, IrType::Long, vec![acc, wid], Some(8));
    let ret = g.add(Op::Return, IrType::Long, vec![ctrl, sum], Some(10));
    g.entry = start;
    g.exit = ret;

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 4096);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[acc as usize] = Some(13); // R13
    lo.gp_reg_of[px as usize] = Some(R8);
    lo.gp_reg_of[sum as usize] = Some(R9);
    lo.mark_gp_reg_live(acc);
    lo.mark_gp_reg_live(px);
    lo.deopt_named = vec![false; n];
    lo.deopt_named[wid as usize] = true; // reachable is false, named is true

    lo.prepare_fusion_tables();
    assert!(
        lo.fused_i2l[wid as usize],
        "I2L with unreachable deopt_named must fuse into Add"
    );

    lo.alloc_slot(acc);
    lo.alloc_slot(px);
    let slot = lo.alloc_slot(sum);
    lo.cur_def = Some(sum);
    let before = lo.buf.pos();
    assert!(lo.try_emit_fused_add_i2l(sum, slot));
    let insns = decode_insns(&lo.buf.as_slice()[before..lo.buf.pos()]);
    assert!(
        insns.iter().any(|i| {
            i.mnemonic() == Mnemonic::Lea
                && i.op0_register() == Register::R9
                && i.memory_base() == Register::R13
                && i.memory_index() == Register::R8
        }),
        "fused Add(Long, I2L(Load)) must emit direct LEA R9, [R13 + R8]: {insns:?}"
    );
    assert!(
        !insns.iter().any(|i| {
            i.mnemonic() == Mnemonic::Mov
                && (i.op0_register() == Register::RAX || i.op0_register() == Register::RCX)
        }),
        "fused Add must not shuffle through RAX or RCX: {insns:?}"
    );
}

#[test]
fn load_int_drops_unnamed_home_and_block_local_uses_cold_spill_pads() {
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let acc = g.add(Op::Param(0), IrType::Long, vec![start], Some(0));
    let recv = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let off_x = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let off_next = g.add(Op::Const(24), IrType::Int, vec![], Some(0));

    let px0 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, recv, off_x],
        Some(4),
    );
    let w0 = g.add(Op::I2L, IrType::Long, vec![px0], Some(7));
    let s1 = g.add(Op::Add, IrType::Long, vec![acc, w0], Some(8));
    let p1 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, recv, off_next],
        Some(11),
    );
    let px1 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, p1, off_x],
        Some(14),
    );
    let w1 = g.add(Op::I2L, IrType::Long, vec![px1], Some(17));
    let s2 = g.add(Op::Add, IrType::Long, vec![s1, w1], Some(18));
    let p2 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, p1, off_next],
        Some(21),
    );
    let ret = g.add(Op::Return, IrType::Long, vec![ctrl, s2], Some(25));
    g.entry = start;
    g.exit = ret;
    g.push_safepoint(SafepointSnapshot::new(11, vec![recv, s1], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(14, vec![p1, s1], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(21, vec![p1, s2], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n = lo.graph.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.deopt_named_reachable = lo.compute_deopt_named_reachable();
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[acc as usize] = Some(13); // R13
    lo.gp_reg_of[recv as usize] = Some(12); // R12
    lo.gp_reg_of[px0 as usize] = Some(R8);
    lo.gp_reg_of[s1 as usize] = Some(3); // RBX: R8-R11 keep their homes for caller-saved residency
    lo.gp_reg_of[p1 as usize] = Some(15); // R15
    lo.gp_reg_of[px1 as usize] = Some(R8);
    lo.gp_reg_of[s2 as usize] = Some(3);
    lo.gp_reg_of[p2 as usize] = Some(14); // R14

    let s1_slot = lo.alloc_slot(s1);
    let p1_slot = lo.alloc_slot(p1);
    lo.prepare_fusion_tables();

    assert!(
        lo.home_dropped[px0 as usize],
        "unnamed Int Op::Load in R8 must drop its home store"
    );
    assert!(
        !lo.home_dropped[s1 as usize] && !lo.home_dropped[p1 as usize],
        "deopt-named s1 and p1 keep frame slots for deopt/GC maps"
    );
    assert!(
        lo.extra_dead_add_remats
            .get(&px1)
            .is_some_and(|v| v.contains(&(s1, 0, true)) && v.contains(&(p1, 0, true))),
        "px1 deopt pads must carry cold spill entries for s1 and p1"
    );
    assert!(
        lo.lazy_ref_sites
            .get(&p1)
            .is_some_and(|v| v.contains(&s1)),
        "p1 helper call must lazily spill/reload s1"
    );
    assert!(
        lo.lazy_ref_sites
            .get(&px1)
            .is_some_and(|v| v.contains(&s1) && v.contains(&p1)),
        "px1 helper call must lazily spill/reload s1 and p1"
    );

    // Hot-path `publish_integer_result` for s1 and p1 must emit zero stack stores.
    lo.cur_def = Some(s1);
    let before_s1 = lo.buf.pos();
    lo.publish_integer_result(3, s1_slot);
    assert_eq!(lo.buf.pos(), before_s1);
    lo.defined_nodes[s1 as usize] = true;

    lo.cur_def = Some(p1);
    let before_p1 = lo.buf.pos();
    lo.publish_integer_result(15, p1_slot);
    assert_eq!(lo.buf.pos(), before_p1);
    lo.defined_nodes[p1 as usize] = true;

    // `collect_cold_gpr_reloads` at px1 skips s1 and p1 because `lazy_ref_sites[px1]` owns them.
    lo.cur_def = Some(px1);
    let reloads = lo.collect_cold_gpr_reloads(None, true);
    assert!(
        !reloads.iter().any(|&(r, _)| r == 3 || r == 15),
        "cold reloads must not duplicate lazy_ref_sites entries: {reloads:?}"
    );

    // Deopt pad for px1 spills RBX and R15 to their home slots cleanly.
    assert!(lo.resident_gpr(s1) == Some(3), "s1={:?}", lo.resident_gpr(s1));
    assert!(lo.resident_gpr(p1) == Some(15), "p1={:?}", lo.resident_gpr(p1));
    assert!(lo.slot_of_checked(s1).is_ok(), "s1 slot={:?}", lo.slot_of_checked(s1));
    assert!(lo.slot_of_checked(p1).is_ok(), "p1 slot={:?}", lo.slot_of_checked(p1));
    let pads_before = lo.deopt_pads.len();
    lo.emit_deopt_unless(0x85, 14, DeoptReason::SpeculationFailed);
    assert_eq!(lo.deopt_pads.len(), pads_before + 1, "must push deopt pad");
    lo.attach_add_pad_remats(px1, pads_before);
    assert_eq!(lo.deopt_pad_remats.len(), 1, "must attach primary pad remat, bailout={:?}", lo.take_latched_bailout());
    assert_eq!(lo.extra_pad_remats.values().map(|v| v.len()).sum::<usize>(), 1, "must attach extra pad remat");
    let pad_start = lo.buf.pos();
    lo.emit_deopt_pads();
    let pad_insns = decode_insns(&lo.buf.as_slice()[pad_start..lo.buf.pos()]);
    assert!(
        pad_insns.iter().any(|i| {
            i.mnemonic() == Mnemonic::Mov
                && i.op0_kind() == OpKind::Memory
                && i.memory_base() == Register::RBP
                && i.op1_register() == Register::RBX
        }),
        "px1 deopt pad must spill RBX to [rbp - s1_slot]: {pad_insns:?}"
    );
    assert!(
        pad_insns.iter().any(|i| {
            i.mnemonic() == Mnemonic::Mov
                && i.op0_kind() == OpKind::Memory
                && i.memory_base() == Register::RBP
                && i.op1_register() == Register::R15
        }),
        "px1 deopt pad must spill R15 to [rbp - p1_slot]: {pad_insns:?}"
    );
}

#[test]
fn zgc_plain_ref_guard_routes_to_slow_without_classloading_deopt() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let off = g.add(Op::Const(8), IrType::Int, vec![], Some(0));
    let p1 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, p0, off],
        Some(4),
    );
    let p2 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, p1, p1, off],
        Some(8),
    );
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, p2], Some(12));
    g.entry = start;
    g.exit = ret;
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());
    g.push_safepoint(SafepointSnapshot::new(4, vec![p0], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(8, vec![p1], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n = lo.graph.nodes.len();
    lo.proven_fields_on = true;
    lo.zgc_fused_gate = Some(0x2000);
    lo.defined_nodes = vec![true; n];
    lo.compact_proven.push((p0, 0));
    lo.compact_proven.push((p1, 0));
    lo.alloc_slot(p0);
    lo.alloc_slot(p1);

    let armed_addr = cratonvm_types::zgc_read_barrier_armed_addr() as u64;
    let mut slow = Vec::new();
    lo.cur_def = Some(p1);
    let pos1 = lo.buf.pos();
    lo.emit_compact_reference_field_load(12, 8, None, &mut slow, 15);
    let insns1 = decode_insns(&lo.buf.as_slice()[pos1..lo.buf.pos()]);
    assert!(
        insns1.iter().any(|i| {
            (i.mnemonic() == Mnemonic::Cmp && i.memory_displacement64() == armed_addr)
                || (i.mnemonic() == Mnemonic::Mov
                    && i.op0_register() == Register::R11
                    && i.immediate64() == armed_addr)
        }),
        "must check ZGC_READ_BARRIER_ARMED: {insns1:?}"
    );
    assert!(
        lo.deopt_pads.is_empty(),
        "ZGC plain ref barrier must route to slow helper, not emit ClassLoading deopt pads"
    );
    assert_eq!(slow.len(), 2, "armed check and JS bit-63 tag both route to slow");
}

#[cfg(target_arch = "x86_64")]
#[test]
fn whole_heap_summary_card_mark_computes_index_once_and_dirties_both_maps() {
    #[repr(C, align(64))]
    struct Obj([u8; 64]);
    let shift = cratonvm_types::CARD_SHIFT;
    let dirty = crate::x64::CARD_DIRTY_BYTE;
    let clean = dirty ^ 0xFF;
    let mut obj = Box::new(Obj([0; 64]));
    obj.0[cratonvm_types::GC_FLAGS_BYTE_OFFSET] = cratonvm_types::GC_FLAG_OLD_GEN;
    let holder = obj.0.as_ptr() as usize;
    let hull_lo = ((holder >> shift) << shift) - (8 << shift);
    let mut cards = vec![clean; 64];
    let mut summary = vec![clean; 4];
    let view = fake_summary_hull_view(hull_lo, &mut cards, &mut summary);
    let view_addr = (&*view as *const FakeSummaryHullView) as usize;

    let mut lo = bare_lowerer();
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    let start = lo.buf.pos();
    #[cfg(windows)]
    lo.buf.emit(&[0x48, 0x89, 0xC8]); // MOV RAX, RCX
    #[cfg(not(windows))]
    lo.buf.emit(&[0x48, 0x89, 0xF8, 0x48, 0x89, 0xF2]); // MOV RAX, RDI ; MOV RDX, RSI
    lo.buf.emit(&[0xB9, 0x01, 0x00, 0x00, 0x00]); // MOV ECX, 1 (element index)
    let code_start = lo.buf.pos();
    let (mut to_helper, mut done) = (Vec::new(), Vec::new());
    assert!(lo.emit_ir_whole_heap_card_mark_sib_fast(
        view_addr,
        shift as u8,
        Some(16),
        &mut to_helper,
        &mut done,
        false
    ));
    let code_end = lo.buf.pos();
    for p in done {
        lo.patch_rel32_to_here(p);
    }
    lo.buf.emit(&[0xC3]); // RET
    lo.buf.finalize();

    let insns = decode_insns(&lo.buf.as_slice()[code_start..code_end]);
    assert_eq!(
        insns.iter().filter(|i| i.mnemonic() == Mnemonic::Lea).count(),
        1,
        "summary card mark must compute element address with one LEA, not three: {insns:?}"
    );
    assert_eq!(
        insns
            .iter()
            .filter(|i| i.mnemonic() == Mnemonic::Shr
                && i.op0_register() == Register::R10
                && i.immediate8() == shift as u8)
            .count(),
        1,
        "summary card mark must shift R10 by CARD_SHIFT only once: {insns:?}"
    );

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let f = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn(u64, u64)>(lo.buf.as_ptr().add(start))
    };
    f(holder as u64, 0x1234_5678);
    let elem_addr = holder + 16 + 8;
    let card_idx = (elem_addr >> shift) - (hull_lo >> shift);
    let sum_idx = card_idx >> IR_CARD_SUMMARY_SHIFT;
    assert_eq!(cards[card_idx], dirty);
    assert_eq!(summary[sum_idx], dirty);
}

#[test]
fn aastore_helper_fallback_and_early_exit_loop_header_keep_invariant_ref_live() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let val = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let n_param = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let cmp0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![n_param, zero], Some(0));
    let guard_if = g.add(Op::If, IrType::Control, vec![ctrl, cmp0], Some(0));
    let enter_loop = g.add(Op::Proj(0), IrType::Control, vec![guard_if], Some(4));
    let early_exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![guard_if], Some(20));
    let early_ret = g.add(Op::Return, IrType::Int, vec![early_exit_ctrl, zero], Some(20));

    let hdr = g.add(Op::Region, IrType::Control, vec![enter_loop, NO_NODE], Some(6));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(6));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(6));
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, one], Some(8));
    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_i, n_param], Some(10));
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, cmp_loop], Some(10));
    let back_ctrl = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(10));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![loop_if], Some(14));
    g.set_input(hdr, 1, back_ctrl);
    g.set_input(phi_i, 2, next_i);
    let main_ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, zero], Some(14));
    let merge_exit = g.add(
        Op::Merge,
        IrType::Control,
        vec![early_ret, main_ret],
        Some(20),
    );
    g.entry = start;
    g.exit = merge_exit;

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n = lo.graph.nodes.len();
    lo.ref_residency_on = true;
    lo.reg_alloc_on = true;
    lo.phi_copy_regs_on = true;
    lo.reloc_emit_on = true;
    lo.home_dropped = vec![false; n];
    lo.defined_nodes = vec![true; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[arr as usize] = Some(13); // R13
    lo.gp_reg_of[val as usize] = Some(12); // R12
    lo.mark_gp_reg_live(arr);
    lo.mark_gp_reg_live(val);
    lo.alloc_slot(arr);
    lo.alloc_slot(val);

    // Check early-exit block before loop header preserves call-free loop header status.
    let hdr_blk = lo.schedule.node_to_block[hdr as usize];
    assert!(
        lo.is_call_free_gc_free_loop_header(hdr_blk),
        "leaf early-exit block between entry and loop header must keep header call-free"
    );

    // Check `emit_ref_array_store_helper_fallback` with an active safepoint map keeps `arr` live.
    lo.aastore = 0x1234_5678;
    lo.cur_def = Some(next_i);
    let map = lo.emit_safepoint_map_if_enabled();
    assert!(map.is_some());
    lo.emit_ref_array_store_helper_fallback(0, arr, zero, val, Vec::new(), map, false);
    assert!(
        lo.gp_reg_live[arr as usize],
        "invariant Ref GPR reloaded by fallback must remain live on both paths"
    );
}

#[test]
fn proven_receiver_getfield_attaches_cold_spill_remats_to_layout_and_compact_deopt_pads() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let off = g.add(Op::Const(8), IrType::Int, vec![], Some(0));
    let x0 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, p0, off],
        Some(4),
    );
    let p1 = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, x0, p0, off],
        Some(8),
    );
    let x1 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, p1, p1, off],
        Some(12),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![x0, x1], Some(16));
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, sum], Some(20));
    g.entry = start;
    g.exit = ret;
    g.push_safepoint(SafepointSnapshot::new(4, vec![p0], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(8, vec![p0, x0], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(12, vec![p1, x0], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n = lo.graph.nodes.len();
    lo.getfield = 0x1234_5678;
    lo.proven_fields_on = true;
    lo.layout_guard_deopt_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.defined_nodes = vec![true; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[p1 as usize] = Some(15); // R15
    lo.gp_reg_of[x0 as usize] = Some(R9);
    lo.mark_gp_reg_live(p1);
    lo.mark_gp_reg_live(x0);
    lo.alloc_slot(p0);
    lo.alloc_slot(x0);
    lo.alloc_slot(p1);
    lo.alloc_slot(x1);
    lo.extra_dead_add_remats.insert(x1, vec![(x0, 0, false)]);

    lo.cur_def = Some(x1);
    lo.cur_bci = 12;
    lo.cur_node_pc = Some(12);
    let pads_before = lo.deopt_pads.len();
    lo.emit_proven_receiver_getfield(
        super::ProvenReceiverMode::Establish,
        12,
        IrType::Int,
        p1,
        0,
        lo.slot_of(x1),
        b'I',
        24,
        false,
        None,
    );
    assert!(
        lo.deopt_pads.len() >= pads_before + 1,
        "proven/establish getfield must emit deopt pad(s): {}",
        lo.deopt_pads.len() - pads_before
    );
    for &(patch, _) in &lo.deopt_pads[pads_before..] {
        let remat = lo
            .deopt_pad_remats
            .get(&patch)
            .expect("proven/establish getfield deopt pad must receive cold-spill PadRemat");
        assert_eq!(remat.slot, lo.slot_of(x0));
        assert!(remat.is_add && remat.imm == 0);
    }
    assert!(lo.take_latched_bailout().is_none());
}

#[test]
fn spliced_and_zero_guard_attaches_both_and_remat_and_cold_spill_ref_remat() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Void, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Void, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(0x4000), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);

    let clazz = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem0, p0, f0],
        Some(129),
    );
    let flags = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem0, clazz, f0],
        Some(501),
    );
    let and_mask = g.add(Op::And, IrType::Int, vec![flags, mask], Some(504));
    let cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![and_mask, zero], Some(507));
    let guard = g.add(Op::Guard { bci: 507 }, IrType::Void, vec![ctrl, cmp], Some(507));
    let ret = g.add(Op::Return, IrType::Int, vec![guard, zero], Some(135));
    g.entry = start;
    g.exit = ret;

    g.push_safepoint(SafepointSnapshot::new(129, vec![p0], vec![], vec![]));
    let mut sp_chain = SafepointSnapshot::new(507, vec![clazz], vec![and_mask, p0], vec![]);
    sp_chain.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 1,
                method_key: "org/jboss/jandex/ClassInfo.isEnum:()Z".into(),
                bci: 7,
                code_len: 29,
                max_locals: 1,
                locals_len: 0,
                stack_len: 1,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 132,
                code_len: 0,
                max_locals: 0,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(sp_chain);

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n = lo.graph.nodes.len();
    lo.spliced_ranges = &[(500, 529, 132)];
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.mir_mode = MirMode::Off;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[clazz as usize] = Some(12); // R12
    lo.gp_reg_of[flags as usize] = Some(13); // R13
    lo.mark_gp_reg_live(clazz);
    lo.mark_gp_reg_live(flags);
    lo.defined_nodes = vec![true; n];
    lo.use_count = vec![0; n];
    for nd in &lo.graph.nodes {
        for &inp in &nd.inputs {
            if inp != NO_NODE {
                lo.use_count[inp as usize] += 1;
            }
        }
    }
    lo.home_dropped = vec![false; n];
    lo.lazy_ref_home = vec![false; n];
    lo.site_named = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.deopt_named_reachable = lo.compute_deopt_named_reachable();

    let (sp_users, _) = lo.collect_safepoint_trapping_users();
    assert!(
        sp_users[1].iter().any(|&(_, nid)| nid == guard),
        "spliced chain snapshot must record the spliced Guard as a trapping user"
    );

    lo.plan_load_and_cold_spill_homes();
    assert!(
        lo.cold_spill_nodes.contains(&clazz),
        "clazz Ref load must be planned as cold-spill with guard target"
    );
    assert!(
        lo.extra_dead_add_remats
            .get(&guard)
            .is_some_and(|v| v.contains(&(clazz, 0, true))),
        "spliced guard must receive cold-spill remat for clazz"
    );

    lo.alloc_slot(p0);
    lo.alloc_slot(clazz);
    lo.alloc_slot(flags);
    lo.alloc_slot(and_mask);
    lo.test_and_remat[and_mask as usize] = true;
    lo.deopt_pads.push((64, 0xDEAD_BEEF));
    lo.attach_and_zero_guard_remats(guard, cmp, super::XLoc::Reg(13), 0x4000, false, 0, 0);
    lo.w4_attach_add_pad_remats_if_unattached(guard, 0);

    let primary = lo
        .deopt_pad_remats
        .get(&64)
        .expect("primary and-zero remat must stay attached");
    assert_eq!(primary.slot, lo.slot_of(and_mask));
    assert!(!primary.is_add && primary.imm == 0x4000);

    let extras = lo
        .extra_pad_remats
        .get(&64)
        .expect("cold-spill clazz remat must also be attached in extra_pad_remats");
    assert_eq!(extras.len(), 1, "must attach clazz remat without duplication");
    assert_eq!(extras[0].slot, lo.slot_of(clazz));
    assert!(extras[0].is_add && extras[0].imm == 0 && extras[0].wide);
    assert!(lo.take_latched_bailout().is_none());
}
