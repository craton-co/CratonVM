// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir_verify::verify_graph_at_phase;

fn affine_loop_graph(
    widen: bool,
    sub_acc: bool,
    offset_k: Option<(i64, bool)>,
    wrap_i2l_inner: bool,
) -> Graph {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let iv0 = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let bound = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let acc_ty = if widen { IrType::Long } else { IrType::Int };
    let p0 = g.add(Op::Param(2), acc_ty, vec![start], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0, ctrl0], Some(10));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, iv0, iv0], Some(10));
    let acc = g.add(Op::Phi, acc_ty, vec![hdr, p0, p0], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, bound], Some(10));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(10));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let term = if widen && !wrap_i2l_inner {
        let wide_iv = g.add(Op::I2L, IrType::Long, vec![iv], Some(12));
        match offset_k {
            Some((k, sub_k)) => {
                let kc = g.add(Op::Const(k), IrType::Long, vec![], None);
                g.add(
                    if sub_k { Op::Sub } else { Op::Add },
                    IrType::Long,
                    vec![wide_iv, kc],
                    Some(12),
                )
            }
            None => wide_iv,
        }
    } else {
        let term_i = match offset_k {
            Some((k, sub_k)) => {
                let kc = g.add(Op::Const(k), IrType::Int, vec![], None);
                g.add(
                    if sub_k { Op::Sub } else { Op::Add },
                    IrType::Int,
                    vec![iv, kc],
                    Some(12),
                )
            }
            None => iv,
        };
        if widen {
            g.add(Op::I2L, IrType::Long, vec![term_i], Some(12))
        } else {
            term_i
        }
    };
    let acc_next = g.add(
        if sub_acc { Op::Sub } else { Op::Add },
        acc_ty,
        vec![acc, term],
        Some(12),
    );
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], Some(14));
    g.set_input(hdr, 1, back);
    g.set_input(iv, 2, iv_next);
    g.set_input(acc, 2, acc_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, acc], Some(20));
    g
}

#[test]
fn retires_affine_iv_int_and_widened_long_accumulators() {
    for (widen, sub_acc, off) in [
        (false, false, None),
        (false, true, Some((5, false))),
        (true, false, None),
        (true, false, Some((3, true))),
    ] {
        let mut g = affine_loop_graph(widen, sub_acc, off, false);
        let retired = retire_accumulator_loops(&mut g, None);
        assert_eq!(
            retired, 1,
            "expected retirement for widen={widen} sub={sub_acc} off={off:?}"
        );
        assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
        assert!(g.nodes.iter().any(|n| n.op == Op::UShr));
        assert!(verify_graph_at_phase(&g, "post_optimize").is_ok());
    }
    // `I2L(iv + k)` with `k > 1` wraps in 32-bit int before widening and must not retire.
    let mut g_wrap = affine_loop_graph(true, false, Some((3, false)), true);
    assert_eq!(retire_accumulator_loops(&mut g_wrap, None), 0);

    // `I2L(iv + 1)` under `iv < bound` never wraps `i32` and MUST retire (`lambda`).
    let mut g_plus1 = affine_loop_graph(true, false, Some((1, false)), true);
    assert_eq!(retire_accumulator_loops(&mut g_plus1, None), 1);
    assert!(!g_plus1.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g_plus1, "post_optimize").is_ok());

    // `I2L(iv - 1)` with unknown `iv_init` may wrap at `i32::MIN` and must not retire,
    // whereas with `iv_init = 0` it cannot wrap and retires cleanly.
    let mut g_sub1_param = affine_loop_graph(true, false, Some((1, true)), true);
    assert_eq!(retire_accumulator_loops(&mut g_sub1_param, None), 0);

    let mut g_sub1_zero = affine_loop_graph(true, false, Some((1, true)), true);
    let zero = g_sub1_zero.add(Op::Const(0), IrType::Int, vec![], None);
    let iv_phi = g_sub1_zero
        .nodes
        .iter()
        .position(|n| n.op == Op::Phi && n.ty == IrType::Int)
        .expect("iv phi") as NodeId;
    g_sub1_zero.set_input(iv_phi, 1, zero);
    assert_eq!(retire_accumulator_loops(&mut g_sub1_zero, None), 1);
    assert!(!g_sub1_zero.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g_sub1_zero, "post_optimize").is_ok());
}

#[test]
fn post_box_fold_cleanup_retires_unboxed_affine_loop() {
    let mut g = affine_loop_graph(true, false, Some((1, false)), false);
    let mut rep = 0usize;
    post_box_fold_cleanup(&mut g, &mut rep);
    assert_eq!(rep, 1);
    assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g, "post_optimize").is_ok());
}

#[test]
fn retires_widened_affine_iv_with_large_offset_via_bound_guard() {
    use crate::ir::SafepointSnapshot;

    let make_graph = || {
        let mut g = affine_loop_graph(true, false, Some((1000, false)), true);
        let hdr = g.nodes.iter().position(|n| n.op == Op::Region).unwrap() as NodeId;
        let iv = g
            .nodes
            .iter()
            .position(|n| n.op == Op::Phi && n.ty == IrType::Int)
            .unwrap() as NodeId;
        let acc = g
            .nodes
            .iter()
            .position(|n| n.op == Op::Phi && n.ty == IrType::Long)
            .unwrap() as NodeId;
        let bound = g
            .nodes
            .iter()
            .position(|n| n.op == Op::Param(1))
            .unwrap() as NodeId;
        g.push_safepoint(SafepointSnapshot::new(
            10,
            vec![iv, acc, bound],
            vec![],
            vec![],
        ));
        g.nodes[hdr as usize].frame_snapshot = Some(0);
        (g, iv)
    };

    // Runtime `bound`: retires behind preheader `Guard(bound <= i32::MAX - 999)`.
    let (mut g_rt, _) = make_graph();
    assert_eq!(retire_accumulator_loops(&mut g_rt, None), 1);
    assert!(!g_rt.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(
        g_rt.nodes
            .iter()
            .any(|n| matches!(n.op, Op::Guard { bci: 10 })),
        "must plant bound <= MAX - 999 guard at header_bci"
    );
    let has_limit = g_rt.nodes.iter().any(|n| {
        n.op == Op::Const(i64::from(i32::MAX) - 1000 + 1) && n.ty == IrType::Int
    });
    assert!(has_limit, "guard must compare against i32::MAX - 999");
    assert!(verify_graph_at_phase(&g_rt, "post_optimize").is_ok());

    // Despec withdrawal refuses planting the guard.
    let (mut g_despec, _) = make_graph();
    let reg = crate::deopt::DespecRegistry::default();
    reg.insert("OpCostRows.box(I)J", 10, crate::deopt::SPECULATION_ID_ANY);
    assert_eq!(
        retire_accumulator_loops(&mut g_despec, Some((&reg, "OpCostRows.box(I)J"))),
        0
    );

    // Constant bound safely below `i32::MAX - 999`: retires with no guard needed.
    let (mut g_safe_const, iv_safe) = make_graph();
    let safe_lim = g_safe_const.add(Op::Const(100_000), IrType::Int, vec![], None);
    let zero = g_safe_const.add(Op::Const(0), IrType::Int, vec![], None);
    g_safe_const.set_input(iv_safe, 1, zero);
    let cond = g_safe_const
        .nodes
        .iter()
        .position(|n| n.op == Op::Cmp(CmpOp::Lt))
        .unwrap() as NodeId;
    g_safe_const.set_input(cond, 1, safe_lim);
    assert_eq!(retire_accumulator_loops(&mut g_safe_const, None), 1);
    assert!(
        !g_safe_const
            .nodes
            .iter()
            .any(|n| matches!(n.op, Op::Guard { .. }))
    );

    // Constant bound exceeding `i32::MAX - 999`: wraps 32-bit int and must refuse.
    let (mut g_wrap_const, _) = make_graph();
    let bad_lim = g_wrap_const.add(
        Op::Const(i64::from(i32::MAX) - 500),
        IrType::Int,
        vec![],
        None,
    );
    let cond_bad = g_wrap_const
        .nodes
        .iter()
        .position(|n| n.op == Op::Cmp(CmpOp::Lt))
        .unwrap() as NodeId;
    g_wrap_const.set_input(cond_bad, 1, bad_lim);
    assert_eq!(retire_accumulator_loops(&mut g_wrap_const, None), 0);
}

#[test]
fn zero_init_strict_loop_shares_single_maxi_without_redundant_maxl() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let bound = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let one_l = g.add(Op::Const(1), IrType::Long, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0, ctrl0], Some(10));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero, zero], Some(10));
    let s = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, zero_l], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, bound], Some(10));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(10));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    let s_next = g.add(Op::Add, IrType::Long, vec![s, one_l], Some(12));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], Some(14));
    g.set_input(hdr, 1, back);
    g.set_input(iv, 2, iv_next);
    g.set_input(s, 2, s_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s], Some(20));

    assert_eq!(retire_accumulator_loops(&mut g, None), 1);
    assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op == Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxL)),
        "zero-init strict up-count loop must not emit a second MaxL clamp"
    );
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| n.op == Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxI))
            .count(),
        1,
        "exactly one MaxI clamp must be emitted"
    );
    assert!(verify_graph_at_phase(&g, "post_optimize").is_ok());
}

#[test]
fn spliced_body_pc_above_return_retires_past_post_loop_return() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let bound = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0, ctrl0], Some(9));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero, zero], Some(9));
    let acc = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, zero_l], Some(9));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, bound], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(12));
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(19));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
    // Simulate a pure spliced-callee arithmetic node carrying a combined pc > root return pc.
    let widen = g.add(Op::I2L, IrType::Long, vec![iv], Some(42));
    let acc_next = g.add(Op::Add, IrType::Long, vec![acc, widen], Some(42));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], Some(25));
    g.set_input(hdr, 1, back);
    g.set_input(iv, 2, iv_next);
    g.set_input(acc, 2, acc_next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, acc], Some(34));

    assert_eq!(retire_accumulator_loops(&mut g, None), 1);
    assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g, "post_optimize").is_ok());
}

#[test]
fn retires_pow2_stride_loop_when_bound_cannot_wrap_and_refuses_unguarded() {
    let build = |with_guard: bool| {
        let mut g = Graph::empty(32);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        g.entry = start;
        let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let orig = g.add(Op::Param(0), IrType::Int, vec![start], None);
        let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
        let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
        let k15 = g.add(Op::Const(15), IrType::Int, vec![], None);
        let step16 = g.add(Op::Const(16), IrType::Int, vec![], None);
        let step16_l = g.add(Op::Const(16), IrType::Long, vec![], None);
        let limit = g.add(Op::Sub, IrType::Int, vec![orig, k15], None);
        let entry_ctrl = if with_guard {
            let guard_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![limit, orig], None);
            let guard_if = g.add(Op::If, IrType::Control, vec![ctrl0, guard_cmp], None);
            g.add(Op::Proj(0), IrType::Control, vec![guard_if], None)
        } else {
            ctrl0
        };

        let hdr = g.add(Op::Region, IrType::Control, vec![entry_ctrl, entry_ctrl], Some(10));
        let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero, zero], Some(10));
        let s = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, zero_l], Some(10));
        let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, limit], Some(10));
        let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(10));
        let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
        let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);
        let s_next = g.add(Op::Add, IrType::Long, vec![s, step16_l], Some(12));
        let iv_next = g.add(Op::Add, IrType::Int, vec![iv, step16], Some(14));
        g.set_input(hdr, 1, back);
        g.set_input(iv, 2, iv_next);
        g.set_input(s, 2, s_next);
        let iv_l = g.add(Op::I2L, IrType::Long, vec![iv], Some(20));
        let ret_sum = g.add(Op::Add, IrType::Long, vec![s, iv_l], Some(20));
        g.exit = g.add(Op::Return, IrType::Void, vec![exit, ret_sum], Some(20));
        g
    };

    let mut g_unguarded = build(false);
    assert_eq!(
        retire_accumulator_loops(&mut g_unguarded, None),
        0,
        "unguarded non-unit stride loop must not retire"
    );

    let mut g_guarded = build(true);
    assert_eq!(retire_accumulator_loops(&mut g_guarded, None), 1);
    assert!(!g_guarded.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(
        g_guarded.nodes.iter().any(|n| n.op == Op::UShr),
        "stride-16 trip count must shift right by 4 after clamping and adding 15"
    );
    assert!(verify_graph_at_phase(&g_guarded, "post_optimize").is_ok());
}

fn eval_closed_form_i64(graph: &Graph, id: NodeId, n_param: i32) -> i64 {
    let node = &graph.nodes[id as usize];
    match &node.op {
        Op::Const(v) => {
            if node.ty == IrType::Int {
                i64::from(*v as i32)
            } else {
                *v
            }
        }
        Op::Param(0) => i64::from(n_param),
        Op::I2L => i64::from(eval_closed_form_i64(graph, node.inputs[0], n_param) as i32),
        Op::L2I => i64::from(eval_closed_form_i64(graph, node.inputs[0], n_param) as i32),
        Op::Add => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param);
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param);
            if node.ty == IrType::Int {
                i64::from((a as i32).wrapping_add(b as i32))
            } else {
                a.wrapping_add(b)
            }
        }
        Op::Sub => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param);
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param);
            if node.ty == IrType::Int {
                i64::from((a as i32).wrapping_sub(b as i32))
            } else {
                a.wrapping_sub(b)
            }
        }
        Op::Mul => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param);
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param);
            if node.ty == IrType::Int {
                i64::from((a as i32).wrapping_mul(b as i32))
            } else {
                a.wrapping_mul(b)
            }
        }
        Op::UShr => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param);
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param);
            if node.ty == IrType::Int {
                i64::from(((a as u32) >> ((b as u32) & 31)) as i32)
            } else {
                ((a as u64) >> ((b as u32) & 63)) as i64
            }
        }
        Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxI) => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param) as i32;
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param) as i32;
            i64::from(a.max(b))
        }
        Op::ScalarIntrinsic(crate::ir::ScalarOp::MaxL) => {
            let a = eval_closed_form_i64(graph, node.inputs[0], n_param);
            let b = eval_closed_form_i64(graph, node.inputs[1], n_param);
            a.max(b)
        }
        other => panic!("unexpected op in closed-form expression: {other:?}"),
    }
}

#[test]
fn retires_spliced_lambda_i2l_plus_one_loop_with_return_and_snapshots() {
    use std::collections::HashMap;
    use std::sync::Arc;

    let _scope = crate::ir::IrBuildResultsScope::enter();
    let mut b = crate::ir::IrBuilder::new(2, 2);
    b.apply_inline_tables(crate::ir::IrInlineTables {
        sites: HashMap::from([(
            19usize,
            crate::ir::IrInlineSite {
                base: 40,
                code_len: 10,
                num_args: 1,
                max_locals: 1,
                arg_local_slots: vec![0],
                returns_value: true,
                receiver_is_arg0: true,
                method_key: "OpCostRows.lambda$static$0:(I)I".to_string(),
                class_id: 77,
            },
        )]),
        ..crate::ir::IrInlineTables::default()
    });
    let _ = b.build(&vec![0xb1u8; 50], 35);
    assert_eq!(
        crate::ir::splice_resume_map_this_build().and_then(|m| m.resume_bci(42)),
        Some(19),
    );

    let mut g = Graph::empty(35);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let f = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let zero_i = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one_i = g.add(Op::Const(1), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(
        9,
        vec![n, f, zero_i, zero_l],
        vec![],
        vec![],
    ));
    let sp9_entry = (g.safepoints.len() - 1) as u32;
    let exact = g.add(Op::ExactClassIs { class_id: 77 }, IrType::Int, vec![f], None);
    let guard = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![c0, exact], Some(9));
    g.set_node_frame_snapshot(guard, sp9_entry);

    let hdr = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(9));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero_i, NO_NODE], Some(9));
    let s = g.add(Op::Phi, IrType::Long, vec![hdr, zero_l, NO_NODE], Some(9));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(12));
    g.push_safepoint(SafepointSnapshot::new(
        12,
        vec![n, f, iv, s],
        vec![],
        vec![],
    ));
    let sp12 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(iff, sp12);
    let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    // Spliced `v -> v + 1` at combined pc 42 (caller bci 19 < 34 < 42).
    let add_v1 = g.add(Op::Add, IrType::Int, vec![iv, one_i], Some(42));
    let make_chain = |bci: usize, stack: Vec<NodeId>| {
        let stack_len = stack.len() as u32;
        let mut sp = SafepointSnapshot::new(bci, vec![n, f, iv, s, iv], stack, vec![]);
        sp.splice_scope = Some(Arc::new(crate::ir::SpliceScopeChain {
            scopes: vec![
                crate::ir::SpliceScopeFrame {
                    class_id: 77,
                    method_key: "OpCostRows.lambda$static$0:(I)I".to_string(),
                    bci: bci.saturating_sub(40) as u32,
                    code_len: 10,
                    max_locals: 1,
                    locals_len: 1,
                    stack_len,
                },
                crate::ir::SpliceScopeFrame {
                    class_id: 0,
                    method_key: String::new(),
                    bci: 19,
                    code_len: 35,
                    max_locals: 4,
                    locals_len: 4,
                    stack_len: 1,
                },
            ],
        }));
        sp
    };
    g.push_safepoint(make_chain(42, vec![]));
    g.push_safepoint(make_chain(45, vec![add_v1]));

    let wide = g.add(Op::I2L, IrType::Long, vec![add_v1], Some(24));
    let s_next = g.add(Op::Add, IrType::Long, vec![s, wide], Some(25));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one_i], Some(27));
    g.set_input(hdr, 1, back);
    g.set_input(iv, 2, iv_next);
    g.set_input(s, 2, s_next);

    // Trailing flat `goto` snapshot at bci 30 holding updated per-trip values.
    g.push_safepoint(SafepointSnapshot::new(
        30,
        vec![n, f, iv_next, s_next],
        vec![],
        vec![],
    ));

    // Surviving `lreturn` at bci 34 sits numerically between flat loop pc 27 and spliced pc 42.
    g.push_safepoint(SafepointSnapshot::new(
        34,
        vec![n, f, iv, s],
        vec![],
        vec![],
    ));
    let sp34 = (g.safepoints.len() - 1) as u32;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s], Some(34));
    g.set_node_frame_snapshot(g.exit, sp34);

    assert_eq!(retire_accumulator_loops(&mut g, None), 1);
    assert!(!g.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g, "post_optimize").is_ok());

    let ret_val = g.nodes[g.exit as usize].inputs[1];
    for n_val in [-1, 0, 1, 10_000, i32::MAX] {
        let trips = i64::from(n_val).max(0);
        let expected = trips * (trips + 1) / 2;
        assert_eq!(
            eval_closed_form_i64(&g, ret_val, n_val),
            expected,
            "mismatch for n={n_val}"
        );
    }
}

#[test]
fn retires_generalized_stride_loops_positive_negative() {
    let make_const_stride_graph = |stride: i32, cmp: CmpOp, bound_val: i64| {
        let mut g = Graph::empty(32);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        g.entry = start;
        let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let iv0 = g.add(Op::Const(0), IrType::Int, vec![], None);
        let bound = g.add(Op::Const(bound_val), IrType::Int, vec![], None);
        let p0 = g.add(Op::Param(0), IrType::Long, vec![start], None);
        let step_node = g.add(Op::Const(i64::from(stride.abs())), IrType::Int, vec![], None);

        let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0, ctrl0], Some(10));
        let iv = g.add(Op::Phi, IrType::Int, vec![hdr, iv0, iv0], Some(10));
        let acc = g.add(Op::Phi, IrType::Long, vec![hdr, p0, p0], Some(10));
        let cond = g.add(Op::Cmp(cmp), IrType::Int, vec![iv, bound], Some(10));
        let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(10));
        let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
        let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

        let wide_iv = g.add(Op::I2L, IrType::Long, vec![iv], Some(12));
        let acc_next = g.add(Op::Add, IrType::Long, vec![acc, wide_iv], Some(12));
        let iv_next = g.add(
            if stride > 0 { Op::Add } else { Op::Sub },
            IrType::Int,
            vec![iv, step_node],
            Some(14),
        );
        g.set_input(hdr, 1, back);
        g.set_input(iv, 2, iv_next);
        g.set_input(acc, 2, acc_next);
        g.exit = g.add(Op::Return, IrType::Void, vec![exit, acc], Some(20));
        g
    };

    // 1. Positive stride s = 16 with safe constant bound (`iv < 100`) retires cleanly.
    let mut g16 = make_const_stride_graph(16, CmpOp::Lt, 100);
    assert_eq!(retire_accumulator_loops(&mut g16, None), 1);
    assert!(!g16.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g16, "post_optimize").is_ok());

    // 2. Negative stride s = -4 with safe constant bound (`iv > -100`) retires cleanly.
    let mut g_neg = make_const_stride_graph(-4, CmpOp::Gt, -100);
    assert_eq!(retire_accumulator_loops(&mut g_neg, None), 1);
    assert!(!g_neg.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g_neg, "post_optimize").is_ok());

    // 3. Negative stride s = -4 at `i32::MIN` is refused (may wrap).
    let mut g_neg_min = make_const_stride_graph(-4, CmpOp::Gt, i64::from(i32::MIN));
    assert_eq!(retire_accumulator_loops(&mut g_neg_min, None), 0);
}

#[test]
fn stride16_wrap_checks_and_unroll_sub_pattern() {
    let make_stride16_graph = |licensed: bool, linear_only: bool, fixed_bound: Option<i64>| {
        let mut g = Graph::empty(32);
        let start = g.add(Op::Start, IrType::Void, vec![], None);
        g.entry = start;
        let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let iv0 = g.add(Op::Const(0), IrType::Int, vec![], None);
        let n_param = g.add(Op::Param(0), IrType::Int, vec![start], None);
        let p0 = g.add(Op::Const(0), IrType::Long, vec![], None);
        let one_l = g.add(Op::Const(1), IrType::Long, vec![], None);
        let fifteen = g.add(Op::Const(15), IrType::Int, vec![], None);
        let sixteen = g.add(Op::Const(16), IrType::Int, vec![], None);

        let bound = match fixed_bound {
            Some(bv) => g.add(Op::Const(bv), IrType::Int, vec![], None),
            None => g.add(Op::Sub, IrType::Int, vec![n_param, fifteen], None),
        };
        let entry_pred = if licensed {
            let ok = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![bound, n_param], None);
            let pre_if = g.add(Op::If, IrType::Control, vec![ctrl0, ok], None);
            g.add(Op::Proj(0), IrType::Control, vec![pre_if], None)
        } else {
            ctrl0
        };

        let hdr = g.add(Op::Region, IrType::Control, vec![entry_pred, entry_pred], Some(10));
        let iv = g.add(Op::Phi, IrType::Int, vec![hdr, iv0, iv0], Some(10));
        let acc = g.add(Op::Phi, IrType::Long, vec![hdr, p0, p0], Some(10));
        let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, bound], Some(10));
        let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(10));
        let back = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(12));
        let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

        let acc_next = if linear_only {
            g.add(Op::Add, IrType::Long, vec![acc, one_l], Some(12))
        } else {
            let wide_iv = g.add(Op::I2L, IrType::Long, vec![iv], Some(12));
            g.add(Op::Add, IrType::Long, vec![acc, wide_iv], Some(12))
        };
        let iv_next = g.add(Op::Add, IrType::Int, vec![iv, sixteen], Some(14));
        g.set_input(hdr, 1, back);
        g.set_input(iv, 2, iv_next);
        g.set_input(acc, 2, acc_next);
        g.exit = g.add(Op::Return, IrType::Void, vec![exit, acc], Some(20));
        g
    };

    // A) `stride = 16` with `lim = Sub(n, 15)` licensed by `If(lim < n)` retires cleanly (both linear & affine)!
    for linear_only in [true, false] {
        let mut g_sub = make_stride16_graph(true, linear_only, None);
        assert_eq!(retire_accumulator_loops(&mut g_sub, None), 1);
        assert!(!g_sub.nodes.iter().any(|n| n.op == Op::Phi));
        assert!(verify_graph_at_phase(&g_sub, "post_optimize").is_ok());
    }

    // B) Unguarded `Sub(n, 15)` without preheader `lim < n` check is REFUSED (`Sub` could underflow i32::MIN).
    let mut g_unlicensed = make_stride16_graph(false, true, None);
    assert_eq!(retire_accumulator_loops(&mut g_unlicensed, None), 0);

    // C) `stride = 16` with `bound = Const(i32::MAX)` is REFUSED (may wrap past i32::MAX).
    let mut g_max = make_stride16_graph(false, true, Some(i64::from(i32::MAX)));
    assert_eq!(retire_accumulator_loops(&mut g_max, None), 0);

    // D) `stride = 16` with `bound = Const(100)` retires.
    let mut g_100 = make_stride16_graph(false, true, Some(100));
    assert_eq!(retire_accumulator_loops(&mut g_100, None), 1);
    assert!(!g_100.nodes.iter().any(|n| n.op == Op::Phi));
    assert!(verify_graph_at_phase(&g_100, "post_optimize").is_ok());
}
