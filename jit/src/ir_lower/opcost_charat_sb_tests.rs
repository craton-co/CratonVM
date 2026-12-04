// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::deopt::DespecRegistry;
use crate::ir::{IrBuilder, MemKind, Op};
use crate::ir_optimize::{optimize_with, OptimizeContext};
use crate::ir_schedule::schedule;
use crate::JitInvokeInfo;
use cratonvm_jit_api::JitRuntimeHelpers;
use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};
use std::collections::{HashMap, HashSet};

fn decode_insns(code: &[u8]) -> Vec<iced_x86::Instruction> {
    let mut decoder = Decoder::new(64, code, DecoderOptions::NONE);
    let mut out = Vec::new();
    while decoder.can_decode() {
        out.push(decoder.decode());
    }
    out
}

pub(super) fn test_helpers() -> JitRuntimeHelpers {
    unsafe extern "C" fn stub() {}
    unsafe extern "C" fn rec(_bci: i64) {}
    unsafe extern "C" fn fallback(_vm: usize, _info: usize, _args: *const i64, _n: usize) -> i64 {
        0
    }
    #[repr(C)]
    struct Gates(u8, u8, u8);
    static GATES: Gates = Gates(0, 0, 0x10);
    let s = stub as *const () as usize;
    JitRuntimeHelpers {
        newarray: s,
        new_object: s,
        anewarray_object: s,
        baload: s,
        bastore: s,
        iaload: s,
        iastore: s,
        aaload: s,
        aastore: s,
        multianewarray_2d: s,
        arraylength: s,
        getfield: s,
        putfield_int: s,
        putfield_long: s,
        putfield_float: s,
        putfield_double: s,
        putfield_object: s,
        getstatic: s,
        putstatic_int: s,
        putstatic_long: s,
        putstatic_float: s,
        putstatic_double: s,
        putstatic_object: s,
        checkcast: s,
        instanceof_check: s,
        throw_aioobe: s,
        throw_arithmetic: s,
        invoke_dispatch: fallback as *const () as usize,
        invoke_virtual_mic: fallback as *const () as usize,
        write_barrier: s,
        satb_pre_write_barrier: s,
        set_throw_bci: rec as *const () as usize,
        uncommon_trap: s,
        throw_exception: s,
        jit_npe_with_action: s,
        dispatch_threw: s,
        jit_frem: s,
        jit_drem: s,
        ref_store_pre_gate: &GATES.0 as *const u8 as usize,
        ref_store_post_gate: &GATES.1 as *const u8 as usize,
        ref_store_post_young_floor: &GATES.2 as *const u8 as usize,
        ..Default::default()
    }
}

#[test]
fn opcost_charat_full_and_osr_hoist_unroll_and_keep_value_resident() {
    let sb = crate::tests::synthetic_string_builder_layout(24);
    let str_layout = crate::tests::synthetic_string_layout(25).with_builder(Some(sb));
    let helpers = test_helpers();

    // long charAt(String t, int n) { long s = 0; for (int i = 0; i < n; i++) s += t.charAt(i & 63); return s; }
    let charat_code = [
        0x09, 0x41, 0x03, 0x36, 0x04,
        0x15, 0x04, 0x1b, 0xa2, 0x00, 0x16,
        0x20, 0x2a, 0x15, 0x04, 0x10, 0x3f, 0x7e,
        0xb6, 0x00, 0x01, 0x85, 0x61, 0x41,
        0x84, 0x04, 0x01, 0xa7, 0xff, 0xea,
        0x20, 0xad,
    ];
    let info_charat = Box::new(JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "charAt",
        descriptor: "(I)C",
        num_jit_args: 2,
        return_type: b'C',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 25,
    });
    let info_charat_ptr = &*info_charat as *const JitInvokeInfo as usize;

    for is_osr in [false, true] {
        let mut b = IrBuilder::new(2, 5);
        b.set_param_types(&[IrType::Ref, IrType::Int]);
        b.set_wide_field_gates(true, true);
        b.set_string_layout(Some(str_layout));
        b.set_invoke_info(HashMap::from([(18usize, (info_charat_ptr, 2usize, b'C'))]));
        b.set_return_descriptor("(Ljava/lang/String;I)J");
        if is_osr {
            b.set_osr_opaque_liveness(
                vec![0x1Fu64; charat_code.len()],
                vec![true; charat_code.len()],
                1,
            );
            b.set_osr_requested_header(Some(5));
        }
        let mut g = b.build(&charat_code, charat_code.len()).expect("charAt IR builds");
        let despec = DespecRegistry::new();
        optimize_with(
            &mut g,
            OptimizeContext {
                despec: Some(&despec),
                method_key: "OpCostRows.charAt:(Ljava/lang/String;I)J",
                osr_route: is_osr,
            },
        );
        g.loop_carried_regs = ir_loop_carried_regs_enabled();
        let sched = schedule(&g);

        // Hoisted invariants: single coder/value/ArrayLength and >= 4x (16x) unrolled ArrayLoad(Byte).
        let live_nodes: Vec<_> = g.nodes.iter().filter(|n| n.op != Op::Dead).collect();
        assert_eq!(
            live_nodes.iter().filter(|n| n.op == Op::ArrayLength).count(),
            1,
            "is_osr={is_osr}: ArrayLength must be hoisted out of loop"
        );
        assert_eq!(
            live_nodes.iter().filter(|n| n.op == Op::Load(MemKind::Ref)).count(),
            1,
            "is_osr={is_osr}: String.value load must be hoisted out of loop"
        );
        assert!(
            live_nodes
                .iter()
                .filter(|n| n.op == Op::ArrayLoad(MemKind::Byte))
                .count()
                >= 16,
            "is_osr={is_osr}: charAt loop must be unrolled >= 4x (expected 16x)"
        );

        let compact_fields = HashMap::from([
            ((18usize, true), (8u32, true, b'[')),
            ((18usize, false), (20u32, false, b'B')),
        ]);
        let inline_sites = crate::ir::IrInlineFrameSites::default();
        let cm = lower_inner(
            &g,
            &sched,
            2,
            5,
            &helpers,
            &HashMap::new(),
            &[],
            None,
            &HashMap::new(),
            &HashMap::new(),
            &compact_fields,
            &inline_sites,
        )
        .unwrap_or_else(|| {
            panic!("CHARAT is_osr={is_osr} lower failed: {:?}", last_lower_bail())
        });

        let insns = decode_insns(cm.code_bytes());
        let byte_loads: Vec<usize> = insns
            .iter()
            .enumerate()
            .filter(|(_, ins)| {
                ins.mnemonic() == Mnemonic::Movzx
                    && ins.op0_register() == Register::EAX
                    && ins.op1_kind() == OpKind::Memory
                    && ins.memory_index() == Register::RCX
                    && ins.memory_displacement64() == 0x10
            })
            .map(|(i, _)| i)
            .collect();
        assert!(
            byte_loads.len() >= 16,
            "is_osr={is_osr}: expected >= 16 direct movzx byte [base+rcx+0x10] loads, got {}",
            byte_loads.len()
        );

        let loop_start = byte_loads[0];
        let loop_end = byte_loads[15] + 2;
        let unrolled_slice = &insns[loop_start..=loop_end];
        let has_and_0xff = unrolled_slice.iter().any(|ins| {
            ins.mnemonic() == Mnemonic::And
                && matches!(ins.op1_kind(), OpKind::Immediate8 | OpKind::Immediate32)
                && ins.immediate(1) == 0xff
        });
        assert!(
            !has_and_0xff,
            "is_osr={is_osr}: unrolled charAt loop must not emit redundant `and ..., 0xff`"
        );
        let has_movsxd = unrolled_slice
            .iter()
            .any(|ins| ins.mnemonic() == Mnemonic::Movsxd);
        assert!(
            !has_movsxd,
            "is_osr={is_osr}: unrolled charAt loop must not emit `movsxd` after zero-extending `movzx`"
        );
        let has_rbp_access = unrolled_slice.iter().any(|ins| {
            (0..ins.op_count()).any(|op_i| {
                ins.op_kind(op_i) == OpKind::Memory && ins.memory_base() == Register::RBP
            })
        });
        assert!(
            !has_rbp_access,
            "is_osr={is_osr}: unrolled charAt loop must keep value[], index, and sum in registers without [rbp-...] spills/reloads"
        );
    }
}

fn sb_append_test_bytecode(base_char: u16, mask: u16, with_new_sb: bool) -> Vec<u8> {
    let base_hi = (base_char >> 8) as u8;
    let base_lo = base_char as u8;
    let mask_hi = (mask >> 8) as u8;
    let mask_lo = mask as u8;
    if with_new_sb {
        // new StringBuilder(64); loop adding (char)(base + (i & mask))
        vec![
            0xbb, 0x00, 0x04, 0x59, 0x10, 0x40, 0xb7, 0x00, 0x05, 0x4c,
            0x09, 0x41, 0x03, 0x36, 0x04,
            0x15, 0x04, 0x1a, 0xa2, 0x00, 0x2f,
            0x2b, 0x11, base_hi, base_lo, 0x15, 0x04, 0x11, mask_hi, mask_lo, 0x7e, 0x60, 0x92,
            0xb6, 0x00, 0x01, 0x57,
            0x2b, 0xb6, 0x00, 0x02, 0x10, 0x40, 0xa0, 0x00, 0x10,
            0x20, 0x2b, 0xb6, 0x00, 0x02, 0x85, 0x61, 0x41,
            0x2b, 0x03, 0xb6, 0x00, 0x03,
            0x84, 0x04, 0x01, 0xa7, 0xff, 0xd1,
            0x20, 0xad,
        ]
    } else {
        // Passed-in StringBuilder param0; loop adding (char)(base + (i & mask))
        vec![
            0x09, 0x41, 0x03, 0x36, 0x04,
            0x15, 0x04, 0x1b, 0xa2, 0x00, 0x2f,
            0x2a, 0x11, base_hi, base_lo, 0x15, 0x04, 0x11, mask_hi, mask_lo, 0x7e, 0x60, 0x92,
            0xb6, 0x00, 0x01, 0x57,
            0x2a, 0xb6, 0x00, 0x02, 0x10, 0x40, 0xa0, 0x00, 0x10,
            0x20, 0x2a, 0xb6, 0x00, 0x02, 0x85, 0x61, 0x41,
            0x2a, 0x03, 0xb6, 0x00, 0x03,
            0x84, 0x04, 0x01, 0xa7, 0xff, 0xd1,
            0x20, 0xad,
        ]
    }
}

fn compile_sb_append_case(base_char: u16, mask: u16, with_new_sb: bool) -> (Graph, Vec<u8>) {
    let sb = crate::tests::synthetic_string_builder_layout(24);
    let str_layout = crate::tests::synthetic_string_layout(25).with_builder(Some(sb));
    let helpers = test_helpers();
    let info_append = Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "append",
        descriptor: "(C)Ljava/lang/StringBuilder;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 24,
    });
    let info_len = Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "length",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 24,
    });
    let info_set_len = Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "setLength",
        descriptor: "(I)V",
        num_jit_args: 2,
        return_type: b'V',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 24,
    });
    let info_init = Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "<init>",
        descriptor: "(I)V",
        num_jit_args: 2,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 24,
        owner_class_id: 24,
    });
    let code = sb_append_test_bytecode(base_char, mask, with_new_sb);
    let mut b = IrBuilder::new(if with_new_sb { 1 } else { 2 }, 5);
    if with_new_sb {
        b.set_param_types(&[IrType::Int]);
        b.set_new_info(
            HashMap::from([(0usize, (24u32, 32usize))]),
            HashSet::from([6usize]),
        );
        b.set_invoke_info(HashMap::from([
            (6usize, (&*info_init as *const JitInvokeInfo as usize, 2usize, b'V')),
            (33usize, (&*info_append as *const JitInvokeInfo as usize, 2usize, b'L')),
            (38usize, (&*info_len as *const JitInvokeInfo as usize, 1usize, b'I')),
            (48usize, (&*info_len as *const JitInvokeInfo as usize, 1usize, b'I')),
            (56usize, (&*info_set_len as *const JitInvokeInfo as usize, 2usize, b'V')),
        ]));
        b.set_return_descriptor("(I)J");
    } else {
        b.set_param_types(&[IrType::Ref, IrType::Int]);
        b.set_invoke_info(HashMap::from([
            (23usize, (&*info_append as *const JitInvokeInfo as usize, 2usize, b'L')),
            (28usize, (&*info_len as *const JitInvokeInfo as usize, 1usize, b'I')),
            (38usize, (&*info_len as *const JitInvokeInfo as usize, 1usize, b'I')),
            (46usize, (&*info_set_len as *const JitInvokeInfo as usize, 2usize, b'V')),
        ]));
        b.set_return_descriptor("(Ljava/lang/StringBuilder;I)J");
    }
    b.set_wide_field_gates(true, true);
    b.set_string_layout(Some(str_layout));
    let mut g = b.build(&code, code.len()).expect("sbAppend IR builds");
    let despec = DespecRegistry::new();
    optimize_with(
        &mut g,
        OptimizeContext {
            despec: Some(&despec),
            method_key: if with_new_sb {
                "OpCostRows.sbAppend:(I)J"
            } else {
                "OpCostRows.sbAppend:(Ljava/lang/StringBuilder;I)J"
            },
            osr_route: false,
        },
    );
    g.loop_carried_regs = ir_loop_carried_regs_enabled();
    let sched = schedule(&g);
    let cm = lower(&g, &sched, if with_new_sb { 1 } else { 2 }, 5, &helpers)
        .expect("sbAppend lowers cleanly");
    (g, cm.code_bytes().to_vec())
}

#[test]
fn opcost_sb_append_eliminates_latin1_check_and_negative_keeps_utf16_guard() {
    for with_new_sb in [false, true] {
        let (latin1_graph, code) = compile_sb_append_case(b'a' as u16, 15, with_new_sb);
        let live_nodes: Vec<_> = latin1_graph
            .nodes
            .iter()
            .filter(|n| n.op != Op::Dead)
            .collect();
        assert_eq!(
            live_nodes.iter().filter(|n| n.op == Op::UShr).count(),
            0,
            "with_new_sb={with_new_sb}: Latin1 range proof must eliminate `(ch >>> 8) == 0` UShr check"
        );
        assert_eq!(
            live_nodes
                .iter()
                .filter(|n| n.op == Op::ArrayStore(MemKind::Byte))
                .count(),
            1,
            "with_new_sb={with_new_sb}: expected single Latin1 ArrayStore(Byte)"
        );

        let insns = decode_insns(&code);
        assert!(
            insns.iter().any(|ins| {
                ins.mnemonic() == Mnemonic::Mov
                    && ins.op0_kind() == OpKind::Memory
                    && ins.memory_index() == Register::RCX
                    && ins.memory_displacement64() == 0x10
            }),
            "with_new_sb={with_new_sb}: expected direct byte store [rax+rcx+0x10]"
        );
        // No `shr ..., 8` Latin1 range shift remains in machine code.
        assert!(
            !insns.iter().any(|ins| {
                ins.mnemonic() == Mnemonic::Shr
                    && matches!(ins.op1_kind(), OpKind::Immediate8 | OpKind::Immediate32)
                    && ins.immediate(1) == 8
            }),
            "with_new_sb={with_new_sb}: UTF-16 shift-by-8 guard should not remain in x64"
        );
    }

    // Negative check: `'a' + (i & 0x1ff)` spans > 0xFF and MUST preserve the `(ch >>> 8) == 0` guard.
    let (non_latin1_graph, non_latin1_code) = compile_sb_append_case(b'a' as u16, 0x01ff, false);
    assert!(
        non_latin1_graph.nodes.iter().any(|n| n.op == Op::UShr),
        "char spanning > 0xFF must NOT drop `(ch >>> 8) == 0` check"
    );
    let non_latin1_insns = decode_insns(&non_latin1_code);
    assert!(
        non_latin1_insns.iter().any(|ins| {
            ins.mnemonic() == Mnemonic::Shr
                && matches!(ins.op1_kind(), OpKind::Immediate8 | OpKind::Immediate32)
                && ins.immediate(1) == 8
        }),
        "char spanning > 0xFF must preserve `shr ..., 8` guard in x64"
    );
}

#[test]
fn opcost_block_exit_ref_owners_ignores_sibling_phi_and_caller_saved() {
    // static Object test(Object a, Object b, int flag) {
    //   Object r = b; if (flag == 0) goto L_merge;
    //   r = a; if (flag == 1) goto L_sib;
    //   L_merge: return r; // Phi(b, a)
    //   L_sib: return a;   // single-pred sibling of B_if
    // }
    // Locals: 0=a, 1=b, 2=flag, 3=r
    let code = [
        0x2b, 0x3a, 0x03,             // 0: aload_1; astore_3
        0x1c, 0x99, 0x00, 0x0b,       // 3: iload_2; ifeq 15 (pc 4 + 11 = 15, L_merge)
        0x2a, 0x3a, 0x03,             // 7: aload_0; astore_3
        0x1c, 0x04, 0x9f, 0x00, 0x06, // 10: iload_2; iconst_1; if_icmpeq 18 (pc 12 + 6 = 18, L_sib)
        0x19, 0x03, 0xb0,             // 15: aload_3; areturn (L_merge)
        0x2a, 0xb0,                   // 18: aload_0; areturn (L_sib)
    ];
    let mut b = IrBuilder::new(3, 4);
    b.set_param_types(&[IrType::Ref, IrType::Ref, IrType::Int]);
    b.set_return_descriptor("(Ljava/lang/Object;Ljava/lang/Object;I)Ljava/lang/Object;");
    let graph = Box::leak(Box::new(b.build(&code, code.len()).expect("IR builds")));
    let mut raw_sched = schedule(graph);
    let phi_id = graph
        .nodes
        .iter()
        .position(|n| n.op == Op::Phi && n.ty == IrType::Ref)
        .expect("Ref Phi at L_merge") as NodeId;
    let mut params = graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| matches!(n.op, Op::Param(0 | 1)).then_some(i as NodeId));
    let param_a = params.next().expect("param a");
    let param_b = params.next().expect("param b");

    // Locate `merge_block` (holding `phi_id`) and the `Op::If` block `b_if` whose
    // outgoing `Proj` targets `merge_block`, then fold that `Proj` onto `b_if`
    // so `Op::If` calls `emit_phi_copies(b_if, merge_block)` directly on one arm
    // while keeping its sibling `sib_block` (`preds == [b_if]`).
    let merge_block = raw_sched
        .blocks
        .iter()
        .position(|blk| blk.nodes.contains(&phi_id))
        .expect("merge block");
    let b_if = raw_sched
        .blocks
        .iter()
        .position(|blk| {
            blk.terminator
                .is_some_and(|t| graph.nodes[t as usize].op == Op::If)
                && blk.successors.len() == 2
                && blk.successors.iter().any(|&s| {
                    raw_sched.blocks[s].successors == vec![merge_block]
                        && raw_sched.blocks[s].nodes.is_empty()
                        && raw_sched.blocks[s].terminator.is_none()
                })
        })
        .expect("Op::If block with proj arm into merge");
    let proj_to_merge = raw_sched.blocks[b_if]
        .successors
        .iter()
        .copied()
        .find(|&s| raw_sched.blocks[s].successors == vec![merge_block])
        .expect("proj arm into merge");
    let sib_block = raw_sched.blocks[b_if]
        .successors
        .iter()
        .copied()
        .find(|&s| s != proj_to_merge)
        .expect("sibling successor block");
    let proj_ctrl = raw_sched.blocks[proj_to_merge].ctrl;
    raw_sched.node_to_block[proj_ctrl as usize] = b_if;
    for s in &mut raw_sched.blocks[b_if].successors {
        if *s == proj_to_merge {
            *s = merge_block;
        }
    }
    for p in &mut raw_sched.blocks[merge_block].predecessors {
        if *p == proj_to_merge {
            *p = b_if;
        }
    }
    let sched = Box::leak(Box::new(raw_sched));
    let plan = Box::leak(Box::new(plan_slots(graph, sched, None)));
    assert_eq!(sched.blocks[sib_block].predecessors, vec![b_if]);
    assert!(b_if < sib_block);

    let mut lo = super::tests::lowerer_over(graph, sched, plan, 8192);
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.ls_caller_saved_on = false;
    let n = graph.nodes.len();
    let mut gp_reg_of = vec![None; n];
    let caller_saved_reg = super::IR_LS_CALLER_SAVED_GPRS[0];
    gp_reg_of[phi_id as usize] = Some(13); // R13 (callee-saved, target of arm 0->merge phi copy)
    gp_reg_of[param_a as usize] = Some(14); // R14 (callee-saved, live before Op::If)
    gp_reg_of[param_b as usize] = Some(caller_saved_reg); // caller-saved; must NOT leak across blocks
    lo.set_residency(super::RegResidency {
        reg_of: vec![None; n],
        gp_reg_of,
        promoted: 3,
        demoted: 0,
        peak_live: 3,
        splits: super::LsSplitPlan::default(),
        phi_census: super::PhiCensus::default(),
        poll_fp_reloads: std::collections::HashMap::new(),
        caller_saved_republish: Vec::new(),
    });
    lo.mark_gp_reg_live(param_a);
    lo.mark_gp_reg_live(param_b);
    lo.defined_nodes[param_a as usize] = true;
    lo.defined_nodes[param_b as usize] = true;

    for idx in 0..=b_if {
        lo.lower_block(idx);
    }
    // `lower_block(b_if)` ran `emit_phi_copies(b_if, merge_block)` which published `phi_id` into R13.
    // Restoring `b_if`'s exit ref snapshot at `sib_block` must NOT inherit `phi_id` in R13 and
    // must NOT preserve caller-saved RSI (`param_b`), while keeping callee-saved R14 (`param_a`).
    lo.restore_block_exit_ref_owners(b_if);
    assert_ne!(
        lo.gp_reg_owner[13],
        Some(phi_id),
        "sibling block must not inherit Merge arm's Phi ref in R13"
    );
    assert!(
        lo.resident_gpr(phi_id).is_none(),
        "sibling block must not consider Merge arm's Phi live"
    );
    assert_eq!(
        lo.gp_reg_owner[14],
        Some(param_a),
        "sibling block must preserve pre-terminator callee-saved Ref in R14"
    );
    assert_eq!(lo.resident_gpr(param_a), Some(14));
    assert!(
        lo.resident_gpr(param_b).is_none(),
        "caller-saved RSI must not leak across block boundary when ls_caller_saved_on is false"
    );
}

#[test]
fn w13_sb_append_unrolled_elides_capacity_guards_and_overwritten_count_stores() {
    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let fifteen = g.add(Op::Const(15), IrType::Int, vec![], None);
    let sixty_four = g.add(Op::Const(64), IrType::Int, vec![], None);
    let ninety_seven = g.add(Op::Const(97), IrType::Int, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let f_val = g.add(Op::Const(0), IrType::Int, vec![], None);
    let f_cnt = g.add(Op::Const(1), IrType::Int, vec![], None);
    let f_cod = g.add(Op::Const(2), IrType::Int, vec![], None);

    // Model spliced `new StringBuilder(64)`: New + NewArray(Byte, 64) + field stores (value, coder=0, count=0).
    g.push_safepoint(SafepointSnapshot::new(0, vec![n], vec![], vec![]));
    let sb = g.add(
        Op::New {
            class_id: 24,
            num_fields: 3,
        },
        IrType::Ref,
        vec![entry, mem0],
        Some(0),
    );
    g.set_node_frame_snapshot(sb, 0);
    let val_new = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![entry, sb, sixty_four],
        Some(1000),
    );
    let init_val = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![entry, val_new, sb, f_val, val_new],
        Some(1001),
    );
    let init_cod = g.add(
        Op::Store(MemKind::Byte),
        IrType::Memory,
        vec![entry, init_val, sb, f_cod, zero],
        Some(1002),
    );
    let init_cnt = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![entry, init_cod, sb, f_cnt, zero],
        Some(1003),
    );
    g.finalizer_free_new_classes.insert(24);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![sb, n, zero, zero_l],
        vec![],
        vec![],
    ));

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(15));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(15));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(15));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, init_cnt, NO_NODE], Some(15));

    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(18));
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, loop_cmp], Some(18));
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(21));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], Some(63));

    g.push_safepoint(SafepointSnapshot::new(
        15,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let sb_ex = g.add(Op::ExactClassIs { class_id: 24 }, IrType::Int, vec![sb], None);
    let sb_eg = g.add(
        Op::Guard { bci: 31 },
        IrType::Void,
        vec![body, sb_ex],
        Some(31),
    );
    g.push_safepoint(SafepointSnapshot::new(
        31,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    g.set_node_frame_snapshot(sb_eg, 3);

    let masked_i = g.add(Op::And, IrType::Int, vec![i_phi, fifteen], None);
    let ch_raw = g.add(Op::Add, IrType::Int, vec![ninety_seven, masked_i], None);
    let ch = g.add(Op::I2C, IrType::Int, vec![ch_raw], None);
    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, mem_phi, sb, f_cod, sb_eg],
        Some(31),
    );
    let c_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], None);
    let cg = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, c_eq0], Some(31));
    g.set_node_frame_snapshot(cg, 3);

    let val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, coder, sb, f_val, sb_eg],
        Some(31),
    );
    let v_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null_ref], None);
    let vg = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, v_ne], Some(31));
    g.set_node_frame_snapshot(vg, 3);

    let cnt = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, val, sb, f_cnt, sb_eg],
        Some(31),
    );
    let cap = g.add(Op::ArrayLength, IrType::Int, vec![body, cnt, val, vg], Some(31));
    let cnt_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![cnt, zero], None);
    let ge0_g = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, cnt_ge0], Some(31));
    g.set_node_frame_snapshot(ge0_g, 3);
    let cnt_lt_cap = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![cnt, cap], None);
    let lt_cap_g = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, cnt_lt_cap], Some(31));
    g.set_node_frame_snapshot(lt_cap_g, 3);

    let arr_st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body, cap, val, cnt, ch],
        Some(31),
    );
    g.set_node_frame_snapshot(arr_st, 3);
    let next_cnt = g.add(Op::Add, IrType::Int, vec![cnt, one], None);
    let cnt_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![body, arr_st, sb, f_cnt, next_cnt],
        Some(31),
    );
    g.set_node_frame_snapshot(cnt_st, 3);

    let len1 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, cnt_st, sb, f_cnt, sb_eg],
        Some(36),
    );
    let len_ne_64 = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![len1, sixty_four], None);
    let reset_if = g.add(Op::If, IrType::Control, vec![body, len_ne_64], Some(41));
    let arm_keep = g.add(Op::Proj(0), IrType::Control, vec![reset_if], None);
    let arm_reset = g.add(Op::Proj(1), IrType::Control, vec![reset_if], None);

    g.push_safepoint(SafepointSnapshot::new(
        46,
        vec![sb, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let len2 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![arm_reset, cnt_st, sb, f_cnt, sb_eg],
        Some(46),
    );
    let len2_l = g.add(Op::I2L, IrType::Long, vec![len2], None);
    let s_true = g.add(Op::Add, IrType::Long, vec![s_phi, len2_l], None);
    let rst_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![arm_reset, cnt_st, sb, f_cnt, zero],
        Some(54),
    );
    g.set_node_frame_snapshot(rst_st, 4);

    let join = g.add(Op::Merge, IrType::Control, vec![arm_keep, arm_reset], Some(57));
    let s_join = g.add(Op::Phi, IrType::Long, vec![join, s_phi, s_true], Some(57));
    let mem_join = g.add(Op::Phi, IrType::Memory, vec![join, cnt_st, rst_st], Some(57));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(57));

    g.set_input(hdr, 1, join);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_join);
    g.set_input(mem_phi, 2, mem_join);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(63));

    let despec = DespecRegistry::new();
    optimize_with(
        &mut g,
        OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.sbAppend:(I)J",
            osr_route: false,
        },
    );
    let in_loop_guards: Vec<_> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, nd)| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) != Some(entry))
        .map(|(id, nd)| (id, nd.op.clone(), nd.inputs.to_vec()))
        .collect();
    let live_arr_stores = g
        .nodes
        .iter()
        .filter(|nd| nd.op == Op::ArrayStore(MemKind::Byte))
        .count();
    assert!(
        live_arr_stores >= 5,
        "expected 4x main + 1 post ArrayStore, got {live_arr_stores}"
    );
    assert!(
        in_loop_guards.is_empty(),
        "expected 0 in-loop Guards in unrolled sbAppend, got {in_loop_guards:?}"
    );
    let vr = crate::ir_verify::verify_graph_at_phase(&g, "post-optimize");
    assert!(vr.is_ok(), "post-optimize IR must verify cleanly: {vr:?}");
}

#[test]
fn opcost_sb_append_marks_value_byte_array_and_no_redundant_and_40h_spills() {
    let sb = crate::tests::synthetic_string_builder_layout(24);
    let str_layout = crate::tests::synthetic_string_layout(25).with_builder(Some(sb));
    let helpers = test_helpers();

    // 1. Both unhoisted and hoisted `StringBuilder.value` loads must be in `byte_array_nodes`
    //    and lowered without a `boolean[]` KIND_TAGS_BYTE_OFFSET check.
    let (latin1_graph, code) = compile_sb_append_case(b'a' as u16, 15, false);
    let live_val_loads: Vec<NodeId> = latin1_graph
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n.op == Op::Load(MemKind::Ref)).then_some(i as NodeId))
        .collect();
    assert!(!live_val_loads.is_empty(), "expected StringBuilder.value load");
    for vid in &live_val_loads {
        assert!(
            latin1_graph.byte_array_nodes.contains(vid),
            "StringBuilder.value load n{vid} must be in byte_array_nodes"
        );
    }
    let bool_tag = cratonvm_types::primitive_array_kind_tags_byte("[Z").unwrap();
    let insns = decode_insns(&code);
    let has_bool_tag_cmp = insns.iter().any(|ins| {
        ins.mnemonic() == Mnemonic::Cmp
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_displacement64() == cratonvm_types::KIND_TAGS_BYTE_OFFSET as u64
            && matches!(ins.op1_kind(), OpKind::Immediate8 | OpKind::Immediate32)
            && ins.immediate(1) == bool_tag as u64
    });
    assert!(
        !has_bool_tag_cmp,
        "sbAppend must not emit boolean[] KIND_TAGS_BYTE_OFFSET check on StringBuilder.value"
    );

    // 2. Unrolled sbAppend with `new StringBuilder(64)` + `if (sb.length() == 64) { s += sb.length(); sb.setLength(0); }`:
    //    inspect IR/x64 for `and eax, 0x40; mov [rbp-..], rax` and `byte_array_nodes` after hoist.
    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let fifteen = g.add(Op::Const(15), IrType::Int, vec![], None);
    let sixty_four = g.add(Op::Const(64), IrType::Int, vec![], None);
    let ninety_seven = g.add(Op::Const(97), IrType::Int, vec![], None);
    let null_ref = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let f_val = g.add(Op::Const(i64::from(sb.value_field_index)), IrType::Int, vec![], None);
    let f_cnt = g.add(Op::Const(i64::from(sb.count_field_index)), IrType::Int, vec![], None);
    let f_cod = g.add(Op::Const(i64::from(sb.coder_field_index)), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(0, vec![n], vec![], vec![]));
    let sb_node = g.add(
        Op::New {
            class_id: 24,
            num_fields: 3,
        },
        IrType::Ref,
        vec![entry, mem0],
        Some(0),
    );
    g.set_node_frame_snapshot(sb_node, 0);
    let val_new = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![entry, mem0, sixty_four],
        Some(1000),
    );
    let init_val = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![entry, val_new, sb_node, f_val, val_new],
        Some(1001),
    );
    let init_cod = g.add(
        Op::Store(MemKind::Byte),
        IrType::Memory,
        vec![entry, init_val, sb_node, f_cod, zero],
        Some(1002),
    );
    let init_cnt = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![entry, init_cod, sb_node, f_cnt, zero],
        Some(1003),
    );
    g.finalizer_free_new_classes.insert(24);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![sb_node, n, zero, zero_l],
        vec![],
        vec![],
    ));

    let hdr = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(15));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, zero, NO_NODE], Some(15));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(15));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, init_cnt, NO_NODE], Some(15));

    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(18));
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, loop_cmp], Some(18));
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], Some(21));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], Some(63));

    g.push_safepoint(SafepointSnapshot::new(
        15,
        vec![sb_node, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let sb_ex = g.add(Op::ExactClassIs { class_id: 24 }, IrType::Int, vec![sb_node], None);
    let sb_eg = g.add(
        Op::Guard { bci: 31 },
        IrType::Void,
        vec![body, sb_ex],
        Some(31),
    );
    g.push_safepoint(SafepointSnapshot::new(
        31,
        vec![sb_node, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    g.set_node_frame_snapshot(sb_eg, 3);

    let masked_i = g.add(Op::And, IrType::Int, vec![i_phi, fifteen], None);
    let ch_raw = g.add(Op::Add, IrType::Int, vec![ninety_seven, masked_i], None);
    let ffff = g.add(Op::Const(0xFFFF), IrType::Int, vec![], None);
    let ch = g.add(Op::And, IrType::Int, vec![ch_raw, ffff], None);
    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, mem_phi, sb_node, f_cod, sb_eg],
        Some(31),
    );
    let c_eq0 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], None);
    let cg = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, c_eq0], Some(31));
    g.set_node_frame_snapshot(cg, 3);

    let val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, coder, sb_node, f_val, sb_eg],
        Some(31),
    );
    g.byte_array_nodes.insert(val);
    let v_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null_ref], None);
    let vg = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, v_ne], Some(31));
    g.set_node_frame_snapshot(vg, 3);

    let cnt = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, val, sb_node, f_cnt, sb_eg],
        Some(31),
    );
    let cap = g.add(Op::ArrayLength, IrType::Int, vec![body, cnt, val, vg], Some(31));
    let cnt_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![cnt, zero], None);
    let ge0_g = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, cnt_ge0], Some(31));
    g.set_node_frame_snapshot(ge0_g, 3);
    let cnt_lt_cap = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![cnt, cap], None);
    let lt_cap_g = g.add(Op::Guard { bci: 31 }, IrType::Void, vec![body, cnt_lt_cap], Some(31));
    g.set_node_frame_snapshot(lt_cap_g, 3);

    let arr_st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body, cap, val, cnt, ch],
        Some(31),
    );
    g.set_node_frame_snapshot(arr_st, 3);
    let next_cnt = g.add(Op::Add, IrType::Int, vec![cnt, one], None);
    let cnt_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![body, arr_st, sb_node, f_cnt, next_cnt],
        Some(31),
    );
    g.set_node_frame_snapshot(cnt_st, 3);

    let len1 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, cnt_st, sb_node, f_cnt, sb_eg],
        Some(36),
    );
    let len_ne_64 = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![len1, sixty_four], None);
    let reset_if = g.add(Op::If, IrType::Control, vec![body, len_ne_64], Some(41));
    let arm_keep = g.add(Op::Proj(0), IrType::Control, vec![reset_if], None);
    let arm_reset = g.add(Op::Proj(1), IrType::Control, vec![reset_if], None);

    g.push_safepoint(SafepointSnapshot::new(
        46,
        vec![sb_node, n, i_phi, s_phi],
        vec![],
        vec![],
    ));
    let len2 = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![arm_reset, cnt_st, sb_node, f_cnt, sb_eg],
        Some(46),
    );
    let len2_l = g.add(Op::I2L, IrType::Long, vec![len2], None);
    let s_true = g.add(Op::Add, IrType::Long, vec![s_phi, len2_l], None);
    let rst_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![arm_reset, cnt_st, sb_node, f_cnt, zero],
        Some(54),
    );
    g.set_node_frame_snapshot(rst_st, 4);

    let join = g.add(Op::Merge, IrType::Control, vec![arm_keep, arm_reset], Some(57));
    let s_join = g.add(Op::Phi, IrType::Long, vec![join, s_phi, s_true], Some(57));
    let mem_join = g.add(Op::Phi, IrType::Memory, vec![join, cnt_st, rst_st], Some(57));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(57));

    g.set_input(hdr, 1, join);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_join);
    g.set_input(mem_phi, 2, mem_join);
    g.exit = g.add(Op::Return, IrType::Long, vec![exit, s_phi], Some(63));
    g.string_layout = Some(str_layout);
    g.finalizer_free_new_classes.insert(24);

    let despec = DespecRegistry::new();
    optimize_with(
        &mut g,
        OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.sbAppend:(I)J",
            osr_route: false,
        },
    );
    let in_loop_guards: Vec<_> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, nd)| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) != Some(entry))
        .map(|(id, nd)| (id, nd.op.clone(), nd.inputs.to_vec()))
        .collect();
    let live_arr_stores = g
        .nodes
        .iter()
        .filter(|nd| nd.op == Op::ArrayStore(MemKind::Byte))
        .count();
    assert!(
        live_arr_stores >= 5,
        "expected 4x main + 1 post ArrayStore, got {live_arr_stores}"
    );
    assert!(
        in_loop_guards.is_empty(),
        "expected 0 in-loop Guards in unrolled sbAppend after pow2 reset matching, got {in_loop_guards:?}"
    );
    g.loop_carried_regs = ir_loop_carried_regs_enabled();
    let sched = schedule(&g);
    let cm = lower(&g, &sched, 1, 5, &helpers)
        .unwrap_or_else(|| panic!("sbAppend unrolled lowers: {:?}", last_lower_bail()));
    let u_insns = decode_insns(cm.code_bytes());
    let u_bool_cmp = u_insns.iter().any(|ins| {
        ins.mnemonic() == Mnemonic::Cmp
            && ins.op0_kind() == OpKind::Memory
            && ins.memory_displacement64() == cratonvm_types::KIND_TAGS_BYTE_OFFSET as u64
            && matches!(ins.op1_kind(), OpKind::Immediate8 | OpKind::Immediate32)
            && ins.immediate(1) == bool_tag as u64
    });
    assert!(
        !u_bool_cmp,
        "unrolled sbAppend must not emit boolean[] KIND_TAGS_BYTE_OFFSET check"
    );

    // 3. Hoisting an invariant `StringBuilder.value` load (`Param(0)` receiver) must
    //    preserve `byte_array_nodes` on the hoisted `Op::Load(MemKind::Ref)`.
    let mut hp = Graph::empty(4);
    let hp_start = hp.add(Op::Start, IrType::Control, vec![], Some(0));
    hp.entry = hp_start;
    let hp_entry = hp.add(Op::Proj(0), IrType::Control, vec![hp_start], Some(0));
    let hp_mem0 = hp.add(Op::Proj(1), IrType::Memory, vec![hp_start], Some(0));
    let hp_sb = hp.add(Op::Param(0), IrType::Ref, vec![hp_start], None);
    let hp_n = hp.add(Op::Param(1), IrType::Int, vec![hp_start], None);
    let hp_zero = hp.add(Op::Const(0), IrType::Int, vec![], None);
    let hp_one = hp.add(Op::Const(1), IrType::Int, vec![], None);
    let hp_64 = hp.add(Op::Const(64), IrType::Int, vec![], None);
    let hp_fval = hp.add(Op::Const(i64::from(sb.value_field_index)), IrType::Int, vec![], None);
    let hp_fcnt = hp.add(Op::Const(i64::from(sb.count_field_index)), IrType::Int, vec![], None);
    let hp_fcod = hp.add(Op::Const(i64::from(sb.coder_field_index)), IrType::Int, vec![], None);
    let hp_null = hp.add(Op::Const(0), IrType::Ref, vec![], None);
    hp.push_safepoint(SafepointSnapshot::new(10, vec![hp_sb, hp_n, hp_zero], vec![], vec![]));
    let hp_hdr = hp.add(Op::Merge, IrType::Control, vec![hp_entry, NO_NODE], Some(15));
    let hp_i = hp.add(Op::Phi, IrType::Int, vec![hp_hdr, hp_zero, NO_NODE], Some(15));
    let hp_mem = hp.add(Op::Phi, IrType::Memory, vec![hp_hdr, hp_mem0, NO_NODE], Some(15));
    let hp_cmp = hp.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![hp_i, hp_n], Some(18));
    let hp_if = hp.add(Op::If, IrType::Control, vec![hp_hdr, hp_cmp], Some(18));
    let hp_body = hp.add(Op::Proj(0), IrType::Control, vec![hp_if], Some(21));
    let hp_exit = hp.add(Op::Proj(1), IrType::Control, vec![hp_if], Some(40));
    hp.push_safepoint(SafepointSnapshot::new(15, vec![hp_sb, hp_n, hp_i], vec![], vec![]));
    let hp_ex = hp.add(Op::ExactClassIs { class_id: 24 }, IrType::Int, vec![hp_sb], None);
    let hp_eg = hp.add(Op::Guard { bci: 31 }, IrType::Void, vec![hp_body, hp_ex], Some(31));
    hp.push_safepoint(SafepointSnapshot::new(31, vec![hp_sb, hp_n, hp_i], vec![], vec![]));
    hp.set_node_frame_snapshot(hp_eg, 2);
    let hp_cod = hp.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![hp_body, hp_mem, hp_sb, hp_fcod, hp_eg],
        Some(31),
    );
    let hp_ceq0 = hp.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![hp_cod, hp_zero], None);
    let hp_cg = hp.add(Op::Guard { bci: 31 }, IrType::Void, vec![hp_body, hp_ceq0], Some(31));
    hp.set_node_frame_snapshot(hp_cg, 2);
    let hp_val = hp.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![hp_body, hp_cod, hp_sb, hp_fval, hp_eg],
        Some(31),
    );
    hp.byte_array_nodes.insert(hp_val);
    let hp_vne = hp.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![hp_val, hp_null], None);
    let hp_vg = hp.add(Op::Guard { bci: 31 }, IrType::Void, vec![hp_body, hp_vne], Some(31));
    hp.set_node_frame_snapshot(hp_vg, 2);
    let hp_cnt = hp.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![hp_body, hp_val, hp_sb, hp_fcnt, hp_eg],
        Some(31),
    );
    let hp_cap = hp.add(Op::ArrayLength, IrType::Int, vec![hp_body, hp_cnt, hp_val, hp_vg], Some(31));
    let hp_ge0 = hp.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![hp_cnt, hp_zero], None);
    let hp_ge0g = hp.add(Op::Guard { bci: 31 }, IrType::Void, vec![hp_body, hp_ge0], Some(31));
    hp.set_node_frame_snapshot(hp_ge0g, 2);
    let hp_ltc = hp.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![hp_cnt, hp_cap], None);
    let hp_ltcg = hp.add(Op::Guard { bci: 31 }, IrType::Void, vec![hp_body, hp_ltc], Some(31));
    hp.set_node_frame_snapshot(hp_ltcg, 2);
    let hp_ast = hp.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![hp_body, hp_cap, hp_val, hp_cnt, hp_64],
        Some(31),
    );
    hp.set_node_frame_snapshot(hp_ast, 2);
    let hp_next_cnt = hp.add(Op::Add, IrType::Int, vec![hp_cnt, hp_one], None);
    let hp_cnt_st = hp.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![hp_body, hp_ast, hp_sb, hp_fcnt, hp_next_cnt],
        Some(31),
    );
    hp.set_node_frame_snapshot(hp_cnt_st, 2);
    let hp_next_i = hp.add(Op::Add, IrType::Int, vec![hp_i, hp_one], Some(30));
    hp.set_input(hp_hdr, 1, hp_body);
    hp.set_input(hp_i, 2, hp_next_i);
    hp.set_input(hp_mem, 2, hp_cnt_st);
    hp.exit = hp.add(Op::Return, IrType::Int, vec![hp_exit, hp_zero], Some(40));
    hp.string_layout = Some(str_layout);
    optimize_with(
        &mut hp,
        OptimizeContext {
            despec: Some(&despec),
            method_key: "sb_hoist_byte_array",
            osr_route: false,
        },
    );
    let hoisted_val_loads: Vec<NodeId> = hp
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| (n.op == Op::Load(MemKind::Ref)).then_some(i as NodeId))
        .collect();
    assert_eq!(hoisted_val_loads.len(), 1, "expected 1 hoisted StringBuilder.value load");
    assert_eq!(
        hp.nodes[hoisted_val_loads[0] as usize].input_opt(0),
        Some(hp_entry),
        "StringBuilder.value load must be hoisted to entry"
    );
    assert!(
        hp.byte_array_nodes.contains(&hoisted_val_loads[0]),
        "hoisted StringBuilder.value load must preserve byte_array_nodes"
    );
}

#[test]
fn restore_block_entry_ref_residency_does_not_overwrite_phi_in_reg() {
    // Forward diamond where both arms end with a dead Ref in R15 before
    // `emit_phi_copies` publishes an Int Phi into R15 on entry to the merge.
    // `restore_block_entry_ref_residency` must not overwrite R15 back to the Ref.
    //   static int test(Object a, int flag) { return flag == 0 ? 1 : 2; }
    //   0: iload_1; ifeq 10; 4: iconst_1; goto 11; 8: nop; 10: iconst_2; 11: ireturn
    let code = [
        0x1b, 0x99, 0x00, 0x09, // 0: iload_1; ifeq 10
        0x04, 0xa7, 0x00, 0x06, // 4: iconst_1; goto 11
        0x00, 0x00,             // 8: nop; nop
        0x05,                   // 10: iconst_2
        0xac,                   // 11: ireturn
    ];
    let mut b = IrBuilder::new(2, 2);
    b.set_param_types(&[IrType::Ref, IrType::Int]);
    b.set_return_descriptor("(Ljava/lang/Object;I)I");
    let graph = Box::leak(Box::new(b.build(&code, code.len()).expect("IR builds")));
    let sched = Box::leak(Box::new(schedule(graph)));
    let plan = Box::leak(Box::new(plan_slots(graph, sched, None)));

    let p_ref = graph
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Param(0)))
        .expect("param 0") as NodeId;
    let phi = graph
        .nodes
        .iter()
        .position(|n| n.op == Op::Phi && n.ty == IrType::Int)
        .expect("Int Phi") as NodeId;
    let merge_blk = sched
        .blocks
        .iter()
        .position(|b| b.nodes.contains(&phi))
        .expect("merge block");
    let preds = sched.blocks[merge_blk].predecessors.clone();
    assert_eq!(preds.len(), 2);

    let mut lo = super::tests::lowerer_over(graph, sched, plan, 8192);
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    let n = graph.nodes.len();
    let mut gp_reg_of = vec![None; n];
    gp_reg_of[p_ref as usize] = Some(15);
    gp_reg_of[phi as usize] = Some(15);
    lo.set_residency(super::RegResidency {
        reg_of: vec![None; n],
        gp_reg_of,
        promoted: 2,
        demoted: 0,
        peak_live: 2,
        splits: super::LsSplitPlan::default(),
        phi_census: super::PhiCensus::default(),
        poll_fp_reloads: std::collections::HashMap::new(),
        caller_saved_republish: Vec::new(),
    });
    lo.defined_nodes[p_ref as usize] = true;
    lo.defined_nodes[phi as usize] = true;
    lo.gp_reg_live[phi as usize] = true;

    let mut snap = [None; 16];
    snap[15] = Some(p_ref);
    lo.block_exit_ref_owners.resize(sched.blocks.len(), None);
    for &p in &preds {
        lo.block_exit_ref_owners[p] = Some(snap);
    }
    lo.gp_reg_owner[15] = Some(phi);

    lo.restore_block_entry_ref_residency(merge_blk);
    assert_eq!(
        lo.gp_reg_owner[15],
        Some(phi),
        "must not overwrite live Int Phi in R15 with dead Ref from block_exit_ref_owners"
    );
}
