// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::IrBuilder;

#[test]
fn a_successful_epoch_guard_also_covers_entry_reference_parameters() {
    // int f(A a, B b, int x) { int y=a.x; Object later=b.ref; return y+b.y+x; }
    let code = [
        0x2a, 0xb4, 0, 1, 0x2b, 0xb4, 0, 2, 0x57, 0x2b, 0xb4, 0, 3, 0x60, 0x1c, 0x60, 0xac,
    ];
    let mut b = IrBuilder::new(3, 3);
    b.set_param_types(&[IrType::Ref, IrType::Ref, IrType::Int]);
    b.set_field_info(HashMap::from([
        (1, (0, b'I')),
        (5, (1, b'L')),
        (10, (2, b'I')),
    ]));
    let g = Box::leak(Box::new(
        b.build(&code, code.len())
            .expect("parameter and later-reference graph"),
    ));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let param = |n| {
        g.nodes
            .iter()
            .position(|node| node.op == Op::Param(n))
            .unwrap() as NodeId
    };
    let [a, b, int] = [param(0), param(1), param(2)];
    let first = g
        .nodes
        .iter()
        .position(|node| node.bytecode_pc == Some(1) && node.op == Op::Load(MemKind::Int))
        .unwrap() as NodeId;
    let later = g
        .nodes
        .iter()
        .position(|node| {
            node.bytecode_pc == Some(5)
                && node.ty == IrType::Ref
                && node.op == Op::Load(MemKind::Ref)
        })
        .unwrap() as NodeId;
    let second = g
        .nodes
        .iter()
        .position(|node| node.bytecode_pc == Some(10) && node.op == Op::Load(MemKind::Int))
        .unwrap() as NodeId;
    for (deopt, can_trap) in [(false, true), (true, false), (true, true)] {
        let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
        lo.layout_guard_deopt_on = deopt;
        lo.layout_guard_lone_pcs.insert(1);
        lo.layout_guard_lone_sites = None;
        lo.cur_def = Some(first);
        lo.cur_bci = 1;
        lo.cur_node_pc = Some(1);
        for p in [a, b, int] {
            lo.alloc_slot(p);
        }
        let block = lo.field_proof_block().unwrap();
        assert!(
            lo.field_site_may_trap(1, true),
            "fixture must support the real deopting guard"
        );
        let rejoin = lo.emit_field_layout_guard(a, 1, can_trap);
        assert!(lo.take_latched_bailout().is_none());
        if !deopt || !can_trap {
            assert!(
                rejoin.is_some(),
                "a helper rejoin establishes no global witness"
            );
            assert!(lo.layout_proven.is_empty());
            continue;
        }
        assert!(rejoin.is_none());
        assert!(
            lo.field_proof_holds(&lo.layout_proven, a, block, false),
            "the base proof is the premise"
        );
        assert!(
            lo.field_proof_holds(&lo.layout_proven, b, block, false),
            "an entry Ref already existed before the successful epoch read"
        );
        assert!(
            !lo.field_proof_holds(&lo.layout_proven, later, block, false),
            "a later field read could obtain an object published after a replacement"
        );
        assert!(
            !lo.layout_proven.iter().any(|&(node, _)| node == int),
            "an integer parameter is not a receiver proof"
        );
        let before = lo.buf.pos();
        lo.cur_def = Some(second);
        lo.cur_bci = 10;
        lo.cur_node_pc = Some(10);
        assert!(lo.emit_field_layout_guard(b, 10, true).is_none());
        assert_eq!(
            lo.buf.pos(),
            before,
            "the second entry receiver needs no repeated epoch compare"
        );
        assert!(
            lo.compact_proven.is_empty(),
            "epoch validity says nothing about compactness or nullness"
        );
    }
}

#[test]
fn dominating_exact_class_and_str_coder_load_skip_redundant_compact_checks() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], None);
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![s], None);
    let cls = g.add(Op::ExactClassIs { class_id: 42 }, IrType::Int, vec![recv], Some(1));
    let _gd = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![c, cls], Some(1));
    let use_node = g.add(Op::Return, IrType::Void, vec![c, recv], Some(2));
    g.exit = use_node;
    let g = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
    lo.cur_def = Some(use_node);
    let blk = schedule.node_to_block[use_node as usize];
    assert_eq!(lo.dominating_exact_class(recv, blk), Some(42));

    let layout = crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 8,
        value_compact_is_narrow: false,
        value_legacy_offset: 16,
        hash_field_index: 1,
        hash_compact_offset: 12,
        hash_legacy_offset: 24,
        has_coder: true,
        coder_field_index: 2,
        coder_compact_offset: 16,
        coder_legacy_offset: 32,
        coder_compact_is_byte: true,
        string_class_id: 42,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: None,
    };
    let compact_test = [
        0xF6,
        0x40,
        cratonvm_types::GC_FLAGS_BYTE_OFFSET as u8,
        cratonvm_types::GC_FLAG_COMPACT,
    ];

    let start_unproven = lo.buf.pos();
    lo.emit_str_coder_load(&layout, false);
    let bytes_unproven = lo.buf.as_slice()[start_unproven..].to_vec();
    assert!(bytes_unproven.windows(compact_test.len()).any(|w| w == compact_test.as_slice()));

    let start_proven = lo.buf.pos();
    lo.emit_str_coder_load(&layout, true);
    let bytes_proven = lo.buf.as_slice()[start_proven..].to_vec();
    assert!(bytes_proven.len() < bytes_unproven.len());
    assert!(!bytes_proven.windows(compact_test.len()).any(|w| w == compact_test.as_slice()));
}

#[test]
fn small_scalar_fill_emits_gpr_stores_without_vzeroupper() {
    let mut g = Graph::empty(0);
    let s = g.add(Op::Start, IrType::Control, vec![], None);
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], None);
    let val = g.add(Op::Const(-1), IrType::Int, vec![], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c, val], Some(0));
    let g = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
    let start = lo.buf.pos();
    lo.emit_small_scalar_fill(val, 4);
    let emitted = &lo.buf.as_slice()[start..];
    let store_count = emitted.windows(4).filter(|w| w == &[0x44, 0x89, 0x4C, 0x90]).count();
    assert_eq!(store_count, 3, "1..=3 element unroll emits three i32 GPR stores");
    assert!(!emitted.windows(3).any(|w| w == &[0xC5, 0xF8, 0x77]), "must not emit VZEROUPPER");
}

#[test]
fn wave2_skip_elided_exact_class_is_and_exact_if_nonnull_proves_unbox() {
    let mut g = Graph::empty(1);
    let s = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = s;
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![s], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![s], Some(0));
    g.exact_if_nonnull.insert(recv, 42);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null_ref], Some(1));
    let _g0 = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![c, ne], Some(1));
    let cls = g.add(Op::ExactClassIs { class_id: 42 }, IrType::Int, vec![recv], Some(2));
    let g1 = g.add(Op::Guard { bci: 2 }, IrType::Void, vec![c, cls], Some(2));
    let u = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 42,
        },
        IrType::Int,
        vec![c, m, recv],
        Some(3),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c, u], Some(4));

    let g = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let elision = crate::ir_check_elim::analyze(g, schedule);
    assert!(
        elision.guard_elided(g1),
        "Guard(Cmp(Ne, recv, null)) + exact_if_nonnull must elide Guard(ExactClassIs)"
    );

    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
    lo.check_elision = elision;
    lo.deopt_named = vec![false; g.nodes.len()];
    lo.deopt_named_reachable = vec![false; g.nodes.len()];
    assert!(
        lo.skip_exact_class_is(cls),
        "ExactClassIs feeding only an elided Guard must skip emission"
    );

    lo.cur_lower_block = 0;
    lo.cur_def = Some(u);
    let blk = lo.field_proof_block().unwrap();
    assert_eq!(lo.dominating_exact_class(recv, blk), Some(42));
    assert!(lo.unbox_exact_class_proven(recv, 42));
}

#[test]
fn entry_layout_epoch_hoists_when_bci_zero_snapshot_pruned_with_cat2_param() {
    // static int f(long usedCat2, P p, int n):
    //   int s = (int) usedCat2; int i = 0; while (i < n) { s += p.x; i++; } return s;
    // Locals: 0..1 = long param 0, 2 = Ref param 1 (p), 3 = int param 2 (n), 4 = s, 5 = i.
    let code: [u8; 32] = [
        0x1E, 0x88, 0x36, 0x04, // 0: lload_0 ; l2i ; istore 4
        0x03, 0x36, 0x05, // 4: iconst_0 ; istore 5
        0x15, 0x05, // 7: iload 5
        0x15, 0x03, // 9: iload_3
        0xA2, 0x00, 0x12, // 11: if_icmpge +18 -> 29
        0x15, 0x04, // 14: iload 4
        0x2C, // 16: aload_2
        0xB4, 0x00, 0x01, // 17: getfield #1
        0x60, // 20: iadd
        0x36, 0x04, // 21: istore 4
        0x84, 0x05, 0x01, // 23: iinc 5, 1
        0xA7, 0xFF, 0xED, // 26: goto -19 -> 7
        0x15, 0x04, // 29: iload 4
        0xAC, // 31: ireturn
    ];
    let mut b = IrBuilder::new(3, 6);
    b.set_param_types(&[IrType::Long, IrType::Ref, IrType::Int]);
    b.set_field_info(HashMap::from([(17, (0, b'I'))]));
    let mut g = b.build(&code, code.len()).expect("loop field graph");
    crate::ea_ir_bridge::ir_prune_unconsumable_snapshots_and_cleanup(&mut g, &[], None);
    assert!(
        !g.safepoints.iter().any(|sp| sp.bci == 0),
        "pruning drops bci=0 snapshot when entry only has pure constants"
    );

    let g: &'static Graph = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 16384);
    lo.num_params = 3;
    lo.num_locals = 6;
    let fs = lo
        .synthesize_entry_frame_state_at_zero()
        .expect("entry frame state synthesized from params");
    assert_eq!(
        fs.locals,
        vec![
            FrameValue::StackSlotLong(-8),
            FrameValue::Undefined,
            FrameValue::StackSlotRef(-16),
            FrameValue::StackSlot(-24),
            FrameValue::Undefined,
            FrameValue::Undefined,
        ]
    );

    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.getfield = 0x5555_0000;
    helpers.read_bounds_addr = 0x1000;
    let compact = HashMap::from([((17usize, false), (8u32, false, b'I'))]);
    let cm = lower_inner_with_array_list(
        &crate::DirectHelperTable::EMPTY,
        g,
        sched,
        3,
        6,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("lowering succeeds with synthesized entry epoch guard");

    let has_entry_epoch = cm
        ._deopt_point_boxes
        .iter()
        .any(|p| p.bci == 0 && p.reason == DeoptReason::ClassLoading);
    assert!(
        has_entry_epoch,
        "entry bci=0 ClassLoading epoch guard must be emitted even after bci=0 snapshot prune",
    );
    let (epoch_addr, _) = cratonvm_types::layout_replace_epoch_guard();
    let mut epoch_loads = 0usize;
    let mut has_compact_load = false;
    let mut dec = iced_x86::Decoder::with_ip(
        64,
        cm._buffer.as_slice(),
        cm._buffer.as_ptr() as u64,
        iced_x86::DecoderOptions::NONE,
    );
    while dec.can_decode() {
        let insn = dec.decode();
        if !epoch_addr.is_null() {
            if insn.mnemonic() == iced_x86::Mnemonic::Cmp
                && insn.op0_kind() == iced_x86::OpKind::Memory
                && insn.memory_displacement64() == epoch_addr as u64
            {
                epoch_loads += 1;
            } else if insn.mnemonic() == iced_x86::Mnemonic::Mov
                && insn.op1_kind() == iced_x86::OpKind::Immediate64
                && insn.immediate64() == epoch_addr as u64
            {
                epoch_loads += 1;
            }
        }
        if matches!(insn.mnemonic(), iced_x86::Mnemonic::Mov | iced_x86::Mnemonic::Movsxd)
            && insn.op0_kind() == iced_x86::OpKind::Register
            && insn.op1_kind() == iced_x86::OpKind::Memory
            && !matches!(insn.memory_base(), iced_x86::Register::RBP | iced_x86::Register::RSP | iced_x86::Register::None)
            && insn.memory_displacement64() == 8
        {
            has_compact_load = true;
        }
    }
    if !epoch_addr.is_null() {
        assert_eq!(epoch_loads, 1, "exactly one hoisted layout_epoch check at entry, zero in loop");
    }
    assert!(has_compact_load, "compact getfield must lower inline at disp 8");
}

#[test]
fn zgc_plain_proven_ref_load_elides_repeat_unarmed_check_in_block() {
    // Object f(Node n, Object v):
    //   n.a; n.b; n.a = v; return n.c;
    // bci: 0 aload_0, 1 getfield #1, 4 pop, 5 aload_0, 6 getfield #2, 9 pop,
    //      10 aload_0, 11 aload_1, 12 putfield #1, 15 aload_0, 16 getfield #3, 19 areturn
    let code: [u8; 20] = [
        0x2A, 0xB4, 0x00, 0x01, 0x57, 0x2A, 0xB4, 0x00, 0x02, 0x57, 0x2A, 0x2B, 0xB5, 0x00, 0x01,
        0x2A, 0xB4, 0x00, 0x03, 0xB0,
    ];
    let mut b = IrBuilder::new(2, 2);
    b.set_param_types(&[IrType::Ref, IrType::Ref]);
    b.set_field_info(HashMap::from([
        (1, (0, b'L')),
        (6, (1, b'L')),
        (12, (0, b'L')),
        (16, (2, b'L')),
    ]));
    let g = Box::leak(Box::new(b.build(&code, code.len()).expect("ref loads graph")));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));

    let find_pc = |op_check: fn(&Op) -> bool, pc: usize| -> NodeId {
        g.nodes
            .iter()
            .position(|n| n.bytecode_pc == Some(pc) && op_check(&n.op))
            .expect("node at pc") as NodeId
    };
    let l1 = find_pc(|op| matches!(op, Op::Load(MemKind::Ref)), 1);
    let l2 = find_pc(|op| matches!(op, Op::Load(MemKind::Ref)), 6);
    let st = find_pc(|op| matches!(op, Op::Store(MemKind::Ref)), 12);
    let l3 = find_pc(|op| matches!(op, Op::Load(MemKind::Ref)), 16);

    let armed_cell: &'static std::sync::atomic::AtomicU8 =
        Box::leak(Box::new(std::sync::atomic::AtomicU8::new(0)));
    let armed_addr = (armed_cell as *const std::sync::atomic::AtomicU8) as usize;
    let mut lo = super::tests::lowerer_over(g, sched, plan, 16384);
    lo.zgc_fused_gate = Some(0x1111_0000);
    lo.direct_helpers.zgc_read_barrier_armed_addr = armed_addr;
    let b1 = sched.node_to_block[l1 as usize];
    assert_eq!(sched.node_to_block[l2 as usize], b1);
    assert_eq!(sched.node_to_block[st as usize], b1);
    assert_eq!(sched.node_to_block[l3 as usize], b1);
    lo.cur_lower_block = b1;

    let count_armed_checks = |bytes: &[u8]| -> usize {
        if let Ok(disp32) = i32::try_from(armed_addr) {
            let mut pat = vec![0x80, 0x3C, 0x25];
            pat.extend_from_slice(&disp32.to_le_bytes());
            pat.push(0);
            bytes.windows(pat.len()).filter(|w| *w == pat.as_slice()).count()
        } else {
            let mut pat = vec![0x49, 0xBB];
            pat.extend_from_slice(&(armed_addr as u64).to_le_bytes());
            bytes.windows(pat.len()).filter(|w| *w == pat.as_slice()).count()
        }
    };

    lo.cur_def = Some(l1);
    let p1 = lo.buf.pos();
    lo.emit_zgc_plain_proven_ref_load(RAX, 16, RDX, 1);
    assert_eq!(count_armed_checks(&lo.buf.as_slice()[p1..]), 1);
    assert!(lo.block_cse_zgc_unarmed_checked());

    // Second trapping load in same block skips the armed check (uses cached proof),
    // and when dst == receiver, loads via R11 before testing bit 63.
    lo.cur_def = Some(l2);
    let p2 = lo.buf.pos();
    lo.emit_zgc_plain_proven_ref_load(RAX, 24, RAX, 6);
    let b2 = &lo.buf.as_slice()[p2..];
    assert_eq!(count_armed_checks(b2), 0);
    assert!(
        b2.windows(3).any(|w| w == [0x4D, 0x85, 0xDB]), // TEST R11, R11
        "dst == receiver must load into R11 and test bit 63 before overwriting receiver"
    );

    // Intervening store invalidates block CSE proof; third load sees cleared proof and re-emits the check.
    lo.cur_def = Some(l3);
    assert!(!lo.block_cse_zgc_unarmed_checked());
    let p3 = lo.buf.pos();
    lo.emit_zgc_plain_proven_ref_load(RAX, 32, RDX, 16);
    assert_eq!(count_armed_checks(&lo.buf.as_slice()[p3..]), 1);
}

#[test]
fn helper_fallback_binds_deferred_card_tails_and_unbound_tail_bails() {
    let mut g = Graph::empty(3);
    let s = g.add(Op::Start, IrType::Control, vec![], None);
    let c = g.add(Op::Proj(0), IrType::Control, vec![s], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![s], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![s], None);
    let val = g.add(Op::Param(2), IrType::Ref, vec![s], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c], None);
    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));

    let mut lo = super::tests::lowerer_over(g, sched, plan, 16384);
    let clean = lo.emit_jcc_rel32(0x85);
    lo.deferred_card_tails.push(super::DeferredCardTail {
        clean,
        done: None,
        view_addr: 0,
        card_shift: 9,
        card_reg: R11,
        old_proven: true,
        summary: false,
        lo: 0,
        idx_in_rax: false,
        idx_in_rcx: false,
        null_check_reg: RDX,
        preserve_r8: false,
        preserve_r9: false,
        restore_gen_tlab_r10: None,
        restore_gen_cursor_r9: None,
    });
    let inline_done = lo.emit_jmp_rel32();
    lo.emit_ref_array_store_helper_fallback(0, arr, idx, val, vec![inline_done], None, false);
    assert_eq!(lo.deferred_card_tails.len(), 1);
    assert!(
        lo.deferred_card_tails[0].done.is_some(),
        "helper fallback must bind pending deferred card tails to its own join"
    );

    let mut lo_bad = super::tests::lowerer_over(g, sched, plan, 16384);
    lo_bad.deferred_card_tails.push(super::DeferredCardTail {
        clean: 0,
        done: None,
        view_addr: 0,
        card_shift: 9,
        card_reg: R11,
        old_proven: true,
        summary: false,
        lo: 0,
        idx_in_rax: false,
        idx_in_rcx: false,
        null_check_reg: RDX,
        preserve_r8: false,
        preserve_r9: false,
        restore_gen_tlab_r10: None,
        restore_gen_cursor_r9: None,
    });
    lo_bad.emit_deferred_card_tails();
    assert!(
        lo_bad.latched_bailout.borrow().is_some(),
        "unbound deferred card tail must latch a bailout instead of skipping silently"
    );
}

#[test]
fn deferred_card_tail_with_non_r11_card_reg_copies_to_r11_before_clean_write() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(0));
    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));

    let mut lo = super::tests::lowerer_over(g, sched, plan, 16384);
    let clean = lo.emit_jcc_rel32(0x85);
    let done = lo.emit_jmp_rel32();
    lo.deferred_card_tails.push(super::DeferredCardTail {
        clean,
        done: Some(done),
        view_addr: 0,
        card_shift: 9,
        old_proven: true,
        summary: false,
        lo: 0,
        card_reg: 14, // R14
        idx_in_rax: false,
        idx_in_rcx: false,
        null_check_reg: RDX,
        preserve_r8: false,
        preserve_r9: false,
        restore_gen_tlab_r10: None,
        restore_gen_cursor_r9: None,
    });
    let tail_start = lo.buf.pos();
    lo.emit_deferred_card_tails();
    let tail_bytes = &lo.buf.as_slice()[tail_start..];
    // Must copy R14 -> R11 (`4D 89 F3`) before emitting the `[R11 + R10]` clean write.
    assert!(
        tail_bytes.windows(3).any(|w| w == [0x4D, 0x89, 0xF3]),
        "deferred card tail with card_reg=R14 must copy R14 to R11"
    );
}

#[test]
fn proven_establish_implicit_null_records_load_site_when_compact_trap_skipped() {
    crate::implicit_null::note_fault_handler_installed();
    // Object f(A a) { return a.ref; }
    let code = [0x2a, 0xb4, 0, 1, 0xb0];
    let mut b = IrBuilder::new(1, 1);
    b.set_param_types(&[IrType::Ref]);
    b.set_field_info(HashMap::from([(1, (0, b'L'))]));
    let mut g = b.build(&code, code.len()).expect("ref getfield graph");
    g.proven_compact_withdrawn_pcs = Some(Default::default());
    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));

    let p0 = g
        .nodes
        .iter()
        .position(|n| n.op == Op::Param(0))
        .expect("param 0") as NodeId;
    let load = g
        .nodes
        .iter()
        .position(|n| n.bytecode_pc == Some(1) && matches!(n.op, Op::Load(MemKind::Ref)))
        .expect("load at pc=1") as NodeId;
    let block = sched.node_to_block[load as usize];

    let mut lo = super::tests::lowerer_over(g, sched, plan, 16384);
    lo.cur_lower_block = block;
    lo.cur_def = Some(load);
    lo.cur_bci = 1;
    lo.cur_node_pc = Some(1);
    lo.g1_barrier_addr = 1;
    lo.read_bounds_addr = 1;
    lo.opcost_mark_block_compact_checked(p0);
    let slot = lo.alloc_slot(load);
    lo.emit_proven_receiver_getfield(
        ProvenReceiverMode::Establish,
        1,
        IrType::Ref,
        p0,
        0,
        slot,
        b'L',
        16,
        false,
        None,
    );
    lo.emit_deferred_getfield_tails_with_fault_entries();

    if crate::implicit_null::active() {
        let &(site, _recovery) = lo
            .page_poll_sites
            .first()
            .expect("implicit-null load with skipped compact trap must register a recovery site");
        let bytes = &lo.buf.as_slice()[site..];
        let mut dec = iced_x86::Decoder::new(64, bytes, iced_x86::DecoderOptions::NONE);
        let insn = dec.decode();
        assert_eq!(insn.mnemonic(), iced_x86::Mnemonic::Mov);
        assert_eq!(insn.memory_displacement64(), 16);
    }
}
