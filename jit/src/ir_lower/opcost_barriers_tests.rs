// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot, NO_NODE};

fn empty_loop_field_graph() -> (&'static mut Graph, NodeId, NodeId, NodeId) {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p_in = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let off_x = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let off_next = g.add(Op::Const(24), IrType::Int, vec![], Some(0));

    let hdr = g.add(
        Op::Region,
        IrType::Control,
        vec![entry_ctrl, NO_NODE],
        Some(4),
    );
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![hdr, entry_mem, NO_NODE],
        Some(4),
    );
    let p_phi = g.add(Op::Phi, IrType::Ref, vec![hdr, p_in, NO_NODE], Some(4));

    let cond_zero = g.add(Op::Const(0), IrType::Int, vec![], Some(4));
    let cond_one = g.add(Op::Const(1), IrType::Int, vec![], Some(4));
    let cmp = g.add(
        Op::Cmp(CmpOp::Ne),
        IrType::Int,
        vec![cond_one, cond_zero],
        Some(4),
    );
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(7));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(15));

    let load_x = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, mem_phi, p_phi, off_x],
        Some(7),
    );
    let load_next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body_ctrl, load_x, p_phi, off_next],
        Some(10),
    );
    g.set_input(hdr, 1, body_ctrl);
    g.set_input(mem_phi, 2, load_next);
    g.set_input(p_phi, 2, load_next);
    let ret = g.add(Op::Return, IrType::Void, vec![exit_ctrl, mem_phi], Some(15));
    g.entry = start;
    g.exit = ret;
    g.push_safepoint(SafepointSnapshot::new(0, vec![p_in], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(7, vec![p_phi], vec![], vec![]));
    let g_leak = Box::leak(Box::new(g));
    (g_leak, p_in, p_phi, load_next)
}

#[test]
fn entry_epoch_hoist_decouples_from_receiver_and_covers_loop() {
    let (g, p_in, p_phi, load_next) = empty_loop_field_graph();
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;
    let body_block = schedule.node_to_block[load_next as usize];

    let before = lo.buf.pos();
    lo.emit_entry_layout_epoch_guard_if_needed();
    assert!(
        lo.buf.pos() > before,
        "entry epoch guard must be emitted once for loop-bearing method"
    );
    assert!(
        lo.layout_proven.contains(&(NO_NODE, 0)),
        "hoisted entry guard records decoupled NO_NODE proof in block 0"
    );
    assert!(
        lo.epoch_proof_holds(body_block),
        "entry layout-epoch proof must dominate loop body"
    );
    assert!(
        !lo.field_proof_holds(&lo.layout_proven, p_in, body_block, false),
        "receiver-keyed field_proof_holds remains false for NO_NODE entry proof"
    );

    let loop_before = lo.buf.pos();
    lo.cur_def = Some(load_next);
    lo.cur_bci = 10;
    lo.cur_node_pc = Some(10);
    assert!(lo.emit_field_layout_guard(p_phi, 10, true).is_none());
    assert_eq!(
        lo.buf.pos(),
        loop_before,
        "loop getfield must elide layout epoch compare once entry guard dominates"
    );
}

#[test]
fn dominating_instanceof_proves_non_null_only_on_true_branch() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let v = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let cls_name = b"java/lang/String";
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: cls_name.as_ptr() as usize,
            name_len: cls_name.len(),
            seen_cell: 0,
            header_only: true,
        },
        IrType::Int,
        vec![ctrl, mem, v],
        Some(2),
    );
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, inst], Some(5));
    let then_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let else_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(12));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(8));
    let load_then = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![then_ctrl, mem, v, off],
        Some(8),
    );
    let load_else = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![else_ctrl, mem, v, off],
        Some(12),
    );
    let merge = g.add(
        Op::Merge,
        IrType::Control,
        vec![then_ctrl, else_ctrl],
        Some(15),
    );
    let mphi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![merge, load_then, load_else],
        Some(15),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![merge, mphi], Some(15));
    g.entry = start;
    g.exit = ret;

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);

    let then_blk = schedule.node_to_block[load_then as usize];
    let else_blk = schedule.node_to_block[load_else as usize];
    assert!(lo.dominating_instanceof_proves_non_null(v, then_blk));
    assert!(!lo.dominating_instanceof_proves_non_null(v, else_blk));
}

#[test]
fn zgc_plain_ref_guard_and_flags_match_expected_modes_and_bytes() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, mem], Some(0));
    g.entry = start;
    g.exit = ret;

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);

    assert!(!lo.gen_bounds_always_live());
    lo.ref_store_post_skip_mask = Some(0x04);
    lo.read_bounds_addr = 0x1000;
    lo.zgc_fused_gate = None;
    assert!(lo.gen_bounds_always_live());

    lo.zgc_fused_gate = Some(0x2000);
    assert!(!lo.gen_bounds_always_live());
    assert_eq!(
        lo.zgc_plain_inline_ref_store_ok(),
        !cratonvm_types::narrow_oops_enabled()
    );

    const R12: u8 = 12;
    let mut slow = Vec::new();
    let p_noop = lo.buf.pos();
    lo.emit_zgc_plain_ref_word_guard(RAX, &mut slow);
    assert_eq!(lo.buf.pos(), p_noop);
    assert!(slow.is_empty());

    lo.direct_helpers.zgc_read_barrier_armed_addr = 0x3000;
    let p0 = lo.buf.pos();
    lo.emit_zgc_plain_ref_word_guard(RAX, &mut slow);
    let rax_bytes = &lo.buf.as_slice()[p0..];
    assert!(rax_bytes.len() >= 23);
    assert_eq!(
        &rax_bytes[rax_bytes.len() - 9..rax_bytes.len() - 4],
        &[0x48, 0x85, 0xC0, 0x0F, 0x88]
    );

    let p1 = lo.buf.pos();
    lo.emit_zgc_plain_ref_word_guard(R12, &mut slow);
    let r12_bytes = &lo.buf.as_slice()[p1..];
    assert!(r12_bytes.len() >= 23);
    assert_eq!(
        &r12_bytes[r12_bytes.len() - 9..r12_bytes.len() - 4],
        &[0x4D, 0x85, 0xE4, 0x0F, 0x88]
    );
    assert_eq!(slow.len(), 4);
}

#[test]
fn instanceof_final_miss_fast_emits_row_status_check_and_shared_word_enabled() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, mem], Some(0));
    g.entry = start;
    g.exit = ret;

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);

    let mut slow = Vec::new();
    let mut zero = Vec::new();
    assert!(!lo.emit_instanceof_final_miss_fast_with_rows(0, None, &mut slow, &mut zero));
    assert!(!lo.emit_instanceof_final_miss_fast_with_rows(63, None, &mut slow, &mut zero));

    let fake_rows = 0x1000_0000usize;
    let start_pos = lo.buf.pos();
    assert!(lo.emit_instanceof_final_miss_fast_with_rows(
        fake_rows,
        Some("java/lang/String"),
        &mut slow,
        &mut zero,
    ));
    let bytes = &lo.buf.as_slice()[start_pos..];
    assert!(bytes.windows(2).any(|w| w == [0x8B, 0x08]));
    assert!(bytes
        .windows(3)
        .any(|w| w == [0xC1, 0xE1, crate::typecheck_rows::ROW_SHIFT]));
    assert!(bytes.windows(5).any(|w| {
        w == [
            0x41,
            0x80,
            0x3C,
            0x0B,
            crate::typecheck_rows::STATUS_HIERARCHY_ONLY as u8,
        ]
    }));
    assert_eq!(slow.len(), 2);
    assert_eq!(zero.len(), 1);
}

/// A baked whole-heap card view over `cards` (64 cards from `hull_lo`), no
/// summary, as `cratonvm_gc::card_table::JitCardView` lays it out.
#[repr(align(16))]
struct FakeHullView([usize; 32]);

fn fake_hull_view(hull_lo: usize, cards: &mut [u8]) -> Box<FakeHullView> {
    let mut view = Box::new(FakeHullView([0; 32]));
    view.0[0] = 0x5745_4956_4452_4143; // CARD_VIEW_MAGIC
    view.0[32 / 8] = 8; // CARD_VIEW_FLAG_WHOLE_HEAP
    view.0[152 / 8] = hull_lo; // CARD_VIEW_HULL_LO
    view.0[160 / 8] = cards.len() << cratonvm_types::CARD_SHIFT; // CARD_VIEW_HULL_LEN
    view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_BUF_NEG
    view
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

/// w7: behind the `GC_FLAG_OLD_GEN` receiver test the whole-heap card mark is
/// `MOV R10, RAX; SHR R10, 9; MOV R11, biased; CMP byte [R11 + R10], DIRTY;
/// JE` -- no `SUB R10, R11` and no hull `CMP/JAE` -- and keeps both under any
/// other skip mask, where the receiver test does not prove the mark old.
#[test]
fn whole_heap_card_mark_uses_the_biased_base_behind_the_old_gen_test() {
    let shift = cratonvm_types::CARD_SHIFT as u8;
    let hull_lo = 0x1000_0000usize;
    let mut cards = vec![0u8; 64];
    let view = fake_hull_view(hull_lo, &mut cards);
    let view_addr = (&*view as *const FakeHullView) as usize;
    let map = cards.as_ptr() as usize;
    let biased = ir_biased_card_base(map, hull_lo, shift);
    assert_eq!(biased.wrapping_add(hull_lo >> shift), map);
    assert_eq!(
        biased.wrapping_add((hull_lo + (5 << shift) + 40) >> shift),
        map + 5
    );

    let emit = |mask: u8| {
        let mut lo = bare_lowerer();
        lo.ref_store_post_skip_mask = Some(mask);
        let (mut to_helper, mut done) = (Vec::new(), Vec::new());
        let p0 = lo.buf.pos();
        assert!(lo.emit_ir_whole_heap_card_mark_sib_fast(
            view_addr,
            shift,
            None,
            &mut to_helper,
            &mut done,
            true,
        ));
        (
            lo.buf.as_slice()[p0..lo.buf.pos()].to_vec(),
            to_helper.len(),
        )
    };

    // With GC_FLAG_OLD_GEN, `TEST byte [RAX + flags], mask ; JZ` (10 bytes) comes first;
    // `TEST RDX ; JZ` is deferred to the clean-card edge after the biased card check.
    let (b, helper_edges) = emit(cratonvm_types::GC_FLAG_OLD_GEN);
    let mut want = vec![0x49, 0x89, 0xC2, 0x49, 0xC1, 0xEA, shift, 0x49, 0xBB];
    want.extend_from_slice(&(biased as u64).to_le_bytes());
    want.extend_from_slice(&[
        0x43,
        0x80,
        0x3C,
        0x13,
        crate::x64::CARD_DIRTY_BYTE,
        0x0F,
        0x84,
    ]);
    assert_eq!(&b[10..10 + want.len()], want.as_slice());
    assert_eq!(
        helper_edges, 0,
        "no hull miss edge, so no write_barrier call"
    );

    let (b, _) = emit(0x04);
    let mut want = vec![0x49, 0x89, 0xC2, 0x49, 0xC1, 0xEA, shift, 0x49, 0xBB];
    want.extend_from_slice(&((hull_lo >> shift) as u64).to_le_bytes());
    want.extend_from_slice(&[0x4D, 0x29, 0xDA, 0x49, 0x81, 0xFA]);
    assert_eq!(
        &b[19..19 + want.len()],
        want.as_slice(),
        "another skip mask keeps SUB + the hull compare"
    );
    drop(view);
}

/// w7: the biased card mark, executed: a non-null store into an old holder
/// dirties exactly the holder's card through `[biased + (holder >> 9)]`; a
/// null value or a young holder leaves the map alone.
#[cfg(target_arch = "x86_64")]
#[test]
fn whole_heap_biased_card_mark_executes_against_a_fake_hull() {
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
    let view = fake_hull_view(hull_lo, &mut cards);
    let view_addr = (&*view as *const FakeHullView) as usize;

    let mut lo = bare_lowerer();
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    let start = lo.buf.pos();
    #[cfg(windows)]
    lo.buf.emit(&[0x48, 0x89, 0xC8]); // MOV RAX, RCX (RDX is the value already)
    #[cfg(not(windows))]
    lo.buf.emit(&[0x48, 0x89, 0xF8, 0x48, 0x89, 0xF2]); // MOV RAX, RDI ; MOV RDX, RSI
    let (mut to_helper, mut done) = (Vec::new(), Vec::new());
    assert!(lo.emit_ir_whole_heap_card_mark_sib_fast(
        view_addr,
        shift as u8,
        None,
        &mut to_helper,
        &mut done,
        true,
    ));
    assert!(to_helper.is_empty());
    for p in done {
        lo.patch_rel32_to_here(p);
    }
    lo.buf.emit(&[0xC3]); // RET
    assert!(!lo.buf.overflowed());
    lo.buf.finalize();
    // SAFETY: a complete `extern "C" fn(u64, u64)` that reads the holder's
    // flags byte and one byte of `cards`, writes that byte, and clobbers only
    // RAX, RDX, R10, R11 (caller-saved on both ABIs).
    let f = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn(u64, u64)>(lo.buf.as_ptr().add(start))
    };
    let mark = |h: usize, v: u64, cards: &mut Vec<u8>| {
        cards.iter_mut().for_each(|c| *c = clean);
        f(h as u64, v);
        cards.iter().position(|&c| c != clean)
    };
    assert_eq!(mark(holder, 0, &mut cards), None, "null value: no card");
    assert_eq!(
        mark(holder, 0x1234, &mut cards),
        Some(8),
        "old holder: its card"
    );
    assert_eq!(cards[8], dirty);
    assert_eq!(cards.iter().filter(|&&c| c == dirty).count(), 1);
    obj.0[cratonvm_types::GC_FLAGS_BYTE_OFFSET] = 0;
    assert_eq!(
        mark(holder, 0x1234, &mut cards),
        None,
        "young holder: no card"
    );
    drop(view);
}

#[test]
fn exact_class_if_branch_to_miss_lowers_cha_leaf_phi_and_proven_cases() {
    // 1. `if ((x instanceof Leaf) == 0)` (`invert = true`) where `miss_block` carries a
    //    Phi copy: Case B patches `miss` Jccs to the `miss` trampoline and jumps to `hit`.
    let (leaf_ptr, leaf_len) =
        crate::intern_typecheck_target_with_finality("w3/IfChaLeaf", Some(611), false);
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], Some(0));
    let c20 = g.add(Op::Const(20), IrType::Int, vec![], Some(0));
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: leaf_ptr as usize,
            name_len: leaf_len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem, obj],
        Some(1),
    );
    let cmp_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![inst, zero], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp_eq0], Some(4));
    // Invert = true (`Cmp::Eq(_, 0)`): Proj(0) is MISS, Proj(1) is HIT.
    let miss_c = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(7));
    let hit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(10));
    let miss_merge = g.add(Op::Merge, IrType::Control, vec![miss_c], Some(12));
    let phi = g.add(Op::Phi, IrType::Int, vec![miss_merge, c10], Some(12));
    let join = g.add(Op::Merge, IrType::Control, vec![miss_merge, hit_c], Some(15));
    let jphi = g.add(Op::Phi, IrType::Int, vec![join, phi, c20], Some(15));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, jphi], Some(16));
    g.cha_leaf_classes.insert(611);

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 8192);
    lo.fused_cmp = vec![false; g_leak.nodes.len()];
    lo.fused_cmp[inst as usize] = true;
    lo.fused_cmp[cmp_eq0 as usize] = true;
    lo.block_offsets = vec![0; sched.blocks.len()];
    let if_blk = sched.node_to_block[iff as usize];
    lo.cur_lower_block = if_blk;
    lo.lower_terminator(iff, if_blk);
    assert!(!lo.buf.overflowed());
    assert!(lo.typecheck_branch_pending.is_none());
    assert!(
        lo.buf.pos() > 0,
        "non-proven CHA-leaf check emits direct miss Jccs + hit JMP"
    );

    // 2. `ExactClassIs` with proven non-null + proven exact class emits zero checks.
    let mut g2 = Graph::empty(8);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    g2.entry = s2;
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let i2 = g2.add(Op::Param(0), IrType::Int, vec![s2], Some(0));
    let slot = 0x2238_0000usize;
    let arr = g2.add(Op::IndyRootRef { slot_addr: slot }, IrType::Ref, vec![], Some(0));
    g2.const_ref_meta.insert(
        slot,
        crate::ir::ConstRefMeta {
            exact_class_id: Some(612),
            non_null: true,
            ..Default::default()
        },
    );
    g2.exact_array_components.insert(612, 613);
    g2.final_classes.insert(613);
    let elem = g2.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c2, m2, arr, i2],
        Some(1),
    );
    let ec = g2.add(
        Op::ExactClassIs { class_id: 613 },
        IrType::Int,
        vec![elem],
        Some(2),
    );
    let iff2 = g2.add(Op::If, IrType::Control, vec![c2, ec], Some(2));
    let t2 = g2.add(Op::Proj(0), IrType::Control, vec![iff2], Some(3));
    let f2 = g2.add(Op::Proj(1), IrType::Control, vec![iff2], Some(4));
    let k1 = g2.add(Op::Const(1), IrType::Int, vec![], Some(3));
    let k2 = g2.add(Op::Const(2), IrType::Int, vec![], Some(4));
    let mrg2 = g2.add(Op::Merge, IrType::Control, vec![t2, f2], Some(5));
    let p2 = g2.add(Op::Phi, IrType::Int, vec![mrg2, k1, k2], Some(5));
    g2.exit = g2.add(Op::Return, IrType::Void, vec![mrg2, p2], Some(6));

    let g2_leak: &'static Graph = Box::leak(Box::new(g2));
    let sched2: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g2_leak)));
    let plan2: &'static SlotPlan = Box::leak(Box::new(plan_slots(g2_leak, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2_leak, sched2, plan2, 8192);
    lo2.fused_cmp = vec![false; g2_leak.nodes.len()];
    lo2.fused_cmp[ec as usize] = true;
    lo2.block_offsets = vec![0; sched2.blocks.len()];
    let if_blk2 = sched2.node_to_block[iff2 as usize];
    lo2.cur_lower_block = if_blk2;
    lo2.note_receiver_non_null(elem);
    let before = lo2.buf.pos();
    lo2.lower_terminator(iff2, if_blk2);
    let emitted = &lo2.buf.as_slice()[before..];
    // Zero `TEST reg, reg` / `CMP` / `Jcc` checks emitted; only hit-edge JMP (or fall-through).
    assert!(
        emitted.len() <= 5,
        "proven non-null exact class should emit no check insns, got {} bytes",
        emitted.len()
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn whole_heap_clean_card_mark_computes_element_r10_once_and_executes() {
    #[repr(C, align(64))]
    struct Arr([u8; 128]);
    let shift = cratonvm_types::CARD_SHIFT as u8;
    let dirty = crate::x64::CARD_DIRTY_BYTE;
    let clean = dirty ^ 0xFF;
    let mut arr = Box::new(Arr([0; 128]));
    arr.0[cratonvm_types::GC_FLAGS_BYTE_OFFSET] = cratonvm_types::GC_FLAG_OLD_GEN;
    let base = arr.0.as_ptr() as usize;
    let hull_lo = ((base >> shift) << shift) - (8 << shift);
    let mut cards = vec![clean; 128];
    let mut summary = vec![clean; 4];
    let mut view = fake_hull_view(hull_lo, &mut cards);
    view.0[32 / 8] |= 2; // CARD_VIEW_FLAG_SUMMARY
    view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_SUMMARY_NEG
    let view_addr = (&*view as *const FakeHullView) as usize;

    let mut lo = bare_lowerer();
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    let start = lo.buf.pos();
    // Test harness: fn(arr, val, index) -> void; map to RAX=arr, RDX=val, RCX=index.
    #[cfg(windows)]
    lo.buf
        .emit(&[0x48, 0x89, 0xC8, 0x4C, 0x89, 0xC1]); // MOV RAX, RCX ; MOV RCX, R8
    #[cfg(not(windows))]
    lo.buf
        .emit(&[0x48, 0x89, 0xF8, 0x48, 0x89, 0xD1, 0x48, 0x89, 0xF2]); // MOV RAX, RDI ; MOV RCX, RDX ; MOV RDX, RSI
    let (mut to_helper, mut done) = (Vec::new(), Vec::new());
    let mark_start = lo.buf.pos();
    lo.emit_ir_whole_heap_card_mark(view_addr, shift, Some(0x10), &mut to_helper, &mut done, false);
    let emitted = lo.buf.as_slice()[mark_start..lo.buf.pos()].to_vec();
    assert_eq!(
        emitted.windows(5).filter(|w| *w == [0x4C, 0x8D, 0x54, 0xC8, 0x10]).count(),
        1,
        "LEA R10, [RAX + RCX*8 + 0x10] must be emitted once, not three times"
    );
    assert!(to_helper.is_empty());
    for p in done {
        lo.patch_rel32_to_here(p);
    }
    lo.bind_deferred_card_tails_to_here();
    lo.buf.emit(&[0xC3]);
    lo.emit_deferred_card_tails();
    assert!(!lo.buf.overflowed());
    lo.buf.finalize();

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let f = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn(u64, u64, u64)>(lo.buf.as_ptr().add(start))
    };
    f(base as u64, 0, 2);
    assert!(cards.iter().all(|&b| b == clean), "null value must not dirty");
    f(base as u64, 0x1234, 2);
    let expected_card = ((base + 0x10 + 2 * 8) - hull_lo) >> shift;
    assert_eq!(cards[expected_card], dirty);
    assert_eq!(summary[expected_card >> IR_CARD_SUMMARY_SHIFT], dirty);
}

#[test]
fn aastore_covariance_known_safe_accepts_object_class_id_zero() {
    let _scope = crate::enter_ir_collection_layouts_scope(Some(crate::IrCollectionLayouts {
        vm_ctx: 0x1111,
        array_list: None,
        hash_map: None,
        object_array_class_id: 77,
        object_class_id: Some(0),
        integer_array_class_id: 0,
    }));
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let len = g.add(Op::Const(4), IrType::Int, vec![], Some(0));
    let obj_arr = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len],
        Some(1),
    );
    let root_obj_arr = g.add(
        Op::IndyRootRef {
            slot_addr: 0xABCD_0000,
        },
        IrType::Ref,
        vec![],
        Some(2),
    );
    g.const_ref_meta.insert(
        0xABCD_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(77),
            prim_array_tag: None,
            array_length: Some(4),
            static_field: None,
        },
    );
    let val = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    assert!(aastore_covariance_known_safe(&g, obj_arr, val));
    assert!(aastore_covariance_known_safe(&g, root_obj_arr, val));
}

#[test]
fn ref_field_load_known_byte_array_accepts_indy_root_and_load_static_strings() {
    const STR_CID: u32 = 42;
    let layout = crate::tests::synthetic_string_layout(STR_CID);
    let mut g = Graph::empty(0);
    g.string_layout = Some(layout);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let idx = g.add(
        Op::Const(layout.value_field_index as i64),
        IrType::Int,
        vec![],
        Some(0),
    );

    let root_str = g.add(
        Op::IndyRootRef {
            slot_addr: 0xDEAD_1000,
        },
        IrType::Ref,
        vec![],
        Some(1),
    );
    g.const_ref_meta.insert(
        0xDEAD_1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(STR_CID),
            prim_array_tag: None,
            array_length: None,
            static_field: None,
        },
    );
    let load_root_val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, root_str, idx],
        Some(2),
    );
    g.field_rows.insert(
        load_root_val,
        (layout.value_compact_offset as u32, true, b'['),
    );

    let static_str = g.add(
        Op::LoadStatic {
            class_id: 99,
            field_index: 3,
            type_tag: b'L',
            is_volatile: false,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(3),
    );
    g.const_ref_meta.insert(
        0xDEAD_2000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(STR_CID),
            prim_array_tag: None,
            array_length: None,
            static_field: Some((99, 3)),
        },
    );
    let load_static_val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, load_root_val, static_str, idx],
        Some(4),
    );
    g.field_rows.insert(
        load_static_val,
        (layout.value_compact_offset as u32, true, b'['),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load_static_val], Some(5));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);

    assert!(lo.array_known_non_boolean(load_root_val));
    assert!(lo.array_known_non_boolean(load_static_val));
}

#[test]
fn instanceof_exact_class_id_accepts_cha_leaf_and_unbox_speculates_compact() {
    let (name_ptr, name_len) = crate::intern_typecheck_target("app/Leaf", Some(77));
    let op = Op::InstanceOf {
        name_ptr: name_ptr as usize,
        name_len,
        seen_cell: 0,
        header_only: false,
    };

    let build_unbox_case = |withdrawn: bool| {
        let mut g = Graph::empty(0);
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
        let unbox = g.add(
            Op::Unbox {
                op: crate::ir::UnboxOp::IntValue,
                class_id: 77,
            },
            IrType::Int,
            vec![ctrl, mem, recv],
            Some(5),
        );
        let ret = g.add(Op::Return, IrType::Void, vec![ctrl, unbox], Some(8));
        g.entry = start;
        g.exit = ret;
        g.push_safepoint(SafepointSnapshot::new(5, vec![recv], vec![], vec![]));
        let mut w = std::collections::HashSet::new();
        if withdrawn {
            w.insert(5);
        }
        g.proven_compact_withdrawn_pcs = Some(w);
        let g_leak = Box::leak(Box::new(g));
        let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
        let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
        let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
        lo.proven_fields_on = true;
        lo.cha_leaf_classes.insert(77);
        assert_eq!(Lowerer::final_instanceof_class_id(&op), None);
        assert_eq!(lo.instanceof_exact_class_id(&op), Some(77));

        let blk = schedule.node_to_block[unbox as usize];
        lo.cur_lower_block = blk;
        lo.cur_def = Some(unbox);
        lo.cur_bci = 5;
        lo.cur_node_pc = Some(5);
        lo.alloc_slot(recv);
        let node_copy = g_leak.nodes[unbox as usize].clone();
        let p0 = lo.buf.pos();
        lo.emit_unbox_delta_and_field_access(
            &node_copy,
            crate::ir::UnboxOp::IntValue,
            recv,
            77,
            8,
            16,
            5,
            true,
        );
        (
            lo.buf.pos() - p0,
            lo.compact_proven.contains(&(recv, blk)),
            lo.deopt_boxes
                .iter()
                .any(|p| p.bci == 5 && p.reason == DeoptReason::SpeculationFailed),
            lo.deferred_unbox_legacy_tails.len(),
        )
    };

    let (spec_len, spec_proven, spec_deopt, spec_deferred) = build_unbox_case(false);
    let (full_len, full_proven, full_deopt, full_deferred) = build_unbox_case(true);
    assert!(spec_proven);
    assert!(spec_deopt);
    assert_eq!(spec_deferred, 0);
    assert!(!full_proven);
    assert!(!full_deopt);
    assert_eq!(full_deferred, 1);
    assert!(
        spec_len <= full_len,
        "compact-speculating unbox ({spec_len}B) must be no larger than deferred dual-layout hot arm ({full_len}B)"
    );
}

#[test]
fn proven_field_receiver_and_zgc_unarmed_cse_reduce_per_hop_work() {
    let (g_leak, p_in, _p_phi, _load_next) = empty_loop_field_graph();
    g_leak.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    let n1 = g_leak.nodes.len();
    lo.reg_alloc_on = true;
    lo.gp_reg_of.resize(n1, None);
    lo.gp_reg_live.resize(n1, false);
    lo.gp_reg_of[p_in as usize] = Some(RDX);
    lo.mark_gp_reg_live(p_in);
    assert_eq!(lo.bind_proven_field_receiver(IrType::Ref, p_in, None), RDX);

    // `reference_result_gpr` admits `home_dropped` / `lazy_ref_home` nodes.
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let ld0 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![ctrl, mem, recv, off], Some(4));
    let ld1 = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![ctrl, ld0, ld0, off], Some(8));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ld1], Some(12));
    g.push_safepoint(SafepointSnapshot::new(4, vec![recv], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(8, vec![ld0], vec![], vec![]));
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());

    let g2 = Box::leak(Box::new(g));
    let sched2 = Box::leak(Box::new(crate::ir_schedule::schedule(g2)));
    let plan2 = Box::leak(Box::new(plan_slots(g2, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2, sched2, plan2, 16384);
    let n2 = g2.nodes.len();
    lo2.proven_fields_on = true;
    lo2.reg_alloc_on = true;
    lo2.ref_residency_on = true;
    lo2.publish_at_def_on = true;
    lo2.zgc_fused_gate = Some(0x2000);
    unsafe extern "C" fn fake_getfield(_vm: i64, _obj: i64, _idx: i64) -> i64 { 0 }
    lo2.getfield = fake_getfield as *const () as usize;
    let blk = sched2.node_to_block[ld0 as usize];
    lo2.cur_lower_block = blk;

    lo2.gp_reg_of.resize(n2, None);
    lo2.gp_reg_live.resize(n2, false);
    lo2.home_dropped.resize(n2, false);
    lo2.home_dropped[ld0 as usize] = true;
    lo2.lazy_ref_home = vec![false; n2];
    lo2.lazy_ref_home[ld0 as usize] = true;
    lo2.defined_nodes.resize(n2, false);
    lo2.defined_nodes[recv as usize] = true;
    lo2.gp_reg_of[ld0 as usize] = Some(12);
    let _r_slot = lo2.alloc_slot(recv);
    let s0 = lo2.alloc_slot(ld0);
    lo2.cur_def = Some(ld0);
    assert_eq!(lo2.reference_result_gpr(s0), Some(12));

    // ZGC unarmed CSE across two consecutive ref loads in the same safepoint-free block.
    lo2.compact_proven.push((recv, blk));
    lo2.compact_proven.push((ld0, blk));
    lo2.layout_proven.push((NO_NODE, blk));
    let p_first = lo2.buf.pos();
    lo2.cur_def = Some(ld0);
    lo2.cur_bci = 4;
    lo2.cur_node_pc = Some(4);
    lo2.emit_proven_receiver_getfield(
        ProvenReceiverMode::Proven,
        4,
        IrType::Ref,
        recv,
        0,
        s0,
        b'L',
        16,
        false,
        None,
    );
    let first_bytes = lo2.buf.pos() - p_first;
    assert!(lo2.block_cse_zgc_unarmed_checked());
    lo2.defined_nodes[ld0 as usize] = true;
    lo2.mark_gp_reg_live(ld0);

    let s1 = lo2.alloc_slot(ld1);
    let p_second = lo2.buf.pos();
    lo2.cur_def = Some(ld1);
    lo2.cur_bci = 8;
    lo2.cur_node_pc = Some(8);
    lo2.emit_proven_receiver_getfield(
        ProvenReceiverMode::Proven,
        8,
        IrType::Ref,
        ld0,
        0,
        s1,
        b'L',
        16,
        false,
        None,
    );
    let second_bytes = lo2.buf.pos() - p_second;
    assert!(
        second_bytes < first_bytes,
        "second ZGC ref load ({second_bytes}B) must skip ZGC_READ_BARRIER_ARMED check ({first_bytes}B)"
    );
}

#[test]
fn const_array_bounds_proven_and_fused_index_and_with_carried_add() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let i = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![i, one], Some(2));
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], Some(3));
    let and63 = g.add(Op::And, IrType::Int, vec![add, mask63], Some(4));
    let mask64 = g.add(Op::Const(64), IrType::Int, vec![], Some(4));
    let and64 = g.add(Op::And, IrType::Int, vec![add, mask64], Some(4));
    let arr = g.add(Op::Const(0xDEAD_0000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    // Unrolled pc-less load masked to [0, 64) and an out-of-range masked load.
    let al_ok = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![ctrl, mem, arr, and63], None);
    let al_bad = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![ctrl, al_ok, arr, and64], None);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, al_bad], Some(10));

    assert!(const_array_bounds_proven(&g, &g.nodes[al_ok as usize]));
    assert!(const_array_load_cannot_deopt(&g, &g.nodes[al_ok as usize]));
    assert!(node_cannot_deopt(&g, &g.nodes[al_ok as usize]));
    assert!(!const_array_bounds_proven(&g, &g.nodes[al_bad as usize]));

    // `plan_fused_index_ands` fuses `(i + 1) & 63` even when `carry_of[add]`
    // targeted `and63`, clearing `carry_of[add]` and restoring `home_dropped[add]`.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let p2 = g2.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let k1 = g2.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let add2 = g2.add(Op::Add, IrType::Int, vec![p2, k1], Some(2));
    let k63 = g2.add(Op::Const(63), IrType::Int, vec![], Some(3));
    let and2 = g2.add(Op::And, IrType::Int, vec![add2, k63], Some(4));
    let arr2 = g2.add(Op::Const(0xDEAD_1000), IrType::Ref, vec![], Some(0));
    g2.const_ref_meta.insert(
        0xDEAD_1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let al2 = g2.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![c2, m2, arr2, and2], None);
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, al2], Some(10));

    let g_leak = Box::leak(Box::new(g2));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let n = g_leak.nodes.len();
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[add2 as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_of[add2 as usize] = Some((RAX, and2));
    lo.carry_deferred = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.plan_fused_index_ands();

    assert_eq!(lo.fused_index_and[and2 as usize], Some((add2, 63)));
    assert_eq!(lo.fused_index_add[add2 as usize], Some((p2, 1)));
    assert_eq!(lo.carry_of[add2 as usize], None);
    assert!(lo.home_dropped[add2 as usize]);
    assert!(lo.home_dropped[and2 as usize]);

    // When the carried Add is not `Add(base, imm32)`, `plan_fused_index_ands`
    // keeps `fused_index_add == None` and retargets `carry_of[add]` directly to `al3`,
    // preserving `home_dropped[add]`.
    let mut g3 = Graph::empty(0);
    let s3 = g3.add(Op::Start, IrType::Control, vec![], Some(0));
    let c3 = g3.add(Op::Proj(0), IrType::Control, vec![s3], Some(0));
    let m3 = g3.add(Op::Proj(1), IrType::Memory, vec![s3], Some(0));
    let p2_3 = g3.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let p3_3 = g3.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let add3 = g3.add(Op::Add, IrType::Int, vec![p2_3, p3_3], Some(2));
    let k63_3 = g3.add(Op::Const(63), IrType::Int, vec![], Some(3));
    let and3 = g3.add(Op::And, IrType::Int, vec![add3, k63_3], Some(4));
    let arr3 = g3.add(Op::Const(0xDEAD_1000), IrType::Ref, vec![], Some(0));
    g3.const_ref_meta.insert(
        0xDEAD_1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let al3 = g3.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![c3, m3, arr3, and3],
        None,
    );
    g3.entry = s3;
    g3.exit = g3.add(Op::Return, IrType::Void, vec![c3, al3], Some(10));

    let g3_leak = Box::leak(Box::new(g3));
    let sched3 = Box::leak(Box::new(crate::ir_schedule::schedule(g3_leak)));
    let plan3 = Box::leak(Box::new(plan_slots(g3_leak, sched3, None)));
    let mut lo3 = super::tests::lowerer_over(g3_leak, sched3, plan3, 16384);
    let n3 = g3_leak.nodes.len();
    lo3.elide_unnamed_homes_on = true;
    lo3.use_count = vec![1; n3];
    lo3.deopt_named_reachable = vec![false; n3];
    lo3.home_dropped = vec![false; n3];
    lo3.home_dropped[add3 as usize] = true;
    lo3.carry_of = vec![None; n3];
    lo3.carry_of[add3 as usize] = Some((RAX, and3));
    lo3.carry_deferred = vec![false; n3];
    lo3.test_and_remat = vec![false; n3];
    lo3.fused_test_and = vec![false; n3];
    lo3.plan_fused_index_ands();

    assert_eq!(lo3.fused_index_and[and3 as usize], Some((add3, 63)));
    assert_eq!(lo3.fused_index_add[add3 as usize], None);
    assert_eq!(lo3.carry_of[add3 as usize], Some((RAX, al3)));
    assert!(lo3.home_dropped[add3 as usize]);
    assert!(lo3.home_dropped[and3 as usize]);
}

#[test]
fn non_null_ref_const_residency_and_gc_free_load_preservation() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj_const = g.add(Op::Const(0x1234_5000), IrType::Ref, vec![], Some(0));
    let null_const = g.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let off = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let ld0 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![ctrl, mem, obj_const, off], Some(2));
    let ld1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![ctrl, ld0, obj_const, off], Some(4));
    let cmp_null = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![obj_const, null_const], Some(6));
    let sum = g.add(Op::Add, IrType::Int, vec![ld1, cmp_null], Some(8));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let res = plan_register_residency(g_leak, sched, plan)
        .expect("residency planning succeeds")
        .expect("residency enabled");
    assert!(
        res.gp_reg_of[obj_const as usize].is_some(),
        "non-null Ref Op::Const with multiple reads must receive GPR residency"
    );
    assert_eq!(
        res.gp_reg_of[null_const as usize], None,
        "null Ref Op::Const(0) must stay unallocated (xor zero)"
    );

    // Non-helper `Op::ArrayLoad(MemKind::Int)` is classified GC-free by both
    // `ref_node_never_runs_gc` and `last_node_gc_free`, so `lower_block` keeps
    // `live_ref`'s callee-saved GPR live.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let live_ref = g2.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let arr = g2.add(Op::Const(0xDEAD_2000), IrType::Ref, vec![], Some(0));
    g2.const_ref_meta.insert(
        0xDEAD_2000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(8),
            static_field: None,
        },
    );
    let idx = g2.add(Op::Const(2), IrType::Int, vec![], Some(0));
    let al = g2.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![c2, m2, arr, idx], Some(4));
    let cmp_keep = g2.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![live_ref, arr], Some(6));
    let sum2 = g2.add(Op::Add, IrType::Int, vec![al, cmp_keep], Some(7));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, sum2], Some(8));

    let g2_leak = Box::leak(Box::new(g2));
    let sched2 = Box::leak(Box::new(crate::ir_schedule::schedule(g2_leak)));
    let plan2 = Box::leak(Box::new(plan_slots(g2_leak, sched2, None)));
    const RBX: u8 = 3;
    let mut lo = super::tests::lowerer_over(g2_leak, sched2, plan2, 16384);
    let n2 = g2_leak.nodes.len();
    lo.reg_alloc_on = true;
    lo.ref_residency_on = true;
    lo.publish_at_def_on = true;
    lo.gp_reg_of.resize(n2, None);
    lo.gp_reg_live.resize(n2, false);
    lo.gp_reg_of[live_ref as usize] = Some(RBX);
    lo.gp_reg_live[live_ref as usize] = true;
    lo.gp_reg_owner[RBX as usize] = Some(live_ref);
    lo.defined_nodes[live_ref as usize] = true;
    let blk = sched2.node_to_block[al as usize];
    assert!(lo.ref_node_never_runs_gc(al));
    lo.lower_block(blk);
    assert!(
        lo.gp_reg_live[live_ref as usize],
        "GC-free Op::ArrayLoad must preserve live Ref GPR residency"
    );
}

#[test]
fn plan_fused_i2l_adds_and_dead_add_remat_skip_trap_free_snapshots() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let acc = g.add(Op::Param(0), IrType::Long, vec![], Some(0));
    let i = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let x = g.add(Op::Add, IrType::Int, vec![i, one], Some(2));
    let i2l = g.add(Op::I2L, IrType::Long, vec![x], Some(4));
    let sum = g.add(Op::Add, IrType::Long, vec![acc, i2l], Some(6));
    let dead_inc = g.add(Op::Add, IrType::Int, vec![i, one], Some(8));
    let arr = g.add(Op::Const(0xDEAD_3000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_3000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(8),
            static_field: None,
        },
    );
    let idx = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let trap_free_load = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![ctrl, mem, arr, idx], Some(12));
    g.push_safepoint(SafepointSnapshot::new(12, vec![dead_inc], vec![], vec![]));
    let ret_val = g.add(Op::I2L, IrType::Long, vec![trap_free_load], Some(14));
    let total = g.add(Op::Add, IrType::Long, vec![sum, ret_val], Some(16));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, total], Some(20));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.use_count[dead_inc as usize] = 0;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[i2l as usize] = true;
    lo.deopt_named[dead_inc as usize] = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[x as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_of[x as usize] = Some((RAX, i2l));
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];

    lo.plan_fused_i2l_adds();
    assert!(lo.fused_i2l[i2l as usize]);
    assert_eq!(lo.carry_of[x as usize], None);
    assert!(!lo.home_dropped[x as usize]);

    lo.plan_dead_add_pad_remats(&std::collections::HashSet::new());
    assert!(
        lo.test_and_remat[dead_inc as usize],
        "dead Add named only by a trap-free snapshot must drop emission via test_and_remat"
    );
}

#[test]
fn entry_epoch_guard_runs_after_param_prefix_and_guard_shares_one_deopt_pad() {
    let (g_leak, p_in, _p_phi, _load_next) = empty_loop_field_graph();
    let unalloc = g_leak.add(Op::Add, IrType::Int, vec![p_in, p_in], Some(0));
    g_leak.safepoints.clear();
    g_leak.push_safepoint(SafepointSnapshot::new(0, vec![p_in, unalloc], vec![], vec![]));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;
    lo.home_dropped.resize(g_leak.nodes.len(), false);
    lo.home_dropped[unalloc as usize] = true;

    // When block 0's safepoint names an unallocated non-Param value,
    // `flat_site_frame_located(0)` refuses and no entry guard is emitted.
    lo.emit_entry_layout_epoch_guard_if_needed();
    assert!(lo.layout_proven.is_empty());

    // On a fresh entry graph, `lower_block(0)` defines `Param(0)` during its
    // param/const prefix and emits the entry layout-epoch guard.
    let (g_fresh, p_fresh, _, _) = empty_loop_field_graph();
    let sched_fresh = Box::leak(Box::new(crate::ir_schedule::schedule(g_fresh)));
    let plan_fresh = Box::leak(Box::new(plan_slots(g_fresh, sched_fresh, None)));
    let mut lo_entry = super::tests::lowerer_over(g_fresh, sched_fresh, plan_fresh, 16384);
    lo_entry.layout_guard_deopt_on = true;
    lo_entry.proven_scope_on = true;
    lo_entry.proven_preheader_on = true;
    lo_entry.lower_block(0);
    assert!(lo_entry.defined_nodes[p_fresh as usize]);
    assert!(
        lo_entry.layout_proven.contains(&(NO_NODE, 0)),
        "lower_block(0) must define params and emit the entry layout_epoch guard"
    );

    // Fused `Guard(ExactClassIs)` emits one shared `deopt_pads` entry and records
    // early null/kind-tag failure jumps in `shared_deopt_pad_patches`.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let recv = g2.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let cls = g2.add(Op::ExactClassIs { class_id: 77 }, IrType::Int, vec![recv], Some(4));
    let guard = g2.add(Op::Guard { bci: 4 }, IrType::Void, vec![c2, cls], Some(4));
    g2.push_safepoint(SafepointSnapshot::new(4, vec![recv], vec![], vec![]));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![guard], Some(8));

    let g2_leak = Box::leak(Box::new(g2));
    let sched2 = Box::leak(Box::new(crate::ir_schedule::schedule(g2_leak)));
    let plan2 = Box::leak(Box::new(plan_slots(g2_leak, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2_leak, sched2, plan2, 16384);
    lo2.prepare_fusion_tables();
    assert!(lo2.fused_cmp[cls as usize]);
    let blk2 = sched2.node_to_block[guard as usize];
    lo2.lower_block(blk2);
    assert_eq!(lo2.deopt_pads.len(), 1);
    assert_eq!(lo2.shared_deopt_pad_patches.len(), 2);
}

#[test]
fn plan_fused_i2l_adds_rejects_clobbered_slot_color_and_gpr() {
    // Reproduce [x15 -> cand15, x14 (same slot color) -> cand14 -> sum14 -> sum15]:
    // fusing cand15 into sum15 would read x15's overwritten slot/GPR after x14 defines.
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let p_a = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let p_b = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let acc0 = g.add(Op::Param(2), IrType::Long, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let x15 = g.add(Op::Add, IrType::Int, vec![p_a, c1], Some(1));
    let cand15 = g.add(Op::I2L, IrType::Long, vec![x15], Some(2));
    let x14 = g.add(Op::Add, IrType::Int, vec![p_b, c1], Some(3));
    let cand14 = g.add(Op::I2L, IrType::Long, vec![x14], Some(4));
    let sum14 = g.add(Op::Add, IrType::Long, vec![acc0, cand14], Some(5));
    let sum15 = g.add(Op::Add, IrType::Long, vec![sum14, cand15], Some(6));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum15], Some(7));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    // Pin exact node order inside block 0: [x15, cand15, x14, cand14, sum14, sum15].
    sched.blocks[0].nodes = vec![x15, cand15, x14, cand14, sum14, sum15];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    let n = g_leak.nodes.len();
    if plan.node_color.len() < n {
        plan.node_color.resize(n, None);
    }
    // Share slot color between x15 and x14 (disjoint in natural I2L lifetimes).
    let shared_color = plan.node_color[x15 as usize].unwrap_or(99);
    plan.node_color[x15 as usize] = Some(shared_color);
    plan.node_color[x14 as usize] = Some(shared_color);
    let plan_leak = Box::leak(Box::new(plan));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.elide_reach = vec![false; n];
    lo.elide_held = vec![false; n];
    lo.elide_excluded = vec![false; n];

    lo.plan_fused_i2l_adds();
    assert!(
        lo.fused_i2l[cand14 as usize],
        "cand14 -> sum14 has no intervening clobber and must still fuse"
    );
    assert!(
        !lo.fused_i2l[cand15 as usize],
        "cand15 -> sum15 must reject fusion when x14 shares x15's slot color"
    );

    // Disjoint slot color + shared GPR must also reject fusion.
    let mut plan_gpr = plan_slots(g_leak, sched_leak, None);
    if plan_gpr.node_color.len() < n {
        plan_gpr.node_color.resize(n, None);
    }
    plan_gpr.node_color[x15 as usize] = Some(701);
    plan_gpr.node_color[x14 as usize] = Some(702);
    let plan_gpr_leak = Box::leak(Box::new(plan_gpr));
    let mut lo_gpr = super::tests::lowerer_over(g_leak, sched_leak, plan_gpr_leak, 16384);
    lo_gpr.use_count = vec![1; n];
    lo_gpr.deopt_named = vec![false; n];
    lo_gpr.deopt_named_reachable = vec![false; n];
    lo_gpr.home_dropped = vec![false; n];
    lo_gpr.carry_of = vec![None; n];
    lo_gpr.carry_deferred = vec![false; n];
    lo_gpr.ls_managed = vec![false; n];
    const RBX: u8 = 3;
    const R12: u8 = 12;
    lo_gpr.gp_reg_of = vec![None; n];
    lo_gpr.gp_reg_of[x15 as usize] = Some(RBX);
    lo_gpr.gp_reg_of[x14 as usize] = Some(RBX);
    lo_gpr.test_and_remat = vec![false; n];
    lo_gpr.fused_test_and = vec![false; n];
    lo_gpr.elide_reach = vec![false; n];
    lo_gpr.elide_held = vec![false; n];
    lo_gpr.elide_excluded = vec![false; n];

    lo_gpr.plan_fused_i2l_adds();
    assert!(lo_gpr.fused_i2l[cand14 as usize]);
    assert!(
        !lo_gpr.fused_i2l[cand15 as usize],
        "cand15 -> sum15 must reject fusion when x14 shares x15's assigned GPR"
    );

    // Disjoint slot colors and disjoint GPRs allow both fusions.
    lo_gpr.gp_reg_of[x14 as usize] = Some(R12);
    lo_gpr.plan_fused_i2l_adds();
    assert!(lo_gpr.fused_i2l[cand14 as usize]);
    assert!(
        lo_gpr.fused_i2l[cand15 as usize],
        "disjoint colors and GPRs must allow safe cand15 -> sum15 fusion"
    );
}

#[test]
fn char_at_movzx_and_fused_i2l_add_looks_through_elided_byte_mask_and() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let acc = g.add(Op::Param(2), IrType::Long, vec![], Some(0));
    let ff = g.add(Op::Const(0xFF), IrType::Int, vec![], Some(0));
    let raw = g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![ctrl, mem, arr, idx], Some(4));
    let masked = g.add(Op::And, IrType::Int, vec![raw, ff], Some(8));
    let wid = g.add(Op::I2L, IrType::Long, vec![masked], Some(10));
    let sum = g.add(Op::Add, IrType::Long, vec![acc, wid], Some(12));
    // Trap-free copy snapshot at bci 14: makes deopt_named=true, deopt_named_reachable=false.
    g.push_safepoint(SafepointSnapshot::new(14, vec![raw, masked, wid], vec![], vec![]));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(14));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![ff, raw, masked, wid, sum];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.use_count[ff as usize] = 1;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[raw as usize] = true;
    lo.deopt_named[masked as usize] = true;
    lo.deopt_named[wid as usize] = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_index_and = vec![None; n];
    lo.elide_reach = vec![false; n];
    lo.elide_held = vec![false; n];
    lo.elide_excluded = vec![false; n];

    lo.prepare_unsigned_byte_array_loads();
    assert!(
        lo.unsigned_byte_array_loads[raw as usize],
        "trap-free deopt_named raw ArrayLoad(Byte) must enable MOVZX"
    );
    assert_eq!(lo.elided_byte_mask_ands.get(&masked).copied(), Some(raw));
    assert!(lo.int_already_sign_extended(raw));
    assert!(lo.int_already_sign_extended(masked));

    lo.plan_fused_i2l_adds();
    assert!(lo.fused_i2l[wid as usize]);
    assert!(
        lo.fused_i2l_dropped_ands[masked as usize],
        "plan_fused_i2l_adds must look through elided And(raw, 0xFF)"
    );
    assert!(lo.home_dropped[masked as usize]);
}

#[test]
fn exact_class_guard_establishes_compact_proof_and_fuses_class_init_test() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let cls = g.add(Op::ExactClassIs { class_id: 42 }, IrType::Int, vec![recv], Some(4));
    let guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![c, cls], Some(4));
    let init_state = Box::leak(Box::new(1u8));
    let init_addr = (init_state as *const u8) as usize;
    let init_test = g.add(
        Op::ClassInitTest {
            state_addr: init_addr,
            initialized: 2,
        },
        IrType::Int,
        vec![],
        Some(8),
    );
    let guard2 = g.add(Op::Guard { bci: 8 }, IrType::Void, vec![guard, init_test], Some(8));
    g.push_safepoint(SafepointSnapshot::new(4, vec![recv], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(8, vec![recv], vec![], vec![]));
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![guard2], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.proven_fields_on = true;
    lo.layout_guard_lone_sites = None;
    lo.layout_guard_lone_pcs.insert(4);
    lo.prepare_fusion_tables();
    assert!(lo.fused_cmp[cls as usize]);
    assert!(
        lo.fused_cmp[init_test as usize],
        "ClassInitTest single-use guard must fuse"
    );

    let b0 = sched.node_to_block[guard as usize];
    let pos0 = lo.buf.pos();
    lo.lower_block(b0);
    let code = &lo.buf.as_slice()[pos0..];
    // Emits GC_FLAG_COMPACT test (`F6 80 <disp32> <GC_FLAG_COMPACT>`) instead of KIND_TAG_BYTE_MASK (`F6 40`).
    assert!(
        code.windows(2).any(|w| w == [0xF6, 0x80])
            && code.contains(&cratonvm_types::GC_FLAG_COMPACT),
        "compact-establishing Guard(ExactClassIs) must test GC_FLAG_COMPACT"
    );
    assert!(
        lo.compact_proven.contains(&(recv, 0)),
        "Guard(ExactClassIs) must record compact_proven for receiver"
    );
    assert!(
        code.windows(2).any(|w| w == [0x80, 0x3D]) || code.windows(4).any(|w| w == [0x41, 0x80, 0x3B, 2]),
        "fused Guard(ClassInitTest) must emit CMP BYTE PTR [rip+disp32]/R11, 2"
    );
}

#[test]
fn class_word_of_emits_tight_sequence_and_answers_accurately() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let cw = g.add(Op::ClassWordOf, IrType::Int, vec![obj], Some(0));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, cw], Some(0));
    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: crate::JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let cm = super::lower(&g, &sched, 1, 1, &helpers).expect("ClassWordOf lowers");
    // Must not emit MOVSXD RAX, DWORD [RAX] (`48 63 00`) or `JMP rel8` (`EB 02`) in the body.
    let bytes = cm._buffer.as_slice();
    assert!(
        !bytes.windows(3).any(|w| w == [0x48, 0x63, 0x00])
            && !bytes.windows(2).any(|w| w == [0xEB, 0x02]),
        "ClassWordOf must avoid MOVSXD DWORD [RAX] and JMP rel8"
    );
    #[cfg(target_arch = "x86_64")]
    {
        let mut header = [0u64; 4];
        let base = header.as_mut_ptr().cast::<u8>();
        // SAFETY: in bounds of an object buffer this test allocated and still owns.
        unsafe {
            base.cast::<u32>().write(91);
            *base.add(cratonvm_types::KIND_TAGS_BYTE_OFFSET) =
                cratonvm_types::ObjectKind::Object as u8;
            assert_eq!(cm.try_call(&[base as i64]).expect("plain") as i32, 91);
            *base.add(cratonvm_types::KIND_TAGS_BYTE_OFFSET) =
                (cratonvm_types::ObjectKind::Object as u8) | 1;
            assert_eq!(cm.try_call(&[base as i64]).expect("array") as i32, 0);
            assert_eq!(cm.try_call(&[0]).expect("null") as i32, 0);
        }
    }
}

#[test]
fn loop_non_adjacent_single_use_and_ref_node_never_runs_gc_and_card_r11_cse() {
    // 1. In-loop non-adjacent single-use Int pays residency; adjacent carry window and depth 0 do not.
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let r = g.add(Op::Region, IrType::Control, vec![c0], Some(4));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let two = g.add(Op::Const(2), IrType::Int, vec![], Some(0));
    let non_adj = g.add(Op::Add, IrType::Int, vec![p0, one], Some(4));
    let sep1 = g.add(Op::Add, IrType::Int, vec![p0, two], Some(4));
    let sep2 = g.add(Op::Add, IrType::Int, vec![p0, one], Some(4));
    let use_non_adj = g.add(Op::Add, IrType::Int, vec![non_adj, sep2], Some(4));
    let adj = g.add(Op::Add, IrType::Int, vec![sep1, two], Some(4));
    let sum = g.add(Op::Add, IrType::Int, vec![adj, use_non_adj], Some(4));
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![r, sum], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[non_adj as usize];
    sched.blocks[blk].nodes = vec![non_adj, sep1, sep2, use_non_adj, adj, sum];
    let mut live = crate::regalloc::build_live_model(g_leak, &sched);
    live.loop_depth[blk] = 1;
    assert!(
        ir_residency_pays_here(g_leak, &live, &sched, non_adj as usize, 1),
        "in-loop non-adjacent single-use Int must pass ir_residency_pays_here"
    );
    assert!(
        !ir_residency_pays_here(g_leak, &live, &sched, adj as usize, 1),
        "adjacent single-use Int in carry window stays excluded"
    );
    live.loop_depth[blk] = 0;
    assert!(
        !ir_residency_pays_here(g_leak, &live, &sched, non_adj as usize, 1),
        "depth-0 single-use Int stays excluded"
    );

    // 2. ref_node_never_runs_gc covers Unbox, ExactClassIs, and resolved inline Load/Store.
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let obj = g2.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let off = g2.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let val = g2.add(Op::Const(7), IrType::Int, vec![], Some(0));
    let unbox = g2.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 10,
        },
        IrType::Int,
        vec![c2, m2, obj],
        Some(4),
    );
    let exact = g2.add(Op::ExactClassIs { class_id: 10 }, IrType::Int, vec![obj], Some(8));
    let ld_res = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![c2, m2, obj, off], Some(12));
    let ld_unres = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![c2, m2, obj, off], Some(16));
    let st_prim = g2.add(Op::Store(MemKind::Int), IrType::Memory, vec![c2, m2, obj, off, val], Some(20));
    let st_ref = g2.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c2, st_prim, obj, off, obj], Some(24));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, unbox], Some(28));
    let g2_leak = Box::leak(Box::new(g2));
    let sched2 = Box::leak(Box::new(crate::ir_schedule::schedule(g2_leak)));
    let plan2 = Box::leak(Box::new(plan_slots(g2_leak, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2_leak, sched2, plan2, 16384);
    lo2.compact_fields.insert((12, false), (8, false, b'I'));
    lo2.compact_fields.insert((20, false), (12, false, b'I'));
    assert!(lo2.ref_node_never_runs_gc(unbox));
    assert!(lo2.ref_node_never_runs_gc(exact));
    if crate::x64::guarded_inline_getfield_enabled() || crate::x64::inline_getfield_enabled() {
        assert!(lo2.ref_node_never_runs_gc(ld_res));
    }
    assert!(!lo2.ref_node_never_runs_gc(ld_unres));
    if crate::x64::inline_putfield_enabled() && cratonvm_types::compact_ref_fields_enabled() {
        assert!(lo2.ref_node_never_runs_gc(st_prim));
    }
    assert!(!lo2.ref_node_never_runs_gc(st_ref));

    // 3. Consecutive whole-heap card pre-checks on the same receiver reuse R11 biased card base.
    let shift = cratonvm_types::CARD_SHIFT as u8;
    let mut cards = vec![0u8; 64];
    let hull_lo = 0x1000_0000usize;
    let view = fake_hull_view(hull_lo, &mut cards);
    let view_addr = (&*view as *const FakeHullView) as usize;
    let biased = ir_biased_card_base(cards.as_ptr() as usize, hull_lo, shift) as u64;
    let mov_biased = {
        let mut v = vec![0x49u8, 0xBB];
        v.extend_from_slice(&biased.to_le_bytes());
        v
    };
    let mut lo3 = super::tests::lowerer_over(g2_leak, sched2, plan2, 16384);
    lo3.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    let b2 = sched2.node_to_block[st_ref as usize];
    lo3.cur_lower_block = b2;
    lo3.cur_def = Some(st_ref);
    lo3.block_cse_set_biased_card_r11(biased, Some(lo3.field_proof_canon(obj)), None);
    let p_start = lo3.buf.pos();
    let (mut to_helper, mut done) = (Vec::new(), Vec::new());
    assert!(lo3.emit_ir_whole_heap_card_mark_sib_fast(
        view_addr,
        shift,
        None,
        &mut to_helper,
        &mut done,
        true,
    ));
    let emitted = &lo3.buf.as_slice()[p_start..];
    assert!(
        !emitted.windows(mov_biased.len()).any(|w| w == mov_biased.as_slice()),
        "second card check on same receiver in block must reuse cached R11 biased card base"
    );

    // 4. Advancing past an R11-preserving op (Op::Add) assigned R11 invalidates cached biased card base.
    let mut g4 = Graph::empty(0);
    let s4 = g4.add(Op::Start, IrType::Control, vec![], Some(0));
    let c4 = g4.add(Op::Proj(0), IrType::Control, vec![s4], Some(0));
    let m4 = g4.add(Op::Proj(1), IrType::Memory, vec![s4], Some(0));
    let obj4 = g4.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let off4 = g4.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let i4 = g4.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let st_ref1 = g4.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c4, m4, obj4, off4, obj4], Some(4));
    let add_r11 = g4.add(Op::Add, IrType::Int, vec![i4, off4], Some(8));
    let st_ref2 = g4.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c4, st_ref1, obj4, off4, obj4], Some(12));
    g4.entry = s4;
    g4.exit = g4.add(Op::Return, IrType::Void, vec![c4, add_r11], Some(16));
    let g4_leak = Box::leak(Box::new(g4));
    let mut sched4 = crate::ir_schedule::schedule(g4_leak);
    let b4 = sched4.node_to_block[st_ref1 as usize];
    sched4.blocks[b4].nodes = vec![st_ref1, add_r11, st_ref2];
    for &nid in &sched4.blocks[b4].nodes {
        sched4.node_to_block[nid as usize] = b4;
    }
    let sched4_leak = Box::leak(Box::new(sched4));
    let plan4_leak = Box::leak(Box::new(plan_slots(g4_leak, sched4_leak, None)));
    let mut lo4 = super::tests::lowerer_over(g4_leak, sched4_leak, plan4_leak, 16384);
    lo4.gp_reg_of = vec![None; g4_leak.nodes.len()];
    lo4.gp_reg_of[add_r11 as usize] = Some(R11);
    lo4.cur_lower_block = b4;
    lo4.cur_def = Some(st_ref1);
    let obj4_canon = Some(lo4.field_proof_canon(obj4));
    lo4.block_cse_set_biased_card_r11(biased, obj4_canon, None);
    lo4.cur_def = Some(st_ref2);
    assert_eq!(
        lo4.block_cse_biased_card_r11_matches(biased, obj4_canon),
        None,
        "advancing past Op::Add assigned R11 must invalidate cached R11 biased card base"
    );
}

#[test]
fn wave4_prepare_unsigned_byte_array_loads_allows_carried_raw_and_mask() {
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let arr2 = g2.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx2 = g2.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let acc2 = g2.add(Op::Param(2), IrType::Long, vec![], Some(0));
    let ff2 = g2.add(Op::Const(0xFF), IrType::Int, vec![], Some(0));
    let raw2 = g2.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![c2, m2, arr2, idx2], Some(4));
    let masked2 = g2.add(Op::And, IrType::Int, vec![raw2, ff2], Some(8));
    let wid2 = g2.add(Op::I2L, IrType::Long, vec![masked2], Some(10));
    let sum2 = g2.add(Op::Add, IrType::Long, vec![acc2, wid2], Some(12));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c2, sum2], Some(14));

    let g2_leak = Box::leak(Box::new(g2));
    let mut sched2 = crate::ir_schedule::schedule(g2_leak);
    sched2.blocks[0].nodes = vec![ff2, raw2, masked2, wid2, sum2];
    for &nid in &sched2.blocks[0].nodes {
        sched2.node_to_block[nid as usize] = 0;
    }
    let sched2_leak = Box::leak(Box::new(sched2));
    let plan2_leak = Box::leak(Box::new(plan_slots(g2_leak, sched2_leak, None)));

    let mut lo2 = super::tests::lowerer_over(g2_leak, sched2_leak, plan2_leak, 16384);
    let n2 = g2_leak.nodes.len();
    lo2.use_count = vec![1; n2];
    lo2.deopt_named = vec![false; n2];
    lo2.deopt_named_reachable = vec![false; n2];
    lo2.home_dropped = vec![false; n2];
    lo2.home_dropped[raw2 as usize] = true;
    lo2.home_dropped[masked2 as usize] = true;
    lo2.carry_of = vec![None; n2];
    lo2.carry_of[raw2 as usize] = Some((RAX, masked2));
    lo2.carry_of[masked2 as usize] = Some((RAX, wid2));
    lo2.carry_deferred = vec![false; n2];
    lo2.ls_managed = vec![false; n2];
    lo2.gp_reg_of = vec![None; n2];
    lo2.test_and_remat = vec![false; n2];
    lo2.fused_test_and = vec![false; n2];
    lo2.fused_index_and = vec![None; n2];

    lo2.prepare_unsigned_byte_array_loads();
    assert!(
        lo2.unsigned_byte_array_loads[raw2 as usize],
        "carried raw/masked byte array load must still enable MOVZX"
    );
    lo2.plan_fused_i2l_adds();
    assert!(lo2.fused_i2l[wid2 as usize]);
    assert!(lo2.fused_i2l_dropped_ands[masked2 as usize]);
    assert_eq!(lo2.carry_of[raw2 as usize], Some((RAX, sum2)));
    assert!(lo2.carry_of[masked2 as usize].is_none());
    assert!(lo2.home_dropped[raw2 as usize]);
}

#[test]
fn wave4_plan_fused_index_ands_fuses_with_const_bounds_gpr_carry_and_mid_load() {
    let mut g_const = Graph::empty(0);
    let s = g_const.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g_const.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g_const.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let arr_c = g_const.add(Op::Const(0x1000_0000), IrType::Ref, vec![], Some(0));
    g_const.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let p0 = g_const.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one_c = g_const.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask_c = g_const.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let off_c = g_const.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let add_c = g_const.add(Op::Add, IrType::Int, vec![p0, one_c], Some(4));
    let and_c = g_const.add(Op::And, IrType::Int, vec![add_c, mask_c], Some(8));
    let mid_load = g_const.add(Op::Load(MemKind::Int), IrType::Int, vec![c, m, arr_c, off_c], Some(10));
    let elem_c = g_const.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![c, m, arr_c, and_c], Some(12));
    let sum0 = g_const.add(Op::Add, IrType::Int, vec![mid_load, elem_c], Some(14));
    let sum_c = g_const.add(Op::Add, IrType::Int, vec![sum0, add_c], Some(15));
    g_const.entry = s;
    g_const.exit = g_const.add(Op::Return, IrType::Void, vec![c, sum_c], Some(16));

    let gc_leak = Box::leak(Box::new(g_const));
    let mut sched = crate::ir_schedule::schedule(gc_leak);
    sched.blocks[0].nodes = vec![p0, arr_c, one_c, mask_c, off_c, add_c, and_c, mid_load, elem_c, sum0, sum_c];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(gc_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(gc_leak, sched_leak, plan_leak, 16384);
    let n = gc_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[and_c as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_of[and_c as usize] = Some((RAX, elem_c));
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    const RBX: u8 = 3;
    lo.gp_reg_of[and_c as usize] = Some(RBX);
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.elided_byte_mask_ands.clear();
    lo.elide_unnamed_homes_on = true;

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[and_c as usize], Some((add_c, 63)));
    assert_eq!(lo.gp_reg_of[and_c as usize], None);
    assert!(lo.carry_of[and_c as usize].is_none());
    assert!(lo.index_known_nonneg_i32_masked(and_c));
}

#[test]
fn wave4_plan_dead_add_pad_remats_admits_ls_managed_input_and_unbox_target() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let dead_inc = g.add(Op::Add, IrType::Int, vec![idx, one], Some(4));
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::FieldInt(0),
            class_id: 77,
        },
        IrType::Int,
        vec![ctrl, mem, recv],
        Some(10),
    );
    let sp_idx = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(10, vec![dead_inc], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(unbox, sp_idx));
    let out = g.add(Op::Add, IrType::Int, vec![unbox, idx], Some(12));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, out], Some(14));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![recv, idx, one, dead_inc, unbox, out];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.use_count[dead_inc as usize] = 0;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[dead_inc as usize] = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named_reachable[dead_inc as usize] = true;
    lo.home_dropped = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.ls_managed[idx as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.test_guard_cond = vec![None; n];

    lo.plan_dead_add_pad_remats(&std::collections::HashSet::new());
    assert!(
        lo.test_and_remat[dead_inc as usize],
        "dead Add with ls_managed input and Op::Unbox snapshot must rematerialize in pad"
    );
    assert_eq!(lo.test_guard_cond[unbox as usize], Some((dead_inc, 1, false)));
}

#[test]
fn wave4_card_byte_cmp_or_store_and_unbox_compact_before_class_id() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::FieldInt(0),
            class_id: 0x1234,
        },
        IrType::Int,
        vec![ctrl, mem, recv],
        Some(4),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, unbox], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    lo.cur_lower_block = 0;

    let pos0 = lo.buf.pos();
    lo.emit_card_byte_cmp_or_store(R11, true, 0);
    lo.emit_card_byte_cmp_or_store(R11, false, 0);
    assert_eq!(
        &lo.buf.as_slice()[pos0..lo.buf.pos()],
        &[0x43, 0x80, 0x3C, 0x13, 0x00, 0x43, 0xC6, 0x04, 0x13, 0x00]
    );

    const RBX: u8 = 3;
    const R13: u8 = 13;
    let pos1 = lo.buf.pos();
    lo.emit_card_byte_cmp_or_store(RBX, true, 0);
    lo.emit_card_byte_cmp_or_store(R13, false, 1);
    assert_eq!(
        &lo.buf.as_slice()[pos1..lo.buf.pos()],
        &[0x42, 0x80, 0x3C, 0x13, 0x00, 0x43, 0xC6, 0x44, 0x15, 0x00, 0x01]
    );
}

#[test]
fn wave5_plan_dead_home_clears_skips_duplicate_stage_offsets_when_stores_enabled() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![ctrl], Some(0));
    let c1 = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![ctrl, mem, p0],
        Some(1),
    );
    let c2 = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![c1, c1],
        Some(5),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![c2], Some(8));
    g.entry = start;
    g.exit = ret;

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));

    // aload_0; invokestatic #2; pop; invokestatic #2; return
    let code = [0x2au8, 0xb8, 0x00, 0x02, 0x57, 0xb8, 0x00, 0x02, 0xb1];
    let bc = DeadRefClearBytecode {
        code: &code,
        method_descriptor: "(Ljava/lang/Object;)V",
        method_synchronized: false,
        num_params: 1,
        num_locals: 1,
        handlers: &[],
        spliced_bodies: &[],
    };
    let drc = plan_dead_ref_slot_clear(g_leak, sched, plan, bc, &[], true, None, false)
        .expect("dead_ref_clear");

    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 4096);
    lo.dead_ref_clear = Some(drc);
    lo.first_spill = 64;
    lo.spill_cap_off = 128;
    lo.args_stage_top_off = 256;
    lo.args_stage_words = 2;

    lo.dead_ref_clear_stores = false;
    lo.plan_dead_home_clears();
    let without_stores = lo
        .dead_home_clears
        .get(&c2)
        .cloned()
        .unwrap_or_default();
    assert!(
        without_stores.contains(&256),
        "staging offset 256 must be planned when dense arg-stage stores are off: {without_stores:?}"
    );

    lo.dead_ref_clear_stores = true;
    lo.plan_dead_home_clears();
    let with_stores = lo
        .dead_home_clears
        .get(&c2)
        .cloned()
        .unwrap_or_default();
    assert!(
        !with_stores.iter().any(|&off| off > lo.spill_cap_off),
        "armed site must not duplicate arg-stage clears when dead_ref_clear_stores is on: {with_stores:?}"
    );
}

#[test]
fn wave5_node_is_leaf_frame_pure_admits_trap_free_const_div_rem() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![ctrl], None);
    let p1 = g.add(Op::Param(1), IrType::Int, vec![ctrl], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c_neg1 = g.add(Op::Const(-1), IrType::Int, vec![], None);
    let c_hi_zero = g.add(Op::Const(0x1_0000_0000), IrType::Int, vec![], None);
    let c_hi_neg1 = g.add(Op::Const(0xFFFF_FFFF), IrType::Int, vec![], None);
    let c_min = g.add(Op::Const(i64::from(i32::MIN)), IrType::Int, vec![], None);

    let div_3 = g.add(Op::Div, IrType::Int, vec![p0, c3], None);
    let rem_3 = g.add(Op::Rem, IrType::Int, vec![p0, c3], None);
    let div_min = g.add(Op::Div, IrType::Int, vec![p0, c_min], None);
    let div_0 = g.add(Op::Div, IrType::Int, vec![p0, c0], None);
    let div_neg1 = g.add(Op::Div, IrType::Int, vec![p0, c_neg1], None);
    let div_hi0 = g.add(Op::Div, IrType::Int, vec![p0, c_hi_zero], None);
    let div_hi_neg1 = g.add(Op::Div, IrType::Int, vec![p0, c_hi_neg1], None);
    let div_var = g.add(Op::Div, IrType::Int, vec![p0, p1], None);
    let f_c3 = g.add(Op::ConstF(3.0f64.to_bits()), IrType::Double, vec![], None);
    let f_p0 = g.add(Op::Param(0), IrType::Double, vec![ctrl], None);
    let rem_double = g.add(Op::Rem, IrType::Double, vec![f_p0, f_c3], None);
    let max_i = g.add(
        Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxI),
        IrType::Int,
        vec![p0, c0],
        None,
    );
    let abs_i = g.add(
        Op::ScalarIntrinsic(crate::ir::ScalarOp::AbsI),
        IrType::Int,
        vec![p0],
        None,
    );
    let sqrt_d = g.add(
        Op::ScalarIntrinsic(crate::ir::ScalarOp::SqrtD),
        IrType::Double,
        vec![f_p0],
        None,
    );

    // `op_is_leaf_frame_pure` stays unchanged for `r25w6d_leaf_entry_tests`.
    assert!(!op_is_leaf_frame_pure(&Op::Div));
    assert!(!op_is_leaf_frame_pure(&Op::Rem));
    assert!(!op_is_leaf_frame_pure(&Op::ScalarIntrinsic(
        crate::ir::ScalarOp::MaxI
    )));

    assert!(node_is_leaf_frame_pure(&g, &g.nodes[div_3 as usize]));
    assert!(node_is_leaf_frame_pure(&g, &g.nodes[rem_3 as usize]));
    assert!(node_is_leaf_frame_pure(&g, &g.nodes[div_min as usize]));
    assert!(node_is_leaf_frame_pure(&g, &g.nodes[max_i as usize]));
    assert!(node_is_leaf_frame_pure(&g, &g.nodes[abs_i as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[div_0 as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[div_neg1 as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[div_hi0 as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[div_hi_neg1 as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[div_var as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[rem_double as usize]));
    assert!(!node_is_leaf_frame_pure(&g, &g.nodes[sqrt_d as usize]));

    // `plan_leaf_entry` and `tail_sink_node_pure` honour `node_is_leaf_frame_pure`.
    let mut g2 = Graph::empty(1);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], None);
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let _m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let a2 = g2.add(Op::Param(0), IrType::Int, vec![c2], None);
    let k5 = g2.add(Op::Const(5), IrType::Int, vec![], None);
    let q2 = g2.add(Op::Div, IrType::Int, vec![a2, k5], None);
    let r2 = g2.add(Op::Return, IrType::Void, vec![c2, q2], None);
    g2.entry = s2;
    g2.exit = r2;
    let sched2 = crate::ir_schedule::schedule(&g2);
    let leaf_plan = plan_leaf_entry(&g2, &sched2, true, true, false);
    assert_eq!(leaf_plan.impure_ops, 0);
    assert!(leaf_plan.leaf_frame);
    assert!(tail_sink_node_pure(&g2, q2));
}

#[test]
fn wave5_entry_guarded_leaf_emits_frameless_fast_path_and_executes() {
    let state_ptr: *mut u8 = Box::into_raw(Box::new(2u8));
    let state_addr = state_ptr as usize;

    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![ctrl], Some(0));
    let init_test = g.add(
        Op::ClassInitTest {
            state_addr,
            initialized: 2,
        },
        IrType::Int,
        vec![ctrl],
        Some(0),
    );
    let guard = g.add(
        Op::Guard { bci: 0 },
        IrType::Void,
        vec![ctrl, init_test],
        Some(0),
    );
    let sp0 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(0, vec![p0], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(guard, sp0));

    let c3 = g.add(Op::Const(3), IrType::Int, vec![], Some(0));
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], Some(0));
    let q = g.add(Op::Div, IrType::Int, vec![p0, c3], Some(0));
    let sum = g.add(Op::Add, IrType::Int, vec![q, c10], Some(0));
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(0));
    g.entry = start;
    g.exit = ret;

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));

    // Mismatched flags refuse `plan_entry_guarded_leaf`.
    {
        let mut lo_poison = super::tests::lowerer_over(g_leak, sched, plan, 4096);
        lo_poison.poison_int_high_on = true;
        assert!(lo_poison.plan_entry_guarded_leaf().is_none());

        let mut lo_mir = super::tests::lowerer_over(g_leak, sched, plan, 4096);
        lo_mir.mir_mode = MirMode::Emit;
        assert!(lo_mir.plan_entry_guarded_leaf().is_none());
    }

    // Matching flags lower via `lower_inner` and preserve `verify_leaf_entry` + `keep_deopt_image`.
    // SAFETY: zeroed `JitRuntimeHelpers` is valid (`#[repr(C)]` `usize` fields); `.fast_leaf_body`
    // and bci-0 `Guard` deopt do not invoke runtime helper pointers.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let cm = lower_inner(
        g_leak,
        sched,
        1,
        1,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
    )
    .expect("entry-guarded leaf method must lower");

    let code = cm.code_bytes();
    let pad = crate::ENTRY_PATCH_PAD.len();
    let mut expected_guard = vec![0x49u8, 0xBB];
    expected_guard.extend_from_slice(&(state_addr as u64).to_le_bytes());
    expected_guard.extend_from_slice(&[0x41, 0x80, 0x3B, 2, 0x0F, 0x85]);
    assert!(
        code.len() > pad + expected_guard.len() + 4
            && &code[pad..pad + expected_guard.len()] == expected_guard.as_slice(),
        "entry must open with MOVABS R11, state_addr; CMP BYTE PTR [R11], 2; JNE .framed_entry"
    );
    let rel = i32::from_le_bytes(
        code[pad + expected_guard.len()..pad + expected_guard.len() + 4]
            .try_into()
            .expect("rel32"),
    );
    let fast_start = pad + expected_guard.len() + 4;
    let framed_entry = (fast_start as isize + rel as isize) as usize;
    assert!(framed_entry > fast_start && framed_entry + 4 <= code.len());
    assert_eq!(
        &code[framed_entry..framed_entry + 4],
        &[0x55, 0x48, 0x89, 0xE5],
        ".framed_entry must land directly on PUSH RBP; MOV RBP, RSP"
    );
    let fast_body = &code[fast_start..framed_entry];
    assert!(
        !fast_body.contains(&0x64),
        ".fast_leaf_body must emit no fs: segment stores"
    );
    assert!(
        !fast_body.windows(3).any(|w| w == [0xF3, 0x0F, 0x7F]),
        ".fast_leaf_body must emit no MOVDQU frame clear"
    );

    // Matching guard (`*state == 2`) executes frameless fast body.
    // SAFETY: `state_ptr` is uniquely owned by this leaked box in the test.
    unsafe { state_ptr.write_volatile(2) };
    for a in [-21i64, -1, 0, 1, 21, 100] {
        // SAFETY: compiled `int f(int)` matching `cm.needs_context()`.
        let got = unsafe { cm.try_call_with_context(0, &[a]) }.expect("fast call");
        assert_eq!(i64::from(got as i32), (a / 3) + 10, "fast body for a={a}");
    }

    // Mismatched guard (`*state == 0`) branches to `.framed_entry` and hits bci-0 deopt sentinel.
    // SAFETY: `state_ptr` is uniquely owned by this leaked box in the test.
    unsafe { state_ptr.write_volatile(0) };
    // SAFETY: compiled `int f(int)` matching `cm.needs_context()`.
    let deopt = unsafe { cm.try_call_with_context(0, &[21]) }.expect("deopt sentinel");
    assert_eq!(deopt, i64::MIN, "mismatching guard must take .framed_entry and deopt");

    // Also exercise `ScalarOp::MaxI(0, n) / 100 -> I2L` (the `throwCatch` shape) end-to-end.
    let state2_ptr: *mut u8 = Box::into_raw(Box::new(2u8));
    let state2_addr = state2_ptr as usize;
    let mut g2 = Graph::empty(1);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], None);
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let _m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], Some(0));
    let n2 = g2.add(Op::Param(0), IrType::Int, vec![c2], Some(0));
    let it2 = g2.add(
        Op::ClassInitTest {
            state_addr: state2_addr,
            initialized: 2,
        },
        IrType::Int,
        vec![c2],
        Some(0),
    );
    let gd2 = g2.add(Op::Guard { bci: 0 }, IrType::Void, vec![c2, it2], Some(0));
    let sp2 = g2.safepoints.len() as u32;
    g2.push_safepoint(SafepointSnapshot::new(0, vec![n2], vec![], vec![]));
    assert!(g2.set_node_frame_snapshot(gd2, sp2));
    let c0_2 = g2.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c100_2 = g2.add(Op::Const(100), IrType::Int, vec![], Some(0));
    let max_n = g2.add(
        Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxI),
        IrType::Int,
        vec![c0_2, n2],
        Some(0),
    );
    let q100 = g2.add(Op::Div, IrType::Int, vec![max_n, c100_2], Some(0));
    let wide_q = g2.add(Op::I2L, IrType::Long, vec![q100], Some(0));
    let ret2 = g2.add(Op::Return, IrType::Void, vec![c2, wide_q], Some(0));
    g2.entry = s2;
    g2.exit = ret2;
    let sched2 = crate::ir_schedule::schedule(&g2);
    let cm2 = lower_inner(
        &g2,
        &sched2,
        1,
        1,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
    )
    .expect("throwCatch-shaped MaxI + Div(100) + I2L entry-guarded leaf must lower");
    let code2 = cm2.code_bytes();
    let mut expected_guard2 = vec![0x49u8, 0xBB];
    expected_guard2.extend_from_slice(&(state2_addr as u64).to_le_bytes());
    expected_guard2.extend_from_slice(&[0x41, 0x80, 0x3B, 2, 0x0F, 0x85]);
    assert_eq!(
        &code2[pad..pad + expected_guard2.len()],
        expected_guard2.as_slice(),
        "throwCatch-shaped leaf must emit entry guard"
    );
    // SAFETY: `state2_ptr` is uniquely owned by this leaked box in the test.
    unsafe { state2_ptr.write_volatile(2) };
    for a in [-1000i64, -1, 0, 99, 100, 250, 10_000] {
        // SAFETY: compiled `long f(int)` matching `cm2.needs_context()`.
        let got = unsafe { cm2.try_call_with_context(0, &[a]) }.expect("fast long call");
        assert_eq!(got, (a as i32).max(0) as i64 / 100, "MaxI+Div+I2L for a={a}");
    }
    // SAFETY: `state2_ptr` is uniquely owned by this leaked box in the test.
    unsafe { state2_ptr.write_volatile(0) };
    // SAFETY: compiled `long f(int)` matching `cm2.needs_context()`.
    let deopt2 = unsafe { cm2.try_call_with_context(0, &[250]) }.expect("deopt sentinel");
    assert_eq!(deopt2, i64::MIN);
}

#[test]
fn wave6_prepare_unsigned_byte_array_loads_allows_trap_free_reachable_snapshot_and_i2l_no_movsxd() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Const(0x1000_0000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let idx = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let idx_mask = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let safe_idx = g.add(Op::And, IrType::Int, vec![idx, idx_mask], Some(2));
    let ff = g.add(Op::Const(0xFF), IrType::Int, vec![], Some(0));
    let raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![ctrl, mem, arr, safe_idx],
        Some(4),
    );
    let masked = g.add(Op::And, IrType::Int, vec![raw, ff], Some(8));
    let wid = g.add(Op::I2L, IrType::Long, vec![masked], Some(10));
    // Snapshot at trap-free `iand 0xFF` bci 8 naming `raw` (charAt-like shape).
    g.push_safepoint(SafepointSnapshot::new(8, vec![raw], vec![], vec![]));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, wid], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, idx, idx_mask, safe_idx, ff, raw, masked, wid];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named[raw as usize] = true;
    // Simulate coarse method-wide deopt_named_reachable flagging `raw`.
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named_reachable[raw as usize] = true;
    lo.elide_unnamed_homes_on = true;
    lo.elide_reach = vec![true; n];
    lo.elide_held = vec![true; n];
    lo.elide_excluded = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_index_and = vec![None; n];

    lo.prepare_unsigned_byte_array_loads();
    assert!(
        lo.unsigned_byte_array_loads[raw as usize],
        "same-block trap-free ArrayLoad(Byte) -> And(0xFF) must emit MOVZX even when raw_named_reachable=true"
    );
    assert_eq!(lo.elided_byte_mask_ands.get(&masked).copied(), Some(raw));
    assert!(lo.int_already_sign_extended(raw));
    assert!(lo.int_already_sign_extended(masked));
    assert!(
        lo.int_already_sign_extended(safe_idx),
        "non-negative masked Int Op::And must report int_already_sign_extended"
    );
    lo.poison_int_high_on = true;
    assert!(!lo.int_already_sign_extended(raw));
    assert!(!lo.int_already_sign_extended(safe_idx));
}

#[test]
fn wave6_plan_dead_add_pad_remats_isolates_unrolled_copy_snapshots() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let val = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));

    // Unrolled copy in block 0: `dead_inc` only named in `sp_copy0` owned by `load0` and `st_ref`.
    let dead_inc = g.add(Op::Add, IrType::Int, vec![idx, one], Some(4));
    let load0 = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, arr, idx],
        Some(10),
    );
    let st_ref = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, load0, arr, idx, val],
        Some(14),
    );
    let sp0 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(10, vec![arr, idx, dead_inc], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(load0, sp0));
    let sp_ref = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(14, vec![arr, idx, dead_inc], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(st_ref, sp_ref));

    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![idx, zero], Some(16));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(16));
    let then_c = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(18));
    let else_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

    // Tail copy in block 1 sharing `bci = 10` with its own snapshot `sp_tail` (does NOT name `dead_inc`).
    let load1 = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![then_c, st_ref, arr, idx],
        Some(10),
    );
    let sp_tail = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(10, vec![arr, idx], vec![], vec![]));
    assert!(g.set_node_frame_snapshot(load1, sp_tail));

    let merge = g.add(Op::Merge, IrType::Control, vec![then_c, else_c], Some(22));
    let res_phi = g.add(Op::Phi, IrType::Int, vec![merge, load1, load0], Some(22));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![merge, res_phi], Some(22));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.use_count[dead_inc as usize] = 0;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[dead_inc as usize] = true;
    lo.deopt_named_reachable = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_index_and = vec![None; n];
    lo.test_guard_cond = vec![None; n];

    lo.plan_dead_add_pad_remats(&std::collections::HashSet::new());
    assert!(
        lo.test_and_remat[dead_inc as usize],
        "per-copy frame_snapshot ownership must allow dead Add pad remat across blocks sharing bci=10 and ArrayStore(Ref)"
    );
    assert_eq!(lo.test_guard_cond[load0 as usize], Some((dead_inc, 1, false)));
    assert_eq!(lo.test_guard_cond[st_ref as usize], Some((dead_inc, 1, false)));
    assert_eq!(lo.test_guard_cond[load1 as usize], None);
}

#[test]
fn wave6_plan_fused_index_ands_and_remat_add_for_i_plus_k_masked() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Const(0x1000_0000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let i_param = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let add_i = g.add(Op::Add, IrType::Int, vec![i_param, one], Some(4));
    let and_i = g.add(Op::And, IrType::Int, vec![add_i, mask], Some(8));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, arr, and_i],
        Some(12),
    );
    // Safepoint at trap-free bounds-proven ArrayLoad naming `and_i` and `add_i`.
    g.push_safepoint(SafepointSnapshot::new(12, vec![and_i, add_i], vec![], vec![]));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, elem], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, i_param, one, mask, add_i, and_i, elem];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named[and_i as usize] = true;
    lo.deopt_named[add_i as usize] = true;
    lo.deopt_named_reachable = vec![true; n];
    lo.elide_unnamed_homes_on = true;
    lo.elide_reach = vec![true; n];
    lo.elide_held = vec![true; n];
    lo.elide_excluded = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[add_i as usize] = Some(11);
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.elided_byte_mask_ands.clear();
    lo.test_guard_cond = vec![None; n];

    lo.plan_fused_index_ands();
    assert_eq!(
        lo.fused_index_and[and_i as usize],
        Some((add_i, 63)),
        "bounds-safe ArrayLoad must fuse (i+k)&mask even when deopt_named_reachable=true"
    );

    lo.plan_dead_add_pad_remats(&std::collections::HashSet::new());
    assert!(
        lo.test_and_remat[add_i as usize],
        "Add(i, k) feeding only fused_index_and must drop emission via test_and_remat"
    );
    assert_eq!(lo.gp_reg_of[add_i as usize], None);
}

#[test]
fn wave6_plan_and_zero_tests_admits_loop_block_with_trap_free_snapshot() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let i_param = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let and_n = g.add(Op::And, IrType::Int, vec![i_param, one], Some(4));
    let cmp_n = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![and_n, zero], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp_n], Some(8));
    let t_c = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(10));
    let e_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(12));
    let merge = g.add(Op::Merge, IrType::Control, vec![t_c, e_c], Some(14));
    let res = g.add(Op::Phi, IrType::Int, vec![merge, one, zero], Some(14));
    // Trap-free safepoint at branch bci 8 naming both `and_n` and `cmp_n`.
    g.push_safepoint(SafepointSnapshot::new(8, vec![and_n, cmp_n], vec![], vec![]));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![merge, res], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    // Simulate a back-edge out of block 0 (`successors` containing `0 <= b`).
    sched.blocks[0].successors.push(0);
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.fused_branch_on = true;
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named[and_n as usize] = true;
    lo.deopt_named[cmp_n as usize] = true;
    lo.elide_unnamed_homes_on = true;
    lo.elide_reach = vec![true; n];
    lo.elide_held = vec![true; n];
    lo.elide_excluded = vec![false; n];
    lo.fused_cmp = vec![false; n];
    lo.fused_lcmp = vec![false; n];
    lo.fused_fcmp = vec![false; n];
    lo.fused_cmp_unnamed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.fused_test_and = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.fused_index_and = vec![None; n];

    lo.plan_and_zero_tests();
    assert!(
        lo.fused_test_and[and_n as usize],
        "trap-free snapshot in loop block must not block And(i, 1) -> CmpEq(0) -> If TEST fusion"
    );
    assert_eq!(lo.test_fused_cond[cmp_n as usize], Some((i_param, 1, false)));
    assert!(lo.fused_cmp[cmp_n as usize]);
}

#[test]
fn wave6_unbox_guard_and_card_mark_r11_cse_skip_jmp0() {
    // 1. Op::Unbox preserves GC_FLAG_COMPACT test [0xF6, 0x80, disp32, GC_FLAG_COMPACT]
    // and emits no [rbp-off] reload before [rax + field_off].
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 77,
        },
        IrType::Int,
        vec![ctrl, mem, recv],
        Some(5),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, unbox], Some(8));
    let mut w = std::collections::HashSet::new();
    w.insert(5);
    g.proven_compact_withdrawn_pcs = Some(w);
    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let p0 = lo.buf.pos();
    let node_copy = g_leak.nodes[unbox as usize].clone();
    lo.emit_unbox_delta_and_field_access(
        &node_copy,
        crate::ir::UnboxOp::IntValue,
        recv,
        77,
        8,
        16,
        5,
        true,
    );
    let emitted = &lo.buf.as_slice()[p0..];
    let compact_disp = (cratonvm_types::GC_FLAGS_BYTE_OFFSET as i32).to_le_bytes();
    let compact_test = [
        0xF6,
        0x80,
        compact_disp[0],
        compact_disp[1],
        compact_disp[2],
        compact_disp[3],
        cratonvm_types::GC_FLAG_COMPACT,
    ];
    assert!(
        emitted.windows(compact_test.len()).any(|w| w == compact_test),
        "Op::Unbox must preserve [0xF6, 0x80, disp32, GC_FLAG_COMPACT] dual-layout check"
    );
    assert!(
        !emitted.windows(3).any(|w| w[0] == 0x48 && w[1] == 0x8B && (w[2] == 0x45 || w[2] == 0x85)),
        "Op::Unbox must not reload receiver from [rbp-off] before field access"
    );

    // 2. emit_ir_whole_heap_card_mark_sib_fast skips `jmp +0` when miss.is_none()
    // and hoists + reuses R11 biased card base across distinct-receiver Store(Ref)s in a block
    // (before the young-skip branch so all paths initialize R11 safely).
    let shift = cratonvm_types::CARD_SHIFT as u8;
    let mut cards = vec![0u8; 64];
    let hull_lo = 0x1000_0000usize;
    let view = fake_hull_view(hull_lo, &mut cards);
    let view_addr = (&*view as *const FakeHullView) as usize;
    let biased = ir_biased_card_base(cards.as_ptr() as usize, hull_lo, shift) as u64;
    let mov_biased = {
        let mut v = vec![0x49u8, 0xBB];
        v.extend_from_slice(&biased.to_le_bytes());
        v
    };
    let mut gs = Graph::empty(0);
    let ss = gs.add(Op::Start, IrType::Control, vec![], Some(0));
    let cs = gs.add(Op::Proj(0), IrType::Control, vec![ss], Some(0));
    let ms = gs.add(Op::Proj(1), IrType::Memory, vec![ss], Some(0));
    let obj_a = gs.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let obj_b = gs.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let val_r = gs.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let off_r = gs.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let st_a = gs.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![cs, ms, obj_a, off_r, val_r],
        Some(4),
    );
    let st_b = gs.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![cs, st_a, obj_b, off_r, val_r],
        Some(8),
    );
    gs.entry = ss;
    gs.exit = gs.add(Op::Return, IrType::Void, vec![cs, st_b], Some(12));
    let gs_leak = Box::leak(Box::new(gs));
    let mut scheds = crate::ir_schedule::schedule(gs_leak);
    let blk_s = scheds.node_to_block[st_a as usize];
    scheds.blocks[blk_s].nodes = vec![obj_a, obj_b, val_r, off_r, st_a, st_b];
    for &nid in &scheds.blocks[blk_s].nodes {
        scheds.node_to_block[nid as usize] = blk_s;
    }
    let scheds_leak = Box::leak(Box::new(scheds));
    let plans_leak = Box::leak(Box::new(plan_slots(gs_leak, scheds_leak, None)));
    let mut lo2 = super::tests::lowerer_over(gs_leak, scheds_leak, plans_leak, 16384);
    lo2.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo2.cur_lower_block = blk_s;
    lo2.cur_def = Some(st_a);
    lo2.block_cse_mark_layout_epoch_checked();
    let (mut to_helper1, mut done1) = (Vec::new(), Vec::new());
    let s1 = lo2.buf.pos();
    assert!(lo2.emit_ir_whole_heap_card_mark_sib_fast(
        view_addr,
        shift,
        None,
        &mut to_helper1,
        &mut done1,
        true,
    ));
    lo2.deferred_putfield_tails.push(DeferredPutfieldTail::Helper {
        jumps: Vec::new(),
        base_slot: 0,
        field_index: 0,
        value_slot: 0,
        done: 0,
        restore_r11: None,
        rdx_spill_off: None,
        cold_ref_reloads: Vec::new(),
        lazy_spills: Vec::new(),
        restore_gen_tlab_r10: None,
        restore_gen_cursor_r9: None,
    });
    lo2.block_cse_attach_r11_tail(super::block_cse::R11TailRef::Putfield(0));
    let b1 = lo2.buf.as_slice()[s1..].to_vec();
    assert!(
        !b1.ends_with(&[0xE9, 0x00, 0x00, 0x00, 0x00]) && done1.len() == 3,
        "miss.is_none() must fall through without trailing JMP +0 (done patches={})",
        done1.len()
    );
    assert!(
        b1.starts_with(mov_biased.as_slice()),
        "when a later distinct Store(Ref) follows, MOVABS R11 must hoist before young-skip JZ"
    );

    lo2.cur_def = Some(st_b);
    assert!(
        !lo2.block_cse_layout_epoch_checked(),
        "sealing st_a biased card R11 must drop pre-store layout-epoch CSE proof"
    );
    let (mut to_helper2, mut done2) = (Vec::new(), Vec::new());
    let s2 = lo2.buf.pos();
    assert!(lo2.emit_ir_whole_heap_card_mark_sib_fast(
        view_addr,
        shift,
        None,
        &mut to_helper2,
        &mut done2,
        true,
    ));
    let b2 = lo2.buf.as_slice()[s2..].to_vec();
    assert!(
        !b2.windows(mov_biased.len()).any(|w| w == mov_biased.as_slice()),
        "second Store(Ref) in same block must reuse hoisted R11 biased card base across distinct receivers"
    );
    assert!(
        matches!(
            lo2.deferred_putfield_tails.first(),
            Some(DeferredPutfieldTail::Helper { restore_r11: Some(v), .. }) if *v == biased
        ),
        "second Store(Ref) reusing hoisted R11 across deferred tail must arm tail restore_r11"
    );
    assert_eq!(
        lo2.block_cse_biased_card_r11_matches(biased, None),
        Some(crate::ir_lower::block_cse::BiasedCardR11Tails::EMPTY),
        "reusing hoisted R11 across deferred tail must preserve None base_canon for 3+ stores"
    );
    drop(view);

    // 3. Guard-elided ArrayStore(Ref) emits no orphan MOV ECX, ECX (`89 C9`) before gated store.
    let mut ga = Graph::empty(0);
    let sa = ga.add(Op::Start, IrType::Control, vec![], Some(0));
    let ca = ga.add(Op::Proj(0), IrType::Control, vec![sa], Some(0));
    let ma = ga.add(Op::Proj(1), IrType::Memory, vec![sa], Some(0));
    let arrc = ga.add(
        Op::IndyRootRef {
            slot_addr: 0x1000_0000,
        },
        IrType::Ref,
        vec![ca],
        Some(0),
    );
    ga.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let idx0 = ga.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let val0 = ga.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let st0 = ga.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ca, ma, arrc, idx0, val0],
        Some(4),
    );
    ga.entry = sa;
    ga.exit = ga.add(Op::Return, IrType::Void, vec![ca, st0], Some(8));
    let ga_leak = Box::leak(Box::new(ga));
    let mut scheda = crate::ir_schedule::schedule(ga_leak);
    scheda.blocks[0].nodes = vec![arrc, idx0, val0, st0];
    for &nid in &scheda.blocks[0].nodes {
        scheda.node_to_block[nid as usize] = 0;
    }
    let scheda_leak = Box::leak(Box::new(scheda));
    let plana_leak = Box::leak(Box::new(plan_slots(ga_leak, scheda_leak, None)));
    let mut loa = super::tests::lowerer_over(ga_leak, scheda_leak, plana_leak, 16384);
    loa.check_elision = crate::ir_check_elim::analyze(ga_leak, scheda_leak);
    loa.ref_store_gates = Some((0x2000_0000, 0x2000_0008, 0x2000_0010));
    loa.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    assert!(
        loa.check_elision.null_elided(st0) && loa.check_elision.bounds_elided(st0),
        "const bounds-safe ArrayStore(Ref) must elide null and bounds checks"
    );
    let pa0 = loa.buf.pos();
    // Simulate guard-elided prefix ahead of `emit_gated_ir_aastore`: no `89 C9` emitted.
    if loa.check_elision.null_elided(st0) && loa.check_elision.bounds_elided(st0) {
        crate::ir_check_elim::note_check(0, true);
        crate::ir_check_elim::note_check(1, true);
    } else {
        loa.emit_array_null_bounds_guards_for(4, st0);
    }
    let pa1 = loa.buf.pos();
    assert_eq!(pa1, pa0, "guard-elided ArrayStore(Ref) must emit 0 bytes (no orphan MOV ECX, ECX)");
    let _ = loa.emit_gated_ir_aastore((0x2000_0000, 0x2000_0008, 0x2000_0010), arrc, idx0, val0, false, false);
    let ga_bytes = &loa.buf.as_slice()[pa0..];
    assert!(
        !ga_bytes.windows(2).any(|w| w == [0x89, 0xC9]),
        "guard-elided gated ArrayStore(Ref) must emit no MOV ECX, ECX"
    );
}

#[test]
fn wave6_add_commutative_imm_lowers_without_imm_load_in_rax() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let c97 = g.add(Op::Const(0x61), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![c97, p0], Some(4));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, add], Some(8));
    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: zeroed `JitRuntimeHelpers` is valid (`#[repr(C)]` `usize` fields);
    // pure integer arithmetic + return do not invoke runtime helper pointers.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let cm = lower_inner(
        &g,
        &sched,
        1,
        1,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
    )
    .expect("commutative Op::Add(Const(0x61), Param(0)) must lower");
    for a in [-100i64, 0, 5, 1000] {
        // SAFETY: compiled `int f(int)` matching `cm.needs_context()`.
        let got = unsafe { cm.try_call_with_context(0, &[a]) }.expect("fast int add");
        assert_eq!(got as i32, (a as i32).wrapping_add(0x61));
    }
}


#[test]
fn fused_index_add_and_lowers_with_dropped_homes_under_keep_image_false() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let idx = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![idx, one], Some(2));
    let mask = g.add(Op::Const(63), IrType::Int, vec![], Some(3));
    let masked = g.add(Op::And, IrType::Int, vec![add, mask], Some(4));
    let arr = g.add(Op::Const(0xDEAD_1000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let load = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, arr, masked],
        None,
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(10));
    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let mut dropped = false;
    let mut ranged = false;
    let cm = lower_inner_attempt(
        &crate::DirectHelperTable::EMPTY,
        &g,
        &sched,
        1,
        1,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
        &[],
        None,
        IrPollModeExits::Off,
        None,
        None,
        false,
        &crate::ir_optimize::StrandedFrames::default(),
        None,
        None,
        false,
        &mut dropped,
        true,
        &mut ranged,
    );
    assert!(
        cm.is_some(),
        "fused_index_add + fused_index_and must lower on keep_deopt_image=false without published-no-register bailout"
    );
}

#[test]
fn w12_fused_index_reg_and_lowers_without_keep_deopt_retry() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let h = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let len = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask = g.add(Op::Sub, IrType::Int, vec![len, c1], Some(5));
    let sh = g.add(Op::UShr, IrType::Int, vec![h, c16], Some(2));
    let xor = g.add(Op::Xor, IrType::Int, vec![h, sh], Some(4));
    let masked = g.add(Op::And, IrType::Int, vec![xor, mask], Some(6));
    let arr = g.add(Op::Const(0xDEAD_1000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let load = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem, arr, masked],
        None,
    );
    let out = g.add(Op::Add, IrType::Int, vec![load, mask], Some(8));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, out], Some(10));
    let mut sched = crate::ir_schedule::schedule(&g);
    let blk = sched.node_to_block[load as usize];
    sched.blocks[blk].nodes = vec![h, len, c16, c1, arr, mask, sh, xor, masked, load, out];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let mut dropped = false;
    let mut ranged = false;
    let cm = lower_inner_attempt(
        &crate::DirectHelperTable::EMPTY,
        &g,
        &sched,
        1,
        1,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
        &[],
        None,
        IrPollModeExits::Off,
        None,
        None,
        false,
        &crate::ir_optimize::StrandedFrames::default(),
        None,
        None,
        false,
        &mut dropped,
        true,
        &mut ranged,
    );
    assert!(
        cm.is_some(),
        "fused_index_reg_and must lower cleanly with keep_deopt_image=false"
    );
}

#[test]
fn fused_i2l_add_retargets_carried_byte_load_without_movsxd() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n_param = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let arr = g.add(Op::Const(0xDEAD_2000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_2000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(64),
            static_field: None,
        },
    );
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], Some(0));
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let maskff = g.add(Op::Const(0xFF), IrType::Int, vec![], Some(0));

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, entry_mem, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(4));

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_param], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(7));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

    let idx_m = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(7));
    let raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![body_ctrl, mem_phi, arr, idx_m],
        None,
    );
    let mask = g.add(Op::And, IrType::Int, vec![raw, maskff], Some(9));
    let i2l = g.add(Op::I2L, IrType::Long, vec![mask], Some(10));
    let add_long = g.add(Op::Add, IrType::Long, vec![sum_phi, i2l], Some(11));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one_i], Some(12));

    g.set_input(hdr, 1, body_ctrl);
    g.set_input(mem_phi, 2, raw);
    g.set_input(i_phi, 2, i_next);
    g.set_input(sum_phi, 2, add_long);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(20));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[raw as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_of[raw as usize] = Some((RAX, mask));
    lo.carry_of[mask as usize] = Some((RAX, i2l));
    lo.carry_of[i2l as usize] = Some((RAX, add_long));
    lo.carry_deferred = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[sum_phi as usize] = Some(12);
    lo.ls_managed = vec![false; n];
    lo.prepare_unsigned_byte_array_loads();
    lo.plan_fused_i2l_adds();

    assert!(lo.fused_i2l[i2l as usize], "I2L must fuse into Add(Long)");
    assert!(
        lo.fused_i2l_dropped_ands[mask as usize],
        "redundant 0xFF byte mask And must drop"
    );
    assert_eq!(
        lo.carry_of[raw as usize],
        Some((RAX, add_long)),
        "carried unsigned byte load adjacent to Add(Long) must retarget carry directly to Add(Long)"
    );
    assert!(
        lo.home_dropped[raw as usize],
        "retargeted carried byte load must keep home_dropped=true"
    );

    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let mut dropped = false;
    let mut ranged = false;
    let cm = lower_inner_attempt(
        &crate::DirectHelperTable::EMPTY,
        g_leak,
        sched,
        1,
        4,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
        &[],
        None,
        IrPollModeExits::Off,
        None,
        None,
        false,
        &crate::ir_optimize::StrandedFrames::default(),
        None,
        None,
        false,
        &mut dropped,
        true,
        &mut ranged,
    );
    assert!(
        cm.is_some(),
        "loop with retargeted carried ArrayLoad(Byte) -> I2L -> Add(Long) must lower under keep_deopt_image=false"
    );
}

#[test]
fn lower_inner_attempt_succeeds_unranged_with_keep_image_false() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let n_param = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], Some(0));
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_param], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(7));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(15));
    let inc = g.add(Op::Add, IrType::Int, vec![i_phi, one_i], Some(7));
    let inc_l = g.add(Op::I2L, IrType::Long, vec![inc], Some(8));
    let next_sum = g.add(Op::Add, IrType::Long, vec![sum_phi, inc_l], Some(9));
    g.set_input(hdr, 1, body_ctrl);
    g.set_input(i_phi, 2, inc);
    g.set_input(sum_phi, 2, next_sum);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(15));
    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![i_phi, n_param],
        vec![],
        vec![],
    ));

    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let mut dropped = false;
    let mut ranged = true;
    let cm = lower_inner_attempt(
        &crate::DirectHelperTable::EMPTY,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
        &[],
        None,
        IrPollModeExits::Off,
        None,
        None,
        false,
        &crate::ir_optimize::StrandedFrames::default(),
        None,
        None,
        false,
        &mut dropped,
        false,
        &mut ranged,
    );
    assert!(!ranged, "allow_snapshot_range=false must not engage snapshot ranging");
    assert!(
        cm.is_some(),
        "unranged retry with keep_deopt_image=false must succeed cleanly"
    );
}

#[test]
fn fused_index_and_and_add_do_not_latch_unallocated_value_in_lower_data_node_tracked() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let arr_c = g.add(Op::Const(0x1000_0000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: None,
            static_field: None,
        },
    );
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![p0, one], Some(4));
    let and = g.add(Op::And, IrType::Int, vec![add, mask], Some(8));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![c, m, arr_c, and],
        Some(12),
    );
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![c, elem], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![p0, arr_c, one, mask, add, and, elem];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.elided_byte_mask_ands.clear();
    lo.elide_unnamed_homes_on = true;

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[and as usize], Some((add, 63)));
    assert_eq!(lo.fused_index_add[add as usize], Some((p0, 1)));

    lo.cur_lower_block = 0;
    lo.lower_data_node_tracked(add);
    lo.lower_data_node_tracked(and);
    assert!(
        lo.take_latched_bailout().is_none(),
        "fused_index_and / fused_index_add with dropped home must not latch UnallocatedValue"
    );
}

#[test]
fn const_null_ref_imm_store_records_own_home_written_for_block_lazy_clear() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let st = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![c, m, arr, idx, null_ref],
        Some(4),
    );
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![c, st], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, idx, null_ref, st];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    let home = lo
        .planned_slot_off(null_ref)
        .expect("Ref Const(0) must have a planned home slot");
    lo.home_dropped = vec![false; n];
    lo.own_home_written = vec![0; n];
    lo.block_lazy_clear = vec![home as i16];
    lo.block_lazy_writers = vec![(null_ref, home)];

    lo.cur_lower_block = 0;
    lo.lower_data_node_tracked(null_ref);
    lo.verify_block_lazy_clear_writes();
    assert!(
        lo.take_latched_bailout().is_none(),
        "Ref Const(0) immediate store must record own_home_written for block_lazy_clear"
    );
}

/// `Si[x & 255]` where `x` has a register but is read back from its home, and
/// a node between the `And` and the load reuses `x`'s home colour (slot
/// liveness ended `x` at the `And`). Fusing the `And` into the load would read
/// that home after it was overwritten: BouncyCastle `AESEngine.decryptBlock`
/// returned a wrong last-round byte. The fusion must be refused.
#[test]
fn fused_index_and_refuses_when_a_later_node_reuses_the_gpr_value_home_colour() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let arr = g.add(Op::Const(0x1000_0000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0x1000_0000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(256),
            static_field: None,
        },
    );
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let mask = g.add(Op::Const(255), IrType::Int, vec![], Some(0));
    let x = g.add(Op::Xor, IrType::Int, vec![p0, p1], Some(4));
    let and = g.add(Op::And, IrType::Int, vec![x, mask], Some(8));
    let mid = g.add(Op::Or, IrType::Int, vec![p0, p1], Some(10));
    let elem = g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![c, m, arr, and], Some(12));
    let sum = g.add(Op::Add, IrType::Int, vec![mid, elem], Some(14));
    g.entry = s;
    g.exit = g.add(Op::Return, IrType::Void, vec![c, sum], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![p0, p1, arr, mask, x, and, mid, elem, sum];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    plan.node_color[x as usize] = Some(40);
    plan.node_color[mid as usize] = Some(40);
    let plan_leak = Box::leak(Box::new(plan));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    const R8: u8 = 8;
    const R13: u8 = 13;
    lo.gp_reg_of[x as usize] = Some(R8);
    lo.gp_reg_of[mid as usize] = Some(R13);
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.elided_byte_mask_ands.clear();
    lo.elide_unnamed_homes_on = true;

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[and as usize], None);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn whole_heap_card_mark_with_non_done_fallthrough_never_falls_into_legacy_tail_on_dirty_card() {
    #[repr(C, align(64))]
    struct Obj([u8; 160]);
    let shift = cratonvm_types::CARD_SHIFT as u8;
    let dirty = crate::x64::CARD_DIRTY_BYTE;
    let clean = dirty ^ 0xFF;
    let mut obj = Box::new(Obj([0; 160]));
    obj.0[cratonvm_types::GC_FLAGS_BYTE_OFFSET] =
        cratonvm_types::GC_FLAG_OLD_GEN | cratonvm_types::GC_FLAG_COMPACT;
    // Populate fake legacy num_slots = 8 at +8 so a buggy fallthrough into the
    // legacy cell tail would pass the bounds test, clobber +0x50/+0x58, and
    // loop back to `post` forever.
    obj.0[cratonvm_types::NUM_SLOTS_OFFSET..cratonvm_types::NUM_SLOTS_OFFSET + 4]
        .copy_from_slice(&8u32.to_le_bytes());
    let base = obj.0.as_ptr() as usize;
    let hull_lo = ((base >> shift) << shift) - (8 << shift);
    let mut cards = vec![clean; 128];
    let expected_card = (base - hull_lo) >> shift;
    cards[expected_card] = dirty; // already-dirty card triggers the fallthrough bug
    let view = fake_hull_view(hull_lo, &mut cards);
    let view_addr = (&*view as *const FakeHullView) as usize;

    let mut lo = bare_lowerer();
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    let start = lo.buf.pos();
    // fn(obj, val) -> void; map to RAX=obj, RDX=val, CL=flags byte.
    #[cfg(windows)]
    lo.buf.emit(&[0x48, 0x89, 0xC8]); // MOV RAX, RCX ; RDX already arg1
    #[cfg(not(windows))]
    lo.buf.emit(&[0x48, 0x89, 0xF8, 0x48, 0x89, 0xF2]); // MOV RAX, RDI ; MOV RDX, RSI
    lo.buf.emit(&[0x0F, 0xB6, 0x48, cratonvm_types::GC_FLAGS_BYTE_OFFSET as u8]); // MOVZX ECX, byte [RAX + flags]
    lo.buf
        .emit(&[0xF6, 0xC1, cratonvm_types::GC_FLAG_COMPACT]); // TEST CL, COMPACT
    let legacy_shape = lo.emit_jcc_rel32(0x84);
    let cell_off: i32 = 0x28;
    lo.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + 0x28], RDX
    lo.buf.emit(&cell_off.to_le_bytes());
    let post = lo.buf.pos();
    let (mut to_helper, mut done) = (Vec::new(), Vec::new());
    lo.emit_ir_whole_heap_card_mark(view_addr, shift, None, &mut to_helper, &mut done, false);
    // Emit UD2 right where `emit_putfield_legacy_shape_and_jmp_back` sits so any
    // fallthrough on a dirty card traps immediately instead of silently passing.
    lo.patch_rel32_to_here(legacy_shape);
    lo.buf.emit(&[0x0F, 0x0B]); // UD2
    for p in to_helper {
        lo.patch_rel32_to_here(p);
    }
    let _ = post;
    for p in done {
        lo.patch_rel32_to_here(p);
    }
    lo.bind_deferred_card_tails_to_here();
    lo.buf.emit(&[0xC3]); // RET
    lo.emit_deferred_card_tails();
    assert!(!lo.buf.overflowed() && lo.deferred_card_tails.is_empty());
    lo.buf.finalize();

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let f = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn(u64, u64)>(lo.buf.as_ptr().add(start))
    };
    // 1. Old compact receiver on an ALREADY-DIRTY card must jump to `done`, not fall into UD2.
    f(base as u64, 0xCAFE_BABE_1234_5678);
    assert_eq!(
        u64::from_le_bytes(obj.0[0x28..0x30].try_into().unwrap()),
        0xCAFE_BABE_1234_5678
    );
    assert_eq!(
        u64::from_le_bytes(obj.0[0x50..0x58].try_into().unwrap()),
        0,
        "compact store must never clobber legacy cell offsets"
    );
    // 2. Old compact receiver on a CLEAN card must dirty the card and also jump to `done`.
    cards[expected_card] = clean;
    f(base as u64, 0xDEAD_BEEF_0000_0001);
    assert_eq!(cards[expected_card], dirty);
}

#[test]
fn aastore_covariance_known_safe_accepts_load_static_exact_component() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(
        Op::LoadStatic {
            class_id: 10,
            field_index: 2,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(1),
    );
    g.const_ref_meta.insert(
        0x1000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(77),
            prim_array_tag: None,
            array_length: Some(64),
            static_field: Some((10, 2)),
        },
    );
    g.exact_array_components.insert(77, 88);
    let elem = g.add(
        Op::New {
            class_id: 88,
            num_fields: 1,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(5),
    );
    assert!(aastore_covariance_known_safe(&g, arr, elem));
}

#[test]
fn gp_load_index_rcx_reuses_submask_without_reloading_lea() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let iv = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let m63 = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let m7 = g.add(Op::Const(7), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(2));
    let and63 = g.add(Op::And, IrType::Int, vec![add, m63], Some(4));
    let and7 = g.add(Op::And, IrType::Int, vec![add, m7], Some(6));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, and7], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let n = g_leak.nodes.len();
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[iv as usize] = Some(3); // RBX
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_live[iv as usize] = true;
    lo.gp_reg_owner = [None; 16];
    lo.gp_reg_owner[3] = Some(iv);

    let start_pos = lo.buf.pos();
    lo.emit_fused_index_rcx(add, 63);
    let mid_pos = lo.buf.pos();
    lo.emit_fused_index_rcx(add, 7);
    let second_bytes = &lo.buf.as_slice()[mid_pos..];
    assert!(mid_pos > start_pos);
    // Second submask emission should only be `AND ECX, 7` (3 bytes: 83 E1 07), no second `LEA`.
    assert_eq!(second_bytes, &[0x83, 0xE1, 0x07]);
}
