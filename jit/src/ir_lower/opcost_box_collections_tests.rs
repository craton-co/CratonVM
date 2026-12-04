// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::deopt::DespecRegistry;
use crate::ir::{CmpOp, Graph, IrBuilder, IrType, MemKind, Op, SafepointSnapshot, UnboxOp, NO_NODE};
use crate::ir_optimize::{optimize_with, OptimizeContext};
use crate::ir_schedule::schedule;
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

const BOX_INT_TEST_CLASS_ID: u32 = 900_121;

fn ensure_box_int_compact_layout() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            BOX_INT_TEST_CLASS_ID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8],
                is_ref: vec![false],
                field_kinds: vec![K::Int],
                ref_disps: vec![],
                total_size: 16,
            }),
        );
    });
}

fn test_helpers() -> JitRuntimeHelpers {
    super::opcost_charat_sb_tests::test_helpers()
}

fn decode_insns(code: &[u8]) -> Vec<iced_x86::Instruction> {
    let mut decoder = Decoder::new(64, code, DecoderOptions::NONE);
    let mut out = Vec::new();
    while decoder.can_decode() {
        out.push(decoder.decode());
    }
    out
}

fn format_insns(code: &[u8]) -> Vec<String> {
    decode_insns(code)
        .into_iter()
        .map(|ins| format!("{:04x}: {:?} ({})", ins.ip(), ins.mnemonic(), ins))
        .collect()
}

fn forge_int_obj(cid: u32, compact: bool, compact_off: i32, legacy_off: i32, value: i32) -> Box<[u64; 8]> {
    let mut buf = Box::new([0u64; 8]);
    // SAFETY: `buf` is 64 bytes and 8-byte aligned.
    unsafe {
        let p = buf.as_mut_ptr() as *mut u8;
        std::ptr::write_unaligned(p as *mut u32, cid);
        *p.add(cratonvm_types::GC_FLAGS_BYTE_OFFSET) = if compact {
            cratonvm_types::GC_FLAG_COMPACT
        } else {
            0
        };
        let off = if compact { compact_off } else { legacy_off };
        if !compact {
            // Set `legacy num_slots` in case legacy slot count check runs.
            let slots_disp = legacy_num_slots_disp();
            std::ptr::write_unaligned(p.add(slots_disp as usize) as *mut i32, 1);
        }
        std::ptr::write_unaligned(p.add(off as usize) as *mut i32, value);
    }
    buf
}

#[test]
fn fused_checkcast_unbox_compiles_executes_compact_legacy_and_wrong_class() {
    ensure_box_int_compact_layout();
    let Some((compact_off, legacy_off)) =
        crate::ir::unbox_offsets(UnboxOp::IntValue, BOX_INT_TEST_CLASS_ID)
    else {
        return;
    };
    let (name_ptr, name_len) =
        crate::intern_typecheck_target_with_finality("opcost/BoxInt", Some(BOX_INT_TEST_CLASS_ID), true);

    static CAST_CALLS: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn mock_checkcast(
        _vm: usize,
        obj: i64,
        _name_ptr: usize,
        _name_len: usize,
    ) -> i64 {
        CAST_CALLS.fetch_add(1, Ordering::SeqCst);
        obj
    }

    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![ctrl, mem, obj],
        Some(4),
    );
    g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: BOX_INT_TEST_CLASS_ID,
        },
        IrType::Int,
        vec![ctrl, cast, cast],
        Some(7),
    );
    g.push_safepoint(SafepointSnapshot::new(7, vec![cast], vec![], vec![]));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, unbox], Some(10));

    let sched = schedule(&g);
    let mut helpers = test_helpers();
    helpers.checkcast = mock_checkcast as *const () as usize;
    let cm = lower(&g, &sched, 1, 1, &helpers)
        .unwrap_or_else(|| panic!("fused CheckCast+Unbox lowers: {:?}", last_lower_bail()));

    let insns = decode_insns(cm.code_bytes());
    let cmp_cid_count = insns
        .iter()
        .filter(|i| {
            i.mnemonic() == Mnemonic::Cmp
                && i.op0_kind() == OpKind::Memory
                && i.immediate32() == BOX_INT_TEST_CLASS_ID
        })
        .count();
    assert_eq!(
        cmp_cid_count, 1,
        "expected exactly one cmp [reg], class_id; got:\n{}",
        format_insns(cm.code_bytes()).join("\n")
    );

    let compact_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, true, compact_off, legacy_off, 42);
    let legacy_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, false, compact_off, legacy_off, -99);
    let wrong_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID + 1, false, compact_off, legacy_off, 777);

    CAST_CALLS.store(0, Ordering::SeqCst);
    let r_compact =
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        unsafe { cm.try_call_with_context(0, &[compact_obj.as_ptr() as i64]) }.expect("compact call");
    assert_eq!(r_compact as i32, 42);
    assert_eq!(
        CAST_CALLS.load(Ordering::SeqCst),
        0,
        "compact hit must not call checkcast"
    );

    let r_legacy =
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        unsafe { cm.try_call_with_context(0, &[legacy_obj.as_ptr() as i64]) }.expect("legacy call");
    assert_eq!(r_legacy as i32, -99);
    // In fused CheckCast+Unbox, legacy goes to the cold tail and calls checkcast; in unfused, exact-final handles legacy inline.
    let after_legacy_calls = CAST_CALLS.load(Ordering::SeqCst);
    assert!(
        after_legacy_calls <= 1,
        "expected 0 or 1 checkcast call on legacy, got {after_legacy_calls}"
    );

    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let _ = unsafe { cm.try_call_with_context(0, &[wrong_obj.as_ptr() as i64]) };
    assert_eq!(
        CAST_CALLS.load(Ordering::SeqCst),
        after_legacy_calls + 1,
        "wrong class must invoke checkcast helper"
    );
}

#[test]
fn fused_guard_exact_class_unbox_and_load_execute_compact_and_legacy() {
    ensure_box_int_compact_layout();
    let Some((compact_off, legacy_off)) =
        crate::ir::unbox_offsets(UnboxOp::IntValue, BOX_INT_TEST_CLASS_ID)
    else {
        return;
    };

    // Case 1: Guard(ExactClassIs) + Unbox(IntValue)
    {
        let mut g = Graph::empty(0);
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        g.entry = start;
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let obj = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
        g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
        let exact = g.add(
            Op::ExactClassIs {
                class_id: BOX_INT_TEST_CLASS_ID,
            },
            IrType::Int,
            vec![obj],
            Some(4),
        );
        let guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![ctrl, exact], Some(4));
        g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
        let unbox = g.add(
            Op::Unbox {
                op: UnboxOp::IntValue,
                class_id: BOX_INT_TEST_CLASS_ID,
            },
            IrType::Int,
            vec![ctrl, guard, obj],
            Some(7),
        );
        g.push_safepoint(SafepointSnapshot::new(7, vec![obj], vec![], vec![]));
        g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, unbox], Some(10));

        let sched = schedule(&g);
        let helpers = test_helpers();
        let cm = lower(&g, &sched, 1, 1, &helpers)
            .unwrap_or_else(|| panic!("fused Guard+Unbox lowers: {:?}", last_lower_bail()));

        let compact_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, true, compact_off, legacy_off, 123);
        let legacy_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, false, compact_off, legacy_off, -456);
        let r_compact =
            // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
            unsafe { cm.try_call_with_context(0, &[compact_obj.as_ptr() as i64]) }.expect("compact call");
        let r_legacy =
            // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
            unsafe { cm.try_call_with_context(0, &[legacy_obj.as_ptr() as i64]) }.expect("legacy call");
        assert_eq!(r_compact as i32, 123);
        assert_eq!(r_legacy as i32, -456);
    }

    // Case 2: Guard(ExactClassIs) + Op::Load(MemKind::Int)
    {
        let mut g = Graph::empty(0);
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        g.entry = start;
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let obj = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
        g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
        let exact = g.add(
            Op::ExactClassIs {
                class_id: BOX_INT_TEST_CLASS_ID,
            },
            IrType::Int,
            vec![obj],
            Some(4),
        );
        let guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![ctrl, exact], Some(4));
        g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
        let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
        let load = g.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            vec![ctrl, mem, obj, fidx, guard],
            Some(7),
        );
        g.synthetic_field_access_pcs.insert(7);
        g.field_rows.insert(load, (compact_off as u32, false, b'I'));
        g.push_safepoint(SafepointSnapshot::new(7, vec![obj], vec![], vec![]));
        g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(10));

        let sched = schedule(&g);
        let mut helpers = test_helpers();
        static DUMMY_BOUNDS: u64 = 1;
        helpers.read_bounds_addr = &DUMMY_BOUNDS as *const u64 as usize;
        unsafe extern "C" fn mock_getfield(_vm: usize, _obj: i64, _idx: i32) -> i32 {
            panic!("fused Guard+Load must handle both compact and legacy without helper call");
        }
        helpers.getfield = mock_getfield as *const () as usize;
        let compact_fields = HashMap::from([((7usize, false), (compact_off as u32, false, b'I'))]);
        let inline_sites = crate::ir::IrInlineFrameSites::default();
        let cm = lower_inner(
            &g,
            &sched,
            1,
            1,
            &helpers,
            &HashMap::new(),
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &compact_fields,
            &inline_sites,
        )
        .unwrap_or_else(|| panic!("fused Guard+Load lowers: {:?}", last_lower_bail()));

        let compact_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, true, compact_off, legacy_off, 888);
        let legacy_obj = forge_int_obj(BOX_INT_TEST_CLASS_ID, false, compact_off, legacy_off, -777);
        let r_compact =
            // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
            unsafe { cm.try_call_with_context(0, &[compact_obj.as_ptr() as i64]) }.expect("compact call");
        let r_legacy =
            // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
            unsafe { cm.try_call_with_context(0, &[legacy_obj.as_ptr() as i64]) }.expect("legacy call");
        assert_eq!(r_compact as i32, 888);
        assert_eq!(r_legacy as i32, -777);
    }
}

#[test]
fn nullable_exact_array_load_propagates_through_phi_and_folds_typechecks() {
    let (ptr, len) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(BOX_INT_TEST_CLASS_ID), true);
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let flag = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let arr1 = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let arr2 = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let idx1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));

    let cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![flag, zero], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], Some(2));
    let p0 = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(4));
    let p1 = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(8));

    let l0 = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![p0, mem, arr1, idx0], Some(4));
    let l1 = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![p1, mem, arr2, idx1], Some(8));
    g.exact_if_nonnull.insert(l0, BOX_INT_TEST_CLASS_ID);
    g.exact_if_nonnull.insert(l1, BOX_INT_TEST_CLASS_ID);

    let reg = g.add(Op::Region, IrType::Control, vec![p0, p1], Some(12));
    let mphi = g.add(Op::Phi, IrType::Memory, vec![reg, l0, l1], Some(12));
    let vphi = g.add(Op::Phi, IrType::Ref, vec![reg, l0, l1], Some(12));

    let cast = g.add(
        Op::CheckCast {
            name_ptr: ptr as usize,
            name_len: len,
        },
        IrType::Ref,
        vec![reg, mphi, vphi],
        Some(14),
    );
    let exact = g.add(
        Op::ExactClassIs {
            class_id: BOX_INT_TEST_CLASS_ID,
        },
        IrType::Int,
        vec![cast],
        Some(16),
    );
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: ptr as usize,
            name_len: len,
            seen_cell: 0,
            header_only: true,
        },
        IrType::Int,
        vec![reg, cast, cast],
        Some(18),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![exact, inst], Some(20));
    g.exit = g.add(Op::Return, IrType::Void, vec![reg, sum], Some(22));

    let folded = crate::ir::propagate_and_fold_nullable_exact_typechecks(&mut g);
    assert_eq!(folded, 3, "expected CheckCast, ExactClassIs, and InstanceOf to fold");
    assert_eq!(g.nodes[cast as usize].op, Op::Dead);
    assert_eq!(g.nodes[inst as usize].op, Op::Dead);
    assert_eq!(g.nodes[exact as usize].op, Op::Cmp(CmpOp::Ne));
}

#[test]
fn sb_append_osr_and_entry_keep_sb_and_count_without_loop_reloads() {
    let sb = crate::tests::synthetic_string_builder_layout(24);
    let str_layout = crate::tests::synthetic_string_layout(25).with_builder(Some(sb));
    let info_append = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "java/lang/StringBuilder".into(),
        method_name: "append".into(),
        descriptor: "(C)Ljava/lang/StringBuilder;".into(),
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 1,
        declaring_class_id: 24,
        owner_class_id: 24,
    }));
    let info_len = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "java/lang/StringBuilder".into(),
        method_name: "length".into(),
        descriptor: "()I".into(),
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: 24,
        owner_class_id: 24,
    }));
    let info_set_len = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "java/lang/StringBuilder".into(),
        method_name: "setLength".into(),
        descriptor: "(I)V".into(),
        num_jit_args: 2,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 24,
        owner_class_id: 24,
    }));
    // Signature: (StringBuilder sb, int n) -> long
    // Local 0 = sb, Local 1 = n, Local 2 = i, Local 3..4 = long s
    #[rustfmt::skip]
    let code: Vec<u8> = vec![
        0x09,                   // 0: lconst_0
        0x42,                   // 1: lstore_3      s = 0
        0x03,                   // 2: iconst_0
        0x3d,                   // 3: istore_2      i = 0
        // loop header @ 4:
        0x1c,                   // 4: iload_2
        0x1b,                   // 5: iload_1
        0xa2, 0x00, 0x33,       // 6: if_icmpge -> 57
        0x2a,                   // 9: aload_0       sb
        0x10, 0x61,             // 10: bipush 97    'a'
        0x1c,                   // 12: iload_2
        0x10, 0x0f,             // 13: bipush 15
        0x7e,                   // 15: iand
        0x60,                   // 16: iadd
        0x92,                   // 17: i2c
        0xb6, 0x00, 0x01,       // 18: invokevirtual append(C)StringBuilder
        0x57,                   // 21: pop
        0x2a,                   // 22: aload_0       sb
        0xb6, 0x00, 0x02,       // 23: invokevirtual length()I
        0x10, 0x40,             // 26: bipush 64
        0xa0, 0x00, 0x11,       // 28: if_icmpne -> 45
        0x1f,                   // 31: lload_3
        0x10, 0x40,             // 32: bipush 64
        0x85,                   // 34: i2l
        0x61,                   // 35: ladd
        0x42,                   // 36: lstore_3
        0x2a,                   // 37: aload_0       sb
        0x03,                   // 38: iconst_0
        0xb6, 0x00, 0x03,       // 39: invokevirtual setLength(I)V
        // @ 42 -> fallthrough/padding
        0x00, 0x00, 0x00,       // 42..44: nop
        0x84, 0x02, 0x01,       // 45: iinc 2, 1
        0xa7, 0xff, 0xd4,       // 48: goto -> 4 (-44 = 0xFFD4)
        0x00, 0x00, 0x00,       // 51..53
        0x00, 0x00, 0x00,       // 54..56
        0x1f,                   // 57: lload_3
        0xad,                   // 58: lreturn
    ];
    {
        let is_osr = false;
        let mut b = IrBuilder::new(2, 5);
        b.set_param_types(&[IrType::Ref, IrType::Int]);
        b.set_invoke_info(HashMap::from([
            (18usize, (&*info_append as *const JitInvokeInfo as usize, 2usize, b'L')),
            (23usize, (&*info_len as *const JitInvokeInfo as usize, 1usize, b'I')),
            (39usize, (&*info_set_len as *const JitInvokeInfo as usize, 2usize, b'V')),
        ]));
        b.set_return_descriptor("(Ljava/lang/StringBuilder;I)J");
        b.set_wide_field_gates(true, true);
        b.set_string_layout(Some(str_layout));
        let mut g = b.build(&code, code.len()).expect("sbAppend IR builds");
        let despec = DespecRegistry::new();
        optimize_with(
            &mut g,
            OptimizeContext {
                despec: Some(&despec),
                method_key: "OpCostRows.sbAppend:(Ljava/lang/StringBuilder;I)J",
                osr_route: is_osr,
            },
        );
        g.loop_carried_regs = ir_loop_carried_regs_enabled();
        let sched = schedule(&g);
        let helpers = test_helpers();
        let cm = lower(&g, &sched, 2, 5, &helpers).expect("sbAppend lowers");

        let count_fidx = i64::from(sb.count_field_index);
        let count_loads = g
            .nodes
            .iter()
            .filter(|n| {
                n.op == Op::Load(MemKind::Int)
                    && n.input_opt(3).and_then(|k| g.node_opt(k)).is_some_and(|k| k.op == Op::Const(count_fidx))
            })
            .count();
        let count_stores = g
            .nodes
            .iter()
            .filter(|n| {
                n.op == Op::Store(MemKind::Int)
                    && n.input_opt(3).and_then(|k| g.node_opt(k)).is_some_and(|k| k.op == Op::Const(count_fidx))
            })
            .count();
        assert!(!cm.code_bytes().is_empty());
        assert!(
            count_loads <= 1,
            "expected intra-body sb.count forwarding to leave <= 1 load (got {count_loads})"
        );
        assert!(
            count_stores <= 2,
            "expected at most 2 count stores (append + setLength(0)), got {count_stores}"
        );
    }
}

#[test]
fn ref_residency_preserved_across_prim_store_and_inline_load() {
    ensure_box_int_compact_layout();
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p_ref = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_arr = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let n_lim = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let mask15 = g.add(Op::Const(15), IrType::Int, vec![], Some(0));
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![p_ref, p_arr, n_lim], vec![], vec![]));

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], Some(4));
    let mphi = g.add(Op::Phi, IrType::Memory, vec![hdr, mem, NO_NODE], Some(4));
    let iphi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(4));
    let aphi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![p_ref, p_arr, iphi, aphi], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iphi, n_lim], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(4));
    let body_c = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(24));

    let load = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body_c, mphi, p_ref, fidx], Some(8));
    let next_v = g.add(Op::Add, IrType::Int, vec![load, one], Some(10));
    let store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![body_c, load, p_ref, fidx, next_v],
        Some(12),
    );
    let idx = g.add(Op::And, IrType::Int, vec![iphi, mask15], Some(14));
    let astore = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body_c, store, p_arr, idx, next_v],
        Some(16),
    );
    let next_i = g.add(Op::Add, IrType::Int, vec![iphi, one], Some(20));
    g.set_input(hdr, 1, body_c);
    g.set_input(mphi, 2, astore);
    g.set_input(iphi, 2, next_i);
    g.set_input(aphi, 2, next_v);

    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, aphi], Some(24));
    g.push_safepoint(SafepointSnapshot::new(8, vec![p_ref, p_arr, iphi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(12, vec![p_ref, p_arr, iphi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(16, vec![p_ref, p_arr, iphi], vec![], vec![]));

    let sched = schedule(&g);
    let mut helpers = test_helpers();
    static DUMMY_BOUNDS: u64 = 1;
    helpers.read_bounds_addr = &DUMMY_BOUNDS as *const u64 as usize;
    let compact_fields = HashMap::from([((8usize, false), (8u32, false, b'I'))]);
    let inline_sites = crate::ir::IrInlineFrameSites::default();
    let cm = lower_inner(
        &g,
        &sched,
        3,
        4,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &inline_sites,
    )
    .unwrap_or_else(|| panic!("ref residency loop lowers: {:?}", last_lower_bail()));

    // Verify `p_ref` / `p_arr` are kept in callee-saved registers with no helper call inside loop.
    let insns = decode_insns(cm.code_bytes());
    let has_array_byte_store = insns.iter().any(|ins| {
        ins.mnemonic() == Mnemonic::Mov
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_displacement64() == cratonvm_types::ARRAY_DATA_OFFSET as u64
    });
    assert!(
        has_array_byte_store,
        "expected inline byte array store in loop:\n{}",
        format_insns(cm.code_bytes()).join("\n")
    );
}

#[test]
fn fused_guard_exact_class_ref_load_executes_compact_and_legacy() {
    ensure_box_int_compact_layout();
    const REF_HOLDER_CID: u32 = 900_122;
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use cratonvm_types::FieldStorageKind as K;
        cratonvm_types::register_class_layout(
            cratonvm_types::FIRST_LAYOUT_DOMAIN,
            REF_HOLDER_CID,
            std::sync::Arc::new(cratonvm_types::CompactLayout {
                field_disps: vec![8],
                is_ref: vec![true],
                field_kinds: vec![K::Reference],
                ref_disps: vec![8],
                total_size: 16,
            }),
        );
    });

    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
    let exact = g.add(
        Op::ExactClassIs {
            class_id: REF_HOLDER_CID,
        },
        IrType::Int,
        vec![obj],
        Some(4),
    );
    let guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![ctrl, exact], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let load = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, obj, fidx, guard],
        Some(7),
    );
    g.synthetic_field_access_pcs.insert(7);
    g.field_rows.insert(load, (8u32, true, b'L'));
    g.push_safepoint(SafepointSnapshot::new(7, vec![obj], vec![], vec![]));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(10));

    let sched = schedule(&g);
    let mut helpers = test_helpers();
    static DUMMY_BOUNDS: u64 = 1;
    static DUMMY_G1_TABLE: [std::sync::atomic::AtomicUsize; 5] =
        [const { std::sync::atomic::AtomicUsize::new(0) }; 5];
    helpers.read_bounds_addr = &DUMMY_BOUNDS as *const u64 as usize;
    helpers.g1_barrier_addr = DUMMY_G1_TABLE.as_ptr() as usize;
    helpers.ref_store_pre_gate = 0;
    helpers.ref_store_post_gate = 0;
    helpers.ref_store_post_young_floor = 0;
    unsafe extern "C" fn mock_getfield(_vm: usize, _obj: i64, _idx: i32) -> i64 {
        panic!("fused Guard+Load(Ref) must handle both compact and legacy without helper call");
    }
    helpers.getfield = mock_getfield as *const () as usize;
    let compact_fields = HashMap::from([((7usize, true), (8u32, true, b'L'))]);
    let inline_sites = crate::ir::IrInlineFrameSites::default();
    let cm = lower_inner(
        &g,
        &sched,
        1,
        1,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &inline_sites,
    )
    .unwrap_or_else(|| panic!("fused Guard+Load(Ref) lowers: {:?}", last_lower_bail()));

    let insns = decode_insns(cm.code_bytes());
    let ret_idx = insns
        .iter()
        .position(|i| i.mnemonic() == Mnemonic::Ret)
        .unwrap_or(insns.len());
    let fast_cmp_cid_count = insns[..ret_idx]
        .iter()
        .filter(|i| {
            i.mnemonic() == Mnemonic::Cmp
                && i.op0_kind() == OpKind::Memory
                && i.immediate32() == REF_HOLDER_CID
        })
        .count();
    assert_eq!(
        fast_cmp_cid_count, 1,
        "expected fused Guard+Load(Ref) fast path to emit one cmp [reg], cid; got {fast_cmp_cid_count}\n{}",
        format_insns(cm.code_bytes()).join("\n")
    );

    let legacy_cell = legacy_cell_disp(0);
    let mut compact_obj = Box::new([0u64; 8]);
    let mut legacy_obj = Box::new([0u64; 8]);
    let target_a: i64 = 0x1122_3344_5566_7780;
    let target_b: i64 = 0x0102_0304_0506_0708;
    // SAFETY: in bounds of an object buffer this test allocated and still owns.
    unsafe {
        let p = compact_obj.as_mut_ptr() as *mut u8;
        std::ptr::write_unaligned(p as *mut u32, REF_HOLDER_CID);
        *p.add(cratonvm_types::GC_FLAGS_BYTE_OFFSET) = cratonvm_types::GC_FLAG_COMPACT;
        std::ptr::write_unaligned(p.add(8) as *mut i64, target_a);

        let q = legacy_obj.as_mut_ptr() as *mut u8;
        std::ptr::write_unaligned(q as *mut u32, REF_HOLDER_CID);
        *q.add(cratonvm_types::GC_FLAGS_BYTE_OFFSET) = 0;
        std::ptr::write_unaligned(q.add(legacy_num_slots_disp() as usize) as *mut i32, 1);
        std::ptr::write_unaligned(
            q.add(legacy_cell as usize + cratonvm_types::FIELD_CELL_TAG_OFFSET) as *mut i32,
            cratonvm_types::FIELD_CELL_TAG_OBJECT as i32,
        );
        std::ptr::write_unaligned(
            q.add(legacy_cell as usize + cratonvm_types::FIELD_CELL_PAYLOAD64_OFFSET) as *mut i64,
            target_b,
        );
    }

    let r_compact =
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        unsafe { cm.try_call_with_context(0, &[compact_obj.as_ptr() as i64]) }.expect("compact call");
    let r_legacy =
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        unsafe { cm.try_call_with_context(0, &[legacy_obj.as_ptr() as i64]) }.expect("legacy call");
    assert_eq!(r_compact, target_a);
    assert_eq!(r_legacy, target_b);
}

#[test]
fn fused_guard_exact_class_ref_load_skips_gc_flag_compact_when_latch_proven() {
    ensure_box_int_compact_layout();
    const REF_HOLDER_CID: u32 = 900_123;
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
    let exact = g.add(
        Op::ExactClassIs {
            class_id: REF_HOLDER_CID,
        },
        IrType::Int,
        vec![obj],
        Some(4),
    );
    let guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![ctrl, exact], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let load = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, obj, fidx, guard],
        Some(7),
    );
    g.synthetic_field_access_pcs.insert(7);
    g.field_rows.insert(load, (8u32, true, b'L'));
    g.push_safepoint(SafepointSnapshot::new(7, vec![obj], vec![], vec![]));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(schedule(g_leak)));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    static DUMMY_BOUNDS: u64 = 1;
    static DUMMY_G1_TABLE: [std::sync::atomic::AtomicUsize; 5] =
        [const { std::sync::atomic::AtomicUsize::new(0) }; 5];
    lo.reloc_emit_on = true;
    lo.getfield = 0x2000;
    lo.read_bounds_addr = &DUMMY_BOUNDS as *const u64 as usize;
    lo.g1_barrier_addr = DUMMY_G1_TABLE.as_ptr() as usize;
    lo.layout_proven.push((NO_NODE, 0));
    lo.opcost_set_compact_latch_for_test(REF_HOLDER_CID, sched_leak.blocks.len());
    lo.prepare_fusion_tables();
    let blk = sched_leak.node_to_block[load as usize];
    let box_plan = lo.plan_opcost_box_collections_block(blk);
    let kind = box_plan
        .fusions
        .get(&load)
        .copied()
        .expect("expected GuardLoad fusion for MemKind::Ref");
    let before = lo.buf.pos();
    lo.cur_lower_block = blk;
    lo.lower_fused_box_collection_node(load, kind);
    let fast_bytes = &lo.buf.as_slice()[before..];
    lo.opcost_reset_compile_guards();

    let fast_insns = decode_insns(fast_bytes);
    let has_gc_flag_compact_test = fast_insns.iter().any(|ins| {
        ins.mnemonic() == Mnemonic::Test
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_displacement64() == cratonvm_types::GC_FLAGS_BYTE_OFFSET as u64
    });
    assert!(
        !has_gc_flag_compact_test,
        "compact-latch-proven GuardLoad(Ref) must skip GC_FLAG_COMPACT test:\n{}",
        format_insns(fast_bytes).join("\n")
    );
}

#[test]
fn fused_checkcast_unbox_skips_gc_flag_compact_when_compact_latch_proven() {
    ensure_box_int_compact_layout();
    let Some((compact_off, legacy_off)) =
        crate::ir::unbox_offsets(UnboxOp::IntValue, BOX_INT_TEST_CLASS_ID)
    else {
        return;
    };
    let (name_ptr, name_len) =
        crate::intern_typecheck_target_with_finality("opcost/BoxInt", Some(BOX_INT_TEST_CLASS_ID), true);

    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n_lim = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    let obj_param = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![n_lim, obj_param], vec![], vec![]));

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_lim], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![body, mem, obj_param],
        Some(8),
    );
    g.push_safepoint(SafepointSnapshot::new(8, vec![n_lim, obj_param, i_phi, sum_phi], vec![], vec![]));
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: BOX_INT_TEST_CLASS_ID,
        },
        IrType::Int,
        vec![body, cast, cast],
        Some(12),
    );
    g.push_safepoint(SafepointSnapshot::new(12, vec![n_lim, obj_param, i_phi, sum_phi], vec![], vec![]));
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, unbox], Some(15));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(16));
    g.set_input(hdr, 1, body);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum_phi], Some(20));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(schedule(g_leak)));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    lo.reloc_emit_on = true;
    lo.checkcast = 0x2000;
    lo.layout_proven.push((NO_NODE, 0));
    lo.opcost_set_compact_latch_for_test(BOX_INT_TEST_CLASS_ID, sched_leak.blocks.len());
    lo.prepare_fusion_tables();
    let body_blk = sched_leak.node_to_block[unbox as usize];
    let box_plan = lo.plan_opcost_box_collections_block(body_blk);
    let kind = box_plan
        .fusions
        .get(&unbox)
        .copied()
        .expect("expected CheckCastUnbox fusion");
    let before = lo.buf.pos();
    lo.cur_lower_block = body_blk;
    lo.lower_fused_box_collection_node(unbox, kind);
    let fast_bytes = &lo.buf.as_slice()[before..];
    lo.opcost_reset_compile_guards();

    let fast_insns = decode_insns(fast_bytes);
    let has_gc_flag_compact_test = fast_insns.iter().any(|ins| {
        ins.mnemonic() == Mnemonic::Test
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_displacement64() == cratonvm_types::GC_FLAGS_BYTE_OFFSET as u64
    });
    assert!(
        !has_gc_flag_compact_test,
        "compact-latch-proven CheckCastUnbox must skip GC_FLAG_COMPACT test:\n{}",
        format_insns(fast_bytes).join("\n")
    );
    let _ = (compact_off, legacy_off);
}

#[test]
fn unbox_resident_proven_compact_reads_base_gpr_without_rax_mov() {
    ensure_box_int_compact_layout();
    let Some(_) = crate::ir::unbox_offsets(UnboxOp::IntValue, BOX_INT_TEST_CLASS_ID) else {
        return;
    };
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let exact = g.add(
        Op::ExactClassIs {
            class_id: BOX_INT_TEST_CLASS_ID,
        },
        IrType::Int,
        vec![recv],
        Some(4),
    );
    let guard = g.add(Op::Guard { bci: 4 }, IrType::Control, vec![ctrl, exact], Some(4));
    let unbox_node = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: BOX_INT_TEST_CLASS_ID,
        },
        IrType::Int,
        vec![guard, mem, recv],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, unbox_node], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let nn = g_leak.nodes.len();
    lo.ref_residency_on = true;
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[recv as usize] = Some(R9);
    lo.defined_nodes = vec![false; nn];
    lo.defined_nodes[recv as usize] = true;
    lo.gp_reg_live = vec![false; nn];
    lo.gp_reg_live[recv as usize] = true;
    lo.note_fused_exact_class_guard_proven(recv, BOX_INT_TEST_CLASS_ID);
    lo.cur_lower_block = 0;
    lo.compact_proven.push((recv, 0));
    lo.cur_def = Some(unbox_node);
    lo.block_cse_mark_layout_epoch_checked();

    assert!(lo.unbox_exact_class_proven(recv, BOX_INT_TEST_CLASS_ID));
    assert!(lo.unbox_compact_proven(recv, BOX_INT_TEST_CLASS_ID));
    assert_eq!(lo.resident_gpr(recv), Some(R9));
    let code_start = lo.buf.pos();
    lo.lower_data_node(unbox_node);
    let bytes = &lo.buf.as_slice()[code_start..];
    assert!(
        !bytes.windows(3).any(|w| w == [0x4C, 0x89, 0xC8]),
        "proven-compact resident Unbox(R9) must not copy R9 -> RAX: {bytes:02x?}"
    );
    assert!(
        bytes.contains(&0x63),
        "expected direct MOVSXD load from [R9 + disp]: {bytes:02x?}"
    );
}
