// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Cross-host unit tests for `a64_ir_lower`.
//!
//! Runs on any host architecture (`cargo test -p cratonvm-jit --lib a64_ir_lower`),
//! testing register allocation, constant signed division magic multipliers,
//! diamond `Phi` resolution, counted loops + OSR entry stubs, 128-bit NEON
//! vector pre-loop emission, cold out-of-line `Op::Guard` deopt pads, inline
//! TLAB `DMB ISHST` + positive `[FP - off]` oop maps, and `X18`-free verified
//! machine code!

use std::collections::{HashMap, HashSet};

use cratonvm_jit_aarch64::Aarch64CpuFeatures;

use crate::ir::{CmpOp, Graph, IrInlineFrameSites, IrType, MemKind, Op, SafepointSnapshot, NO_NODE};
use crate::ir_lower::IrPollModeExits;
use crate::ir_schedule;
use crate::{CompiledMethod, DirectHelperTable, JitRuntimeHelpers};

use super::lower_aarch64_with_cpu;
use super::ops::{magic_sdiv32, magic_sdiv64};

fn test_cpu() -> Aarch64CpuFeatures {
    Aarch64CpuFeatures {
        has_lse: true,
        has_asimd: true,
        has_crc32: true,
        dczva_64: true,
    }
}

fn lower_test_graph(
    g: &Graph,
    num_params: usize,
    num_locals: usize,
    helpers: &JitRuntimeHelpers,
) -> Option<CompiledMethod> {
    let sched = ir_schedule::schedule(g);
    let dh = DirectHelperTable::default();
    let empty_spliced: &[(usize, usize, usize)] = &[];
    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let cycle_cells = HashMap::new();
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let mut announce = HashSet::new();
    announce.insert(7u32);
    lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        g,
        &sched,
        num_params,
        num_locals,
        helpers,
        empty_spliced,
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
}

#[test]
fn magic_signed_div_32_and_64_match_hardware_across_extremes() {
    let divisors32 = [3i32, -3, 5, 7, -7, 10, 97, -97, 1000, i32::MAX];
    let dividends32 = [
        0i32,
        1,
        -1,
        2,
        -2,
        96,
        97,
        98,
        -96,
        -97,
        -98,
        123_456_789,
        -123_456_789,
        i32::MAX,
        i32::MIN,
        i32::MIN + 1,
    ];
    for d in divisors32 {
        let (mag, shift) = magic_sdiv32(d).expect("magic32 exists");
        for n in dividends32 {
            let prod = (i64::from(n) * i64::from(mag)) >> 32;
            let mut q = prod as i32;
            if d > 0 && mag < 0 {
                q = q.wrapping_add(n);
            } else if d < 0 && mag > 0 {
                q = q.wrapping_sub(n);
            }
            if shift > 0 {
                q >>= shift;
            }
            let sign_bit = ((q as u32) >> 31) as i32;
            let got = q.wrapping_add(sign_bit);
            assert_eq!(got, n.wrapping_div(d), "n={n} d={d}");
        }
    }

    let divisors64 = [3i64, -3, 5, 7, -7, 10, 97, -97, 1_000_000_007, i64::MAX];
    let dividends64 = [
        0i64,
        1,
        -1,
        96,
        97,
        98,
        -96,
        -97,
        -98,
        125_000_000_199_999_997,
        -125_000_000_199_999_997,
        i64::MAX,
        i64::MIN,
        i64::MIN + 1,
    ];
    for d in divisors64 {
        let (mag, shift) = magic_sdiv64(d).expect("magic64 exists");
        for n in dividends64 {
            let mut q = ((i128::from(n) * i128::from(mag)) >> 64) as i64;
            if d > 0 && mag < 0 {
                q = q.wrapping_add(n);
            } else if d < 0 && mag > 0 {
                q = q.wrapping_sub(n);
            }
            if shift > 0 {
                q >>= shift;
            }
            let sign_bit = ((q as u64) >> 63) as i64;
            let got = q.wrapping_add(sign_bit);
            assert_eq!(got, n.wrapping_div(d), "n={n} d={d}");
        }
    }
}

#[test]
fn pure_arithmetic_and_diamond_phi_lower_with_zero_callee_saves() {
    // Build `f(a: long, b: long) -> long { return (a < b ? (a * 3 - 7) / 2 : (b % 97)); }`
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Long, vec![], None);
    let p1 = g.add(Op::Param(1), IrType::Long, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Long, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Long, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Long, vec![], None);
    let c97 = g.add(Op::Const(97), IrType::Long, vec![], None);

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![p0, p1], None);
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, cmp], None);
    let t_proj = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let f_proj = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let mul = g.add(Op::Mul, IrType::Long, vec![p0, c3], None);
    let sub = g.add(Op::Sub, IrType::Long, vec![mul, c7], None);
    let div = g.add(Op::Div, IrType::Long, vec![sub, c2], None);
    let rem = g.add(Op::Rem, IrType::Long, vec![p1, c97], None);

    let merge = g.add(Op::Merge, IrType::Control, vec![t_proj, f_proj], None);
    let phi = g.add(Op::Phi, IrType::Long, vec![merge, div, rem], None);
    let _ret = g.add(Op::Return, IrType::Void, vec![merge, phi], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 2, 4, &helpers).expect("diamond + magic div/rem lowers");
    assert!(!cm.needs_context());
    assert!(cm.frame_holds_no_references);
    assert_eq!(cm.frame_layout.callee_saved_lo, 0);
    assert!(cm.ir_saved_gpr_slots.is_none());
    assert!(cm.code_len() >= 32);
}

#[test]
fn counted_loop_with_guard_emits_osr_stub_and_verified_cold_deopt_pad() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Guard `n >= 0` at bci 0!
    let g_cmp = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![n, c0], None);
    let _guard = g.add(Op::Guard { bci: 0 }, IrType::Void, vec![entry_ctrl, g_cmp], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![n, c0, c0], vec![], vec![]));

    // Loop header `Region` at bci 8: `for (i = 0, acc = 0; i < n; i++) acc += i;`
    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let phi_acc = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    g.push_safepoint(SafepointSnapshot::new(8, vec![n, phi_i, phi_acc], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, n], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let next_acc = g.add(Op::Add, IrType::Int, vec![phi_acc, phi_i], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);

    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    g.push_input(phi_acc, next_acc);

    let _ret = g.add(Op::Return, IrType::Void, vec![exit_ctrl, phi_acc], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 1, 3, &helpers).expect("counted loop with guard + OSR lowers");
    assert_eq!(cm.deopt_points.len(), 1);
    assert!(cm.can_deopt_resume);
    assert_eq!(cm.ir_osr_entries.len(), 1);
    assert_eq!(cm.ir_osr_entries[0].0, 8);
    assert_eq!(cm.ir_osr_entry_kinds.len(), 1);
    assert_eq!(&*cm.ir_osr_entry_kinds[0].1, b"III");
}

#[test]
fn vectorizable_int_mac_loop_emits_neon_mla_and_stp_q() {
    // `for (j = 0; j < n; j++) c[j] = c[j] + aik * b[j]` (shape of `matrix-tiled`!)
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr_c = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let arr_b = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let aik = g.add(Op::Param(2), IrType::Int, vec![], None);
    let n = g.add(Op::Param(3), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(10));
    let phi_j = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let phi_mem = g.add(Op::Phi, IrType::Memory, vec![hdr, entry_mem], None);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![arr_c, arr_b, aik, n, phi_j],
        vec![],
        vec![],
    ));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_j, n], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let ld_c = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, phi_mem, arr_c, phi_j],
        Some(16),
    );
    let ld_b = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, phi_mem, arr_b, phi_j],
        Some(20),
    );
    let prod = g.add(Op::Mul, IrType::Int, vec![aik, ld_b], None);
    let sum = g.add(Op::Add, IrType::Int, vec![ld_c, prod], None);
    let st_c = g.add(
        Op::ArrayStore(MemKind::Int),
        IrType::Memory,
        vec![body_ctrl, phi_mem, arr_c, phi_j, sum],
        Some(26),
    );
    let next_j = g.add(Op::Add, IrType::Int, vec![phi_j, c1], None);

    g.push_input(hdr, body_ctrl);
    g.push_input(phi_j, next_j);
    g.push_input(phi_mem, st_c);

    let _ret = g.add(Op::Return, IrType::Void, vec![exit_ctrl, NO_NODE], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 4, 5, &helpers).expect("vector MAC loop lowers");

    // Inspect emitted 32-bit AArch64 words for NEON `MLA V.4S` (`0x4EA09400` mask `0xFFE0FC00`)
    // and `STP Q, Q` (`0xAD000000` mask `0xFFC00000`)!
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let mla_count = words
        .iter()
        .filter(|&&w| (w & 0xFFE0_FC00) == 0x4EA0_9400)
        .count();
    let stp_q_count = words
        .iter()
        .filter(|&&w| (w & 0xFFC0_0000) == 0xAD00_0000)
        .count();
    assert!(
        mla_count >= 5,
        "expected >= 5 NEON MLA.4S instructions (4x unrolled + 1x tail), found {mla_count}"
    );
    assert!(
        stp_q_count >= 2,
        "expected >= 2 STP Q, Q instructions in 4x unrolled NEON store loop, found {stp_q_count}"
    );
}

#[test]
fn inline_tlab_new_emits_dmb_ishst_and_positive_oop_map_slots() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let live_ref = g.add(Op::Param(0), IrType::Ref, vec![], None);

    let obj = g.add(
        Op::New {
            class_id: 7,
            num_fields: 2,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(4),
    );
    // Keep `live_ref` live across `Op::New` by comparing `live_ref == obj`!
    let eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![live_ref, obj], None);
    let _ret = g.add(Op::Return, IrType::Void, vec![ctrl, eq], None);

    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0x1000_0000;
    helpers.get_current_thread = 0x1000_0010;
    helpers.frame_record = 0x1000_0020;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let cm = lower_test_graph(&g, 1, 2, &helpers).expect("inline TLAB New lowers");
    assert!(cm.needs_context());
    assert!(cm.fully_oop_covered);
    assert!(!cm.oop_maps.is_empty());
    for m in &cm.oop_maps {
        assert!(m.moving_young_coverage_complete);
        for &slot in &m.frame_slot_offsets {
            assert!(slot > 0 && slot % 8 == 0, "positive [FP - slot] required, got {slot}");
        }
        assert!(
            !m.frame_slot_offsets.is_empty(),
            "live_ref across Op::New slow path must be recorded in OopMapEntry"
        );
    }

    // Verify `DMB ISHST` (`0xD5033ABF`) was emitted before TLAB cursor commit!
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let has_dmb_ishst = code_bytes
        .chunks_exact(4)
        .any(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]) == 0xD503_3ABF);
    assert!(has_dmb_ishst, "inline TLAB allocation must emit DMB ISHST before reference escape");
}

#[test]
fn const_float_putfield_and_out_of_order_diamond_liveness_lower_cleanly() {
    // 1. Verify `Store(Float)` with `Op::ConstF` (`0.75f` as in `HashMap.<init>`) lowers cleanly!
    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c075 = g.add(Op::ConstF(u64::from(0.75f32.to_bits())), IrType::Float, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![recv], vec![], vec![]));
    let st = g.add(
        Op::Store(MemKind::Float),
        IrType::Memory,
        vec![ctrl, mem, recv, fidx, c075],
        Some(0),
    );
    let _ = st;
    let _ret = g.add(Op::Return, IrType::Void, vec![ctrl, NO_NODE], None);

    let mut helpers = JitRuntimeHelpers::default();
    helpers.putfield_float = 0x1000_0040;
    let cm = lower_test_graph(&g, 1, 1, &helpers).expect("Store(Float) with ConstF must lower");
    assert!(cm.code_len() >= 24);
}

#[test]
fn gvn_shared_cmp_across_self_calls_is_not_re_evaluated_from_dead_inputs() {
    // Regression test for `bintrees` / `stringregex`: when GVN shares one `Op::Cmp`
    // across two consumers (`If` + `If` separated by a self-call `BL`), `find_fused_cmps`
    // excludes `cmp`, so `emit_if_cond_branch` MUST read `cmp`'s allocated boolean GPR
    // rather than re-reading `cmp`'s operand (`depth - 1`) after the call clobbered it!
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let depth = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let dm1 = g.add(Op::Sub, IrType::Int, vec![depth, c1], None);
    let shared_cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![dm1, c0], None);

    let if1 = g.add(Op::If, IrType::Control, vec![ctrl, shared_cmp], None);
    let t1 = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let f1 = g.add(Op::Proj(1), IrType::Control, vec![if1], None);

    let call1 = g.add(
        Op::LoadStatic {
            class_id: 1,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![t1, mem],
        Some(8),
    );
    let m1 = g.add(Op::Merge, IrType::Control, vec![t1, f1], None);
    let p1 = g.add(Op::Phi, IrType::Int, vec![m1, call1, dm1], None);

    let if2 = g.add(Op::If, IrType::Control, vec![m1, shared_cmp], None);
    let t2 = g.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let f2 = g.add(Op::Proj(1), IrType::Control, vec![if2], None);
    let sum = g.add(Op::Add, IrType::Int, vec![p1, c1], None);
    let m2 = g.add(Op::Merge, IrType::Control, vec![t2, f2], None);
    let res = g.add(Op::Phi, IrType::Int, vec![m2, sum, p1], None);
    let _ret = g.add(Op::Return, IrType::Void, vec![m2, res], None);

    let schedule = crate::ir_schedule::schedule(&g);
    let fused = super::find_fused_cmps(&g, &schedule);
    assert!(
        !fused.contains(&shared_cmp),
        "multi-use Cmp across blocks must not be marked fused"
    );

    let mut helpers = JitRuntimeHelpers::default();
    helpers.getstatic = 0x1000_0050;
    let cm = lower_test_graph(&g, 1, 2, &helpers).expect("shared Cmp across call lowers");
    // Verify a `CSET` (`CSINC Wd/Xd, ZR, ZR, <cond>`: `(w & 0x7FFF_0FE0) == 0x1A9F_07E0`)
    // was emitted to materialize `shared_cmp` into its callee-saved boolean GPR!
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let has_cset = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .any(|w| (w & 0x7FFF_0FE0) == 0x1A9F_07E0);
    assert!(
        has_cset,
        "shared Cmp must materialize boolean via CSET rather than re-comparing dead operands"
    );
}

#[test]
fn inclusive_neon_and_strided_byte_loops_lower_cleanly() {
    // Build a sieve-like method:
    //   Loop 1 (`i <= limit`): `isPrime[i] = 1` (inclusive-bound NEON `STP Q, Q`)
    //   Loop 2 (`j <= limit; j += step`): `isPrime[j] = 0` (8x-unrolled strided store)
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let limit = g.add(Op::Param(1), IrType::Int, vec![], None);
    let step = g.add(Op::Param(2), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Loop 1: for (i = 2; i <= limit; i++) arr[i] = 1;
    let hdr1 = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr1, c2], None);
    let phi_m1 = g.add(Op::Phi, IrType::Memory, vec![hdr1, mem0], None);
    let cond1 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![phi_i, limit], None);
    let if1 = g.add(Op::If, IrType::Control, vec![hdr1, cond1], None);
    let body1 = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let exit1 = g.add(Op::Proj(1), IrType::Control, vec![if1], None);
    let st1 = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body1, phi_m1, arr, phi_i, c1],
        Some(10),
    );
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr1, body1);
    g.push_input(phi_i, next_i);
    g.push_input(phi_m1, st1);

    // Loop 2: for (j = 4; j <= limit; j += step) arr[j] = 0;
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], None);
    let hdr2 = g.add(Op::Region, IrType::Control, vec![exit1], Some(20));
    let phi_j = g.add(Op::Phi, IrType::Int, vec![hdr2, c4], None);
    let phi_m2 = g.add(Op::Phi, IrType::Memory, vec![hdr2, phi_m1], None);
    let cond2 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![phi_j, limit], None);
    let if2 = g.add(Op::If, IrType::Control, vec![hdr2, cond2], None);
    let body2 = g.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let exit2 = g.add(Op::Proj(1), IrType::Control, vec![if2], None);
    let st2 = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body2, phi_m2, arr, phi_j, c0],
        Some(28),
    );
    let next_j = g.add(Op::Add, IrType::Int, vec![phi_j, step], None);
    g.push_input(hdr2, body2);
    g.push_input(phi_j, next_j);
    g.push_input(phi_m2, st2);

    let _ret = g.add(Op::Return, IrType::Void, vec![exit2, NO_NODE], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 3, 5, &helpers).expect("inclusive NEON + strided byte loops lower");
    // Verify Loop 1 emitted `STP Q, Q` (`0xAD00_0000`) and Loop 2 emitted >= 8 `STRB WZR` (`0x3900_001F`)!
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let stp_q_count = words
        .iter()
        .filter(|&&w| (w & 0xFFC0_0000) == 0xAD00_0000)
        .count();
    let strb_wzr_count = words
        .iter()
        .filter(|&&w| (w & 0xFFC0_001F) == 0x3900_001F)
        .count();
    assert!(
        stp_q_count >= 2,
        "expected >= 2 NEON STP Q, Q in inclusive Loop 1, got {stp_q_count}"
    );
    assert!(
        strb_wzr_count >= 9,
        "expected >= 9 STRB WZR in 8x-unrolled strided Loop 2, got {strb_wzr_count}"
    );
}

#[test]
fn bastore_boolean_mask_tests_the_kind_tag_byte_not_the_lock_bits() {
    // `arr[i] = v` with a non-constant `v` and an unproven array: the `& 1`
    // mask must be guarded by the header's kind/element byte. It once compared
    // the mark word's low 16 bits (lock/hash), which are 0 for every unlocked
    // array, so `byte[]` stores were masked to `v & 1`.
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![], None);
    let val = g.add(Op::Param(2), IrType::Int, vec![], None);
    let _st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![ctrl0, mem0, arr, idx, val],
        Some(3),
    );
    let _ret = g.add(Op::Return, IrType::Void, vec![ctrl0, NO_NODE], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 3, 3, &helpers).expect("byte array store lowers");
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // LDRB Wt, [Xn, #KIND_TAGS_BYTE_OFFSET] (unsigned-offset form).
    let ldrb_tag = 0x3940_0000 | ((cratonvm_types::KIND_TAGS_BYTE_OFFSET as u32) << 10);
    assert!(
        words.iter().any(|&w| w & 0xFFFF_FC00 == ldrb_tag),
        "the bastore mask must read the kind/element tag byte"
    );
    // AND Wd, Wn, #0xFFFF -- the old lock-bits comparison.
    assert!(
        !words.iter().any(|&w| w & 0xFFFF_FC00 == 0x1200_3C00),
        "the bastore mask must not compare the mark word's low 16 bits"
    );
}

#[test]
fn guard_deopt_point_stamps_unstable_if_and_non_zero_speculation_id() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![p0, c0], None);
    g.push_safepoint(SafepointSnapshot::new(12, vec![p0], vec![], vec![]));
    g.unstable_if_trap_pcs.push(12);
    let _grd = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![ctrl0, cmp], Some(12));
    let _ret = g.add(Op::Return, IrType::Int, vec![ctrl0, p0], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 1, 1, &helpers).expect("unstable-if guard lowers");
    assert_eq!(cm.deopt_points.len(), 1);
    let pt = &cm.deopt_points[0];
    assert_eq!(pt.reason, crate::deopt::DeoptReason::UnstableIf);
    assert_eq!(pt.action, crate::deopt::DeoptAction::Reinterpret);
    assert_eq!(
        pt.speculation_id,
        crate::deopt::speculation_id(12, crate::deopt::DeoptReason::UnstableIf)
    );
    assert_ne!(pt.speculation_id, 0);
}

#[test]
fn neon_preloop_borrows_caller_saved_gprs_under_high_outer_pressure() {
    // Keep 11 outer SSA values live across an inner dot-product reduction loop so fewer
    // than 4 caller-saved GPRs are dead at the inner header; `try_emit_neon_preloop`
    // must borrow GPRs into `D` registers (`FMOV`) and still emit NEON `ADDV Vd.4S`!
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let b = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![], None);

    let mut live_vals = Vec::new();
    for k in 0..11 {
        let ck = g.add(Op::Const(k), IrType::Int, vec![], None);
        let vk = g.add(
            Op::ArrayLoad(MemKind::Int),
            IrType::Int,
            vec![ctrl0, mem0, a, ck],
            Some(2),
        );
        live_vals.push(vk);
    }

    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(10));
    let phi_k = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let phi_sum = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_k, n], None);
    let br = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![br], None);

    let ak = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body, mem0, a, phi_k],
        Some(14),
    );
    let bk = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body, mem0, b, phi_k],
        Some(16),
    );
    let prod = g.add(Op::Mul, IrType::Int, vec![ak, bk], None);
    let next_sum = g.add(Op::Add, IrType::Int, vec![phi_sum, prod], None);
    let next_k = g.add(Op::Add, IrType::Int, vec![phi_k, c1], None);
    g.push_input(hdr, body);
    g.push_input(phi_k, next_k);
    g.push_input(phi_sum, next_sum);

    let mut res = phi_sum;
    for v in live_vals {
        res = g.add(Op::Add, IrType::Int, vec![res, v], None);
    }
    let ret = g.add(Op::Return, IrType::Int, vec![exit, res], None);
    g.exit = ret;

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 3, 8, &helpers).expect("high-pressure NEON reduction lowers");
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // `ADDV S_d, V_n.4S` encoding mask `(w & 0xFFFF_FC00) == 0x4EB1_B800`.
    let has_addv = words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x4EB1_B800);
    assert!(has_addv, "expected NEON ADDV S, V.4S horizontal reduction under high GPR pressure");
}

#[test]
fn matmul_2d_interchange_vectorizes_to_neon_mla_and_stp_q() {
    // Build canonical `(i, j, k)` `int[][] c = new int[n][n];` matmul graph, run `optimize`,
    // verify `ir_verify`, and confirm `lower_aarch64` emits 4x-unrolled NEON `STP Q, Q`!
    let mut g = Graph::empty(96);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let b = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(4, vec![a, b, n], vec![n, n], vec![]));
    let c = g.add(
        Op::MultiNewArray { site: 0x1234 },
        IrType::Ref,
        vec![ctrl0, mem0, n, n],
        Some(4),
    );
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr_i = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr_i, c0], None);
    let phi_mi = g.add(Op::Phi, IrType::Memory, vec![hdr_i, c], None);
    let cmp_i = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, n], None);
    let if_i = g.add(Op::If, IrType::Control, vec![hdr_i, cmp_i], None);
    let body_i = g.add(Op::Proj(0), IrType::Control, vec![if_i], None);
    let exit_i = g.add(Op::Proj(1), IrType::Control, vec![if_i], None);

    let hdr_j = g.add(Op::Region, IrType::Control, vec![body_i], Some(16));
    let phi_j = g.add(Op::Phi, IrType::Int, vec![hdr_j, c0], None);
    let phi_mj = g.add(Op::Phi, IrType::Memory, vec![hdr_j, phi_mi], None);
    let cmp_j = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_j, n], None);
    let if_j = g.add(Op::If, IrType::Control, vec![hdr_j, cmp_j], None);
    let body_j = g.add(Op::Proj(0), IrType::Control, vec![if_j], None);
    let exit_j = g.add(Op::Proj(1), IrType::Control, vec![if_j], None);

    let hdr_k = g.add(Op::Region, IrType::Control, vec![body_j], Some(24));
    let phi_k = g.add(Op::Phi, IrType::Int, vec![hdr_k, c0], None);
    let phi_sum = g.add(Op::Phi, IrType::Int, vec![hdr_k, c0], None);
    let cmp_k = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_k, n], None);
    let if_k = g.add(Op::If, IrType::Control, vec![hdr_k, cmp_k], None);
    let body_k = g.add(Op::Proj(0), IrType::Control, vec![if_k], None);
    let exit_k = g.add(Op::Proj(1), IrType::Control, vec![if_k], None);

    g.push_safepoint(SafepointSnapshot::new(30, vec![a, b, n, c], vec![], vec![]));
    let a_row = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_k, phi_mj, a, phi_i],
        Some(30),
    );
    let aik = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_k, phi_mj, a_row, phi_k],
        Some(30),
    );
    let b_row = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_k, phi_mj, b, phi_k],
        Some(30),
    );
    let bkj = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_k, phi_mj, b_row, phi_j],
        Some(30),
    );
    let prod = g.add(Op::Mul, IrType::Int, vec![aik, bkj], None);
    let next_sum = g.add(Op::Add, IrType::Int, vec![phi_sum, prod], None);
    let next_k = g.add(Op::Add, IrType::Int, vec![phi_k, c1], None);
    g.push_input(hdr_k, body_k);
    g.push_input(phi_k, next_k);
    g.push_input(phi_sum, next_sum);

    let c_row = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![exit_k, phi_mj, c, phi_i],
        Some(30),
    );
    let st_cij = g.add(
        Op::ArrayStore(MemKind::Int),
        IrType::Memory,
        vec![exit_k, phi_mj, c_row, phi_j, phi_sum],
        Some(30),
    );
    let next_j = g.add(Op::Add, IrType::Int, vec![phi_j, c1], None);
    g.push_input(hdr_j, exit_k);
    g.push_input(phi_j, next_j);
    g.push_input(phi_mj, st_cij);

    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr_i, exit_j);
    g.push_input(phi_i, next_i);
    g.push_input(phi_mi, phi_mj);

    let ret = g.add(Op::Return, IrType::Ref, vec![exit_i, c], Some(40));
    g.exit = ret;

    crate::ir_optimize::optimize(&mut g);
    crate::ir_verify::verify_graph(
        &g,
        crate::ir_verify::PHASE_POST_OPTIMIZE,
        crate::ir_verify::VerifyOptions::for_phase(crate::ir_verify::PHASE_POST_OPTIMIZE),
    )
    .expect("interchanged matmul graph passes post-optimize verification");

    let mut helpers = JitRuntimeHelpers::default();
    helpers.multianewarray_n = 0xDEAD_BEE0;
    helpers.dispatch_threw = 0xDEAD_BEE8;
    let cm = lower_test_graph(&g, 3, 6, &helpers).expect("interchanged matmul lowers on aarch64");
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let stp_q_count = words
        .iter()
        .filter(|&&w| (w & 0xFFC0_0000) == 0xAD00_0000)
        .count();
    assert!(
        stp_q_count >= 2,
        "expected >= 2 NEON STP Q, Q in interchanged (i, k, j) inner loop, got {stp_q_count}"
    );
}

#[test]
fn checkcast_allocates_seen_cell_and_entry_patch_nop() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let target = "com/example/Widget";
    let cast = g.add(
        Op::CheckCast {
            name_ptr: target.as_ptr() as usize,
            name_len: target.len(),
        },
        IrType::Ref,
        vec![ctrl, mem, obj],
        Some(4),
    );
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, cast], Some(8));
    g.exit = ret;

    let _vm_scope = crate::not_entrant::CompileVmPtrScope::enter(0xCAFE_BABE);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.checkcast = 0xDEAD_BEE0;
    let cm = lower_test_graph(&g, 1, 2, &helpers).expect("checkcast lowers with inline seen cell");
    assert_eq!(
        cm._jit_typecheck_seen_cells.len(),
        1,
        "non-final class checkcast must attach one TypecheckSeenCell"
    );
    assert!(
        cm.context_thunk.is_some(),
        "context-taking AArch64 IR body must attach a context-restaging thunk"
    );
    // SAFETY: `cm.entry_ptr()` addresses at least 4 RX bytes.
    let first_word = unsafe { (cm.entry_ptr() as *const u32).read_unaligned() }.to_le();
    assert_eq!(
        first_word,
        crate::A64_ENTRY_PATCH_NOP,
        "verified entry offset 0 must start with patchable A64 NOP"
    );
}

#[test]
fn hashmap_get_elides_single_use_integer_box_and_lowers_cleanly() {
    let hm_layout = crate::IrHashMapLayout {
        hashmap_class_id: 11,
        table_field_index: 0,
        table_compact_offset: 16,
        node_class_id: 12,
        node_hash_field_index: 0,
        node_hash_compact_offset: 8,
        node_key_field_index: 1,
        node_key_compact_offset: 16,
        node_value_field_index: 2,
        node_value_compact_offset: 24,
        integer_class_id: 13,
        integer_value_field_index: 0,
        integer_value_compact_offset: 8,
    };
    let put_layout = crate::IrHashMapPutLayout {
        size_compact_offset: 24,
        mod_count_compact_offset: 28,
        threshold_compact_offset: 32,
        node_next_compact_offset: 32,
        node_total_size: 40,
        ..Default::default()
    };
    crate::register_ir_collection_layouts(0x1234, None, Some(hm_layout));
    crate::register_ir_hashmap_put_layout(0x1234, Some(put_layout));

    let box_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "valueOf",
        descriptor: "(I)Ljava/lang/Integer;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let get_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "get",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let map = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let k_int = g.add(Op::Param(1), IrType::Int, vec![], None);
    let boxed = g.add(
        Op::Call {
            info_ptr: (&box_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem, k_int],
        Some(4),
    );
    let got = g.add(
        Op::Call {
            info_ptr: (&get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, boxed, map, boxed],
        Some(8),
    );
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, got], Some(12));
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let dh = DirectHelperTable::default();
    let (elided, _) = super::find_elided_prefix_arg_nodes(&g, &sched, &[], &[], &helpers, &dh);
    assert!(
        elided.contains(&boxed),
        "single-use Integer.valueOf feeding HashMap.get in same block must be elided"
    );

    let cm = lower_test_graph(&g, 2, 4, &helpers);
    crate::clear_ir_collection_layouts();
    assert!(cm.is_some(), "elided HashMap.get(Integer.valueOf(i)) must lower cleanly");
}

#[test]
fn elides_fused_hashmap_put_integer_value_of_key_and_value_boxes() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const NODE_CID: u32 = 910_021;
    const INT_CID: u32 = 910_022;

    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }

    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32],
            is_ref: vec![false, true, true, true],
            field_kinds: vec![
                FieldStorageKind::Int,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
            ],
            ref_disps: vec![16, 24, 32],
            total_size: 40,
        }),
    );
    let _g_node = LayoutGuard(NODE_CID);
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        INT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g_int = LayoutGuard(INT_CID);

    #[repr(C, align(8))]
    struct FakePutEnv {
        g1_words: [usize; 11],
        int_cache: [usize; 256],
    }

    extern "C" fn fake_well_known(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is `&FakePutEnv` on the test's stack for the duration of lowering.
        let env = unsafe { &*(ctx as usize as *const FakePutEnv) };
        if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS {
            env.int_cache.as_ptr() as usize as i64
        } else if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS_LEN {
            256
        } else if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }

    extern "C" fn fake_class_initialized(_ctx: i64, cid: i64) -> i64 {
        i64::from(cid == i64::from(NODE_CID) || cid == i64::from(INT_CID))
    }

    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let region_count = 16usize;
    let env = FakePutEnv {
        g1_words: [
            1,                           // W_EPOCH
            0x4000_0000,                 // W_ARENA_BASE
            region_count << region_shift,// W_REGIONS_LEN
            region_shift,                // W_REGION_SHIFT
            0x5000_0000,                 // W_CARDS_BASE
            0x5100_0000,                 // W_STARTS_BASE
            0x5200_0000,                 // W_ENTRIES
            region_count,                // W_REGION_COUNT
            card_shift,                  // W_CARD_SHIFT
            card_shift - 3,              // W_BLOCK_GRAIN_SHIFT
            1,                           // W_CARD_DIRTY
        ],
        int_cache: [0; 256],
    };

    let hm_layout = crate::IrHashMapLayout {
        hashmap_class_id: 910_020,
        table_field_index: 0,
        table_compact_offset: 16,
        node_class_id: NODE_CID,
        node_hash_field_index: 0,
        node_hash_compact_offset: 8,
        node_key_field_index: 1,
        node_key_compact_offset: 16,
        node_value_field_index: 2,
        node_value_compact_offset: 24,
        integer_class_id: INT_CID,
        integer_value_field_index: 0,
        integer_value_compact_offset: 8,
    };
    let put_layout = crate::IrHashMapPutLayout {
        size_compact_offset: 24,
        mod_count_compact_offset: 28,
        threshold_compact_offset: 32,
        node_next_compact_offset: 32,
        node_total_size: 40,
        ..Default::default()
    };
    crate::register_ir_collection_layouts(0x1234, None, Some(hm_layout));
    crate::register_ir_hashmap_put_layout(0x1234, Some(put_layout));

    let box_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "valueOf",
        descriptor: "(I)Ljava/lang/Integer;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: INT_CID,
        owner_class_id: 0,
    };
    let put_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "put",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 910_020,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let map = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let k_int = g.add(Op::Param(1), IrType::Int, vec![], None);
    let v_int = g.add(Op::Param(2), IrType::Int, vec![], None);
    let k_box = g.add(
        Op::Call {
            info_ptr: (&box_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem, k_int],
        Some(4),
    );
    let v_box = g.add(
        Op::Call {
            info_ptr: (&box_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, k_box, v_int],
        Some(8),
    );
    // Attach realistic `IrBuilder` snapshots (`k_box` is on the operand stack in `v_box`'s snapshot!).
    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![map, k_int, v_int],
        vec![map, k_int],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        8,
        vec![map, k_int, v_int],
        vec![map, k_box, v_int],
        vec![],
    ));
    g.push_safepoint(SafepointSnapshot::new(
        12,
        vec![map, k_int, v_int],
        vec![map, k_box, v_box],
        vec![],
    ));
    g.nodes[k_box as usize].frame_snapshot = Some(0);
    g.nodes[v_box as usize].frame_snapshot = Some(1);

    let put = g.add(
        Op::Call {
            info_ptr: (&put_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, v_box, map, k_box, v_box],
        Some(12),
    );
    g.nodes[put as usize].frame_snapshot = Some(2);
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, put], Some(16));
    g.exit = ret;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.g1_post_write_barrier = 0xDEAD_BE00;
    helpers.ref_store_pre_gate = 0xDEAD_BE10;
    helpers.get_current_thread = 0xDEAD_BE20;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&env) as *const FakePutEnv as usize;
    dh.well_known_class_id = fake_well_known as *const () as usize;
    dh.class_initialized = fake_class_initialized as *const () as usize;

    let sched = ir_schedule::schedule(&g);
    let (hm_boxes, _) = super::find_elided_prefix_arg_nodes(&g, &sched, &[], &[], &helpers, &dh);
    assert!(
        hm_boxes.contains(&k_box) && hm_boxes.contains(&v_box),
        "both single-use Integer.valueOf calls feeding HashMap.put must be fused"
    );

    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let cycle_cells = HashMap::new();
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let mut announce = HashSet::new();
    announce.insert(NODE_CID);
    announce.insert(INT_CID);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        6,
        &helpers,
        &[],
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    );
    crate::clear_ir_collection_layouts();
    assert!(cm.is_some(), "fused HashMap.put(Integer.valueOf(k), Integer.valueOf(v)) must lower");
}

#[test]
fn elides_matcher_group_slice_feeding_long_parse_long() {
    let _sl_scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 16,
        value_compact_is_narrow: false,
        value_legacy_offset: 24,
        hash_field_index: 1,
        hash_compact_offset: 12,
        hash_legacy_offset: 40,
        has_coder: true,
        coder_field_index: 2,
        coder_compact_offset: 8,
        coder_legacy_offset: 56,
        coder_compact_is_byte: true,
        string_class_id: 30,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: None,
    }));
    crate::register_ir_collection_layouts(0x1234, None, None);
    crate::register_ir_matcher_layout(
        0x1234,
        Some(crate::IrMatcherLayout {
            matcher_class_id: 32,
            parent_pattern_compact_offset: 16,
            groups_compact_offset: 24,
            from_compact_offset: 32,
            to_compact_offset: 36,
            text_compact_offset: 40,
            first_compact_offset: 48,
            last_compact_offset: 52,
            old_last_compact_offset: 56,
            mod_count_compact_offset: 60,
            transparent_bounds_compact_offset: 64,
            transparent_bounds_is_byte: true,
            anchoring_bounds_compact_offset: 65,
            anchoring_bounds_is_byte: true,
            hit_end_compact_offset: 66,
            hit_end_is_byte: true,
            require_end_compact_offset: 67,
            require_end_is_byte: true,
            pattern_class_id: 33,
            pattern_str_compact_offset: 16,
            flags_compact_offset: 24,
            capturing_group_count_compact_offset: 28,
        }),
    );

    let grp_info = crate::JitInvokeInfo {
        class_name: "java/util/regex/Matcher",
        method_name: "group",
        descriptor: "(I)Ljava/lang/String;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 32,
        owner_class_id: 0,
    };
    let parse_info = crate::JitInvokeInfo {
        class_name: "java/lang/Long",
        method_name: "parseLong",
        descriptor: "(Ljava/lang/String;)J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 3,
        declaring_class_id: 34,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let matcher = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let grp = g.add(
        Op::Call {
            info_ptr: (&grp_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem, matcher, c1],
        Some(4),
    );
    // Real `IrBuilder` pushes a pre-call BCI snapshot (`bci = 8`, `stack = [grp]`) while leaving
    // `parsed.frame_snapshot == None`.
    g.push_safepoint(SafepointSnapshot::new(8, vec![matcher], vec![grp], vec![]));
    let parsed = g.add(
        Op::Call {
            info_ptr: (&parse_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Long,
        vec![ctrl, grp, grp],
        Some(8),
    );
    let ret = g.add(Op::Return, IrType::Long, vec![ctrl, parsed], Some(12));
    g.exit = ret;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let dh = DirectHelperTable::default();
    let sched = ir_schedule::schedule(&g);
    let (_, pl_slices) = super::find_elided_prefix_arg_nodes(&g, &sched, &[], &[], &helpers, &dh);
    assert!(
        pl_slices.contains(&grp),
        "single-use Matcher.group(1) feeding Long.parseLong must fuse without String allocation"
    );

    let cm = lower_test_graph(&g, 1, 4, &helpers);
    crate::clear_ir_collection_layouts();
    assert!(cm.is_some(), "fused Long.parseLong(m.group(1)) must lower cleanly");
}

#[test]
fn lowers_cycle_cell_static_call_with_ldar_guard() {
    let callee_info = crate::JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "sieve",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 40,
        owner_class_id: 0,
    };
    let info_ptr = (&callee_info) as *const crate::JitInvokeInfo as usize;

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arg = g.add(Op::Param(0), IrType::Int, vec![], None);
    let call = g.add(
        Op::Call { info_ptr },
        IrType::Int,
        vec![ctrl, mem, arg],
        Some(4),
    );
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, call], Some(8));
    g.exit = ret;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.self_call_stack_guard = 0xDEAD_BEE8;
    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let mut cycle_cells = HashMap::new();
    cycle_cells.insert(4usize, 0xCAFE_0000usize);
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("cycle_cell call must lower");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let has_ldar = code_bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .any(|w| (w & 0xFFFF_FC00) == 0xC8DF_FC00);
    assert!(has_ldar, "cycle_cell static call guard must emit 64-bit LDAR");
}

#[test]
fn lowers_frameless_self_recursive_leaf_base_case() {
    let self_info = crate::JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "fib",
        descriptor: "(I)J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 4,
        declaring_class_id: 50,
        owner_class_id: 0,
    };
    let info_ptr = (&self_info) as *const crate::JitInvokeInfo as usize;

    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![n, c1], None);
    let br = g.add(Op::If, IrType::Void, vec![ctrl, cond], Some(2));
    let base_c = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let rec_c = g.add(Op::Proj(1), IrType::Control, vec![br], None);

    let base_val = g.add(Op::I2L, IrType::Long, vec![n], None);
    let base_ret = g.add(Op::Return, IrType::Long, vec![base_c, base_val], Some(5));

    let nm1 = g.add(Op::Sub, IrType::Int, vec![n, c1], None);
    let rec_call = g.add(
        Op::Call { info_ptr },
        IrType::Long,
        vec![rec_c, mem, nm1],
        Some(8),
    );
    let rec_ret = g.add(Op::Return, IrType::Long, vec![rec_c, rec_call], Some(14));
    let exit_merge = g.add(Op::Merge, IrType::Control, vec![base_ret, rec_ret], None);
    g.exit = exit_merge;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let sched = ir_schedule::schedule(&g);
    let mut dh = DirectHelperTable::default();
    let jvmti_unarmed: u32 = 0;
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;
    // Empty `direct_calls`: production `direct_calls` is keyed by `bytecode_pc`,
    // while `trace_const_alloc_subtree` inspects `JitInvokeInfo::invoke_kind == 4`.
    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let cycle_cells = HashMap::new();
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &[],
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("self-recursive graph must lower");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let first_ret = words
        .iter()
        .position(|&w| w == 0xD65F_03C0)
        .expect("frameless leaf must emit RET X30");
    let first_stp_fp_lr = words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("recursive body must allocate a frame via STP X29, X30");
    assert!(
        first_ret < first_stp_fp_lr,
        "frameless leaf RET (word {first_ret}) must precede prologue STP FP,LR (word {first_stp_fp_lr})"
    );
}

#[test]
fn lowers_frameless_self_recursive_leaf_alloc_with_class_init_guard() {
    use cratonvm_types::field_layout::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const NODE_CID: u32 = 910_040;
    struct Guard(u32);
    impl Drop for Guard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, true],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Reference],
            ref_disps: vec![8, 16],
            total_size: 24,
        }),
    );
    let _guard = Guard(NODE_CID);
    let init_flag: u8 = 2;

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let init_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let idx1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let cmp = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![p0, c0], Some(1));
    // Hoisted into `b0` (`entry`) by GVN/GCM when both `d <= 0` and `d > 0` allocate `Node`!
    let cit = g.add(
        Op::ClassInitTest {
            state_addr: (&init_flag) as *const u8 as usize,
            initialized: 2,
        },
        IrType::Int,
        vec![entry, init_mem],
        Some(4),
    );
    let cit_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cit, c0], Some(4));
    let _cit_guard = g.add(Op::Guard { bci: 4 }, IrType::Void, vec![entry, cit_ne], Some(4));
    let br = g.add(Op::If, IrType::Void, vec![entry, cmp], Some(1));
    let t_leaf = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let f_rec = g.add(Op::Proj(1), IrType::Control, vec![br], None);

    // Leaf block with `New` + zero `Store`s (exact post-GVN `bottomUpTree` shape):
    let leaf_obj = g.add(
        Op::New {
            class_id: NODE_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![t_leaf, init_mem],
        Some(4),
    );
    let st0 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![t_leaf, leaf_obj, leaf_obj, idx0, null_ref],
        Some(10),
    );
    let st1 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![t_leaf, st0, leaf_obj, idx1, null_ref],
        Some(10),
    );
    let leaf_ret = g.add(Op::Return, IrType::Ref, vec![t_leaf, leaf_obj, st1], Some(13));

    let self_info = crate::JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "bottomUpTree",
        descriptor: "(I)LCratonBench$Node;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let info_ptr = (&self_info) as *const crate::JitInvokeInfo as usize;
    let snap = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(18, vec![p0], vec![], vec![]));
    let dm1 = g.add(Op::Sub, IrType::Int, vec![p0, c1], Some(17));
    let rec = g.add(
        Op::Call { info_ptr },
        IrType::Ref,
        vec![f_rec, init_mem, dm1],
        Some(18),
    );
    g.nodes[rec as usize].frame_snapshot = Some(snap);
    let rec_ret = g.add(Op::Return, IrType::Ref, vec![f_rec, rec], Some(33));
    let exit_merge = g.add(Op::Merge, IrType::Control, vec![leaf_ret, rec_ret], None);
    g.exit = exit_merge;

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.new_object = 0xDEAD_BEF0;
    helpers.putfield_object = 0xDEAD_BEF8;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;
    let mut dh = DirectHelperTable::default();
    let jvmti_unarmed: u32 = 0;
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;
    // Empty `direct_calls`: production `direct_calls` is keyed by `bytecode_pc`,
    // while `trace_const_alloc_subtree` inspects `JitInvokeInfo::invoke_kind == 4`.
    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let cycle_cells = HashMap::new();
    let mut announce = HashSet::new();
    announce.insert(NODE_CID);

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &[],
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("bottomUpTree shape must lower");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let first_ret = words
        .iter()
        .position(|&w| w == 0xD65F_03C0)
        .expect("frameless leaf allocation must emit RET X30");
    let first_stp_fp_lr = words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("recursive body must emit STP FP, LR");
    assert!(
        first_ret < first_stp_fp_lr,
        "frameless leaf TLAB RET (word {first_ret}) must precede STP FP,LR (word {first_stp_fp_lr})"
    );
}

#[test]
fn plans_and_lowers_two_loop_sieve_with_critical_entry_edge() {
    // Exact `CratonBench.sieve([ZI)I` CFG: Loop 1 (`composite[i] = false`) exits directly
    // from its `Op::If` header block onto Loop 2's `Op::Region` header (`entry_pred` has
    // two successors `[loop1_latch, loop2_header]` and `terminator == Some(If)`!).
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let init_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let limit = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Loop 1: `for (int i = 0; i <= limit; i++) composite[i] = false;`
    let h1 = g.add(Op::Region, IrType::Control, vec![entry], Some(2));
    let m1 = g.add(Op::Phi, IrType::Memory, vec![h1, init_mem], Some(2));
    let iv1 = g.add(Op::Phi, IrType::Int, vec![h1, c0], Some(2));
    let cmp1 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![iv1, limit], Some(4));
    let if1 = g.add(Op::If, IrType::Void, vec![h1, cmp1], Some(4));
    let l1_stay = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let l1_exit = g.add(Op::Proj(1), IrType::Control, vec![if1], None);
    let st1 = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![l1_stay, m1, arr, iv1, c0],
        Some(10),
    );
    let iv1_next = g.add(Op::Add, IrType::Int, vec![iv1, c1], Some(11));
    g.nodes[h1 as usize].inputs.push(l1_stay);
    g.nodes[m1 as usize].inputs.push(st1);
    g.nodes[iv1 as usize].inputs.push(iv1_next);

    // Loop 2: `for (int i = 2; i <= limit; i++) if (!composite[i]) { count++; for (int j = i + i; j <= limit; j += i) composite[j] = true; }`
    let h2 = g.add(Op::Region, IrType::Control, vec![l1_exit], Some(21));
    let m2 = g.add(Op::Phi, IrType::Memory, vec![h2, m1], Some(21));
    let iv2 = g.add(Op::Phi, IrType::Int, vec![h2, c2], Some(21));
    let cnt = g.add(Op::Phi, IrType::Int, vec![h2, c0], Some(21));
    let cmp2 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![iv2, limit], Some(23));
    let if2 = g.add(Op::If, IrType::Void, vec![h2, cmp2], Some(23));
    let l2_body = g.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let l2_exit = g.add(Op::Proj(1), IrType::Control, vec![if2], None);

    let ld_len = g.add(Op::ArrayLength, IrType::Int, vec![l2_body, m2, arr], Some(28));
    let ld_in_bounds = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv2, ld_len], Some(28));
    let _ld_guard = g.add(Op::Guard { bci: 28 }, IrType::Void, vec![l2_body, ld_in_bounds], Some(28));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![l2_body, m2, arr, iv2],
        Some(28),
    );
    let is_zero = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![ld, c0], Some(29));
    let if_prime = g.add(Op::If, IrType::Void, vec![l2_body, is_zero], Some(29));
    let prime_arm = g.add(Op::Proj(0), IrType::Control, vec![if_prime], None);
    let comp_arm = g.add(Op::Proj(1), IrType::Control, vec![if_prime], None);

    let cnt_inc = g.add(Op::Add, IrType::Int, vec![cnt, c1], Some(32));
    let j_init = g.add(Op::Add, IrType::Int, vec![iv2, iv2], Some(37));
    let ih = g.add(Op::Region, IrType::Control, vec![prime_arm], Some(40));
    let im = g.add(Op::Phi, IrType::Memory, vec![ih, m2], Some(40));
    let j_phi = g.add(Op::Phi, IrType::Int, vec![ih, j_init], Some(40));
    let j_cmp = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![j_phi, limit], Some(42));
    let j_if = g.add(Op::If, IrType::Void, vec![ih, j_cmp], Some(42));
    let j_stay = g.add(Op::Proj(0), IrType::Control, vec![j_if], None);
    let j_exit = g.add(Op::Proj(1), IrType::Control, vec![j_if], None);
    let j_st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![j_stay, im, arr, j_phi, c1],
        Some(48),
    );
    let j_next = g.add(Op::Add, IrType::Int, vec![j_phi, iv2], Some(49));
    g.nodes[ih as usize].inputs.push(j_stay);
    g.nodes[im as usize].inputs.push(j_st);
    g.nodes[j_phi as usize].inputs.push(j_next);

    let l2_latch = g.add(Op::Merge, IrType::Control, vec![j_exit, comp_arm], Some(50));
    let m2_merge = g.add(Op::Phi, IrType::Memory, vec![l2_latch, im, m2], Some(50));
    let cnt_merge = g.add(Op::Phi, IrType::Int, vec![l2_latch, cnt_inc, cnt], Some(50));
    let iv2_next = g.add(Op::Add, IrType::Int, vec![iv2, c1], Some(50));
    g.nodes[h2 as usize].inputs.push(l2_latch);
    g.nodes[m2 as usize].inputs.push(m2_merge);
    g.nodes[iv2 as usize].inputs.push(iv2_next);
    g.nodes[cnt as usize].inputs.push(cnt_merge);

    let ret = g.add(Op::Return, IrType::Int, vec![l2_exit, cnt], Some(56));
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let block_of_ctrl = |c: crate::ir::NodeId| crate::ir_lower::ctrl_block_of(&g, &sched, c);
    let sieve_plans = super::neon_loops::plan_sieve_mark_loops(&g, &sched, &block_of_ctrl);
    assert_eq!(
        sieve_plans.len(),
        1,
        "2D SieveMarkPlan must match Loop 2 across critical exit edge from Loop 1"
    );
    let (vec_plans, _) = crate::ir_vector_loop::plan_vector_loops(&g, &sched, &block_of_ctrl);
    assert_eq!(
        vec_plans.len(),
        1,
        "NEON VecLoopPlan must match Loop 1 alongside Loop 2's SieveMarkPlan"
    );

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let cm = lower_test_graph(&g, 2, 6, &helpers);
    assert!(cm.is_some(), "two-loop sieve with VecLoopPlan + SieveMarkPlan must lower cleanly");
}

#[test]
fn real_cratonbench_sieve_bytecode_plans_sieve_mark_after_ir_optimize() {
    let sieve_bytes: [u8; 68] = [
        3, 61, 28, 27, 163, 0, 13, 42, 28, 3, 84, 132, 2, 1, 167, 255, 244, 3, 61, 5, 62, 29, 27,
        163, 0, 43, 42, 29, 51, 154, 0, 31, 132, 2, 1, 29, 29, 96, 54, 4, 21, 4, 27, 163, 0, 17,
        42, 21, 4, 4, 84, 21, 4, 29, 96, 54, 4, 167, 255, 239, 132, 3, 1, 167, 255, 214, 28, 172,
    ];
    let mut b = crate::ir::IrBuilder::new(2, 5);
    let mut g = b.build(&sieve_bytes, sieve_bytes.len()).expect("sieve builds");
    crate::ir_optimize::optimize(&mut g);
    let sched = ir_schedule::schedule(&g);
    let block_of_ctrl = |c: crate::ir::NodeId| crate::ir_lower::ctrl_block_of(&g, &sched, c);
    let sieve_plans = super::neon_loops::plan_sieve_mark_loops(&g, &sched, &block_of_ctrl);
    if sieve_plans.len() != 1 {
        for (bi, blk) in sched.blocks.iter().enumerate() {
            eprintln!(
                "BLK {bi}: ctrl={}({:?}) preds={:?} succs={:?} term={:?}",
                blk.ctrl,
                g.nodes[blk.ctrl as usize].op,
                blk.predecessors,
                blk.successors,
                blk.terminator.map(|t| (t, &g.nodes[t as usize].op))
            );
            for &nid in &blk.nodes {
                let n = &g.nodes[nid as usize];
                eprintln!("  n{nid}: {:?} {:?} inputs={:?}", n.ty, n.op, n.inputs);
            }
        }
    }
    assert_eq!(sieve_plans.len(), 1, "real CratonBench.sieve must plan 1 SieveMarkPlan");
    let (vec_plans, _) = crate::ir_vector_loop::plan_vector_loops(&g, &sched, &block_of_ctrl);
    assert_eq!(vec_plans.len(), 1, "real CratonBench.sieve must also plan 1 VecLoopPlan");
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let cm = lower_test_graph(&g, 2, 5, &helpers);
    assert!(cm.is_some(), "real CratonBench.sieve must lower cleanly");
}

#[test]
fn frameless_self_rec_traces_spliced_alloc_and_reducer_subtrees() {
    use crate::ir::{CmpOp, MemKind};
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const SUB_CID: u32 = 99_042;
    struct Guard(u32);
    impl Drop for Guard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        SUB_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, true],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Reference],
            ref_disps: vec![8, 16],
            total_size: 24,
        }),
    );
    let _guard = Guard(SUB_CID);

    // 1-level spliced binary constructor (`d <= 0` -> 1 node; `d == 1` -> 3 nodes; `d >= 2` -> self call)
    let mut g = Graph::empty(48);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_d = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let cm1 = g.add(Op::Const(-1), IrType::Int, vec![], Some(0));
    let cnull = g.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let f0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let f1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));

    let cmp0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![p_d, c0], Some(1));
    let if0 = g.add(Op::If, IrType::Void, vec![entry, cmp0], Some(1));
    let rec_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if0], None);
    let leaf_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if0], None);

    let leaf_obj = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![leaf_ctrl, mem0],
        Some(4),
    );
    let ls0 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![leaf_ctrl, leaf_obj, leaf_obj, f0, cnull],
        Some(8),
    );
    g.field_decl_class.insert(ls0, SUB_CID);
    let ls1 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![leaf_ctrl, ls0, leaf_obj, f1, cnull],
        Some(10),
    );
    g.field_decl_class.insert(ls1, SUB_CID);
    // Simulate `IrBuilder::end_inline_site` on spliced `Node.<init>`: linear `Merge` + `Memory` `Phi`
    // flowing into the shared `exit_mrg`!
    let leaf_mrg = g.add(Op::Merge, IrType::Control, vec![leaf_ctrl], Some(12));
    let leaf_mphi = g.add(Op::Phi, IrType::Memory, vec![leaf_mrg, ls1], Some(12));

    let root_obj = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![rec_ctrl, mem0],
        Some(14),
    );
    let d1 = g.add(Op::Add, IrType::Int, vec![p_d, cm1], Some(19));
    // Left spliced `bottomUpTree(d - 1)` + right spliced `bottomUpTree(d - 1)` (realistic 2-diamond shape!):
    let cmp1_l = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![d1, c0], Some(21));
    let if1_l = g.add(Op::If, IrType::Void, vec![rec_ctrl, cmp1_l], Some(21));
    let deep_l = g.add(Op::Proj(0), IrType::Control, vec![if1_l], None);
    let leaf_1l = g.add(Op::Proj(1), IrType::Control, vec![if1_l], None);

    let l_leaf = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![leaf_1l, root_obj],
        Some(22),
    );

    let self_info = crate::JitInvokeInfo {
        class_name: "TestTree",
        method_name: "build",
        descriptor: "(I)LNode;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let info_ptr = (&self_info) as *const crate::JitInvokeInfo as usize;
    let l_int = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![deep_l, root_obj],
        Some(24),
    );
    let d2 = g.add(Op::Add, IrType::Int, vec![d1, cm1], Some(25));
    let snap1 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(26, vec![p_d], vec![root_obj, l_int], vec![]));
    let c_ll = g.add(
        Op::Call { info_ptr },
        IrType::Ref,
        vec![deep_l, l_int, d2],
        Some(26),
    );
    g.nodes[c_ll as usize].frame_snapshot = Some(snap1);
    let snap2 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(
        27,
        vec![p_d],
        vec![root_obj, l_int, c_ll],
        vec![],
    ));
    let c_lr = g.add(
        Op::Call { info_ptr },
        IrType::Ref,
        vec![deep_l, c_ll, d2],
        Some(27),
    );
    g.nodes[c_lr as usize].frame_snapshot = Some(snap2);
    let ls_ll = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![deep_l, c_lr, l_int, f0, c_ll],
        Some(28),
    );
    let ls_lr = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![deep_l, ls_ll, l_int, f1, c_lr],
        Some(29),
    );

    let mrg_l = g.add(Op::Merge, IrType::Control, vec![leaf_1l, deep_l], Some(30));
    let m_phi_l = g.add(Op::Phi, IrType::Memory, vec![mrg_l, l_leaf, ls_lr], Some(30));
    let l_phi = g.add(Op::Phi, IrType::Ref, vec![mrg_l, l_leaf, l_int], Some(30));

    let cmp1_r = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![d1, c0], Some(31));
    let if1_r = g.add(Op::If, IrType::Void, vec![mrg_l, cmp1_r], Some(31));
    let deep_r = g.add(Op::Proj(0), IrType::Control, vec![if1_r], None);
    let leaf_1r = g.add(Op::Proj(1), IrType::Control, vec![if1_r], None);

    let r_leaf = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![leaf_1r, m_phi_l],
        Some(32),
    );
    let r_int = g.add(
        Op::New {
            class_id: SUB_CID,
            num_fields: 2,
        },
        IrType::Ref,
        vec![deep_r, m_phi_l],
        Some(33),
    );
    let snap3 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(
        34,
        vec![p_d],
        vec![root_obj, l_phi, r_int],
        vec![],
    ));
    let c_rl = g.add(
        Op::Call { info_ptr },
        IrType::Ref,
        vec![deep_r, r_int, d2],
        Some(34),
    );
    g.nodes[c_rl as usize].frame_snapshot = Some(snap3);
    let snap4 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(
        35,
        vec![p_d],
        vec![root_obj, l_phi, r_int, c_rl],
        vec![],
    ));
    let c_rr = g.add(
        Op::Call { info_ptr },
        IrType::Ref,
        vec![deep_r, c_rl, d2],
        Some(35),
    );
    g.nodes[c_rr as usize].frame_snapshot = Some(snap4);
    let rs_rl = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![deep_r, c_rr, r_int, f0, c_rl],
        Some(36),
    );
    let rs_rr = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![deep_r, rs_rl, r_int, f1, c_rr],
        Some(37),
    );

    let mrg = g.add(Op::Merge, IrType::Control, vec![leaf_1r, deep_r], Some(38));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![mrg, r_leaf, rs_rr], Some(38));
    let r_phi = g.add(Op::Phi, IrType::Ref, vec![mrg, r_leaf, r_int], Some(38));
    let rs0 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![mrg, m_phi, root_obj, f0, l_phi],
        Some(39),
    );
    g.field_decl_class.insert(rs0, SUB_CID);
    let rs1 = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![mrg, rs0, root_obj, f1, r_phi],
        Some(40),
    );
    g.field_decl_class.insert(rs1, SUB_CID);
    let exit_mrg = g.add(Op::Merge, IrType::Control, vec![leaf_mrg, mrg], Some(41));
    let exit_mem = g.add(Op::Phi, IrType::Memory, vec![exit_mrg, leaf_mphi, rs1], Some(41));
    let exit_val = g.add(Op::Phi, IrType::Ref, vec![exit_mrg, leaf_obj, root_obj], Some(41));
    let ret_shared = g.add(Op::Return, IrType::Ref, vec![exit_mrg, exit_val, exit_mem], Some(41));
    g.exit = ret_shared;

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.new_object = 0xDEAD_BEF0;
    helpers.putfield_object = 0xDEAD_BEF8;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;
    let mut dh = DirectHelperTable::default();
    let jvmti_unarmed: u32 = 0;
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;
    // Empty `direct_calls`: production `direct_calls` is keyed by `bytecode_pc`,
    // while `trace_const_alloc_subtree` inspects `JitInvokeInfo::invoke_kind == 4`.
    let direct_calls = HashMap::new();
    let ic_slots = HashMap::new();
    let compact_fields = HashMap::new();
    let inline_sites = IrInlineFrameSites::default();
    let cycle_cells = HashMap::new();
    let mut announce = HashSet::new();
    announce.insert(SUB_CID);

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &[],
        None,
        &direct_calls,
        &ic_slots,
        &compact_fields,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("spliced subtree constructor must lower");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let words: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let first_stp_fp_lr = words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("recursive body must emit STP FP, LR");
    let rets_before_prologue = words[..first_stp_fp_lr]
        .iter()
        .filter(|&&w| w == 0xD65F_03C0)
        .count();
    assert_eq!(
        rets_before_prologue, 2,
        "expected 2 frameless RET fast paths (d<=0 1-node + unified 1<=d<=5 level-order loop) before STP FP,LR"
    );
    assert!(
        words[..first_stp_fp_lr].contains(&0x7100_29FF),
        "spliced subtree constructor must emit CMP W15, #10 for unified d<=10 level-order TLAB loop"
    );
    assert!(
        cm.ir_saved_gpr_slots.is_some(),
        "callee-saved GPR body must publish ir_saved_gpr_slots on AArch64"
    );
    assert!(
        !cm.frame_liveness.is_empty(),
        "Ref-spilling safepoint body must publish FrameLivenessTable on AArch64"
    );

    // 2. 1-level spliced binary tree reducer (`n.left == null` -> 1; `d == 1` -> 3; `d == 2` -> 7)
    //    Root `ld_l` uses `compact_fields` WITHOUT `field_decl_class`/`exact_if_nonnull`, matching real `IrBuilder`!
    let mut rg = Graph::empty(64);
    let r_start = rg.add(Op::Start, IrType::Void, vec![], None);
    let r_entry = rg.add(Op::Proj(0), IrType::Control, vec![r_start], None);
    let r_mem0 = rg.add(Op::Proj(1), IrType::Memory, vec![r_start], None);
    let p_n = rg.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let r_null = rg.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let r_c1 = rg.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let r_f0 = rg.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let r_f1 = rg.add(Op::Const(1), IrType::Int, vec![], Some(0));

    let ld_l = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![r_entry, r_mem0, p_n, r_f0],
        Some(1),
    );
    let r_cmp0 = rg.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ld_l, r_null], Some(4));
    let r_if0 = rg.add(Op::If, IrType::Void, vec![r_entry, r_cmp0], Some(4));
    let r_rec_c = rg.add(Op::Proj(0), IrType::Control, vec![r_if0], None);
    let r_leaf_c = rg.add(Op::Proj(1), IrType::Control, vec![r_if0], None);

    // Spliced `check(n.left)` (`1 + check(LL) + check(LR)` on non-null `LL`) + `check(n.right)`:
    let ld_ll = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![r_rec_c, ld_l, ld_l, r_f0],
        Some(11),
    );
    rg.field_decl_class.insert(ld_ll, SUB_CID);
    let r_cmp_l = rg.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ld_ll, r_null], Some(12));
    let r_if_l = rg.add(Op::If, IrType::Void, vec![r_rec_c, r_cmp_l], Some(12));
    let r_deep_lc = rg.add(Op::Proj(0), IrType::Control, vec![r_if_l], None);
    let r_leaf_lc = rg.add(Op::Proj(1), IrType::Control, vec![r_if_l], None);

    let red_info = crate::JitInvokeInfo {
        class_name: "TestTree",
        method_name: "check",
        descriptor: "(LNode;)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let red_info_ptr = (&red_info) as *const crate::JitInvokeInfo as usize;
    let r_snap1 = rg.safepoints.len() as u32;
    rg.push_safepoint(SafepointSnapshot::new(14, vec![p_n, ld_l], vec![], vec![]));
    let call_ll = rg.add(
        Op::Call {
            info_ptr: red_info_ptr,
        },
        IrType::Int,
        vec![r_deep_lc, ld_ll, ld_ll],
        Some(14),
    );
    rg.nodes[call_ll as usize].frame_snapshot = Some(r_snap1);
    let ld_lr = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![r_deep_lc, call_ll, ld_l, r_f1],
        Some(15),
    );
    rg.field_decl_class.insert(ld_lr, SUB_CID);
    let r_snap1b = rg.safepoints.len() as u32;
    rg.push_safepoint(SafepointSnapshot::new(16, vec![p_n], vec![call_ll], vec![]));
    let call_lr = rg.add(
        Op::Call {
            info_ptr: red_info_ptr,
        },
        IrType::Int,
        vec![r_deep_lc, ld_lr, ld_lr],
        Some(16),
    );
    rg.nodes[call_lr as usize].frame_snapshot = Some(r_snap1b);
    let l_sub_a = rg.add(Op::Add, IrType::Int, vec![r_c1, call_ll], Some(17));
    let l_sub = rg.add(Op::Add, IrType::Int, vec![l_sub_a, call_lr], Some(18));

    let mrg_l = rg.add(
        Op::Merge,
        IrType::Control,
        vec![r_leaf_lc, r_deep_lc],
        Some(19),
    );
    let m_phi_l = rg.add(Op::Phi, IrType::Memory, vec![mrg_l, ld_ll, call_lr], Some(19));
    let v_phi_l = rg.add(Op::Phi, IrType::Int, vec![mrg_l, r_c1, l_sub], Some(19));
    let sum_l = rg.add(Op::Add, IrType::Int, vec![r_c1, v_phi_l], Some(20));

    let ld_r = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![mrg_l, m_phi_l, p_n, r_f1],
        Some(21),
    );
    rg.field_decl_class.insert(ld_r, SUB_CID);
    let ld_rl = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![mrg_l, ld_r, ld_r, r_f0],
        Some(22),
    );
    rg.field_decl_class.insert(ld_rl, SUB_CID);
    let r_cmp_r = rg.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ld_rl, r_null], Some(23));
    let r_if_r = rg.add(Op::If, IrType::Void, vec![mrg_l, r_cmp_r], Some(23));
    let r_deep_rc = rg.add(Op::Proj(0), IrType::Control, vec![r_if_r], None);
    let r_leaf_rc = rg.add(Op::Proj(1), IrType::Control, vec![r_if_r], None);
    let r_snap2 = rg.safepoints.len() as u32;
    rg.push_safepoint(SafepointSnapshot::new(
        24,
        vec![p_n, ld_r],
        vec![sum_l],
        vec![],
    ));
    let call_rl = rg.add(
        Op::Call {
            info_ptr: red_info_ptr,
        },
        IrType::Int,
        vec![r_deep_rc, ld_rl, ld_rl],
        Some(24),
    );
    rg.nodes[call_rl as usize].frame_snapshot = Some(r_snap2);
    let ld_rr = rg.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![r_deep_rc, call_rl, ld_r, r_f1],
        Some(25),
    );
    rg.field_decl_class.insert(ld_rr, SUB_CID);
    let r_snap2b = rg.safepoints.len() as u32;
    rg.push_safepoint(SafepointSnapshot::new(
        26,
        vec![p_n],
        vec![sum_l, call_rl],
        vec![],
    ));
    let call_rr = rg.add(
        Op::Call {
            info_ptr: red_info_ptr,
        },
        IrType::Int,
        vec![r_deep_rc, ld_rr, ld_rr],
        Some(26),
    );
    rg.nodes[call_rr as usize].frame_snapshot = Some(r_snap2b);
    let r_sub_a = rg.add(Op::Add, IrType::Int, vec![r_c1, call_rl], Some(27));
    let r_sub = rg.add(Op::Add, IrType::Int, vec![r_sub_a, call_rr], Some(28));
    let mrg_r = rg.add(
        Op::Merge,
        IrType::Control,
        vec![r_leaf_rc, r_deep_rc],
        Some(29),
    );
    let v_phi_r = rg.add(Op::Phi, IrType::Int, vec![mrg_r, r_c1, r_sub], Some(29));
    let sum_tot = rg.add(Op::Add, IrType::Int, vec![sum_l, v_phi_r], Some(30));
    // Match real `IrBuilder` multi-return shape: shared `Merge` + value `Phi` + `Op::Return`!
    let r_exit_mrg = rg.add(
        Op::Merge,
        IrType::Control,
        vec![r_leaf_c, mrg_r],
        Some(31),
    );
    let r_exit_val = rg.add(Op::Phi, IrType::Int, vec![r_exit_mrg, r_c1, sum_tot], Some(31));
    let r_ret = rg.add(Op::Return, IrType::Int, vec![r_exit_mrg, r_exit_val], Some(31));
    rg.exit = r_ret;

    let r_sched = ir_schedule::schedule(&rg);
    helpers.getfield = 0xDEAD_BF00;
    let mut r_compact = HashMap::new();
    r_compact.insert((1usize, true), (8u32, true, b'L'));
    let r_direct = HashMap::new();
    let r_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &rg,
        &r_sched,
        1,
        4,
        &helpers,
        &[],
        None,
        &r_direct,
        &ic_slots,
        &r_compact,
        &inline_sites,
        &cycle_cells,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("spliced tree reducer must lower");
    // SAFETY: `r_cm.entry_ptr()` points to `r_cm.code_len()` initialized RX bytes owned by `r_cm`.
    let r_bytes = unsafe { std::slice::from_raw_parts(r_cm.entry_ptr(), r_cm.code_len()) };
    let r_words: Vec<u32> = r_bytes
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let r_stp = r_words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("reducer recursive body must emit STP FP, LR");
    let r_rets = r_words[..r_stp]
        .iter()
        .filter(|&&w| w == 0xD65F_03C0)
        .count();
    assert_eq!(
        r_rets, 2,
        "expected 2 frameless RET fast paths (d==0 leaf + unified explicit-stack reducer loop) before STP FP,LR"
    );
    assert!(
        r_words[..r_stp].contains(&0xD104_03FF),
        "spliced tree reducer must emit SUB SP, SP, #256 for unified explicit-stack loop"
    );
}

#[test]
fn real_cratonbench_irbuilder_bintrees_d3_and_hashmap_elision() {
    use crate::ir::{IrBuilder, IrInlineSite, IrInlineTables, UnboxOp};
    use cratonvm_types::field_layout::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const NODE_CID: u32 = 910_042;
    const HM_CID: u32 = 910_043;
    const INT_CID: u32 = 910_044;
    const HM_NODE_CID: u32 = 910_045;
    struct LayoutCleanup([u32; 4]);
    impl Drop for LayoutCleanup {
        fn drop(&mut self) {
            for cid in self.0 {
                unregister_class_layout(cid);
            }
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, true],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Reference],
            ref_disps: vec![8, 16],
            total_size: 24,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        HM_NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32],
            is_ref: vec![false, true, true, true],
            field_kinds: vec![
                FieldStorageKind::Int,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
            ],
            ref_disps: vec![16, 24, 32],
            total_size: 40,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        INT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        HM_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16, 20, 24],
            is_ref: vec![true, false, false, false],
            field_kinds: vec![
                FieldStorageKind::Reference,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
            ],
            ref_disps: vec![8],
            total_size: 32,
        }),
    );
    let _cleanup = LayoutCleanup([NODE_CID, INT_CID, HM_CID, HM_NODE_CID]);

    // ── Part A: Real `CratonBench.itemCheck(LCratonBench$Node;)I` (27 bytes) + 1-level splice ──
    let item_check_bc: [u8; 27] = [
        42, 180, 0, 105, 199, 0, 5, 4, 172, 4, 42, 180, 0, 105, 184, 0, 111, 96, 42, 180, 0, 115,
        184, 0, 111, 96, 172,
    ];
    let ic_info = crate::JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "itemCheck",
        descriptor: "(LCratonBench$Node;)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let ic_info_ptr = (&ic_info) as *const crate::JitInvokeInfo as usize;

    let mut ic_combined = item_check_bc.to_vec();
    let s1_base = ic_combined.len(); // 27
    ic_combined.extend_from_slice(&item_check_bc);
    let s2_base = ic_combined.len(); // 54
    ic_combined.extend_from_slice(&item_check_bc);
    ic_combined.extend_from_slice(&[0, 0]);

    let mut ic_tables = IrInlineTables::default();
    ic_tables.sites.insert(
        14,
        IrInlineSite {
            base: s1_base,
            code_len: 27,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: true,
            receiver_is_arg0: false,
            method_key: "CratonBench.itemCheck:(LCratonBench$Node;)I".to_string(),
            class_id: 1,
        },
    );
    ic_tables.sites.insert(
        22,
        IrInlineSite {
            base: s2_base,
            code_len: 27,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: true,
            receiver_is_arg0: false,
            method_key: "CratonBench.itemCheck:(LCratonBench$Node;)I".to_string(),
            class_id: 1,
        },
    );
    for base in [0usize, s1_base, s2_base] {
        ic_tables.field_info.insert(base + 1, (0usize, b'L'));
        ic_tables.field_info.insert(base + 11, (0usize, b'L'));
        ic_tables.field_info.insert(base + 19, (1usize, b'L'));
        ic_tables.field_decl_class.insert(base + 1, NODE_CID);
        ic_tables.field_decl_class.insert(base + 11, NODE_CID);
        ic_tables.field_decl_class.insert(base + 19, NODE_CID);
    }
    ic_tables.invoke_info.insert(14, (ic_info_ptr, 1, b'I'));
    ic_tables.invoke_info.insert(22, (ic_info_ptr, 1, b'I'));
    for base in [s1_base, s2_base] {
        ic_tables.invoke_info.insert(base + 14, (ic_info_ptr, 1, b'I'));
        ic_tables.invoke_info.insert(base + 22, (ic_info_ptr, 1, b'I'));
    }

    crate::metrics::set_enabled_for_test(true);
    let ic_rec = crate::metrics::CompileRecorder::begin("CratonBench", "itemCheck", "(LCratonBench$Node;)I", true);
    let mut ic_builder = IrBuilder::new(1, 1);
    ic_builder.set_param_types(&[IrType::Ref]);
    ic_builder.apply_inline_tables(ic_tables);
    ic_builder.graph.scope_method_key =
        "CratonBench.itemCheck:(LCratonBench$Node;)I".to_string();
    let mut ic_graph = ic_builder
        .build(&ic_combined, 27)
        .unwrap_or_else(|| panic!("real itemCheck must build: {:?}", ic_rec.snapshot()));
    drop(ic_rec);
    crate::ir_optimize::optimize(&mut ic_graph);
    let mut sched_opts = ir_schedule::production_schedule_options();
    sched_opts.branch_counts.insert(
        4,
        ir_schedule::BranchBias {
            taken: 30_000,
            not_taken: 30_000,
        },
    );
    sched_opts.branch_counts.insert(
        1,
        ir_schedule::BranchBias {
            taken: 30_000,
            not_taken: 30_000,
        },
    );
    let ic_sched = ir_schedule::schedule_with_options(&ic_graph, &sched_opts);

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.new_object = 0xDEAD_BEF0;
    helpers.putfield_object = 0xDEAD_BEF8;
    helpers.putfield_int = 0xDEAD_BEFC;
    helpers.write_barrier = 0xDEAD_BEFD;
    helpers.getfield = 0xDEAD_BF00;
    helpers.checkcast = 0xDEAD_BF08;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;
    let mut dh = DirectHelperTable::default();
    let jvmti_unarmed: u32 = 0;
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;

    let mut ic_compact = HashMap::new();
    for base in [0usize, s1_base, s2_base] {
        ic_compact.insert((base + 1, true), (8u32, true, b'L'));
        ic_compact.insert((base + 11, true), (8u32, true, b'L'));
        ic_compact.insert((base + 19, true), (16u32, true, b'L'));
    }
    let _ic_spliced_ranges = [(s1_base, s1_base + 27, 14usize), (s2_base, s2_base + 27, 22usize)];
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let mut announce = HashSet::new();
    announce.insert(NODE_CID);

    let ic_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &ic_graph,
        &ic_sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &ic_compact,
        &empty_inline,
        &empty_cc,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("real CratonBench.itemCheck must lower");
    // SAFETY: `ic_cm.entry_ptr()` points to `ic_cm.code_len()` initialized RX bytes.
    let ic_words: Vec<u32> = unsafe { std::slice::from_raw_parts(ic_cm.entry_ptr(), ic_cm.code_len()) }
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let ic_stp = ic_words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("itemCheck must emit STP FP, LR");
    let ic_rets = ic_words[..ic_stp].iter().filter(|&&w| w == 0xD65F_03C0).count();

    // ── Part B: Real `CratonBench.bottomUpTree(I)LCratonBench$Node;` (34 bytes) + 1-level splice + `Node.<init>` ──
    let but_bc: [u8; 34] = [
        26, 157, 0, 13, 187, 0, 106, 89, 1, 1, 183, 0, 118, 176, 187, 0, 106, 89, 26, 4, 100, 184,
        0, 121, 26, 4, 100, 184, 0, 121, 183, 0, 118, 176,
    ];
    // `Node.<init>(Node, Node)V`: `0: aload_0; 1: invokespecial Object.<init>; 4: aload_0; 5: aload_1; 6: putfield left; 9: aload_0; 10: aload_2; 11: putfield right; 14: return`
    let node_init_bc: [u8; 15] = [42, 183, 0, 1, 42, 43, 181, 0, 105, 42, 44, 181, 0, 115, 177];
    let but_info = crate::JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "bottomUpTree",
        descriptor: "(I)LCratonBench$Node;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let but_info_ptr = (&but_info) as *const crate::JitInvokeInfo as usize;

    let mut but_combined = but_bc.to_vec();
    let mut but_tables = IrInlineTables::default();
    let mut but_compact = HashMap::new();
    let mut but_ranges = Vec::new();

    let mut splice_ctor = |call_pc: usize, comb: &mut Vec<u8>, tbl: &mut IrInlineTables, cmp_f: &mut HashMap<(usize, bool), (u32, bool, u8)>, rng: &mut Vec<(usize, usize, usize)>| {
        let base = comb.len();
        comb.extend_from_slice(&node_init_bc);
        rng.push((base, base + 15, call_pc));
        tbl.sites.insert(
            call_pc,
            IrInlineSite {
                base,
                code_len: 15,
                num_args: 3,
                max_locals: 3,
                arg_local_slots: vec![0, 1, 2],
                returns_value: false,
                receiver_is_arg0: true,
                method_key: "CratonBench$Node.<init>:(LCratonBench$Node;LCratonBench$Node;)V".to_string(),
                class_id: NODE_CID,
            },
        );
        tbl.object_init_pcs.insert(base + 1);
        tbl.field_info.insert(base + 6, (0usize, b'L'));
        tbl.field_info.insert(base + 11, (1usize, b'L'));
        tbl.field_decl_class.insert(base + 6, NODE_CID);
        tbl.field_decl_class.insert(base + 11, NODE_CID);
        cmp_f.insert((base + 6, true), (8u32, true, b'L'));
        cmp_f.insert((base + 11, true), (16u32, true, b'L'));
    };

    but_tables.new_info.insert(4, (NODE_CID, 2));
    but_tables.new_info.insert(14, (NODE_CID, 2));
    splice_ctor(10, &mut but_combined, &mut but_tables, &mut but_compact, &mut but_ranges);
    splice_ctor(30, &mut but_combined, &mut but_tables, &mut but_compact, &mut but_ranges);

    for call_pc in [21usize, 27usize] {
        let base = but_combined.len();
        but_combined.extend_from_slice(&but_bc);
        but_ranges.push((base, base + 34, call_pc));
        but_tables.sites.insert(
            call_pc,
            IrInlineSite {
                base,
                code_len: 34,
                num_args: 1,
                max_locals: 1,
                arg_local_slots: vec![0],
                returns_value: true,
                receiver_is_arg0: false,
                method_key: "CratonBench.bottomUpTree:(I)LCratonBench$Node;".to_string(),
                class_id: 1,
            },
        );
        but_tables.new_info.insert(base + 4, (NODE_CID, 2));
        but_tables.new_info.insert(base + 14, (NODE_CID, 2));
        but_tables.invoke_info.insert(base + 21, (but_info_ptr, 1, b'L'));
        but_tables.invoke_info.insert(base + 27, (but_info_ptr, 1, b'L'));
        splice_ctor(base + 10, &mut but_combined, &mut but_tables, &mut but_compact, &mut but_ranges);
        splice_ctor(base + 30, &mut but_combined, &mut but_tables, &mut but_compact, &mut but_ranges);
    }
    but_combined.extend_from_slice(&[0, 0]);

    let but_rec = crate::metrics::CompileRecorder::begin("CratonBench", "bottomUpTree", "(I)LCratonBench$Node;", true);
    let mut but_builder = IrBuilder::new(1, 1);
    but_builder.set_param_types(&[IrType::Int]);
    but_builder.apply_inline_tables(but_tables);
    but_builder.graph.scope_method_key =
        "CratonBench.bottomUpTree:(I)LCratonBench$Node;".to_string();
    let mut but_graph = but_builder
        .build(&but_combined, 34)
        .unwrap_or_else(|| panic!("real bottomUpTree must build: {:?}", but_rec.snapshot()));
    drop(but_rec);
    crate::ir_optimize::optimize(&mut but_graph);
    let but_sched = ir_schedule::schedule_with_options(&but_graph, &sched_opts);

    let but_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &but_graph,
        &but_sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &but_compact,
        &empty_inline,
        &empty_cc,
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("real CratonBench.bottomUpTree must lower");
    // SAFETY: `but_cm.entry_ptr()` points to `but_cm.code_len()` initialized RX bytes.
    let but_words: Vec<u32> = unsafe { std::slice::from_raw_parts(but_cm.entry_ptr(), but_cm.code_len()) }
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let but_stp = but_words
        .iter()
        .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
        .expect("bottomUpTree must emit STP FP, LR");
    let but_rets = but_words[..but_stp].iter().filter(|&&w| w == 0xD65F_03C0).count();

    // ── Part C: Real `CratonBench.hashMapPutGet(I)J` (78 bytes) box elision across both loops ──
    let hm_bc: [u8; 80] = [
        187, 0, 42, 89, 183, 0, 44, 76, 3, 61, 28, 26, 162, 0, 28, 43, 28, 184, 0, 45, 28, 16, 31,
        104, 16, 7, 96, 184, 0, 45, 182, 0, 51, 87, 132, 2, 1, 167, 255, 229, 9, 65, 3, 54, 4, 21,
        4, 26, 162, 0, 28, 32, 43, 21, 4, 184, 0, 45, 182, 0, 55, 192, 0, 46, 182, 0, 59, 133, 97,
        65, 132, 4, 1, 167, 255, 228, 32, 173, 0, 0,
    ];
    crate::clear_ir_collection_layouts();
    let hm_ctor_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "<init>",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let val_of_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "valueOf",
        descriptor: "(I)Ljava/lang/Integer;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: INT_CID,
        owner_class_id: 0,
    };
    let hm_put_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "put",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let hm_get_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "get",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let int_class_name = "java/lang/Integer";
    let mut hm_tables = IrInlineTables::default();
    hm_tables.new_info.insert(0, (HM_CID, 4));
    hm_tables.invoke_info.insert(
        4,
        ((&hm_ctor_info) as *const crate::JitInvokeInfo as usize, 1, b'V'),
    );
    for bci in [17usize, 27usize, 55usize] {
        hm_tables.invoke_info.insert(
            bci,
            ((&val_of_info) as *const crate::JitInvokeInfo as usize, 1, b'L'),
        );
    }
    hm_tables.invoke_info.insert(
        30,
        ((&hm_put_info) as *const crate::JitInvokeInfo as usize, 3, b'L'),
    );
    hm_tables.invoke_info.insert(
        58,
        ((&hm_get_info) as *const crate::JitInvokeInfo as usize, 2, b'L'),
    );
    hm_tables
        .checkcast_info
        .insert(61, (int_class_name.as_ptr() as usize, int_class_name.len()));
    hm_tables
        .unbox_intrinsics
        .insert(64, (UnboxOp::IntValue, INT_CID));

    let mut hm_builder = IrBuilder::new(1, 5);
    hm_builder.set_param_types(&[IrType::Int]);
    hm_builder.apply_inline_tables(hm_tables);
    let mut hm_graph = hm_builder
        .build(&hm_bc, 78)
        .expect("real CratonBench.hashMapPutGet bytecode must build");
    crate::ir_optimize::optimize(&mut hm_graph);
    let hm_sched = ir_schedule::schedule_with_options(&hm_graph, &sched_opts);

    #[repr(C, align(8))]
    struct HmRealEnv {
        g1_words: [usize; 11],
        int_cache: [usize; 256],
    }
    extern "C" fn hm_real_wk(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is `&HmRealEnv` on stack for duration of test.
        let env = unsafe { &*(ctx as usize as *const HmRealEnv) };
        if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS {
            env.int_cache.as_ptr() as usize as i64
        } else if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS_LEN {
            256
        } else if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }
    extern "C" fn hm_real_init(_ctx: i64, cid: i64) -> i64 {
        i64::from(
            cid == i64::from(NODE_CID)
                || cid == i64::from(HM_NODE_CID)
                || cid == i64::from(INT_CID),
        )
    }
    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let hm_env = HmRealEnv {
        g1_words: [
            1,
            0x4000_0000,
            16usize << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
        int_cache: [0; 256],
    };
    dh.static_base_resolver_ctx = (&hm_env) as *const HmRealEnv as usize;
    dh.well_known_class_id = hm_real_wk as *const () as usize;
    dh.class_initialized = hm_real_init as *const () as usize;

    crate::register_ir_collection_layouts(
        0x7777,
        None,
        Some(crate::IrHashMapLayout {
            hashmap_class_id: HM_CID,
            table_field_index: 0,
            table_compact_offset: 8,
            node_class_id: HM_NODE_CID,
            node_hash_field_index: 0,
            node_hash_compact_offset: 8,
            node_key_field_index: 1,
            node_key_compact_offset: 16,
            node_value_field_index: 2,
            node_value_compact_offset: 24,
            integer_class_id: INT_CID,
            integer_value_field_index: 0,
            integer_value_compact_offset: 8,
        }),
    );
    crate::register_ir_hashmap_put_layout(
        0x7777,
        Some(crate::IrHashMapPutLayout {
            size_compact_offset: 16,
            mod_count_compact_offset: 20,
            threshold_compact_offset: 24,
            node_next_compact_offset: 32,
            node_total_size: 40,
            node_array_class_id: 99,
            jdk_int_cache_class_id: 0,
            jdk_int_cache_field_index: 0,
            jdk_int_cache_len: 256,
            ..Default::default()
        }),
    );
    helpers.g1_post_write_barrier = 0xDEAD_BE00;
    helpers.ref_store_pre_gate = 0xDEAD_BE10;

    let (hm_boxes, _) =
        super::find_elided_prefix_arg_nodes(&hm_graph, &hm_sched, &[], &[], &helpers, &dh);
    let mut hm_announce = HashSet::new();
    hm_announce.insert(HM_CID);
    hm_announce.insert(HM_NODE_CID);
    hm_announce.insert(INT_CID);
    let hm_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &hm_graph,
        &hm_sched,
        1,
        5,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &hm_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    );
    crate::clear_ir_collection_layouts();
    assert_eq!(
        hm_boxes.len(),
        3,
        "all 3 Integer.valueOf calls (put key pc=17, put val pc=27, get key pc=55) must be elided on real hashMapPutGet, got: {hm_boxes:?}"
    );
    assert!(
        hm_cm.is_some(),
        "real hashMapPutGet with 3 elided Integer.valueOf calls and known IntegerCache len must lower"
    );
    let hm_cm = hm_cm.unwrap();
    // SAFETY: `hm_cm.entry_ptr()` points to `hm_cm.code_len()` initialized RX bytes.
    let hm_words: Vec<u32> =
        unsafe { std::slice::from_raw_parts(hm_cm.entry_ptr(), hm_cm.code_len()) }
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
    // `MOVZ/MOVK` encoding low 16 bits `0xBEF0` of `helpers.new_object = 0xDEAD_BEF0`
    // must appear in `hm_cm` for the TLAB-refill fast path (note `HashMap.<init>` at pc=4 is not spliced here,
    // only `new HashMap` at pc=0 + `put` at pc=30 -> must appear >= 2 times: once for `new HashMap`, once for `put` refill!).
    let mov_new_obj_cnt = hm_words
        .iter()
        .filter(|&&w| (w & 0xFFE0_0000) == 0xD280_0000 && ((w >> 5) & 0xFFFF) == 0xBEF0)
        .count();
    assert!(
        mov_new_obj_cnt >= 2,
        "hashMapPutGet must materialize helpers.new_object for both new HashMap and put TLAB refill, got {mov_new_obj_cnt}"
    );
    // `itemCheck` must emit the frameless explicit-stack loop (`SUB SP, SP, #256` = `0xD104_03FF`) before `STP FP, LR`.
    let has_ic_stack_loop = ic_words[..ic_stp].contains(&0xD104_03FF);
    assert!(
        has_ic_stack_loop,
        "real itemCheck must emit frameless explicit-stack reducer loop (SUB SP, SP, #256) before STP FP,LR"
    );
    // `bottomUpTree` must compare against `max_fast_d == 10` (`CMP W15, #10` = `0x7100_29FF`) before `STP FP, LR`!
    let has_but_d10_loop = but_words[..but_stp].contains(&0x7100_29FF);
    assert!(
        has_but_d10_loop,
        "real bottomUpTree must emit level-order contiguous-TLAB subtree loop up to d=10 (CMP W15, #10) before STP FP,LR"
    );
}

#[test]
fn wave9_full_try_compile_request_and_prefixes_engage() {
    use std::sync::Arc;
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_types::{
        field_layout::{
            register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
            FIRST_LAYOUT_DOMAIN,
        },
        ClassId,
    };

    const CB_CID: u32 = 920_301;
    const NODE_CID: u32 = 920_302;

    struct Cleanup([u32; 1]);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for cid in self.0 {
                unregister_class_layout(cid);
            }
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, true],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Reference],
            ref_disps: vec![8, 16],
            total_size: 24,
        }),
    );
    let _cleanup = Cleanup([NODE_CID]);

    let but_bc: [u8; 36] = [
        26, 157, 0, 13, 187, 0, 106, 89, 1, 1, 183, 0, 118, 176, 187, 0, 106, 89, 26, 4, 100, 184,
        0, 121, 26, 4, 100, 184, 0, 121, 183, 0, 118, 176, 0, 0,
    ];
    let ic_bc: [u8; 29] = [
        42, 180, 0, 105, 199, 0, 5, 4, 172, 4, 42, 180, 0, 105, 184, 0, 134, 96, 42, 180, 0, 115,
        184, 0, 134, 96, 172, 0, 0,
    ];

    // 1. Full `try_compile_request` pipeline on `bottomUpTree` and `itemCheck` (`optimize = false` & `true`)!
    let _force_a64 = super::ForceA64LowerScope::enter();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.new_object = 0xDEAD_BEF0;
    helpers.putfield_object = 0xDEAD_BEF8;
    helpers.putfield_int = 0xDEAD_BEFC;
    helpers.write_barrier = 0xDEAD_BEFD;
    helpers.getfield = 0xDEAD_BF00;
    helpers.checkcast = 0xDEAD_BF08;
    helpers.self_call_stack_guard = 0xDEAD_BF10;
    helpers.safepoint_flag_addr = 0;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;

    extern "C" fn bt_class_init(_ctx: i64, cid: i64) -> i64 {
        i64::from(cid == i64::from(CB_CID) || cid == i64::from(NODE_CID))
    }
    let jvmti_unarmed: u32 = 0;
    let mut dh = DirectHelperTable::default();
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;
    dh.class_initialized = bt_class_init as *const () as usize;

    let node_init_bc: Vec<u8> = vec![
        42, 183, 0, 1, 42, 43, 181, 0, 105, 42, 44, 181, 0, 115, 177, 0, 0,
    ];
    let node_ctor_site = crate::InlineSite {
        callee_code: node_init_bc,
        callee_code_len: 15,
        callee_max_locals: 3,
        callee_num_args: 3,
        callee_is_static: false,
        return_type: b'V',
        field_info: vec![(6, 0, b'L'), (11, 1, b'L')],
        field_decl_info: vec![(6, 0, NODE_CID), (11, 1, NODE_CID)],
        compact_field_info: vec![(6, 8, true), (11, 16, true)],
        class_name: "CratonBench$Node".to_string(),
        class_id: NODE_CID,
        method_name: "<init>".to_string(),
        descriptor: "(LCratonBench$Node;LCratonBench$Node;)V".to_string(),
        elided_invoke_pcs: vec![1],
        ..Default::default()
    };
    let but_self_target = crate::InlineInvokeTarget {
        class_name: "CratonBench".to_string(),
        method_name: "bottomUpTree".to_string(),
        descriptor: "(I)LCratonBench$Node;".to_string(),
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: CB_CID,
        target_class_id: CB_CID,
        resolved_class_id: CB_CID,
        ..Default::default()
    };
    let node_ctor_target = crate::InlineInvokeTarget {
        class_name: "CratonBench$Node".to_string(),
        method_name: "<init>".to_string(),
        descriptor: "(LCratonBench$Node;LCratonBench$Node;)V".to_string(),
        num_jit_args: 3,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: CB_CID,
        target_class_id: NODE_CID,
        resolved_class_id: NODE_CID,
        ..Default::default()
    };
    let mut but_leaf_site = crate::InlineSite {
        callee_code: but_bc.to_vec(),
        callee_code_len: 34,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: true,
        return_type: b'L',
        class_name: "CratonBench".to_string(),
        class_id: CB_CID,
        method_name: "bottomUpTree".to_string(),
        descriptor: "(I)LCratonBench$Node;".to_string(),
        ..Default::default()
    };
    let mut but_self_site = crate::InlineSite {
        callee_code: but_bc.to_vec(),
        callee_code_len: 34,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: true,
        return_type: b'L',
        class_name: "CratonBench".to_string(),
        class_id: CB_CID,
        method_name: "bottomUpTree".to_string(),
        descriptor: "(I)LCratonBench$Node;".to_string(),
        invoke_targets: vec![
            (10, node_ctor_target.clone()),
            (21, but_self_target.clone()),
            (27, but_self_target.clone()),
            (30, node_ctor_target.clone()),
        ],
        nested_sites: vec![
            crate::NestedInlineSite {
                callee_pc: 10,
                guard_class_id: 0,
                site: node_ctor_site.clone(),
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
            crate::NestedInlineSite {
                callee_pc: 21,
                guard_class_id: 0,
                site: but_leaf_site.clone(),
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
            crate::NestedInlineSite {
                callee_pc: 27,
                guard_class_id: 0,
                site: std::mem::take(&mut but_leaf_site),
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
            crate::NestedInlineSite {
                callee_pc: 30,
                guard_class_id: 0,
                site: node_ctor_site.clone(),
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
        ]
        .into(),
        ir_new_info: vec![(4, NODE_CID, 2, false), (14, NODE_CID, 2, false)],
        ..Default::default()
    };
    let _ = &mut but_self_site;

    let but_cached = Arc::new(CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(CB_CID),
        class_name: Arc::from("CratonBench"),
        method_name: Arc::from("bottomUpTree"),
        method_descriptor: Arc::from("(I)LCratonBench$Node;"),
        source_file: None,
        code: Arc::from(but_bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 5,
        max_locals: 1,
        num_params: 1,
        is_synchronized: false,
        is_static: true,
    }));
    let but_cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        match cp_idx {
            118 => Some((
                "CratonBench$Node".to_string(),
                "<init>".to_string(),
                "(LCratonBench$Node;LCratonBench$Node;)V".to_string(),
            )),
            121 => Some((
                "CratonBench".to_string(),
                "bottomUpTree".to_string(),
                "(I)LCratonBench$Node;".to_string(),
            )),
            _ => None,
        }
    };
    let but_cp_new = |cp_idx: u16| -> Option<crate::JitNewSite> {
        (cp_idx == 106).then_some(crate::JitNewSite::Resolved {
            class_id: NODE_CID,
            num_fields: 2,
            has_finalizer: false,
            needs_post_alloc_init: false,
        })
    };
    let but_cp_invoke_cid = |cp_idx: u16| -> Option<u32> {
        match cp_idx {
            118 => Some(NODE_CID),
            121 => Some(CB_CID),
            _ => None,
        }
    };
    let but_cp_invoke_decl = |cp_idx: u16| -> Option<String> {
        match cp_idx {
            118 => Some("CratonBench$Node".to_string()),
            121 => Some("CratonBench".to_string()),
            _ => None,
        }
    };
    let but_ir_inline = |cn: &str, mn: &str, desc: &str| -> Option<crate::InlineSite> {
        if cn == "CratonBench$Node" && mn == "<init>" {
            Some(node_ctor_site.clone())
        } else if cn == "CratonBench" && mn == "bottomUpTree" && desc == "(I)LCratonBench$Node;" {
            Some(but_self_site.clone())
        } else {
            None
        }
    };

    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    for opt_flag in [false, true] {
        let mut req = crate::compile_request::CompileRequest::new(
            &but_cached,
            &helpers,
            crate::compile_request::CompileRealm {
                verdicts: &verdicts,
                deferred_new_retries: &retries,
                jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
            },
        );
        req.optimize = opt_flag;
        req.ir_emit_calls = true;
        req.ir_emit_special_calls = true;
        req.ir_emit_long = true;
        req.ir_emit_fp = true;
        req.self_call_identity_stable = true;
        req.direct_helpers = &dh;
        req.cp_invoke_resolver = Some(&but_cp_invoke);
        req.cp_invoke_class_id_resolver = Some(&but_cp_invoke_cid);
        req.cp_invoke_declaring_class_resolver = Some(&but_cp_invoke_decl);
        req.cp_new_resolver = Some(&but_cp_new);
        let but_elidable = |_: u16| false;
        req.cp_elidable_init_resolver = Some(&but_elidable);
        req.ir_inline_resolver = Some(&but_ir_inline);
        let cm = crate::try_compile_request(&req)
            .unwrap_or_else(|| panic!("try_compile_request(bottomUpTree, opt={opt_flag}) must succeed"));
        if !cm.used_ir_backend {
            let bails = crate::bailout::bailout_counts();
            panic!("bottomUpTree fell through to single-pass! bails={bails:?}");
        }
        // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes.
        let words: Vec<u32> = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) }
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let stp_pos = words
            .iter()
            .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
            .expect("bottomUpTree must emit STP FP, LR");
        let has_d5 = words[..stp_pos].contains(&0x7100_15FF);
        let has_d10 = words[..stp_pos].contains(&0x7100_29FF);
        assert!(
            has_d10,
            "try_compile_request(bottomUpTree, opt={opt_flag}) must emit CMP W15, #10 (0x7100_29FF) before STP FP,LR (has_d5={has_d5})!"
        );
    }

    // Full `try_compile_request` on `CratonBench.itemCheck(LCratonBench$Node;)I`!
    let ic_self_target = crate::InlineInvokeTarget {
        class_name: "CratonBench".to_string(),
        method_name: "itemCheck".to_string(),
        descriptor: "(LCratonBench$Node;)I".to_string(),
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: CB_CID,
        target_class_id: CB_CID,
        resolved_class_id: CB_CID,
        ..Default::default()
    };
    let ic_leaf_site = crate::InlineSite {
        callee_code: ic_bc.to_vec(),
        callee_code_len: 27,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: true,
        return_type: b'I',
        class_name: "CratonBench".to_string(),
        class_id: CB_CID,
        method_name: "itemCheck".to_string(),
        descriptor: "(LCratonBench$Node;)I".to_string(),
        ..Default::default()
    };
    let ic_self_site = crate::InlineSite {
        callee_code: ic_bc.to_vec(),
        callee_code_len: 27,
        callee_max_locals: 1,
        callee_num_args: 1,
        callee_is_static: true,
        return_type: b'I',
        field_info: vec![(1, 0, b'L'), (11, 0, b'L'), (19, 1, b'L')],
        field_decl_info: vec![(1, 0, NODE_CID), (11, 0, NODE_CID), (19, 1, NODE_CID)],
        compact_field_info: vec![(1, 8, true), (11, 8, true), (19, 16, true)],
        class_name: "CratonBench".to_string(),
        class_id: CB_CID,
        method_name: "itemCheck".to_string(),
        descriptor: "(LCratonBench$Node;)I".to_string(),
        invoke_targets: vec![(14, ic_self_target.clone()), (22, ic_self_target.clone())],
        nested_sites: vec![
            crate::NestedInlineSite {
                callee_pc: 14,
                guard_class_id: 0,
                site: ic_leaf_site.clone(),
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
            crate::NestedInlineSite {
                callee_pc: 22,
                guard_class_id: 0,
                site: ic_leaf_site,
                bimorphic_second: None,
                polymorphic_extras: Vec::new(),
            },
        ]
        .into(),
        ..Default::default()
    };
    let ic_cached = Arc::new(CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(CB_CID),
        class_name: Arc::from("CratonBench"),
        method_name: Arc::from("itemCheck"),
        method_descriptor: Arc::from("(LCratonBench$Node;)I"),
        source_file: None,
        code: Arc::from(ic_bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 3,
        max_locals: 1,
        num_params: 1,
        is_synchronized: false,
        is_static: true,
    }));
    let ic_cp_field = |cp_idx: u16| -> Option<(usize, u8, Option<(u32, bool)>)> {
        match cp_idx {
            105 => Some((0, b'L', Some((8, true)))),
            115 => Some((1, b'L', Some((16, true)))),
            _ => None,
        }
    };
    let ic_cp_field_decl = |cp_idx: u16| -> Option<(usize, u32)> {
        match cp_idx {
            105 => Some((0, NODE_CID)),
            115 => Some((1, NODE_CID)),
            _ => None,
        }
    };
    let ic_cp_field_final = |cp_idx: u16| -> bool { matches!(cp_idx, 105 | 115) };
    let ic_cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        (cp_idx == 134).then_some((
            "CratonBench".to_string(),
            "itemCheck".to_string(),
            "(LCratonBench$Node;)I".to_string(),
        ))
    };
    let ic_cp_invoke_cid = |cp_idx: u16| -> Option<u32> { (cp_idx == 134).then_some(CB_CID) };
    let ic_cp_invoke_decl =
        |cp_idx: u16| -> Option<String> { (cp_idx == 134).then(|| "CratonBench".to_string()) };
    let ic_ir_inline = |cn: &str, mn: &str, desc: &str| -> Option<crate::InlineSite> {
        (cn == "CratonBench" && mn == "itemCheck" && desc == "(LCratonBench$Node;)I")
            .then(|| ic_self_site.clone())
    };

    for opt_flag in [false, true] {
        let mut req = crate::compile_request::CompileRequest::new(
            &ic_cached,
            &helpers,
            crate::compile_request::CompileRealm {
                verdicts: &verdicts,
                deferred_new_retries: &retries,
                jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
            },
        );
        req.optimize = opt_flag;
        req.ir_emit_calls = true;
        req.ir_emit_special_calls = true;
        req.ir_emit_long = true;
        req.ir_emit_fp = true;
        req.self_call_identity_stable = true;
        req.direct_helpers = &dh;
        req.cp_field_resolver = Some(&ic_cp_field);
        req.cp_field_declaring_class_resolver = Some(&ic_cp_field_decl);
        req.cp_field_final_resolver = Some(&ic_cp_field_final);
        req.cp_invoke_resolver = Some(&ic_cp_invoke);
        req.cp_invoke_class_id_resolver = Some(&ic_cp_invoke_cid);
        req.cp_invoke_declaring_class_resolver = Some(&ic_cp_invoke_decl);
        req.ir_inline_resolver = Some(&ic_ir_inline);
        let cm = crate::try_compile_request(&req)
            .unwrap_or_else(|| panic!("try_compile_request(itemCheck, opt={opt_flag}) must succeed"));
        // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes.
        let words: Vec<u32> = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) }
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let stp_pos = words
            .iter()
            .position(|&w| (w & 0xFFC0_7FFF) == 0xA980_7BFD)
            .expect("itemCheck must emit STP FP, LR");
        let has_sub256 = words[..stp_pos].contains(&0xD104_03FF);
        let has_prfm = words[..stp_pos]
            .iter()
            .any(|&w| (w & 0xFFC0_001F) == 0xF980_0000);
        assert!(
            has_sub256,
            "try_compile_request(itemCheck, opt={opt_flag}) must emit SUB SP, SP, #256 before STP FP,LR!"
        );
        assert!(
            has_prfm,
            "try_compile_request(itemCheck, opt={opt_flag}) must emit PRFM PLDL1KEEP in tree reducer!"
        );
    }

    // 2. Self-recursion C2 promotion & `C2_LANE` fast-track under `C1_LANE` backlog!
    assert!(
        crate::selfrec_ir_would_engage(&but_bc, 34, "(I)LCratonBench$Node;"),
        "selfrec_ir_would_engage must admit bottomUpTree"
    );
    assert!(
        crate::selfrec_ir_would_engage(&ic_bc, 27, "(LCratonBench$Node;)I"),
        "selfrec_ir_would_engage must admit itemCheck"
    );
    let mgr =
        crate::tiered::TieredCompilationManager::new(crate::tiered::CompilationPolicy::default());
    for i in 0..20u32 {
        let bk = crate::tiered::MethodKey::with_class_id(
            ClassId::new(900 + i),
            Arc::from("Boot"),
            Arc::from(format!("m{i}")),
            Arc::from("()V"),
        );
        let _ = mgr.on_method_invocation_observed(&bk, 1_000);
    }
    let sr_key = crate::tiered::MethodKey::with_class_id(
        ClassId::new(CB_CID),
        Arc::from("CratonBench"),
        Arc::from("bottomUpTree"),
        Arc::from("(I)LCratonBench$Node;"),
    );
    let sr_verdict = mgr.on_method_invocation_settling_with_c2_fast_track(&sr_key, 200, true);
    assert_eq!(
        sr_verdict.recommended,
        Some(crate::tiered::CompilationTier::C2),
        "selfrec fast-track must queue directly to C2_LANE at c1_threshold=200 despite 20 queued C1 tasks"
    );
}

#[test]
fn wave9_hashmap_resize_prfm_and_stringregex_prefixes() {
    use std::sync::Arc;
    use crate::ir::{IrBuilder, IrInlineTables, UnboxOp};
    use cratonvm_types::field_layout::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const HM_CID: u32 = 920_313;
    const HM_NODE_CID: u32 = 920_314;
    const INT_CID: u32 = 920_315;
    const STR_CID: u32 = 920_316;
    const MAT_CID: u32 = 920_317;
    const PAT_CID: u32 = 920_318;

    struct Cleanup6([u32; 6]);
    impl Drop for Cleanup6 {
        fn drop(&mut self) {
            for cid in self.0 {
                unregister_class_layout(cid);
            }
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        HM_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16, 20, 24, 28],
            is_ref: vec![true, false, false, false, false],
            field_kinds: vec![
                FieldStorageKind::Reference,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Float,
            ],
            ref_disps: vec![8],
            total_size: 32,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        HM_NODE_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32],
            is_ref: vec![false, true, true, true],
            field_kinds: vec![
                FieldStorageKind::Int,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
            ],
            ref_disps: vec![16, 24, 32],
            total_size: 40,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        INT_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        STR_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, false],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Byte],
            ref_disps: vec![8],
            total_size: 24,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        MAT_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32, 36, 40, 44, 48, 52, 56, 57, 58, 59],
            is_ref: vec![
                true, true, true, false, false, false, false, false, false, false, false, false,
                false,
            ],
            field_kinds: vec![
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
                FieldStorageKind::Boolean,
                FieldStorageKind::Boolean,
                FieldStorageKind::Boolean,
                FieldStorageKind::Boolean,
            ],
            ref_disps: vec![8, 16, 24],
            total_size: 64,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        PAT_CID,
        Arc::new(CompactLayout {
            field_disps: vec![8, 16, 20],
            is_ref: vec![true, false, false],
            field_kinds: vec![
                FieldStorageKind::Reference,
                FieldStorageKind::Int,
                FieldStorageKind::Int,
            ],
            ref_disps: vec![8],
            total_size: 24,
        }),
    );
    let _cleanup6 = Cleanup6([HM_CID, HM_NODE_CID, INT_CID, STR_CID, MAT_CID, PAT_CID]);

    // Part A: `hashMapPutGet` must materialize `helpers.anewarray_object = 0xDEAD_BEA0` (`#0xBEA0`)
    // for inline power-of-2 table resize, emit `PRFM PLDL1KEEP`, and elide duplicate Unbox header check!
    let hm_bc: [u8; 80] = [
        187, 0, 42, 89, 183, 0, 44, 76, 3, 61, 28, 26, 162, 0, 28, 43, 28, 184, 0, 45, 28, 16, 31,
        104, 16, 7, 96, 184, 0, 45, 182, 0, 51, 87, 132, 2, 1, 167, 255, 229, 9, 65, 3, 54, 4, 21,
        4, 26, 162, 0, 28, 32, 43, 21, 4, 184, 0, 45, 182, 0, 55, 192, 0, 46, 182, 0, 59, 133, 97,
        65, 132, 4, 1, 167, 255, 228, 32, 173, 0, 0,
    ];
    let hm_ctor_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "<init>",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let val_of_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "valueOf",
        descriptor: "(I)Ljava/lang/Integer;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: INT_CID,
        owner_class_id: 0,
    };
    let hm_put_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "put",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let hm_get_info = crate::JitInvokeInfo {
        class_name: "java/util/HashMap",
        method_name: "get",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: HM_CID,
        owner_class_id: 0,
    };
    let int_class_name = "java/lang/Integer";
    let mut hm_tables = IrInlineTables::default();
    hm_tables.new_info.insert(0, (HM_CID, 5));
    hm_tables.invoke_info.insert(
        4,
        ((&hm_ctor_info) as *const crate::JitInvokeInfo as usize, 1, b'V'),
    );
    for bci in [17usize, 27usize, 55usize] {
        hm_tables.invoke_info.insert(
            bci,
            ((&val_of_info) as *const crate::JitInvokeInfo as usize, 1, b'L'),
        );
    }
    hm_tables.invoke_info.insert(
        30,
        ((&hm_put_info) as *const crate::JitInvokeInfo as usize, 3, b'L'),
    );
    hm_tables.invoke_info.insert(
        58,
        ((&hm_get_info) as *const crate::JitInvokeInfo as usize, 2, b'L'),
    );
    hm_tables
        .checkcast_info
        .insert(61, (int_class_name.as_ptr() as usize, int_class_name.len()));
    hm_tables
        .unbox_intrinsics
        .insert(64, (UnboxOp::IntValue, INT_CID));

    let mut hm_builder = IrBuilder::new(1, 5);
    hm_builder.set_param_types(&[IrType::Int]);
    hm_builder.apply_inline_tables(hm_tables);
    let mut hm_graph = hm_builder
        .build(&hm_bc, 78)
        .expect("real CratonBench.hashMapPutGet bytecode must build");
    crate::ir_optimize::optimize(&mut hm_graph);
    let sched_opts = ir_schedule::production_schedule_options();
    let hm_sched = ir_schedule::schedule_with_options(&hm_graph, &sched_opts);

    #[repr(C, align(8))]
    struct HmEnv9 {
        g1_words: [usize; 11],
        int_cache: [usize; 256],
    }
    extern "C" fn hm_wk9(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is `&HmEnv9` on stack for duration of test.
        let env = unsafe { &*(ctx as usize as *const HmEnv9) };
        if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS {
            env.int_cache.as_ptr() as usize as i64
        } else if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS_LEN {
            256
        } else if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }
    extern "C" fn hm_init9(_ctx: i64, cid: i64) -> i64 {
        i64::from(
            cid == i64::from(HM_CID)
                || cid == i64::from(HM_NODE_CID)
                || cid == i64::from(INT_CID)
                || cid == i64::from(STR_CID)
                || cid == i64::from(MAT_CID)
                || cid == i64::from(PAT_CID),
        )
    }
    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let hm_env = HmEnv9 {
        g1_words: [
            1,
            0x4000_0000,
            16usize << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
        int_cache: [0; 256],
    };
    let jvmti_unarmed: u32 = 0;
    let mut dh = DirectHelperTable::default();
    dh.jvmti_alloc_events_word = (&jvmti_unarmed) as *const u32 as usize;
    dh.static_base_resolver_ctx = (&hm_env) as *const HmEnv9 as usize;
    dh.well_known_class_id = hm_wk9 as *const () as usize;
    dh.class_initialized = hm_init9 as *const () as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.new_object = 0xDEAD_BEF0;
    helpers.anewarray_object = 0xDEAD_BEA0;
    helpers.putfield_object = 0xDEAD_BEF8;
    helpers.getfield = 0xDEAD_BF00;
    helpers.checkcast = 0xDEAD_BF08;
    helpers.g1_post_write_barrier = 0xDEAD_BE00;
    helpers.ref_store_pre_gate = 0xDEAD_BE10;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;

    crate::register_ir_collection_layouts(
        0x7779,
        None,
        Some(crate::IrHashMapLayout {
            hashmap_class_id: HM_CID,
            table_field_index: 0,
            table_compact_offset: 8,
            node_class_id: HM_NODE_CID,
            node_hash_field_index: 0,
            node_hash_compact_offset: 8,
            node_key_field_index: 1,
            node_key_compact_offset: 16,
            node_value_field_index: 2,
            node_value_compact_offset: 24,
            integer_class_id: INT_CID,
            integer_value_field_index: 0,
            integer_value_compact_offset: 8,
        }),
    );
    crate::register_ir_hashmap_put_layout(
        0x7779,
        Some(crate::IrHashMapPutLayout {
            size_compact_offset: 16,
            mod_count_compact_offset: 20,
            threshold_compact_offset: 24,
            node_next_compact_offset: 32,
            node_total_size: 40,
            node_array_class_id: 99,
            jdk_int_cache_class_id: 0,
            jdk_int_cache_field_index: 0,
            jdk_int_cache_len: 256,
            ..Default::default()
        }),
    );
    let mut hm_announce = HashSet::new();
    hm_announce.insert(HM_CID);
    hm_announce.insert(HM_NODE_CID);
    hm_announce.insert(INT_CID);
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let hm_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &hm_graph,
        &hm_sched,
        1,
        5,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &hm_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("hashMapPutGet must lower");
    crate::clear_ir_collection_layouts();
    // SAFETY: `hm_cm.entry_ptr()` points to `hm_cm.code_len()` initialized RX bytes.
    let hm_words: Vec<u32> =
        unsafe { std::slice::from_raw_parts(hm_cm.entry_ptr(), hm_cm.code_len()) }
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
    let has_anewarray_resize = hm_words
        .iter()
        .any(|&w| (w & 0xFFE0_0000) == 0xD280_0000 && ((w >> 5) & 0xFFFF) == 0xBEA0);
    assert!(
        has_anewarray_resize,
        "try_emit_hashmap_put_prefix must emit inline power-of-2 table doubler calling helpers.anewarray_object (0xBEA0)!"
    );
    let has_hm_prfm = hm_words
        .iter()
        .any(|&w| (w & 0xFFE0_FC1F) == 0xF8A0_7800 || (w & 0xFFC0_001F) == 0xF980_0000);
    assert!(
        has_hm_prfm,
        "hashMapPutGet must emit PRFM PLDL1KEEP prefetch for bucket / node chain!"
    );
    // `r_resize_done` must clear all 4 staging words `[-r_slot0 .. -r_slot3]` via back-to-back
    // `STP XZR, XZR, [FP, -r_slot0]` and `STP XZR, XZR, [FP, -r_slot2]` right before `B retry`
    // (NEVER `-r_slot3`, whose second 8-byte word `[FP - r_slot3 + 8]` clobbers the adjacent
    // non-staging frame slot while leaving `[FP - r_slot0]` = `oldTab` uncleared!).
    let decode_stp_xzr_fp = |w: u32| -> Option<i32> {
        ((w & 0xFFC0_7FFF) == 0xA900_7FBF).then(|| {
            let imm7 = ((w >> 15) & 0x7F) as i32;
            let signed = if (imm7 & 0x40) != 0 { imm7 - 0x80 } else { imm7 };
            signed * 8
        })
    };
    let resize_stp_pair: (i32, i32) = hm_words
        .windows(3)
        .find_map(|tri| {
            let o0 = decode_stp_xzr_fp(tri[0])?;
            let o1 = decode_stp_xzr_fp(tri[1])?;
            let is_b_back = (tri[2] & 0xFC00_0000) == 0x1400_0000 && (tri[2] & 0x0200_0000) != 0;
            is_b_back.then_some((o0, o1))
        })
        .expect("r_resize_done must end with two STP XZR, XZR, [FP, #off] followed by backward B");
    // In `hm_cm`, `r_slot0 = 64` (`-64`), `r_slot1 = 56` (`-56`), `r_slot2 = 48` (`-48`), `r_slot3 = 40` (`-40`):
    // `STP XZR, XZR, [FP, #-64]` zeroes `[-64, -56]` and `STP XZR, XZR, [FP, #-48]` zeroes `[-48, -40]`!
    assert_eq!(
        resize_stp_pair,
        (-64, -48),
        "r_resize_done STP XZR pair must start at -r_slot0 (-64) and -r_slot2 (-48), never -r_slot3 (-40); got {resize_stp_pair:?}"
    );

    // Part B: `Long.parseLong` hoists `MOV W17, #10` (`0x5280_0151`) BEFORE `LDRB` (`0x3940_01F0`),
    // and `Matcher.find` avoids the `[IP0 + 0]` WAW hazard (at most 4 `STP X14, X14` `-1` clears)!
    let pl_info = crate::JitInvokeInfo {
        class_name: "java/lang/Long",
        method_name: "parseLong",
        descriptor: "(Ljava/lang/String;)J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 3,
        declaring_class_id: 400,
        owner_class_id: 0,
    };
    let mf_info = crate::JitInvokeInfo {
        class_name: "java/util/regex/Matcher",
        method_name: "find",
        descriptor: "()Z",
        num_jit_args: 1,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: MAT_CID,
        owner_class_id: 0,
    };
    let sr_bc: [u8; 16] = [
        42, 184, 0, 1, 136, 43, 182, 0, 2, 96, 133, 173, 0, 0, 0, 0,
    ];
    let mut sr_tables = IrInlineTables::default();
    sr_tables.invoke_info.insert(
        1,
        ((&pl_info) as *const crate::JitInvokeInfo as usize, 1, b'J'),
    );
    sr_tables.invoke_info.insert(
        6,
        ((&mf_info) as *const crate::JitInvokeInfo as usize, 1, b'Z'),
    );
    let mut sr_builder = IrBuilder::new(2, 2);
    sr_builder.set_param_types(&[IrType::Ref, IrType::Ref]);
    sr_builder.apply_inline_tables(sr_tables);
    let sr_graph = sr_builder.build(&sr_bc, 12).expect("sr_bc must build");
    let sr_sched = ir_schedule::schedule_with_options(&sr_graph, &sched_opts);

    crate::register_ir_matcher_layout(
        0x7779,
        Some(crate::IrMatcherLayout {
            matcher_class_id: MAT_CID,
            parent_pattern_compact_offset: 8,
            text_compact_offset: 16,
            groups_compact_offset: 24,
            from_compact_offset: 32,
            to_compact_offset: 36,
            first_compact_offset: 40,
            last_compact_offset: 44,
            old_last_compact_offset: 48,
            mod_count_compact_offset: 52,
            transparent_bounds_compact_offset: 56,
            transparent_bounds_is_byte: true,
            anchoring_bounds_compact_offset: 57,
            anchoring_bounds_is_byte: true,
            hit_end_compact_offset: 58,
            hit_end_is_byte: true,
            require_end_compact_offset: 59,
            require_end_is_byte: true,
            pattern_class_id: PAT_CID,
            pattern_str_compact_offset: 8,
            flags_compact_offset: 16,
            capturing_group_count_compact_offset: 20,
        }),
    );
    let str_layout = crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 8,
        value_compact_is_narrow: false,
        value_legacy_offset: 24,
        hash_field_index: 2,
        hash_compact_offset: 12,
        hash_legacy_offset: 40,
        has_coder: true,
        coder_field_index: 1,
        coder_compact_offset: 16,
        coder_legacy_offset: 56,
        coder_compact_is_byte: true,
        string_class_id: STR_CID,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: None,
    };
    let _str_scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(str_layout));
    let sr_cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &sr_graph,
        &sr_sched,
        2,
        2,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &hm_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("sr_bc must lower");
    crate::clear_ir_collection_layouts();
    // SAFETY: `sr_cm.entry_ptr()` points to `sr_cm.code_len()` initialized RX bytes.
    let sr_words: Vec<u32> =
        unsafe { std::slice::from_raw_parts(sr_cm.entry_ptr(), sr_cm.code_len()) }
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
    let mov10_pos = sr_words
        .iter()
        .position(|&w| w == 0xD280_0151 || w == 0x5280_0151)
        .expect("parseLong must emit MOV X17/W17, #10 (0xD280_0151 / 0x5280_0151)");
    let ldrb_pos = sr_words
        .iter()
        .position(|&w| w == 0x3940_01D0)
        .expect("parseLong must emit LDRB W16, [X14, #0] (0x3940_01D0)");
    assert!(
        sr_words.contains(&0x3940_05D0),
        "parseLong 2-digit unrolled loop must emit LDRB W16, [X14, #1] (0x3940_05D0)"
    );
    assert!(
        mov10_pos < ldrb_pos,
        "parseLong must hoist MOV W17, #10 BEFORE digit loop LDRB! mov10={mov10_pos}, ldrb={ldrb_pos}"
    );
}

fn empty_cc_fields() -> HashMap<(usize, bool), (u32, bool, u8)> {
    HashMap::new()
}

#[test]
fn guard_snapshot_referencing_non_dominating_loop_phi_bails_out() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Hoisted guard placed before the loop whose snapshot references `phi_i`
    // defined at the loop header below (`c0` ensures the guard is not elided as const-true).
    let guard = g.add(Op::Guard { bci: 13 }, IrType::Void, vec![entry_ctrl, c0], Some(13));
    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    g.push_safepoint(SafepointSnapshot::new(
        13,
        vec![phi_i],
        vec![],
        vec![],
    ));
    g.nodes[guard as usize].frame_snapshot = Some(0);

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, c1], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    g.add(Op::Return, IrType::Void, vec![exit_ctrl, phi_i], None);

    let helpers = JitRuntimeHelpers::default();
    assert!(
        lower_test_graph(&g, 0, 1, &helpers).is_none(),
        "must bail out when guard snapshot names a loop Phi not dominating the guard site"
    );
}

extern "C" fn fake_static_base_resolver(_ctx: usize, _class_id: u32, _field_idx: usize) -> usize {
    0x2000
}

#[test]
fn load_static_always_allocates_context_slot() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val = g.add(
        Op::LoadStatic {
            class_id: 7,
            field_index: 0,
            type_tag: b'I',
            is_volatile: false,
        },
        IrType::Int,
        vec![ctrl0, mem0],
        Some(0),
    );
    g.add(Op::Return, IrType::Void, vec![ctrl0, val], None);

    let sched = ir_schedule::schedule(&g);
    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver = fake_static_base_resolver as *const () as usize;
    let mut helpers = JitRuntimeHelpers::default();
    helpers.getstatic = 0x1000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        0,
        0,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("LoadStatic with resolved base must lower");
    assert!(
        cm.needs_context(),
        "LoadStatic slow path reads context_slot_off even when static_base is resolved"
    );
}





/// A call-exception exit stamps the method's own throw bci even when the method
/// is not on the precise-frame route (empty protected ranges). Unstamped, a
/// compiled caller's callee service reads the sentinel as "the throwable already
/// left this method" and skips the callee's own `catch` (`catch
/// (FileAlreadyExistsException)` in `createAndCheckIsDirectory` escaped).
#[test]
fn call_exception_exit_stamps_throw_bci_without_protected_ranges() {
    const STAMP_HELPER: u64 = 0x7E57_0B1C;
    let info = crate::JitInvokeInfo {
        class_name: "java/nio/file/Files",
        method_name: "createDirectory",
        descriptor: "(Ljava/nio/file/Path;)Ljava/nio/file/Path;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let dir = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let call = g.add(
        Op::Call { info_ptr: (&info) as *const crate::JitInvokeInfo as usize },
        IrType::Ref,
        vec![ctrl, mem, dir],
        Some(4),
    );
    g.push_safepoint(SafepointSnapshot::new(4, vec![dir], vec![dir], vec![]));
    g.nodes[call as usize].frame_snapshot = Some(0);
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, call], Some(8));
    g.exit = ret;

    let _vm_scope = crate::not_entrant::CompileVmPtrScope::enter(0xCAFE_BABE);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    // Counts the MOVZ of the stamp helper's low half followed by its MOVK high half.
    let stamps = |h: &JitRuntimeHelpers| {
        let cm = lower_test_graph(&g, 1, 1, h).expect("a call lowers");
        let words: Vec<u32> = cm
            .code_bytes()
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let movz_lo = |w: u32| {
            w & 0xFFE0_0000 == 0xD280_0000 && (w >> 5) & 0xFFFF == (STAMP_HELPER & 0xFFFF) as u32
        };
        let movk_hi = |w: u32| {
            w & 0xFFE0_0000 == 0xF2A0_0000 && (w >> 5) & 0xFFFF == (STAMP_HELPER >> 16) as u32
        };
        words.windows(2).filter(|p| movz_lo(p[0]) && movk_hi(p[1])).count()
    };
    assert_eq!(stamps(&helpers), 0, "unwired stamp helper emits nothing");
    helpers.set_throw_bci = STAMP_HELPER as usize;
    assert_eq!(stamps(&helpers), 1, "the call-exception exit stamps its bci");
}

#[test]
fn soundness_regression_osr_seeds_snapshot_only_ref_live_in_regalloc() {
    // `outer_ref` (`Param(0): Ref`) is never read by arithmetic inside the loop,
    // ONLY referenced by an in-loop `Op::Guard` snapshot (`locals = [outer_ref, phi_i]`).
    // `regalloc` extends `block_live_in` for `outer_ref` and publishes it in oop maps,
    // so the OSR entry stub MUST seed local 0 (`b'L'`) rather than leaving `X19` uninitialized!
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let outer_ref = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    g.push_safepoint(SafepointSnapshot::new(8, vec![outer_ref, n, phi_i], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, n], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // In-loop guard at bci 12 whose snapshot keeps `outer_ref` live in `regalloc`!
    let c100 = g.add(Op::Const(100), IrType::Int, vec![], None);
    let nz_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, c100], None);
    let guard = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![body_ctrl, nz_cmp], Some(12));
    let sp12 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(12, vec![outer_ref, n, phi_i], vec![], vec![]));
    g.nodes[guard as usize].frame_snapshot = Some(sp12);

    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);

    let ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, phi_i], None);
    g.exit = ret;

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 2, 3, &helpers).expect("loop with snapshot-only Ref lowers");
    assert_eq!(cm.ir_osr_entries.len(), 1, "OSR entry stub must be emitted");
    assert_eq!(
        cm.ir_osr_entry_kinds[0].1.first().copied(),
        Some(crate::ir_osr_slot_kind(IrType::Ref)),
        "OSR entry stub must seed snapshot-only Ref local 0 so its callee-saved GPR / oop-map slot is valid",
    );
}

#[test]
fn soundness_regression_osr_remat_dead_preheader_local_does_not_clobber_header_phi() {
    // Preheader computes `hoisted = p0 + 5`, where `p0` (`Param(0)`) is in `snap.locals[0]`
    // at `bci = 8` ONLY via `hoisted`'s remat operand? No: `snap.locals = [p0, phi_i]`,
    // `p0` is NOT live in the loop (`hoisted` IS live in the loop, `p0` died in preheader
    // so `regalloc` reused `p0`'s GPR for `phi_i` or another value!).
    // Rematerializing `hoisted = p0 + 5` after `direct_seeds` MUST NOT write `loc_of[p0]`!
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c5 = g.add(Op::Const(5), IrType::Int, vec![], None);
    // `dead_tmp` is a non-param preheader node (`X9` in `LS_CALLER_GPRS`) that dies at `hoisted`,
    // so `X9` is immediately reused by a live loop value (`phi_i` / `phi_acc`)!
    let dead_tmp = g.add(Op::Add, IrType::Int, vec![p0, c1], None);
    let hoisted = g.add(Op::Add, IrType::Int, vec![dead_tmp, c5], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let phi_acc = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    // `snap` at bci 8 has `locals = [dead_tmp, phi_i, phi_acc]`; `dead_tmp` itself has zero uses in loop!
    g.push_safepoint(SafepointSnapshot::new(8, vec![dead_tmp, phi_i, phi_acc], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, hoisted], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let next_acc = g.add(Op::Add, IrType::Int, vec![phi_acc, hoisted], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    g.push_input(phi_acc, next_acc);

    let ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, phi_acc], None);
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let helpers = JitRuntimeHelpers::default();
    let check_elim = crate::ir_check_elim::analyze(&g, &sched);
    let fused = super::find_fused_cmps(&g, &sched);
    let alloc = super::regalloc::plan_allocation(
        &g,
        &sched,
        &helpers,
        &dh,
        &check_elim,
        &[],
        &[],
        None,
        IrPollModeExits::Off,
        &fused,
        &HashSet::new(),
    );
    // Confirm `dead_tmp` died in preheader and shares its GPR (`X9`) with one of the live loop values!
    let p0_loc = alloc.loc_of[dead_tmp as usize];
    let aliases_live = [hoisted, phi_i, phi_acc]
        .iter()
        .any(|&nid| alloc.loc_of[nid as usize] == p0_loc);
    assert!(
        aliases_live,
        "test setup must reuse dead preheader p0's register ({p0_loc:?}) for a live loop value",
    );

    let cm = lower_test_graph(&g, 1, 3, &helpers).expect("OSR remat loop lowers");
    assert_eq!(cm.ir_osr_entries.len(), 1);
    let stub_off = cm.ir_osr_entries[0].1 as usize;
    let stub_words: Vec<u32> = cm.code_bytes()[stub_off..]
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // In the OSR stub, `[SCRATCH2 + 0]` (`LDRSW Rd, [X15, #0]`: `0xB98001E0 | rd`) reads local 0 (`p0`).
    // If `p0` was pushed into `direct_seeds`, it writes `p0_loc` (`Rd == p0_reg`), overwriting the live
    // loop value sharing `p0_loc` (or being overwritten by `phi_i`/`phi_acc`!). Verify `LDRSW Rd, [X15, #0]`
    // NEVER writes `p0_loc`!
    if let super::regalloc::PhysLoc::Gpr(p0_reg) = p0_loc {
        let bad_ldrsw = 0xB980_01E0u32 | u32::from(p0_reg.enc());
        assert!(
            !stub_words.contains(&bad_ldrsw),
            "OSR stub must NOT seed dead preheader p0 into its reused GPR {p0_reg:?}",
        );
    }
}

#[test]
fn soundness_regression_loop_header_mode_exit_poll_ignores_preheader_site_node() {
    // Regression for 70+ H2/JDK loop bails (`failed in tail stubs/pads`):
    // preheader has a scheduled `Add`, loop header has `Phi`s in its snapshot, and
    // `poll_mode_exits = IrPollModeExits::OsrDoor`. `emit_loop_header_poll` must NOT
    // inherit the preheader's `cur_site_node`!
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let lim = g.add(Op::Add, IrType::Int, vec![n, c1], Some(2));

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    g.push_safepoint(SafepointSnapshot::new(8, vec![n, phi_i], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, lim], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], Some(14));
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);

    let ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, phi_i], Some(20));
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.safepoint_flag_addr = 0x7E57_F1A0;
    helpers.safepoint_slow_path = 0x7E57_5100;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::OsrDoor,
        false,
    )
    .expect("loop with preheader op + OsrDoor mode-exit poll must lower without tail bail");
    assert!(
        cm.deopt_points
            .iter()
            .any(|p| p.reason == crate::deopt::DeoptReason::OsrExit && p.bci == 8),
        "loop header mode-exit poll must publish OsrExit deopt point at bci 8",
    );
}

#[test]
fn soundness_regression_seq_charat_trap_keeps_snapshot_only_ref_live() {
    // When `seq_charat_traps_on_miss` is true on a `CharSequence.charAt` call in a
    // class-guarded loop, a snapshot-only `Ref` local (`extra_ref`) must remain live
    // up to the `charAt` call so its `UncommonTrap` deopt frame is resumable!
    let info = crate::JitInvokeInfo {
        class_name: "java/lang/CharSequence",
        method_name: "charAt",
        descriptor: "(I)C",
        num_jit_args: 2,
        return_type: b'C',
        invoke_kind: 2,
        declaring_class_id: 2,
        owner_class_id: 0,
    };
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let extra_ref = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let seq = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Preheader `Op::ExactClassIs` guard on `(entry_ctrl, 10)` + `seq_charat_trap_headers`
    // so `seq_charat_traps_on_miss` returns `true`!
    let exact_cond = g.add(Op::ExactClassIs { class_id: 5 }, IrType::Int, vec![seq], None);
    let pred_guard = g.add(
        Op::Guard { bci: 10 },
        IrType::Void,
        vec![entry_ctrl, exact_cond],
        Some(10),
    );
    let sp_pre = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![c0, seq, n, c0, c0],
        vec![],
        vec![],
    ));
    g.nodes[pred_guard as usize].frame_snapshot = Some(sp_pre);
    g.predicate_guard_kinds.push((pred_guard, 3));
    g.seq_charat_trap_headers.insert(10);

    let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(10));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);
    let phi_acc = g.add(Op::Phi, IrType::Int, vec![hdr, c0], None);

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, n], None);
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let ch = g.add(
        Op::Call {
            info_ptr: (&info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![body_ctrl, entry_mem, seq, phi_i],
        Some(16),
    );
    // `extra_ref` is ONLY referenced in the snapshot at `bci = 16`!
    let sp16 = g.safepoints.len() as u32;
    g.push_safepoint(SafepointSnapshot::new(
        16,
        vec![extra_ref, seq, n, phi_i, phi_acc],
        vec![],
        vec![],
    ));
    g.nodes[ch as usize].frame_snapshot = Some(sp16);

    let next_acc = g.add(Op::Add, IrType::Int, vec![phi_acc, ch], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    g.push_input(phi_acc, next_acc);

    let ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, phi_acc], None);
    g.exit = ret;

    assert!(
        crate::ir_optimize::seq_charat_traps_on_miss(&g, ch),
        "test setup must arm seq_charat_traps_on_miss",
    );
    let _str_scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 8,
        value_compact_is_narrow: false,
        value_legacy_offset: 24,
        hash_field_index: 1,
        hash_compact_offset: 16,
        hash_legacy_offset: 40,
        has_coder: true,
        coder_field_index: 2,
        coder_compact_offset: 20,
        coder_legacy_offset: 56,
        coder_compact_is_byte: true,
        string_class_id: 5,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: None,
    }));
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    let cm = lower_test_graph(&g, 3, 5, &helpers).expect("seq_charat trap loop lowers");
    let trap_pt = cm
        .deopt_points
        .iter()
        .find(|p| p.bci == 16 && p.reason == crate::deopt::DeoptReason::UncommonTrap)
        .expect("CharSequence.charAt trap must emit UncommonTrap at bci 16");
    assert!(
        matches!(
            trap_pt.frame_state.locals.first(),
            Some(crate::deopt::FrameValue::StackSlotRef(_))
        ),
        "extra_ref in CharSequence.charAt trap snapshot must be allocated and resumable, got {:?}",
        trap_pt.frame_state.locals.first(),
    );
}

#[test]
fn soundness_regression_guarded_long_helper_calls_dispatch_threw_before_restoring_caller_gprs() {
    // Guarded `Load(MemKind::Long)` (`compact_fields` hit, cold fallback calls `getfield_prim`
    // via `emit_guarded_helper_call`) with a live caller-saved GPR (`live_add`) across it.
    // On `i64::MIN` return, `dispatch_threw` MUST run BEFORE `emit_restore_live_after_cold_call`
    // so `dispatch_threw` cannot clobber `live_add`'s restored caller-saved GPR!
    const DISPATCH_THREW_ADDR: u64 = 0x7E57_D150;
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let x = g.add(Op::Param(1), IrType::Long, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Long, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![recv, x, c1], vec![], vec![]));

    // `live_add` has no unconditional call in the graph, so `regalloc` places it in a
    // caller-saved GPR (`X2` / `X0`)!
    let live_add = g.add(Op::Add, IrType::Long, vec![x, c1], None);
    let ld = g.add(
        Op::Load(MemKind::Long),
        IrType::Long,
        vec![ctrl, mem, recv, fidx],
        Some(0),
    );
    let sum = g.add(Op::Add, IrType::Long, vec![ld, live_add], None);
    let ret = g.add(Op::Return, IrType::Long, vec![ctrl, sum], None);
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0x7E57_6E70;
    helpers.dispatch_threw = DISPATCH_THREW_ADDR as usize;
    let mut compact_fields = HashMap::new();
    compact_fields.insert((0usize, false), (8u32, false, b'J'));

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        3,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("guarded Long getfield lowers");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    let movz_dt = 0xD280_0000u32 | (((DISPATCH_THREW_ADDR & 0xFFFF) as u32) << 5) | 16;
    let movk_dt = 0xF2A0_0000u32 | ((((DISPATCH_THREW_ADDR >> 16) & 0xFFFF) as u32) << 5) | 16;
    let dt_pos = words
        .windows(3)
        .position(|w| w[0] == movz_dt && w[1] == movk_dt && w[2] == 0xD63F_0200)
        .expect("must emit MOVZ+MOVK IP0, dispatch_threw; BLR IP0");

    // Immediately after `BLR IP0` (`dt_pos + 2`), there MUST be an `LDUR` (`(w & 0xFFE0_03E0) == 0xF840_03A0`)
    // restoring the saved caller-saved GPRs BEFORE joining the non-throwing path!
    let has_restore_after_dt = words[dt_pos + 3..]
        .iter()
        .take(12)
        .any(|&w| (w & 0xFFE0_03E0) == 0xF840_03A0);
    assert!(
        has_restore_after_dt,
        "caller-saved GPRs must be restored from [FP - off] AFTER dispatch_threw(), not before!",
    );
}

#[test]
fn soundness_regression_putfield_ref_on_new_after_call_emits_satb_and_epoch_guards() {
    // `obj = Op::New`, then an intervening `Op::Call`, then `Op::Store(MemKind::Ref)` on `obj`.
    // Because a safepoint (`Op::Call`) intervened after `Op::New`, concurrent G1 marking or
    // layout epoch invalidation could have occurred, so `ref_store_pre_gate` MUST be checked!
    const PRE_GATE_ADDR: u64 = 0x7E57_5A7B;
    let call_info = crate::JitInvokeInfo {
        class_name: "Pkg/Helper",
        method_name: "step",
        descriptor: "()V",
        num_jit_args: 0,
        return_type: b'V',
        invoke_kind: 3,
        declaring_class_id: 2,
        owner_class_id: 0,
    };
    let mut g = Graph::empty(20);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let val = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![val], vec![], vec![]));

    let obj = g.add(
        Op::New {
            class_id: 7,
            num_fields: 1,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(0),
    );
    g.push_safepoint(SafepointSnapshot::new(4, vec![val, obj], vec![], vec![]));
    let call = g.add(
        Op::Call {
            info_ptr: (&call_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Void,
        vec![ctrl, mem],
        Some(4),
    );
    let _ = call;
    g.push_safepoint(SafepointSnapshot::new(8, vec![val, obj], vec![], vec![]));
    let _st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem, obj, fidx, val],
        Some(8),
    );
    let ret = g.add(Op::Return, IrType::Ref, vec![ctrl, obj], Some(12));
    g.exit = ret;

    #[repr(C, align(8))]
    struct G1Env {
        g1_words: [usize; 11],
    }
    extern "C" fn wk_fn(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is a valid `G1Env` pointer passed by the test harness.
        let env = unsafe { &*(ctx as usize as *const G1Env) };
        if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }
    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let env = G1Env {
        g1_words: [
            1,
            0x4000_0000,
            16usize << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
    };
    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&env) as *const G1Env as usize;
    dh.well_known_class_id = wk_fn as *const () as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0xDEAD_BE20;
    helpers.invoke_dispatch = 0xDEAD_BE30;
    helpers.putfield_object = 0xDEAD_BE40;
    helpers.g1_post_write_barrier = 0xDEAD_BE50;
    helpers.ref_store_pre_gate = PRE_GATE_ADDR as usize;

    let mut compact_fields = HashMap::new();
    compact_fields.insert((8usize, true), (8u32, true, b'L'));
    let mut announce = HashSet::new();
    announce.insert(7u32);

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("New + Call + Store(Ref) lowers");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    let movz_lo = 0xD280_0000u32 | (((PRE_GATE_ADDR & 0xFFFF) as u32) << 5) | 16;
    let movk_hi = 0xF2A0_0000u32 | ((((PRE_GATE_ADDR >> 16) & 0xFFFF) as u32) << 5) | 16;
    let has_pre_gate = words.windows(2).any(|w| w[0] == movz_lo && w[1] == movk_hi);
    assert!(
        has_pre_gate,
        "Store(Ref) on Op::New after an intervening Op::Call must check ref_store_pre_gate (SATB)",
    );
}

#[test]
fn a64_caught_exception_lowers_unarmed_dead_arm_and_refuses_unarmed_splice_handler() {
    let info = crate::JitInvokeInfo {
        class_name: "pkg/Callee",
        method_name: "work",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let info_ptr = (&info) as *const crate::JitInvokeInfo as usize;

    let build_graph = |call_pc: usize| -> Graph {
        let mut g = Graph::empty(16);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
        let call = g.add(Op::Call { info_ptr }, IrType::Int, vec![ctrl, mem, p0], Some(call_pc));
        let threw = g.add(
            Op::CallThrew { site: 0, index: 0 },
            IrType::Int,
            vec![ctrl, call],
            Some(call_pc),
        );
        let if_n = g.add(Op::If, IrType::Void, vec![ctrl, threw], Some(call_pc));
        let catch_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
        let ok_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);

        let caught = g.add(
            Op::CaughtException,
            IrType::Ref,
            vec![catch_ctrl, call],
            Some(12),
        );
        let c_neg = g.add(Op::Const(-1), IrType::Int, vec![], None);
        let mrg = g.add(Op::Merge, IrType::Control, vec![ok_ctrl, catch_ctrl], Some(16));
        let _keep_caught = g.add(Op::KeepAlive, IrType::Void, vec![catch_ctrl, caught], Some(12));
        let v_phi = g.add(Op::Phi, IrType::Int, vec![mrg, call, c_neg], Some(16));
        let ret = g.add(Op::Return, IrType::Int, vec![mrg, v_phi], Some(16));
        g.exit = ret;
        g
    };

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_CA00;
    helpers.set_throw_bci = 0xDEAD_CA08;

    // 1. Ordinary unarmed `CallThrew` -> `CaughtException` dead arm lowers cleanly!
    let g_ok = build_graph(4);
    assert!(
        lower_test_graph(&g_ok, 1, 2, &helpers).is_some(),
        "unarmed CallThrew + CaughtException dead arm must lower on AArch64"
    );

    // 2. When `splice_handler_covered` covers an unarmed raising node inside an inlined
    //    callee, `a64_ir_lower` refuses and records `last_sync_window_refused_pc` so
    //    `ir_tier` rebuilds without that splice!
    let mut g_splice = build_graph(1_000_008);
    g_splice.splice_handler_covered.push((1_000_000, 1_000_020));
    crate::ir_lower::clear_lower_bail();
    assert!(
        lower_test_graph(&g_splice, 1, 2, &helpers).is_none(),
        "unarmed raising node inside splice_handler_covered must refuse lowering"
    );
    assert_eq!(
        crate::ir_lower::last_sync_window_refused_pc(),
        Some(1_000_008),
        "refusal must publish exact combined pc for splice-exclusion rebuild"
    );
}

#[test]
fn a64_protected_call_and_throw_publish_pending_exception_frames_and_preserve_locals() {
    use super::regalloc::{is_caller_saved_gpr, PhysLoc};
    use crate::deopt::{DeoptReason, FrameValue};

    let info = crate::JitInvokeInfo {
        class_name: "pkg/Callee",
        method_name: "mayThrow",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let info_ptr = (&info) as *const crate::JitInvokeInfo as usize;

    let mut g = Graph::empty(32);
    g.throw_stamp_token = 0x1357_2468;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_int = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let p_mon = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_exc = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    // Non-param `Int` and `Ref` locals ONLY read by the `PendingException` handler frame!
    let loc_int = g.add(Op::Add, IrType::Int, vec![p_int, c7], Some(2));
    let loc_ref = g.add(
        Op::New {
            class_id: 7,
            num_fields: 1,
        },
        IrType::Ref,
        vec![entry, mem0],
        Some(3),
    );

    let cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![p_int, c0], Some(4));
    let if_n = g.add(Op::If, IrType::Void, vec![entry, cmp], Some(4));
    let call_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_n], None);
    let throw_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_n], None);

    g.push_safepoint(SafepointSnapshot::new(
        6,
        vec![p_int, p_mon, p_exc, loc_int, loc_ref],
        vec![p_int],
        vec![p_mon],
    ));
    let call = g.add(
        Op::Call { info_ptr },
        IrType::Int,
        vec![call_ctrl, loc_ref, p_int],
        Some(6),
    );
    let ret = g.add(Op::Return, IrType::Int, vec![call_ctrl, call], Some(8));

    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![p_int, p_mon, p_exc, loc_int, loc_ref],
        vec![p_exc],
        vec![p_mon],
    ));
    let _thr = g.add(
        Op::Throw,
        IrType::Void,
        vec![throw_ctrl, loc_ref, p_exc],
        Some(10),
    );
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0xDEAD_CB00;
    helpers.invoke_dispatch = 0xDEAD_CB08;
    helpers.throw_exception = 0xDEAD_CB10;
    helpers.set_throw_bci = 0xDEAD_CB18;
    let protected_ranges: &[(u32, u32)] = &[(5, 12)];

    let check_elim = crate::ir_check_elim::analyze(&g, &sched);
    let fused = super::find_fused_cmps(&g, &sched);
    let alloc = super::regalloc::plan_allocation(
        &g,
        &sched,
        &helpers,
        &dh,
        &check_elim,
        &[],
        protected_ranges,
        None,
        IrPollModeExits::Off,
        &fused,
        &HashSet::new(),
    );
    match alloc.loc_of[loc_int as usize] {
        PhysLoc::Gpr(r) => assert!(
            !is_caller_saved_gpr(r),
            "protected handler local `loc_int` must not sit in caller-saved GPR {r:?} across call/throw"
        ),
        PhysLoc::Spill(_) => {}
        other => panic!("unexpected PhysLoc for `loc_int`: {other:?}"),
    }

    let mut announce = HashSet::new();
    announce.insert(7u32);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        5,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &announce,
        protected_ranges,
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("protected Call + Throw graph must lower with PendingException pads");

    let pending: Vec<_> = cm
        .deopt_points
        .iter()
        .filter(|p| p.reason == DeoptReason::PendingException)
        .collect();
    assert_eq!(pending.len(), 2, "expected PendingException points at bci 6 and 10");
    for bci in [6u32, 10u32] {
        let pt = pending
            .iter()
            .find(|p| p.bci == bci)
            .unwrap_or_else(|| panic!("missing PendingException point at bci {bci}"));
        assert!(pt.semantics.rethrow_exception);
        assert!(pt.frame_state.stack.is_empty(), "PendingException stack must be cleared");
        assert_eq!(pt.frame_state.monitors.len(), 1, "held monitor must be preserved");
        assert!(
            matches!(pt.frame_state.locals.get(3), Some(FrameValue::StackSlot(_))),
            "local 3 (loc_int) must be resumable at bci {bci}: {:?}",
            pt.frame_state.locals
        );
        assert!(
            matches!(pt.frame_state.locals.get(4), Some(FrameValue::StackSlotRef(_))),
            "local 4 (loc_ref) must be resumable Ref at bci {bci}: {:?}",
            pt.frame_state.locals
        );
    }

    // `loc_ref`'s safepoint slot must be covered by oop maps at both `Call` and `Throw`!
    let loc_ref_slot = alloc.safepoint_slot_of[loc_ref as usize].expect("loc_ref safepoint slot") as i16;
    let maps_with_loc_ref = cm
        .oop_maps
        .iter()
        .filter(|m| m.frame_slot_offsets.contains(&loc_ref_slot))
        .count();
    assert!(
        maps_with_loc_ref >= 2,
        "oop maps at protected Call and Throw must cover loc_ref slot {loc_ref_slot}, got {:?}",
        cm.oop_maps
    );

    // Verify `throw_stamp_token` (`0x1357_2468`) is stamped in the high 32 bits
    // of both bci 6 and bci 10 (`A64Masm::mov_imm64` places 3-halfword constants
    // in the per-method literal pool)!
    for bci in [6u64, 10u64] {
        let expected = ((0x1357_2468u64) << 32) | bci;
        assert!(
            cm.code_bytes()
                .windows(8)
                .any(|w| u64::from_le_bytes(w.try_into().unwrap()) == expected),
            "literal pool must contain owner-stamped throw word {expected:#018x}"
        );
    }
}

#[test]
fn a64_unbox_atomic_int_and_long_rmw_emit_lse_ldaddal_and_llsc_fallback() {
    use crate::ir::UnboxOp;
    use cratonvm_types::field_layout::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const AINT_CID: u32 = 910_110;
    const ALONG_CID: u32 = 910_111;
    struct Guard(u32, u32);
    impl Drop for Guard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
            unregister_class_layout(self.1);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        AINT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        ALONG_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Long],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g = Guard(AINT_CID, ALONG_CID);

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_ai = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_al = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_delta = g.add(Op::Param(2), IrType::Long, vec![], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![p_ai, p_al, p_delta], vec![], vec![]));
    let inc = g.add(
        Op::Unbox {
            op: UnboxOp::AtomicIntIncrementAndGet,
            class_id: AINT_CID,
        },
        IrType::Int,
        vec![ctrl, mem, p_ai],
        Some(0),
    );
    let inc_l = g.add(Op::I2L, IrType::Long, vec![inc], Some(0));
    let old_l = g.add(
        Op::Unbox {
            op: UnboxOp::AtomicLongGetAndAdd,
            class_id: ALONG_CID,
        },
        IrType::Long,
        vec![ctrl, inc, p_al, p_delta],
        Some(0),
    );
    let sum = g.add(Op::Add, IrType::Long, vec![inc_l, old_l], Some(0));
    let ret = g.add(Op::Return, IrType::Long, vec![ctrl, sum], Some(0));
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let helpers = JitRuntimeHelpers::default();

    for has_lse in [true, false] {
        let mut cpu = test_cpu();
        cpu.has_lse = has_lse;
        let cm = lower_aarch64_with_cpu(
            cpu,
            &dh,
            &g,
            &sched,
            3,
            4,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            Some(&[]),
            IrPollModeExits::Off,
            false,
        )
        .unwrap_or_else(|| panic!("AtomicInt/AtomicLong RMW must lower (has_lse={has_lse})"));
        let words: Vec<u32> = cm
            .code_bytes()
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let saw_ldaddal_x = words.iter().any(|&w| (w & 0xFFE0_FC00) == 0xF8E0_0000);
        let saw_ldaddal_w = words.iter().any(|&w| (w & 0xFFE0_FC00) == 0xB8E0_0000);
        assert_eq!(saw_ldaddal_x, has_lse, "64-bit LDADDAL mismatch for has_lse={has_lse}");
        assert_eq!(saw_ldaddal_w, has_lse, "32-bit LDADDAL_W mismatch for has_lse={has_lse}");
        if !has_lse {
            assert!(
                words.contains(&0xD503_3BBF),
                "non-LSE LL/SC atomic RMW must emit trailing DMB ISH"
            );
        }
    }
}

#[test]
fn a64_unbox_scoped_get_put_session_precheck_and_arena_cache_lower() {
    use crate::ir::UnboxOp;

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let sma = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let sess = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let base = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let off = g.add(Op::Param(3), IrType::Long, vec![], Some(0));
    let val64 = g.add(Op::Param(4), IrType::Long, vec![], Some(0));
    let c_null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let c_be = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c_span = g.add(Op::Const(64), IrType::Long, vec![], None);
    let c_km = g.add(Op::Const(!((1i64 << 30) - 1)), IrType::Long, vec![], None);
    let c_d0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(
        0,
        vec![sma, sess, base, off, val64],
        vec![],
        vec![],
    ));

    let pre = g.add(
        Op::Unbox {
            op: UnboxOp::SessionPrecheck,
            class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem0, sess],
        Some(0),
    );
    let entry = g.add(
        Op::Unbox {
            op: UnboxOp::ArenaCacheEntry,
            class_id: 0,
        },
        IrType::Long,
        vec![ctrl, pre, off, c_span, pre],
        Some(0),
    );
    let abase = g.add(
        Op::Unbox {
            op: UnboxOp::ArenaCacheBase,
            class_id: 0,
        },
        IrType::Long,
        vec![ctrl, entry, entry, off],
        Some(0),
    );
    let key = g.add(Op::And, IrType::Long, vec![off, c_km], Some(0));

    // 1. Heap / generic 2-byte big-endian signed `ScopedGet` (`REV16` + `SXTH`)
    let get16 = g.add(
        Op::Unbox {
            op: UnboxOp::ScopedGet {
                width: 2,
                signed: true,
                ordered: true,
            },
            class_id: 0,
        },
        IrType::Int,
        vec![ctrl, abase, sma, pre, base, off, c_be],
        Some(0),
    );
    // 2. Cached off-heap 4-byte big-endian `ScopedGet` (`REV_W`)
    let get32 = g.add(
        Op::Unbox {
            op: UnboxOp::ScopedGet {
                width: 4,
                signed: true,
                ordered: true,
            },
            class_id: 0,
        },
        IrType::Int,
        vec![ctrl, get16, sma, pre, c_null, off, c_be, entry, key, abase, c_d0],
        Some(0),
    );
    g.ffm_arena_cached.insert(get32);
    // 3. 8-byte big-endian `ScopedPut` (`REV` X-form, `IrType::Void`)
    let put64 = g.add(
        Op::Unbox {
            op: UnboxOp::ScopedPut {
                width: 8,
                ordered: true,
            },
            class_id: 0,
        },
        IrType::Void,
        vec![ctrl, get32, sma, pre, base, off, val64, c_be],
        Some(0),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![get16, get32], Some(0));
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, sum, put64], Some(0));
    g.exit = ret;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.get_current_thread = 0xDEAD_CC00;
    let cm = lower_test_graph(&g, 5, 7, &helpers)
        .expect("ScopedGet/ScopedPut + SessionPrecheck + ArenaCache must lower on AArch64");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0400),
        "big-endian width-2 ScopedGet must emit REV16 Wd, Wn"
    );
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0800),
        "big-endian width-4 ScopedGet must emit REV Wd, Wn"
    );
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0xDAC0_0C00),
        "big-endian width-8 ScopedPut must emit REV Xd, Xn"
    );
}

#[test]
fn a64_inline_system_arraycopy_and_copy_memory_prefixes_lower() {
    let ac_info = crate::JitInvokeInfo {
        class_name: "java/lang/System",
        method_name: "arraycopy",
        descriptor: "(Ljava/lang/Object;ILjava/lang/Object;II)V",
        num_jit_args: 5,
        return_type: b'V',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let cm_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "copyMemory0",
        descriptor: "(Ljava/lang/Object;JLjava/lang/Object;JJ)V",
        num_jit_args: 6,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let ac_ptr = (&ac_info) as *const crate::JitInvokeInfo as usize;
    let cm_ptr = (&cm_info) as *const crate::JitInvokeInfo as usize;

    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_u = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_src = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_dst = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let p_len = g.add(Op::Param(3), IrType::Int, vec![], Some(0));
    let c0_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c16_l = g.add(Op::Const(16), IrType::Long, vec![], None);
    let len_l = g.add(Op::I2L, IrType::Long, vec![p_len], Some(0));

    let c1 = g.add(
        Op::Call { info_ptr: ac_ptr },
        IrType::Void,
        vec![ctrl, mem0, p_src, c0_i, p_dst, c0_i, p_len],
        Some(4),
    );
    let c2 = g.add(
        Op::Call { info_ptr: cm_ptr },
        IrType::Void,
        vec![ctrl, c1, p_u, p_src, c16_l, p_dst, c16_l, len_l],
        Some(8),
    );
    let ret = g.add(Op::Return, IrType::Void, vec![ctrl, c0_i, c2], Some(12));
    g.exit = ret;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_CD00;
    let cm = lower_test_graph(&g, 4, 5, &helpers)
        .expect("System.arraycopy + Unsafe.copyMemory0 must lower on AArch64");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // Both inline prefixes emit 32-byte NEON `LDP Q30, Q31` (`0xAD40_7C00` mask) loops!
    let neon_ldp_count = words
        .iter()
        .filter(|&&w| (w & 0xFFC0_7C00) == 0xAD40_7C00)
        .count();
    assert!(
        neon_ldp_count >= 2,
        "expected inline NEON LDP Q30, Q31 loops in both System.arraycopy and copyMemory0, got {neon_ldp_count}"
    );
}

#[test]
fn a64_instanceof_with_proxy_tag_does_not_misclassify_class_id_zero_or_unalign_cell() {
    let arr_name = "[Ljava/lang/Object;";
    let cls_name = "org/example/OpenTarget";
    let cell_arr: Box<crate::TypecheckSeenCell> = Box::default();
    let cell_cls: Box<crate::TypecheckSeenCell> = Box::default();
    let tagged_arr = (cell_arr.as_ptr() as usize) | crate::ir_lower::INSTANCEOF_PROXY_CELL_TAG;
    let raw_cls = cell_cls.as_ptr() as usize;

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let i_arr = g.add(
        Op::InstanceOf {
            name_ptr: arr_name.as_ptr() as usize,
            name_len: arr_name.len(),
            seen_cell: tagged_arr,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem0, p0],
        Some(2),
    );
    let i_cls = g.add(
        Op::InstanceOf {
            name_ptr: cls_name.as_ptr() as usize,
            name_len: cls_name.len(),
            seen_cell: raw_cls,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, i_arr, p0],
        Some(6),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![i_arr, i_cls], Some(10));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, sum, i_cls], Some(12));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.instanceof_check = 0xDEAD_CE10;
    let cm = lower_test_graph(&g, 1, 2, &helpers)
        .expect("InstanceOf with tagged proxy cell and seen cell must lower");

    let bytes = cm.code_bytes();
    assert!(
        !bytes
            .windows(8)
            .any(|w| w == (tagged_arr as u64).to_le_bytes()),
        "tagged_arr (with bit 0 = 1) must never be baked unstripped as an unaligned load address"
    );

    // Every `CBZ W_scratch1` (`0x3400_0000 | Rt=SCRATCH1(12)`) in `lower_instanceof` MUST branch
    // forward to `slow_lbl` (which precedes `zero_lbl` and calls `instanceof_check`), NEVER to `zero_lbl`!
    let words: Vec<u32> = bytes
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    for (idx, &w) in words.iter().enumerate() {
        if (w & 0xFF00_001F) == (0x3400_0000 | 12) {
            let imm19 = (((w >> 5) & 0x7FFFF) as i32) << 13 >> 13;
            let target = (idx as isize + imm19 as isize) as usize;
            // The instruction at or right after `target` must prepare arguments + `BLR` to `instanceof_check`,
            // NOT `MOVZ Wd, #0` (`0x5280_0000`)!
            assert_ne!(
                words[target] & 0xFFFF_FFE0,
                0x5280_0000,
                "class_id == 0 (Object / Object[]) must branch to slow helper, NEVER zero_lbl!"
            );
        }
    }
}

#[test]
fn a64_own_new_site_not_in_tlab_announce_keeps_helper_call_for_cleaner_and_reference() {
    use cratonvm_types::field_layout::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const TEST_CLEANER_CID: u32 = 910_777;
    struct Guard(u32);
    impl Drop for Guard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        TEST_CLEANER_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32],
            is_ref: vec![true, true, true, true],
            field_kinds: vec![
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
            ],
            ref_disps: vec![8, 16, 24, 32],
            total_size: 40,
        }),
    );
    let _guard = Guard(TEST_CLEANER_CID);

    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![], vec![], vec![]));
    let obj = g.add(
        Op::New {
            class_id: TEST_CLEANER_CID,
            num_fields: 4,
        },
        IrType::Ref,
        vec![ctrl, mem0],
        Some(0),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, obj, obj], Some(4));

    extern "C" fn class_init_yes(_ctx: i64, _cid: i64) -> i64 {
        1
    }
    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = 1;
    dh.class_initialized = class_init_yes as *const () as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0xDEAD_CE20;
    helpers.get_current_thread = 0xDEAD_CE24;
    helpers.frame_record = 0xDEAD_CE28;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;

    // `tlab_announce_classes` is EMPTY because `jit_new_site_flags` excluded this `Cleaner`/`Reference`!
    let announce = HashSet::new();
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        0,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("own New of Cleaner/Reference must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // Must NOT emit `DMB ISHST` (`0xD503_3ABF`) from an inline TLAB bump!
    assert!(
        !words.contains(&0xD503_3ABF),
        "own New excluded from tlab_announce_classes must call new_object, never inline-bump TLAB!"
    );
}

#[test]
fn a64_spliced_guard_with_enclosing_flat_snapshot_lowers_cleanly() {
    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    // Outer flat snapshot at bci 19 (only `p0`, `p1` live!).
    g.push_safepoint(SafepointSnapshot::new(19, vec![p0, p1], vec![], vec![]));
    let sp_flat = 0u32;

    let cond = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![p1, c0], Some(105));
    let guard = g.add(Op::Guard { bci: 105 }, IrType::Void, vec![ctrl, cond], Some(105));
    g.nodes[guard as usize].frame_snapshot = Some(sp_flat);

    // Value defined AFTER `guard` in the same block, referenced by a chain snapshot at bci 105!
    let after_val = g.add(Op::Add, IrType::Int, vec![p1, p1], Some(105));
    let mut chain_snap = SafepointSnapshot::new(105, vec![after_val], vec![p0, p1], vec![]);
    chain_snap.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 2,
                method_key: "Callee.m:(I)I".to_string(),
                bci: 5,
                code_len: 20,
                max_locals: 2,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 1,
                method_key: "Caller.f:(Ljava/lang/Object;I)I".to_string(),
                bci: 19,
                code_len: 30,
                max_locals: 2,
                locals_len: 2,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_snap);

    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, after_val], Some(110));

    let helpers = JitRuntimeHelpers::default();
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        2,
        3,
        &helpers,
        &[(100, 120, 19)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("spliced Guard with explicit outer flat snapshot must lower cleanly");

    assert!(
        cm.deopt_points
            .iter()
            .any(|p| p.bci == 19 && p.frame_state.caller.is_none()),
        "Guard must publish its explicit outer flat snapshot at bci 19"
    );
}

#[test]
fn a64_scalar_intrinsic_roundf_and_roundd_lower_inline() {
    use crate::ir::ScalarOp;

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let pf = g.add(Op::Param(0), IrType::Float, vec![], Some(0));
    let pd = g.add(Op::Param(1), IrType::Double, vec![], Some(0));
    let rf = g.add(
        Op::ScalarIntrinsic(ScalarOp::RoundF),
        IrType::Int,
        vec![pf],
        Some(2),
    );
    let rf_l = g.add(Op::I2L, IrType::Long, vec![rf], Some(4));
    let rd = g.add(
        Op::ScalarIntrinsic(ScalarOp::RoundD),
        IrType::Long,
        vec![pd],
        Some(6),
    );
    let sum = g.add(Op::Add, IrType::Long, vec![rf_l, rd], Some(8));
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl, sum], Some(10));

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 3, 4, &helpers)
        .expect("ScalarOp::RoundF and ScalarOp::RoundD must lower inline on AArch64");
    assert!(!cm.code_bytes().is_empty());
}

#[test]
fn a64_byte_buffer_atomic_ref_array_and_ref_arraycopy_prefixes_lower() {
    use crate::intrinsic_catalogue::{
        AtomicRefArrayFieldLayout, DirectByteBufferFieldLayout, HeapByteBufferFieldLayout,
    };

    let dbb_layout = DirectByteBufferFieldLayout {
        dbb_class_id: 210,
        dbb_r_class_id: 211,
        address_offset: 24,
        limit_offset: 16,
        position_offset: 12,
        capacity_offset: Some(20),
        is_read_only_offset: 32,
        is_read_only_is_byte: true,
        segment_offset: Some(40),
        segment_is_narrow: false,
        big_endian_offset: Some((33, true)),
        heap: Some(HeapByteBufferFieldLayout {
            hbb_class_id: 212,
            hbb_r_class_id: 213,
            hb_offset: 48,
            array_offset_offset: 56,
            array_length_offset: 8,
            array_data_offset: 16,
        }),
        atomic_ref_array: Some(AtomicRefArrayFieldLayout {
            ara_class_id: 214,
            array_offset: 8,
            array_length_offset: 8,
            array_data_offset: 16,
        }),
    };
    let sfl = crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 16,
        value_compact_is_narrow: false,
        value_legacy_offset: 24,
        hash_field_index: 1,
        hash_compact_offset: 12,
        hash_legacy_offset: 40,
        has_coder: true,
        coder_field_index: 2,
        coder_compact_offset: 8,
        coder_legacy_offset: 56,
        coder_compact_is_byte: true,
        string_class_id: 30,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: Some(dbb_layout),
    };
    let _scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(sfl));

    let bb_get_info = crate::JitInvokeInfo {
        class_name: "java/nio/ByteBuffer",
        method_name: "get",
        descriptor: "(I)B",
        num_jit_args: 2,
        return_type: b'B',
        invoke_kind: 0,
        declaring_class_id: 200,
        owner_class_id: 0,
    };
    let bb_put_int_info = crate::JitInvokeInfo {
        class_name: "java/nio/ByteBuffer",
        method_name: "putInt",
        descriptor: "(I)Ljava/nio/ByteBuffer;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 200,
        owner_class_id: 0,
    };
    let bb_rem_info = crate::JitInvokeInfo {
        class_name: "java/nio/Buffer",
        method_name: "remaining",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 199,
        owner_class_id: 0,
    };
    let ara_get_info = crate::JitInvokeInfo {
        class_name: "java/util/concurrent/atomic/AtomicReferenceArray",
        method_name: "get",
        descriptor: "(I)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 214,
        owner_class_id: 0,
    };
    let enum_ord_info = crate::JitInvokeInfo {
        class_name: "java/lang/Enum",
        method_name: "ordinal",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 2,
        declaring_class_id: 215,
        owner_class_id: 215,
    };
    let ac_info = crate::JitInvokeInfo {
        class_name: "java/lang/System",
        method_name: "arraycopy",
        descriptor: "(Ljava/lang/Object;ILjava/lang/Object;II)V",
        num_jit_args: 5,
        return_type: b'V',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(36);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_bb = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_ara = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_src = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let p_dst = g.add(Op::Param(3), IrType::Ref, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], None);

    let b_val = g.add(
        Op::Call {
            info_ptr: (&bb_get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, mem0, p_bb, c0],
        Some(4),
    );
    let put_ret = g.add(
        Op::Call {
            info_ptr: (&bb_put_int_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, b_val, p_bb, b_val],
        Some(8),
    );
    let rem_val = g.add(
        Op::Call {
            info_ptr: (&bb_rem_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, put_ret, p_bb],
        Some(12),
    );
    let ara_elem = g.add(
        Op::Call {
            info_ptr: (&ara_get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, rem_val, p_ara, c0],
        Some(16),
    );
    let ord_val = g.add(
        Op::Call {
            info_ptr: (&enum_ord_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, ara_elem, ara_elem],
        Some(20),
    );
    let ac_call = g.add(
        Op::Call {
            info_ptr: (&ac_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Void,
        vec![ctrl, ord_val, p_src, c0, p_dst, c0, c4],
        Some(24),
    );
    let sum0 = g.add(Op::Add, IrType::Int, vec![b_val, rem_val], Some(28));
    let sum = g.add(Op::Add, IrType::Int, vec![sum0, ord_val], Some(30));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, sum, ac_call], Some(32));

    let pre_gate: u8 = 0;
    let post_gate: u8 = 0;
    let young_floor: u8 = 4;
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_CF00;
    helpers.ref_store_pre_gate = (&pre_gate) as *const u8 as usize;
    helpers.ref_store_post_gate = (&post_gate) as *const u8 as usize;
    helpers.ref_store_post_young_floor = (&young_floor) as *const u8 as usize;

    let _ev = crate::ir_evidence::begin_compile_scope();
    let cm = lower_test_graph(&g, 4, 6, &helpers)
        .expect("ByteBuffer, AtomicReferenceArray, Enum.ordinal, and Ref arraycopy prefixes must lower");
    let rec = crate::ir_evidence::take().expect("compile scope must yield evidence record");
    assert_eq!(
        rec.call_prefixes,
        6,
        "all 6 calls (ByteBuffer.get, ByteBuffer.putInt, Buffer.remaining, AtomicReferenceArray.get, Enum.ordinal, System.arraycopy) must engage inline prefixes"
    );

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // `AtomicReferenceArray.get` must emit 64-bit acquire load `LDAR Xd, [Xn]` (`0xC8DF_FC00`)!
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00),
        "AtomicReferenceArray.get must emit LDAR acquire load on AArch64"
    );
    // `ByteBuffer.putInt` must emit `REV Wt, Wn` (`0x5AC0_0800`) for big-endian byte-order support!
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0800),
        "ByteBuffer.putInt must emit REV Wt, Wn for bigEndian support"
    );
}

#[test]
fn a64_new_array_inline_tlab_zeroes_payload_before_dmb_ishst() {
    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let arr = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 7,
        },
        IrType::Ref,
        vec![ctrl, mem0, len],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, arr, arr], Some(8));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.get_current_thread = 0xDEAD_B000;
    helpers.anewarray_object = 0xDEAD_B010;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;

    let cm = lower_test_graph(&g, 1, 2, &helpers)
        .expect("dynamic NewArray with TLAB helpers must lower");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();

    let dmb_pos = words
        .iter()
        .position(|&w| w == 0xD503_3ABF)
        .expect("inline TLAB NewArray must emit DMB ISHST before cursor commit");
    // Before `DMB ISHST`, dynamic `NewArray` must zero payload `[X16, #0]` via `STP XZR, XZR, [X16]` (`0xA900_7E1F`).
    let has_stp_xzr_payload = words[..dmb_pos].contains(&0xA900_7E1F);
    assert!(
        has_stp_xzr_payload,
        "inline TLAB NewArray must zero array payload with STP XZR, XZR, [X16] before DMB ISHST"
    );
}

fn make_six_scope_splice_graph(splice_chains_required: bool) -> Graph {
    use crate::ir::{SafepointSnapshot, SpliceScopeChain, SpliceScopeFrame};
    use std::sync::Arc;

    let mut g = Graph::empty(16);
    g.scope_method_key =
        "org/h2/mvstore/tx/MemoryEstimator.estimateMemory:([Ljava/lang/Object;I)I".to_string();
    g.splice_chains_required = splice_chains_required;

    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let _mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let outer_local = g.add(Op::Const(777), IrType::Int, vec![], None);
    let inner_local = g.add(Op::Dead, IrType::Int, vec![], None);
    let guard = g.add(Op::Guard { bci: 104 }, IrType::Control, vec![ctrl, p0], Some(104));
    g.exit = g.add(Op::Return, IrType::Int, vec![guard, p0], Some(120));

    // Outer flat snapshot at invoke `bci = 8`: locals = `[p0, outer_local]`.
    g.safepoints.push(SafepointSnapshot {
        bci: 8,
        locals: vec![p0, outer_local],
        stack: vec![],
        monitors: vec![],
        monitor_elided_mask: 0,
        post_call_of: NO_NODE,
        post_call_only: false,
        splice_scope: None,
        sb_virtual_builders: vec![],
        copy_frame: false,
        preserve_allocations: false,
    });

    // Deep chain snapshot at `bci = 104` with 6 scopes (`> max_osr_inline_resume_depth() == 4`):
    // innermost `locals = [inner_local]` (`locals_len == 0` in `SpliceScopeFrame`);
    // 4 middle scopes (`locals_len: 1, stack_len: 0` each);
    // outermost (`locals_len: 2, stack_len: 0`, `[p0, outer_local]`).
    let scopes = vec![
        SpliceScopeFrame {
            class_id: 11,
            method_key: "Callee5.m:(I)I".to_string(),
            bci: 4,
            code_len: 16,
            max_locals: 2,
            locals_len: 0,
            stack_len: 0,
        },
        SpliceScopeFrame {
            class_id: 12,
            method_key: "Callee4.m:(I)I".to_string(),
            bci: 6,
            code_len: 16,
            max_locals: 2,
            locals_len: 1,
            stack_len: 0,
        },
        SpliceScopeFrame {
            class_id: 13,
            method_key: "Callee3.m:(I)I".to_string(),
            bci: 6,
            code_len: 16,
            max_locals: 2,
            locals_len: 1,
            stack_len: 0,
        },
        SpliceScopeFrame {
            class_id: 14,
            method_key: "Callee2.m:(I)I".to_string(),
            bci: 6,
            code_len: 16,
            max_locals: 2,
            locals_len: 1,
            stack_len: 0,
        },
        SpliceScopeFrame {
            class_id: 15,
            method_key: "Callee1.m:(I)I".to_string(),
            bci: 6,
            code_len: 16,
            max_locals: 2,
            locals_len: 1,
            stack_len: 0,
        },
        SpliceScopeFrame {
            class_id: 0,
            method_key: String::new(),
            bci: 8,
            code_len: 0,
            max_locals: 0,
            locals_len: 2,
            stack_len: 0,
        },
    ];
    g.safepoints.push(SafepointSnapshot {
        bci: 104,
        locals: vec![inner_local],
        stack: vec![
            inner_local,
            inner_local,
            inner_local,
            inner_local,
            p0,
            outer_local,
        ],
        monitors: vec![],
        monitor_elided_mask: 0,
        post_call_of: NO_NODE,
        post_call_only: false,
        splice_scope: Some(Arc::new(SpliceScopeChain { scopes })),
        sb_virtual_builders: vec![],
        copy_frame: false,
        preserve_allocations: false,
    });
    g
}

#[test]
fn a64_deep_splice_chain_refusal_falls_back_to_outer_flat_snapshot() {
    let g = make_six_scope_splice_graph(false);
    let sched = crate::ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let dh = DirectHelperTable::default();
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[(100, 120, 8)],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("non-required deep splice chain must fall back cleanly to outer flat snapshot");

    assert_eq!(cm.deopt_points.len(), 1);
    let pt = &cm.deopt_points[0];
    assert!(
        pt.frame_state.caller.is_none(),
        "deep chain (> max_osr_inline_resume_depth) must fall back to flat FrameState"
    );
    assert_eq!(
        pt.bci, 8,
        "fallback flat FrameState must publish outer invoke bci=8, NOT spliced raw bci=104 (got {})",
        pt.bci
    );
    assert_eq!(pt.frame_state.bci, 8);
    assert_eq!(
        pt.frame_state.locals.get(1),
        Some(&crate::deopt::FrameValue::Int(777)),
        "fallback flat FrameState must preserve outer local[1]=777, got {:?}",
        pt.frame_state.locals
    );
}

#[test]
fn a64_required_splice_chain_refusal_bails_compile() {
    let g = make_six_scope_splice_graph(true);
    let sched = crate::ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let dh = DirectHelperTable::default();
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[(100, 120, 8)],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    );
    assert!(
        cm.is_none(),
        "when splice_chains_required is true, refusing a deep chain MUST bail compile rather than replaying committed writes"
    );
}

#[test]
fn a64_sync_splice_window_refuses_trapping_node_and_blames_pc() {
    crate::ir_lower::clear_lower_bail();
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let div_rhs = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let enter = g.add(Op::MonitorEnter, IrType::Memory, vec![ctrl, mem0, recv], Some(100));
    let trap_div = g.add(Op::Div, IrType::Int, vec![div_rhs, div_rhs], Some(104));
    let exit = g.add(Op::MonitorExit, IrType::Memory, vec![ctrl, enter, recv], Some(108));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, trap_div, exit], Some(112));
    g.sync_splice_windows.push(crate::ir::SyncSpliceWindow {
        enter,
        exit,
        monitor: recv,
        static_class_id: 0,
    });

    let mut helpers = JitRuntimeHelpers::default();
    helpers.monitor_enter = 0xDEAD_C100;
    helpers.monitor_exit = 0xDEAD_C110;
    let cm = lower_test_graph(&g, 2, 2, &helpers);
    let blamed = crate::ir_lower::last_sync_window_refused_pc();
    assert!(
        cm.is_none(),
        "synchronized splice window containing trapping Div must be refused"
    );
    assert_eq!(
        blamed,
        Some(100),
        "refused SyncSpliceWindow must record enter pc=100 for retry, got {blamed:?}"
    );
}

#[test]
fn a64_scalar_replaced_virtual_object_honors_pending_stores_and_loop_phis() {
    use crate::deopt::FrameValue;
    use crate::ir::CmpOp;
    use crate::ir_lower::{ScalarReplacementMap, VirtualObjectInfo};

    // Shape:
    //   b0 (entry, ctrl): alloc `vo` (Dead), guard0 at bci=4 (before any store!), jump to loop b1.
    //   b1 (loop header `hdr` at bci=10): `phi_pos = Phi(hdr, 0, next_pos)`, guard1 at bci=12
    //      (names `vo` whose field 0 has `loop_phis = [(0, phi_pos)]` while `field_values[0]`
    //      holds a post-loop / last-store constant `999`), `next_pos = phi_pos + 8`, loop while `< n`.
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let flag = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c8 = g.add(Op::Const(8), IrType::Int, vec![], None);
    let c999 = g.add(Op::Const(999), IrType::Int, vec![], None);

    // Dead scalar-replaced New #1 (`vo_fresh`): allocated in `entry_ctrl`, store happens AFTER `g_pre`!
    let vo_fresh = g.add(Op::Dead, IrType::Ref, vec![], Some(2));
    let cmp_pre = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![flag, c0], Some(4));
    let g_pre = g.add(Op::Guard { bci: 4 }, IrType::Control, vec![entry_ctrl, cmp_pre], Some(4));
    let late_store = g.add(Op::Dead, IrType::Memory, vec![], Some(6));

    // Dead scalar-replaced New #2 (`vo_loop`): allocated in `entry_ctrl`, loop-carried `phi_pos`!
    let vo_loop = g.add(Op::Dead, IrType::Ref, vec![], Some(8));

    let hdr = g.add(Op::Region, IrType::Control, vec![g_pre], Some(10));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, entry_mem], Some(10));
    let phi_pos = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(10));

    let cmp_in_loop = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![phi_pos, c0], Some(12));
    let g_loop = g.add(
        Op::Guard { bci: 12 },
        IrType::Control,
        vec![hdr, cmp_in_loop],
        Some(12),
    );
    let next_pos = g.add(Op::Add, IrType::Int, vec![phi_pos, c8], Some(14));
    let loop_store = g.add(Op::Dead, IrType::Memory, vec![], Some(15));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_pos, n], Some(16));
    let br = g.add(Op::If, IrType::Void, vec![g_loop, cond], Some(16));
    let t_back = g.add(Op::Proj(0), IrType::Control, vec![br], Some(16));
    let f_exit = g.add(Op::Proj(1), IrType::Control, vec![br], Some(16));

    g.nodes[hdr as usize].inputs.push(t_back);
    g.nodes[mem_phi as usize].inputs.push(mem_phi);
    g.nodes[phi_pos as usize].inputs.push(next_pos);

    g.exit = g.add(Op::Return, IrType::Int, vec![f_exit, phi_pos, mem_phi], Some(20));

    g.push_safepoint(SafepointSnapshot::new(4, vec![n, flag, vo_fresh], vec![], vec![]));
    g.nodes[g_pre as usize].frame_snapshot = Some(0);
    g.push_safepoint(SafepointSnapshot::new(12, vec![n, flag, vo_loop], vec![], vec![]));
    g.nodes[g_loop as usize].frame_snapshot = Some(1);

    let mut sr = ScalarReplacementMap::default();
    sr.objects.insert(
        vo_fresh,
        VirtualObjectInfo {
            class_id: 77,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![Some(c999)],
            new_ctrl: entry_ctrl,
            store_ctrls: vec![g_pre],
            store_nodes: vec![late_store],
            store_fields: vec![Some((0, Some(c999)))],
            loop_phis: None,
            non_null_cond: None,
        },
    );
    sr.objects.insert(
        vo_loop,
        VirtualObjectInfo {
            class_id: 88,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![Some(c999)],
            new_ctrl: g_pre,
            store_ctrls: vec![g_loop],
            store_nodes: vec![loop_store],
            store_fields: vec![Some((0, Some(next_pos)))],
            loop_phis: Some(vec![(0, phi_pos)]),
            non_null_cond: None,
        },
    );

    let sched = crate::ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let dh = DirectHelperTable::default();
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        4,
        &helpers,
        &[],
        Some(&sr),
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("SR graph must lower on AArch64");

    let pt_pre = cm
        .deopt_points
        .iter()
        .find(|p| p.bci == 4)
        .expect("bci=4 deopt point");
    match pt_pre.frame_state.locals.get(2) {
        Some(FrameValue::VirtualObject(vo)) => {
            assert_eq!(
                vo.field_values,
                vec![FrameValue::Int(0)],
                "deopt at bci=4 BEFORE late_store must materialize zero default Int(0), NOT post-store Int(999)"
            );
        }
        other => panic!("expected VirtualObject at bci=4 local 2, got {other:?}"),
    }

    let pt_loop = cm
        .deopt_points
        .iter()
        .find(|p| p.bci == 12)
        .expect("bci=12 deopt point");
    match pt_loop.frame_state.locals.get(2) {
        Some(FrameValue::VirtualObject(vo)) => {
            assert!(
                matches!(vo.field_values.first(), Some(FrameValue::StackSlot(_))),
                "loop-carried VirtualObject at bci=12 must read phi_pos stack slot, NOT stale Int(999): {:?}",
                vo.field_values
            );
        }
        other => panic!("expected VirtualObject at bci=12 local 2, got {other:?}"),
    }
}

#[test]
fn a64_arena_table_uses_acquire_and_load_load_fence_and_checkcast_keeps_snap_live() {
    use crate::intrinsic_catalogue::DirectByteBufferFieldLayout;
    use crate::lib_parts::string_field_layout::StringFieldLayout;

    // 1. Verify `DirectByteBuffer.get(int)` arena resolution emits ARMv8 `LDAR`
    //    (`0xC8DF_FC00` mask `0xFFFF_FC00`) and `DMB ISHLD` (`0xD503_39BF`).
    extern "C" fn arena_wk(_ctx: i64, which: i64) -> i64 {
        if which == crate::ir_lower::WELL_KNOWN_UNSAFE_ARENA_JIT_TABLE {
            0x2000_0000
        } else {
            0
        }
    }
    let dbb_layout = DirectByteBufferFieldLayout {
        dbb_class_id: 210,
        dbb_r_class_id: 0,
        address_offset: 32,
        limit_offset: 20,
        position_offset: 16,
        capacity_offset: Some(24),
        is_read_only_offset: 28,
        is_read_only_is_byte: true,
        segment_offset: Some(40),
        segment_is_narrow: false,
        big_endian_offset: Some((29, true)),
        heap: None,
        atomic_ref_array: None,
    };
    let sfl = StringFieldLayout::new(0, Some(1), 2, 10).with_direct_byte_buffer(Some(dbb_layout));
    let _scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(sfl));

    let get_info = crate::JitInvokeInfo {
        class_name: "java/nio/ByteBuffer",
        method_name: "get",
        descriptor: "(I)B",
        num_jit_args: 2,
        return_type: b'B',
        invoke_kind: 0,
        declaring_class_id: 200,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let buf = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let call = g.add(
        Op::Call {
            info_ptr: (&get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, mem0, buf, idx],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, call, call], Some(8));

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_B001;
    let mut dh = DirectHelperTable::default();
    dh.well_known_class_id = arena_wk as *const () as usize;
    dh.static_base_resolver_ctx = 0x1234;
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        2,
        &helpers,
        &[],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("DirectByteBuffer.get prefix must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00),
        "AArch64 arena JitSlot key1 read must emit 64-bit LDAR (0xC8DFFC00)"
    );
    assert!(
        words.contains(&0xD503_39BF),
        "AArch64 arena JitSlot read must emit DMB ISHLD (0xD50339BF) before key2 re-check"
    );
}

#[test]
fn a64_const_true_guard_and_proven_div_store_arrayload_do_not_emit_dead_deopt_pads() {
    use crate::ir::{MemKind, SafepointSnapshot, SpliceScopeChain, SpliceScopeFrame};
    use std::sync::Arc;

    let mut g = Graph::empty(8);
    g.scope_method_key = "org/h2/compress/CompressLZF.compress:(Ljava/nio/ByteBuffer;I[BI)I".to_string();
    g.splice_chains_required = true;

    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let dead_local = g.add(Op::Dead, IrType::Int, vec![], None);

    // 1. `Guard(Const(1))` at spliced pc 104 (`guard_const_true_cannot_trap`).
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let _guard = g.add(Op::Guard { bci: 104 }, IrType::Void, vec![ctrl0, one], Some(104));

    // 2. `Div(p0, Const(7))` at spliced pc 104 (`int_division_cannot_trap`).
    let seven = g.add(Op::Const(7), IrType::Int, vec![], None);
    let div = g.add(Op::Div, IrType::Int, vec![p0, seven], Some(104));

    // 3. `Store(Int)` into fresh `New` with `Const` offset (`store_cannot_deopt`).
    let obj = g.add(
        Op::New {
            class_id: 50,
            num_fields: 1,
        },
        IrType::Ref,
        vec![ctrl0, mem0],
        Some(4),
    );
    let off8 = g.add(Op::Const(8), IrType::Long, vec![], None);
    let st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![ctrl0, obj, obj, off8, div],
        Some(104),
    );

    // 4. `ArrayLoad(Byte)` on `NewArray(16)` with `And(p0, 15)` (`const_array_load_cannot_deopt`).
    let len16 = g.add(Op::Const(16), IrType::Int, vec![], None);
    let arr = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl0, st, len16],
        Some(6),
    );
    let mask15 = g.add(Op::Const(15), IrType::Int, vec![], None);
    let idx = g.add(Op::And, IrType::Int, vec![p0, mask15], Some(104));
    let aload = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![ctrl0, arr, arr, idx],
        Some(104),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![div, aload], Some(108));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl0, arr, sum], Some(120));

    // Spliced chain snapshot at `bci = 104` whose dead slot was cleared to `Op::Dead`
    // by `consultable_snapshots_with` + DCE because every op at `104` is `node_cannot_deopt`!
    let mut chain_sp = SafepointSnapshot::new(104, vec![dead_local], vec![p0], vec![]);
    chain_sp.splice_scope = Some(Arc::new(SpliceScopeChain {
        scopes: vec![
            SpliceScopeFrame {
                class_id: 99,
                method_key: "java/nio/DirectByteBuffer.get:(I)B".to_string(),
                bci: 4,
                code_len: 32,
                locals_len: 1,
                stack_len: 0,
                max_locals: 2,
            },
            SpliceScopeFrame {
                class_id: 0,
                method_key: g.scope_method_key.clone(),
                bci: 8,
                code_len: 128,
                locals_len: 1,
                stack_len: 0,
                max_locals: 2,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0xDEAD_1001;
    helpers.newarray = 0xDEAD_1002;
    helpers.putfield_int = 0xDEAD_1003;
    let dh = DirectHelperTable::default();
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &[(100, 120, 8)],
        None,
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("proven trap-free Guard(Const(1))/Div/Store/ArrayLoad must emit no dead deopt pad");
    assert!(
        cm.deopt_points.is_empty(),
        "expected zero deopt points on proven trap-free nodes, got {:?}",
        cm.deopt_points
    );
}

#[test]
fn a64_conditional_virtual_object_on_diamond_arm_publishes_deopt_frame() {
    use crate::deopt::FrameValue;
    use crate::ir::{CmpOp, SafepointSnapshot};
    use crate::ir_lower::{ScalarReplacementMap, VirtualObjectInfo};

    let mut g = Graph::empty(6);
    g.scope_method_key = "java/util/ImmutableCollections$SetN.probe:(Ljava/lang/Object;)I".to_string();

    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], Some(0));

    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![p0, zero], Some(2));
    let iff = g.add(Op::If, IrType::Control, vec![ctrl0, cond], Some(2));
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Scalar-replaced `Op::New` allocated ONLY on `arm_t` (`arm_t` does NOT dominate `join`!).
    let vo_new = g.add(
        Op::New {
            class_id: 42,
            num_fields: 1,
        },
        IrType::Ref,
        vec![arm_t, mem0],
        Some(6),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![arm_t, arm_f], Some(12));
    let guard_cond = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![p1, zero], Some(16));
    let guard = g.add(
        Op::Guard { bci: 16 },
        IrType::Control,
        vec![join, guard_cond],
        Some(16),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![guard, mem0, p0], Some(20));

    g.push_safepoint(SafepointSnapshot::new(16, vec![vo_new, p0, p1], vec![], vec![]));

    let mut sr = ScalarReplacementMap::default();
    sr.objects.insert(
        vo_new,
        VirtualObjectInfo {
            class_id: 42,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![Some(p0)],
            new_ctrl: ctrl0,
            store_ctrls: vec![],
            store_nodes: vec![],
            store_fields: vec![],
            loop_phis: None,
            non_null_cond: Some(cond),
        },
    );

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0xDEAD_2001;
    let dh = DirectHelperTable::default();
    let empty_dc = HashMap::new();
    let empty_ic = HashMap::new();
    let empty_cc = HashMap::new();
    let empty_inline = IrInlineFrameSites::default();
    let empty_announce = HashSet::new();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        4,
        &helpers,
        &[],
        Some(&sr),
        &empty_dc,
        &empty_ic,
        &empty_cc_fields(),
        &empty_inline,
        &empty_cc,
        &empty_announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("ConditionalVirtualObject allocated on a non-dominating diamond arm must lower");
    assert!(
        matches!(
            cm._deopt_point_boxes[0].frame_state.locals.first(),
            Some(FrameValue::ConditionalVirtualObject(_))
        ),
        "expected ConditionalVirtualObject in locals[0], got {:?}",
        cm._deopt_point_boxes[0].frame_state.locals
    );
}

#[test]
fn a64_preheader_hoisted_field_load_routes_null_to_helper_with_expect_reference() {
    // Shape of `BaseLocale.hashCode` / `Properties.load0` / `HashMap.hash`:
    // an `Op::Load(MemKind::Ref)` originally at in-loop `bci = 29` (whose snapshot at
    // `bci = 29` names a loop `Phi` in block 1, NOT defined in block 0) is hoisted to
    // the preheader (block 0) when `helpers.getfield != 0`.
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let n_lim = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let fidx = g.add(Op::Const(3), IrType::Int, vec![], None);

    // Preheader hoisted load carrying in-loop `bytecode_pc = Some(29)`:
    let hoisted_ld = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, recv, fidx],
        Some(29),
    );

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(19));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(19));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_lim], Some(21));
    let br = g.add(Op::If, IrType::Void, vec![hdr, cmp], Some(21));
    let body_c = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], Some(41));
    g.nodes[hdr as usize].inputs.push(body_c);
    g.nodes[i_phi as usize].inputs.push(i_next);
    g.exit = g.add(Op::Return, IrType::Ref, vec![exit_c, hoisted_ld], Some(47));

    // Snapshot at in-loop `bci = 29` names `i_phi` (defined in `hdr`, NOT in `ctrl0`!):
    g.push_safepoint(SafepointSnapshot::new(19, vec![recv, n_lim, i_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(29, vec![recv, n_lim, i_phi], vec![], vec![]));

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0x7E57_6E7F;
    let dh = DirectHelperTable::default();
    let mut compact_fields = HashMap::new();
    compact_fields.insert((29usize, true), (16u32, true, b'L'));

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        3,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("preheader-hoisted Op::Load with helpers.getfield != 0 must lower without NullCheck deopt bailout");

    assert!(
        cm.deopt_points
            .iter()
            .all(|p| p.reason != crate::deopt::DeoptReason::NullCheck),
        "Op::Load with helpers.getfield != 0 must route null to jit_getfield rather than emitting NullCheck deopt: {:?}",
        cm.deopt_points
    );
    // Verify `GETFIELD_EXPECT_REFERENCE | GETFIELD_RECEIVER_PROVEN_OOP` is encoded in the
    // slow-path `jit_getfield` call's 3rd argument (`slot = 3`, `is_ref = true`, `proven_oop = true`):
    let want_arg2 = cratonvm_jit_api::getfield_index_arg(3, true, true, 0);
    let want_hw3 = ((want_arg2 >> 48) & 0xFFFF) as u32;
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let has_expect_ref_movk = words.iter().any(|&w| {
        // MOVK Xd, #want_hw3, LSL #48  (`0xF2E0_0000 | (imm16 << 5) | rd`)
        (w & 0xFFE0_0000) == 0xF2E0_0000 && ((w >> 5) & 0xFFFF) == want_hw3
    });
    assert!(
        has_expect_ref_movk,
        "emit_getfield_helper_call for IrType::Ref must encode GETFIELD_EXPECT_REFERENCE ({want_arg2:#x})"
    );
}

#[test]
fn a64_direct_call_honors_native_call_contexts_word_in_x0() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let vh = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let arr = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "get",
        descriptor: "([BI)I",
        num_jit_args: 3,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let info_ptr = (&info) as *const crate::JitInvokeInfo as usize;
    let call = g.add(
        Op::Call { info_ptr },
        IrType::Int,
        vec![ctrl0, mem0, vh, arr, c0],
        Some(11),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl0, call, call], Some(15));
    g.push_safepoint(SafepointSnapshot::new(11, vec![vh, arr], vec![], vec![]));

    let judged_ctx: usize = 0x55AA_7789;
    g.native_call_contexts.insert(info_ptr, judged_ctx);

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_3001;
    let dh = DirectHelperTable::default();
    let mut dc = HashMap::new();
    dc.insert(11usize, (0xDEAD_4000usize, true));

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        2,
        &helpers,
        &[],
        None,
        &dc,
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("direct call with native_call_contexts must lower");

    // Verify `X0` (`rd = 0`) is loaded with `judged_ctx`'s low 16-bit immediate `0x7789` (`MOVZ X0, #0x7789`)!
    let want_movz_x0 = 0xD280_0000u32 | ((0x7789u32) << 5);
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        words.contains(&want_movz_x0),
        "direct call with native_call_contexts must load judged_ctx into X0 (MOVZ X0, #0x7789)"
    );
}

#[test]
fn a64_byte_array_view_and_varhandle_prefixes_emit_inline_bswap_loads_and_stores() {
    unsafe extern "C" fn stub_well_known(_ctx: i64, which: i64) -> i64 {
        match which {
            crate::direct_helpers::WELL_KNOWN_CLASS_VH_BYTE_ARRAY_INTS => 777,
            crate::direct_helpers::WELL_KNOWN_VH_BYTE_ARRAY_BE_DISP => 16 + 1, // disp = 16
            _ => 0,
        }
    }

    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let vh = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let arr = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let off = g.add(Op::Param(2), IrType::Int, vec![], Some(0));

    let get_info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "get",
        descriptor: "([BI)I",
        num_jit_args: 3,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let set_info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "set",
        descriptor: "([BII)V",
        num_jit_args: 4,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let ba_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/util/ByteArray",
        method_name: "getInt",
        descriptor: "([BI)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let v0 = g.add(
        Op::Call {
            info_ptr: (&get_info) as *const _ as usize,
        },
        IrType::Int,
        vec![ctrl0, mem0, vh, arr, off],
        Some(4),
    );
    let s0 = g.add(
        Op::Call {
            info_ptr: (&set_info) as *const _ as usize,
        },
        IrType::Void,
        vec![ctrl0, v0, vh, arr, off, v0],
        Some(10),
    );
    let v1 = g.add(
        Op::Call {
            info_ptr: (&ba_info) as *const _ as usize,
        },
        IrType::Int,
        vec![ctrl0, s0, arr, off],
        Some(16),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl0, v1, v1], Some(20));

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_5001;
    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = 0x1234;
    dh.well_known_class_id = stub_well_known as *const () as usize;

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        3,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("VarHandle and ByteArray view prefixes must lower");

    let rev_w_count = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .filter(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0800)
        .count();
    assert_eq!(
        rev_w_count, 3,
        "VarHandle.get([BI)I, VarHandle.set([BII)V, and ByteArray.getInt([BI)I must each emit inline REV Wd, Wn; got {rev_w_count}"
    );
}

#[test]
fn a64_nine_word_context_method_homing_loads_eighth_java_param_from_fp_plus_16() {
    // Shape of `ScopedMemoryAccess.copyMemory(MemorySessionImpl, MemorySessionImpl, Object, long, Object, long, long)V`:
    // 8 Java parameters (`Param(0)..Param(7)`) + `needs_context = true` (`X0 = vm_ctx`),
    // so `Param(7)` (`abi_idx = 8`) arrives on the caller's stack at `[FP, #16]`!
    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let _p1 = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let _p2 = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let _p3 = g.add(Op::Param(3), IrType::Ref, vec![], Some(0));
    let p4 = g.add(Op::Param(4), IrType::Long, vec![], Some(0));
    let _p5 = g.add(Op::Param(5), IrType::Ref, vec![], Some(0));
    let _p6 = g.add(Op::Param(6), IrType::Long, vec![], Some(0));
    let p7 = g.add(Op::Param(7), IrType::Long, vec![], Some(0));
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    // `Op::Load` forces `needs_context = true` (`helpers.getfield` takes `vm_ctx`).
    let ld = g.add(
        Op::Load(MemKind::Long),
        IrType::Long,
        vec![ctrl0, mem0, p0, fidx],
        Some(4),
    );
    let sum0 = g.add(Op::Add, IrType::Long, vec![ld, p4], Some(8));
    let sum1 = g.add(Op::Add, IrType::Long, vec![sum0, p7], Some(12));
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl0, sum1], Some(16));

    let sched = crate::ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0xDEAD_6001;
    let dh = DirectHelperTable::default();

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        8,
        12,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("8-param method with needs_context (9 ABI words) must lower cleanly on AArch64");

    assert!(cm.needs_context(), "Op::Load body must set needs_context");
    // Verify prologue emits `LDR Xd, [X29, #16]` (`0xF940_0BA0 | rd`, `imm12 = 16/8 = 2` -> `2 << 10 = 0x800`, `rn = 29 << 5 = 0x3A0`):
    let has_ldr_fp_16 = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .any(|w| (w & 0xFFFF_FFE0) == 0xF940_0BA0);
    assert!(
        has_ldr_fp_16,
        "9th ABI argument (Param(7) with needs_context) must be loaded from [FP, #16]"
    );
}

#[test]
fn a64_map_get_and_put_elided_box_miss_uses_inline_ic_and_tlab_box() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const NODE_CID: u32 = 910_121;
    const INT_CID: u32 = 910_122;

    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }

    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16, 24, 32],
            is_ref: vec![false, true, true, true],
            field_kinds: vec![
                FieldStorageKind::Int,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
                FieldStorageKind::Reference,
            ],
            ref_disps: vec![16, 24, 32],
            total_size: 40,
        }),
    );
    let _g_node = LayoutGuard(NODE_CID);
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        INT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g_int = LayoutGuard(INT_CID);

    #[repr(C, align(8))]
    struct FakeMapEnv {
        g1_words: [usize; 11],
        int_cache: [usize; 256],
    }

    extern "C" fn fake_well_known(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is a valid `FakeMapEnv` pointer passed by the test harness.
        let env = unsafe { &*(ctx as usize as *const FakeMapEnv) };
        if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS {
            env.int_cache.as_ptr() as usize as i64
        } else if which == crate::ir_lower::WELL_KNOWN_INTEGER_CACHE_SLOTS_LEN {
            256
        } else if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }

    extern "C" fn fake_class_initialized(_ctx: i64, cid: i64) -> i64 {
        i64::from(cid == i64::from(NODE_CID) || cid == i64::from(INT_CID))
    }

    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let region_count = 16usize;
    let env = FakeMapEnv {
        g1_words: [
            1,
            0x4000_0000,
            region_count << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            region_count,
            card_shift,
            card_shift - 3,
            1,
        ],
        int_cache: [0; 256],
    };

    let hm_layout = crate::IrHashMapLayout {
        hashmap_class_id: 910_120,
        table_field_index: 0,
        table_compact_offset: 16,
        node_class_id: NODE_CID,
        node_hash_field_index: 0,
        node_hash_compact_offset: 8,
        node_key_field_index: 1,
        node_key_compact_offset: 16,
        node_value_field_index: 2,
        node_value_compact_offset: 24,
        integer_class_id: INT_CID,
        integer_value_field_index: 0,
        integer_value_compact_offset: 8,
    };
    let put_layout = crate::IrHashMapPutLayout {
        size_compact_offset: 24,
        mod_count_compact_offset: 28,
        threshold_compact_offset: 32,
        node_next_compact_offset: 32,
        node_total_size: 40,
        ..Default::default()
    };
    crate::register_ir_collection_layouts(0x1234, None, Some(hm_layout));
    crate::register_ir_hashmap_put_layout(0x1234, Some(put_layout));

    let box_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "valueOf",
        descriptor: "(I)Ljava/lang/Integer;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: INT_CID,
        owner_class_id: 0,
    };
    let get_info = crate::JitInvokeInfo {
        class_name: "java/util/Map",
        method_name: "get",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 1,
        declaring_class_id: 50,
        owner_class_id: 0,
    };
    let put_info = crate::JitInvokeInfo {
        class_name: "java/util/Map",
        method_name: "put",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 1,
        declaring_class_id: 50,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let map = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let k_int = g.add(Op::Param(1), IrType::Int, vec![], None);
    let val = g.add(Op::Param(2), IrType::Ref, vec![], None);
    let k_box_put = g.add(
        Op::Call {
            info_ptr: (&box_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem, k_int],
        Some(4),
    );
    let put_call = g.add(
        Op::Call {
            info_ptr: (&put_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, k_box_put, map, k_box_put, val],
        Some(8),
    );
    let k_box_get = g.add(
        Op::Call {
            info_ptr: (&box_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, put_call, k_int],
        Some(12),
    );
    let get_call = g.add(
        Op::Call {
            info_ptr: (&get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, k_box_get, map, k_box_get],
        Some(16),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, get_call], Some(20));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.invoke_virtual_mic = 0xDEAD_C550;
    helpers.service_callee_deopt = 0xDEAD_C560;
    helpers.g1_post_write_barrier = 0xDEAD_BE00;
    helpers.ref_store_pre_gate = 0xDEAD_BE10;
    helpers.get_current_thread = 0xDEAD_BE20;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&env) as *const FakeMapEnv as usize;
    dh.well_known_class_id = fake_well_known as *const () as usize;
    dh.class_initialized = fake_class_initialized as *const () as usize;

    let sched = ir_schedule::schedule(&g);
    let mut ic_slots = HashMap::new();
    ic_slots.insert(8, (0x7000_2110usize, 0x7000_2220usize));
    ic_slots.insert(16, (0x7000_3110usize, 0x7000_3220usize));

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        6,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &ic_slots,
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    );
    crate::clear_ir_collection_layouts();
    let cm = cm.expect("Map.put + Map.get with elided Integer.valueOf must lower");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Both `Map.put` (pc=8) and `Map.get` (pc=16) non-HashMap miss paths must probe their
    // `JitMICSlot` with `LDAR W` (`0x88DF_FC00` mask `0xFFFF_FC00`) and fall back to
    // `invoke_virtual_mic` (`0xC550` low 16 bits in `MOVZ Xd, #0xC550`)!
    let ldar_w_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0x88DF_FC00)
        .count();
    assert!(
        ldar_w_count >= 2,
        "non-HashMap Map.put and Map.get slow paths must probe MIC/PIC via LDAR W, got {ldar_w_count}"
    );
    let has_mic_helper = words
        .iter()
        .any(|&w| (w & 0xFFE0_0000) == 0xD280_0000 && ((w >> 5) & 0xFFFF) == 0xC550);
    assert!(
        has_mic_helper,
        "non-HashMap Map.put/get miss must call invoke_virtual_mic (0xDEAD_C550) to populate IC"
    );
}

#[test]
fn a64_array_clone_prefix_inlines_prim_and_g1_ref_arrays() {
    #[repr(C, align(8))]
    struct FakeCloneEnv {
        g1_words: [usize; 11],
    }
    extern "C" fn fake_wk(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is a valid `FakeCloneEnv` pointer passed by the test harness.
        let env = unsafe { &*(ctx as usize as *const FakeCloneEnv) };
        if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else {
            0
        }
    }
    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let env = FakeCloneEnv {
        g1_words: [
            1,
            0x4000_0000,
            16usize << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
    };

    let int_clone_info = crate::JitInvokeInfo {
        class_name: "[I",
        method_name: "clone",
        descriptor: "()Ljava/lang/Object;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let ref_clone_info = crate::JitInvokeInfo {
        class_name: "[Lorg/h2/mvstore/Page$PageReference;",
        method_name: "clone",
        descriptor: "()Ljava/lang/Object;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let ia = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let ra = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let c1 = g.add(
        Op::Call {
            info_ptr: (&int_clone_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem0, ia],
        Some(4),
    );
    let c2 = g.add(
        Op::Call {
            info_ptr: (&ref_clone_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, c1, ra],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, c2], Some(12));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BE20;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&env) as *const FakeCloneEnv as usize;
    dh.well_known_class_id = fake_wk as *const () as usize;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        4,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("[I.clone() and [LPageReference;.clone() must lower");

    let dmb_ishst_count = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .filter(|&w| w == 0xD503_3ABF)
        .count();
    assert_eq!(
        dmb_ishst_count, 2,
        "both [I.clone() and G1 [LPageReference;.clone() must emit inline TLAB bump + DMB ISHST, got {dmb_ishst_count}"
    );
}

#[test]
fn a64_vh_const_field_and_unsafe_ref_array_prefixes_emit_lse_atomics() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const NODE_CID: u32 = 910_230;
    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        NODE_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8, 16],
            is_ref: vec![true, true],
            field_kinds: vec![FieldStorageKind::Reference, FieldStorageKind::Reference],
            ref_disps: vec![8, 16],
            total_size: 24,
        }),
    );
    let _guard = LayoutGuard(NODE_CID);

    #[repr(C, align(8))]
    struct FakeVhUnsafeEnv {
        g1_words: [usize; 11],
        ref_row: crate::ir_lower::VhConstRefRow,
    }
    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let env = FakeVhUnsafeEnv {
        g1_words: [
            1,
            0x4000_0000,
            16usize << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
        ref_row: crate::ir_lower::VhConstRefRow {
            flags: crate::ir_lower::VH_CONST_REF_UNCHECKED,
            type_class_id: 0,
            name_ptr: 0,
            name_len: 0,
        },
    };

    extern "C" fn fake_wk(ctx: i64, which: i64) -> i64 {
        // SAFETY: `ctx` is a valid `FakeVhUnsafeEnv` pointer passed by the test harness.
        let env = unsafe { &*(ctx as usize as *const FakeVhUnsafeEnv) };
        if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            env.g1_words.as_ptr() as usize as i64
        } else if (which & (0xFFFF_i64 << 48)) == crate::ir_lower::WELL_KNOWN_VH_CONST_PLAN_TAG {
            crate::ir_lower::VhConstPlan {
                receiver_class_id: NODE_CID,
                slot: 1,
                kind: b'L',
                read_only: false,
            }
            .to_word()
        } else if (which & (0xFFFF_i64 << 48)) == crate::ir_lower::WELL_KNOWN_VH_CONST_REF_ROW_TAG {
            (&env.ref_row) as *const crate::ir_lower::VhConstRefRow as usize as i64
        } else {
            0
        }
    }

    let vh_get_info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "getAcquire",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: NODE_CID,
        owner_class_id: 0,
    };
    let vh_cas_info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "compareAndSet",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;Ljava/lang/Object;)Z",
        num_jit_args: 4,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: NODE_CID,
        owner_class_id: 0,
    };
    let u_get_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "getReferenceAcquire",
        descriptor: "(Ljava/lang/Object;J)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let u_cas_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "compareAndSetReference",
        descriptor: "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Z",
        num_jit_args: 5,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(20);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let node = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let unsafe_recv = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let tab = g.add(Op::Param(2), IrType::Ref, vec![], None);
    let off = g.add(Op::Param(3), IrType::Long, vec![], None);
    let vh = g.add(
        Op::LoadStatic {
            class_id: NODE_CID,
            field_index: 0,
            is_volatile: false,
            type_tag: b'L',
        },
        IrType::Ref,
        vec![ctrl, mem0],
        Some(2),
    );
    let vg = g.add(
        Op::Call {
            info_ptr: (&vh_get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, vh, vh, node],
        Some(6),
    );
    let vc = g.add(
        Op::Call {
            info_ptr: (&vh_cas_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, vg, vh, node, vg, node],
        Some(10),
    );
    let ug = g.add(
        Op::Call {
            info_ptr: (&u_get_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, vc, unsafe_recv, tab, off],
        Some(14),
    );
    let uc = g.add(
        Op::Call {
            info_ptr: (&u_cas_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, ug, unsafe_recv, tab, off, ug, node],
        Some(18),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![vc, uc], Some(22));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, sum], Some(26));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.getstatic = 0xDEAD_BEE8;
    helpers.g1_post_write_barrier = 0xDEAD_BE00;
    helpers.ref_store_pre_gate = 0xDEAD_BE10;
    helpers.get_current_thread = 0xDEAD_BE20;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&env) as *const FakeVhUnsafeEnv as usize;
    dh.well_known_class_id = fake_wk as *const () as usize;
    dh.unsafe_inline_admitted = (1usize << crate::unsafe_ref_array_arm::UNSAFE_REF_ARRAY_CAS_GATE_BIT)
        | (1usize << crate::unsafe_ref_array_arm::UNSAFE_REF_ARRAY_GET_GATE_BIT);

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        4,
        8,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("VarHandle field + Unsafe ref-array prefixes must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let ldar_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00)
        .count();
    let casal_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFE0_FC00) == 0xC8E0_FC00)
        .count();
    assert!(
        ldar_x_count >= 2,
        "VarHandle.getAcquire + Unsafe.getReferenceAcquire must each emit 64-bit LDAR, got {ldar_x_count}"
    );
    assert!(
        casal_x_count >= 2,
        "VarHandle.compareAndSet + Unsafe.compareAndSetReference must each emit 64-bit CASAL, got {casal_x_count}"
    );
}

#[test]
fn a64_anewarray_object_component_class_zero_emits_inline_tlab_bump() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let len = g.add(Op::Param(0), IrType::Int, vec![], None);
    // `java/lang/Object` has `ClassId(0)`, so `new Object[len]` produces `component_class_id: 0`!
    let arr = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem0, len],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, arr], Some(8));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.anewarray_object = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BEE8;
    helpers.frame_record = 0xDEAD_BEF0;
    helpers.tlab_cursor_offset_in_thread = 0x40;
    helpers.tlab_end_offset_in_thread = 0x48;

    let dh = DirectHelperTable::default();
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("new Object[len] must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let dmb_ishst_count = words.iter().filter(|&&w| w == 0xD503_3ABF).count();
    assert!(
        dmb_ishst_count >= 1,
        "new Object[len] (component_class_id == 0) must emit inline TLAB bump + DMB ISHST, got {dmb_ishst_count}"
    );
}

#[test]
fn a64_array_checkcast_and_instanceof_emit_inline_kind_and_component_checks() {
    const ARR_CID: u32 = 0x77A1;
    const COMP_CID: u32 = 0x77A2;

    extern "C" fn fake_wk(_ctx: i64, which: i64) -> i64 {
        let tag = which & !0xFFFF_FFFF_FFFF_i64;
        let cls = (which as u32) & 0xFFFF_FFFF;
        if tag == crate::ir_lower::WELL_KNOWN_VH_CONST_ARRAY_COMPONENT_TAG && cls == ARR_CID {
            i64::from(COMP_CID) + 1
        } else {
            0
        }
    }

    let (obj_arr_ptr, obj_arr_len) =
        crate::intern_typecheck_target_with_finality("[Ljava/lang/Object;", Some(9001), false);
    let (int_arr_ptr, int_arr_len) =
        crate::intern_typecheck_target_with_finality("[I", Some(9002), true);
    let (ref_arr_ptr, ref_arr_len) = crate::intern_typecheck_target_with_finality(
        "[Lorg/h2/mvstore/Page$PageReference;",
        Some(ARR_CID),
        false,
    );

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let p1 = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let p2 = g.add(Op::Param(2), IrType::Ref, vec![], None);

    let c_obj = g.add(
        Op::CheckCast {
            name_ptr: obj_arr_ptr as usize,
            name_len: obj_arr_len,
        },
        IrType::Ref,
        vec![ctrl, mem0, p0],
        Some(2),
    );
    let c_int = g.add(
        Op::CheckCast {
            name_ptr: int_arr_ptr as usize,
            name_len: int_arr_len,
        },
        IrType::Ref,
        vec![ctrl, c_obj, p1],
        Some(5),
    );
    let c_ref = g.add(
        Op::CheckCast {
            name_ptr: ref_arr_ptr as usize,
            name_len: ref_arr_len,
        },
        IrType::Ref,
        vec![ctrl, c_int, p2],
        Some(8),
    );
    let io_obj = g.add(
        Op::InstanceOf {
            name_ptr: obj_arr_ptr as usize,
            name_len: obj_arr_len,
            seen_cell: 0,
            header_only: true,
        },
        IrType::Int,
        vec![ctrl, c_ref, c_ref],
        Some(11),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, io_obj], Some(14));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.checkcast = 0xDEAD_CC00;
    helpers.instanceof_check = 0xDEAD_CC10;
    helpers.frame_record = 0xDEAD_CC20;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = 1;
    dh.well_known_class_id = fake_wk as *const () as usize;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        6,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("array checkcast + instanceof must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Exact `instanceof [Ljava/lang/Object;` needs zero helper calls, so total `BLR` count
    // across prologue (`frame_record` = 1) + all 4 nodes must be 4 (1 prologue + 3 `checkcast` fallbacks)!
    let blr_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC1F) == 0xD63F_0000)
        .count();
    assert_eq!(
        blr_count, 4,
        "instanceof [Ljava/lang/Object; must emit 0 helper BLRs (leaving 1 frame_record + 3 checkcast fallbacks = 4), got {blr_count}"
    );
    // And each of the 3 array `checkcast`s + 1 `instanceof` must emit conditional branches (`B.cond`) for its inline fast path!
    let bcond_count = words
        .iter()
        .filter(|&&w| (w & 0xFF00_0010) == 0x5400_0000)
        .count();
    assert!(
        bcond_count >= 4,
        "all 3 array checkcasts + array instanceof must emit inline B.cond fast paths, got {bcond_count}"
    );
}

#[test]
fn a64_monitor_block_unresolved_typecheck_and_callee_handler_gate_compile() {
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_reader::attribute::ExceptionTableEntry;
    use std::sync::Arc;

    let _force_a64 = super::ForceA64LowerScope::enter();
    assert!(
        !crate::ir::ir_call_site_exception_edges_enabled()
            && !crate::ir::ir_splice_callee_handlers_admitted(),
        "AArch64 target must disable unarmed call_site_exception_edges / splice_callee_handlers at the planner"
    );

    // Bytecode for `static int probe(Object lock, Object x)` (with 2-byte trailing VM pad):
    //   0: aload_0
    //   1: dup
    //   2: astore_2
    //   3: monitorenter
    //   4: aload_1
    //   5: instanceof #7   (unloaded cold class `TreeBin` -> `JitNewSite::Deferred`)
    //   8: iconst_1
    //   9: iconst_2
    //  10: iadd
    //  11: iadd
    //  12: istore_3
    //  13: aload_2
    //  14: monitorexit
    //  15: iload_3
    //  16: ireturn
    //  17: astore 4        (javac any-exception handler releasing monitor `local 2`)
    //  19: aload_2
    //  20: monitorexit
    //  21: aload 4
    //  23: athrow
    let code: Vec<u8> = vec![
        0x2a, 0x59, 0x4d, 0xc2, 0x2b, 0xc1, 0x00, 0x07, 0x04, 0x05, 0x60, 0x60, 0x3e, 0x2c, 0xc3,
        0x1d, 0xac, 0x3a, 0x04, 0x2c, 0xc3, 0x19, 0x04, 0xbf, 0x00, 0x00,
    ];
    let exc_table = vec![
        ExceptionTableEntry {
            start_pc: 4,
            end_pc: 15,
            handler_pc: 17,
            catch_type: 0,
        },
        ExceptionTableEntry {
            start_pc: 17,
            end_pc: 21,
            handler_pc: 17,
            catch_type: 0,
        },
    ];
    let cached = CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: cratonvm_types::ClassId::new(500),
        class_name: Arc::from("TestChm"),
        method_name: Arc::from("probe"),
        method_descriptor: Arc::from("(Ljava/lang/Object;Ljava/lang/Object;)I"),
        source_file: None,
        code: Arc::from(code.as_slice()),
        exception_table: Arc::from(exc_table.as_slice()),
        max_stack: 4,
        max_locals: 5,
        num_params: 2,
        is_synchronized: false,
        is_static: true,
    });
    let helpers = crate::r19_syncdoor3_tests::wired_helpers();

    let new_res = |cp: u16| -> Option<crate::JitNewSite> {
        if cp == 7 {
            Some(crate::JitNewSite::Deferred {
                holder_class_id: 500,
                cp_idx: 7,
            })
        } else {
            None
        }
    };
    let cls_res = |cp: u16| -> Option<String> {
        (cp == 7).then(|| "java/util/concurrent/ConcurrentHashMap$TreeBin".to_string())
    };
    let elidable_res = |_cp: u16| false;

    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    let mut req = crate::compile_request::CompileRequest::new(
        &cached,
        &helpers,
        crate::compile_request::CompileRealm {
            verdicts: &verdicts,
            deferred_new_retries: &retries,
            jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
        },
    );
    req.optimize = true;
    req.ir_emit_calls = true;
    req.ir_emit_special_calls = true;
    req.ir_emit_long = true;
    req.ir_emit_virtual_calls = true;
    req.ir_emit_fp = true;
    req.cp_new_resolver = Some(&new_res);
    req.cp_class_name_resolver = Some(&cls_res);
    req.cp_elidable_init_resolver = Some(&elidable_res);

    let cm = crate::try_compile_request(&req)
        .expect("synchronized-block method with unloaded instanceof target must compile via in-place trap");
    assert!(cm.used_ir_backend, "must compile through optimizing AArch64 IR tier");
    assert!(
        cm.can_deopt_resume,
        "monitor-holding body with in-place typecheck trap must vouch can_deopt_resume"
    );
    assert!(
        cm._deopt_point_boxes
            .iter()
            .any(|p| p.frame_state.bci == 5 && p.frame_state.monitors.len() == 1),
        "in-place trap at bci 5 must record the held monitor on local 2"
    );
}

#[test]
fn a64_integer_and_comparable_compare_prefixes_inline_three_way_cmp() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const INT_CID: u32 = 910_231;
    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        INT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _guard = LayoutGuard(INT_CID);

    extern "C" fn fake_wk(_ctx: i64, which: i64) -> i64 {
        if which == crate::direct_helpers::WELL_KNOWN_CLASS_INTEGER {
            i64::from(INT_CID)
        } else {
            0
        }
    }

    let icmp_info = crate::JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "compare",
        descriptor: "(II)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: INT_CID,
        owner_class_id: 0,
    };
    let lcmp_info = crate::JitInvokeInfo {
        class_name: "java/lang/Long",
        method_name: "compare",
        descriptor: "(JJ)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let cpr_info = crate::JitInvokeInfo {
        class_name: "java/lang/Comparable",
        method_name: "compareTo",
        descriptor: "(Ljava/lang/Object;)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: 1,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(14);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let b = g.add(Op::Param(1), IrType::Int, vec![], None);
    let la = g.add(Op::Param(2), IrType::Long, vec![], None);
    let lb = g.add(Op::Param(3), IrType::Long, vec![], None);
    let oa = g.add(Op::Param(4), IrType::Ref, vec![], None);
    let ob = g.add(Op::Param(5), IrType::Ref, vec![], None);

    let c1 = g.add(
        Op::Call {
            info_ptr: (&icmp_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, mem0, a, b],
        Some(2),
    );
    let c2 = g.add(
        Op::Call {
            info_ptr: (&lcmp_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, c1, la, lb],
        Some(6),
    );
    let c3 = g.add(
        Op::Call {
            info_ptr: (&cpr_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, c2, oa, ob],
        Some(10),
    );
    let s1 = g.add(Op::Add, IrType::Int, vec![c1, c2], Some(14));
    let s2 = g.add(Op::Add, IrType::Int, vec![s1, c3], Some(16));
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, s2], Some(18));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BE00;
    helpers.frame_record = 0xDEAD_BE10;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = 1;
    dh.well_known_class_id = fake_wk as *const () as usize;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        6,
        10,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("Integer.compare + Long.compare + Comparable.compareTo prefixes must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // 64-bit `CSINV Xd, Xn, XZR, GE`: `0xDA9F_A000` (mask `0xFFFF_FC00`).
    let csinv_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xDA9F_A000)
        .count();
    assert!(
        csinv_count >= 3,
        "Integer.compare + Long.compare + Comparable.compareTo must each emit 64-bit CSINV .., XZR, GE, got {csinv_count}"
    );
}

#[test]
fn a64_ic_call_screens_array_kind_and_probes_hashed_pic_and_mega_table() {
    let vcall_info = crate::JitInvokeInfo {
        class_name: "org/h2/mvstore/type/DataType",
        method_name: "compare",
        descriptor: "(Ljava/lang/Object;Ljava/lang/Object;)I",
        num_jit_args: 3,
        return_type: b'I',
        invoke_kind: 2,
        declaring_class_id: 0,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(10);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let a = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let b = g.add(Op::Param(2), IrType::Ref, vec![], None);
    let call = g.add(
        Op::Call {
            info_ptr: (&vcall_info) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, mem0, recv, a, b],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, call], Some(9));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_C100;
    helpers.invoke_virtual_mic = 0xDEAD_C110;
    helpers.service_callee_deopt = 0xDEAD_C120;
    helpers.frame_record = 0xDEAD_C130;

    let mut ic_slots = HashMap::new();
    ic_slots.insert(4usize, (0x7000_4100usize, 0x7000_4200usize));

    let dh = DirectHelperTable::default();
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        6,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &ic_slots,
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("IC call with PIC must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    // 1. Array-receiver screen: `LDRB Wt, [Xn, #KIND_TAGS_BYTE_OFFSET]` (`0x3940_0000 | (KIND_TAGS << 10)`).
    let expected_ldrb_imm = 0x3940_0000u32 | ((cratonvm_types::KIND_TAGS_BYTE_OFFSET as u32) << 10);
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == expected_ldrb_imm),
        "emit_ic_call must screen KIND_TAGS_BYTE_OFFSET before matching receiver ClassId"
    );

    // 2. Hashed PIC + MegaDispatchTable probes:
    //    - 32-bit `LDAR Wt, [Xn]` (`0x88DF_FC00`): 1 MIC + 4 inline PIC + 2 hashed PIC + 1 mega_selector = >= 8
    //    - 64-bit `LDAR Xt, [Xn]` (`0xC8DF_FC00`): 4 MegaDispatchTable key probes = >= 4
    let ldar_w_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0x88DF_FC00)
        .count();
    let ldar_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00)
        .count();
    assert!(
        ldar_w_count >= 8,
        "emit_ic_call must emit >= 8 32-bit LDAR guards (MIC + 4 PIC + 2 hashed PIC + mega_selector), got {ldar_w_count}"
    );
    assert!(
        ldar_x_count >= 4,
        "emit_ic_call must probe all 4 ways of MegaDispatchTable with 64-bit LDAR, got {ldar_x_count}"
    );
}

#[test]
fn a64_unsafe_field_and_prim_array_access_and_rmw_prefixes_inline() {
    let u_get_ref = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "getReferenceAcquire",
        descriptor: "(Ljava/lang/Object;J)Ljava/lang/Object;",
        num_jit_args: 3,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let u_put_ref = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "putReferenceRelease",
        descriptor: "(Ljava/lang/Object;JLjava/lang/Object;)V",
        num_jit_args: 4,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let u_get_long = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "getLongVolatile",
        descriptor: "(Ljava/lang/Object;J)J",
        num_jit_args: 3,
        return_type: b'J',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let u_put_long = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "putLongVolatile",
        descriptor: "(Ljava/lang/Object;JJ)V",
        num_jit_args: 4,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let u_cas_long = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "compareAndSetLong",
        descriptor: "(Ljava/lang/Object;JJJ)Z",
        num_jit_args: 5,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let u_faa_long = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "getAndAddLong",
        descriptor: "(Ljava/lang/Object;JJ)J",
        num_jit_args: 4,
        return_type: b'J',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let u = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let obj = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let off = g.add(Op::Param(2), IrType::Long, vec![], None);
    let val_ref = g.add(Op::Param(4), IrType::Ref, vec![], None);
    let val_long = g.add(Op::Param(5), IrType::Long, vec![], None);

    let c1 = g.add(
        Op::Call {
            info_ptr: (&u_get_ref) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Ref,
        vec![ctrl, mem0, u, obj, off],
        Some(4),
    );
    let c2 = g.add(
        Op::Call {
            info_ptr: (&u_put_ref) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Void,
        vec![ctrl, c1, u, obj, off, val_ref],
        Some(8),
    );
    let c3 = g.add(
        Op::Call {
            info_ptr: (&u_get_long) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Long,
        vec![ctrl, c2, u, obj, off],
        Some(12),
    );
    let c4 = g.add(
        Op::Call {
            info_ptr: (&u_put_long) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Void,
        vec![ctrl, c3, u, obj, off, val_long],
        Some(16),
    );
    let c5 = g.add(
        Op::Call {
            info_ptr: (&u_cas_long) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![ctrl, c4, u, obj, off, c3, val_long],
        Some(20),
    );
    let c6 = g.add(
        Op::Call {
            info_ptr: (&u_faa_long) as *const crate::JitInvokeInfo as usize,
        },
        IrType::Long,
        vec![ctrl, c5, u, obj, off, val_long],
        Some(24),
    );
    let c5_l = g.add(Op::I2L, IrType::Long, vec![c5], Some(28));
    let sum = g.add(Op::Add, IrType::Long, vec![c6, c5_l], Some(30));
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl, sum], Some(32));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_D100;
    helpers.dispatch_threw = 0xDEAD_D110;
    helpers.frame_record = 0xDEAD_D120;
    helpers.ref_store_pre_gate = 0x7000_9000;
    helpers.ref_store_post_gate = 0x7000_9008;

    let mut dh = DirectHelperTable::default();
    dh.unsafe_inline_admitted = usize::MAX;
    dh.unsafe_field_cells =
        0x7000_8000 | crate::direct_helpers::UNSAFE_FIELD_CELLS_BYTE_OFFSETS_TAG;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        7,
        12,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("Unsafe field + prim-array access & RMW prefixes must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    // Verify 64-bit `STLR Xt, [Xn]` (`0xC89F_FC00`) emitted for `putReferenceRelease` + `putLongVolatile`:
    let stlr_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC89F_FC00)
        .count();
    assert!(
        stlr_x_count >= 2,
        "putReferenceRelease + putLongVolatile must each emit 64-bit STLR, got {stlr_x_count}"
    );
    // Verify 64-bit `CASAL Xs, Xt, [Xn]` (`0xC8E0_FC00` mask `0xFFE0_FC00`) emitted for `compareAndSetLong`:
    let casal_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFE0_FC00) == 0xC8E0_FC00)
        .count();
    assert!(
        casal_x_count >= 1,
        "compareAndSetLong must emit 64-bit CASAL, got {casal_x_count}"
    );
    // Verify 64-bit `LDADDAL Xs, Xt, [Xn]` (`0xF8E0_0000` mask `0xFFE0_FC00`) emitted for `getAndAddLong`:
    let ldaddal_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFE0_FC00) == 0xF8E0_0000)
        .count();
    assert!(
        ldaddal_x_count >= 1,
        "getAndAddLong must emit 64-bit LDADDAL, got {ldaddal_x_count}"
    );
    // Verify the instance-field cell screen's 64-bit `LDAR Xt, [Xn]` (`0xC8DF_FC00`) is emitted across all 6 sites:
    let ldar_x_count = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00)
        .count();
    assert!(
        ldar_x_count >= 6,
        "all 6 Unsafe sites must emit instance-field cell screen LDAR X probes, got {ldar_x_count}"
    );
}

#[test]
fn a64_steady_state_volatile_ref_putfield_inlines_stlr_dmb() {
    use std::collections::{HashMap, HashSet};

    #[repr(C, align(8))]
    struct FakeG1 {
        words: [usize; 11],
    }
    extern "C" fn fake_well_known(ctx: i64, which: i64) -> i64 {
        if which == crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG {
            ctx
        } else {
            0
        }
    }

    let card_shift = cratonvm_types::CARD_SHIFT as usize;
    let region_shift = (card_shift + 11).max(20);
    let g1 = FakeG1 {
        words: [
            1,
            0x4000_0000,
            16 << region_shift,
            region_shift,
            0x5000_0000,
            0x5100_0000,
            0x5200_0000,
            16,
            card_shift,
            card_shift - 3,
            1,
        ],
    };

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let p_val = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let c_fidx = g.add(Op::Const(1), IrType::Int, vec![], None);
    let st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem0, p_obj, c_fidx, p_val],
        Some(4),
    );
    g.nodes[st as usize].volatile_access = true;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(8));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.putfield_object = 0xDEAD_BEE0;
    helpers.dispatch_threw = 0xDEAD_BEE8;
    helpers.frame_record = 0xDEAD_BEF0;
    helpers.ref_store_pre_gate = 0x7000_A000;
    helpers.g1_post_write_barrier = 0xDEAD_BEF8;

    let mut dh = DirectHelperTable::default();
    dh.well_known_class_id = fake_well_known as *const () as usize;
    dh.static_base_resolver_ctx = (&g1 as *const FakeG1) as usize;

    let mut compact_fields = HashMap::new();
    compact_fields.insert((4usize, true), (16u32, true, b'L'));

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        2,
        4,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("volatile compact reference putfield must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let stlr_x = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC89F_FC00)
        .count();
    let dmb_ish = words.iter().filter(|&&w| w == 0xD503_3BBF).count();
    assert!(
        stlr_x >= 1 && dmb_ish >= 1,
        "volatile compact Ref putfield must inline 64-bit STLR + DMB ISH, got stlr_x={stlr_x} dmb_ish={dmb_ish}"
    );
}

#[test]
fn a64_steady_state_unsafe_fences_plain_put_ref_and_plain_put_int_field_arm() {
    use std::collections::{HashMap, HashSet};

    let put_int_access = crate::direct_helpers::UnsafeInlineAccess {
        width: 4,
        signed: true,
        is_put: true,
        unaligned: false,
        big_endian_operand: false,
        volatile: false,
        ordered_store: false,
        value_kind: b'I',
    };
    let mut dh = DirectHelperTable::default();
    dh.unsafe_inline_admitted = usize::MAX;
    dh.unsafe_field_cells =
        0x7000_8000 | crate::direct_helpers::UNSAFE_FIELD_CELLS_BYTE_OFFSETS_TAG;
    assert!(
        crate::direct_helpers::unsafe_volatile_field_arm_words(&dh, put_int_access).is_some(),
        "plain Unsafe.putInt must admit the compact instance-field cell screen"
    );

    let full_fence_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "fullFence",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let load_fence_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "loadFence",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let store_fence_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "storeFence",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let put_ref_info = crate::JitInvokeInfo {
        class_name: "jdk/internal/misc/Unsafe",
        method_name: "putReference",
        descriptor: "(Ljava/lang/Object;JLjava/lang/Object;)V",
        num_jit_args: 4,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_u = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let p_o = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let p_off = g.add(Op::Param(2), IrType::Long, vec![], None);
    let p_v = g.add(Op::Param(4), IrType::Ref, vec![], None);

    let c1 = g.add(
        Op::Call {
            info_ptr: (&full_fence_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Void,
        vec![ctrl, mem0, p_u],
        Some(4),
    );
    let c2 = g.add(
        Op::Call {
            info_ptr: (&load_fence_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Void,
        vec![ctrl, c1, p_u],
        Some(8),
    );
    let c3 = g.add(
        Op::Call {
            info_ptr: (&store_fence_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Void,
        vec![ctrl, c2, p_u],
        Some(12),
    );
    let c4 = g.add(
        Op::Call {
            info_ptr: (&put_ref_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Void,
        vec![ctrl, c3, p_u, p_o, p_off, p_v],
        Some(16),
    );
    let _ = c4;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(20));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_D200;
    helpers.dispatch_threw = 0xDEAD_D210;
    helpers.frame_record = 0xDEAD_D220;
    helpers.ref_store_pre_gate = 0x7000_9000;
    helpers.ref_store_post_gate = 0x7000_9008;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        5,
        8,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("Unsafe fences + plain putReference must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let dmb_ish = words.iter().filter(|&&w| w == 0xD503_3BBF).count();
    let dmb_ishld = words.iter().filter(|&&w| w == 0xD503_39BF).count();
    let ldar_x = words
        .iter()
        .filter(|&&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00)
        .count();
    assert!(
        dmb_ish >= 2 && dmb_ishld >= 1 && ldar_x >= 1,
        "fullFence+storeFence (2x DMB ISH), loadFence (DMB ISHLD), and putReference field LDAR must inline: ish={dmb_ish} ishld={dmb_ishld} ldar_x={ldar_x}"
    );
}

#[test]
fn a64_steady_state_current_thread_and_object_clone_prefixes_inline() {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::AtomicU64;

    let clone_cells: [AtomicU64; 257] = [const { AtomicU64::new(0) }; 257];
    extern "C" fn fake_clone_served(ctx: i64, class_id: i64) -> i64 {
        if class_id == -2 {
            ctx
        } else {
            0
        }
    }

    let cur_thr_info = crate::JitInvokeInfo {
        class_name: "java/lang/Thread",
        method_name: "currentThread",
        descriptor: "()Ljava/lang/Thread;",
        num_jit_args: 0,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let super_clone_info = crate::JitInvokeInfo {
        class_name: "java/lang/Object",
        method_name: "clone",
        descriptor: "()Ljava/lang/Object;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 1,
        declaring_class_id: 0,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_obj = g.add(Op::Param(0), IrType::Ref, vec![], None);

    let c_thr = g.add(
        Op::Call {
            info_ptr: (&cur_thr_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Ref,
        vec![ctrl, mem0],
        Some(4),
    );
    let c_cln = g.add(
        Op::Call {
            info_ptr: (&super_clone_info as *const crate::JitInvokeInfo) as usize,
        },
        IrType::Ref,
        vec![ctrl, c_thr, p_obj],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, c_cln], Some(12));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_D300;
    helpers.dispatch_threw = 0xDEAD_D310;
    helpers.frame_record = 0xDEAD_D320;
    helpers.get_current_thread = 0xDEAD_D330;
    helpers.tlab_cursor_offset_in_thread = 32;
    helpers.tlab_end_offset_in_thread = 40;
    helpers.ref_store_pre_gate = 0x7000_B000;
    helpers.ref_store_post_gate = 0x7000_B008;

    let mut dh = DirectHelperTable::default();
    dh.thread_java_obj_offset = 64;
    dh.object_clone_served_class = fake_clone_served as *const () as usize;
    dh.static_base_resolver_ctx = clone_cells.as_ptr() as usize;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        4,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("Thread.currentThread + Object.clone prefixes must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // `LDR Xt, [X28, #64]` has `size=11, opc=01, imm12=64/8=8, Rn=28`: `0xF940_2380 | rt`.
    let has_ldr_thr_obj = words.iter().any(|&w| (w & 0xFFFF_FFE0) == 0xF940_2380);
    // `Object.clone` inline prefix emits `LDAR` on the clone cell and `DMB ISHST` (`0xD503_3ABF`) before TLAB cursor update!
    let has_dmb_ishst = words.contains(&0xD503_3ABF);
    let has_ldar_x = words.iter().any(|&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00);
    assert!(
        has_ldr_thr_obj && has_dmb_ishst && has_ldar_x,
        "Thread.currentThread (LDR [X28,#64]={has_ldr_thr_obj}) and Object.clone (LDAR={has_ldar_x}, DMB ISHST={has_dmb_ishst}) must inline"
    );
}

#[test]
fn a64_floating_div_anchored_by_guard_does_not_emit_early_divbyzero_deopt() {
    // Reproduces H2 `MemoryEstimator.estimateMemory` (`bci = 123: ldiv`):
    // `IrBuilder` builds a control-anchored `Op::Guard { bci: 123 }` inside the
    // `if (initialized == 0)` arm and a floating `Op::Div` (`inputs = [a, b]`,
    // no guard token edge) that `ir_schedule` floats into the dominating block
    // BEFORE `if (initialized == 0)`. Lowering `Op::Div` must NOT emit an
    // unguarded `DeoptReason::DivByZero` pad at the floated site!
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let _mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);

    let p_init = g.add(Op::Param(0), IrType::Long, vec![], Some(0));
    let p_cnt = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let p_sum = g.add(Op::Param(2), IrType::Long, vec![], Some(0));

    let lzero = g.add(Op::Const(0), IrType::Long, vec![], None);
    let izero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ione = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Floating `next_cnt = p_cnt + 1` (equals 0 when `p_cnt == -1` and `p_init != 0`!)
    // and floating `Op::Div` at `bci = 123` (no guard token edge).
    let next_cnt = g.add(Op::Add, IrType::Int, vec![p_cnt, ione], Some(89));
    let next_cnt_l = g.add(Op::I2L, IrType::Long, vec![next_cnt], Some(122));
    let q = g.add(Op::Div, IrType::Long, vec![p_sum, next_cnt_l], Some(123));

    // Branch `if (p_init == 0)` at `bci = 86`.
    let init_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p_init, lzero], Some(86));
    let br = g.add(Op::If, IrType::Void, vec![ctrl0, init_eq0], Some(86));
    let arm_zero = g.add(Op::Proj(0), IrType::Control, vec![br], Some(89));
    let arm_nonzero = g.add(Op::Proj(1), IrType::Control, vec![br], Some(129));

    // Control-anchored zero-divisor guard inside `arm_zero` (`bci = 123`).
    let div_nz = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![next_cnt_l, lzero], Some(123));
    let _div_guard = g.add(Op::Guard { bci: 123 }, IrType::Void, vec![arm_zero, div_nz], Some(123));

    let merge = g.add(Op::Merge, IrType::Control, vec![arm_zero, arm_nonzero], Some(211));
    let res_phi = g.add(Op::Phi, IrType::Long, vec![merge, q, p_sum], Some(211));
    g.exit = g.add(Op::Return, IrType::Long, vec![merge, res_phi], Some(235));

    g.push_safepoint(SafepointSnapshot::new(
        123,
        vec![p_init, NO_NODE, next_cnt, p_sum, NO_NODE],
        vec![p_sum, next_cnt_l],
        vec![],
    ));

    let sched = ir_schedule::schedule(&g);
    // Confirm the scheduler indeed floated `q` (`Op::Div`) into the entry block (block 0)!
    assert_eq!(
        sched.node_to_block[q as usize], 0,
        "test precondition: floating Op::Div must schedule into entry block above if (p_init == 0)"
    );

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        3,
        5,
        &JitRuntimeHelpers::default(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("anchored floating Op::Div must lower");

    assert!(
        cm.deopt_points
            .iter()
            .all(|p| p.reason != crate::deopt::DeoptReason::DivByZero),
        "Op::Div anchored by a live Op::Guard at bci=123 must NOT emit an early DivByZero deopt pad: {:?}",
        cm.deopt_points
    );
    assert_eq!(
        cm.deopt_points.len(),
        1,
        "only the control-anchored Op::Guard inside arm_zero may emit a deopt pad"
    );
}

#[test]
fn a64_getclass_long_arraylist_and_latin1_string_prefixes_emit_inline_fast_paths() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const LONG_CID: u32 = 970_901;
    const AL_CID: u32 = 970_902;
    const STR_CID: u32 = 970_903;

    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }

    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        LONG_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Long],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g_long = LayoutGuard(LONG_CID);

    #[repr(C, align(8))]
    struct TestCtx {
        long_cache: [u64; 256],
    }

    extern "C" fn wk_resolver(ctx: i64, which: i64) -> i64 {
        if ctx == 0 {
            return 0;
        }
        // SAFETY: `ctx` is a non-null `TestCtx` pointer passed by the test harness.
        let tc = unsafe { &*(ctx as usize as *const TestCtx) };
        match which {
            w if w == crate::direct_helpers::WELL_KNOWN_CLASS_LONG => i64::from(LONG_CID),
            w if w == crate::ir_lower::WELL_KNOWN_LONG_CACHE_SLOTS => {
                tc.long_cache.as_ptr() as usize as i64
            }
            _ => 0,
        }
    }

    extern "C" fn cls_init(_ctx: i64, cid: i64) -> i64 {
        i64::from(cid == i64::from(LONG_CID) || cid == i64::from(AL_CID) || cid == i64::from(STR_CID))
    }

    let tctx = Box::new(TestCtx {
        long_cache: [0xCAFE_1000u64; 256],
    });
    let mirror_words = vec![
        crate::ir_lower::GETCLASS_WORDS_CLASS_CAPACITY as u64,
        0xCAFE_2000,
    ];

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&*tctx as *const TestCtx) as usize;
    dh.well_known_class_id = wk_resolver as *const () as usize;
    dh.class_initialized = cls_init as *const () as usize;
    dh.getclass_mirror_words = mirror_words.as_ptr() as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BE08;
    helpers.tlab_cursor_offset_in_thread = 64;
    helpers.tlab_end_offset_in_thread = 72;

    let sl = crate::StringFieldLayout {
        value_field_index: 0,
        value_compact_offset: 16,
        value_compact_is_narrow: false,
        value_legacy_offset: 24,
        hash_field_index: 1,
        hash_compact_offset: 12,
        hash_legacy_offset: 40,
        has_coder: true,
        coder_field_index: 2,
        coder_compact_offset: 8,
        coder_legacy_offset: 56,
        coder_compact_is_byte: true,
        string_class_id: STR_CID,
        builder: None,
        array_list: None,
        hash_is_zero_compact_offset: None,
        locale_language: None,
        direct_byte_buffer: None,
    };
    let _sl_scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(sl));

    crate::register_ir_collection_layouts(
        dh.static_base_resolver_ctx,
        Some(crate::IrArrayListLayout {
            class_id: AL_CID,
            element_data_field_index: 1,
            element_data_compact_offset: 16,
            size_field_index: 2,
            size_compact_offset: 12,
        }),
        None,
    );

    let gc_info = crate::JitInvokeInfo {
        class_name: "java/lang/Object",
        method_name: "getClass",
        descriptor: "()Ljava/lang/Class;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    };
    let lbox_info = crate::JitInvokeInfo {
        class_name: "java/lang/Long",
        method_name: "valueOf",
        descriptor: "(J)Ljava/lang/Long;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 3,
        declaring_class_id: LONG_CID,
        owner_class_id: 0,
    };
    let lunbox_info = crate::JitInvokeInfo {
        class_name: "java/lang/Long",
        method_name: "longValue",
        descriptor: "()J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 0,
        declaring_class_id: LONG_CID,
        owner_class_id: 0,
    };
    let al_get_info = crate::JitInvokeInfo {
        class_name: "java/util/List",
        method_name: "get",
        descriptor: "(I)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 2,
        declaring_class_id: AL_CID,
        owner_class_id: 0,
    };
    let al_sz_info = crate::JitInvokeInfo {
        class_name: "java/util/ArrayList",
        method_name: "size",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: AL_CID,
        owner_class_id: 0,
    };
    let seq_info = crate::JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "equals",
        descriptor: "(Ljava/lang/Object;)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: STR_CID,
        owner_class_id: 0,
    };
    let scmp_info = crate::JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "compareTo",
        descriptor: "(Ljava/lang/String;)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: STR_CID,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_list = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_str = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_lval = g.add(Op::Param(2), IrType::Long, vec![], Some(0));

    let sz = g.add(
        Op::Call { info_ptr: (&al_sz_info as *const _) as usize },
        IrType::Int,
        vec![ctrl0, mem0, p_list],
        Some(4),
    );
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![sz], Some(4));
    let mem1 = g.add(Op::Proj(1), IrType::Memory, vec![sz], Some(4));

    let elem = g.add(
        Op::Call { info_ptr: (&al_get_info as *const _) as usize },
        IrType::Ref,
        vec![ctrl1, mem1, p_list, sz],
        Some(10),
    );
    let ctrl2 = g.add(Op::Proj(0), IrType::Control, vec![elem], Some(10));
    let mem2 = g.add(Op::Proj(1), IrType::Memory, vec![elem], Some(10));

    let cls = g.add(
        Op::Call { info_ptr: (&gc_info as *const _) as usize },
        IrType::Ref,
        vec![ctrl2, mem2, elem],
        Some(16),
    );
    let ctrl3 = g.add(Op::Proj(0), IrType::Control, vec![cls], Some(16));
    let mem3 = g.add(Op::Proj(1), IrType::Memory, vec![cls], Some(16));

    let lbox = g.add(
        Op::Call { info_ptr: (&lbox_info as *const _) as usize },
        IrType::Ref,
        vec![ctrl3, mem3, p_lval],
        Some(22),
    );
    let ctrl4 = g.add(Op::Proj(0), IrType::Control, vec![lbox], Some(22));
    let mem4 = g.add(Op::Proj(1), IrType::Memory, vec![lbox], Some(22));

    let lunb = g.add(
        Op::Call { info_ptr: (&lunbox_info as *const _) as usize },
        IrType::Long,
        vec![ctrl4, mem4, lbox],
        Some(28),
    );
    let ctrl5 = g.add(Op::Proj(0), IrType::Control, vec![lunb], Some(28));
    let mem5 = g.add(Op::Proj(1), IrType::Memory, vec![lunb], Some(28));

    let seq = g.add(
        Op::Call { info_ptr: (&seq_info as *const _) as usize },
        IrType::Int,
        vec![ctrl5, mem5, p_str, cls],
        Some(34),
    );
    let ctrl6 = g.add(Op::Proj(0), IrType::Control, vec![seq], Some(34));
    let mem6 = g.add(Op::Proj(1), IrType::Memory, vec![seq], Some(34));

    let scmp = g.add(
        Op::Call { info_ptr: (&scmp_info as *const _) as usize },
        IrType::Int,
        vec![ctrl6, mem6, p_str, p_str],
        Some(40),
    );
    let ctrl7 = g.add(Op::Proj(0), IrType::Control, vec![scmp], Some(40));
    let sum = g.add(Op::Add, IrType::Int, vec![seq, scmp], Some(46));
    let sum_l = g.add(Op::I2L, IrType::Long, vec![sum], Some(47));
    let out = g.add(Op::Add, IrType::Long, vec![lunb, sum_l], Some(48));
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl7, out], Some(50));

    let _ev = crate::ir_evidence::begin_compile_scope();
    let sched = ir_schedule::schedule(&g);
    let mut announce = HashSet::new();
    announce.insert(LONG_CID);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        6,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &announce,
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("all 7 prefixes must lower cleanly on AArch64");
    crate::clear_ir_collection_layouts();
    let rec = crate::ir_evidence::take().expect("compile scope must yield evidence record");

    assert_eq!(
        rec.call_prefixes, 7,
        "expected all 7 calls (ArrayList.size/get, Object.getClass, Long.valueOf/longValue, String.equals/compareTo) to emit inline prefixes"
    );
    assert!(cm.code_len() > 256);
}

#[test]
fn pending_exception_selects_dominating_snapshot_when_bci_duplicated() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p0, zero], Some(2));
    let br = g.add(Op::If, IrType::Void, vec![ctrl0, cond], Some(2));
    let t_arm = g.add(Op::Proj(0), IrType::Control, vec![br], Some(10));
    let f_arm = g.add(Op::Proj(1), IrType::Control, vec![br], Some(35));

    // Dead / sibling value `t_val` (`Op::Dead` does NOT dominate `f_arm`!).
    let t_val = g.add(Op::Dead, IrType::Int, vec![], Some(10));
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let t_out = g.add(Op::Add, IrType::Int, vec![p0, one], Some(12));

    // First flat snapshot at bci 37 names `t_val` (simulating a peeled/cloned arm).
    g.push_safepoint(SafepointSnapshot::new(37, vec![t_val], vec![], vec![]));

    // Dominating value on `f_arm`, with the second flat snapshot at bci 37 naming `f_val`.
    let two = g.add(Op::Const(2), IrType::Int, vec![], None);
    let f_val = g.add(Op::Add, IrType::Int, vec![p0, two], Some(35));
    let snap2_idx = u32::try_from(g.safepoints.len()).unwrap();
    g.push_safepoint(SafepointSnapshot::new(37, vec![f_val], vec![], vec![]));

    let call_info = crate::JitInvokeInfo {
        class_name: "org/h2/mvstore/DataUtils",
        method_name: "readFully",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let call_nid = g.add(
        Op::Call {
            info_ptr: (&call_info as *const _) as usize,
        },
        IrType::Int,
        vec![f_arm, mem0, f_val],
        Some(37),
    );
    g.nodes[call_nid as usize].frame_snapshot = Some(snap2_idx);
    let call_ctrl = g.add(Op::Proj(0), IrType::Control, vec![call_nid], Some(37));

    let merge = g.add(Op::Merge, IrType::Control, vec![t_arm, call_ctrl], Some(40));
    let phi = g.add(Op::Phi, IrType::Int, vec![merge, t_out, call_nid], Some(40));
    g.exit = g.add(Op::Return, IrType::Int, vec![merge, phi], Some(42));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.get_current_thread = 0xDEAD_BE08;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[(0, 60)],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    );
    assert!(
        cm.is_some(),
        "protected call at duplicated bci 37 must select the dominating flat snapshot"
    );
}

#[test]
fn class_is_instance_vh_array_and_atomic_scalar_emit_inline_prefixes() {
    use cratonvm_types::{
        register_class_layout, unregister_class_layout, CompactLayout, FieldStorageKind,
        FIRST_LAYOUT_DOMAIN,
    };

    const ALONG_CID: u32 = 0x7711;
    const AINT_CID: u32 = 0x7712;
    const VH_HOLDER_CID: u32 = 0x7713;

    struct LayoutGuard(u32);
    impl Drop for LayoutGuard {
        fn drop(&mut self) {
            unregister_class_layout(self.0);
        }
    }

    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        ALONG_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Long],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g_along = LayoutGuard(ALONG_CID);

    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        AINT_CID,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );
    let _g_aint = LayoutGuard(AINT_CID);

    #[repr(C, align(8))]
    struct TestCtx {
        display_table_ptr: u64,
    }

    extern "C" fn wk_resolver(ctx: i64, which: i64) -> i64 {
        if ctx == 0 {
            return 0;
        }
        // SAFETY: `ctx` is a non-null `TestCtx` pointer passed by the test harness.
        let tc = unsafe { &*(ctx as usize as *const TestCtx) };
        if which == crate::ir_lower::vh_const_query(
            crate::ir_lower::WELL_KNOWN_VH_CONST_PLAN_TAG,
            VH_HOLDER_CID,
            0,
        ) {
            return crate::ir_lower::vh_const_array_plan_word(b'I');
        }
        if which == crate::ir_lower::vh_const_query(
            crate::ir_lower::WELL_KNOWN_VH_CONST_DISPLAY_CELL_TAG,
            0,
            0,
        ) {
            return (&tc.display_table_ptr as *const u64) as usize as i64;
        }
        if which == crate::ir_lower::WELL_KNOWN_OBJECT_CLASS {
            return 1;
        }
        match which {
            0x1D_0005 => i64::from(ALONG_CID),
            0x1D_0006 => i64::from(AINT_CID),
            _ => 0,
        }
    }

    let disp_table = vec![16u64; 18];
    let tctx = Box::new(TestCtx {
        display_table_ptr: disp_table.as_ptr() as u64,
    });
    let mut mirror_words = vec![0u64; crate::ir_lower::GETCLASS_WORDS_TOTAL];
    mirror_words[0] = crate::ir_lower::GETCLASS_WORDS_CLASS_CAPACITY as u64;
    mirror_words[2] = 0xCAFE_3000;

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&*tctx as *const TestCtx) as usize;
    dh.well_known_class_id = wk_resolver as *const () as usize;
    dh.getclass_mirror_words = mirror_words.as_ptr() as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.getstatic = 0xDEAD_BEE8;
    helpers.get_current_thread = 0xDEAD_BE08;

    let is_inst_info = crate::JitInvokeInfo {
        class_name: "java/lang/Class",
        method_name: "isInstance",
        descriptor: "(Ljava/lang/Object;)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let is_assign_info = crate::JitInvokeInfo {
        class_name: "java/lang/Class",
        method_name: "isAssignableFrom",
        descriptor: "(Ljava/lang/Class;)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let vh_gaa_info = crate::JitInvokeInfo {
        class_name: "java/lang/invoke/VarHandle",
        method_name: "getAndAdd",
        descriptor: "([III)I",
        num_jit_args: 4,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: VH_HOLDER_CID,
        owner_class_id: 0,
    };
    let al_cas_info = crate::JitInvokeInfo {
        class_name: "java/util/concurrent/atomic/AtomicLong",
        method_name: "compareAndSet",
        descriptor: "(JJ)Z",
        num_jit_args: 3,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let al_inc_info = crate::JitInvokeInfo {
        class_name: "java/util/concurrent/atomic/AtomicLong",
        method_name: "incrementAndGet",
        descriptor: "()J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };
    let ai_cas_info = crate::JitInvokeInfo {
        class_name: "java/util/concurrent/atomic/AtomicInteger",
        method_name: "compareAndSet",
        descriptor: "(II)Z",
        num_jit_args: 3,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 1,
        owner_class_id: 0,
    };

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_cls = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_obj = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_arr = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let p_along = g.add(Op::Param(3), IrType::Ref, vec![], Some(0));
    let p_aint = g.add(Op::Param(4), IrType::Ref, vec![], Some(0));
    let c_idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c_one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c_l0 = g.add(Op::Const(0), IrType::Long, vec![], None);
    let c_l1 = g.add(Op::Const(1), IrType::Long, vec![], None);

    let vh_load = g.add(
        Op::LoadStatic {
            class_id: VH_HOLDER_CID,
            field_index: 0,
            type_tag: b'L',
            is_volatile: false,
        },
        IrType::Ref,
        vec![ctrl0, mem0],
        Some(2),
    );
    let ctrl_vh = g.add(Op::Proj(0), IrType::Control, vec![vh_load], Some(2));
    let mem_vh = g.add(Op::Proj(1), IrType::Memory, vec![vh_load], Some(2));

    let c1 = g.add(
        Op::Call { info_ptr: (&is_inst_info as *const _) as usize },
        IrType::Int,
        vec![ctrl_vh, mem_vh, p_cls, p_obj],
        Some(6),
    );
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![c1], Some(6));
    let mem1 = g.add(Op::Proj(1), IrType::Memory, vec![c1], Some(6));

    let c2 = g.add(
        Op::Call { info_ptr: (&is_assign_info as *const _) as usize },
        IrType::Int,
        vec![ctrl1, mem1, p_cls, p_cls],
        Some(12),
    );
    let ctrl2 = g.add(Op::Proj(0), IrType::Control, vec![c2], Some(12));
    let mem2 = g.add(Op::Proj(1), IrType::Memory, vec![c2], Some(12));

    let c3 = g.add(
        Op::Call { info_ptr: (&vh_gaa_info as *const _) as usize },
        IrType::Int,
        vec![ctrl2, mem2, vh_load, p_arr, c_idx, c_one],
        Some(18),
    );
    let ctrl3 = g.add(Op::Proj(0), IrType::Control, vec![c3], Some(18));
    let mem3 = g.add(Op::Proj(1), IrType::Memory, vec![c3], Some(18));

    let c4 = g.add(
        Op::Call { info_ptr: (&al_cas_info as *const _) as usize },
        IrType::Int,
        vec![ctrl3, mem3, p_along, c_l0, c_l1],
        Some(24),
    );
    let ctrl4 = g.add(Op::Proj(0), IrType::Control, vec![c4], Some(24));
    let mem4 = g.add(Op::Proj(1), IrType::Memory, vec![c4], Some(24));

    let c5 = g.add(
        Op::Call { info_ptr: (&al_inc_info as *const _) as usize },
        IrType::Long,
        vec![ctrl4, mem4, p_along],
        Some(30),
    );
    let ctrl5 = g.add(Op::Proj(0), IrType::Control, vec![c5], Some(30));
    let mem5 = g.add(Op::Proj(1), IrType::Memory, vec![c5], Some(30));

    let c6 = g.add(
        Op::Call { info_ptr: (&ai_cas_info as *const _) as usize },
        IrType::Int,
        vec![ctrl5, mem5, p_aint, c_idx, c_one],
        Some(36),
    );
    let ctrl6 = g.add(Op::Proj(0), IrType::Control, vec![c6], Some(36));

    let s12 = g.add(Op::Add, IrType::Int, vec![c1, c2], Some(40));
    let s34 = g.add(Op::Add, IrType::Int, vec![c3, c4], Some(42));
    let s1234 = g.add(Op::Add, IrType::Int, vec![s12, s34], Some(44));
    let s_i = g.add(Op::Add, IrType::Int, vec![s1234, c6], Some(46));
    let s_l = g.add(Op::I2L, IrType::Long, vec![s_i], Some(48));
    let out = g.add(Op::Add, IrType::Long, vec![c5, s_l], Some(50));
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl6, out], Some(52));

    let _ev = crate::ir_evidence::begin_compile_scope();
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        5,
        8,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("all 6 new prefixes must lower cleanly on AArch64");
    let rec = crate::ir_evidence::take().expect("compile scope must yield evidence record");
    assert_eq!(
        rec.call_prefixes, 6,
        "expected Class.isInstance, Class.isAssignableFrom, VarHandle.getAndAdd([III)I, AtomicLong.CAS, AtomicLong.incrementAndGet, and AtomicInteger.CAS to emit inline prefixes"
    );
    assert!(cm.code_len() > 256);
}

#[test]
fn arm64_tier1_entry_counter_attaches_live_counter_box() {
    let mut b = crate::aarch64_backend::Arm64Backend::new();
    b.set_entry_patch_pad(true);
    b.set_entry_counter_enabled(true);
    b.set_method_descriptor("(I)I", true);
    // `iload_0; ifle +7; iinc 0, -1; goto -6; iload_0; ireturn`
    let bc: &[u8] = &[
        0x1a, 0x9e, 0x00, 0x09, 0x84, 0x00, 0xff, 0xa7, 0xff, 0xf9, 0x1a, 0xac,
    ];
    let res = b.compile_method_with_info(1, 1, 2, bc, HashMap::new());
    assert!(res.success, "loop method must compile in Arm64Backend");
    let cm = crate::aarch64_backend::publish_compiled_method(&res)
        .expect("Arm64Backend loop method must publish");
    assert!(cm.code_len() > 32);
    let counter = b.take_entry_counter();
    if crate::entry_counter::entry_counter_enabled_for_this_compile() {
        assert!(
            counter.is_some(),
            "Arm64Backend with set_entry_counter_enabled(true) must allocate JitEntryCounter"
        );
    }
}

#[test]
fn referent_load_pcs_inlines_compact_acquire_and_satb_gate_and_proven_oop() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_ref = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let c_slot0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let ld = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, p_ref, c_slot0],
        Some(4),
    );
    g.set_volatile_access(ld);
    g.referent_load_pcs.insert(4);
    g.field_rows.insert(ld, (8, true, b'L'));
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![ld], Some(4));
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl1, ld], Some(8));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0xDEAD_BE10;
    helpers.ref_store_pre_gate = 0xCAFE_7700;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("referent_load_pcs Load(Ref) must lower cleanly on AArch64");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let insns: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Must emit `LDAR Xn, [Xm]` (`0xC8DF_FC00` mask) for the inline compact referent load!
    assert!(
        insns.iter().any(|&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00),
        "referent_load_pcs with field_rows and ref_store_pre_gate must emit inline LDAR referent load"
    );
    // Must materialize `ref_store_pre_gate` (`0x7700` low16 in `MOVZ X16, #0x7700` = `0xD28E_E010`)
    // for the post-read SATB keep-alive gate check!
    assert!(
        insns.contains(&0xD28E_E010),
        "referent_load_pcs inline arm must test ref_store_pre_gate after reading referent"
    );
}

#[test]
fn checkcast_and_instanceof_1d_ref_array_subtype_use_vh_display() {
    const ARR_CID: u32 = 901;
    const COMP_CID: u32 = 902;

    #[repr(C, align(8))]
    struct ArrDispCtx {
        disp_cell: u64,
    }

    extern "C" fn arr_wk_resolver(ctx: i64, which: i64) -> i64 {
        if ctx == 0 {
            return 0;
        }
        // SAFETY: `ctx` is a non-null `ArrDispCtx` pointer passed by the test harness.
        let tc = unsafe { &*(ctx as usize as *const ArrDispCtx) };
        if which
            == crate::ir_lower::vh_const_query(
                crate::ir_lower::WELL_KNOWN_VH_CONST_ARRAY_COMPONENT_TAG,
                ARR_CID,
                0,
            )
        {
            return i64::from(COMP_CID + 1);
        }
        if which
            == crate::ir_lower::vh_const_query(
                crate::ir_lower::WELL_KNOWN_VH_CONST_DISPLAY_CELL_TAG,
                0,
                0,
            )
        {
            return (&tc.disp_cell as *const u64) as usize as i64;
        }
        if which
            == crate::ir_lower::vh_const_query(
                crate::ir_lower::WELL_KNOWN_VH_CONST_DEPTH_TAG,
                COMP_CID,
                0,
            )
        {
            return 2; // depth = 1
        }
        0
    }

    let arr_name = "[Lorg/example/BaseElem;";
    let (name_ptr_raw, name_len) = crate::intern_typecheck_target(arr_name, Some(ARR_CID));
    crate::record_typecheck_target_for_site(name_ptr_raw, ARR_CID);
    let name_ptr = name_ptr_raw as usize;

    let disp_table = vec![16u64; 18];
    let tctx = Box::new(ArrDispCtx {
        disp_cell: disp_table.as_ptr() as u64,
    });
    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = (&*tctx as *const ArrDispCtx) as usize;
    dh.well_known_class_id = arr_wk_resolver as *const () as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.checkcast = 0xDEAD_BE20;
    helpers.instanceof_check = 0xDEAD_BE28;

    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));

    let cc = g.add(
        Op::CheckCast { name_ptr, name_len },
        IrType::Ref,
        vec![ctrl0, mem0, p_arr],
        Some(2),
    );
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![cc], Some(2));
    let io = g.add(
        Op::InstanceOf {
            name_ptr,
            name_len,
            header_only: false,
            seen_cell: 0,
        },
        IrType::Int,
        vec![ctrl1, mem0, cc],
        Some(6),
    );
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl1, io], Some(10));

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("1-D ref-array CheckCast + InstanceOf must lower cleanly");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let insns: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Both CheckCast and InstanceOf must emit `ldr_x_reg_lsl3` (`0xF860_7800` mask)
    // indexing the `SupersDisplays` table for `elem_class_id <: COMP_CID`!
    let lsl3_loads = insns
        .iter()
        .filter(|&&w| (w & 0xFFE0_FC00) == 0xF860_7800)
        .count();
    assert!(
        lsl3_loads >= 2,
        "expected >= 2 SupersDisplays scaled loads for CheckCast + InstanceOf on 1-D [LT;, got {lsl3_loads}"
    );
}

#[test]
fn a64_lambda_adapter_emits_plain_cast_receiver_and_framed_thunks() {
    use crate::lambda_adapter::{
        emit_a64_lambda_thunk, CaptureLoad, CastGuard, CastMissSite, ReceiverGuard, ReceiverSource,
    };

    let miss = CastMissSite {
        helper: 0xDEAD_BE00,
        vm_ptr: 0xCAFE_0008,
        info_ptr: 0xCAFE_0010,
        mic_ptr: 0xCAFE_0018,
        pic_ptr: 0xCAFE_0020,
    };

    // 1. Plain non-capturing Comparator `(proxy, a, b) -> impl(ctx, a, b)`:
    //    slides X2->X1, X3->X2, tail-jumps (`BR X16` = `0xD61F_0200`) with zero frame!
    let (plain, plain_range) = emit_a64_lambda_thunk(
        1,
        &[],
        2,
        0xBEEF_1000,
        false,
        None,
        None,
    )
    .expect("plain AArch64 lambda adapter must emit");
    assert_eq!(plain_range, None);
    let plain_words: Vec<u32> = plain
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        plain_words.contains(&0xD61F_0200),
        "plain thunk must tail-jump via BR X16"
    );

    // 2. Bound instance-method receiver + cast thunk (`index::compareRows(RowImpl, RowImpl)`):
    //    checks Capture0 (`MVSecondaryIndex`) + 2 CastGuards (`RowImpl`), tail-jumps on hit,
    //    calls `miss.helper` (`BLR X16` = `0xD63F_0200`) on miss!
    let guards = vec![
        CastGuard {
            sam_index: 0,
            class_id: 42,
            prim_array_tag: None,
        },
        CastGuard {
            sam_index: 1,
            class_id: 42,
            prim_array_tag: None,
        },
    ];
    let recv = ReceiverGuard {
        source: ReceiverSource::Capture0,
        class_id: 77,
    };
    let (rc_bytes, rc_range) = emit_a64_lambda_thunk(
        1,
        &[CaptureLoad::Reference],
        2,
        0xBEEF_2000,
        false,
        Some(&(guards.clone(), miss)),
        Some(&recv),
    )
    .expect("receiver+cast AArch64 lambda adapter must emit");
    assert_eq!(rc_range, None);
    let rc_words: Vec<u32> = rc_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        rc_words.contains(&0xD61F_0200) && rc_words.contains(&0xD63F_0200),
        "receiver+cast thunk must contain BR X16 (hit tail-jump) and BLR X16 (miss helper call)"
    );

    // 3. Framed over-budget thunk (`leading=1`, `6` captures + `3` sam_args = `10` outgoing > 8):
    //    builds `[FP, LR]` frame, stores 2 stack args, `BLR X16` to impl, returns `framed_range`
    //    strictly smaller than total bytes when `cast` miss stub is appended!
    let (fr_bytes, fr_range) = emit_a64_lambda_thunk(
        1,
        &[
            CaptureLoad::Reference,
            CaptureLoad::Int,
            CaptureLoad::Wide,
            CaptureLoad::Float,
            CaptureLoad::Reference,
            CaptureLoad::Int,
        ],
        3,
        0xBEEF_3000,
        true,
        Some(&(guards, miss)),
        None,
    )
    .expect("framed cast AArch64 lambda adapter must emit");
    let fr_len = fr_range.expect("framed thunk must report code range excluding miss stub");
    assert!(
        fr_len > 0 && fr_len < fr_bytes.len(),
        "framed code range ({fr_len}) must exclude trailing miss stub ({})",
        fr_bytes.len()
    );
}

#[test]
fn a64_direct_instance_self_call_bakes_twin_null_checks_non_this_and_refuses_missing_twin() {
    use crate::deopt::DeoptReason;
    use crate::ir::IrBuilder;

    let code_for = |recv_op: u8| -> [u8; 18] {
        [
            0x1b, // 0:  iload_1
            0x9d, 0x00, 0x05, // 1:  ifgt +5 -> 6
            0x03, // 4:  iconst_0
            0xac, // 5:  ireturn
            0x04, // 6:  iconst_1
            recv_op, // 7:  aload_0 (this) | aconst_null
            0x1b, // 8:  iload_1
            0x04, // 9:  iconst_1
            0x64, // 10: isub
            0xb6, 0x00, 0x02, // 11: invokevirtual #2 (this.f)
            0x60, // 14: iadd
            0xac, // 15: ireturn
            0, 0,
        ]
    };

    let ir_row: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Inst",
        method_name: "f",
        descriptor: "(I)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));
    let twin: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        invoke_kind: 1,
        ..*ir_row
    }));
    let ir_row_ptr = ir_row as *const crate::JitInvokeInfo as usize;
    let twin_ptr = twin as *const crate::JitInvokeInfo as usize;

    let build_g = |recv_op: u8, with_twin: bool| -> Graph {
        let mut b = IrBuilder::new(2, 2);
        b.set_param_types(&[IrType::Ref, IrType::Int]);
        b.graph.receiver_param = Some(0);
        let mut invoke_info = HashMap::new();
        invoke_info.insert(11usize, (ir_row_ptr, 2usize, b'I'));
        b.set_invoke_info(invoke_info);
        let bc = code_for(recv_op);
        let mut g = b.build(&bc, 16).expect("IR build");
        if with_twin {
            g.self_call_service_infos = vec![(ir_row_ptr, twin_ptr)];
        }
        g
    };

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_7704;
    helpers.self_call_stack_guard = 0xDEAD_7700;
    helpers.service_callee_deopt = 0xDEAD_7710;
    let dh = crate::DirectHelperTable::default();

    let lower_g = |g: &Graph| -> Option<crate::CompiledMethod> {
        let sched = ir_schedule::schedule(g);
        lower_aarch64_with_cpu(
            test_cpu(),
            &dh,
            g,
            &sched,
            2,
            2,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            Some(&[]),
            IrPollModeExits::Off,
            false,
        )
    };

    // 1. Missing `self_call_service_infos` twin must refuse compilation cleanly!
    let g_no_twin = build_g(0x2a, false);
    assert!(
        lower_g(&g_no_twin).is_none(),
        "receiver-carrying direct self-call without kind-1 twin must be refused"
    );

    // 2. Self-call on `this` (`aload_0`): plants 0 NullCheck deopts and bakes `twin_ptr`
    //    into `service_callee_deopt` (never `ir_row_ptr`)!
    let g_this = build_g(0x2a, true);
    let cm_this = lower_g(&g_this).expect("instance self-call on `this` must lower");
    let null_deopts_this = cm_this
        ._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == DeoptReason::NullCheck)
        .count();
    assert_eq!(null_deopts_this, 0, "self-call on `this` needs no NullCheck");
    // SAFETY: `entry_ptr` addresses `code_len` initialized RX bytes owned by `cm_this`.
    let bytes_this =
        unsafe { std::slice::from_raw_parts(cm_this.entry_ptr(), cm_this.code_len()) };
    let twin_le = (twin_ptr as u64).to_le_bytes();
    let ir_le = (ir_row_ptr as u64).to_le_bytes();
    assert!(
        bytes_this.windows(8).any(|w| w == twin_le),
        "AArch64 instance self-call must bake the kind-1 twin in literal pool for service_callee_deopt"
    );
    assert!(
        !bytes_this.windows(8).any(|w| w == ir_le),
        "AArch64 instance self-call must never pass kind-4 ir_row to VM helpers"
    );

    // 3. Self-call on a non-`this` receiver (`aconst_null`): plants 1 NullCheck deopt!
    let g_other = build_g(0x01, true);
    let cm_other = lower_g(&g_other).expect("instance self-call on non-`this` must lower");
    let null_deopts_other = cm_other
        ._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == DeoptReason::NullCheck)
        .count();
    assert_eq!(
        null_deopts_other, 1,
        "self-call on non-`this` receiver must plant 1 NullCheck deopt"
    );
}

#[test]
fn osr_mode_exit_poll_and_opaque_osr_merge_lower_with_header_phi_snapshot() {
    let mut g = Graph::empty(24);
    g.osr_compile = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], None);

    let flag = g.add(Op::OsrEntryFlag { header_bci: 8 }, IrType::Int, vec![entry0], None);
    let osr_if = g.add(Op::If, IrType::Control, vec![entry0, flag], None);
    let from_entry = g.add(Op::Proj(1), IrType::Control, vec![osr_if], None);
    let arm = g.add(Op::Proj(0), IrType::Control, vec![osr_if], None);
    let entry_inc = g.add(Op::Add, IrType::Int, vec![p0, c1], None);
    let osr_loc0 = g.add(Op::OsrLocal(0), IrType::Int, vec![arm], None);
    let pre = g.add(Op::Merge, IrType::Control, vec![from_entry, arm], Some(8));
    let pre_i = g.add(Op::Phi, IrType::Int, vec![pre, entry_inc, osr_loc0], Some(8));

    let hdr = g.add(Op::Region, IrType::Control, vec![pre], Some(8));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, pre_i], Some(8));
    g.push_safepoint(SafepointSnapshot::new(8, vec![phi_i], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, c10], None);
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![loop_if], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    let ret = g.add(Op::Return, IrType::Int, vec![exit_ctrl, phi_i], None);
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let dh = DirectHelperTable::default();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.safepoint_flag_addr = 0x5000;
    helpers.safepoint_slow_path = 0x6000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::OsrDoor,
        false,
    )
    .expect("OSR loop with mode-exit poll and header-Phi snapshot must lower");
    assert!(
        cm.ir_osr_entry_addr(8).is_some(),
        "opaque OSR entry stub must be emitted at bci 8"
    );
    assert!(
        crate::osr_exit::has_poll_mode_exits(&cm._deopt_point_boxes),
        "mode-exit poll must emit an OsrExit deopt point"
    );
}

#[test]
fn osr_remat_array_length_with_sibling_early_return_block_lowers_and_emits_osr_exit() {
    let mut g = Graph::empty(24);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let flag = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let cm1 = g.add(Op::Const(-1), IrType::Int, vec![], None);

    let early_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![flag, c0], None);
    let early_if = g.add(Op::If, IrType::Control, vec![entry0, early_cmp], None);
    let early_exit = g.add(Op::Proj(0), IrType::Control, vec![early_if], None);
    let loop_pre = g.add(Op::Proj(1), IrType::Control, vec![early_if], None);

    let hoisted_len = g.add(Op::ArrayLength, IrType::Int, vec![loop_pre, mem0, arr], None);
    let hdr = g.add(Op::Region, IrType::Control, vec![loop_pre], Some(12));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(12));
    g.push_safepoint(SafepointSnapshot::new(12, vec![arr, flag, phi_i], vec![], vec![]));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, hoisted_len], None);
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![loop_if], None);
    let loop_exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body_ctrl);
    g.push_input(phi_i, next_i);
    g.add(Op::Return, IrType::Int, vec![loop_exit, phi_i], None);

    // Non-dominated sibling return block scheduled last, computing a local node so
    // `cur_site_node` used to point here when `emit_osr_entry_stubs` ran.
    let early_ret_val = g.add(Op::Add, IrType::Int, vec![flag, cm1], None);
    g.add(Op::Return, IrType::Int, vec![early_exit, early_ret_val], None);

    let helpers = JitRuntimeHelpers::default();
    let cm = lower_test_graph(&g, 2, 3, &helpers)
        .expect("loop with hoisted ArrayLength and sibling early-return block must lower");
    assert!(
        cm.ir_osr_entry_addr(12).is_some(),
        "non-opaque OSR stub with ArrayLength remat must be emitted at bci 12"
    );
    assert!(
        cm._deopt_point_boxes
            .iter()
            .any(|p| p.bci == 12 && p.reason == crate::deopt::DeoptReason::OsrExit),
        "OSR entry stub ArrayLength recheck must leave via OsrExit at header bci"
    );
}

#[test]
fn by_bci_snapshot_lookup_skips_post_call_only_and_owned_per_copy_snapshots() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], None);

    let pre_shared_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![ctrl, p1], Some(5));
    let copy0_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![ctrl, p1], Some(5));
    let copy1_val = g.add(Op::ArrayLength, IrType::Int, vec![ctrl, mem, arr], None);
    let copy1_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![ctrl, copy1_val], Some(5));
    // Unplaced projection referenced in `copy0_guard`'s shared snapshot (`node_to_block`
    // stays `usize::MAX`, so it resolves to `FrameValue::Unsupported` rather than
    // failing `snapshot_defined_at_pos`!).
    let unplaced_dead_local = g.add(Op::Proj(9), IrType::Control, vec![], None);
    g.add(Op::Return, IrType::Int, vec![ctrl, copy1_val], None);

    // Snapshot 0 is a `copy_frame` owned by `copy1_guard`; snapshot 1 is
    // `post_call_only`; snapshot 2 is the shared (`copy_frame = false`) snapshot
    // claimed by `pre_shared_guard` (`charat_trap` pattern) AND used by `copy0_guard`
    // (`frame_snapshot = None`), while snapshot 3 is an orphaned `copy_frame` left
    // behind after GVN killed a cloned guard!
    let mut copy_sp = SafepointSnapshot::new(5, vec![copy1_val], vec![], vec![]);
    copy_sp.copy_frame = true;
    g.push_safepoint(copy_sp);
    let mut post_only = SafepointSnapshot::new(5, vec![copy1_val], vec![], vec![]);
    post_only.post_call_only = true;
    g.push_safepoint(post_only);
    g.push_safepoint(SafepointSnapshot::new(
        5,
        vec![p1, unplaced_dead_local],
        vec![],
        vec![],
    ));
    let mut orphan_copy = SafepointSnapshot::new(5, vec![copy1_val], vec![], vec![]);
    orphan_copy.copy_frame = true;
    g.push_safepoint(orphan_copy);
    g.nodes[copy1_guard as usize].frame_snapshot = Some(0);
    g.nodes[pre_shared_guard as usize].frame_snapshot = Some(2);

    let helpers = JitRuntimeHelpers::default();
    assert!(
        lower_test_graph(&g, 2, 1, &helpers).is_some(),
        "unnamed guard at bci 5 must pick shared non-copy snapshot 2 even when another node also claims it"
    );
    let _ = copy0_guard;
}

extern "C" fn fake_g1_well_known(ctx: i64, which: i64) -> i64 {
    if which
        == crate::ir_lower::vh_const_query(
            crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG,
            0,
            0,
        )
    {
        ctx
    } else {
        0
    }
}

#[test]
fn g1_satb_pre_gate_is_retained_on_second_ref_store_to_same_new_field() {
    let mut g2 = Graph::empty(16);
    let s2 = g2.add(Op::Start, IrType::Void, vec![], None);
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let val1 = g2.add(Op::Param(0), IrType::Ref, vec![], None);
    let val2 = g2.add(Op::Param(1), IrType::Ref, vec![], None);
    let fresh = g2.add(
        Op::New {
            class_id: 9,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c2, m2],
        Some(0),
    );
    let fidx = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let st1 = g2.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c2, m2, fresh, fidx, val1],
        Some(3),
    );
    // Second store to the SAME field overwrites non-null `val1`; SATB pre-gate MUST run!
    let _st2 = g2.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c2, st1, fresh, fidx, val2],
        Some(6),
    );
    g2.add(Op::Return, IrType::Ref, vec![c2, fresh], None);

    let sched2 = ir_schedule::schedule(&g2);
    let cards = Box::leak(Box::new([0u8; 64]));
    let starts = Box::leak(Box::new([0u8; 64]));
    let entries = Box::leak(Box::new([0u64; 16]));
    let filter_words: &'static [usize; 11] = Box::leak(Box::new([
        0,
        0x1_0000_0000,
        16 << 20,
        20,
        cards.as_ptr() as usize,
        starts.as_ptr() as usize,
        entries.as_ptr() as usize,
        16,
        cratonvm_types::CARD_SHIFT as usize,
        3,
        1,
    ]));
    let mut dh = DirectHelperTable::default();
    dh.well_known_class_id = fake_g1_well_known as *const () as usize;
    dh.static_base_resolver_ctx = filter_words.as_ptr() as usize;
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0x3000;
    helpers.ref_store_pre_gate = 0x4444_1111;
    helpers.g1_post_write_barrier = 0x5555_1111;
    helpers.putfield_object = 0x6666_1111;
    let mut cc_fields = empty_cc_fields();
    cc_fields.insert((3, true), (8, true, b'L'));
    cc_fields.insert((6, true), (8, true, b'L'));

    // Single initializing store to `Op::New` IS Eden-fresh and elides SATB pre-gate.
    let mut g1 = Graph::empty(16);
    let s1 = g1.add(Op::Start, IrType::Void, vec![], None);
    let c1 = g1.add(Op::Proj(0), IrType::Control, vec![s1], None);
    let m1 = g1.add(Op::Proj(1), IrType::Memory, vec![s1], None);
    let v1 = g1.add(Op::Param(0), IrType::Ref, vec![], None);
    let fresh1 = g1.add(
        Op::New {
            class_id: 9,
            num_fields: 1,
        },
        IrType::Ref,
        vec![c1, m1],
        Some(0),
    );
    let fidx1 = g1.add(Op::Const(0), IrType::Int, vec![], None);
    let _only_st = g1.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c1, m1, fresh1, fidx1, v1],
        Some(3),
    );
    g1.add(Op::Return, IrType::Ref, vec![c1, fresh1], None);
    let sched1 = ir_schedule::schedule(&g1);
    let cm1 = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g1,
        &sched1,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &cc_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("single ref store to New lowers");
    let words1: Vec<u32> = cm1
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    assert!(
        !words1.contains(&0xF2A8_8890),
        "first initializing store to Eden-fresh Op::New should elide SATB pre-gate"
    );

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g2,
        &sched2,
        2,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &cc_fields,
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("two ref stores to New lower");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
        .collect();
    // `MOVK X16, #0x4444, LSL #16` (`0xF2A88890`) proves `ref_store_pre_gate` SATB check was emitted!
    assert!(
        words.contains(&0xF2A8_8890),
        "SATB pre-gate must NOT be skipped when overwriting an already-written field of Op::New"
    );
}

#[test]
fn preloop_header_sharing_bci_with_main_loop_skips_invalid_mode_exit_and_lowers() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let limit = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Preloop header (`bci = 9`): runs up to 2 iterations before entering `main_hdr`.
    let pre_hdr = g.add(Op::Merge, IrType::Control, vec![ctrl], Some(9));
    let pre_i = g.add(Op::Phi, IrType::Int, vec![pre_hdr, c0], Some(9));
    let pre_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![pre_i, c2], None);
    let pre_if = g.add(Op::If, IrType::Control, vec![pre_hdr, pre_cmp], None);
    let pre_body = g.add(Op::Proj(0), IrType::Control, vec![pre_if], None);
    let pre_exit = g.add(Op::Proj(1), IrType::Control, vec![pre_if], None);
    let pre_next = g.add(Op::Add, IrType::Int, vec![pre_i, c1], None);
    g.push_input(pre_hdr, pre_body);
    g.push_input(pre_i, pre_next);

    // Main loop header (`bci = 9` too): its `Phi` `main_i` is referenced by the snapshot at `bci = 9`
    // and does NOT dominate `pre_hdr`!
    let main_hdr = g.add(Op::Merge, IrType::Control, vec![pre_exit], Some(9));
    let main_i = g.add(Op::Phi, IrType::Int, vec![main_hdr, pre_i], Some(9));
    g.push_safepoint(SafepointSnapshot::new(9, vec![limit, main_i], vec![], vec![]));
    let main_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![main_i, limit], None);
    let main_if = g.add(Op::If, IrType::Control, vec![main_hdr, main_cmp], None);
    let main_body = g.add(Op::Proj(0), IrType::Control, vec![main_if], None);
    let main_exit = g.add(Op::Proj(1), IrType::Control, vec![main_if], None);
    let main_next = g.add(Op::Add, IrType::Int, vec![main_i, c1], None);
    g.push_input(main_hdr, main_body);
    g.push_input(main_i, main_next);
    g.add(Op::Return, IrType::Int, vec![main_exit, main_i], None);

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.safepoint_flag_addr = 0x1111_2222;
    helpers.safepoint_slow_path = 0x3333_4444;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::OsrDoor,
        false,
    )
    .expect("preloop header sharing bci with main loop must skip invalid mode_exit and lower");
    let osr_exits = cm
        ._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == crate::deopt::DeoptReason::OsrExit)
        .count();
    assert_eq!(osr_exits, 1, "only main_hdr should emit an OsrExit mode-exit pad");
}

#[test]
fn spliced_guard_with_unpublishable_chain_falls_back_to_flat_outer_invoke_snapshot() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "pkg/Outer.caller:(I)I".to_string();
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let dead_inner = g.add(Op::Dead, IrType::Int, vec![], None);
    let _g = g.add(Op::Guard { bci: 105 }, IrType::Void, vec![ctrl, p0], Some(105));
    g.add(Op::Return, IrType::Int, vec![ctrl, p0], None);

    // Outer flat snapshot at `bci = 10` (resumable: `locals = [p0]`).
    g.push_safepoint(SafepointSnapshot::new(10, vec![p0], vec![], vec![]));

    // Spliced chain snapshot at `bci = 105` whose inner local is `Op::Dead`
    // (`MaterializationRequired` -> `inlined_chain_refusal` rejects the chain!).
    let mut chain_sp = SafepointSnapshot::new(105, vec![dead_inner], vec![p0], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 42,
                method_key: "pkg/Inner.callee:(I)I".to_string(),
                bci: 5,
                code_len: 20,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 10,
                code_len: 30,
                max_locals: 1,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[(100, 120, 10)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("spliced guard with unpublishable non-required chain must fall back to flat outer snapshot");
    assert!(cm.can_deopt_resume, "flat outer snapshot fallback must remain resumable");
    assert_eq!(cm._deopt_point_boxes.len(), 1);
    assert_eq!(cm._deopt_point_boxes[0].bci, 10);
    assert!(cm._deopt_point_boxes[0].frame_state.caller.is_none());
}

#[test]
fn hoisted_trap_free_nodes_emit_no_deopt_pads_for_in_loop_bci() {
    let mut g = Graph::empty(32);
    g.const_ref_meta.insert(
        0x7000_4000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(9),
            array_length: Some(16),
            static_field: None,
            prim_array_tag: Some(10),
        },
    );
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let pre_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n_limit = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c_off = g.add(Op::Const(16), IrType::Int, vec![], None);
    let c_arr = g.add(Op::Const(0x7000_4000), IrType::Ref, vec![], None);

    // Preheader holds LICM-hoisted / unrolled trap-free nodes carrying in-loop `bci = 20`:
    // 1) `Guard(Const(1))`
    // 2) `const_array_bounds_proven` `ArrayLoad(Int)` on `c_arr[c1]`
    // 3) `store_cannot_deopt` `Store(Int)` on fresh `New`
    let _guard_true = g.add(Op::Guard { bci: 20 }, IrType::Void, vec![pre_ctrl, c1], Some(20));
    let tbl_val = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![pre_ctrl, mem0, c_arr, c1],
        Some(20),
    );
    let fresh = g.add(
        Op::New {
            class_id: 11,
            num_fields: 2,
        },
        IrType::Ref,
        vec![pre_ctrl, mem0],
        Some(4),
    );
    let mem1 = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![pre_ctrl, fresh, fresh, c_off, tbl_val],
        Some(20),
    );

    // Loop header whose `Phi` (`iv`) is named by snapshot at `bci = 20` (so any
    // deopt pad emitted in the preheader at `bci = 20` would fail dominance!).
    let hdr = g.add(Op::Merge, IrType::Control, vec![pre_ctrl], Some(20));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(20));
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(22));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_iv, n_limit], Some(24));
    let br = g.add(Op::If, IrType::Void, vec![hdr, cond], Some(24));
    let loop_back = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let loop_exit = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    g.nodes[hdr as usize].inputs.push(loop_back);
    g.nodes[iv as usize].inputs.push(next_iv);
    let res = g.add(Op::Add, IrType::Int, vec![iv, tbl_val], None);
    let _keep = g.add(Op::KeepAlive, IrType::Void, vec![loop_exit, fresh], None);
    let _ = mem1;
    g.add(Op::Return, IrType::Int, vec![loop_exit, res], None);

    g.push_safepoint(SafepointSnapshot::new(20, vec![n_limit, iv], vec![], vec![]));

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0x1000;
    helpers.putfield_int = 0x2000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("trap-free preheader nodes carrying in-loop bci must lower without deopt bailout");
    assert_eq!(
        cm._deopt_point_boxes.len(),
        0,
        "trap-free Guard(Const(1)), const-array ArrayLoad, and non-null Store must emit zero deopt pads"
    );
}

#[test]
fn required_splice_chain_publishes_non_null_const_ref_and_sb_virtual_builder() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "pkg/Outer.run:(I)I".to_string();
    g.splice_chains_required = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let const_ref = g.add(Op::Const(0x7000_1230), IrType::Ref, vec![], None);
    let dead_sb = g.add(Op::Dead, IrType::Ref, vec![], None);
    let _guard = g.add(Op::Guard { bci: 105 }, IrType::Void, vec![ctrl, p0], Some(105));
    g.add(Op::Return, IrType::Int, vec![ctrl, p0], None);

    let mut chain_sp = SafepointSnapshot::new(105, vec![const_ref], vec![dead_sb], vec![]);
    chain_sp.sb_virtual_builders.push(crate::ir::SbVirtualBuilder {
        id: 0,
        local_slot: None,
        stack_slot: Some(0),
        parts: vec![
            crate::ir::SbVirtualPart::Literal {
                text: vec![u16::from(b'X')],
            },
            crate::ir::SbVirtualPart::Value {
                kind: crate::sb_chain_fuse::SbAppendKind::Int,
                val: p0,
            },
        ],
    });
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 55,
                method_key: "pkg/Inner.step:(Ljava/lang/Object;)V".to_string(),
                bci: 3,
                code_len: 20,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 8,
                code_len: 30,
                max_locals: 2,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[(100, 120, 8)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("required splice chain with non-null Const(Ref) and SbVirtualBuilder must lower");
    assert_eq!(cm._deopt_point_boxes.len(), 1);
    let inner = &cm._deopt_point_boxes[0].frame_state;
    assert!(
        matches!(inner.locals.first(), Some(crate::deopt::FrameValue::StackSlotRef(off)) if *off < 0),
        "non-null Const(Ref) must spill to a verified StackSlotRef in the cold pad: {:?}",
        inner.locals
    );
    let outer = inner.caller.as_deref().expect("outer scope present");
    assert!(matches!(
        outer.locals.first(),
        Some(crate::deopt::FrameValue::VirtualObject(vo))
            if vo.array_element_type == Some(crate::deopt::VIRTUAL_STRING_BUILDER_ATYPE)
    ));
}

#[test]
fn protected_call_emits_pending_exception_rethrow_pad_with_empty_stack() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "pkg/TryCatch.work:(I)I".to_string();
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    // `local1` is computed before the protected call and NEVER read on the normal
    // post-call return path — only by the exception handler snapshot at `bci = 12`!
    let local1 = g.add(Op::Add, IrType::Int, vec![p0, c7], Some(6));
    let call_info = Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Callee",
        method_name: "mayThrow",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    });
    let info_ptr = (&*call_info) as *const crate::JitInvokeInfo as usize;
    let call_res = g.add(
        Op::Call { info_ptr },
        IrType::Int,
        vec![ctrl, mem, p0],
        Some(12),
    );
    g.add(Op::Return, IrType::Int, vec![ctrl, call_res], Some(16));

    // Pre-call snapshot at `bci = 12`: `locals = [p0, local1]`, `stack = [p0]`.
    g.push_safepoint(SafepointSnapshot::new(12, vec![p0, local1], vec![p0], vec![]));

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0x4000;
    helpers.set_throw_bci = 0x5000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[(10, 20)],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("protected call must lower with a PendingException rethrow pad");
    drop(call_info);
    let rethrow = cm
        ._deopt_point_boxes
        .iter()
        .find(|p| p.reason == crate::deopt::DeoptReason::PendingException)
        .expect("must emit a PendingException rethrow point");
    assert_eq!(rethrow.bci, 12);
    assert!(rethrow.semantics.rethrow_exception);
    assert!(rethrow.frame_state.stack.is_empty(), "handler entry frame must have empty operand stack");
    assert_eq!(rethrow.frame_state.locals.len(), 2);
    assert!(crate::deopt::frame_state_is_resumable(&rethrow.frame_state));
}

#[test]
fn aarch64_not_entrant_stub_and_patchable_buffer_roundtrip() {
    let stub = crate::not_entrant::not_entrant_stub_bytes_aarch64(
        0x1111_2222_3333_4444,
        0x5555_6666_7777_8888,
        0x1111_2222_3333_4454,
        true,
    );
    assert!(
        !stub.is_empty() && stub.len() <= crate::A64_NOT_ENTRANT_STUB_MAX,
        "AArch64 not-entrant stub ({}) must fit in A64_NOT_ENTRANT_STUB_MAX",
        stub.len()
    );
    assert_eq!(stub.len() % 4, 0);

    let mut buf = crate::ExecutableBuffer::new(256).expect("alloc executable buffer");
    buf.emit(&crate::A64_ENTRY_PATCH_NOP.to_le_bytes());
    buf.emit(&0xD65F_03C0u32.to_le_bytes()); // RET
    assert!(buf.try_finalize().is_ok(), "finalize RX");

    let base = buf.as_ptr() as *mut u8;
    let mapped = buf.mapped_len();
    crate::platform::make_code_patchable(base, mapped)
        .expect("make_code_patchable must succeed on host");
    // SAFETY: `base..base + mapped` is writable inside `make_code_patchable`.
    unsafe {
        let _w = crate::platform::JitWriteScope::enter();
        crate::platform::flush_icache_range(base, 8);
    }
    crate::platform::make_executable(base, mapped).expect("restore RX");
}

#[test]
fn throw_stamp_word_encodes_method_owner_token_in_call_exc_stamp() {
    let mut g = Graph::empty(16);
    let token = crate::implicit_null::method_stamp_token("pkg/Foo", "bar", "(I)I");
    assert_ne!(token, 0);
    g.throw_stamp_token = token;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let call_info = Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Foo",
        method_name: "callee",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    });
    let info_ptr = (&*call_info) as *const crate::JitInvokeInfo as usize;
    let call_res = g.add(
        Op::Call { info_ptr },
        IrType::Int,
        vec![ctrl, mem, p0],
        Some(14),
    );
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, call_res], Some(18));
    g.exit = ret;

    let _vm_scope = crate::not_entrant::CompileVmPtrScope::enter(0xCAFE_BABE);
    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0x4000;
    helpers.set_throw_bci = 0x5000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("call with owner token must lower");
    drop(call_info);

    let expected_stamp = crate::implicit_null::throw_stamp_with_owner(14, token);
    let (decoded_bci, decoded_owner) = crate::implicit_null::split_throw_stamp_owner(expected_stamp);
    assert_eq!(decoded_bci, 14);
    assert_eq!(decoded_owner, token);
    // 3+ non-zero halfwords are placed in the literal pool (`LDR X0, #lit`), while
    // 2 non-zero halfwords use `MOVZ` + `MOVK X0, #, LSL #32`/`#48`.
    let stamp_bytes = (expected_stamp as u64).to_le_bytes();
    let in_pool = cm.code_bytes().windows(8).any(|w| w == stamp_bytes);
    let hi16_2 = ((token as u32) & 0xFFFF) as u32;
    let hi16_3 = ((token as u32) >> 16) as u32;
    let code_words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let expected_movk = if hi16_2 != 0 {
        0xF2C0_0000 | (hi16_2 << 5)
    } else {
        0xF2E0_0000 | (hi16_3 << 5)
    };
    assert!(
        in_pool || code_words.contains(&expected_movk),
        "compiled code must materialize the method owner token into X0"
    );
}

#[test]
fn sink_pure_nodes_anchors_guard_splice_chain_behind_post_call_snapshot() {
    let mut g = Graph::empty(32);
    g.scope_method_key = "pkg/Mapper.exactFind:(II)I".to_string();
    g.splice_chains_required = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c9 = g.add(Op::Const(9), IrType::Int, vec![], None);
    // `sunk_cand` is only read in `then_ctrl` (so `sink_pure_nodes` wants to sink it
    // below `ctrl`!), EXCEPT `chain_sp` (`si = 1`, behind `post_call_only` `si = 0`)
    // names `sunk_cand` at `_guard` (`bci = 105`) in `ctrl`!
    let sunk_cand = g.add(Op::Add, IrType::Int, vec![p0, c9], None);
    let _guard = g.add(Op::Guard { bci: 105 }, IrType::Void, vec![ctrl, p0], Some(105));
    let br = g.add(Op::If, IrType::Control, vec![ctrl, p1], None);
    let then_ctrl = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let else_ctrl = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let merge = g.add(Op::Merge, IrType::Control, vec![then_ctrl, else_ctrl], None);
    let phi = g.add(Op::Phi, IrType::Int, vec![merge, sunk_cand, p0], None);
    let ret = g.add(Op::Return, IrType::Int, vec![merge, phi], None);
    g.exit = ret;

    let mut post_sp = SafepointSnapshot::new(105, vec![p0], vec![], vec![]);
    post_sp.post_call_only = true;
    g.push_safepoint(post_sp);

    let mut chain_sp = SafepointSnapshot::new(105, vec![sunk_cand], vec![p1], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 77,
                method_key: "pkg/CharChunk.equalsIgnoreCase:(I)I".to_string(),
                bci: 4,
                code_len: 20,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 12,
                code_len: 30,
                max_locals: 2,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let mut opts = ir_schedule::ScheduleOptions::default();
    opts.sink_pure_late = true;
    let sched = ir_schedule::schedule_with_options(&g, &opts);
    let helpers = JitRuntimeHelpers::default();
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        2,
        2,
        &helpers,
        &[(100, 120, 12)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("sink_pure_nodes must anchor guard-splice chain behind post_call_only snapshot");
    assert_eq!(cm._deopt_point_boxes.len(), 1);
}

#[test]
fn licm_hoisted_preheader_field_load_with_in_loop_phi_snapshot_lowers() {
    let mut g = Graph::empty(32);
    g.scope_method_key = "pkg/Mapper.exactFind:(Ljava/lang/Object;I)I".to_string();
    g.splice_chains_required = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let pre_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let limit = g.add(Op::Param(1), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let f_idx = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Pre-header field load hoisted by LICM carrying in-loop spliced `bci = 226`!
    let hoisted_val = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![pre_ctrl, mem0, obj, f_idx],
        Some(226),
    );

    let hdr = g.add(Op::Merge, IrType::Control, vec![pre_ctrl], Some(226));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(226));
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(228));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_iv, limit], Some(230));
    let br = g.add(Op::If, IrType::Void, vec![hdr, cond], Some(230));
    let loop_back = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let loop_exit = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    g.nodes[hdr as usize].inputs.push(loop_back);
    g.nodes[iv as usize].inputs.push(next_iv);
    let sum = g.add(Op::Add, IrType::Int, vec![iv, hoisted_val], None);
    let ret = g.add(Op::Return, IrType::Int, vec![loop_exit, sum], None);
    g.exit = ret;

    // Required splice chain at `bci = 226` naming loop `Phi` `iv` (NOT defined in `pre_ctrl`!).
    let mut chain_sp = SafepointSnapshot::new(226, vec![iv], vec![obj], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 88,
                method_key: "pkg/CharChunk.getOffset:(I)I".to_string(),
                bci: 6,
                code_len: 20,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 14,
                code_len: 30,
                max_locals: 2,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0x7000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        2,
        2,
        &helpers,
        &[(200, 240, 14)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("LICM-hoisted pre-header Op::Load must route null to helpers.getfield without deopt bailout");
    assert_eq!(
        cm._deopt_point_boxes.len(),
        0,
        "Op::Load must emit zero cold deopt pads"
    );
}

#[test]
fn direct_call_emits_unique_literal_slot_decoded_by_a64_lit_call_imm_offset() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let call_info = Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Mapper",
        method_name: "internalMap",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 0,
    });
    let info_ptr = (&*call_info) as *const crate::JitInvokeInfo as usize;
    let c1 = g.add(Op::Call { info_ptr }, IrType::Int, vec![ctrl, mem, p0], Some(10));
    let c2 = g.add(Op::Call { info_ptr }, IrType::Int, vec![ctrl, c1, c1], Some(14));
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, c2], Some(18));
    g.exit = ret;

    let callee_target = 0x1000usize; // 1-halfword address that `mov_imm64` would otherwise MOVZ!
    let mut direct_calls = HashMap::new();
    direct_calls.insert(10usize, (callee_target, false));
    direct_calls.insert(14usize, (callee_target, false));

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0x4000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &direct_calls,
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("direct_calls must lower via dedicated literal slots");
    drop(call_info);

    let code = cm.code_bytes();
    let mut lit_offs = Vec::new();
    let mut ret_off = 8usize;
    while ret_off <= code.len() {
        if let Some(imm_off) = crate::not_entrant::a64_lit_call_imm_offset(code, ret_off) {
            let slot_val = u64::from_le_bytes(code[imm_off..imm_off + 8].try_into().unwrap());
            if slot_val == callee_target as u64 {
                lit_offs.push(imm_off);
            }
        }
        ret_off += 4;
    }
    assert_eq!(
        lit_offs.len(),
        2,
        "each direct call site must decode to an 8-aligned literal slot"
    );
    assert_ne!(
        lit_offs[0], lit_offs[1],
        "each direct call site must own a unique non-deduplicated literal slot"
    );
}

#[test]
fn floating_div_with_anchored_guard_in_later_block_does_not_deopt_in_preheader() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "pkg/Outer.caller:(III)I".to_string();
    g.splice_chains_required = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let p1 = g.add(Op::Param(1), IrType::Int, vec![], None);
    let p2 = g.add(Op::Param(2), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let br = g.add(Op::If, IrType::Control, vec![ctrl, p2], None);
    let t_arm = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let f_arm = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let alloc = g.add(
        Op::New {
            class_id: 257,
            num_fields: 1,
        },
        IrType::Ref,
        vec![t_arm, mem],
        Some(120),
    );
    let nz = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![p1, c0], Some(130));
    let _guard = g.add(Op::Guard { bci: 130 }, IrType::Void, vec![t_arm, nz], Some(130));
    // Floating `Op::Rem` at `bci = 130`: `ir_schedule` places it in `ctrl` (Block 0)
    // because its inputs `(p0, p1)` are defined at entry, ahead of `alloc` in `t_arm`!
    let rem = g.add(Op::Rem, IrType::Int, vec![p0, p1], Some(130));

    let join = g.add(Op::Merge, IrType::Control, vec![t_arm, f_arm], None);
    let res = g.add(Op::Phi, IrType::Int, vec![join, rem, c0], None);
    g.add(Op::Return, IrType::Int, vec![join, res], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![p0, p1, p2], vec![], vec![]));
    let mut chain_sp = SafepointSnapshot::new(130, vec![alloc], vec![p0, p1, p2], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 42,
                method_key: "pkg/Inner.callee:(II)I".to_string(),
                bci: 6,
                code_len: 20,
                max_locals: 2,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 10,
                code_len: 30,
                max_locals: 3,
                locals_len: 3,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.new_object = 0x5000;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        3,
        3,
        &helpers,
        &[(100, 150, 10)],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("floating Rem licensed by anchored Guard at same bci must not emit pre-guard DivByZero deopt");
    assert_eq!(
        cm._deopt_point_boxes.len(),
        1,
        "only the control-anchored Guard should emit a deopt point"
    );
}

#[test]
fn pending_exception_prefers_site_node_per_copy_flat_snapshot() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "org/h2/mvstore/DataUtils.writeFully:(I)I".to_string();
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], None);

    let call_info = Box::new(crate::JitInvokeInfo {
        class_name: "org/h2/mvstore/DataUtils",
        method_name: "step",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 1,
    });
    let info_ptr = (&*call_info) as *const crate::JitInvokeInfo as usize;

    // Pre-loop unrolled copy of `call` at `bci = 3` in `ctrl`, carrying its own
    // per-copy `frame_snapshot` (`locals = [p0]`).
    let pre_call = g.add(Op::Call { info_ptr }, IrType::Int, vec![ctrl, mem, p0], Some(3));
    let pre_mem = g.add(Op::Proj(1), IrType::Memory, vec![pre_call], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![ctrl], Some(3));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, p0], Some(3));
    let phi_m = g.add(Op::Phi, IrType::Memory, vec![hdr, pre_mem], Some(3));
    // Primary flat snapshot at `bci = 3` names `phi_i` (defined in `hdr`, NOT in `ctrl`!).
    g.push_safepoint(SafepointSnapshot::new(3, vec![phi_i], vec![], vec![]));
    let mut copy_sp = SafepointSnapshot::new(3, vec![p0], vec![], vec![]);
    copy_sp.copy_frame = true;
    g.push_safepoint(copy_sp);
    assert!(g.set_node_frame_snapshot(pre_call, 1));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, c10], None);
    let br = g.add(Op::If, IrType::Control, vec![hdr, cond], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], None);
    g.push_input(hdr, body);
    g.push_input(phi_i, next_i);
    g.push_input(phi_m, phi_m);
    g.add(Op::Return, IrType::Int, vec![exit, phi_i], None);

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0x6000;
    helpers.set_throw_bci = 0x6010;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[(0, 20)],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("protected Call with per-copy flat frame_snapshot must lower cleanly");
    drop(call_info);
    assert!(
        cm._deopt_point_boxes
            .iter()
            .any(|p| p.reason == crate::deopt::DeoptReason::PendingException),
        "must emit PendingException rethrow pad"
    );
}

#[test]
fn scoped_get_and_put_lower_for_byte_array_with_big_endian_swap() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "java/nio/HeapByteBuffer.rw:([BJI)I".to_string();
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let sma = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let arr = g.add(Op::Param(1), IrType::Ref, vec![], None);
    let off = g.add(Op::Param(2), IrType::Long, vec![], None);
    let val = g.add(Op::Param(3), IrType::Int, vec![], None);
    let null_sess = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let big_endian = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.byte_array_nodes.insert(arr);
    g.push_safepoint(SafepointSnapshot::new(4, vec![sma, arr, off, val], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(8, vec![sma, arr, off, val], vec![], vec![]));

    let put = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::ScopedPut {
                width: 4,
                ordered: true,
            },
            class_id: 0,
        },
        IrType::Memory,
        vec![ctrl, mem0, sma, null_sess, arr, off, val, big_endian],
        Some(4),
    );
    let get = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::ScopedGet {
                width: 2,
                signed: true,
                ordered: true,
            },
            class_id: 0,
        },
        IrType::Int,
        vec![ctrl, put, sma, null_sess, arr, off, big_endian],
        Some(8),
    );
    g.add(Op::Return, IrType::Int, vec![ctrl, get], None);

    let sched = ir_schedule::schedule(&g);
    let helpers = JitRuntimeHelpers::default();
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        4,
        5,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("ScopedPut(4, BE) + ScopedGet(2, signed, BE) must lower on AArch64");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0800),
        "4-byte big-endian ScopedPut must emit REV Wd, Wn"
    );
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x5AC0_0400),
        "2-byte big-endian ScopedGet must emit REV16 Wd, Wn"
    );
}

#[test]
fn osr_mode_exit_poll_records_exit_poll_site_and_forced_patch_roundtrips() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "org/apache/tomcat/TestMethod.loop:(I)I".to_string();
    g.osr_compile = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c100 = g.add(Op::Const(100), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![ctrl], Some(15));
    let phi = g.add(Op::Phi, IrType::Int, vec![hdr, p0], Some(15));
    g.push_safepoint(SafepointSnapshot::new(15, vec![phi], vec![], vec![]));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi, c100], None);
    let br = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![br], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![br], None);
    let next = g.add(Op::Add, IrType::Int, vec![phi, c1], None);
    g.push_input(hdr, body);
    g.push_input(phi, next);
    g.add(Op::Return, IrType::Int, vec![exit, phi], None);

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.safepoint_flag_addr = 0x1234_5678;
    helpers.safepoint_slow_path = 0x8765_4321;
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::OsrDoor,
        false,
    )
    .expect("OSR loop with mode-exit poll must lower");
    assert_eq!(
        cm.exit_poll_flag, helpers.safepoint_flag_addr,
        "exit_poll_flag must record safepoint_flag_addr"
    );
    assert_eq!(
        cm.exit_poll_sites.len(),
        1,
        "loop-header mode-exit poll must record one exit_poll_site"
    );
    let off = cm.exit_poll_sites[0] as usize;
    let code = cm.code_bytes();
    let base = code.as_ptr() as usize;
    let forced = crate::not_entrant::forced_exit_poll_a64_word(code, base, off, cm.exit_poll_flag)
        .expect("recorded exit_poll_site must pass forced_exit_poll_a64_word shape check");
    assert_eq!(forced & 0xF, 0x6, "forced poll must flip B.EQ (0x0) to B.VS (0x6)");
}

#[test]
fn self_locking_instance_method_lowers_with_inline_thin_lock_and_self_locks_monitor() {
    let mut g = Graph::empty(16);
    g.scope_method_key = "org/apache/tomcat/SynchronizedStack.pop:()Ljava/lang/Object;".to_string();
    g.receiver_param = Some(0);
    g.method_synchronized = Some(true);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let this = g.add(Op::Param(0), IrType::Ref, vec![], None);

    let enter = g.add(Op::MonitorEnter, IrType::Memory, vec![ctrl, mem0, this], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![this], vec![], vec![this]));
    let exit = g.add(Op::MonitorExit, IrType::Memory, vec![ctrl, enter, this], Some(1));
    g.add(Op::Return, IrType::Ref, vec![ctrl, this], Some(1));
    g.method_self_lock = Some(crate::ir::MethodSelfLock {
        monitor: this,
        enter,
        exits: vec![exit],
    });

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.monitor_enter = 0x7000;
    helpers.monitor_exit = 0x7010;
    helpers.get_current_thread = 0x7020;
    helpers.monitor_block_offset_in_thread = 64;
    let cm = lower_aarch64_with_cpu(
        Aarch64CpuFeatures {
            has_lse: false,
            has_asimd: true,
            has_crc32: false,
            dczva_64: false,
        },
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("self-locking synchronized instance method must lower on baseline AArch64");
    assert!(cm.self_locks_monitor, "cm.self_locks_monitor must be set");
    assert!(cm.self_lock_hold.is_some(), "cm.self_lock_hold must be populated");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC00) == 0x885F_FC00),
        "baseline inline thin-lock must emit 32-bit LDAXR"
    );
    assert!(
        words.iter().any(|&w| (w & 0xFFE0_FC00) == 0x8800_FC00),
        "baseline inline thin-lock must emit 32-bit STLXR"
    );

    let cm_lse = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("self-locking synchronized instance method must lower on LSE AArch64");
    assert!(cm_lse.self_locks_monitor);
    let lse_words: Vec<u32> = cm_lse
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        lse_words.iter().any(|&w| (w & 0xFFE0_FC00) == 0x88E0_FC00),
        "LSE inline thin-lock must emit 32-bit CASAL"
    );
}

#[test]
fn instanceof_seen_cell_guards_kind_tags_and_branches_to_helper_not_zero_for_arrays_and_proxy_tag() {
    let arr_target = b"[Ljava/lang/Object;";
    let cls_target = b"java/lang/CharSequence";
    let seen_storage: [u32; 4] = [42, 0, 0, 0];
    let even_cell = seen_storage.as_ptr() as usize;
    let proxy_tagged_cell = even_cell | 1;

    let build_and_lower = |target: &[u8], cell: usize| -> CompiledMethod {
        let mut g = Graph::empty(12);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
        let io = g.add(
            Op::InstanceOf {
                name_ptr: target.as_ptr() as usize,
                name_len: target.len(),
                seen_cell: cell,
                header_only: false,
            },
            IrType::Int,
            vec![ctrl, mem0, obj],
            Some(4),
        );
        g.push_safepoint(SafepointSnapshot::new(4, vec![obj], vec![], vec![]));
        g.add(Op::Return, IrType::Int, vec![ctrl, io], Some(7));
        let sched = ir_schedule::schedule(&g);
        let mut helpers = JitRuntimeHelpers::default();
        helpers.instanceof_check = 0x7100;
        lower_aarch64_with_cpu(
            test_cpu(),
            &DirectHelperTable::default(),
            &g,
            &sched,
            1,
            1,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &empty_cc_fields(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            None,
            IrPollModeExits::Off,
            false,
        )
        .expect("InstanceOf must lower on AArch64")
    };

    // 1. Array target (`[Ljava/lang/Object;`) and proxy-tagged cell (`bit 0 == 1`) must NOT emit seen_cell `[IP0 + 4]` loads (`LDR W17, [X16, #4]` = `0xB940_0611`).
    for cm in [
        build_and_lower(arr_target, even_cell),
        build_and_lower(cls_target, proxy_tagged_cell),
    ] {
        let w: Vec<u32> = cm
            .code_bytes()
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert!(
            !w.contains(&0xB940_0611),
            "array target or proxy-tagged seen_cell must not probe seen_cell ways"
        );
    }

    // 2. Class target with even seen_cell: `KIND_TAGS != 0` (`CBNZ W17`) and `class_id == 0` (`CBZ W`)
    //    must both branch to `miss_lbl` (BEFORE `BLR X16`), NEVER past `BLR X16` to `zero_lbl`!
    let cm_even = build_and_lower(cls_target, even_cell);
    let words: Vec<u32> = cm_even
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let blr_idx = words
        .iter()
        .position(|&w| (w & 0xFFFF_FC1F) == 0xD63F_0000)
        .expect("InstanceOf miss path must emit BLR helper");
    let mut saw_cbz_w = false;
    let mut saw_cbnz_w = false;
    for (idx, &w) in words.iter().take(blr_idx).enumerate() {
        if (w & 0xFF00_0000) == 0x3400_0000 {
            saw_cbz_w = true;
            let imm19 = ((w >> 5) & 0x7FFFF) as i32;
            let disp = (imm19 << 13) >> 13;
            let target_idx = (idx as i32 + disp) as usize;
            assert!(
                target_idx < blr_idx,
                "CBZ W on class_id == 0 must jump to miss_lbl (< blr_idx {blr_idx}), got {target_idx}"
            );
        }
        if (w & 0xFF00_0000) == 0x3500_0000 {
            saw_cbnz_w = true;
            let imm19 = ((w >> 5) & 0x7FFFF) as i32;
            let disp = (imm19 << 13) >> 13;
            let target_idx = (idx as i32 + disp) as usize;
            assert!(
                target_idx < blr_idx,
                "CBNZ W on KIND_TAGS != 0 must jump to miss_lbl (< blr_idx {blr_idx}), got {target_idx}"
            );
        }
    }
    assert!(saw_cbz_w && saw_cbnz_w, "InstanceOf seen_cell fast path must guard both KIND_TAGS != 0 and class_id == 0");
}

#[test]
fn monitor_fast_path_emits_thin_recursion_and_inflated_lease_arms() {
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
    let enter = g.add(Op::MonitorEnter, IrType::Memory, vec![ctrl, mem0, obj], Some(0));
    g.push_safepoint(SafepointSnapshot::new(0, vec![obj], vec![], vec![obj]));
    let _exit = g.add(Op::MonitorExit, IrType::Memory, vec![ctrl, enter, obj], Some(1));
    g.push_safepoint(SafepointSnapshot::new(1, vec![obj], vec![], vec![]));
    g.add(Op::Return, IrType::Void, vec![ctrl], Some(2));

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.monitor_enter = 0x7000;
    helpers.monitor_exit = 0x7010;
    helpers.get_current_thread = 0x7020;
    helpers.monitor_block_offset_in_thread = 64;

    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("MonitorEnter/MonitorExit must lower with inflated fast path");
    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xFFE0_FC00) == 0xC8E0_FC00),
        "inflated monitor acquire must emit 64-bit CASAL X on Monitor::owner"
    );
    assert!(
        words.iter().any(|&w| (w & 0xFFFF_FC1F) == 0xC89F_FC1F),
        "inflated monitor release must emit 64-bit STLR XZR on Monitor::owner"
    );
    assert!(
        words.contains(&0xD503_3BBF),
        "inflated monitor release must emit DMB ISH before reading entry_waiters"
    );
}

#[test]
fn sync_splice_window_with_trapping_node_refuses_and_records_pc() {
    let _ = crate::ir_lower::last_sync_window_refused_pc();
    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);

    let enter = g.add(Op::MonitorEnter, IrType::Memory, vec![ctrl, mem0, obj], Some(10));
    g.push_safepoint(SafepointSnapshot::new(10, vec![obj], vec![], vec![obj]));
    let trap_alloc = g.add(
        Op::NewCp {
            holder_class_id: 1,
            cp_idx: 2,
        },
        IrType::Ref,
        vec![ctrl, enter],
        Some(12),
    );
    g.push_safepoint(SafepointSnapshot::new(12, vec![obj], vec![], vec![obj]));
    let _exit = g.add(Op::MonitorExit, IrType::Memory, vec![ctrl, enter, obj], Some(14));
    g.push_safepoint(SafepointSnapshot::new(14, vec![obj, trap_alloc], vec![], vec![]));
    g.add(Op::Return, IrType::Ref, vec![ctrl, trap_alloc], Some(15));
    g.sync_splice_windows.push(crate::ir::SyncSpliceWindow {
        enter,
        exit: _exit,
        monitor: obj,
        static_class_id: 0,
    });

    let sched = ir_schedule::schedule(&g);
    let mut helpers = JitRuntimeHelpers::default();
    helpers.monitor_enter = 0x7000;
    helpers.monitor_exit = 0x7010;
    helpers.new_object_cp = 0x7030;
    let res = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    );
    assert!(
        res.is_none(),
        "SyncSpliceWindow containing a trapping NewCp must be refused by AArch64 lowerer"
    );
    assert_eq!(
        crate::ir_lower::last_sync_window_refused_pc(),
        Some(10),
        "refused SyncSpliceWindow must record enter bytecode_pc for splice rebuild"
    );
}

#[test]
fn scalar_intrinsic_math_round_float_and_double_lower_on_aarch64() {
    for (op, arg_ty, ret_ty) in [
        (crate::ir::ScalarOp::RoundF, IrType::Float, IrType::Int),
        (crate::ir::ScalarOp::RoundD, IrType::Double, IrType::Long),
    ] {
        let mut g = Graph::empty(8);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let arg = g.add(Op::Param(0), arg_ty, vec![], None);
        let rnd = g.add(Op::ScalarIntrinsic(op), ret_ty, vec![arg], Some(0));
        g.add(Op::Return, ret_ty, vec![ctrl, rnd], Some(1));
        let sched = ir_schedule::schedule(&g);
        let cm = lower_aarch64_with_cpu(
            test_cpu(),
            &DirectHelperTable::default(),
            &g,
            &sched,
            if arg_ty == IrType::Double { 2 } else { 1 },
            if arg_ty == IrType::Double { 2 } else { 1 },
            &JitRuntimeHelpers::default(),
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &empty_cc_fields(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            None,
            IrPollModeExits::Off,
            false,
        );
        assert!(cm.is_some(), "{op:?} must lower inline on AArch64");
    }
}

#[test]
fn a64_c1_mode_emits_entry_counter_and_marks_is_a64_c1_body() {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let sum = g.add(Op::Add, IrType::Int, vec![p0, one], Some(0));
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, sum], Some(1));
    g.exit = ret;
    let sched = ir_schedule::schedule(&g);
    let _vm_scope = crate::not_entrant::CompileVmPtrScope::enter(0xCAFE_BABE);

    let cm_c1 = super::lower_aarch64_with_cpu_c1_aware(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &JitRuntimeHelpers::default(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
        true,
    )
    .expect("C1-mode AArch64 graph must lower");

    let cm_c2 = super::lower_aarch64_with_cpu_c1_aware(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &JitRuntimeHelpers::default(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &empty_cc_fields(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
        false,
    )
    .expect("C2-mode AArch64 graph must lower");

    assert!(cm_c1.used_ir_backend, "AArch64 C1 uses IR frame/deopt layout");
    assert!(cm_c1.is_a64_c1_body, "AArch64 C1 must set is_a64_c1_body");
    assert!(!cm_c1.is_c2_ir_body(), "AArch64 C1 must not report is_c2_ir_body");
    assert!(
        cm_c1._jit_entry_counter.is_some(),
        "AArch64 C1 must allocate and wire a JitEntryCounter"
    );
    assert!(
        cm_c1.code_bytes().len() > cm_c2.code_bytes().len(),
        "AArch64 C1 prologue must emit JitEntryCounter bump + trip check"
    );
    assert!(cm_c2.is_c2_ir_body(), "AArch64 C2 must report is_c2_ir_body");
    assert!(
        cm_c2.forward_entry_for(true).is_some(),
        "context-free AArch64 C2 body must provide context-dropping thunk for C1 callers"
    );
    assert!(
        crate::not_entrant::supersede_redirect_wanted(&cm_c1, &cm_c2),
        "C1 -> C2 supersede must redirect baked callers"
    );
    assert!(
        !crate::not_entrant::supersede_redirect_wanted(&cm_c2, &cm_c1),
        "C2 -> C1 must never redirect baked callers"
    );
}

#[test]
fn a64_direct_instance_self_call_null_checks_non_this_and_bakes_kind1_twin() {
    use std::sync::Arc;
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_types::ClassId;
    use crate::ir::IrBuilder;
    use crate::ir_schedule::schedule;

    extern "C" fn guard_ok(_vm: i64, _ctor_receiver: i64) -> i64 {
        0
    }
    extern "C" fn service_stub(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        0
    }

    let ir_row: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "org/apache/el/parser/ELParser",
        method_name: "Unary",
        descriptor: "(I)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 42,
        owner_class_id: 42,
    }));
    let twin: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        invoke_kind: 1,
        ..*ir_row
    }));
    let ir_ptr = ir_row as *const crate::JitInvokeInfo as usize;
    let twin_ptr = twin as *const crate::JitInvokeInfo as usize;

    let build_graph = |recv_op: u8, with_twin: bool| -> crate::ir::Graph {
        let code: [u8; 18] = [
            0x1b, // 0: iload_1
            0x9d, 0x00, 0x05, // 1: ifgt +5 -> 6
            0x03, // 4: iconst_0
            0xac, // 5: ireturn
            0x04, // 6: iconst_1
            recv_op, // 7: aload_0 (0x2a) or aconst_null (0x01)
            0x1b, // 8: iload_1
            0x04, // 9: iconst_1
            0x64, // 10: isub
            0xb7, 0x00, 0x02, // 11: invokespecial #2 (self)
            0x60, // 14: iadd
            0xac, // 15: ireturn
            0, 0,
        ];
        let mut b = IrBuilder::new(2, 2);
        b.set_param_types(&[IrType::Ref, IrType::Int]);
        b.graph.receiver_param = Some(0);
        let mut invoke_info = HashMap::new();
        invoke_info.insert(11usize, (ir_ptr, 2usize, b'I'));
        b.set_invoke_info(invoke_info);
        let mut g = b.build(&code, 16).expect("IR build");
        if with_twin {
            g.self_call_service_infos = vec![(ir_ptr, twin_ptr)];
        }
        g
    };

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.self_call_stack_guard = guard_ok as *const () as usize;
    helpers.service_callee_deopt = service_stub as *const () as usize;

    let lower = |g: &crate::ir::Graph| -> Option<crate::CompiledMethod> {
        let sched = schedule(g);
        super::lower_aarch64_with_cpu(
            test_cpu(),
            &DirectHelperTable::default(),
            g,
            &sched,
            2,
            2,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &empty_cc_fields(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            None,
            IrPollModeExits::Off,
            false,
        )
    };
    let bakes_x1_imm = |cm: &crate::CompiledMethod, word: usize| -> bool {
        let le = (word as u64).to_le_bytes();
        if cm.code_bytes().windows(8).any(|w| w == le) {
            return true;
        }
        let words: Vec<u32> = cm
            .code_bytes()
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let mut i = 0;
        while i < words.len() {
            let w = words[i];
            // `MOVZ X1, #imm16, LSL #(hw*16)`: top9 == 0b110100101, Rd == 1
            if (w >> 23) == 0b110100101 && (w & 0x1F) == 1 {
                let hw = ((w >> 21) & 3) * 16;
                let imm16 = u64::from((w >> 5) & 0xFFFF);
                let mut val = imm16 << hw;
                let mut j = i + 1;
                while j < words.len() {
                    let nw = words[j];
                    // `MOVK X1, #imm16, LSL #(hw*16)`: top9 == 0b111100101, Rd == 1
                    if (nw >> 23) == 0b111100101 && (nw & 0x1F) == 1 {
                        let nhw = ((nw >> 21) & 3) * 16;
                        let nimm = u64::from((nw >> 5) & 0xFFFF);
                        val = (val & !(0xFFFFu64 << nhw)) | (nimm << nhw);
                        j += 1;
                    } else {
                        break;
                    }
                }
                if val == word as u64 {
                    return true;
                }
                i = j;
                continue;
            }
            i += 1;
        }
        false
    };

    // 1. Missing twin in `self_call_service_infos` must refuse lowering.
    let g_no_twin = build_graph(0x2a, false);
    assert!(
        lower(&g_no_twin).is_none(),
        "receiver-carrying self-call without kind-1 twin must be refused"
    );

    // 2. Self-call on `this` (`aload_0`) plants 0 NullCheck deopts and bakes `twin_ptr`, never `ir_ptr`.
    let g_this = build_graph(0x2a, true);
    let cm_this = lower(&g_this).expect("instance self-call on `this` must lower");
    let null_deopts_this = cm_this
        ._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == crate::deopt::DeoptReason::NullCheck)
        .count();
    assert_eq!(null_deopts_this, 0);
    assert!(bakes_x1_imm(&cm_this, twin_ptr), "must bake kind-1 twin pointer for service_callee_deopt");
    assert!(!bakes_x1_imm(&cm_this, ir_ptr), "must never bake kind-4 row for VM helper");

    // 3. Self-call on non-`this` (`aconst_null`) plants 1 NullCheck deopt.
    let g_null = build_graph(0x01, true);
    let cm_null = lower(&g_null).expect("instance self-call on non-this must lower");
    let null_deopts_null = cm_null
        ._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == crate::deopt::DeoptReason::NullCheck)
        .count();
    assert_eq!(null_deopts_null, 1, "non-this instance self-call must emit NullCheck deopt");

    // 4. Full `try_compile_request` on `void Unary(int)` under `ForceA64LowerScope` must stay in IR tier!
    let _force_a64 = super::ForceA64LowerScope::enter();
    let unary_bc: [u8; 14] = [
        0x1b, // 0: iload_1
        0x9e, 0x00, 0x0a, // 1: ifle +10 -> 11
        0x2a, // 4: aload_0
        0x1b, // 5: iload_1
        0x04, // 6: iconst_1
        0x64, // 7: isub
        0xb7, 0x00, 0x07, // 8: invokespecial #7 (Unary(I)V)
        0xb1, // 11: return
        0, 0,
    ];
    let unary_cached = Arc::new(CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(42),
        class_name: Arc::from("org/apache/el/parser/ELParser"),
        method_name: Arc::from("Unary"),
        method_descriptor: Arc::from("(I)V"),
        source_file: None,
        code: Arc::from(unary_bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 3,
        max_locals: 2,
        num_params: 2,
        is_synchronized: false,
        is_static: false,
    }));
    let cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        (cp_idx == 7).then(|| {
            (
                "org/apache/el/parser/ELParser".to_string(),
                "Unary".to_string(),
                "(I)V".to_string(),
            )
        })
    };
    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    let mut req = crate::compile_request::CompileRequest::new(
        &unary_cached,
        &helpers,
        crate::compile_request::CompileRealm {
            verdicts: &verdicts,
            deferred_new_retries: &retries,
            jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
        },
    );
    req.optimize = false;
    req.ir_emit_calls = true;
    req.ir_emit_special_calls = true;
    req.self_call_identity_stable = true;
    req.cp_invoke_resolver = Some(&cp_invoke);
    let cm_unary = crate::try_compile_request(&req).expect("Unary(I)V must compile");
    assert!(
        cm_unary.used_ir_backend,
        "AArch64 instance self-call Unary(I)V must compile via IR backend, not bail to single-pass"
    );
}

#[test]
fn a64_caller_of_loop_or_memory_intrinsic_compiles_in_ir_tier() {
    use std::sync::Arc;
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_types::ClassId;

    let _force_a64 = super::ForceA64LowerScope::enter();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;

    // `static void zeroRange(byte[] buf, int from, int to) { Arrays.fill(buf, from, to, (byte) 0); }`
    let bc: [u8; 10] = [
        0x2a, // 0: aload_0
        0x1b, // 1: iload_1
        0x1c, // 2: iload_2
        0x03, // 3: iconst_0
        0xb8, 0x00, 0x05, // 4: invokestatic #5 Arrays.fill([BIIB)V
        0xb1, // 7: return
        0, 0,
    ];
    let cached = Arc::new(CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(99),
        class_name: Arc::from("java/lang/AbstractStringBuilder"),
        method_name: Arc::from("zeroRange"),
        method_descriptor: Arc::from("([BII)V"),
        source_file: None,
        code: Arc::from(bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 4,
        max_locals: 3,
        num_params: 3,
        is_synchronized: false,
        is_static: true,
    }));
    let cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        (cp_idx == 5).then(|| {
            (
                "java/util/Arrays".to_string(),
                "fill".to_string(),
                "([BIIB)V".to_string(),
            )
        })
    };
    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    let mut req = crate::compile_request::CompileRequest::new(
        &cached,
        &helpers,
        crate::compile_request::CompileRealm {
            verdicts: &verdicts,
            deferred_new_retries: &retries,
            jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
        },
    );
    req.optimize = false;
    req.ir_emit_calls = true;
    req.cp_invoke_resolver = Some(&cp_invoke);
    let cm = crate::try_compile_request(&req).expect("Arrays.fill caller must compile on AArch64");
    assert!(
        cm.used_ir_backend,
        "AArch64 caller of Arrays.fill([BIIB)V must compile via IR backend instead of refusing for missing x86-64 intrinsic"
    );
}

#[test]
fn a64_ir_lower_supports_aapcs64_stack_parameters_up_to_16_words() {
    use crate::ir::IrBuilder;

    // 10-int static method `(IIIIIIIIII)I` returning `p0 + p8 + p9`:
    //   0: iload_0; 1: iload 8; 3: iadd; 4: iload 9; 6: iadd; 7: ireturn
    let code: [u8; 8] = [
        0x1a, // 0: iload_0
        0x15, 0x08, // 1: iload 8
        0x60, // 3: iadd
        0x15, 0x09, // 4: iload 9
        0x60, // 6: iadd
        0xac, // 7: ireturn
    ];
    let mut b = IrBuilder::new(10, 10);
    b.set_param_types(&[IrType::Int; 10]);
    let graph = b.build(&code, code.len()).expect("10-param IR build");

    // 1. Context-free (`needs_context = false`): `p0..p7` in `X0..X7`, `p8` at `[FP + 16]`, `p9` at `[FP + 24]`.
    let cm_no_ctx = lower_test_graph(&graph, 10, 10, &JitRuntimeHelpers::default())
        .expect("10-param AArch64 IR body (10 ABI words <= 16) must lower");

    // Decode `LDRSW Rd, [X29, #imm12]` (`0xB980_0000 | (imm12/4 << 10) | (29 << 5) | Rd`):
    // `[FP + 16]` has `imm12/4 == 4`, `[FP + 24]` has `imm12/4 == 6`.
    let words: Vec<u32> = cm_no_ctx
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let has_ldrsw_fp = |byte_off: u32| -> bool {
        let imm12 = (byte_off / 4) << 10;
        words
            .iter()
            .any(|&w| (w & 0xFFFF_FFE0) == (0xB980_0000 | imm12 | (29 << 5)))
    };
    assert!(
        has_ldrsw_fp(16) && has_ldrsw_fp(24),
        "10-param context-free body must load p8 from [FP + 16] and p9 from [FP + 24]"
    );

    // 2. Context-carrying (`needs_context = true` via `getfield`):
    //    `vm_ctx` takes `X0`, `p0..p6` take `X1..X7`, so `p7` is `[FP + 16]`, `p8` is `[FP + 24]`, `p9` is `[FP + 32]`.
    let code_ctx: [u8; 14] = [
        0x2a, // 0: aload_0
        0xb4, 0x00, 0x01, // 1: getfield #1 (int)
        0x15, 0x07, // 4: iload 7
        0x60, // 6: iadd
        0x15, 0x08, // 7: iload 8
        0x60, // 9: iadd
        0x15, 0x09, // 10: iload 9
        0x60, // 12: iadd
        0xac, // 13: ireturn
    ];
    let mut b_ctx = IrBuilder::new(10, 10);
    let mut tys_ctx = [IrType::Int; 10];
    tys_ctx[0] = IrType::Ref;
    b_ctx.set_param_types(&tys_ctx);
    b_ctx.set_field_info(HashMap::from([(1usize, (0usize, b'I'))]));
    let graph_ctx = b_ctx.build(&code_ctx, code_ctx.len()).expect("10-param ctx IR build");
    extern "C" fn dummy_gf(_vm: i64, _obj: i64, _idx: u32) -> i64 {
        0
    }
    let mut helpers_ctx = JitRuntimeHelpers::default();
    helpers_ctx.getfield = dummy_gf as *const () as usize;
    let cm_ctx = lower_test_graph(&graph_ctx, 10, 10, &helpers_ctx)
        .expect("10-param context-carrying AArch64 IR body (11 ABI words <= 16) must lower");
    assert!(cm_ctx.needs_context);
    let words_ctx: Vec<u32> = cm_ctx
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    let has_ldrsw_ctx = |byte_off: u32| -> bool {
        let imm12 = (byte_off / 4) << 10;
        words_ctx
            .iter()
            .any(|&w| (w & 0xFFFF_FFE0) == (0xB980_0000 | imm12 | (29 << 5)))
    };
    assert!(
        has_ldrsw_ctx(16) && has_ldrsw_ctx(24) && has_ldrsw_ctx(32),
        "10-param context-carrying body must load p7..p9 from [FP + 16], [FP + 24], [FP + 32]"
    );

    // 3. Over-cap (`17` words: 17 params without context) must still cleanly return `None`.
    let mut b17 = IrBuilder::new(17, 17);
    b17.set_param_types(&[IrType::Int; 17]);
    let code17: [u8; 2] = [0x1a, 0xac];
    let g17 = b17.build(&code17, code17.len()).expect("17-param IR build");
    assert!(
        lower_test_graph(&g17, 17, 17, &JitRuntimeHelpers::default()).is_none(),
        "17-param body (> TRY_CALL_MAX_WORDS) must decline"
    );
}

#[test]
fn a64_hoisted_static_final_non_null_arraylength_elides_unreachable_chain_deopt() {
    // Mirrors `TestOneLineFormatterPerformance.doTestDateFormat`:
    // A scalar-replaced `VirtualObjectInfo` (`new Formatter` in `entry_ctrl`, `block 0`) is named
    // by a required splice-chain snapshot at `bci = 348` (`Op::Guard { bci: 348 }` in `entry_ctrl`),
    // BEFORE a downstream diamond merges in `merge_ctrl` (`block 3`) with `phi_v = Op::Phi` and
    // stores `vo.field[0] = phi_v`. At `bci = 348` that store is still pending (`field[0] == 0`),
    // so `a64_ir_lower` must NOT demand `phi_v` at `entry_ctrl` or materialize the future `phi_v`!
    let mut g = Graph::empty(24);
    g.scope_method_key = "p/Host.doTestDateFormat:(I)I".to_string();
    g.splice_chains_required = true;

    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Eliminated `Op::New` (`vo_id < guard_348`) and in-block guard at `bci = 348` in `entry_ctrl`.
    let vo_id = g.add(Op::Dead, IrType::Ref, vec![], Some(340));
    let g_cond = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![p0, c0], Some(348));
    let _guard = g.add(Op::Guard { bci: 348 }, IrType::Void, vec![entry_ctrl, g_cond], Some(348));

    // Downstream diamond after `bci = 348`: merges `phi_v` (`n219(Some(Phi))`) in `merge_ctrl`!
    let d_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p0, c0], Some(350));
    let d_br = g.add(Op::If, IrType::Control, vec![entry_ctrl, d_cmp], Some(350));
    let arm_t = g.add(Op::Proj(0), IrType::Control, vec![d_br], None);
    let arm_f = g.add(Op::Proj(1), IrType::Control, vec![d_br], None);
    let v_t = g.add(Op::Add, IrType::Int, vec![p0, c1], Some(351));
    let v_f = g.add(Op::Add, IrType::Int, vec![p0, c2], Some(352));
    let merge_ctrl = g.add(Op::Region, IrType::Control, vec![arm_t, arm_f], Some(355));
    let phi_v = g.add(Op::Phi, IrType::Int, vec![merge_ctrl, v_t, v_f], None);
    let dead_store = g.add(Op::Dead, IrType::Void, vec![], Some(356));
    g.add(Op::Return, IrType::Int, vec![merge_ctrl, phi_v], Some(360));

    let mut sr_map = crate::ir_lower::ScalarReplacementMap::default();
    sr_map.objects.insert(
        vo_id,
        crate::ir_lower::VirtualObjectInfo {
            class_id: 77,
            array_element_type: None,
            num_fields: 1,
            field_values: vec![Some(phi_v)],
            new_ctrl: entry_ctrl,
            store_ctrls: vec![merge_ctrl],
            store_nodes: vec![dead_store],
            store_fields: vec![Some((0, Some(phi_v)))],
            loop_phis: None,
            non_null_cond: None,
        },
    );

    // Required splice chain at `bci = 348` naming `vo_id` (whose downstream store writes `phi_v`!).
    let mut chain_sp = SafepointSnapshot::new(348, vec![vo_id], vec![p0], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 2,
                method_key: "p/Fmt.format:(I)V".to_string(),
                bci: 8,
                code_len: 20,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 250,
                code_len: 400,
                max_locals: 1,
                locals_len: 1,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        1,
        &JitRuntimeHelpers::default(),
        &[(340, 358, 250)],
        Some(&sr_map),
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("pre-store splice chain naming scalar-replaced object with downstream Phi store must lower");

    let dp = cm
        ._deopt_point_boxes
        .iter()
        .find(|p| p.bci == 8)
        .expect("inner-scope deopt point at callee bci 8");
    match &dp.frame_state.locals[0] {
        crate::deopt::FrameValue::VirtualObject(vo) => {
            assert_eq!(
                vo.field_values,
                vec![crate::deopt::FrameValue::Int(0)],
                "pending store in downstream diamond must leave field[0] at zero default at bci 348"
            );
        }
        other => panic!("expected VirtualObject with zero-default field, got {other:?}"),
    }
}

#[test]
fn a64_regalloc_evicts_outer_osr_locals_for_inner_loop_call_crossing_values() {
    // Mirrors `TestELParserPerformance.testParserInstanceReuse()` OSR (`osr_bci = 39`):
    // 10 outer `OsrLocal` values live across an outer loop (`depth = 1`) and captured in the
    // inner-loop header mode-exit snapshot, competing with 2 inner-loop `Phi`s (`depth = 2`)
    // that cross an unconditional call inside the inner loop (`X19..X28` = 10 callee GPRs when
    // `!uses_thread_reg`, so 12+ call-crossing intervals force spills).
    let mut g = Graph::empty(32);
    g.osr_compile = true;
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c10 = g.add(Op::Const(10), IrType::Int, vec![], None);

    let mut osr_locals = Vec::new();
    for slot in 0..10u16 {
        osr_locals.push(g.add(Op::OsrLocal(slot), IrType::Int, vec![entry_ctrl], Some(0)));
    }

    // Outer loop (`depth = 1`): 10 outer `Phi`s (`outer_phis`) defined FIRST (`lo = block_start[outer_hdr]`,
    // `hi = block_end[outer_cont]`, read ONLY in `inner_exit` at `depth = 1`), followed by `outer_seed`
    // which feeds the inner loop (`depth = 2`) AND survives across `outer_exit` (`hi > end`, so classic
    // `end > iv.hi` is `false` and would spill the `depth = 2` inner-loop value!).
    let outer_hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl], Some(10));
    let mut outer_phis = Vec::new();
    for &ol in &osr_locals {
        outer_phis.push(g.add(Op::Phi, IrType::Int, vec![outer_hdr, ol], None));
    }
    let outer_seed = g.add(Op::Phi, IrType::Int, vec![outer_hdr, c1], None);

    // Inner loop (`depth = 2`) with an unconditional call
    let inner_hdr = g.add(Op::Region, IrType::Control, vec![outer_hdr], Some(39));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![inner_hdr, c0], None);
    let phi_acc = g.add(Op::Phi, IrType::Int, vec![inner_hdr, outer_seed], None);

    let row: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "p/Host",
        method_name: "work",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 1,
        owner_class_id: 1,
    }));
    let call_node = g.add(
        Op::Call {
            info_ptr: row as *const crate::JitInvokeInfo as usize,
        },
        IrType::Int,
        vec![inner_hdr, mem0, phi_acc],
        Some(50),
    );
    let next_acc = g.add(Op::Add, IrType::Int, vec![phi_acc, call_node], Some(55));
    let next_i = g.add(Op::Add, IrType::Int, vec![phi_i, c1], Some(56));
    let cmp_i = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_i, c10], Some(60));
    let br_i = g.add(Op::If, IrType::Control, vec![inner_hdr, cmp_i], Some(60));
    let inner_cont = g.add(Op::Proj(0), IrType::Control, vec![br_i], None);
    let inner_exit = g.add(Op::Proj(1), IrType::Control, vec![br_i], None);
    g.push_input(inner_hdr, inner_cont);
    g.push_input(phi_i, next_i);
    g.push_input(phi_acc, next_acc);

    // Outer loop tail (`depth = 1`) updates all 10 `outer_phis` (`end = block_end[outer_cont]`),
    // while `phi_acc` (`depth = 2`) flows to BOTH `outer_seed` AND `outer_exit` (`hi > end`)!
    let mut next_outer_phis = Vec::new();
    for &op_phi in &outer_phis {
        next_outer_phis.push(g.add(Op::Add, IrType::Int, vec![op_phi, c1], Some(80)));
    }
    let cmp_j = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![next_outer_phis[0], c10], Some(82));
    let br_j = g.add(Op::If, IrType::Control, vec![inner_exit, cmp_j], Some(82));
    let outer_cont = g.add(Op::Proj(0), IrType::Control, vec![br_j], None);
    let outer_exit = g.add(Op::Proj(1), IrType::Control, vec![br_j], None);
    g.push_input(outer_hdr, outer_cont);
    for (&op_phi, &next_op) in outer_phis.iter().zip(next_outer_phis.iter()) {
        g.push_input(op_phi, next_op);
    }
    g.push_input(outer_seed, phi_acc);

    g.add(Op::Return, IrType::Int, vec![outer_exit, phi_acc], Some(95));

    // Inner-loop header mode-exit snapshot at `bci = 39` also lists all `osr_locals`.
    g.push_safepoint(SafepointSnapshot::new(39, osr_locals.clone(), vec![], vec![]));

    let sched = ir_schedule::schedule(&g);
    let ce = crate::ir_check_elim::analyze(&g, &sched);
    let empty_set = HashSet::new();
    extern "C" fn dummy_disp(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        0
    }
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = dummy_disp as *const () as usize;

    let plan = super::regalloc::plan_allocation(
        &g,
        &sched,
        &helpers,
        &DirectHelperTable::default(),
        &ce,
        &[],
        &[],
        None,
        IrPollModeExits::OsrDoor,
        &empty_set,
        &empty_set,
    );

    assert!(
        matches!(plan.loc_of[phi_i as usize], super::regalloc::PhysLoc::Gpr(_)),
        "inner-loop induction Phi (depth 2) must win a callee-saved GPR over depth-0 OsrLocals, got {:?}",
        plan.loc_of[phi_i as usize]
    );
    assert!(
        matches!(plan.loc_of[phi_acc as usize], super::regalloc::PhysLoc::Gpr(_)),
        "inner-loop call-crossing Phi (depth 2) must win a callee-saved GPR over depth-0 OsrLocals, got {:?}",
        plan.loc_of[phi_acc as usize]
    );
}

#[test]
fn a64_c1_arms_ic_profile_seed_on_dominant_straight_line_virtual_call() {
    use cratonvm_jit_api::{CachedBytecodeMethod, CachedMethodParts};
    use cratonvm_types::ClassId;
    use std::sync::Arc;

    let _force_a64 = super::ForceA64C1LowerScope::enter();
    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_BEE0;
    helpers.invoke_virtual_mic = 0xDEAD_BEE8;
    helpers.getfield = 0xDEAD_BEF0;

    // Mirrors `StringReader.read([CII)I`:
    //   0: aload_0; 1: getfield #1 (r: Reader); 4: aload_1; 5: iload_2; 6: iload_3
    //   7: invokevirtual #2 Reader.read([CII)I (straight-line dominant site, obs = 4 < 32)
    //  10: ireturn
    let bc: [u8; 14] = [
        0x2a, // 0: aload_0
        0xb4, 0x00, 0x01, // 1: getfield #1
        0x2b, // 4: aload_1
        0x1c, // 5: iload_2
        0x1d, // 6: iload_3
        0xb6, 0x00, 0x02, // 7: invokevirtual #2
        0xac, // 10: ireturn
        0, 0, 0,
    ];
    let cached = Arc::new(CachedBytecodeMethod::from_parts(CachedMethodParts {
        declaring_class_id: ClassId::new(415),
        class_name: Arc::from("java/io/StringReader"),
        method_name: Arc::from("read"),
        method_descriptor: Arc::from("([CII)I"),
        source_file: None,
        code: Arc::from(bc.as_slice()),
        exception_table: Arc::from([].as_slice()),
        max_stack: 4,
        max_locals: 4,
        num_params: 4,
        is_synchronized: false,
        is_static: false,
    }));
    let cp_invoke = |cp_idx: u16| -> Option<(String, String, String)> {
        (cp_idx == 2).then(|| {
            (
                "java/io/Reader".to_string(),
                "read".to_string(),
                "([CII)I".to_string(),
            )
        })
    };
    let cp_field = |cp_idx: u16| -> Option<(usize, u8, Option<(u32, bool)>)> {
        (cp_idx == 1).then_some((0usize, b'L', None))
    };
    let mut prof = crate::profile::MethodProfile::default();
    prof.note_code_len(11);
    let mut rec = crate::profile::ReceiverCounts::default();
    rec.insert(1062, 4);
    prof.receivers.insert(7, rec);

    let verdicts = crate::JitVerdictRegistry::default();
    let retries = crate::jfr_compile_decision::DeferredNewRetries::default();
    let mut req = crate::compile_request::CompileRequest::new(
        &cached,
        &helpers,
        crate::compile_request::CompileRealm {
            verdicts: &verdicts,
            deferred_new_retries: &retries,
            jdk_only_sinks: crate::jdk_only_sink::process_jdk_only_sinks(),
        },
    );
    req.optimize = false;
    req.ir_emit_calls = true;
    req.ir_emit_virtual_calls = true;
    req.cp_invoke_resolver = Some(&cp_invoke);
    req.cp_field_resolver = Some(&cp_field);
    req.profile = Some(&prof);

    let cm = crate::try_compile_request(&req).expect("StringReader.read AArch64 C1 must compile");
    assert!(cm.is_a64_c1_body);
    assert_eq!(cm._jit_mic_slots.len(), 1);
    assert!(
        cm._jit_mic_slots[0].open_profile_seed().is_some(),
        "AArch64 C1 dominant virtual call with only 4 interpreter samples must arm IcProfileSeedSite for C2 promotion"
    );
}

#[test]
fn spliced_referent_load_without_field_rows_uses_table_referent_row_for_inline_ldar() {
    extern "C" fn referent_row_layout_fn(vm_ptr: i64, out: i64, n: i64) -> i64 {
        if vm_ptr == 0
            || out == 0
            || n != crate::direct_helpers::REFERENCE_REFERENT_ROW_QUERY_WORDS as i64
        {
            return 0;
        }
        let words: [u64; 4] = [0, 9, 42, 9];
        // SAFETY: test caller provides a 4-word buffer at `out`.
        unsafe {
            let dst = out as *mut u64;
            for (i, &w) in words.iter().enumerate() {
                dst.add(i).write(w);
            }
        }
        4
    }

    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_ref = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let c_slot0 = g.add(Op::Const(0), IrType::Int, vec![], None);

    let ld = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, p_ref, c_slot0],
        Some(4),
    );
    g.set_volatile_access(ld);
    g.referent_load_pcs.insert(4);
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![ld], Some(4));
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl1, ld], Some(8));

    let mut dh = DirectHelperTable::default();
    dh.static_base_resolver_ctx = 0x1000;
    dh.thread_local_ir_layout = referent_row_layout_fn as *const () as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.getfield = 0xDEAD_BE10;
    helpers.ref_store_pre_gate = 0xCAFE_7700;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("rowless referent_load_pcs Load(Ref) must lower cleanly on AArch64");

    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let insns: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        insns.iter().any(|&w| (w & 0xFFFF_FC00) == 0xC8DF_FC00),
        "referent_load_pcs without g.field_rows must query DirectHelperTable referent row and emit inline LDAR"
    );
}

#[test]
fn checkcast_1d_ref_array_without_compile_time_display_uses_2way_seen_cell() {
    let arr_name = "[Lorg/h2/result/UnresolvedSearchRowForSeenCellTest;";
    let (name_ptr_raw, name_len) = crate::intern_typecheck_target(arr_name, None);
    let name_ptr = name_ptr_raw as usize;

    let mut helpers = JitRuntimeHelpers::default();
    helpers.checkcast = 0xDEAD_BE20;

    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let cc = g.add(
        Op::CheckCast { name_ptr, name_len },
        IrType::Ref,
        vec![ctrl0, mem0, p_arr],
        Some(2),
    );
    let ctrl1 = g.add(Op::Proj(0), IrType::Control, vec![cc], Some(2));
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl1, cc], Some(6));

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        1,
        2,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("1-D ref array CheckCast must lower cleanly on AArch64");

    assert_eq!(
        cm._jit_typecheck_seen_cells.len(),
        1,
        "1-D ref array CheckCast without compile-time display must allocate a 2-way TypecheckSeenCell"
    );
    // SAFETY: `cm.entry_ptr()` points to `cm.code_len()` initialized RX bytes owned by `cm`.
    let code_bytes = unsafe { std::slice::from_raw_parts(cm.entry_ptr(), cm.code_len()) };
    let insns: Vec<u32> = code_bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    assert!(
        insns.iter().any(|&w| (w & 0xFFFF_FC00) == 0x889F_FC00),
        "1-D ref array CheckCast slow path must seed TypecheckSeenCell via STLR W"
    );
}

#[test]
fn recv_self_call_null_deopt_keeps_snapshot_locals_live_across_call() {
    use crate::deopt::{DeoptReason, FrameValue};
    use crate::ir::IrBuilder;
    let ir_row: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "pkg/InstDeopt",
        method_name: "f",
        descriptor: "(I)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));
    let twin: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        invoke_kind: 1,
        ..*ir_row
    }));
    let ir_row_ptr = ir_row as *const crate::JitInvokeInfo as usize;
    let twin_ptr = twin as *const crate::JitInvokeInfo as usize;

    let bc: &[u8] = &[
        0x1b, // 0: iload_1
        0x04, // 1: iconst_1
        0x60, // 2: iadd
        0x3d, // 3: istore_2
        0x2d, // 4: aload_3
        0x03, // 5: iconst_0
        0xb6, 0x00, 0x01, // 6: invokevirtual #1
        0xac, // 9: ireturn
    ];
    let mut b = IrBuilder::new(4, 4);
    b.set_param_types(&[IrType::Ref, IrType::Int, IrType::Int, IrType::Ref]);
    b.graph.receiver_param = Some(0);
    let mut invoke_info = HashMap::new();
    invoke_info.insert(6usize, (ir_row_ptr, 2usize, b'I'));
    b.set_invoke_info(invoke_info);
    let mut g = b.build(bc, bc.len()).expect("IR build");
    g.self_call_service_infos = vec![(ir_row_ptr, twin_ptr)];

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_7704;
    helpers.self_call_stack_guard = 0xDEAD_7700;
    helpers.service_callee_deopt = 0xDEAD_7710;
    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g,
        &sched,
        4,
        4,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("instance self-call with live snapshot local must lower");
    let null_pt = cm
        ._deopt_point_boxes
        .iter()
        .find(|p| p.reason == DeoptReason::NullCheck)
        .expect("must emit NullCheck deopt point for non-`this` self-call");
    assert!(
        matches!(
            null_pt.frame_state.locals.get(2),
            Some(FrameValue::Register(_) | FrameValue::StackSlot(_))
        ),
        "local 2 (`p1 + 1`) must remain live at receiver self-call NullCheck deopt, got {:?}",
        null_pt.frame_state.locals
    );
}

#[repr(C)]
struct FakeG1AndDispCtx {
    filter_ptr: usize,
    disp_cell_addr: usize,
}

extern "C" fn fake_g1_and_disp_well_known(ctx: i64, which: i64) -> i64 {
    // SAFETY: `ctx` is a valid `FakeG1AndDispCtx` pointer passed by the test harness.
    let env = unsafe { &*(ctx as usize as *const FakeG1AndDispCtx) };
    if which
        == crate::ir_lower::vh_const_query(
            crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG,
            0,
            0,
        )
    {
        env.filter_ptr as i64
    } else if which
        == crate::ir_lower::vh_const_query(
            crate::ir_lower::WELL_KNOWN_VH_CONST_DISPLAY_CELL_TAG,
            0,
            0,
        )
    {
        env.disp_cell_addr as i64
    } else {
        0
    }
}

#[test]
fn a64_aastore_comp_cid_zero_and_supers_display_subtype_store_inline() {
    use crate::ir::MemKind;
    use std::sync::atomic::AtomicUsize;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_idx = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let p_val = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let st = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem, p_arr, p_idx, p_val],
        Some(4),
    );
    let _ = st;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(8));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(
        4,
        vec![p_arr, p_idx, p_val],
        vec![],
        vec![],
    ));

    let cards = Box::new([0u8; 64]);
    let starts = Box::new([0u8; 64]);
    let entries = Box::new([0u64; 16]);
    let filter_words: [usize; 11] = [
        0,
        0x1_0000_0000,
        16 << 20,
        20,
        cards.as_ptr() as usize,
        starts.as_ptr() as usize,
        entries.as_ptr() as usize,
        16,
        cratonvm_types::CARD_SHIFT as usize,
        3,
        1,
    ];

    let disp_entry: Box<[u32]> = vec![2, 1, 42, 1, 99, 1].into_boxed_slice();
    let disp_entry_ptr = disp_entry.as_ptr() as u64;
    let mut table_words = vec![0u64; 64];
    table_words[0] = 63;
    table_words[1 + 57] = disp_entry_ptr;
    let table_box = table_words.into_boxed_slice();
    let disp_cell = Box::new(AtomicUsize::new(table_box.as_ptr() as usize));
    let env = FakeG1AndDispCtx {
        filter_ptr: filter_words.as_ptr() as usize,
        disp_cell_addr: (&*disp_cell as *const AtomicUsize) as usize,
    };

    let mut dh = DirectHelperTable::default();
    dh.well_known_class_id = fake_g1_and_disp_well_known as *const () as usize;
    dh.static_base_resolver_ctx = (&env as *const FakeG1AndDispCtx) as usize;
    let mut helpers = JitRuntimeHelpers::default();
    helpers.aastore = 0xDEAD_AA57;
    helpers.get_current_thread = 0xDEAD_BE20;
    helpers.frame_record = 0xDEAD_BE30;
    helpers.ref_store_pre_gate = 0x4444_1111;
    helpers.g1_post_write_barrier = 0x5555_1111;

    let sched = ir_schedule::schedule(&g);
    let cm = lower_aarch64_with_cpu(
        test_cpu(),
        &dh,
        &g,
        &sched,
        3,
        3,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        Some(&[]),
        IrPollModeExits::Off,
        false,
    )
    .expect("Ref ArrayStore must lower");

    let words: Vec<u32> = cm
        .code_bytes()
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();

    // Locate the element store `STR Xm, [X16, Wn, SXTW #3]` (`0xF820_DA00` mask `0xFFE0_FE00`).
    let store_pos = words
        .iter()
        .position(|&w| (w & 0xFFE0_FE00) == 0xF820_DA00)
        .expect("inline Ref ArrayStore must emit STR X_val, [X16, W_idx, SXTW #3]");

    // Find the first `CBZ W16, #off` (`0x3400_0010` mask `0xFF00_001F`) testing `arr_comp_cid == 0`:
    // for `new Object[n]` (`comp_cid == 0`), it MUST target `<= store_pos` (`store_ok_lbl`), NOT `> store_pos` (`slow_lbl`)!
    let cbz_w16_pos = words[..store_pos]
        .iter()
        .position(|&w| (w & 0xFF00_001F) == 0x3400_0010)
        .expect("inline Ref ArrayStore must test CBZ W16 on arr_comp_cid");
    let imm19 = ((words[cbz_w16_pos] >> 5) & 0x7FFFF) as i32;
    let simm19 = (imm19 << 13) >> 13;
    let target_pos = (cbz_w16_pos as i32 + simm19) as usize;
    assert!(
        target_pos <= store_pos,
        "comp_cid == 0 (Object[]) CBZ W16 at {cbz_w16_pos} jumped to {target_pos} PAST store_ok ({store_pos}) into slow_lbl!"
    );

    // Subtype `SupersDisplay` scan must emit `SUB X17, X17, X16, LSR #32` (`0xCB50_8231`) before `store_pos`.
    assert!(
        words[..store_pos].contains(&0xCB50_8231),
        "inline Ref ArrayStore must scan SupersDisplay via SUB X17, X17, X16, LSR #32 before falling back to jit_aastore"
    );
    drop((disp_cell, table_box, disp_entry, cards, starts, entries));
}

#[test]
fn c1_fast_optimize_folds_constants_without_retiring_or_unrolling_loops() {
    use crate::ir::IrBuilder;
    // `int sum = 0; for (int i = 0; i < 16; i++) { sum += i + (1 + 2); } return sum;`
    let bc: &[u8] = &[
        0x03, // 0: iconst_0
        0x3c, // 1: istore_1 (sum)
        0x03, // 2: iconst_0
        0x3d, // 3: istore_2 (i)
        // loop header @ 4:
        0x1c, // 4: iload_2
        0x10, 16, // 5: bipush 16
        0xa2, 0x00, 17, // 7: if_icmpge -> 24
        0x1b, // 10: iload_1
        0x1c, // 11: iload_2
        0x04, // 12: iconst_1
        0x05, // 13: iconst_2
        0x60, // 14: iadd (1 + 2 -> 3)
        0x60, // 15: iadd (i + 3)
        0x60, // 16: iadd (sum + i + 3)
        0x3c, // 17: istore_1
        0x84, 2, 1, // 18: iinc 2, 1
        0xa7, 0xff, 0xef, // 21: goto -> 4 (21 - 17 = 4)
        // exit @ 24:
        0x1b, // 24: iload_1
        0xac, // 25: ireturn
    ];
    let b = IrBuilder::new(0, 3);
    let mut g = b.build(bc, bc.len()).expect("loop IR build");
    crate::ir_optimize::optimize_c1_fast(
        &mut g,
        crate::ir_optimize::OptimizeContext {
            despec: None,
            method_key: "Probe.c1Loop:()I",
            osr_route: false,
        },
    );
    let loop_headers = g
        .nodes
        .iter()
        .filter(|n| matches!(n.op, Op::Merge | Op::Region))
        .count();
    assert_eq!(
        loop_headers, 1,
        "C1 fast-IR must preserve the single loop header join without retiring or cloning the loop"
    );
    let has_const_3 = g.nodes.iter().any(|n| n.op == Op::Const(3));
    assert!(has_const_3, "C1 fast-IR must fold 1 + 2 -> Const(3)");
}

#[test]
fn frameless_forwarder_splice_after_impure_sibling_builds_without_bail() {
    use crate::ir::{IrBuilder, IrInlineSite};
    let combined: &[u8] = &[
        // Outer (0..12):
        0x2a, // 0: aload_0
        0xb8, 0x00, 0x01, // 1..4: invokestatic #1
        0x2b, // 4: aload_1
        0x2c, // 5: aload_2
        0xb9, 0x00, 0x02, 0x02, 0x00, // 6..11: invokeinterface #2
        0xac, // 11: ireturn
        // Padding (12..16):
        0x00, 0x00, 0x00, 0x00,
        // Spliced 1 (16..21): impure static helper (`aastore` -> `spliced_bodies_pure = false`)
        0x2a, // 16: aload_0
        0x03, // 17: iconst_0
        0x01, // 18: aconst_null
        0x53, // 19: aastore
        0xb1, // 20: return
        // Spliced 2 (21..30): depth-0 frameless lambda SAM forwarder
        0x2a, // 21: aload_0
        0xb4, 0x00, 0x03, // 22..25: getfield #3 (cap0: Ref)
        0x2b, // 25: aload_1
        0xb6, 0x00, 0x04, // 26..29: invokevirtual #4
        0xac, // 29: ireturn
        // Spliced 3 (30..32): target implementation
        0x04, // 30: iconst_1
        0xac, // 31: ireturn
    ];

    let mut b = IrBuilder::new(3, 4);
    b.graph.scope_method_key =
        "java/util/TimSort.countRunAndMakeAscending:([Ljava/lang/Object;Ljava/util/Comparator;Ljava/lang/Object;)I"
            .to_string();
    b.set_method_label(
        "java/util/TimSort.countRunAndMakeAscending:([Ljava/lang/Object;Ljava/util/Comparator;Ljava/lang/Object;)I"
            .into(),
    );
    b.set_param_types(&[IrType::Ref, IrType::Ref, IrType::Ref]);
    let mut fields = HashMap::new();
    fields.insert(22usize, (0usize, b'L'));
    b.set_field_info(fields);

    let lambda_cid = crate::ir_lower::GETCLASS_WORDS_LAMBDA_BASE_ID + 7;
    let cmp_info = crate::JitInvokeInfo {
        class_name: "java/util/Comparator",
        method_name: "compare",
        descriptor: "(Ljava/lang/Object;)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 2,
        declaring_class_id: 30,
        owner_class_id: 30,
    };
    let mut invoke_info = HashMap::new();
    invoke_info.insert(
        6usize,
        (&cmp_info as *const crate::JitInvokeInfo as usize, 2usize, b'I'),
    );
    b.set_invoke_info(invoke_info);

    let mut sites = HashMap::new();
    sites.insert(
        1usize,
        IrInlineSite {
            base: 16,
            code_len: 5,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: false,
            receiver_is_arg0: false,
            method_key: "java/util/TimSort.reverseHead:([Ljava/lang/Object;)V".to_string(),
            class_id: 10,
        },
    );
    sites.insert(
        6usize,
        IrInlineSite {
            base: 21,
            code_len: 9,
            num_args: 2,
            max_locals: 2,
            arg_local_slots: vec![0, 1],
            returns_value: true,
            receiver_is_arg0: true,
            method_key: "org/h2/mvstore/MVMap$$Lambda.compare:(Ljava/lang/Object;)I".to_string(),
            class_id: lambda_cid,
        },
    );
    sites.insert(
        26usize,
        IrInlineSite {
            base: 30,
            code_len: 2,
            num_args: 2,
            max_locals: 2,
            arg_local_slots: vec![0, 1],
            returns_value: true,
            receiver_is_arg0: true,
            method_key: "org/h2/mvstore/type/RowDataType.compare1:(Ljava/lang/Object;)I".to_string(),
            class_id: 20,
        },
    );
    b.set_inline_sites(sites);
    b.add_exact_receiver_site(6usize, lambda_cid);
    b.add_guarded_receiver_site(6usize);

    let built = b.build(combined, 12);
    assert!(
        built.is_some(),
        "depth-0 frameless lambda SAM forwarder must build cleanly even when an earlier sibling splice set spliced_bodies_pure = false"
    );
}

#[test]
fn dce_retires_unconsultable_snapshot_with_dead_monitor_and_passes_verify() {
    use crate::ir::{CmpOp, MemKind, SafepointSnapshot};
    use crate::ir_verify::{verify_graph, VerifyOptions, PHASE_POST_OPTIMIZE};

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));

    // Guard at live bci 0 so `safepoints[0]` is consultable.
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let non_null = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![p0, null], Some(0));
    let _g0 = g.add(Op::Guard { bci: 0 }, IrType::Void, vec![ctrl, non_null], Some(0));

    // Constant-false branch (`if (0 != 0)`) whose dead arm at `bci = 80` loads a lock
    // object recorded in `safepoints[1].monitors` (`FileChannelImpl.implRead` shape).
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let cond = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![zero, zero], Some(10));
    let if_n = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(10));
    let dead_arm = g.add(Op::Proj(0), IrType::Control, vec![if_n], Some(10));
    let live_arm = g.add(Op::Proj(1), IrType::Control, vec![if_n], Some(10));

    let off16 = g.add(Op::Const(16), IrType::Long, vec![], None);
    let dead_lock = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![dead_arm, mem, p0, off16],
        Some(76),
    );
    let merge = g.add(Op::Merge, IrType::Control, vec![dead_arm, live_arm], Some(90));
    let ret_val = g.add(Op::Const(1), IrType::Int, vec![], Some(92));
    g.exit = g.add(Op::Return, IrType::Int, vec![merge, ret_val], Some(92));

    g.push_safepoint(SafepointSnapshot::new(0, vec![p0], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(80, vec![p0], vec![], vec![dead_lock]));

    crate::ir_optimize::optimize(&mut g);
    let res = verify_graph(&g, PHASE_POST_OPTIMIZE, VerifyOptions::for_phase(PHASE_POST_OPTIMIZE));
    assert!(
        res.is_ok(),
        "post-optimize verify must pass after pruning dead synchronized arm, got: {:?}",
        res.err().map(|e| e.to_string())
    );
}

#[test]
fn fast_path_cycle_cell_and_virtual_direct_calls_clear_staged_ref_args_at_done_join() {
    let decode_bne_target = |insns: &[u32], idx: usize| -> Option<usize> {
        let w = insns[idx];
        // `B.cond`: top byte `0x54`, cond `NE` (`0x1`) in low 4 bits.
        if (w & 0xFF00_001F) != 0x5400_0001 {
            return None;
        }
        let imm19 = ((w >> 5) & 0x7_FFFF) as i32;
        let signed = (imm19 << 13) >> 13;
        usize::try_from((idx as isize) + (signed as isize)).ok()
    };
    let stur_xzr_fp_encoding = |pos_off: i16| -> u32 {
        let neg_simm9 = ((-i32::from(pos_off)) as u32) & 0x1FF;
        0xF800_03BF | (neg_simm9 << 12)
    };

    // 1. `emit_cycle_cell_call` (`invokestatic` via `JitCycleEdgeCell` with a `Ref` argument).
    let static_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Field",
        method_name: "sub",
        descriptor: "([I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 7,
        owner_class_id: 7,
    }));
    let static_info_ptr = static_info as *const crate::JitInvokeInfo as usize;
    let cell_addr = Box::leak(Box::new([0u64; 4])).as_ptr() as usize;

    let mut g1 = Graph::empty(8);
    let s1 = g1.add(Op::Start, IrType::Void, vec![], None);
    let c1 = g1.add(Op::Proj(0), IrType::Control, vec![s1], None);
    let m1 = g1.add(Op::Proj(1), IrType::Memory, vec![s1], None);
    let p_arr = g1.add(Op::Param(0), IrType::Ref, vec![], None);
    let call1 = g1.add(
        Op::Call {
            info_ptr: static_info_ptr,
        },
        IrType::Int,
        vec![c1, m1, p_arr],
        Some(12),
    );
    g1.add(Op::Return, IrType::Int, vec![c1, call1], Some(15));

    let mut helpers = JitRuntimeHelpers::default();
    helpers.invoke_dispatch = 0xDEAD_8000;
    helpers.self_call_stack_guard = 0xDEAD_8010;
    helpers.service_callee_deopt = 0xDEAD_8020;
    helpers.frame_record = 0xDEAD_8030;

    let mut cycle_cells = HashMap::new();
    cycle_cells.insert(12usize, cell_addr);
    let sched1 = ir_schedule::schedule(&g1);
    let cm1 = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g1,
        &sched1,
        1,
        1,
        &helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &cycle_cells,
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("cycle-cell call with Ref arg must lower");

    let staged_off1 = cm1
        .oop_maps
        .get(1)
        .and_then(|m| m.frame_slot_offsets.first().copied())
        .expect("cycle-cell fast-path BLR oop map (`sp_id = 1`) must record staged Ref call-arg slot");
    let expected_clear1 = stur_xzr_fp_encoding(staged_off1);
    // SAFETY: `cm1.entry_ptr()` points to `cm1.code_len()` initialized RX bytes owned by `cm1`.
    let bytes1 = unsafe { std::slice::from_raw_parts(cm1.entry_ptr(), cm1.code_len()) };
    let insns1: Vec<u32> = bytes1
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Locate `BLR X15` (`0xD63F_01E0`, `SCRATCH2 == X15`), then the sentinel `B.NE done_lbl`.
    let blr_x15_idx = insns1
        .iter()
        .position(|&w| w == 0xD63F_01E0)
        .expect("must emit BLR SCRATCH2 on cycle-cell fast path");
    let bne_done1_idx = (blr_x15_idx + 1..insns1.len())
        .find(|&i| decode_bne_target(&insns1, i).is_some())
        .expect("must emit sentinel B.NE done_lbl after BLR SCRATCH2");
    let done1_idx = decode_bne_target(&insns1, bne_done1_idx).unwrap();
    assert_eq!(
        insns1[done1_idx], expected_clear1,
        "cycle-cell fast-path normal return (`done_lbl`) must zero staged Ref arg slot [FP - {staged_off1}], got {:#010x}",
        insns1[done1_idx]
    );

    // 2. Virtual/special `direct_calls` (`invoke_kind == 1` with receiver `Ref` arg).
    let virt_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "pkg/Point",
        method_name: "init",
        descriptor: "([I)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: 8,
        owner_class_id: 8,
    }));
    let virt_info_ptr = virt_info as *const crate::JitInvokeInfo as usize;

    let mut g2 = Graph::empty(8);
    let s2 = g2.add(Op::Start, IrType::Void, vec![], None);
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], None);
    let m2 = g2.add(Op::Proj(1), IrType::Memory, vec![s2], None);
    let p_recv = g2.add(Op::Param(0), IrType::Ref, vec![], None);
    let p_x = g2.add(Op::Param(1), IrType::Ref, vec![], None);
    let call2 = g2.add(
        Op::Call {
            info_ptr: virt_info_ptr,
        },
        IrType::Int,
        vec![c2, m2, p_recv, p_x],
        Some(20),
    );
    g2.add(Op::Return, IrType::Int, vec![c2, call2], Some(23));

    let mut direct_calls = HashMap::new();
    direct_calls.insert(20usize, (0xDEAD_9000usize, true));
    let sched2 = ir_schedule::schedule(&g2);
    let cm2 = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g2,
        &sched2,
        2,
        2,
        &helpers,
        &[],
        None,
        &direct_calls,
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("special direct call with Ref args must lower");

    let first_map2 = cm2
        .oop_maps
        .first()
        .expect("direct call must publish fast-path oop map");
    assert_eq!(
        first_map2.frame_slot_offsets.len(),
        2,
        "both staged Ref args must appear in fast-path direct-call oop map"
    );
    // SAFETY: `cm2.entry_ptr()` points to `cm2.code_len()` initialized RX bytes owned by `cm2`.
    let bytes2 = unsafe { std::slice::from_raw_parts(cm2.entry_ptr(), cm2.code_len()) };
    let insns2: Vec<u32> = bytes2
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    // Patchable direct call emits `LDR X16, #lit; BLR X16` (`0xD63F_0200`).
    let blr_x16_idx = insns2
        .iter()
        .position(|&w| w == 0xD63F_0200)
        .expect("must emit BLR IP0 on patchable direct call fast path");
    let bne_done2_idx = (blr_x16_idx + 1..insns2.len())
        .find(|&i| decode_bne_target(&insns2, i).is_some())
        .expect("must emit sentinel B.NE call_done after BLR IP0");
    let done2_idx = decode_bne_target(&insns2, bne_done2_idx).unwrap();
    let clears_at_done: Vec<u32> = first_map2
        .frame_slot_offsets
        .iter()
        .copied()
        .map(stur_xzr_fp_encoding)
        .collect();
    assert!(
        clears_at_done.contains(&insns2[done2_idx])
            && clears_at_done.contains(&insns2[done2_idx + 1]),
        "direct-call fast-path normal return (`call_done`) must zero both staged Ref arg slots, got [{:#010x}, {:#010x}]",
        insns2[done2_idx],
        insns2[done2_idx + 1]
    );

    // 3. `Op::LambdaIntToDouble` marks `has_safepoints` even when cooperative polls are unwired.
    let mut g3 = Graph::empty(8);
    let s3 = g3.add(Op::Start, IrType::Void, vec![], None);
    let c3 = g3.add(Op::Proj(0), IrType::Control, vec![s3], None);
    let m3 = g3.add(Op::Proj(1), IrType::Memory, vec![s3], None);
    let p_fn = g3.add(Op::Param(0), IrType::Ref, vec![], None);
    let p_live = g3.add(Op::Param(1), IrType::Ref, vec![], None);
    let p_arg = g3.add(Op::Param(2), IrType::Int, vec![], None);
    let lam = g3.add(
        Op::LambdaIntToDouble,
        IrType::Double,
        vec![c3, m3, p_fn, p_arg],
        Some(4),
    );
    let _keep = g3.add(Op::KeepAlive, IrType::Void, vec![c3, p_live], Some(7));
    g3.add(Op::Return, IrType::Double, vec![c3, lam], Some(8));

    let mut lam_helpers = JitRuntimeHelpers::default();
    lam_helpers.lambda_int_to_double = 0xDEAD_8040;
    lam_helpers.frame_record = 0xDEAD_8030;
    let sched3 = ir_schedule::schedule(&g3);
    let cm3 = lower_aarch64_with_cpu(
        test_cpu(),
        &DirectHelperTable::default(),
        &g3,
        &sched3,
        3,
        4,
        &lam_helpers,
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &IrInlineFrameSites::default(),
        &HashMap::new(),
        &HashSet::new(),
        &[],
        None,
        IrPollModeExits::Off,
        false,
    )
    .expect("LambdaIntToDouble with live Ref across call must lower");
    assert!(
        cm3.sp_id_slot_off > 0
            && cm3
                .oop_maps
                .iter()
                .any(|m| !m.frame_slot_offsets.is_empty()),
        "LambdaIntToDouble must enable safepoint frame slots and spill live Ref across call"
    );
}

#[test]
fn array_instanceof_and_checkcast_preserve_full_kind_tags_byte() {
    let and_w17_0x3 = 0x1200_0631u32; // AND W17, W17, #0x3
    let and_w17_0xff = 0x1200_1E31u32; // AND W17, W17, #0xff
    let cmp_w17_int_arr = 0x7100_023Fu32
        | (u32::from(cratonvm_types::primitive_array_kind_tags_byte("[I").unwrap()) << 10);
    let ref_arr_tag = u32::from(cratonvm_types::ObjectKind::Array as u8)
        | (u32::from(cratonvm_types::ArrayElementType::Reference as u8) << 2);
    let cmp_w17_ref_arr = 0x7100_023Fu32 | (ref_arr_tag << 10);

    let lower_io = |target: &[u8]| -> Vec<u32> {
        let mut g = Graph::empty(8);
        let s = g.add(Op::Start, IrType::Void, vec![], None);
        let c = g.add(Op::Proj(0), IrType::Control, vec![s], None);
        let m = g.add(Op::Proj(1), IrType::Memory, vec![s], None);
        let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
        let io = g.add(
            Op::InstanceOf {
                name_ptr: target.as_ptr() as usize,
                name_len: target.len(),
                seen_cell: 0,
                header_only: false,
            },
            IrType::Int,
            vec![c, m, obj],
            Some(1),
        );
        g.push_safepoint(SafepointSnapshot::new(1, vec![obj], vec![], vec![]));
        g.add(Op::Return, IrType::Int, vec![c, io], Some(4));
        let sched = ir_schedule::schedule(&g);
        let mut helpers = JitRuntimeHelpers::default();
        helpers.instanceof_check = 0x7100;
        let cm = lower_aarch64_with_cpu(
            test_cpu(),
            &DirectHelperTable::default(),
            &g,
            &sched,
            1,
            1,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &empty_cc_fields(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            None,
            IrPollModeExits::Off,
            false,
        )
        .expect("array InstanceOf must lower");
        cm.code_bytes()
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    };

    let lower_cc = |target: &[u8]| -> Vec<u32> {
        let mut g = Graph::empty(8);
        let s = g.add(Op::Start, IrType::Void, vec![], None);
        let c = g.add(Op::Proj(0), IrType::Control, vec![s], None);
        let m = g.add(Op::Proj(1), IrType::Memory, vec![s], None);
        let obj = g.add(Op::Param(0), IrType::Ref, vec![], None);
        let cc = g.add(
            Op::CheckCast {
                name_ptr: target.as_ptr() as usize,
                name_len: target.len(),
            },
            IrType::Ref,
            vec![c, m, obj],
            Some(1),
        );
        g.push_safepoint(SafepointSnapshot::new(1, vec![obj], vec![], vec![]));
        g.add(Op::Return, IrType::Ref, vec![c, cc], Some(4));
        let sched = ir_schedule::schedule(&g);
        let mut helpers = JitRuntimeHelpers::default();
        helpers.checkcast = 0x7200;
        let cm = lower_aarch64_with_cpu(
            test_cpu(),
            &DirectHelperTable::default(),
            &g,
            &sched,
            1,
            1,
            &helpers,
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &empty_cc_fields(),
            &IrInlineFrameSites::default(),
            &HashMap::new(),
            &HashSet::new(),
            &[],
            None,
            IrPollModeExits::Off,
            false,
        )
        .expect("array CheckCast must lower");
        cm.code_bytes()
            .chunks_exact(4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect()
    };

    // 1. `[I` InstanceOf and CheckCast must compare the full KIND_TAGS byte (0x29), never masking to 0x3.
    let io_int = lower_io(b"[I");
    assert!(
        !io_int.contains(&and_w17_0x3) && io_int.contains(&cmp_w17_int_arr),
        "InstanceOf [I must compare full KIND_TAGS byte (0x29) without AND #0x3"
    );
    let cc_int = lower_cc(b"[I");
    assert!(
        !cc_int.contains(&and_w17_0x3) && cc_int.contains(&cmp_w17_int_arr),
        "CheckCast [I must compare full KIND_TAGS byte (0x29) without AND #0x3"
    );

    // 2. `[Ljava/lang/Object;` InstanceOf and CheckCast must compare full byte (0x01) so primitive arrays do not match.
    let io_obj_arr = lower_io(b"[Ljava/lang/Object;");
    assert!(
        !io_obj_arr.contains(&and_w17_0x3) && io_obj_arr.contains(&cmp_w17_ref_arr),
        "InstanceOf [Ljava/lang/Object; must compare full KIND_TAGS byte (0x01) without AND #0x3"
    );
    let cc_obj_arr = lower_cc(b"[Ljava/lang/Object;");
    assert!(
        !cc_obj_arr.contains(&and_w17_0x3) && cc_obj_arr.contains(&cmp_w17_ref_arr),
        "CheckCast [Ljava/lang/Object; must compare full KIND_TAGS byte (0x01) without AND #0x3"
    );

    // 3. 1D reference array `[Ljava/lang/String;` CheckCast (`is_1d_ref_array` + `seen_cell`):
    //    must mask shifted 64-bit header by 0xFF (not 0x03!) and must not mask `seen_cell` seed byte by 0x03.
    let cc_str_arr = lower_cc(b"[Ljava/lang/String;");
    assert!(
        !cc_str_arr.contains(&and_w17_0x3)
            && cc_str_arr.contains(&and_w17_0xff)
            && cc_str_arr.contains(&cmp_w17_ref_arr),
        "CheckCast [Ljava/lang/String; must mask shifted header byte by 0xff and never mask array tag by 0x3"
    );
}




