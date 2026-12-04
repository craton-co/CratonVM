// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::deopt::DespecRegistry;
use crate::ir::SafepointSnapshot;

#[test]
fn w7_trap_free_preheader_hoists_charat_guards_and_folds_coder_branch() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let coder = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let val = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);

    g.safepoints
        .push(SafepointSnapshot::new(10, vec![], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    let cmp_coder = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], Some(15));
    let g_coder = g.add(
        Op::Guard { bci: 15 },
        IrType::Void,
        vec![body, cmp_coder],
        Some(15),
    );
    let cmp_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null], Some(16));
    let g_nn = g.add(
        Op::Guard { bci: 16 },
        IrType::Void,
        vec![body, cmp_nn],
        Some(16),
    );
    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(18));
    let alen = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![body, m_phi, val],
        Some(19),
    );
    let shifted = g.add(Op::Shr, IrType::Int, vec![alen, coder], Some(20));
    let cmp_bnd = g.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![idx_mask, shifted],
        Some(21),
    );
    let g_bnd = g.add(
        Op::Guard { bci: 21 },
        IrType::Void,
        vec![body, cmp_bnd],
        Some(21),
    );
    let if_coder = g.add(Op::If, IrType::Control, vec![body, cmp_coder], Some(22));
    let latin1 = g.add(Op::Proj(0), IrType::Control, vec![if_coder], Some(23));
    let utf16 = g.add(Op::Proj(1), IrType::Control, vec![if_coder], Some(25));
    let back = g.add(Op::Merge, IrType::Control, vec![latin1, utf16], Some(28));
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(28));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);
    let _ = (g_coder, g_nn, g_bnd);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let despec = DespecRegistry::default();
    let census = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    assert!(
        census.invariant >= 2,
        "expected coder and null guards hoisted"
    );
    assert_eq!(
        census.masked, 1,
        "expected masked charAt bounds guard hoisted"
    );
    assert!(census.folded >= 1, "expected If(coder == 0) folded");

    // Pre-header (`c0`) now owns the hoisted guards, and no Guard remains in body.
    assert!(
        !g.nodes
            .iter()
            .any(|nd| { matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) == Some(body) }),
        "body should be trap-free after hoisting to preheader"
    );
}

#[test]
fn w7_two_pass_hoists_final_java_coder_then_masked_bounds_and_verifies() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let s = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let off_coder = g.add(Op::Const(16), IrType::Long, vec![], None);
    let off_val = g.add(Op::Const(8), IrType::Long, vec![], None);

    g.safepoints
        .push(SafepointSnapshot::new(10, vec![], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    let coder = g.add(
        Op::Load(crate::ir::MemKind::Byte),
        IrType::Int,
        vec![c0, m0, s, off_coder],
        Some(5),
    );
    let val = g.add(
        Op::Load(crate::ir::MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, s, off_val],
        Some(6),
    );
    g.final_java_field_reads.insert(coder);
    g.final_java_field_reads.insert(val);

    let cmp_coder = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], Some(17));
    let if_coder = g.add(Op::If, IrType::Control, vec![body, cmp_coder], Some(18));
    let latin1 = g.add(Op::Proj(0), IrType::Control, vec![if_coder], Some(19));
    let utf16 = g.add(Op::Proj(1), IrType::Control, vec![if_coder], Some(25));

    // Only the true arm (latin1) has the null check + masked bounds guard.
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let cmp_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null], Some(20));
    let _g_nn = g.add(
        Op::Guard { bci: 20 },
        IrType::Void,
        vec![latin1, cmp_nn],
        Some(20),
    );
    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(20));
    let alen = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![latin1, m_phi, val],
        Some(21),
    );
    let cmp_bnd = g.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![idx_mask, alen],
        Some(22),
    );
    let _g_bnd = g.add(
        Op::Guard { bci: 22 },
        IrType::Void,
        vec![latin1, cmp_bnd],
        Some(22),
    );

    let back = g.add(Op::Merge, IrType::Control, vec![latin1, utf16], Some(28));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(28));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let despec = DespecRegistry::default();
    let c1 = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    let c2 = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    assert!(
        c1.invariant >= 1,
        "pass 1 should hoist If(coder == 0): {c1:?}"
    );
    assert_eq!(
        c2.masked, 1,
        "pass 2 should hoist masked bounds guard: {c2:?}"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "w7_two_pass")
        .expect("IR should verify after two passes");
}

#[test]
fn w7_does_not_hoist_nullable_or_type_narrowed_final_field_load() {
    let mut g = Graph::empty(64);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    g.entry = c0;
    let s = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let off_val = g.add(Op::Const(16), IrType::Int, vec![], None);

    g.safepoints
        .push(SafepointSnapshot::new(10, vec![], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    let is_str = g.add(
        Op::ExactClassIs { class_id: 6 },
        IrType::Int,
        vec![s],
        Some(14),
    );
    let _g_str = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, is_str],
        Some(14),
    );
    let val = g.add(
        Op::Load(crate::ir::MemKind::Ref),
        IrType::Ref,
        vec![body, m_phi, s, off_val],
        Some(16),
    );
    g.final_java_field_reads.insert(val);
    let _len = g.add(Op::ArrayLength, IrType::Int, vec![body, val, val], Some(18));

    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(20));
    let back = g.add(Op::Merge, IrType::Control, vec![body], Some(20));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let users = build_users(&g);
    let body_set = loop_body_with(&g, &users, region, c0, &[back]);
    let hoisted =
        hoist_invariant_final_array_loads(&mut g, region, c0, Some(m0), &users, &body_set);
    assert_eq!(hoisted, 0, "must not hoist nullable/type-narrowed load");
}

fn build_str_char_decode_masked_loop() -> (Graph, NodeId, NodeId, NodeId) {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let s = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let off_coder = g.add(Op::Const(16), IrType::Int, vec![], None);
    let off_val = g.add(Op::Const(8), IrType::Int, vec![], None);

    g.safepoints
        .push(SafepointSnapshot::new(10, vec![s, n], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    let recv_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![s, null], Some(14));
    let g_recv = g.add(
        Op::Guard { bci: 14 },
        IrType::Void,
        vec![body, recv_nn],
        Some(14),
    );
    let coder = g.add(
        Op::Load(crate::ir::MemKind::Int),
        IrType::Int,
        vec![body, m_phi, s, off_coder, g_recv],
        Some(15),
    );
    let val = g.add(
        Op::Load(crate::ir::MemKind::Ref),
        IrType::Ref,
        vec![body, coder, s, off_val, g_recv],
        Some(16),
    );
    g.final_java_field_reads.insert(coder);
    g.final_java_field_reads.insert(val);

    let val_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null], Some(17));
    let g_val = g.add(
        Op::Guard { bci: 17 },
        IrType::Void,
        vec![body, val_nn],
        Some(17),
    );
    let byte_len = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![body, val, val, g_val],
        Some(18),
    );
    let char_count = g.add(Op::UShr, IrType::Int, vec![byte_len, coder], Some(19));
    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(20));
    let cmp_bnd = g.add(
        Op::Cmp(CmpOp::Lt),
        IrType::Int,
        vec![idx_mask, char_count],
        Some(21),
    );
    let g_bnd = g.add(
        Op::Guard { bci: 21 },
        IrType::Void,
        vec![body, cmp_bnd],
        Some(21),
    );
    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, val, val, idx_mask, coder, g_bnd],
        Some(22),
    );
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, ch], Some(24));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    g.set_input(region, 1, body);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.set_input(m_phi, 2, val);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum_phi], Some(30));

    (g, c0, body, ch)
}

#[test]
fn w7_speculates_coder_zero_for_str_char_decode_and_respects_despec() {
    use crate::deopt::{predicate_speculation_id, PredicateKind};

    let (mut g, c0, body, ch) = build_str_char_decode_masked_loop();
    let despec = DespecRegistry::default();
    let census = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    assert!(census.loads >= 2, "expected coder and value loads hoisted: {census:?}");
    assert!(census.invariant >= 3, "expected recv, val, and speculative coder==0 guards: {census:?}");
    assert_eq!(census.masked, 1, "expected masked charAt bounds guard hoisted: {census:?}");
    assert!(census.folded >= 2, "expected UShr folded and StrCharDecode coder rewritten to Const(0): {census:?}");

    let decode_coder = g.nodes[ch as usize].inputs[4];
    assert!(
        is_int_zero(&g, decode_coder),
        "StrCharDecode input 4 must be rewritten to Const(0)"
    );
    assert!(
        !g.nodes.iter().any(|n| matches!(n.op, Op::UShr)),
        "UShr(len, coder) must be folded away"
    );
    assert!(
        !g.nodes
            .iter()
            .any(|n| matches!(n.op, Op::Guard { .. }) && n.input_opt(0) == Some(body)),
        "body must be guard-free after preheader specialization"
    );
    let zeros = entry_zeros(&g, c0);
    assert!(!zeros.is_empty(), "entry_pred must carry coder == 0 guard");
    if crate::deopt::predicate_own_speculation_enabled() {
        assert!(
            g.predicate_guard_kinds
                .iter()
                .any(|&(_, k)| k == PredicateKind::Length as u8),
            "speculative coder == 0 guard must be tagged PredicateKind::Length"
        );
    }
    crate::ir_verify::verify_graph_at_phase(&g, "w7_str_char_decode_spec")
        .expect("IR must verify after StrCharDecode preheader specialization");

    // Despec withdrawal: when PredicateKind::Length is withdrawn for (method_key, 10),
    // speculative coder == 0 must not be planted and runtime coder remains.
    let (mut g2, c0_2, body_2, ch_2) = build_str_char_decode_masked_loop();
    let despec2 = DespecRegistry::default();
    despec2.insert("T.f()V", 10, predicate_speculation_id(10, PredicateKind::Length));
    let _c2 = plant_trap_free_preheaders(&mut g2, &despec2, "T.f()V", false);
    assert!(
        entry_zeros(&g2, c0_2).is_empty(),
        "withdrawn PredicateKind::Length must not plant coder == 0"
    );
    assert!(
        !is_int_zero(&g2, g2.nodes[ch_2 as usize].inputs[4]),
        "StrCharDecode must keep runtime coder when Length predicate is withdrawn"
    );
    assert!(
        g2.nodes
            .iter()
            .any(|n| matches!(n.op, Op::Guard { .. }) && n.input_opt(0) == Some(body_2)),
        "runtime bounds guard stays in body when coder == 0 is withdrawn"
    );
}

#[test]
fn w7_guard_free_str_char_decode_loop_unrolls_wide_without_body_traps() {
    let (mut g, _c0, _body, _ch) = build_str_char_decode_masked_loop();
    let despec = DespecRegistry::default();
    let census = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    assert!(census.changed());
    super::super::scalar_cleanup(&mut g);

    let unrolled = super::super::unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true);
    assert!(unrolled, "guard-free StrCharDecode loop must unroll");

    let live_decodes: Vec<&Node> = g
        .nodes
        .iter()
        .filter(|n| n.op == Op::StrCharDecode)
        .collect();
    assert!(
        live_decodes.len() >= 4,
        "expected wide unroll of StrCharDecode (got {} copies)",
        live_decodes.len()
    );
    // Main-loop copies are pc-less and have no trap snapshots.
    let pcless_decodes = live_decodes
        .iter()
        .filter(|n| n.bytecode_pc.is_none() && n.frame_snapshot.is_none())
        .count();
    assert!(
        pcless_decodes >= 3,
        "expected pc-less main-loop StrCharDecode copies without trap snapshots (got {pcless_decodes})"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "w7_str_char_decode_unrolled")
        .expect("IR must verify after StrCharDecode unroll");
}

#[test]
fn charat_str_decode_hoists_unrolls_and_lowers() {
    use crate::ir::MemKind;
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let off_val = g.add(Op::Const(8), IrType::Long, vec![], None);
    let off_coder = g.add(Op::Const(16), IrType::Long, vec![], None);

    g.safepoints
        .push(SafepointSnapshot::new(2, vec![n, zero_l], vec![], vec![]));
    let sp_ldc = (g.safepoints.len() - 1) as u32;
    let s = g.add(
        Op::ConstString { cp_idx: 10, holder_class_id: 1, slot_addr: 0 },
        IrType::Ref,
        vec![c0, m0],
        Some(2),
    );
    g.set_node_frame_snapshot(s, sp_ldc);

    g.safepoints
        .push(SafepointSnapshot::new(8, vec![n, zero_l, s, zero], vec![], vec![]));
    let sp_hdr = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(8));
    g.set_node_frame_snapshot(region, sp_hdr);
    let sum_phi = g.add(Op::Phi, IrType::Long, vec![region, zero_l, NO_NODE], Some(8));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(8));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(8));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(11));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(11));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(14));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(33));

    let idx = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(20));
    g.safepoints.push(SafepointSnapshot::new(
        21,
        vec![n, sum_phi, s, i_phi],
        vec![sum_phi, s, idx],
        vec![],
    ));
    let sp_charat = (g.safepoints.len() - 1) as u32;

    let val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, m_phi, s, off_val],
        Some(21),
    );
    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, m_phi, s, off_coder],
        Some(21),
    );
    g.final_java_field_reads.insert(val);
    g.final_java_field_reads.insert(coder);

    let dec = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, m_phi, val, idx, coder],
        Some(21),
    );
    g.set_node_frame_snapshot(dec, sp_charat);

    let ch_l = g.add(Op::I2L, IrType::Long, vec![dec], Some(24));
    let next_sum = g.add(Op::Add, IrType::Long, vec![sum_phi, ch_l], Some(25));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(27));
    let back = g.add(Op::Merge, IrType::Control, vec![body], Some(30));

    g.set_input(region, 1, back);
    g.set_input(sum_phi, 2, next_sum);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);

    // Fix loop header safepoint to name phis like IrBuilder does.
    g.safepoints[sp_hdr as usize].locals = vec![n, sum_phi, s, i_phi];

    g.exit = g.add(Op::Return, IrType::Void, vec![exit, sum_phi], Some(33));

    let despec = DespecRegistry::default();
    let _c_w7 = plant_trap_free_preheaders(&mut g, &despec, "OpCostRows.charAt(I)J", false);
    crate::ir_optimize::optimize(&mut g);
    crate::ir_verify::verify_graph_at_phase(&g, "charat_opt")
        .expect("IR must verify after optimize");
    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: dummy non-zero helpers table for compile-only lowering check.
    let mut helpers: cratonvm_jit_api::JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.ldc_string_cp = 1;
    helpers.getfield = 1;
    let array_loads = g
        .nodes
        .iter()
        .filter(|n| matches!(n.op, Op::ArrayLoad(MemKind::Byte)))
        .count();
    let has_decode = g.nodes.iter().any(|n| n.op == Op::StrCharDecode);
    assert!(!has_decode, "StrCharDecode must be lowered away");
    assert!(array_loads >= 4, "expected 4x unrolled byte loads, got {array_loads}");
    crate::ir_lower::clear_lower_bail();
    let cm = crate::ir_lower::lower(&g, &sched, 1, 5, &helpers);
    assert!(
        cm.is_some(),
        "lower must succeed; bail={:?}",
        crate::ir_lower::last_lower_bail()
    );
}

#[test]
fn deopt_mpu_unrolls_ref_store_and_aastore_counted_loops_4x() {
    for is_put_ref in [true, false] {
        let mut g = Graph::empty(16);
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let n = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
        let arr_dst = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
        let arr_src = g.add(Op::Param(2), IrType::Ref, vec![], Some(0));
        let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(1));
        let one = g.add(Op::Const(1), IrType::Int, vec![], Some(1));
        let mask63 = g.add(Op::Const(63), IrType::Int, vec![], Some(5));
        let mask7 = g.add(Op::Const(7), IrType::Int, vec![], Some(5));

        g.push_safepoint(SafepointSnapshot::new(4, vec![n, arr_dst, arr_src, zero], vec![], vec![]));
        let sp_hdr = (g.safepoints.len() - 1) as u32;
        g.push_safepoint(SafepointSnapshot::new(8, vec![n, arr_dst, arr_src, zero], vec![], vec![]));
        let sp_body = (g.safepoints.len() - 1) as u32;

        let region = g.add(Op::Region, IrType::Control, vec![entry, NO_NODE], Some(4));
        let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, entry_mem, NO_NODE], Some(4));
        let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(4));
        g.set_node_frame_snapshot(region, sp_hdr);

        let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(4));
        let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(4));
        let body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
        let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

        let idx_dst = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(8));
        let idx_src = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(8));
        let val = g.add(Op::ArrayLoad(crate::ir::MemKind::Ref), IrType::Ref, vec![body, m_phi, arr_src, idx_src], Some(8));
        g.set_node_frame_snapshot(val, sp_body);

        let tail_mem = if is_put_ref {
            let holder = g.add(Op::ArrayLoad(crate::ir::MemKind::Ref), IrType::Ref, vec![body, val, arr_dst, idx_dst], Some(10));
            g.push_safepoint(SafepointSnapshot::new(12, vec![n, arr_dst, arr_src, i_phi], vec![holder, val], vec![]));
            let sp_st = (g.safepoints.len() - 1) as u32;
            g.set_node_frame_snapshot(holder, sp_body);
            let off = g.add(Op::Const(0), IrType::Int, vec![], Some(12));
            let st = g.add(Op::Store(crate::ir::MemKind::Ref), IrType::Memory, vec![body, holder, holder, off, val], Some(12));
            g.set_node_frame_snapshot(st, sp_st);
            st
        } else {
            let st = g.add(Op::ArrayStore(crate::ir::MemKind::Ref), IrType::Memory, vec![body, val, arr_dst, idx_dst, val], Some(12));
            g.set_node_frame_snapshot(st, sp_body);
            st
        };

        let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(16));
        g.set_input(region, 1, body);
        g.set_input(i_phi, 2, next_i);
        g.set_input(m_phi, 2, tail_mem);
        g.safepoints[sp_hdr as usize].locals = vec![n, arr_dst, arr_src, i_phi];
        g.safepoints[sp_body as usize].locals = vec![n, arr_dst, arr_src, i_phi];
        g.entry = start;
        g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(20));

        assert!(super::super::unroll_in(&mut g, None, true));
        crate::ir_verify::verify_graph_at_phase(&g, "ref_store_unroll_4x")
            .expect("unrolled ref store graph must verify");
        let stores = g
            .nodes
            .iter()
            .filter(|n| {
                if is_put_ref {
                    n.op == Op::Store(crate::ir::MemKind::Ref)
                } else {
                    n.op == Op::ArrayStore(crate::ir::MemKind::Ref)
                }
            })
            .count();
        assert!(stores >= 5, "expected main(4)+post(1) >= 5 stores, got {stores}");
    }
}

#[test]
fn w7_hoists_exact_class_then_final_coder_value_and_verifies_frame_states() {
    use crate::ir::MemKind;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let s = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let off_coder = g.add(Op::Const(16), IrType::Int, vec![], None);
    let off_val = g.add(Op::Const(20), IrType::Int, vec![], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![s, n, zero], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    // In-loop safepoints naming loop-header `i_phi`: hoisting without
    // switching `bytecode_pc` to `hb` + `entry_snapshot` fails `post-optimize`
    // frame-state dominance verification.
    g.push_safepoint(SafepointSnapshot::new(14, vec![s, n, i_phi], vec![], vec![]));
    let sp14 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(16, vec![s, n, i_phi], vec![], vec![]));
    let sp16 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(17, vec![s, n, i_phi], vec![], vec![]));
    let sp17 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(20, vec![s, n, i_phi], vec![], vec![]));
    let sp20 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(21, vec![s, n, i_phi], vec![], vec![]));
    let sp21 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(22, vec![s, n, i_phi], vec![], vec![]));
    let sp22 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(23, vec![s, n, i_phi], vec![], vec![]));
    let sp23 = (g.safepoints.len() - 1) as u32;

    let is_str = g.add(Op::ExactClassIs { class_id: 6 }, IrType::Int, vec![s], Some(14));
    let g_str = g.add(Op::Guard { bci: 14 }, IrType::Void, vec![body, is_str], Some(14));
    g.set_node_frame_snapshot(g_str, sp14);

    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, m_phi, s, off_coder, g_str],
        Some(16),
    );
    g.set_node_frame_snapshot(coder, sp16);
    g.final_java_field_reads.insert(coder);
    g.field_rows.insert(coder, (12, false, b'B'));
    g.field_decl_class.insert(coder, 6);

    let val = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, coder, s, off_val, g_str],
        Some(17),
    );
    g.set_node_frame_snapshot(val, sp17);
    g.final_java_field_reads.insert(val);
    g.field_row_pcs.insert(val, 17);
    g.field_decl_class.insert(val, 6);
    g.byte_array_nodes.insert(val);

    let cmp_coder = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![coder, zero], Some(18));
    let if_coder = g.add(Op::If, IrType::Control, vec![body, cmp_coder], Some(18));
    let latin1 = g.add(Op::Proj(0), IrType::Control, vec![if_coder], Some(19));
    let utf16 = g.add(Op::Proj(1), IrType::Control, vec![if_coder], Some(25));

    let cmp_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![val, null], Some(20));
    let g_nn = g.add(Op::Guard { bci: 20 }, IrType::Void, vec![latin1, cmp_nn], Some(20));
    g.set_node_frame_snapshot(g_nn, sp20);

    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(21));
    let g_ge0_cmp = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![idx_mask, zero], Some(21));
    let g_ge0 = g.add(Op::Guard { bci: 21 }, IrType::Void, vec![latin1, g_ge0_cmp], Some(21));
    g.set_node_frame_snapshot(g_ge0, sp21);

    let alen = g.add(Op::ArrayLength, IrType::Int, vec![latin1, val, val], Some(22));
    g.set_node_frame_snapshot(alen, sp22);
    let cmp_bnd = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx_mask, alen], Some(22));
    let g_bnd = g.add(Op::Guard { bci: 22 }, IrType::Void, vec![latin1, cmp_bnd], Some(22));
    g.set_node_frame_snapshot(g_bnd, sp22);

    let ch = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![latin1, alen, val, idx_mask],
        Some(23),
    );
    g.set_node_frame_snapshot(ch, sp23);

    let back = g.add(Op::Merge, IrType::Control, vec![latin1, utf16], Some(28));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(28));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, ch);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let despec = DespecRegistry::default();
    for _ in 0..3 {
        let c = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
        if !c.changed() {
            break;
        }
        super::super::prune_constant_ifs(&mut g);
        super::super::eliminate_dead_nodes(&mut g);
        super::super::scalar_cleanup(&mut g);
    }

    assert!(
        !g.nodes
            .iter()
            .any(|nd| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) != Some(c0)),
        "all loop guards should be hoisted or elided out of the loop body"
    );
    let pre_coder = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, nd)| (nd.op == Op::Load(MemKind::Byte) && nd.input_opt(0) == Some(c0)).then_some(i as NodeId))
        .expect("coder load should be hoisted to preheader");
    let pre_val = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(i, nd)| (nd.op == Op::Load(MemKind::Ref) && nd.input_opt(0) == Some(c0)).then_some(i as NodeId))
        .expect("value load should be hoisted to preheader");
    assert_eq!(g.nodes[pre_coder as usize].bytecode_pc, Some(10));
    assert_eq!(g.nodes[pre_val as usize].bytecode_pc, Some(10));
    assert!(g.nodes[pre_coder as usize].frame_snapshot.is_some());
    assert!(g.nodes[pre_val as usize].frame_snapshot.is_some());
    assert_eq!(g.field_rows.get(&pre_coder).copied(), Some((12, false, b'B')));
    assert_eq!(g.field_decl_class.get(&pre_coder).copied(), Some(6));
    assert_eq!(g.field_row_pcs.get(&pre_val).copied(), Some(17));
    assert_eq!(g.field_decl_class.get(&pre_val).copied(), Some(6));
    assert!(g.byte_array_nodes.contains(&pre_val));
    assert!(g.final_java_field_reads.contains(&pre_coder));
    assert!(g.final_java_field_reads.contains(&pre_val));

    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("post-optimize IR (including frame states & memory chain) must verify");
}

#[test]
fn w7_hoists_invariant_masked_bound_against_non_arraylength_size() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let list = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask1023 = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let off_size = g.add(Op::Const(16), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(5, vec![list, n, zero], vec![], vec![]));
    let sp5 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(10, vec![list, n, zero], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;
    let size = g.add(
        Op::Load(crate::ir::MemKind::Int),
        IrType::Int,
        vec![c0, m0, list, off_size],
        Some(5),
    );
    g.set_node_frame_snapshot(size, sp5);

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, size, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(13));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    g.push_safepoint(SafepointSnapshot::new(20, vec![list, n, i_phi], vec![], vec![]));
    let sp20 = (g.safepoints.len() - 1) as u32;
    let idx_mask = g.add(Op::And, IrType::Int, vec![i_phi, mask1023], Some(20));
    let cmp_sz = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx_mask, size], Some(20));
    let g_sz = g.add(Op::Guard { bci: 20 }, IrType::Void, vec![body, cmp_sz], Some(20));
    g.set_node_frame_snapshot(g_sz, sp20);

    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    let back = g.add(Op::Merge, IrType::Control, vec![body], Some(25));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let despec = DespecRegistry::default();
    let census = plant_trap_free_preheaders(&mut g, &despec, "T.f()V", false);
    assert_eq!(census.masked, 1, "expected masked size guard hoisted");
    assert!(
        !g.nodes
            .iter()
            .any(|nd| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) == Some(body)),
        "in-body masked size guard must be retired"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("IR must verify after hoisting invariant masked bound");
}

#[test]
fn charat_trap_arraylist_get_kills_pure_cmp_masked_guards() {
    use crate::ir::MemKind;

    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let list = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask15 = g.add(Op::Const(15), IrType::Int, vec![], None);
    let off_sz = g.add(Op::Const(12), IrType::Int, vec![], None);
    let off_ed = g.add(Op::Const(16), IrType::Int, vec![], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![list, n, zero], vec![], vec![]));
    let hdr_sp = (g.safepoints.len() - 1) as u32;
    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    g.set_node_frame_snapshot(region, hdr_sp);
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(30));

    g.push_safepoint(SafepointSnapshot::new(15, vec![list, n, i_phi], vec![], vec![]));
    let sp15 = (g.safepoints.len() - 1) as u32;

    let size = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body, m_phi, list, off_sz],
        Some(15),
    );
    g.set_node_frame_snapshot(size, sp15);
    let ed = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, size, list, off_ed],
        Some(15),
    );
    g.set_node_frame_snapshot(ed, sp15);
    let ed_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ed, null], Some(15));
    let ed_g = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![body, ed_ne], Some(15));
    g.set_node_frame_snapshot(ed_g, sp15);
    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![body, ed, ed, ed_g], Some(15));
    g.set_node_frame_snapshot(arr_len, sp15);

    let idx = g.add(Op::And, IrType::Int, vec![i_phi, mask15], Some(15));
    let ge0_cmp = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![idx, zero], Some(15));
    let g_ge0 = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![body, ge0_cmp], Some(15));
    g.set_node_frame_snapshot(g_ge0, sp15);
    let lt_sz_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, size], Some(15));
    let g_sz = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![body, lt_sz_cmp], Some(15));
    g.set_node_frame_snapshot(g_sz, sp15);
    let lt_len_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, arr_len], Some(15));
    let g_len = g.add(Op::Guard { bci: 15 }, IrType::Void, vec![body, lt_len_cmp], Some(15));
    g.set_node_frame_snapshot(g_len, sp15);

    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, arr_len, ed, idx, g_len],
        Some(15),
    );
    g.set_node_frame_snapshot(elem, sp15);

    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    let back = g.add(Op::Merge, IrType::Control, vec![body], Some(25));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, elem);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(30));

    let mut left_frames = Vec::new();
    let mut replaced = 0usize;
    let planted = super::super::charat_trap::hoist_invariant_arraylist_get(
        &mut g,
        region,
        c0,
        &[back],
        Some(m0),
        10,
        hdr_sp,
        false,
        &mut left_frames,
        &mut replaced,
    );
    assert!(planted >= 2, "expected preheader guards planted");
    assert!(
        !g.nodes
            .iter()
            .any(|nd| matches!(nd.op, Op::Guard { .. }) && nd.input_opt(0) == Some(body)),
        "all pure-cmp masked guards in ArrayList.get body must be killed"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("IR must verify after ArrayList.get masked guard hoist");
}

#[test]
fn hoists_invariant_string_hashcode_and_equals_const_with_null_guard_and_despec() {
    let leak_info = |method_name: &'static str, descriptor: &'static str, num_jit_args: u8, return_type: u8| {
        let info: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
            class_name: "java/lang/String",
            method_name,
            descriptor,
            num_jit_args: usize::from(num_jit_args),
            return_type,
            invoke_kind: 0,
            declaring_class_id: 6,
            owner_class_id: 6,
        }));
        info as *const crate::JitInvokeInfo as usize
    };
    let hc_info = leak_info("hashCode", "()I", 1, b'I');
    let eq_info = leak_info("equals", "(Ljava/lang/Object;)Z", 2, b'Z');
    let work_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "OpCostRows",
        method_name: "throwCatch",
        descriptor: "(I)J",
        num_jit_args: 1,
        return_type: b'J',
        invoke_kind: 3,
        declaring_class_id: 10,
        owner_class_id: 10,
    }));
    let work_ptr = work_info as *const crate::JitInvokeInfo as usize;

    let build_spin = |proven_non_null: bool| {
        let mut g = Graph::empty(40);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
        let row = g.add(Op::Param(0), IrType::Ref, vec![start], None);
        let calls = g.add(Op::Param(1), IrType::Long, vec![start], None);
        let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
        let one_l = g.add(Op::Const(1), IrType::Long, vec![], None);
        let n100 = g.add(Op::Const(100), IrType::Int, vec![], None);

        if proven_non_null {
            g.push_safepoint(SafepointSnapshot::new(
                5,
                vec![row, calls, zero_l, zero_l],
                vec![],
                vec![],
            ));
            let sp5 = (g.safepoints.len() - 1) as u32;
            let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
            let ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![row, null], Some(5));
            let pre_g = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![c0, ne], Some(5));
            g.set_node_frame_snapshot(pre_g, sp5);
        }

        g.push_safepoint(SafepointSnapshot::new(
            10,
            vec![row, calls, zero_l, zero_l],
            vec![],
            vec![],
        ));
        let sp10 = (g.safepoints.len() - 1) as u32;

        let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
        g.set_node_frame_snapshot(region, sp10);
        let c_phi = g.add(Op::Phi, IrType::Long, vec![region, zero_l, NO_NODE], Some(10));
        let s_phi = g.add(Op::Phi, IrType::Long, vec![region, zero_l, NO_NODE], Some(10));
        let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));
        g.safepoints[sp10 as usize].locals = vec![row, calls, s_phi, c_phi];

        let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c_phi, calls], Some(12));
        let loop_if = g.add(Op::If, IrType::Control, vec![region, loop_cmp], Some(12));
        let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], None);
        let exit = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);

        // `row.hashCode()` at top of loop body.
        g.push_safepoint(SafepointSnapshot::new(
            14,
            vec![row, calls, s_phi, c_phi],
            vec![],
            vec![],
        ));
        let sp14 = (g.safepoints.len() - 1) as u32;
        let hc_call = g.add(
            Op::Call { info_ptr: hc_info },
            IrType::Int,
            vec![body, m_phi, row],
            Some(14),
        );
        g.set_node_frame_snapshot(hc_call, sp14);

        // Switch on `hc_call` with arm `12345` containing `ConstString` + `row.equals("throwCatch")`.
        let hc_sw = g.add(
            Op::Switch {
                low: 12345,
                high: 12345,
            },
            IrType::Control,
            vec![body, hc_call],
            Some(18),
        );
        let arm_hit = g.add(Op::Proj(0), IrType::Control, vec![hc_sw], None);
        let arm_miss = g.add(Op::Proj(1), IrType::Control, vec![hc_sw], None);

        g.push_safepoint(SafepointSnapshot::new(
            20,
            vec![row, calls, s_phi, c_phi],
            vec![],
            vec![],
        ));
        let sp20 = (g.safepoints.len() - 1) as u32;
        let lit = g.add(
            Op::ConstString {
                holder_class_id: 10,
                cp_idx: 7,
                slot_addr: 0x1000,
            },
            IrType::Ref,
            vec![arm_hit, hc_call],
            Some(20),
        );
        g.set_node_frame_snapshot(lit, sp20);

        g.push_safepoint(SafepointSnapshot::new(
            22,
            vec![row, calls, s_phi, c_phi],
            vec![],
            vec![],
        ));
        let sp22 = (g.safepoints.len() - 1) as u32;
        let eq_call = g.add(
            Op::Call { info_ptr: eq_info },
            IrType::Int,
            vec![arm_hit, lit, row, lit],
            Some(22),
        );
        g.set_node_frame_snapshot(eq_call, sp22);

        let eq_if = g.add(Op::If, IrType::Control, vec![arm_hit, eq_call], Some(25));
        let eq_true = g.add(Op::Proj(0), IrType::Control, vec![eq_if], None);
        let eq_false = g.add(Op::Proj(1), IrType::Control, vec![eq_if], None);

        // Body also has an opaque work call (`throwCatch`), so `body_only_reads` is false.
        g.push_safepoint(SafepointSnapshot::new(
            28,
            vec![row, calls, s_phi, c_phi],
            vec![],
            vec![],
        ));
        let sp28 = (g.safepoints.len() - 1) as u32;
        let work = g.add(
            Op::Call { info_ptr: work_ptr },
            IrType::Long,
            vec![eq_true, eq_call, n100],
            Some(28),
        );
        g.set_node_frame_snapshot(work, sp28);

        let back = g.add(
            Op::Merge,
            IrType::Control,
            vec![eq_true, eq_false, arm_miss],
            Some(32),
        );
        let back_s = g.add(
            Op::Phi,
            IrType::Long,
            vec![back, work, zero_l, zero_l],
            Some(32),
        );
        let back_m = g.add(
            Op::Phi,
            IrType::Memory,
            vec![back, work, eq_call, hc_call],
            Some(32),
        );
        let next_s = g.add(Op::Add, IrType::Long, vec![s_phi, back_s], Some(34));
        let next_c = g.add(Op::Add, IrType::Long, vec![c_phi, one_l], Some(36));
        g.set_input(region, 1, back);
        g.set_input(c_phi, 2, next_c);
        g.set_input(s_phi, 2, next_s);
        g.set_input(m_phi, 2, back_m);

        g.push_safepoint(SafepointSnapshot::new(
            38,
            vec![row, calls, s_phi],
            vec![],
            vec![],
        ));
        let sp38 = (g.safepoints.len() - 1) as u32;
        g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(38));
        g.set_node_frame_snapshot(g.exit, sp38);
        (g, c0, m_phi, hc_call, lit, eq_call, work, back_m)
    };

    // 1. Unknown-nullness receiver: plants `Guard { bci: 10 }(row != null)` BEFORE hoisted
    //    `hashCode`, `ConstString`, and `equals` so `calls == 0, row == null` deopts safely.
    let (mut g, c0, m_phi, _, lit, eq_call, work, back_m) = build_spin(false);
    assert_eq!(
        g.nodes[eq_call as usize].inputs[1], lit,
        "equals must directly consume ConstString's memory token before hoisting"
    );
    let despec = DespecRegistry::default();
    let moved = super::hoist_invariant_string_hash_and_equals(
        &mut g,
        &despec,
        "OpCostRows.spin:(Ljava/lang/String;J)J",
        false,
    );
    assert_eq!(moved, 2, "must hoist both hashCode and equals(ConstString)");

    let mut guards_in_c0 = Vec::new();
    let mut hoisted_ids = Vec::new();
    for (id, n) in g.nodes.iter().enumerate() {
        let id = id as NodeId;
        if n.op == Op::Dead || n.input_opt(0) != Some(c0) {
            continue;
        }
        match n.op {
            Op::Guard { bci: 10 } => guards_in_c0.push(id),
            Op::ConstString { .. } => hoisted_ids.push(id),
            Op::Call { info_ptr } if info_ptr == hc_info || info_ptr == eq_info => {
                hoisted_ids.push(id);
            }
            _ => {}
        }
    }
    assert_eq!(guards_in_c0.len(), 1, "must plant one preheader null guard");
    assert_eq!(
        hoisted_ids.len(),
        3,
        "hashCode, ConstString, and equals must all move to preheader"
    );
    let guard_id = guards_in_c0[0];
    assert!(
        hoisted_ids.iter().all(|&hid| guard_id < hid),
        "null guard must precede hoisted ConstString/Calls in NodeId order"
    );
    // In-loop `work` call and `back_m` merge arms must remain live and splice cleanly to `m_phi` (never dead `lit`).
    assert_eq!(g.nodes[work as usize].inputs[1], m_phi);
    assert_eq!(g.nodes[back_m as usize].inputs[2], m_phi);
    assert_eq!(g.nodes[back_m as usize].inputs[3], m_phi);
    // `m_phi` entry memory edge must now come from the last hoisted call (`equals`).
    assert_eq!(g.nodes[m_phi as usize].inputs[1], *hoisted_ids.last().unwrap());
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("IR must verify after String.hashCode/equals preheader hoist");

    // 2. Despec withdrawal of `NullBase` at `bci 10` suppresses hoisting an unguarded receiver,
    //    while an already-proven non-null receiver still hoists without planting a new guard.
    let withdrawn = DespecRegistry::default();
    withdrawn.insert(
        "OpCostRows.spin:(Ljava/lang/String;J)J",
        10,
        crate::deopt::predicate_speculation_id(10, crate::deopt::PredicateKind::NullBase),
    );
    let (mut g_withdrawn, _, _, hc2, _, eq2, _, _) = build_spin(false);
    assert_eq!(
        super::hoist_invariant_string_hash_and_equals(
            &mut g_withdrawn,
            &withdrawn,
            "OpCostRows.spin:(Ljava/lang/String;J)J",
            false,
        ),
        0
    );
    assert_ne!(g_withdrawn.nodes[hc2 as usize].op, Op::Dead);
    assert_ne!(g_withdrawn.nodes[eq2 as usize].op, Op::Dead);

    let (mut g_proven, _, _, _, _, _, _, _) = build_spin(true);
    assert_eq!(
        super::hoist_invariant_string_hash_and_equals(
            &mut g_proven,
            &withdrawn,
            "OpCostRows.spin:(Ljava/lang/String;J)J",
            false,
        ),
        2
    );
    assert_eq!(
        g_proven
            .nodes
            .iter()
            .filter(|n| n.op != Op::Dead && matches!(n.op, Op::Guard { .. }))
            .count(),
        1,
        "must not duplicate existing preheader null guard"
    );
    crate::ir_verify::verify_graph_at_phase(&g_proven, "post-optimize")
        .expect("IR must verify when hoisting proven non-null String receiver");
}
