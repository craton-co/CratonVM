// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

fn lowerer_for_graph(g: Graph, buf_cap: usize) -> Lowerer<'static> {
    let graph: &'static Graph = Box::leak(Box::new(g));
    let schedule: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(graph)));
    let plan: &'static SlotPlan = Box::leak(Box::new(plan_slots(graph, schedule, None)));
    let empty: &'static HashMap<usize, bool> = Box::leak(Box::new(HashMap::new()));
    let no_direct: &'static HashMap<usize, (usize, bool)> = Box::leak(Box::new(HashMap::new()));
    let no_ic: &'static HashMap<usize, (usize, usize)> = Box::leak(Box::new(HashMap::new()));
    let no_compact: &'static HashMap<(usize, bool), (u32, bool, u8)> =
        Box::leak(Box::new(HashMap::new()));
    let no_frame_sites: &'static crate::ir::IrInlineFrameSites =
        Box::leak(Box::new(crate::ir::IrInlineFrameSites::default()));
    // SAFETY: `JitRuntimeHelpers` is `#[repr(C)]` of word-sized fields.
    let helpers: &'static JitRuntimeHelpers = Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let buf = ExecutableBuffer::new(buf_cap).expect("executable buffer");
    Lowerer::new(
        graph,
        schedule,
        buf,
        0,
        2,
        plan,
        helpers,
        empty,
        &[],
        None,
        no_direct,
        no_ic,
        no_compact,
        no_frame_sites,
    )
}

fn test_lowerer(buf_cap: usize) -> Lowerer<'static> {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Const(1), IrType::Int, vec![], None);
    let val = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));
    let _ = (arr, idx, val);
    lowerer_for_graph(g, buf_cap)
}

#[test]
fn gated_aastore_serial_checks_pre_once_and_uses_rip_relative_when_in_reach() {
    let mut lo = test_lowerer(4096);
    let base = lo.buf.as_ptr() as usize;
    // Out-of-reach gate addresses check single emission of `pre` via `MOV R10, imm64`
    // so cached biased card base in `R11` survives pre-gate checks.
    let pre_far = base.wrapping_add(0x1_0000_0000);
    let post_far = pre_far + 8;
    let floor_far = pre_far + 16;
    let view = Box::leak(Box::new([0usize; 32])).as_ptr() as usize;
    lo.ref_store_gates = Some((pre_far, post_far, floor_far));
    lo.ref_store_post_skip_mask = None;
    lo.zgc_fused_gate = None;
    lo.ir_card_view = Some((view, true));
    let arr = 2;
    let idx = 3;
    let val = 4;
    let before = lo.buf.pos();
    let _ = lo.emit_gated_ir_aastore((pre_far, post_far, floor_far), arr, idx, val, false, false);
    let bytes = &lo.buf.as_slice()[before..];
    let mut mov_pre = vec![0x49, 0xBA];
    mov_pre.extend_from_slice(&(pre_far as u64).to_le_bytes());
    let pre_count = bytes
        .windows(mov_pre.len())
        .filter(|w| *w == mov_pre.as_slice())
        .count();
    assert_eq!(
        pre_count, 1,
        "Serial gated aastore must test `pre` only once"
    );

    // In-reach addresses emit RIP-relative `CMP byte [RIP+disp32], 0` and `CMP CL, [RIP+disp32]`.
    let b2 = lo.buf.pos();
    let near = base + b2 + 0x100;
    lo.emit_ir_gate_byte_zero_cmp(near);
    let gbytes = &lo.buf.as_slice()[b2..];
    assert_eq!(&gbytes[..2], &[0x80, 0x3D]);
    assert_eq!(gbytes.len(), 7);

    let b3 = lo.buf.pos();
    let near_floor = base + b3 + 0x100;
    lo.emit_ir_cmp_cl_mem_byte(near_floor);
    let fbytes = &lo.buf.as_slice()[b3..];
    assert_eq!(&fbytes[..2], &[0x3A, 0x0D]);
    assert_eq!(fbytes.len(), 6);
}

#[test]
fn alloc_prefetch_skipped_for_small_const_allocations() {
    let count_prefetch = |b: &[u8]| {
        b.windows(3)
            .filter(|w| *w == [0x0F, 0x0D, 0x88] || *w == [0x0F, 0x18, 0x80])
            .count()
    };
    let obj_plan = |num_fields: usize| crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        post_init: 0x1000,
        context_off: 16,
        class_id: 7,
        num_fields,
        announce: 0,
        skip_post_init: true,
        register_first: 0,
        post_init_helper_first: false,
    };
    let mut small_obj = ExecutableBuffer::new(1024).unwrap();
    assert!(crate::runtime_lowering::emit_inline_tlab_new_ir(
        &mut small_obj,
        &obj_plan(1),
        0x2000,
        0
    )
    .is_some());
    assert!(
        !crate::runtime_lowering::ir_alloc_prefetch_enabled()
            || count_prefetch(small_obj.as_slice()) == 1,
        "total <= 64 emits 1-line prefetch"
    );

    let mut big_obj = ExecutableBuffer::new(1024).unwrap();
    assert!(crate::runtime_lowering::emit_inline_tlab_new_ir(
        &mut big_obj,
        &obj_plan(10),
        0x2000,
        0
    )
    .is_some());
    assert!(
        !crate::runtime_lowering::ir_alloc_prefetch_enabled()
            || count_prefetch(big_obj.as_slice())
                == crate::runtime_lowering::IR_ALLOC_PREFETCH_INSTANCE_LINES as usize,
        "total > 64 keeps multi-line instance prefetch"
    );

    let arr_plan = |const_length: Option<u32>| crate::runtime_lowering::InlineTlabArrayPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        context_off: 16,
        atype: 10, // T_INT
        length_off: 32,
        announce: 0,
        component_class_id: None,
        const_length,
    };
    let mut small_arr = ExecutableBuffer::new(1024).unwrap();
    assert!(crate::runtime_lowering::emit_inline_tlab_newarray_ir(
        &mut small_arr,
        &arr_plan(Some(4)),
        0x2000,
        0
    )
    .is_some());
    assert!(
        !crate::runtime_lowering::ir_alloc_prefetch_enabled()
            || count_prefetch(small_arr.as_slice()) == 1,
        "new int[4] (<= 64 bytes) emits 1-line prefetch"
    );

    let mut big_arr = ExecutableBuffer::new(1024).unwrap();
    assert!(crate::runtime_lowering::emit_inline_tlab_newarray_ir(
        &mut big_arr,
        &arr_plan(Some(32)),
        0x2000,
        0
    )
    .is_some());
    assert!(
        !crate::runtime_lowering::ir_alloc_prefetch_enabled()
            || count_prefetch(big_arr.as_slice())
                == crate::runtime_lowering::IR_ALLOC_PREFETCH_ARRAY_LINES as usize,
        "new int[32] (> 64 bytes) keeps multi-line array prefetch"
    );
}

/// w7: the reference `aastore`'s index is loaded with the 32-bit `MOV ECX,
/// ...` of `gp_load_index_rcx`, which zero-extends, so no `MOV ECX, ECX`
/// (`89 C9`) precedes any element store of the gated arm.
#[test]
fn gated_aastore_index_load_needs_no_mov_ecx_ecx() {
    let mut lo = test_lowerer(4096);
    let base = lo.buf.as_ptr() as usize;
    let pre = base.wrapping_add(0x1_0000_0000);
    let view = Box::leak(Box::new([0usize; 32])).as_ptr() as usize;
    lo.ref_store_gates = Some((pre, pre + 8, pre + 16));
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.zgc_fused_gate = None;
    for precise in [false, true] {
        lo.ir_card_view = Some((view, precise));
        let before = lo.buf.pos();
        let _ = lo.emit_gated_ir_aastore((pre, pre + 8, pre + 16), 2, 3, 4, false, false);
        let bytes = &lo.buf.as_slice()[before..];
        let stores: Vec<usize> = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == [0x48, 0x89, 0x54, 0xC8] || *w == [0x48, 0x89, 0x94, 0xC8])
            .map(|(i, _)| i)
            .collect();
        assert!(!stores.is_empty(), "the gated arm stores inline");
        for at in stores {
            assert!(
                at < 2 || bytes[at - 2..at] != [0x89, 0xC9],
                "no MOV ECX, ECX before the element store at +{at} (precise={precise})"
            );
        }
    }
}

/// w7: the optimizing tier's inline ZGC `new` uses the TLAB cursor as loaded
/// -- `MOV R11, [R10 + cursor]` is followed directly by the bump's `LEA RAX,
/// [R11 + size]` -- since a ZGC cursor is 8-aligned by construction
/// (`runtime_lowering::zgc_tlab_align_test_enabled`); Generational and G1
/// (`announce == 0`) keep `TEST R11B, 7; JNE .slow`.
#[test]
fn zgc_inline_tlab_new_has_no_cursor_alignment_test() {
    let plan = |announce: usize| crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        post_init: 0x1000,
        context_off: 16,
        class_id: 7,
        num_fields: 2,
        announce,
        skip_post_init: true,
        register_first: 0,
        post_init_helper_first: false,
    };
    let after_cursor_load = |announce: usize| {
        let mut buf = ExecutableBuffer::new(1024).unwrap();
        assert!(crate::runtime_lowering::emit_inline_tlab_new_ir(
            &mut buf,
            &plan(announce),
            0x2000,
            0
        )
        .is_some());
        let code = buf.as_slice().to_vec();
        let load = [0x4D, 0x8B, 0x9A, 16, 0, 0, 0]; // MOV R11, [R10 + 16]
        let at = code
            .windows(load.len())
            .position(|w| w == load)
            .expect("the cursor load");
        code[at + load.len()..at + load.len() + 4].to_vec()
    };
    assert_eq!(
        &after_cursor_load(0x3000)[..3],
        &[0x49, 0x8D, 0x83],
        "ZGC: LEA RAX, [R11 + disp32] right after the load"
    );
    if crate::runtime_lowering::ir_tlab_align_test_any_gc_enabled() {
        assert_eq!(
            after_cursor_load(0),
            vec![0x41, 0xF6, 0xC3, 0x07],
            "Generational / G1: TEST R11B, 7"
        );
    }
}

#[test]
fn zgc_split_new_falls_through_after_cursor_commit_without_jmp() {
    let plan = crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        post_init: 0x1000,
        context_off: 16,
        class_id: 7,
        num_fields: 2,
        announce: 0x3000,
        skip_post_init: false,
        register_first: 0,
        post_init_helper_first: false,
    };
    let mut buf = ExecutableBuffer::new(1024).unwrap();
    let _split = crate::runtime_lowering::emit_inline_tlab_new_ir_split(&mut buf, &plan, 0x2000)
        .expect("zgc split new emits");
    let code = buf.as_slice();
    // Fall-through inline arm ends with `MOV RAX, R11` (`4C 89 D8`) and `BTS` (`48 0F AB 0A`).
    assert!(code.ends_with(&[0x4C, 0x89, 0xD8]));
    assert!(code.windows(4).any(|w| w == [0x48, 0x0F, 0xAB, 0x0A]));
}

#[test]
fn const_newarray_coalesces_len_and_zero_hash_into_qword_store() {
    let plan = crate::runtime_lowering::InlineTlabArrayPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        context_off: 16,
        atype: 10, // T_INT
        component_class_id: None,
        const_length: Some(4),
        announce: 0x3000,
        length_off: 32,
    };
    let mut buf = ExecutableBuffer::new(1024).unwrap();
    let split = crate::runtime_lowering::emit_inline_tlab_newarray_ir_split(&mut buf, &plan, 0x2000)
        .expect("zgc split const newarray emits");
    assert_eq!(split.commit, crate::x64::ZgcAnnounceCommit::Size(32));
    let code = buf.as_slice();
    let mov_qword_len = [0x49, 0xC7, 0x43, cratonvm_types::ARRAY_LENGTH_OFFSET as u8, 4, 0, 0, 0];
    assert!(
        code.windows(mov_qword_len.len()).any(|w| w == mov_qword_len),
        "const_size=4 must coalesce length + zero hash into MOV QWORD [R11+len], 4"
    );
}

#[test]
fn zgc_deferred_aastore_supports_resident_callee_saved_gprs() {
    for (arr_reg, val_reg) in [(12u8, 13u8), (14u8, 15u8)] {
        let mut g = crate::ir::Graph::empty(16);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
        let val = g.add(Op::Param(1), IrType::Ref, vec![start], None);
        let idx = g.add(Op::Const(2), IrType::Int, vec![], None);
        let st = g.add(
            Op::ArrayStore(MemKind::Ref),
            IrType::Memory,
            vec![c0, mem0, arr, idx, val],
            Some(5),
        );
        let _ = st;
        g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

        let n = g.nodes.len();
        let mut lo = lowerer_for_graph(g, 4096);
        lo.alloc_slot(arr);
        lo.alloc_slot(val);
        lo.gp_reg_of = vec![None; n];
        lo.gp_reg_of[arr as usize] = Some(arr_reg);
        lo.gp_reg_of[val as usize] = Some(val_reg);
        let base = lo.buf.as_ptr() as usize;
        let pre = base.wrapping_add(0x1_0000_0000);
        lo.ref_store_gates = Some((pre, pre + 8, pre + 16));
        lo.zgc_fused_gate = Some(pre);
        lo.aastore = 0xdead_beef;
        lo.emit_zgc_aastore_deferred((pre, pre + 8, pre + 16), arr, idx, val, false);
        let err = lo.latched_bailout.borrow().clone();
        assert!(err.is_none(), "arr={arr_reg} val={val_reg} must encode cleanly: {err:?}");
        assert!(!lo.buf.as_slice().is_empty());
    }
}

#[test]
fn sib_deferred_card_mark_reuses_r11_across_sequential_stores() {
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let p1 = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let val = g.add(Op::Param(2), IrType::Ref, vec![start], None);
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let s0 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, mem0, p0, idx0, val],
        Some(4),
    );
    let s1 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, s0, p1, idx0, val],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo = lowerer_for_graph(g, 4096);
    let cards = Box::leak(Box::new([0u8; 64]));
    let summary = Box::leak(Box::new([0u8; 64]));
    let hull_view = Box::leak(Box::new(FakeHullView([0; 32])));
    hull_view.0[0] = 0x5745_4956_4452_4143; // CARD_VIEW_MAGIC
    hull_view.0[32 / 8] = 8; // CARD_VIEW_FLAG_WHOLE_HEAP
    hull_view.0[152 / 8] = 0x1000_0000; // CARD_VIEW_HULL_LO
    hull_view.0[160 / 8] = 64usize << cratonvm_types::CARD_SHIFT; // CARD_VIEW_HULL_LEN
    hull_view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_BUF_NEG
    hull_view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_SUMMARY_NEG
    let view = (hull_view as *const FakeHullView) as usize;
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.ir_card_view = Some((view, true));
    lo.alloc_slot(p0);
    lo.alloc_slot(p1);
    lo.alloc_slot(val);
    let block_idx = lo.schedule.node_to_block[s0 as usize];
    lo.cur_lower_block = block_idx;

    let before = lo.buf.pos();
    let mut done = Vec::new();
    lo.cur_def = Some(s0);
    assert!(lo.emit_ir_whole_heap_card_mark_sib_deferred(view, 9, None, &mut done, true));
    lo.cur_def = Some(s1);
    assert!(lo.emit_ir_whole_heap_card_mark_sib_deferred(view, 9, None, &mut done, true));
    let emitted = &lo.buf.as_slice()[before..];
    // `MOV R11, imm64` is `49 BB ...`; hoisting before s0 means it is emitted only once.
    let mov_r11_count = emitted.windows(2).filter(|w| *w == [0x49, 0xBB]).count();
    assert_eq!(
        mov_r11_count, 1,
        "expected 1 hoisted MOV R11, biased across s0+s1; blk={:?}",
        lo.schedule.blocks[block_idx].nodes
    );
}

#[test]
fn sib_deferred_card_mark_reuses_r11_across_three_sequential_stores() {
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let p1 = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let p2 = g.add(Op::Param(2), IrType::Ref, vec![start], None);
    let val = g.add(Op::Param(3), IrType::Ref, vec![start], None);
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let s0 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, mem0, p0, idx0, val],
        Some(4),
    );
    let s1 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, s0, p1, idx0, val],
        Some(8),
    );
    let s2 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, s1, p2, idx0, val],
        Some(12),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo = lowerer_for_graph(g, 4096);
    let cards = Box::leak(Box::new([0u8; 64]));
    let summary = Box::leak(Box::new([0u8; 64]));
    let hull_view = Box::leak(Box::new(FakeHullView([0; 32])));
    hull_view.0[0] = 0x5745_4956_4452_4143;
    hull_view.0[32 / 8] = 8;
    hull_view.0[152 / 8] = 0x1000_0000;
    hull_view.0[160 / 8] = 64usize << cratonvm_types::CARD_SHIFT;
    hull_view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg();
    hull_view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg();
    let view = (hull_view as *const FakeHullView) as usize;
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.ir_card_view = Some((view, true));
    for p in [p0, p1, p2, val] {
        lo.alloc_slot(p);
    }
    let block_idx = lo.schedule.node_to_block[s0 as usize];
    lo.cur_lower_block = block_idx;

    let before = lo.buf.pos();
    let mut done = Vec::new();
    for s in [s0, s1, s2] {
        lo.cur_def = Some(s);
        assert!(lo.emit_ir_whole_heap_card_mark_sib_deferred(view, 9, None, &mut done, true));
    }
    let emitted = &lo.buf.as_slice()[before..];
    let mov_r11_count = emitted.windows(2).filter(|w| *w == [0x49, 0xBB]).count();
    assert_eq!(
        mov_r11_count, 1,
        "expected R11 biased base reused across all 3 stores"
    );
    // Step 2: `element == None` shifts `RAX` in-place (`SHR RAX, 9` = `48 C1 E8 09`) and compares
    // `[R11 + RAX], 1` (`41 80 3C 03 01`) with no `MOV R10, RAX` on the fast path, while the
    // deferred clean tail emits `MOV R10, RAX` (`49 89 C2`) once before cleaning.
    assert!(emitted.windows(4).any(|w| w == [0x48, 0xC1, 0xE8, 9]));
    assert!(emitted
        .windows(5)
        .any(|w| w == [0x41, 0x80, 0x3C, 0x03, crate::x64::CARD_DIRTY_BYTE]));
    assert!(!emitted.windows(3).any(|w| w == [0x49, 0x89, 0xC2]));
    lo.bind_deferred_card_tails_to_here();
    let tail_start = lo.buf.pos();
    lo.emit_deferred_card_tails();
    let tail_bytes = &lo.buf.as_slice()[tail_start..];
    assert!(
        tail_bytes.windows(3).any(|w| w == [0x49, 0x89, 0xC2]),
        "deferred tail must copy RAX -> R10 before clean write"
    );
}

#[test]
fn zgc_block_cse_announce_survives_int_store_and_zgc_aastore() {
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let n1 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let st_i = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![c0, mem0, n1, idx, idx],
        Some(8),
    );
    let st_a = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![c0, st_i, arr, idx, n1],
        Some(12),
    );
    let n2 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, st_a],
        Some(16),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo = lowerer_for_graph(g, 4096);
    let block_idx = lo.schedule.node_to_block[n1 as usize];
    lo.cur_lower_block = block_idx;
    lo.cur_def = Some(n1);
    lo.block_cse_mark_zgc_announce_valid();
    lo.cur_def = Some(st_i);
    assert!(lo.block_cse_preserve_zgc_announce_on_aastore());
    lo.cur_def = Some(st_a);
    assert!(lo.block_cse_preserve_zgc_announce_on_aastore());
    lo.cur_def = Some(n2);
    assert!(lo.block_cse_zgc_announce_valid());

    // An unsealed primitive Op::Store (e.g., helper fallback) must invalidate.
    let mut g2 = crate::ir::Graph::empty(16);
    let start = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = start;
    let c0 = g2.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g2.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let idx = g2.add(Op::Param(1), IrType::Int, vec![start], None);
    let u_n1 = g2.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let u_st = g2.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![c0, mem0, u_n1, idx, idx],
        Some(8),
    );
    let u_n2 = g2.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, u_st],
        Some(12),
    );
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo2 = lowerer_for_graph(g2, 4096);
    let block2 = lo2.schedule.node_to_block[u_n1 as usize];
    lo2.cur_lower_block = block2;
    lo2.cur_def = Some(u_n1);
    lo2.block_cse_mark_zgc_announce_valid();
    lo2.cur_def = Some(u_n2);
    assert!(!lo2.block_cse_zgc_announce_valid());
}

#[test]
fn armed_newarray_preserves_kept_ref_residency_only_when_frame_block_shared() {
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let na = g.add(
        Op::NewArray {
            element_type: 10,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c0, mem0, len],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo = lowerer_for_graph(g, 4096);
    lo.reloc_emit_on = true;
    lo.shadow_thread_slot_off = 8;
    lo.tlab_cursor_off = 16;
    lo.tlab_end_off = 24;
    lo.newarray = 0x1000;
    lo.zgc_fused_gate = None;
    lo.pending_shadow.clear();
    lo.mir_mode = MirMode::Off;
    lo.cur_bci = 4;
    lo.dead_ref_clear_site = Some((0, 0, na));
    lo.frame_block = vec![-8];
    lo.frame_block_shared = false;
    assert!(
        !lo.node_preserves_kept_ref_residency(na),
        "armed NewArray must reject unshared frame_block"
    );

    if !cratonvm_types::jit_tlab_registration_required() {
        lo.frame_block_shared = true;
        assert!(
            lo.node_preserves_kept_ref_residency(na),
            "armed NewArray should preserve kept-ref residency when frame_block is shared"
        );
    }
}

#[test]
fn cold_lazy_homes_drops_long_home_without_hook_sites() {
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let x = g.add(Op::Param(0), IrType::Long, vec![start], None);
    let y = g.add(Op::Param(1), IrType::Long, vec![start], None);
    let sum = g.add(Op::Add, IrType::Long, vec![x, y], Some(4));
    let res = g.add(Op::Add, IrType::Long, vec![sum, y], Some(8));
    g.exit = g.add(Op::Return, IrType::Long, vec![c0, mem0, res], Some(12));

    let mut lo = lowerer_for_graph(g, 4096);
    let block_idx = lo.schedule.node_to_block[sum as usize];
    let reg = IR_LOWER_LS_GPRS
        .iter()
        .copied()
        .find(|r| !IR_LS_CALLER_SAVED_GPRS.contains(r) && *r != DEOPT_ARG0)
        .expect("callee-saved GPR for cold lazy home test");
    if lo.gp_reg_of.len() <= sum as usize {
        lo.gp_reg_of.resize(sum as usize + 1, None);
    }
    lo.gp_reg_of[sum as usize] = Some(reg);
    lo.elide_unnamed_homes_on = true;
    lo.phi_copy_regs_on = true;
    lo.publish_at_def_on = true;
    lo.proven_scope_on = true;
    lo.leaf_entry.plan.leaf_frame = false;
    lo.layout_proven.push((x, block_idx));
    assert!(
        lo.slot_plan.node_color.get(sum as usize).copied().flatten().is_some(),
        "expected SlotPlan color for `sum`"
    );

    lo.opcost_plan_cold_lazy_homes();
    assert!(
        lo.home_dropped.get(sum as usize).copied().unwrap_or(false),
        "opcost_plan_cold_lazy_homes should drop home even when hook_sites is empty"
    );
}

#[test]
fn osr_remat_handles_scalar_min_max_long() {
    let mut g = crate::ir::Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_lim = g.add(Op::Param(0), IrType::Long, vec![start], None);
    let cap = g.add(Op::Const(1000), IrType::Long, vec![], None);
    let min_v = g.add(
        Op::ScalarIntrinsic(crate::ir::ScalarOp::MinL),
        IrType::Long,
        vec![p_lim, cap],
        None,
    );
    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(6));
    let iv = g.add(Op::Phi, IrType::Long, vec![region, p_lim, NO_NODE], None);
    let one = g.add(Op::Const(1), IrType::Long, vec![], None);
    let next = g.add(Op::Add, IrType::Long, vec![iv, one], None);
    g.set_input(iv, 2, next);
    let lcmp = g.add(Op::LCmp, IrType::Int, vec![iv, min_v], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(crate::ir::CmpOp::Lt), IrType::Int, vec![lcmp, zero], None);
    let ifn = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![ifn], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![ifn], None);
    g.set_input(region, 1, stay);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit_c, mem0, iv], Some(12));

    let mut lo = lowerer_for_graph(g, 4096);
    lo.alloc_slot(min_v);
    let entry_block = lo.schedule.node_to_block[region as usize];
    let prog = lo
        .osr_entry_remat_program(entry_block, &[p_lim], &[min_v])
        .expect("ScalarOp::MinL should rematerialize at OSR entry");
    assert!(
        prog.prog
            .contains(&OsrRematInsn::MinMax { min: true, wide: true }),
        "expected MinMax remat insn in {:?}",
        prog.prog
    );
}

#[test]
fn gen_const_newarray_skips_fast_path_length_spill_and_sets_in_slow_path() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len = g.add(Op::Const(4), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 10, // T_INT
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len],
        Some(12),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, arr], None);

    let mut lo = lowerer_for_graph(g, 4096);
    lo.newarray = 0x1234;
    lo.reloc_emit_on = true;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    lo.frame_block_shared = false;
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.home_dropped[len as usize] = true;
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];

    let block_idx = lo.schedule.node_to_block[arr as usize];
    lo.cur_lower_block = block_idx;
    lo.cur_def = Some(arr);
    let before = lo.buf.pos();
    assert!(lo.try_lower_newarray_map_sink(arr, len, 10, 0));
    let emitted = &lo.buf.as_slice()[before..];

    // The fast path ends with the unconditional `JMP rel32` (`E9`) to `allocated`
    // emitted right after `emit_inline_tlab_newarray_fast_path_ir*`.
    let store_scratch_rax_disp32 = {
        let mut v = vec![0x48u8, 0x89, 0x85];
        v.extend_from_slice(&(-40i32).to_le_bytes());
        v
    };
    let store_scratch_rax_disp8 = [0x48u8, 0x89, 0x45, (-40i8) as u8];
    let has_scratch_store = |slice: &[u8]| {
        slice
            .windows(store_scratch_rax_disp32.len())
            .any(|w| w == store_scratch_rax_disp32.as_slice())
            || slice
                .windows(store_scratch_rax_disp8.len())
                .any(|w| w == store_scratch_rax_disp8)
    };
    let fast_end = emitted
        .windows(3)
        .position(|w| w == [0x4C, 0x89, 0xD8]) // MOV RAX, R11 at end of fast path
        .expect("Gen/G1 fast path ends with MOV RAX, R11")
        + 3;
    let fast_bytes = &emitted[..fast_end];
    assert!(
        !has_scratch_store(fast_bytes),
        "fast path must NOT spill constant length 4 to [rbp - 40]; fast_bytes={fast_bytes:02x?}"
    );
    let slow_bytes = &emitted[fast_end..];
    let mov_eax_4 = [0xB8, 4, 0, 0, 0];
    let mov_rax_imm4 = [0x48, 0xB8, 4, 0, 0, 0, 0, 0, 0, 0];
    assert!(
        has_scratch_store(slow_bytes)
            && (slow_bytes.windows(mov_eax_4.len()).any(|w| w == mov_eax_4)
                || slow_bytes
                    .windows(mov_rax_imm4.len())
                    .any(|w| w == mov_rax_imm4)),
        "slow path must still store constant length 4 into length_off before jit_newarray"
    );
}

/// The ZGC split leaves R10 = thread and R9 = announce for the block's next
/// allocation, and its cold tail re-zeroes R9 after `MOV dst, RAX`. A result
/// directed into either was lost: `byte[]` in R9 came back null on the slow
/// path, so `new StringBuilder()` kept `value == null` (MessageFormat NPE).
#[test]
fn zgc_split_never_directs_the_result_into_r9_or_r10() {
    let obj_plan = crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        post_init: 0x1000,
        context_off: 16,
        class_id: 7,
        num_fields: 1,
        announce: 0x3000,
        skip_post_init: false,
        register_first: 0,
        post_init_helper_first: false,
    };
    let arr_plan = crate::runtime_lowering::InlineTlabArrayPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        context_off: 16,
        atype: 8,
        length_off: 32,
        announce: 0x3000,
        component_class_id: None,
        const_length: Some(16),
    };
    for (dst, taken) in [(14u8, true), (8, true), (9, false), (10, false)] {
        let mut lo = test_lowerer(4096);
        let (_, new_handled) =
            lo.emit_opcost_zgc_new_split(&obj_plan, 0x2000, false, Some(dst)).expect("new split");
        let mut la = test_lowerer(4096);
        let (_, arr_handled) = la
            .emit_opcost_zgc_newarray_split(
                &arr_plan,
                cratonvm_types::ArrayElementType::Byte,
                0x2000,
                Some(dst),
            )
            .expect("newarray split");
        // R14/R8 being taken proves the lean array split ran; the fake class
        // has no compact layout, so `new` takes the legacy split and only the
        // never-R9/R10 half is checkable for it.
        assert_eq!(arr_handled, taken, "newarray direct_dst={dst}");
        assert!(taken || !new_handled, "new direct_dst={dst}");
    }
}

#[test]
fn gen_inline_tlab_direct_dst_moves_r11_directly_to_dst() {
    let obj_plan = crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        post_init: 0x1000,
        context_off: 16,
        class_id: 7,
        num_fields: 1,
        announce: 0,
        skip_post_init: true,
        register_first: 0,
        post_init_helper_first: false,
    };
    let arr_plan = crate::runtime_lowering::InlineTlabArrayPlan {
        thread_slot_off: 8,
        thread_tls_disp: 0,
        cursor_off: 16,
        end_off: 24,
        context_off: 16,
        atype: 10,
        length_off: 32,
        announce: 0,
        component_class_id: None,
        const_length: Some(4),
    };

    for (dst, expected_mov) in [(14u8, [0x4Du8, 0x89, 0xDE]), (3u8, [0x4Cu8, 0x89, 0xDB])] {
        let opts = crate::runtime_lowering::GenTlabFastOpts {
            direct_dst: Some(dst),
            skip_thread_load: false,
            skip_align_check: false,
            cursor_in_r9: false,
            update_cursor_r9: false,
        };
        let mut obj_buf = ExecutableBuffer::new(1024).unwrap();
        let mut slow_obj = Vec::new();
        assert!(crate::runtime_lowering::emit_inline_tlab_fast_path_ir_gen_opts(
            &mut obj_buf,
            &obj_plan,
            0x2000,
            &mut slow_obj,
            false,
            opts,
        ));
        let obj_bytes = obj_buf.as_slice();
        assert!(
            !obj_bytes.windows(3).any(|w| w == [0x4C, 0x89, 0xD8]),
            "Gen/G1 Op::New with direct_dst={dst} must not emit MOV RAX, R11"
        );
        assert!(
            obj_bytes.windows(3).any(|w| w == expected_mov),
            "Gen/G1 Op::New with direct_dst={dst} must emit MOV dst, R11"
        );

        let mut arr_buf = ExecutableBuffer::new(1024).unwrap();
        let mut slow_arr = Vec::new();
        assert!(
            crate::runtime_lowering::emit_inline_tlab_newarray_fast_path_ir_gen_opts(
                &mut arr_buf,
                &arr_plan,
                0x2000,
                0,
                &mut slow_arr,
                None,
                opts,
            )
        );
        let arr_bytes = arr_buf.as_slice();
        assert!(
            !arr_bytes.windows(3).any(|w| w == [0x4C, 0x89, 0xD8]),
            "Gen/G1 Op::NewArray with direct_dst={dst} must not emit MOV RAX, R11"
        );
        assert!(
            arr_bytes.windows(3).any(|w| w == expected_mov),
            "Gen/G1 Op::NewArray with direct_dst={dst} must emit MOV dst, R11"
        );
    }

    let mut lo = test_lowerer(1024);
    let before = lo.buf.pos();
    lo.finish_kept_alloc_result_direct(0, 8, Some(14), 0, true);
    let direct_done = &lo.buf.as_slice()[before..];
    assert!(
        !direct_done.windows(3).any(|w| w == [0x49, 0x89, 0xC6]),
        "dst_already_loaded=true must not emit MOV R14, RAX"
    );
}

#[test]
fn gen_block_cse_thread_and_align_reuses_r10_across_int_store_and_aligned_g1_aastore() {
    #[repr(C, align(8))]
    struct MockG1Filter([usize; 11]);

    static MOCK_CARDS: [u8; 64] = [0; 64];
    static MOCK_STARTS: [u8; 64] = [0; 64];
    static MOCK_ENTRIES: [u64; 16] = [0; 16];
    static mut MOCK_FILTER: MockG1Filter = MockG1Filter([0; 11]);
    static mut MOCK_G1_TABLE: [usize; 5] = [0; 5];

    extern "C" fn mock_vh_const(_ctx: i64, which: i64) -> i64 {
        let Some((tag, _, _)) = vh_const_query_decode(which) else {
            return 0;
        };
        if tag == WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            std::ptr::addr_of!(MOCK_FILTER) as i64
        } else {
            0
        }
    }

    let region_shift = 12u8; // 4 KiB regions
    let region_count = 4usize;
    // SAFETY: the test's own mock filter, written before any compiled code that reads it runs.
    unsafe {
        let f = std::ptr::addr_of_mut!(MOCK_FILTER);
        (*f).0[1] = 0x1000_0000; // W_ARENA_BASE (4 KiB region-aligned)
        (*f).0[2] = region_count << region_shift; // W_REGIONS_LEN
        (*f).0[3] = usize::from(region_shift);
        (*f).0[4] = MOCK_CARDS.as_ptr() as usize;
        (*f).0[5] = MOCK_STARTS.as_ptr() as usize;
        (*f).0[6] = MOCK_ENTRIES.as_ptr() as usize;
        (*f).0[7] = region_count;
        (*f).0[8] = cratonvm_types::CARD_SHIFT as usize;
        (*f).0[9] = 6; // block_grain_shift < card_shift
        (*f).0[10] = 1; // card_dirty
        let t = std::ptr::addr_of_mut!(MOCK_G1_TABLE);
        (*t)[0] = 0x1000_0000;
        (*t)[1] = region_count << region_shift;
        (*t)[2] = !((1usize << region_shift) - 1);
    }

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let n1 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let st_i = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![c0, mem0, n1, idx, idx],
        Some(8),
    );
    let st_a = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![c0, st_i, arr, idx, n1],
        Some(12),
    );
    let n2 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, st_a],
        Some(16),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(0));

    let mut lo = lowerer_for_graph(g, 8192);
    lo.direct_helpers.well_known_class_id = mock_vh_const as usize;
    lo.direct_helpers.static_base_resolver_ctx = 1;
    lo.aastore = 0xdead_beef;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.alloc_slot(arr);
    lo.alloc_slot(n1);
    let block_idx = lo.schedule.node_to_block[n1 as usize];
    lo.cur_lower_block = block_idx;

    let plan = crate::runtime_lowering::InlineTlabPlan {
        thread_slot_off: 16,
        thread_tls_disp: 0x100,
        cursor_off: 8,
        end_off: 16,
        post_init: 0x1000,
        context_off: 32,
        class_id: 99,
        num_fields: 1,
        announce: 0,
        skip_post_init: true,
        register_first: 0,
        post_init_helper_first: false,
    };

    let start_pos = lo.buf.pos();
    // 1. First Gen/G1 Op::New
    lo.cur_def = Some(n1);
    let (skip_t1, skip_a1) = lo.block_cse_gen_tlab_state();
    assert!(!skip_t1 && !skip_a1);
    let mut slow1 = Vec::new();
    assert!(crate::runtime_lowering::emit_inline_tlab_fast_path_ir_gen_opts(
        &mut lo.buf,
        &plan,
        0x2000,
        &mut slow1,
        false,
        crate::runtime_lowering::GenTlabFastOpts {
            direct_dst: Some(14),
            skip_thread_load: skip_t1,
            skip_align_check: skip_a1,
            cursor_in_r9: false,
            update_cursor_r9: false,
        },
    ));
    lo.block_cse_mark_gen_tlab_valid(true);

    // 2. Sealed fresh compact Store(Int) preserves R10 + alignment.
    lo.cur_def = Some(st_i);
    let _ = lo.block_cse_preserve_zgc_announce_on_aastore();

    // 3. Aligned G1 deferred aastore with RIP-relative SATB gate preserves R10 + alignment.
    lo.cur_def = Some(st_a);
    let near_pre = lo.buf.as_ptr() as usize + lo.buf.pos() + 0x100;
    let g1_plan = crate::x64::G1AastorePlan {
        pre: near_pre,
        table: std::ptr::addr_of!(MOCK_G1_TABLE) as usize,
        post: 0x3000,
    };
    lo.emit_g1_aastore_deferred(g1_plan, arr, idx, n1);

    // 4. Second Gen/G1 Op::New skips TLS R10 load, TEST R10, R10, and TEST R11B, 7.
    lo.cur_def = Some(n2);
    let (skip_t2, skip_a2) = lo.block_cse_gen_tlab_state();
    assert!(skip_t2 && skip_a2, "expected R10 and alignment preserved across Store(Int) + aligned G1 aastore");
    let mut slow2 = Vec::new();
    assert!(crate::runtime_lowering::emit_inline_tlab_fast_path_ir_gen_opts(
        &mut lo.buf,
        &plan,
        0x2000,
        &mut slow2,
        false,
        crate::runtime_lowering::GenTlabFastOpts {
            direct_dst: Some(14),
            skip_thread_load: skip_t2,
            skip_align_check: skip_a2,
            cursor_in_r9: false,
            update_cursor_r9: false,
        },
    ));

    let hot = &lo.buf.as_slice()[start_pos..];
    let tls_load = [0x4C, 0x8B, 0x14, 0x25, 0x00, 0x01, 0x00, 0x00];
    let test_r10 = [0x4D, 0x85, 0xD2];
    let test_r11b = [0x41, 0xF6, 0xC3, 0x07];
    assert_eq!(
        hot.windows(tls_load.len()).filter(|w| *w == tls_load).count(),
        1,
        "TLS R10 load must execute only on first allocation"
    );
    assert_eq!(
        hot.windows(test_r10.len()).filter(|w| *w == test_r10).count(),
        1,
        "TEST R10, R10 must execute only on first allocation when skip_align_check && tls_disp != 0"
    );
    assert_eq!(
        hot.windows(test_r11b.len()).filter(|w| *w == test_r11b).count(),
        1,
        "TEST R11B, 7 must execute only on first allocation"
    );

    // 5. Cold DeferredAastoreTail resume paths must reload R10 before jumping back to done.
    let tail_start = lo.buf.pos();
    lo.emit_deferred_aastore_tails();
    let tail_bytes = &lo.buf.as_slice()[tail_start..];
    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let cold_reloads = tail_bytes
        .windows(frame_r10_load.len())
        .filter(|w| *w == frame_r10_load.as_slice())
        .count();
    assert!(
        cold_reloads >= 2,
        "expected DeferredAastoreTail cold paths (cross_g1 + to_helper) to reload R10; found {cold_reloads}"
    );

    // 6. Far SATB pre-gate (uses MOV R10, imm64) and push_kept_gen_alloc_tail must clear gen_tlab_thread_valid.
    lo.cur_def = Some(n1);
    lo.block_cse_mark_gen_tlab_valid(true);
    assert_eq!(lo.block_cse_gen_tlab_state(), (true, true));
    lo.cur_def = Some(st_a);
    let far_pre = (lo.buf.as_ptr() as usize).wrapping_add(0x1_0000_0000);
    lo.emit_g1_aastore_deferred(
        crate::x64::G1AastorePlan {
            pre: far_pre,
            table: std::ptr::addr_of!(MOCK_G1_TABLE) as usize,
            post: 0x3000,
        },
        arr,
        idx,
        n1,
    );
    lo.cur_def = Some(n2);
    assert_eq!(
        lo.block_cse_gen_tlab_state(),
        (false, false),
        "far SATB pre-gate clobbers R10 and must clear gen_tlab_thread_valid"
    );

    lo.cur_def = Some(n1);
    lo.block_cse_mark_gen_tlab_valid(true);
    lo.push_kept_gen_alloc_tail(
        n1,
        8,
        None,
        vec![],
        vec![],
        false,
        DeferredGenAllocKind::New {
            class_id: 99,
            num_fields: 1,
            stub_target: 0x2000,
        },
    );
    lo.cur_def = Some(n2);
    assert_eq!(
        lo.block_cse_gen_tlab_state(),
        (false, false),
        "push_kept_gen_alloc_tail with None reload clears gen_tlab_thread_valid"
    );
}

#[test]
fn gen_deferred_tail_wires_direct_dst_cse_const_len_and_r10_reload() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n1 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let len = g.add(Op::Const(4), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 10, // T_INT
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c0, n1, len],
        Some(8),
    );
    let keep = g.add(Op::KeepAlive, IrType::Void, vec![c0, n1, arr], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, keep], Some(12));

    let mut lo = lowerer_for_graph(g, 8192);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.newarray = 0x1234;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[n1 as usize] = Some(14); // R14
    lo.gp_reg_of[arr as usize] = Some(3); // RBX
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.home_dropped[len as usize] = true;
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    lo.cur_lower_block = lo.schedule.node_to_block[n1 as usize];

    let hot_start = lo.buf.pos();
    lo.cur_def = Some(n1);
    lo.lower_data_node(n1);
    lo.cur_def = Some(arr);
    lo.lower_data_node(arr);
    let hot = lo.buf.as_slice()[hot_start..].to_vec();

    assert_eq!(lo.deferred_gen_alloc_tails.len(), 2);
    assert_eq!(lo.deferred_gen_alloc_tails[0].direct_dst, Some(14));
    assert_eq!(lo.deferred_gen_alloc_tails[1].direct_dst, Some(3));
    assert!(lo.deferred_gen_alloc_tails[0].restore_gen_tlab_r10.is_some());
    assert!(lo.deferred_gen_alloc_tails[1].restore_gen_tlab_r10.is_some());

    // direct_dst moves R11 directly to R14 / RBX without staging via RAX.
    assert!(hot.windows(3).any(|w| w == [0x4D, 0x89, 0xDE])); // MOV R14, R11
    assert!(hot.windows(3).any(|w| w == [0x4C, 0x89, 0xDB])); // MOV RBX, R11
    assert!(!hot.windows(3).any(|w| w == [0x4C, 0x89, 0xD8])); // MOV RAX, R11
    assert!(!hot.windows(3).any(|w| w == [0x49, 0x89, 0xC6])); // MOV R14, RAX
    assert!(!hot.windows(3).any(|w| w == [0x48, 0x89, 0xC3])); // MOV RBX, RAX

    // Constant length 4 is NOT spilled to [rbp - 40] on the fast path.
    let store_scratch_disp8 = [0x48u8, 0x89, 0x45, (-40i8) as u8];
    let store_scratch_disp32 = {
        let mut v = vec![0x48u8, 0x89, 0x85];
        v.extend_from_slice(&(-40i32).to_le_bytes());
        v
    };
    assert!(
        !hot.windows(store_scratch_disp8.len()).any(|w| w == store_scratch_disp8)
            && !hot
                .windows(store_scratch_disp32.len())
                .any(|w| w == store_scratch_disp32.as_slice()),
        "hot path must not spill constant length 4"
    );

    // Thread fetch and align test appear only on the first allocation (Op::New),
    // skipped on the second allocation (Op::NewArray).
    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let tls_disp = crate::x64::jit_thread_tls_disp();
    let thread_load_count = if tls_disp != 0 && lo.get_current_thread != 0 {
        let mut pat = vec![0x4C, 0x8B, 0x14, 0x25];
        pat.extend_from_slice(&(tls_disp as u32).to_le_bytes());
        hot.windows(pat.len()).filter(|w| *w == pat.as_slice()).count()
    } else {
        hot.windows(frame_r10_load.len())
            .filter(|w| *w == frame_r10_load.as_slice())
            .count()
    };
    assert_eq!(thread_load_count, 1, "second alloc must skip thread load");
    assert_eq!(
        hot.windows(4).filter(|w| *w == [0x41, 0xF6, 0xC3, 0x07]).count(),
        1,
        "second alloc must skip TEST R11B, 7"
    );

    // Cold DeferredGenAllocTail paths spill const len 4, move RAX -> dst, and reload R10.
    let cold_start = lo.buf.pos();
    lo.emit_deferred_gen_alloc_tails();
    let cold = &lo.buf.as_slice()[cold_start..];
    assert!(
        cold.windows(store_scratch_disp8.len()).any(|w| w == store_scratch_disp8)
            || cold
                .windows(store_scratch_disp32.len())
                .any(|w| w == store_scratch_disp32.as_slice()),
        "cold tail must spill constant length 4 before jit_newarray"
    );
    assert!(cold.windows(3).any(|w| w == [0x49, 0x89, 0xC6])); // MOV R14, RAX
    assert!(cold.windows(3).any(|w| w == [0x48, 0x89, 0xC3])); // MOV RBX, RAX
    let cold_r10_reloads = cold
        .windows(frame_r10_load.len())
        .filter(|w| *w == frame_r10_load.as_slice())
        .count();
    assert_eq!(cold_r10_reloads, 2, "both deferred cold tails must reload R10");
}

fn gen_tlab_loop_test_lowerer(
    with_interior_getfield: bool,
) -> (Lowerer<'static>, usize, usize, usize) {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let limit = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let len = g.add(Op::Const(4), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], None);
    let cond = g.add(Op::Cmp(crate::ir::CmpOp::Lt), IrType::Int, vec![iv, limit], None);
    let ifn = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![ifn], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![ifn], None);

    let obj = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![stay, mem0],
        Some(10),
    );
    let last_mem = if with_interior_getfield {
        g.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            vec![stay, obj, obj, one],
            Some(14),
        )
    } else {
        g.add(
            Op::NewArray {
                element_type: 10, // T_INT
                component_class_id: 0,
            },
            IrType::Ref,
            vec![stay, obj, len],
            Some(14),
        )
    };
    let _keep = g.add(Op::KeepAlive, IrType::Void, vec![stay, obj, last_mem], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], None);
    g.nodes[region as usize].inputs[1] = stay;
    g.nodes[iv as usize].inputs[2] = iv_next;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c], Some(20));

    let loop_poll_flag: &'static u64 = Box::leak(Box::new(0u64));
    let mut lo = lowerer_for_graph(g, 16384);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.newarray = 0x1234;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.getfield = 0x7777;
    lo.safepoint_flag_addr = loop_poll_flag as *const u64 as usize;
    lo.safepoint_slow_path = 0x6666;
    lo.deopt_stub_off = Some(0);
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[iv as usize] = Some(14); // R14
    lo.gp_reg_of[iv_next as usize] = Some(14); // R14
    lo.gp_reg_of[obj as usize] = Some(15); // R15
    if !with_interior_getfield {
        lo.gp_reg_of[last_mem as usize] = Some(3); // RBX
    } else {
        lo.gp_reg_of[last_mem as usize] = Some(12); // R12
    }
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.home_dropped[len as usize] = true;
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    lo.prealloc_phi_slots().expect("phi slots");
    lo.plan_gen_tlab_loop_headers();

    let header_b = lo.schedule.node_to_block[region as usize];
    let &(pre_b, latch_b, _, _) = lo
        .gen_tlab_loop_headers
        .get(&header_b)
        .expect("Gen/G1 loop header should be admitted");
    assert_eq!(lo.schedule.node_to_block[obj as usize], latch_b);
    let body_b = lo.schedule.node_to_block[stay as usize];
    assert_eq!(body_b, latch_b);
    (lo, pre_b, header_b, latch_b)
}

#[test]
fn gen_tlab_loop_hoists_r10_load_to_preheader_and_reloads_on_slow_paths() {
    if cratonvm_types::jit_tlab_registration_required() {
        return;
    }
    let (mut lo, pre_b, header_b, latch_b) = gen_tlab_loop_test_lowerer(false);
    let mut ranges = Vec::with_capacity(lo.schedule.blocks.len());
    for b in 0..lo.schedule.blocks.len() {
        let start = lo.buf.pos();
        lo.current_block_idx = b;
        lo.lower_block(b);
        ranges.push((start, lo.buf.pos()));
    }
    let poll_start = lo.buf.pos();
    lo.emit_outlined_polls();
    let poll_end = lo.buf.pos();
    let tail_start = lo.buf.pos();
    lo.emit_deferred_gen_alloc_tails();
    let tail_end = lo.buf.pos();

    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let count_reloads = |slice: &[u8]| {
        slice
            .windows(frame_r10_load.len())
            .filter(|w| *w == frame_r10_load.as_slice())
            .count()
    };
    let code = lo.buf.as_slice();
    assert_eq!(
        count_reloads(&code[ranges[pre_b].0..ranges[pre_b].1]),
        1,
        "preheader must load R10 once before entering loop"
    );
    assert_eq!(
        count_reloads(&code[ranges[header_b].0..ranges[header_b].1]),
        0,
        "loop header must not reload R10"
    );
    assert_eq!(
        count_reloads(&code[ranges[latch_b].0..ranges[latch_b].1]),
        0,
        "loop body/latch fast path must not reload R10"
    );
    assert_eq!(
        count_reloads(&code[poll_start..poll_end]),
        1,
        "outlined back-edge safepoint poll slow path must reload R10"
    );
    assert_eq!(
        count_reloads(&code[tail_start..tail_end]),
        2,
        "both deferred gen alloc slow paths must reload R10"
    );
}

#[test]
fn gen_tlab_loop_backedge_failsafe_reloads_r10_when_interior_node_clobbers_state() {
    if cratonvm_types::jit_tlab_registration_required() {
        return;
    }
    let (mut lo, pre_b, header_b, latch_b) = gen_tlab_loop_test_lowerer(true);
    let mut ranges = Vec::with_capacity(lo.schedule.blocks.len());
    for b in 0..lo.schedule.blocks.len() {
        let start = lo.buf.pos();
        lo.current_block_idx = b;
        lo.lower_block(b);
        ranges.push((start, lo.buf.pos()));
    }
    let poll_start = lo.buf.pos();
    lo.emit_outlined_polls();
    let poll_end = lo.buf.pos();
    let tail_start = lo.buf.pos();
    lo.emit_deferred_gen_alloc_tails();
    let tail_end = lo.buf.pos();

    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let count_reloads = |slice: &[u8]| {
        slice
            .windows(frame_r10_load.len())
            .filter(|w| *w == frame_r10_load.as_slice())
            .count()
    };
    let code = lo.buf.as_slice();
    assert_eq!(count_reloads(&code[ranges[pre_b].0..ranges[pre_b].1]), 1);
    assert_eq!(count_reloads(&code[ranges[header_b].0..ranges[header_b].1]), 0);
    assert_eq!(
        count_reloads(&code[ranges[latch_b].0..ranges[latch_b].1]),
        1,
        "back-edge latch fail-safe must reload R10 when an interior node invalidates gen_tlab_thread_valid"
    );
    assert_eq!(count_reloads(&code[poll_start..poll_end]), 1);
    assert_eq!(count_reloads(&code[tail_start..tail_end]), 1);
}

#[test]
fn republish_caller_saved_r10_and_r9_invalidates_cached_gc_thread_regs_and_loop_hoist() {
    if cratonvm_types::jit_tlab_registration_required() {
        return;
    }
    // 1. Straight-line block: `republish_caller_saved_after(obj1)` writes `v` into `R10`,
    //    so `obj2` must reload the TLS thread pointer into `R10` rather than reading `[v + 8]`.
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let v_r10 = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let v_r9 = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let obj1 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![v_r10, v_r9], None);
    let obj2 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, obj1],
        Some(8),
    );
    let _keep = g.add(Op::KeepAlive, IrType::Void, vec![c0, obj1, obj2, sum], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, obj2], Some(12));

    let mut lo = lowerer_for_graph(g, 16384);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[v_r10 as usize] = Some(R10);
    lo.gp_reg_of[v_r9 as usize] = Some(R9);
    lo.gp_reg_of[obj1 as usize] = Some(14); // R14
    lo.gp_reg_of[sum as usize] = Some(12); // R12
    lo.gp_reg_of[obj2 as usize] = Some(15); // R15
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    let _ = lo.alloc_slot(v_r10);
    let _ = lo.alloc_slot(v_r9);
    lo.install_caller_saved_residency(vec![(obj1, v_r10), (obj2, v_r9)]);

    let hot_start = lo.buf.pos();
    lo.current_block_idx = 0;
    lo.lower_block(0);
    let hot = &lo.buf.as_slice()[hot_start..];
    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let r10_reloads = hot
        .windows(frame_r10_load.len())
        .filter(|w| *w == frame_r10_load.as_slice())
        .count();
    assert_eq!(
        r10_reloads, 2,
        "obj2 must reload thread pointer into R10 after republish_caller_saved_after overwrote R10"
    );

    // 2. ZGC `R9` caller-saved republication must also clear `zgc_announce_valid`.
    lo.cur_lower_block = 0;
    lo.cur_def = Some(obj2);
    lo.block_cse_mark_zgc_announce_valid();
    assert!(lo.block_cse_zgc_announce_valid());
    lo.republish_caller_saved_after(obj2);
    assert!(
        !lo.block_cse_zgc_announce_valid(),
        "republishing into R9 must clear zgc_announce_valid"
    );

    // 3. Loop planner must refuse `gen_tlab_loop_headers` when an in-loop node republishes `R10`,
    //    even if the republished value was defined before the loop.
    let (mut loop_lo, _pre_b, header_b, latch_b) = gen_tlab_loop_test_lowerer(false);
    let limit_id = loop_lo
        .graph
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Param(0)))
        .expect("limit param") as NodeId;
    let obj_id = loop_lo.schedule.blocks[latch_b]
        .nodes
        .iter()
        .copied()
        .find(|&nid| matches!(loop_lo.graph.nodes[nid as usize].op, Op::New { .. }))
        .expect("in-loop New");
    let _ = loop_lo.alloc_slot(limit_id);
    loop_lo.gp_reg_of[limit_id as usize] = Some(R10);
    loop_lo.install_caller_saved_residency(vec![(obj_id, limit_id)]);
    loop_lo.plan_gen_tlab_loop_headers();
    assert!(
        !loop_lo.gen_tlab_loop_headers.contains_key(&header_b),
        "loop planner must reject R10 seeding when cs_republish_after writes R10 inside the loop"
    );
}

#[test]
fn gen_tlab_osr_entry_stub_reloads_r10_before_seeded_loop_header() {
    if cratonvm_types::jit_tlab_registration_required() {
        return;
    }
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let limit = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], None);
    g.push_safepoint(crate::ir::SafepointSnapshot::new(
        4,
        vec![limit, iv],
        vec![],
        vec![],
    ));
    let cond = g.add(Op::Cmp(crate::ir::CmpOp::Lt), IrType::Int, vec![iv, limit], None);
    let ifn = g.add(Op::If, IrType::Control, vec![region, cond], None);
    let stay = g.add(Op::Proj(0), IrType::Control, vec![ifn], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![ifn], None);
    let obj = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![stay, mem0],
        Some(10),
    );
    let _keep = g.add(Op::KeepAlive, IrType::Void, vec![stay, obj], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], None);
    g.nodes[region as usize].inputs[1] = stay;
    g.nodes[iv as usize].inputs[2] = iv_next;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c], Some(20));

    let osr_poll_flag: &'static u64 = Box::leak(Box::new(0u64));
    let mut lo = lowerer_for_graph(g, 16384);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.safepoint_flag_addr = std::ptr::from_ref(osr_poll_flag) as usize;
    lo.safepoint_slow_path = 0x6666;
    lo.deopt_stub_off = Some(0);
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.frame_size = 128;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    lo.block_offsets = vec![0; lo.schedule.blocks.len()];
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[iv as usize] = Some(14); // R14
    lo.gp_reg_of[iv_next as usize] = Some(14); // R14
    lo.gp_reg_of[obj as usize] = Some(15); // R15
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    let _ = lo.alloc_slot(limit);
    lo.prealloc_phi_slots().expect("phi slots");
    lo.plan_gen_tlab_loop_headers();

    let header_b = lo.schedule.node_to_block[region as usize];
    assert!(
        lo.gen_tlab_loop_headers.contains_key(&header_b),
        "OSR test loop header must be seeded for Gen/G1 TLAB R10"
    );
    for b in 0..lo.schedule.blocks.len() {
        lo.block_offsets[b] = lo.buf.pos();
        lo.current_block_idx = b;
        lo.lower_block(b);
    }
    let osr_live = crate::regalloc::build_live_model(lo.graph, lo.schedule);
    let stub_start = lo.buf.pos();
    let non_opaque = lo.emit_osr_entry_stubs(&osr_live);
    let stub_end = lo.buf.pos();
    assert!(
        non_opaque >= 1,
        "expected OSR entry stub at bci 4; refusals={:?}",
        lo.osr_refusals
    );
    assert!(
        lo.osr_entries.iter().any(|&(bci, _, _)| bci == 4),
        "expected OSR entry registered for loop header bci 4"
    );
    let frame_r10_load = {
        let mut v = vec![0x4C, 0x8B, 0x95];
        v.extend_from_slice(&(-16i32).to_le_bytes());
        v
    };
    let stub_reloads = lo.buf.as_slice()[stub_start..stub_end]
        .windows(frame_r10_load.len())
        .filter(|w| *w == frame_r10_load.as_slice())
        .count();
    assert_eq!(
        stub_reloads, 1,
        "OSR entry stub must load R10 before jumping into a Gen/G1 R10-seeded loop header"
    );
}

#[test]
fn republish_caller_saved_r11_invalidates_cached_card_and_g1_young_r11() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let v_r11 = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let st1 = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![c0, mem0, arr, zero, arr],
        Some(4),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![v_r11, v_r11], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, st1, sum], Some(8));

    let mut lo = lowerer_for_graph(g, 4096);
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[v_r11 as usize] = Some(R11);
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    let _ = lo.alloc_slot(v_r11);
    lo.install_caller_saved_residency(vec![(st1, v_r11)]);

    lo.cur_lower_block = lo.schedule.node_to_block[st1 as usize];
    lo.cur_def = Some(st1);
    lo.block_cse_set_biased_card_r11(0x5555_0000, None, None);
    assert!(lo.block_cse_biased_card_r11_matches(0x5555_0000, None).is_some());
    lo.republish_caller_saved_after(st1);
    assert!(
        lo.block_cse_biased_card_r11_matches(0x5555_0000, None).is_none(),
        "republishing caller-saved R11 must clear cached biased_card_r11"
    );

    let canon = lo.field_proof_canon(arr);
    lo.block_cse_set_g1_young_r11(canon, None);
    assert!(lo.block_cse_g1_young_r11_matches(canon).is_some());
    lo.republish_caller_saved_after(st1);
    assert!(
        lo.block_cse_g1_young_r11_matches(canon).is_none(),
        "republishing caller-saved R11 must clear cached g1_young_ptr_r11"
    );
}

#[test]
fn zgc_split_newarray_declines_oversized_const_length_with_dropped_home() {
    assert!(
        !crate::runtime_lowering::ir_newarray_const_length_bakes(0, 0x3000, Some(1_000_001)),
        "new Object[1_000_001] exceeds IR_INLINE_ARRAY_TLAB_MAX_ALLOC and cannot bake"
    );
    assert!(
        crate::runtime_lowering::ir_newarray_const_length_bakes(0, 0x3000, Some(8)),
        "small const reference array length bakes inline"
    );
    if !cratonvm_types::jit_tlab_registration_required() {
        return;
    }
    let build = |const_len: i64| {
        let mut g = Graph::empty(4);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let len = g.add(Op::Const(const_len), IrType::Int, vec![], None);
        let arr = g.add(
            Op::NewArray {
                element_type: 0,
                component_class_id: 7,
            },
            IrType::Ref,
            vec![c0, mem0, len],
            Some(4),
        );
        g.exit = g.add(Op::Return, IrType::Ref, vec![c0, mem0, arr], Some(8));

        let mut lo = lowerer_for_graph(g, 4096);
        lo.zgc_note_tlab_object = 0x3000;
        lo.anewarray_object = 0x4000;
        lo.shadow_thread_slot_off = 8;
        lo.tlab_cursor_off = 16;
        lo.tlab_end_off = 24;
        lo.sp_id_slot_off = 32;
        lo.phi_copy_scratch_slot_off = 40;
        lo.frame_block = vec![-8];
        lo.frame_block_shared = true;
        lo.home_dropped = vec![false; lo.graph.nodes.len()];
        lo.home_dropped[len as usize] = true;
        lo.defined_nodes = vec![false; lo.graph.nodes.len()];
        lo.defined_nodes[len as usize] = true;
        lo.cur_bci = 4;
        let _ = lo.alloc_slot(arr);
        (lo, arr, len)
    };

    let (mut lo_big, arr_big, len_big) = build(1_000_001);
    let before_big = lo_big.buf.pos();
    assert!(
        !lo_big.try_lower_zgc_newarray_split(arr_big, len_big, 0, 7),
        "oversized const length must decline split TLAB lowering so fast path never reads unwritten scratch slot"
    );
    assert_eq!(lo_big.buf.pos(), before_big);

    let (mut lo_small, arr_small, len_small) = build(8);
    let before_small = lo_small.buf.pos();
    assert!(
        lo_small.try_lower_zgc_newarray_split(arr_small, len_small, 0, 7),
        "small const length with dropped home lowers via baked const_size + cold slow_const_len_spill"
    );
    let fast_bytes = &lo_small.buf.as_slice()[before_small..];
    let mut scratch_load = vec![0x8B, 0x8D];
    scratch_load.extend_from_slice(&(-40i32).to_le_bytes());
    assert!(
        !fast_bytes.windows(scratch_load.len()).any(|w| w == scratch_load.as_slice()),
        "fast path must bake length 8 rather than reading [RBP - 40]"
    );
}

#[test]
fn g1_eden_fresh_receiver_stores_follow_eden_window_rules() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let idx1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    // 1. Immediate New -> Store(Ref): admitted.
    let n1 = g.add(
        Op::New {
            class_id: 7,
            num_fields: 2,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let st_ok = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, mem0, n1, idx0, p0],
        Some(8),
    );
    // 2. Intervening New closes prior object's window.
    let n2 = g.add(
        Op::New {
            class_id: 7,
            num_fields: 2,
        },
        IrType::Ref,
        vec![c0, st_ok],
        Some(12),
    );
    let st_after_new = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, n2, n1, idx1, p0],
        Some(16),
    );
    // 3. Call closes n2's window.
    let call = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Void,
        vec![c0, st_after_new],
        Some(20),
    );
    let st_after_call = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, call, n2, idx0, p0],
        Some(24),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, st_after_call], Some(28));

    let schedule = crate::ir_schedule::schedule(&g);
    let fresh = super::opcost_alloc_fast::g1_eden_fresh_receiver_stores(
        &g,
        &schedule,
        32 * 1024,
        |_| false,
    );
    assert!(fresh.contains(&st_ok), "immediate Store(Ref) after New must be admitted");
    assert!(
        !fresh.contains(&st_after_new),
        "intervening New must close prior receiver's Eden window"
    );
    assert!(
        !fresh.contains(&st_after_call),
        "intervening Call must close receiver's Eden window"
    );
}

#[test]
fn gen_tlab_r9_cursor_forwarding_chains_and_skips_when_r9_occupied() {
    let build_and_run = |occupy_r9: bool| -> (Vec<u8>, Vec<u8>, Option<i32>, Option<i32>) {
        let mut g = Graph::empty(8);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let p0 = g.add(Op::Param(0), IrType::Int, vec![start], None);
        let n1 = g.add(
            Op::New {
                class_id: 99,
                num_fields: 1,
            },
            IrType::Ref,
            vec![c0, mem0],
            Some(4),
        );
        let n2 = g.add(
            Op::New {
                class_id: 99,
                num_fields: 1,
            },
            IrType::Ref,
            vec![c0, n1],
            Some(8),
        );
        let keep = g.add(Op::KeepAlive, IrType::Void, vec![c0, n1, n2, p0], None);
        g.exit = g.add(Op::Return, IrType::Void, vec![c0, keep], Some(12));

        let mut lo = lowerer_for_graph(g, 8192);
        lo.tlab_announce_classes.insert(99);
        lo.new_object = 0x1111;
        lo.tlab_post_init = 0x3333;
        lo.frame_record = 0x4444;
        lo.reloc_emit_on = true;
        lo.mir_mode = MirMode::Off;
        lo.reg_alloc_on = true;
        lo.publish_at_def_on = true;
        lo.ref_residency_on = true;
        lo.context_slot_off = 32;
        lo.shadow_thread_slot_off = 16;
        lo.tlab_cursor_off = 8;
        lo.tlab_end_off = 16;
        lo.sp_id_slot_off = 24;
        lo.frame_block = vec![-8];
        lo.frame_block_shared = true;
        lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
        lo.gp_reg_of[n1 as usize] = Some(14); // R14
        lo.gp_reg_of[n2 as usize] = Some(15); // R15
        if occupy_r9 {
            lo.gp_reg_of[p0 as usize] = Some(R9);
        }
        lo.home_dropped = vec![false; lo.graph.nodes.len()];
        lo.defined_nodes = vec![false; lo.graph.nodes.len()];
        lo.cur_lower_block = lo.schedule.node_to_block[n1 as usize];

        let hot_start = lo.buf.pos();
        lo.cur_def = Some(n1);
        lo.lower_data_node(n1);
        lo.cur_def = Some(n2);
        lo.lower_data_node(n2);
        let hot = lo.buf.as_slice()[hot_start..].to_vec();

        let r9_0 = lo.deferred_gen_alloc_tails[0].restore_gen_cursor_r9;
        let r9_1 = lo.deferred_gen_alloc_tails[1].restore_gen_cursor_r9;
        let cold_start = lo.buf.pos();
        lo.emit_deferred_gen_alloc_tails();
        let cold = lo.buf.as_slice()[cold_start..].to_vec();
        (hot, cold, r9_0, r9_1)
    };

    let (hot_free, cold_free, r9_0, r9_1) = build_and_run(false);
    let cursor_load = [0x4D, 0x8B, 0x9A, 8, 0, 0, 0]; // MOV R11, [R10 + 8]
    let mov_r9_rax = [0x49, 0x89, 0xC1]; // MOV R9, RAX
    let lea_r9_r11 = [0x4D, 0x8D, 0x8B]; // LEA R9, [R11 + disp32]
    let cmp_r9_end = [0x4D, 0x3B, 0x8A]; // CMP R9, [R10 + disp32]
    let store_r9_cursor = [0x4D, 0x89, 0x8A]; // MOV [R10 + disp32], R9
    let mov_r11_r9 = [0x4D, 0x89, 0xCB]; // MOV R11, R9
    let reload_r9 = [0x4D, 0x8B, 0x8A, 8, 0, 0, 0]; // MOV R9, [R10 + 8]
    assert_eq!(r9_0, Some(8));
    assert_eq!(r9_1, Some(8));
    assert_eq!(
        hot_free.windows(cursor_load.len()).filter(|w| *w == cursor_load).count(),
        1,
        "second chained Op::New must skip [R10 + cursor_off] load"
    );
    assert_eq!(
        hot_free.windows(mov_r9_rax.len()).filter(|w| *w == mov_r9_rax).count(),
        0,
        "direct R9 bump/commit must eliminate MOV R9, RAX"
    );
    assert_eq!(
        hot_free.windows(lea_r9_r11.len()).filter(|w| *w == lea_r9_r11).count(),
        2,
        "both chained bumps must compute top directly into R9"
    );
    assert_eq!(
        hot_free.windows(cmp_r9_end.len()).filter(|w| *w == cmp_r9_end).count(),
        2,
        "both chained bumps must compare R9 against TLAB end"
    );
    assert_eq!(
        hot_free.windows(store_r9_cursor.len()).filter(|w| *w == store_r9_cursor).count(),
        2,
        "both chained bumps must commit R9 directly to cursor"
    );
    assert_eq!(
        hot_free.windows(mov_r11_r9.len()).filter(|w| *w == mov_r11_r9).count(),
        1,
        "second bump must forward R9 -> R11"
    );
    assert_eq!(
        cold_free.windows(reload_r9.len()).filter(|w| *w == reload_r9).count(),
        2,
        "both deferred cold tails must reload R9 from [R10 + cursor_off]"
    );
    let prefetch_count = hot_free
        .windows(4)
        .filter(|w| *w == [0x41, 0x0F, 0x0D, 0x89] || *w == [0x41, 0x0F, 0x18, 0x81])
        .count();
    assert!(
        prefetch_count <= 1,
        "chained small allocations must emit at most one R9-based prefetch; found {prefetch_count}"
    );

    let (hot_busy, cold_busy, r9_0_busy, r9_1_busy) = build_and_run(true);
    assert_eq!(r9_0_busy, None);
    assert_eq!(r9_1_busy, None);
    assert_eq!(hot_busy.windows(mov_r9_rax.len()).filter(|w| *w == mov_r9_rax).count(), 0);
    assert_eq!(hot_busy.windows(mov_r11_r9.len()).filter(|w| *w == mov_r11_r9).count(), 0);
    assert_eq!(cold_busy.windows(reload_r9.len()).filter(|w| *w == reload_r9).count(), 0);
}

#[test]
fn multi_site_loop_free_method_emits_entry_epoch_guard() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let idx1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![p0], vec![], vec![]));
    let ld0 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![c0, mem0, p0, idx0], Some(2));
    let ld1 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![c0, ld0, p0, idx1], Some(5));
    let sum = g.add(Op::Add, IrType::Int, vec![ld0, ld1], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, ld1, sum], Some(8));

    let mut lo = lowerer_for_graph(g, 16384);
    lo.layout_guard_deopt_on = true;
    lo.proven_scope_on = true;
    lo.proven_preheader_on = true;
    lo.lower_block(0);
    let (addr, _) = cratonvm_types::layout_replace_epoch_guard();
    if !addr.is_null() {
        assert!(
            lo.layout_proven.contains(&(NO_NODE, 0)),
            "loop-free multi-site method must emit entry layout_epoch guard"
        );
        let ld_blk = lo.schedule.node_to_block[ld0 as usize];
        assert!(lo.epoch_proof_holds(ld_blk));
    }
}

#[test]
fn zgc_alloc_and_newarray_in_shadow_stack_mode_balance_pushes_and_reloads() {
    if !crate::x64::shadow_stack_maps_enabled() {
        return;
    }
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_ref = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let len = g.add(Op::Const(4), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 10,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![c0, mem0, len],
        Some(4),
    );
    let obj = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, arr],
        Some(8),
    );
    let keep = g.add(Op::KeepAlive, IrType::Void, vec![c0, p_ref, arr, obj], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, keep], Some(12));

    let mut lo = lowerer_for_graph(g, 8192);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.newarray = 0x1234;
    lo.zgc_note_tlab_object = 0x2222;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.get_current_thread = 0x5555;
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.shadow_savebase_slot_off = 56;
    lo.shadow_off_in_thread = 64;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.phi_copy_scratch_slot_off = 40;
    // Empty `frame_block` forces per-site shadow-stack mode (`!block_mode`).
    lo.frame_block.clear();
    lo.frame_block_shared = false;
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    lo.cur_lower_block = lo.schedule.node_to_block[arr as usize];

    lo.cur_def = Some(p_ref);
    lo.lower_data_node(p_ref);
    lo.cur_def = Some(len);
    lo.lower_data_node(len);
    lo.cur_def = Some(arr);
    if !lo.try_lower_zgc_newarray_split_with_reg(arr, len, 10, 0, true) {
        lo.lower_data_node(arr);
    }
    lo.cur_def = Some(obj);
    lo.lower_data_node(obj);
    lo.emit_deferred_zgc_alloc_tails();
    lo.emit_deferred_gen_alloc_tails();

    assert!(
        lo.pending_shadow.is_empty(),
        "no dangling pending_shadow may remain after NewArray + New in shadow-stack mode"
    );
    assert!(lo.shadow_pushes >= 2);
    assert_eq!(
        lo.shadow_pushes, lo.shadow_reloads,
        "ZGC NewArray + New in shadow-stack mode must balance shadow pushes and reloads"
    );
}

#[test]
fn gen_tlab_r10_and_r9_survive_generational_ref_field_and_array_stores() {
    if cratonvm_types::jit_tlab_registration_required()
        || crate::x64::narrow_oops_block_inline_fields()
        || crate::x64::zgc_colored_inline_store_base().is_some()
    {
        return;
    }
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let cards = Box::leak(Box::new([0u8; 64]));
    let summary = Box::leak(Box::new([0u8; 64]));
    let hull_view = Box::leak(Box::new(FakeHullView([0; 32])));
    hull_view.0[0] = 0x5745_4956_4452_4143;
    hull_view.0[32 / 8] = 8;
    hull_view.0[152 / 8] = 0x1000_0000;
    hull_view.0[160 / 8] = 64usize << cratonvm_types::CARD_SHIFT;
    hull_view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg();
    hull_view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg();
    let view = (hull_view as *const FakeHullView) as usize;
    let gates_buf = Box::leak(Box::new([0u8; 3]));
    let gates = (
        &gates_buf[0] as *const u8 as usize,
        &gates_buf[1] as *const u8 as usize,
        &gates_buf[2] as *const u8 as usize,
    );

    // 1. Non-fresh allocated `Store(Ref)` between two `Op::New` nodes preserves `R10` + `R9`
    // on the hot fast path (using `RCX` for the SIB card check) and reloads both on cold tails.
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let holder = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let fidx = g.add(Op::Const(1), IrType::Int, vec![], None);
    let n1 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, mem0],
        Some(4),
    );
    let st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, n1, holder, fidx, n1],
        Some(8),
    );
    g.field_decl_class.insert(st, 1);
    let n2 = g.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c0, st],
        Some(12),
    );
    let keep = g.add(Op::KeepAlive, IrType::Void, vec![c0, holder, n1, n2], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, keep], Some(16));

    let mut lo = lowerer_for_graph(g, 8192);
    lo.tlab_announce_classes.insert(99);
    lo.new_object = 0x1111;
    lo.tlab_post_init = 0x3333;
    lo.frame_record = 0x4444;
    lo.putfield_object = 0x5555;
    lo.deopt_stub_off = Some(0);
    lo.reloc_emit_on = true;
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.layout_guard_deopt_on = true;
    lo.ref_store_gates = Some(gates);
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.ir_card_view = Some((view, true));
    lo.compact_fields.insert((8, true), (16, true, b'L'));
    lo.context_slot_off = 32;
    lo.shadow_thread_slot_off = 16;
    lo.tlab_cursor_off = 8;
    lo.tlab_end_off = 16;
    lo.sp_id_slot_off = 24;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    let _ = lo.alloc_slot(holder);
    let _ = lo.alloc_slot(n1);
    let _ = lo.alloc_slot(n2);
    lo.gp_reg_of = vec![None; lo.graph.nodes.len()];
    lo.gp_reg_of[holder as usize] = Some(13); // R13
    lo.gp_reg_of[n1 as usize] = Some(14); // R14
    lo.gp_reg_of[n2 as usize] = Some(15); // R15
    lo.gp_reg_live = vec![false; lo.graph.nodes.len()];
    lo.gp_reg_live[holder as usize] = true;
    lo.gp_reg_live[n1 as usize] = true;
    lo.gp_reg_owner[13] = Some(holder);
    lo.home_dropped = vec![false; lo.graph.nodes.len()];
    lo.defined_nodes = vec![false; lo.graph.nodes.len()];
    let blk = lo.schedule.node_to_block[n1 as usize];
    lo.cur_lower_block = blk;
    lo.opcost_set_compact_latch_for_test(1, lo.schedule.blocks.len());
    lo.check_elision.force_elide_for_test(holder, true, true);

    let hot_start = lo.buf.pos();
    lo.cur_def = Some(n1);
    lo.lower_data_node(n1);
    lo.gp_reg_owner[14] = Some(n1);
    lo.cur_def = Some(st);
    lo.block_cse_mark_layout_epoch_checked();
    assert!(lo.try_emit_allocated_whole_heap_ref_putfield(
        st, 8, Some(8), holder, n1, 1, false
    ));
    lo.cur_def = Some(n2);
    lo.lower_data_node(n2);
    let hot = lo.buf.as_slice()[hot_start..].to_vec();

    let cursor_load = [0x4D, 0x8B, 0x9A, 8, 0, 0, 0]; // MOV R11, [R10 + 8]
    let mov_r11_r9 = [0x4D, 0x89, 0xCB]; // MOV R11, R9
    assert_eq!(
        hot.windows(cursor_load.len())
            .filter(|w| *w == cursor_load)
            .count(),
        1,
        "n2 after Generational Store(Ref) must reuse R10 and forward R9 -> R11 without reloading cursor"
    );
    assert_eq!(
        hot.windows(mov_r11_r9.len())
            .filter(|w| *w == mov_r11_r9)
            .count(),
        1,
        "n2 must forward R9 -> R11 across Store(Ref)"
    );
    assert_eq!(lo.deferred_card_tails.len(), 1);
    assert!(lo.deferred_card_tails[0].idx_in_rcx);
    assert!(lo.deferred_card_tails[0].restore_gen_tlab_r10.is_some());
    assert_eq!(lo.deferred_card_tails[0].restore_gen_cursor_r9, Some(8));

    let card_tail_start = lo.buf.pos();
    lo.emit_deferred_card_tails();
    let card_tail = &lo.buf.as_slice()[card_tail_start..];
    let reload_r9 = [0x4D, 0x8B, 0x8A, 8, 0, 0, 0]; // MOV R9, [R10 + 8]
    assert!(
        card_tail.windows(3).any(|w| w == [0x49, 0x89, 0xCA]),
        "deferred clean-card tail must copy RCX -> R10 (`49 89 CA`)"
    );
    assert!(
        card_tail
            .windows(reload_r9.len())
            .any(|w| *w == reload_r9),
        "deferred clean-card tail must reload R9 cursor after summary/clean write"
    );
    lo.opcost_reset_compile_guards();

    // 2. `plan_gen_tlab_loop_headers` admits a Generational loop containing both
    // `Op::Store(MemKind::Ref)` and `Op::ArrayStore(MemKind::Ref)`.
    let mut gl = Graph::empty(8);
    let s_l = gl.add(Op::Start, IrType::Control, vec![], None);
    gl.entry = s_l;
    let pre_c = gl.add(Op::Proj(0), IrType::Control, vec![s_l], None);
    let m_l = gl.add(Op::Proj(1), IrType::Memory, vec![s_l], None);
    let zero_l = gl.add(Op::Const(0), IrType::Int, vec![], None);
    let one_l = gl.add(Op::Const(1), IrType::Int, vec![], None);
    let lim_l = gl.add(Op::Const(8), IrType::Int, vec![], None);
    let region = gl.add(Op::Merge, IrType::Control, vec![pre_c, pre_c], Some(4));
    let iv = gl.add(Op::Phi, IrType::Int, vec![region, zero_l, zero_l], None);
    gl.push_safepoint(SafepointSnapshot::new(4, vec![iv], vec![], vec![]));
    let cmp = gl.add(
        Op::Cmp(crate::ir::CmpOp::Lt),
        IrType::Int,
        vec![iv, lim_l],
        None,
    );
    let ifn = gl.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = gl.add(Op::Proj(0), IrType::Control, vec![ifn], None);
    let exit_c = gl.add(Op::Proj(1), IrType::Control, vec![ifn], None);
    let o_l = gl.add(
        Op::New {
            class_id: 99,
            num_fields: 1,
        },
        IrType::Ref,
        vec![stay, m_l],
        Some(8),
    );
    let arr_l = gl.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 99,
        },
        IrType::Ref,
        vec![stay, o_l, one_l],
        Some(10),
    );
    let st_f = gl.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![stay, arr_l, o_l, zero_l, o_l],
        Some(12),
    );
    let st_a = gl.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![stay, st_f, arr_l, zero_l, o_l],
        Some(14),
    );
    let _keep_l = gl.add(Op::KeepAlive, IrType::Void, vec![stay, st_a], None);
    let iv_next = gl.add(Op::Add, IrType::Int, vec![iv, one_l], None);
    gl.nodes[region as usize].inputs[1] = stay;
    gl.nodes[iv as usize].inputs[2] = iv_next;
    gl.exit = gl.add(Op::Return, IrType::Void, vec![exit_c], Some(18));

    let mut lo_l = lowerer_for_graph(gl, 8192);
    lo_l.tlab_announce_classes.insert(99);
    lo_l.new_object = 0x1111;
    lo_l.newarray = 0x2222;
    lo_l.tlab_post_init = 0x3333;
    lo_l.frame_record = 0x4444;
    lo_l.reloc_emit_on = true;
    lo_l.mir_mode = MirMode::Off;
    lo_l.reg_alloc_on = true;
    lo_l.publish_at_def_on = true;
    lo_l.ref_residency_on = true;
    lo_l.context_slot_off = 32;
    lo_l.shadow_thread_slot_off = 16;
    lo_l.tlab_cursor_off = 8;
    lo_l.tlab_end_off = 16;
    lo_l.sp_id_slot_off = 24;
    lo_l.frame_block = vec![-8];
    lo_l.frame_block_shared = true;
    lo_l.ref_store_gates = Some(gates);
    lo_l.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo_l.ir_card_view = Some((view, true));
    lo_l.prealloc_phi_slots().expect("phi slots");
    lo_l.plan_gen_tlab_loop_headers();
    let hdr_b = lo_l.schedule.node_to_block[region as usize];
    assert!(
        lo_l.gen_tlab_loop_headers.contains_key(&hdr_b),
        "Generational loop with Store(Ref) + ArrayStore(Ref) must be admitted for preheader R10 hoisting"
    );
}

#[test]
fn gen_tlab_newarray_direct_r9_commit_and_test_r10_elision() {
    let make_plan = |thread_tls_disp: u32, const_length: Option<u32>| {
        crate::runtime_lowering::InlineTlabArrayPlan {
            thread_slot_off: 16,
            thread_tls_disp,
            cursor_off: 8,
            end_off: 16,
            context_off: 32,
            atype: 10, // T_INT
            length_off: 40,
            announce: 0,
            component_class_id: None,
            const_length,
        }
    };
    let data_disp = cratonvm_types::ARRAY_DATA_OFFSET as u8;
    for (const_length, expected_lea) in [
        (Some(4u32), vec![0x4D, 0x8D, 0x8B]),              // LEA R9, [R11 + disp32]
        (None, vec![0x4D, 0x8D, 0x4C, 0x13, data_disp]),   // LEA R9, [R11 + RDX + data_disp]
    ] {
        let mut buf = ExecutableBuffer::new(1024).unwrap();
        let mut slow = Vec::new();
        assert!(
            crate::runtime_lowering::emit_inline_tlab_newarray_fast_path_ir_gen_opts(
                &mut buf,
                &make_plan(0x100, const_length),
                0x2000,
                0,
                &mut slow,
                None,
                crate::runtime_lowering::GenTlabFastOpts {
                    direct_dst: Some(14),
                    skip_thread_load: true,
                    skip_align_check: true,
                    cursor_in_r9: true,
                    update_cursor_r9: true,
                },
            )
        );
        let code = buf.as_slice();
        assert!(!code.windows(3).any(|w| w == [0x4D, 0x85, 0xD2]), "TEST R10, R10 elided");
        assert!(!code.windows(3).any(|w| w == [0x49, 0x89, 0xC1]), "MOV R9, RAX elided");
        assert!(code.windows(expected_lea.len()).any(|w| w == expected_lea.as_slice()));
        assert!(code.windows(3).any(|w| w == [0x4D, 0x3B, 0x8A])); // CMP R9, [R10 + end]
        assert!(code.windows(3).any(|w| w == [0x4D, 0x89, 0x8A])); // MOV [R10 + cursor], R9
        assert!(code.windows(3).any(|w| w == [0x4D, 0x89, 0xDE])); // MOV R14, R11
        if const_length.is_none() && crate::runtime_lowering::ir_alloc_prefetch_enabled() {
            assert!(code
                .windows(4)
                .any(|w| w == [0x41, 0x0F, 0x0D, 0x89] || w == [0x41, 0x0F, 0x18, 0x81]));
            assert!(!code
                .windows(3)
                .any(|w| w == [0x0F, 0x0D, 0x88] || w == [0x0F, 0x18, 0x80]));
        }
    }

    // Without TLS mirror (thread_tls_disp == 0), TEST R10, R10 is kept as a safety guard.
    let mut no_tls_buf = ExecutableBuffer::new(1024).unwrap();
    let mut no_tls_slow = Vec::new();
    assert!(
        crate::runtime_lowering::emit_inline_tlab_newarray_fast_path_ir_gen_opts(
            &mut no_tls_buf,
            &make_plan(0, Some(4)),
            0x2000,
            0,
            &mut no_tls_slow,
            None,
            crate::runtime_lowering::GenTlabFastOpts {
                direct_dst: Some(14),
                skip_thread_load: true,
                skip_align_check: true,
                cursor_in_r9: true,
                update_cursor_r9: true,
            },
        )
    );
    assert!(no_tls_buf.as_slice().windows(3).any(|w| w == [0x4D, 0x85, 0xD2]));
}
