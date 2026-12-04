use super::*;
use crate::ir::{Graph, IrType, MemKind, Op, SafepointSnapshot};

#[test]
fn matmul_interchange_accepts_irbuilder_load_threaded_memory() {
    let mut g = Graph::empty(32);
    g.osr_compile = true;
    g.optimize_osr_route = true;
    let start = g.add(Op::Start, IrType::Void, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p_a = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let p_b = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let p_n = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    g.safepoints.push(SafepointSnapshot {
        bci: 0,
        locals: vec![p_a, p_b, p_n],
        stack: vec![],
        monitors: vec![],
        monitor_elided_mask: 0,
        copy_frame: false,
        post_call_of: NO_NODE,
        post_call_only: false,
        preserve_allocations: false,
        sb_virtual_builders: Vec::new(),
        splice_scope: None,
    });
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);

    let c_arr = g.add(
        Op::MultiNewArray { site: 1 },
        IrType::Ref,
        vec![ctrl, mem0, p_n, p_n],
        Some(0),
    );
    g.set_node_frame_snapshot(c_arr, 0);

    let hdr_i = g.add(Op::Region, IrType::Control, vec![ctrl, NO_NODE], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr_i, c0, NO_NODE], Some(4));
    let phi_mem_i = g.add(Op::Phi, IrType::Memory, vec![hdr_i, c_arr, NO_NODE], Some(4));
    let cmp_i = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_i, p_n], Some(5));
    let if_i = g.add(Op::If, IrType::Control, vec![hdr_i, cmp_i], Some(5));
    let body_i = g.add(Op::Proj(0), IrType::Control, vec![if_i], Some(5));
    let exit_i = g.add(Op::Proj(1), IrType::Control, vec![if_i], Some(5));

    let hdr_j = g.add(Op::Region, IrType::Control, vec![body_i, NO_NODE], Some(10));
    let phi_j = g.add(Op::Phi, IrType::Int, vec![hdr_j, c0, NO_NODE], Some(10));
    let phi_mem_j = g.add(Op::Phi, IrType::Memory, vec![hdr_j, phi_mem_i, NO_NODE], Some(10));
    let cmp_j = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_j, p_n], Some(11));
    let if_j = g.add(Op::If, IrType::Control, vec![hdr_j, cmp_j], Some(11));
    let body_j = g.add(Op::Proj(0), IrType::Control, vec![if_j], Some(11));
    let exit_j = g.add(Op::Proj(1), IrType::Control, vec![if_j], Some(11));

    let hdr_k = g.add(Op::Region, IrType::Control, vec![body_j, NO_NODE], Some(18));
    let phi_k = g.add(Op::Phi, IrType::Int, vec![hdr_k, c0, NO_NODE], Some(18));
    let phi_sum = g.add(Op::Phi, IrType::Int, vec![hdr_k, c0, NO_NODE], Some(18));
    let phi_mem_k = g.add(Op::Phi, IrType::Memory, vec![hdr_k, phi_mem_j, NO_NODE], Some(18));
    let cmp_k = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![phi_k, p_n], Some(19));
    let if_k = g.add(Op::If, IrType::Control, vec![hdr_k, cmp_k], Some(19));
    let body_k = g.add(Op::Proj(0), IrType::Control, vec![if_k], Some(19));
    let exit_k = g.add(Op::Proj(1), IrType::Control, vec![if_k], Some(19));

    // Thread every `ArrayLoad` through memory exactly like `IrBuilder`!
    let a_row = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![body_k, phi_mem_k, p_a, phi_i], Some(22));
    let aik = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body_k, a_row, a_row, phi_k], Some(24));
    let b_row = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![body_k, aik, p_b, phi_k], Some(26));
    let bkj = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body_k, b_row, b_row, phi_j], Some(28));
    let prod = g.add(Op::Mul, IrType::Int, vec![aik, bkj], Some(29));
    let nsum = g.add(Op::Add, IrType::Int, vec![phi_sum, prod], Some(30));
    let nk = g.add(Op::Add, IrType::Int, vec![phi_k, c1], Some(31));
    g.set_input(hdr_k, 1, body_k);
    g.set_input(phi_k, 2, nk);
    g.set_input(phi_sum, 2, nsum);
    g.set_input(phi_mem_k, 2, bkj);

    let c_row = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![exit_k, phi_mem_k, c_arr, phi_i], Some(36));
    let st_cij = g.add(Op::ArrayStore(MemKind::Int), IrType::Memory, vec![exit_k, c_row, c_row, phi_j, phi_sum], Some(39));
    let nj = g.add(Op::Add, IrType::Int, vec![phi_j, c1], Some(40));
    g.set_input(hdr_j, 1, exit_k);
    g.set_input(phi_j, 2, nj);
    g.set_input(phi_mem_j, 2, st_cij);

    let ni = g.add(Op::Add, IrType::Int, vec![phi_i, c1], Some(44));
    g.set_input(hdr_i, 1, exit_j);
    g.set_input(phi_i, 2, ni);
    g.set_input(phi_mem_i, 2, phi_mem_j);

    let ret = g.add(Op::Return, IrType::Ref, vec![exit_i, c_arr], Some(48));
    g.exit = ret;

    assert_eq!(interchange_2d_matmul(&mut g), 1, "must interchange real IrBuilder matmul");
    let sched = crate::ir_schedule::schedule(&g);
    assert!(
        sched.misplaced_reads(&g).is_empty(),
        "misplaced reads after matmul interchange: {:?}",
        sched.misplaced_reads(&g)
    );
}
