use super::*;

#[test]
fn null_checked_ref_phi_enables_guarded_scalar_replacement() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let cond_p = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let iff0 = g.add(Op::If, IrType::Control, vec![ctrl, cond_p], None);
    let t0 = g.add(Op::Proj(0), IrType::Control, vec![iff0], None);
    let f0 = g.add(Op::Proj(1), IrType::Control, vec![iff0], None);
    let alloc = g.add(
        Op::New {
            class_id: 1,
            num_fields: 1,
        },
        IrType::Ref,
        vec![t0, mem],
        None,
    );
    let off0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let st = g.add(
        Op::Store(crate::ir::MemKind::Int),
        IrType::Memory,
        vec![t0, alloc, alloc, off0, c7],
        None,
    );
    let merge = g.add(Op::Merge, IrType::Control, vec![t0, f0], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let phi = g.add(Op::Phi, IrType::Ref, vec![merge, alloc, null], None);
    let mphi = g.add(Op::Phi, IrType::Memory, vec![merge, st, mem], None);
    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![phi, null], None);
    let iff1 = g.add(Op::If, IrType::Control, vec![merge, cmp], None);
    let non_null_p = g.add(Op::Proj(0), IrType::Control, vec![iff1], None);
    let null_p = g.add(Op::Proj(1), IrType::Control, vec![iff1], None);
    let ld = g.add(
        Op::Load(crate::ir::MemKind::Int),
        IrType::Int,
        vec![non_null_p, mphi, phi, off0],
        None,
    );
    let join = g.add(Op::Merge, IrType::Control, vec![non_null_p, null_p], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let res = g.add(Op::Phi, IrType::Int, vec![join, ld, zero], None);
    let ret = g.add(Op::Return, IrType::Void, vec![join, res], None);
    g.entry = start;
    g.exit = ret;

    let folded = fold_null_checked_ref_phis(&mut g);
    assert_eq!(folded, 1);

    let (ea, id_map) = crate::ea_ir_bridge::escape_analysis_from_ir(&g);
    let ea_phi = id_map[phi as usize];
    assert!(ea.null_guarded_phis.contains(&ea_phi));
    let res_ea = crate::escape_analysis::analyze_escapes(&ea);
    assert!(
        res_ea
            .scalar_replaceable
            .iter()
            .any(|sr| sr.alloc_node == id_map[alloc as usize]),
        "null-guarded phi must allow scalar replacement"
    );
    crate::ea_ir_bridge::apply_ea_to_ir(&mut g, &id_map, &res_ea);
    assert_eq!(g.nodes[alloc as usize].op, Op::Dead);
    assert_eq!(g.nodes[phi as usize].op, Op::Dead);
}

fn build_sb_reset_loop_graph(extra_init_store: Option<i64>) -> (Graph, NodeId, NodeId, NodeId) {
    use crate::ir::MemKind;
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n_param = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let sb = g.add(
        Op::New {
            class_id: 10,
            num_fields: 3,
        },
        IrType::Ref,
        vec![ctrl0, mem0],
        Some(1),
    );
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c64 = g.add(Op::Const(64), IrType::Int, vec![], None);
    let field_idx = g.add(Op::Const(2), IrType::Int, vec![], None);
    let pre_mem = if let Some(v) = extra_init_store {
        let kv = g.add(Op::Const(v), IrType::Int, vec![], None);
        g.add(
            Op::Store(MemKind::Int),
            IrType::Memory,
            vec![ctrl0, mem0, sb, field_idx, kv],
            Some(2),
        )
    } else {
        mem0
    };
    let l0 = g.add(Op::Const(0), IrType::Long, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, c0], Some(10));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![region, l0], Some(10));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![region, pre_mem], Some(10));

    let cond_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_param], Some(11));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond_loop], Some(11));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(11));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(11));

    let cnt = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, mem_phi, sb, field_idx],
        Some(20),
    );
    let next_cnt = g.add(Op::Add, IrType::Int, vec![cnt, c1], Some(21));
    let cnt_st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![body_ctrl, cnt, sb, field_idx, next_cnt],
        Some(22),
    );
    let len_after = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, cnt_st, sb, field_idx],
        Some(23),
    );
    let eq64 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![len_after, c64], Some(24));
    let if_reset = g.add(Op::If, IrType::Control, vec![body_ctrl, eq64], Some(24));
    let eq_proj = g.add(Op::Proj(0), IrType::Control, vec![if_reset], Some(25));
    let ne_proj = g.add(Op::Proj(1), IrType::Control, vec![if_reset], Some(26));

    let len_in_eq = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![eq_proj, cnt_st, sb, field_idx],
        Some(27),
    );
    let inc_l = g.add(Op::I2L, IrType::Long, vec![len_in_eq], Some(28));
    let s_eq = g.add(Op::Add, IrType::Long, vec![s_phi, inc_l], Some(28));
    let st_zero = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![eq_proj, len_in_eq, sb, field_idx, c0],
        Some(29),
    );

    let merge = g.add(Op::Merge, IrType::Control, vec![eq_proj, ne_proj], Some(30));
    let s_after = g.add(Op::Phi, IrType::Long, vec![merge, s_eq, s_phi], Some(30));
    let m_after = g.add(Op::Phi, IrType::Memory, vec![merge, st_zero, cnt_st], Some(30));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], Some(31));
    g.set_inputs(region, vec![ctrl0, merge]);
    g.set_inputs(i_phi, vec![region, c0, i_next]);
    g.set_inputs(s_phi, vec![region, l0, s_after]);
    g.set_inputs(mem_phi, vec![region, pre_mem, m_after]);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_ctrl, s_phi], Some(40));
    g.entry = start;
    g.exit = ret;
    (g, if_reset, cnt_st, s_phi)
}

#[test]
fn pow2_reset_diamond_folds_and_guards_out_of_range() {
    let (mut g, if_reset, cnt_st, _s_phi) = build_sb_reset_loop_graph(None);
    assert_eq!(fold_pow2_reset_diamonds(&mut g), 1);
    assert_eq!(g.nodes[if_reset as usize].op, Op::Dead);
    let new_val = g.nodes[cnt_st as usize].inputs[4];
    assert_eq!(g.nodes[new_val as usize].op, Op::And);
    crate::ir_verify::verify_graph_at_phase(&g, "pow2_reset_diamond")
        .expect("folded graph must verify");

    let (mut g_bad, if_reset_bad, _cnt_st_bad, _) = build_sb_reset_loop_graph(Some(70));
    assert_eq!(
        fold_pow2_reset_diamonds(&mut g_bad),
        0,
        "must refuse when pre-loop store initializes count >= P"
    );
    assert_eq!(g_bad.nodes[if_reset_bad as usize].op, Op::If);

    // An unrelated CallThrew elsewhere in the graph must not block folding the reset diamond.
    let (mut g_with_call, if_reset_call, cnt_st_call, _) = build_sb_reset_loop_graph(None);
    let dead_threw = g_with_call.add(
        Op::CallThrew { site: 99, index: 0 },
        IrType::Int,
        vec![],
        Some(5),
    );
    let start_ctrl = g_with_call
        .nodes
        .iter()
        .position(|n| n.op == Op::Start)
        .expect("start") as u32;
    let dead_if = g_with_call.add(Op::If, IrType::Control, vec![start_ctrl, dead_threw], Some(5));
    let _ = dead_if;
    assert_eq!(fold_pow2_reset_diamonds(&mut g_with_call), 1);
    assert_eq!(g_with_call.nodes[if_reset_call as usize].op, Op::Dead);
    let folded_val = g_with_call.nodes[cnt_st_call as usize].inputs[4];
    assert_eq!(g_with_call.nodes[folded_val as usize].op, Op::And);
}
