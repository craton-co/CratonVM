use super::*;
use crate::ir::{Graph, IrType, Op};
use crate::JitInvokeInfo;

#[test]
fn dedup_pure_self_calls_reuses_across_spliced_fib_diamonds() {
    let info = Box::new(JitInvokeInfo {
        class_name: "CratonBench",
        method_name: "fib",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 1,
        owner_class_id: 0,
    });
    let info_ptr = (&*info as *const JitInvokeInfo) as usize;

    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Void, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_n = g.add(Op::Param(0), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let cm1 = g.add(Op::Const(-1), IrType::Int, vec![], None);
    let cm2 = g.add(Op::Const(-2), IrType::Int, vec![], None);

    let cmp0 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![p_n, c1], None);
    let if0 = g.add(Op::If, IrType::Control, vec![ctrl, cmp0], None);
    let base0 = g.add(Op::Proj(0), IrType::Control, vec![if0], None);
    let rec0 = g.add(Op::Proj(1), IrType::Control, vec![if0], None);

    let nm1 = g.add(Op::Add, IrType::Int, vec![p_n, cm1], None);
    let cmp1 = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![nm1, c1], None);
    let if1 = g.add(Op::If, IrType::Control, vec![rec0, cmp1], None);
    let base1 = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let rec1 = g.add(Op::Proj(1), IrType::Control, vec![if1], None);

    let nm1_m1 = g.add(Op::Add, IrType::Int, vec![nm1, cm1], None);
    let nm1_m2 = g.add(Op::Add, IrType::Int, vec![nm1, cm2], None);
    let call_a = g.add(Op::Call { info_ptr }, IrType::Int, vec![rec1, mem0, nm1_m1], None);
    let call_b = g.add(Op::Call { info_ptr }, IrType::Int, vec![rec1, call_a, nm1_m2], None);
    let sum_rec1 = g.add(Op::Add, IrType::Int, vec![call_a, call_b], None);

    let m1 = g.add(Op::Merge, IrType::Control, vec![base1, rec1], None);
    let mem1 = g.add(Op::Phi, IrType::Memory, vec![m1, mem0, call_b], None);
    let r1 = g.add(Op::Phi, IrType::Int, vec![m1, nm1, sum_rec1], None);

    let nm2 = g.add(Op::Add, IrType::Int, vec![p_n, cm2], None);
    let call_c = g.add(Op::Call { info_ptr }, IrType::Int, vec![m1, mem1, nm2], None);
    let sum_all = g.add(Op::Add, IrType::Int, vec![r1, call_c], None);

    let m_ret = g.add(Op::Merge, IrType::Control, vec![base0, m1], None);
    let mem_ret = g.add(Op::Phi, IrType::Memory, vec![m_ret, mem0, call_c], None);
    let val_ret = g.add(Op::Phi, IrType::Int, vec![m_ret, p_n, sum_all], None);
    let ret = g.add(Op::Return, IrType::Int, vec![m_ret, val_ret], None);
    g.exit = ret;
    let _ = mem_ret;

    let n = dedup_pure_self_calls(&mut g);
    assert_eq!(n, 1, "must deduplicate second fib(n - 2) call across diamond");

    let sched = crate::ir_schedule::schedule(&g);
    assert!(
        sched.misplaced_reads(&g).is_empty(),
        "post-schedule misplaced reads: {:?}",
        sched.misplaced_reads(&g)
    );
    crate::ir_verify::verify_graph(
        &g,
        crate::ir_verify::PHASE_POST_OPTIMIZE,
        crate::ir_verify::VerifyOptions::for_phase(crate::ir_verify::PHASE_POST_OPTIMIZE),
    )
    .expect("ir_verify passes after dedup_pure_self_calls");
    drop(info);
}
