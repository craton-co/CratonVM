use super::*;

#[test]
fn dead_add_in_trap_free_inner_loop_drops_when_deopt_named_reachable_by_bci() {
    use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot};

    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Const(0xDEAD_3000), IrType::Ref, vec![], Some(0));
    g.const_ref_meta.insert(
        0xDEAD_3000,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: None,
            prim_array_tag: None,
            array_length: Some(16),
            static_field: None,
        },
    );
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let lim = g.add(Op::Param(0), IrType::Int, vec![], Some(0));

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, idx0], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, lim], Some(4));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(8));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(20));

    // Dead iv+1 named only at an empty-users snapshot at bci=12 (simulating bci aliasing
    // with an outer loop trap so `deopt_named_reachable[dead_inc] == true`), plus a second
    // dead iv+2 named at the loop header poll bci=4 which must NOT drop.
    let dead_inc = g.add(Op::Add, IrType::Int, vec![iv, one], Some(12));
    let two = g.add(Op::Const(2), IrType::Int, vec![], Some(0));
    let poll_inc = g.add(Op::Add, IrType::Int, vec![iv, two], Some(12));
    let trap_free_load =
        g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![body, mem0, arr, idx0], Some(12));
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(16));
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[iv as usize].inputs.push(next_iv);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, iv], Some(20));

    g.push_safepoint(SafepointSnapshot::new(12, vec![dead_inc], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(4, vec![poll_inc], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    let body_b = sched.node_to_block[trap_free_load as usize];
    let body_nodes = [dead_inc, poll_inc, trap_free_load, next_iv];
    for blk in &mut sched.blocks {
        blk.nodes.retain(|nid| !body_nodes.contains(nid));
    }
    sched.blocks[body_b].nodes = body_nodes.to_vec();
    for &nid in &sched.blocks[body_b].nodes {
        sched.node_to_block[nid as usize] = body_b;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.forced_chain_deopts = false;
    lo.use_count = vec![1; n];
    lo.use_count[dead_inc as usize] = 0;
    lo.use_count[poll_inc as usize] = 0;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[dead_inc as usize] = true;
    lo.deopt_named[poll_inc as usize] = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named_reachable[dead_inc as usize] = true;
    lo.deopt_named_reachable[poll_inc as usize] = true;
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_index_and = vec![None; n];
    lo.test_guard_cond = vec![None; n];

    lo.plan_dead_add_pad_remats(&std::collections::HashSet::new());
    assert!(
        lo.test_and_remat[dead_inc as usize],
        "dead Add in trap-free inner loop must drop even when deopt_named_reachable=true"
    );
    assert!(
        !lo.test_and_remat[poll_inc as usize],
        "dead Add named at loop poll header bci must NOT drop"
    );
}

#[test]
fn cold_ref_reloads_here_keeps_r8_lazy_spill_bit_in_mask() {
    use crate::ir::{Graph, IrType, Op};

    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let r = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, r], Some(1));
    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));

    let mut lo = super::super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let n = g_leak.nodes.len();
    lo.ref_residency_on = true;
    lo.home_dropped = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_live[r as usize] = true;
    lo.gp_reg_owner[R8 as usize] = Some(r);
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[r as usize] = Some(R8);
    lo.cold_spill_nodes.insert(r);
    let slot = lo.alloc_slot(r);

    let (reloads, kept_mask) = lo.cold_ref_reloads_here(None, &[(R8, slot)]);
    assert!(reloads.is_empty(), "lazy_spills already reloads R8");
    assert_ne!(kept_mask & (1u16 << R8), 0, "kept_mask must preserve R8");

    let (reloads_no_lazy, mask_no_lazy) = lo.cold_ref_reloads_here(None, &[]);
    assert!(
        reloads_no_lazy.is_empty() && (mask_no_lazy & (1u16 << R8)) == 0,
        "cold_spill_nodes ref not in lazy_spills has no fast-path home"
    );
}
