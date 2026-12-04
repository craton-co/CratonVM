// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, Graph, IrType, MemKind, Op, SafepointSnapshot, UnboxOp, NO_NODE};
use crate::ir_optimize::{optimize_with, OptimizeContext};
use crate::ir_schedule;
use iced_x86::{Decoder, DecoderOptions, InstructionInfoFactory, Mnemonic, OpAccess, Register};

const RBX: u8 = 3;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;

fn test_direct_helpers() -> crate::DirectHelperTable {
    use std::sync::atomic::AtomicPtr;
    unsafe extern "C" fn test_resolver(ctx: i64, _cid: i64, _idx: i64) -> i64 {
        ctx
    }
    unsafe extern "C" fn test_class_init(_ctx: i64, _cid: i64) -> i64 {
        1
    }
    static CELL_ADDR: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let cell_addr = *CELL_ADDR.get_or_init(|| {
        let block: &'static mut [u64] = Box::leak(vec![0u64; 16].into_boxed_slice());
        let cell: &'static AtomicPtr<u64> =
            Box::leak(Box::new(AtomicPtr::new(block.as_mut_ptr())));
        cell as *const AtomicPtr<u64> as usize
    });
    crate::DirectHelperTable {
        static_base_resolver: test_resolver as *const () as usize,
        static_base_resolver_ctx: cell_addr,
        class_initialized: test_class_init as *const () as usize,
        ..crate::DirectHelperTable::EMPTY
    }
}

fn test_helpers() -> JitRuntimeHelpers {
    let mut h = JitRuntimeHelpers::default();
    h.get_current_thread = 0x1000_0010;
    h.monitor_block_offset_in_thread = 0x100;
    h.getfield = 0x1000_0040;
    h.getstatic = 0x1000_0050;
    h.putstatic_int = 0x1000_0060;
    h.monitor_enter = 0x1000_0070;
    h.monitor_exit = 0x1000_0080;
    h.throw_aioobe = 0x1000_00A0;
    h.invoke_virtual_mic = 0x1000_00B0;
    h.invoke_dispatch = 0x1000_00C0;
    h
}

fn lower_with_test_direct_helpers(
    g: &Graph,
    sched: &ir_schedule::Schedule,
    n_params: usize,
) -> Option<CompiledMethod> {
    let dh = test_direct_helpers();
    let helpers = test_helpers();
    let empty_hints = std::collections::HashMap::new();
    let no_direct = std::collections::HashMap::new();
    let no_ic = std::collections::HashMap::new();
    let no_compact = std::collections::HashMap::new();
    let no_cells = std::collections::HashMap::new();
    let no_reach = std::collections::HashSet::new();
    lower_inner_with_cycle_cells(
        &dh,
        g,
        sched,
        n_params,
        n_params,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &no_cells,
        &no_reach,
    )
}

fn build_list_get_loop(use_unbox: bool) -> Graph {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let list = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(1023), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![list, n, i_phi, sum_phi], vec![], vec![]));
    g.set_node_frame_snapshot(header, (g.safepoints.len() - 1) as u32);
    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp_loop], Some(6));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![list, n, i_phi, sum_phi], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;

    let f_size = g.add(Op::Const(1), IrType::Int, vec![], None);
    let f_ed = g.add(Op::Const(2), IrType::Int, vec![], None);
    let f_iv = g.add(Op::Const(0), IrType::Int, vec![], None);
    let list_exact = g.add(Op::ExactClassIs { class_id: 10 }, IrType::Int, vec![list], Some(9));
    let g_list = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![body_ctrl, list_exact], Some(9));
    g.push_safepoint(SafepointSnapshot::new(9, vec![list, n, i_phi, sum_phi], vec![], vec![]));
    g.set_node_frame_snapshot(g_list, (g.safepoints.len() - 1) as u32);
    let size = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, mem_phi, list, f_size],
        Some(10),
    );
    let ed = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body_ctrl, mem_phi, list, f_ed],
        Some(10),
    );
    g.final_java_field_reads.insert(size);
    g.final_java_field_reads.insert(ed);
    g.set_node_frame_snapshot(size, sp10);
    g.set_node_frame_snapshot(ed, sp10);
    let null_c = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let ed_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![ed, null_c], Some(10));
    let g_ed = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, ed_nn], Some(10));
    g.set_node_frame_snapshot(g_ed, sp10);
    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![body_ctrl, mem_phi, ed], Some(10));
    let idx = g.add(Op::And, IrType::Int, vec![i_phi, mask], Some(10));
    let ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![idx, zero], Some(10));
    let g0 = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, ge0], Some(10));
    g.set_node_frame_snapshot(g0, sp10);
    let lt_sz = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, size], Some(10));
    let g_sz = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, lt_sz], Some(10));
    g.set_node_frame_snapshot(g_sz, sp10);
    let lt_al = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, arr_len], Some(10));
    let g_al = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, lt_al], Some(10));
    g.set_node_frame_snapshot(g_al, sp10);

    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_ctrl, mem_phi, ed, idx],
        Some(10),
    );
    g.set_node_frame_snapshot(elem, sp10);

    let exact = g.add(Op::ExactClassIs { class_id: 15 }, IrType::Int, vec![elem], Some(14));
    let g_exact = g.add(Op::Guard { bci: 14 }, IrType::Void, vec![body_ctrl, exact], Some(14));
    g.push_safepoint(SafepointSnapshot::new(14, vec![list, n, i_phi, sum_phi], vec![elem], vec![]));
    g.set_node_frame_snapshot(g_exact, (g.safepoints.len() - 1) as u32);

    let iv = if use_unbox {
        g.add(
            Op::Unbox { op: UnboxOp::IntValue, class_id: 15 },
            IrType::Int,
            vec![body_ctrl, mem_phi, elem],
            Some(17),
        )
    } else {
        g.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            vec![body_ctrl, mem_phi, elem, f_iv],
            Some(17),
        )
    };
    g.final_java_field_reads.insert(iv);
    g.push_safepoint(SafepointSnapshot::new(17, vec![list, n, i_phi, sum_phi], vec![elem], vec![]));
    g.set_node_frame_snapshot(iv, (g.safepoints.len() - 1) as u32);

    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, iv], Some(20));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(21));
    g.set_input(header, 1, body_ctrl);
    g.set_input(mem_phi, 2, mem_phi);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(25));
    g
}

fn build_virt2_loop() -> Graph {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c1 = g.add(Op::Const(0x15F), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(0x160), IrType::Int, vec![], None);
    let c_add2 = g.add(Op::Const(2), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![arr, n, i_phi, sum_phi], vec![], vec![]));
    g.set_node_frame_snapshot(header, (g.safepoints.len() - 1) as u32);
    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp_loop], Some(6));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx = g.add(Op::And, IrType::Int, vec![i_phi, one], Some(8));
    let elem = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![body_ctrl, mem_phi, arr, idx], Some(10));
    g.push_safepoint(SafepointSnapshot::new(10, vec![arr, n, i_phi, sum_phi], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(elem, sp10);
    let cw = g.add(Op::ClassWordOf, IrType::Int, vec![elem], Some(12));
    let eq1 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, c1], Some(12));
    let if1 = g.add(Op::If, IrType::Control, vec![body_ctrl, eq1], Some(12));
    let arm1 = g.add(Op::Proj(0), IrType::Control, vec![if1], None);
    let not1 = g.add(Op::Proj(1), IrType::Control, vec![if1], None);

    let r1 = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(14));

    let eq2 = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cw, c2], Some(12));
    let if2 = g.add(Op::If, IrType::Control, vec![not1, eq2], Some(12));
    let arm2 = g.add(Op::Proj(0), IrType::Control, vec![if2], None);
    let miss = g.add(Op::Proj(1), IrType::Control, vec![if2], None);
    let r2 = g.add(Op::Add, IrType::Int, vec![i_phi, c_add2], Some(16));

    // Cold call on miss arm (represented with Call/UncommonTrap-like or Deopt-like Call)
    let info = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "Shape",
        method_name: "area",
        descriptor: "(I)I",
        num_jit_args: 2,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;
    let r_miss = g.add(Op::Call { info_ptr: info }, IrType::Int, vec![miss, mem_phi, elem, i_phi], Some(12));
    g.push_safepoint(SafepointSnapshot::new(12, vec![arr, n, i_phi, sum_phi], vec![elem, i_phi], vec![]));
    let sp12 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(r_miss, sp12);
    g.set_node_frame_snapshot(elem, sp12);
    let mut sp_post = SafepointSnapshot::new(20, vec![arr, n, i_phi, sum_phi], vec![r_miss], vec![]);
    sp_post.post_call_of = r_miss;
    sp_post.post_call_only = true;
    g.push_safepoint(sp_post);

    let join2 = g.add(Op::Merge, IrType::Control, vec![arm2, miss], Some(20));
    let v2_phi = g.add(Op::Phi, IrType::Int, vec![join2, r2, r_miss], Some(20));
    let m2_phi = g.add(Op::Phi, IrType::Memory, vec![join2, mem_phi, r_miss], Some(20));

    let join1 = g.add(Op::Merge, IrType::Control, vec![arm1, join2], Some(20));
    let v_phi = g.add(Op::Phi, IrType::Int, vec![join1, r1, v2_phi], Some(20));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![join1, mem_phi, m2_phi], Some(20));

    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, v_phi], Some(22));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(24));
    g.set_input(header, 1, join1);
    g.set_input(mem_phi, 2, m_phi);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(30));
    g
}

fn build_typecheck_loop() -> Graph {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let objs = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let four = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let three = g.add(Op::Const(3), IrType::Int, vec![], None);
    let seven = g.add(Op::Const(7), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(4, vec![objs, four, n, i_phi, sum_phi], vec![], vec![]));
    g.set_node_frame_snapshot(header, (g.safepoints.len() - 1) as u32);
    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp_loop], Some(6));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let bit0 = g.add(Op::And, IrType::Int, vec![i_phi, one], Some(8));
    let is_even = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![bit0, zero], Some(8));
    let if_even = g.add(Op::If, IrType::Control, vec![body_ctrl, is_even], Some(8));
    let even_c = g.add(Op::Proj(0), IrType::Control, vec![if_even], None);
    let odd_c = g.add(Op::Proj(1), IrType::Control, vec![if_even], None);

    let idx7 = g.add(Op::And, IrType::Int, vec![i_phi, seven], Some(10));
    let v_even = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![even_c, mem_phi, objs, idx7], Some(10));
    let idx3 = g.add(Op::And, IrType::Int, vec![i_phi, three], Some(12));
    let v_odd = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![odd_c, mem_phi, four, idx3], Some(12));

    let merge_v = g.add(Op::Merge, IrType::Control, vec![even_c, odd_c], Some(14));
    let v_phi = g.add(Op::Phi, IrType::Ref, vec![merge_v, v_even, v_odd], Some(14));

    let is_p = g.add(Op::ExactClassIs { class_id: 200 }, IrType::Int, vec![v_phi], Some(16));
    let if_p = g.add(Op::If, IrType::Control, vec![merge_v, is_p], Some(16));
    let p_true = g.add(Op::Proj(0), IrType::Control, vec![if_p], None);
    let p_false = g.add(Op::Proj(1), IrType::Control, vec![if_p], None);

    let px = g.add(Op::Load(MemKind::Int), IrType::Int, vec![p_true, mem_phi, v_phi, zero], Some(18));
    g.push_safepoint(SafepointSnapshot::new(10, vec![objs, four, n, i_phi, sum_phi], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(v_even, sp10);
    g.push_safepoint(SafepointSnapshot::new(12, vec![objs, four, n, i_phi, sum_phi], vec![], vec![]));
    let sp12 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(v_odd, sp12);
    g.push_safepoint(SafepointSnapshot::new(18, vec![objs, four, n, i_phi, sum_phi], vec![v_phi], vec![]));
    let sp18 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(px, sp18);
    let merge_s = g.add(Op::Merge, IrType::Control, vec![p_true, p_false], Some(20));
    let add_phi = g.add(Op::Phi, IrType::Int, vec![merge_s, px, one], Some(20));

    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, add_phi], Some(22));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(24));
    g.set_input(header, 1, merge_s);
    g.set_input(mem_phi, 2, mem_phi);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(30));
    g
}

fn build_sync_loop() -> Graph {
    let mut g = Graph::empty(1);
    g.direct_static_fields = vec![(9, 0), (9, 1)];
    g.static_final_non_null.insert((9, 0));
    g.trusted_final_static_fields = vec![(9, 0)];
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(6));
    let body_entry = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let loop_exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let lock_read = g.add(
        Op::LoadStatic { class_id: 9, field_index: 0, type_tag: b'L', is_volatile: false },
        IrType::Ref,
        vec![body_entry, mem_phi],
        Some(9),
    );
    let vtest = g.add(Op::VthreadBoundaryTest { offset: 8, mask: 1 }, IrType::Int, vec![body_entry], Some(12));
    let vguard = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![body_entry, vtest], Some(12));
    let enter = g.add(Op::MonitorEnter, IrType::Memory, vec![body_entry, lock_read, lock_read], Some(12));
    let cnt_load = g.add(
        Op::LoadStatic { class_id: 9, field_index: 1, type_tag: b'I', is_volatile: false },
        IrType::Int,
        vec![body_entry, enter],
        Some(15),
    );
    let cnt_next = g.add(Op::Add, IrType::Int, vec![cnt_load, one], Some(18));
    let cnt_store = g.add(
        Op::StoreStatic { class_id: 9, field_index: 1, type_tag: b'I', is_volatile: false },
        IrType::Memory,
        vec![body_entry, enter, cnt_next],
        Some(19),
    );
    let m_exit = g.add(Op::MonitorExit, IrType::Memory, vec![body_entry, cnt_store, lock_read], Some(22));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(25));
    g.set_input(header, 1, body_entry);
    g.set_input(mem_phi, 2, m_exit);
    g.set_input(i_phi, 2, i_next);
    let ret_read = g.add(
        Op::LoadStatic { class_id: 9, field_index: 1, type_tag: b'I', is_volatile: false },
        IrType::Int,
        vec![loop_exit, mem_phi],
        Some(30),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![loop_exit, ret_read], Some(33));
    g.push_safepoint(SafepointSnapshot::new(9, vec![n, i_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(12, vec![n, i_phi, lock_read], vec![lock_read], vec![]));
    let vguard_si = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(vguard, vguard_si);
    g.set_node_frame_snapshot(enter, vguard_si);
    g.push_safepoint(SafepointSnapshot::new(15, vec![n, i_phi, lock_read], vec![lock_read], vec![lock_read]));
    g.push_safepoint(SafepointSnapshot::new(19, vec![n, i_phi, lock_read], vec![cnt_next], vec![lock_read]));
    g.push_safepoint(SafepointSnapshot::new(22, vec![n, i_phi, lock_read], vec![lock_read], vec![lock_read]));
    g.push_safepoint(SafepointSnapshot::new(30, vec![n, i_phi, lock_read], vec![], vec![]));
    g
}

fn build_mapget_loop() -> Graph {
    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let keys = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let map = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let n = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask_keys = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let f_tab = g.add(Op::Const(2), IrType::Int, vec![], None);
    let null_c = g.add(Op::Const(0), IrType::Ref, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    let sum_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(4));
    g.push_safepoint(SafepointSnapshot::new(
        4,
        vec![keys, map, n, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    g.set_node_frame_snapshot(header, (g.safepoints.len() - 1) as u32);
    let cmp_loop = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp_loop], Some(6));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![keys, map, n, i_phi, sum_phi],
        vec![],
        vec![],
    ));
    let sp10 = (g.safepoints.len() - 1) as u32;

    let map_exact = g.add(Op::ExactClassIs { class_id: 25 }, IrType::Int, vec![map], Some(10));
    g.set_node_frame_snapshot(map_exact, sp10);
    let g_map = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, map_exact], Some(10));
    g.set_node_frame_snapshot(g_map, sp10);
    let tab = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body_ctrl, mem_phi, map, f_tab],
        Some(10),
    );
    g.final_java_field_reads.insert(tab);
    g.set_node_frame_snapshot(tab, sp10);
    let tab_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![tab, null_c], Some(10));
    let g_tab = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, tab_nn], Some(10));
    g.set_node_frame_snapshot(g_tab, sp10);
    let arr_len = g.add(Op::ArrayLength, IrType::Int, vec![body_ctrl, mem_phi, tab], Some(10));
    g.set_node_frame_snapshot(arr_len, sp10);
    let len_gt0 = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![arr_len, zero], Some(10));
    let g_len = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, len_gt0], Some(10));
    g.set_node_frame_snapshot(g_len, sp10);
    let tab_mask = g.add(Op::Sub, IrType::Int, vec![arr_len, one], Some(10));
    let pow2_and = g.add(Op::And, IrType::Int, vec![arr_len, tab_mask], Some(10));
    let pow2_eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![pow2_and, zero], Some(10));
    let g_pow2 = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, pow2_eq], Some(10));
    g.set_node_frame_snapshot(g_pow2, sp10);

    let k_idx = g.add(Op::And, IrType::Int, vec![i_phi, mask_keys], Some(10));
    let k = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, mem_phi, keys, k_idx],
        Some(10),
    );
    g.set_node_frame_snapshot(k, sp10);
    let slot_idx = g.add(Op::And, IrType::Int, vec![k, tab_mask], Some(10));
    let slot_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![slot_idx, zero], Some(10));
    let g_s0 = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, slot_ge0], Some(10));
    g.set_node_frame_snapshot(g_s0, sp10);
    let slot_lt = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![slot_idx, arr_len], Some(10));
    let g_slt = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![body_ctrl, slot_lt], Some(10));
    g.set_node_frame_snapshot(g_slt, sp10);
    let entry_node = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body_ctrl, mem_phi, tab, slot_idx],
        Some(10),
    );
    g.set_node_frame_snapshot(entry_node, sp10);
    let entry_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![entry_node, null_c], Some(10));
    let next_sum = g.add(Op::Add, IrType::Int, vec![sum_phi, entry_nn], Some(10));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(10));

    g.set_input(header, 1, body_ctrl);
    g.set_input(mem_phi, 2, mem_phi);
    g.set_input(i_phi, 2, next_i);
    g.set_input(sum_phi, 2, next_sum);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, sum_phi], Some(25));
    g
}

fn loop_blocks_in(sched: &ir_schedule::Schedule) -> std::collections::HashSet<usize> {
    let nb = sched.blocks.len();
    let mut in_loop = std::collections::HashSet::new();
    for (b, blk) in sched.blocks.iter().enumerate() {
        for &succ in &blk.successors {
            if succ <= b && succ < nb && sched.dom.dominates(succ, b) {
                for k in succ..=b {
                    in_loop.insert(k);
                }
            }
        }
    }
    in_loop
}

fn max_per_loop_count(
    sched: &ir_schedule::Schedule,
    g: &Graph,
    mut pred: impl FnMut(&Op) -> bool,
) -> usize {
    let nb = sched.blocks.len();
    let mut best = 0usize;
    for (b, blk) in sched.blocks.iter().enumerate() {
        for &succ in &blk.successors {
            if succ <= b && succ < nb && sched.dom.dominates(succ, b) {
                let mut count = 0usize;
                for k in succ..=b {
                    if sched.dom.dominates(succ, k) {
                        for &id in &sched.blocks[k].nodes {
                            if pred(&g.nodes[id as usize].op) {
                                count += 1;
                            }
                        }
                    }
                }
                best = best.max(count);
            }
        }
    }
    best
}

fn opt_and_lower(mut g: Graph, name: &str, n_params: usize) -> (Graph, ir_schedule::Schedule, CompiledMethod) {
    let despec = crate::deopt::DespecRegistry::new();
    optimize_with(
        &mut g,
        OptimizeContext {
            despec: Some(&despec),
            method_key: name,
            osr_route: false,
        },
    );
    let sched = ir_schedule::schedule(&g);
    let cm = lower_with_test_direct_helpers(&g, &sched, n_params)
        .unwrap_or_else(|| panic!("{name} failed to lower: {:?}", super::last_lower_bail()));
    (g, sched, cm)
}

#[test]
fn list_get_load_and_unbox_hoist_and_unroll_4x() {
    for (label, use_unbox) in [("listGet_load", false), ("listGet_unbox", true)] {
        let (g, sched, _cm) = opt_and_lower(build_list_get_loop(use_unbox), label, 2);
        let in_loop = loop_blocks_in(&sched);
        let max_aaload_ref = max_per_loop_count(&sched, &g, |op| matches!(op, Op::ArrayLoad(MemKind::Ref)));
        let mut loop_ed_load_ref = 0usize;
        let mut pre_ed_load_ref = 0usize;
        for (b, blk) in sched.blocks.iter().enumerate() {
            for &id in &blk.nodes {
                if matches!(g.nodes[id as usize].op, Op::Load(MemKind::Ref)) {
                    if in_loop.contains(&b) {
                        loop_ed_load_ref += 1;
                    } else {
                        pre_ed_load_ref += 1;
                    }
                }
            }
        }
        assert_eq!(max_aaload_ref, 4, "{label}: expected 4x unrolled main loop ArrayLoad(Ref)");
        assert_eq!(loop_ed_load_ref, 0, "{label}: elementData Load(Ref) must hoist out of loop");
        assert!(pre_ed_load_ref >= 1, "{label}: hoisted elementData Load(Ref) missing in preheader");
    }
}

#[test]
fn virt2_and_typecheck_diamond_loops_unroll_4x_and_lower() {
    let (vg, vsched, _vcm) = opt_and_lower(build_virt2_loop(), "virt2", 2);
    let max_loop_calls = max_per_loop_count(&vsched, &vg, |op| matches!(op, Op::Call { .. }));
    assert_eq!(max_loop_calls, 4, "virt2: expected 4x unrolled diamond main-loop Calls");
    let call_ids: Vec<NodeId> = vg
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(id, n)| matches!(n.op, Op::Call { .. }).then_some(id as NodeId))
        .collect();
    assert!(call_ids.len() >= 4, "virt2: expected >= 4 live Call nodes");
    for cid in call_ids {
        assert!(
            vg.safepoints
                .iter()
                .any(|sp| sp.post_call_only && sp.post_call_of == cid),
            "virt2: missing cloned post_call_only snapshot for call n{cid}"
        );
    }

    let (tg, tsched, _tcm) = opt_and_lower(build_typecheck_loop(), "typeCheck", 3);
    let max_loop_exact =
        max_per_loop_count(&tsched, &tg, |op| matches!(op, Op::ExactClassIs { .. }));
    assert!(
        max_loop_exact >= 4 && max_loop_exact % 4 == 0,
        "typeCheck: expected >=4x unrolled main-loop ExactClassIs, got {max_loop_exact}"
    );
}

#[test]
fn mapget_hoists_table_and_array_length_to_preheader() {
    let (g, sched, _cm) = opt_and_lower(build_mapget_loop(), "mapGet", 3);
    let in_loop = loop_blocks_in(&sched);
    let (mut loop_tab_load, mut pre_tab_load) = (0usize, 0usize);
    let (mut loop_arr_len, mut pre_arr_len) = (0usize, 0usize);
    for (b, blk) in sched.blocks.iter().enumerate() {
        for &id in &blk.nodes {
            match g.nodes[id as usize].op {
                Op::Load(MemKind::Ref) => {
                    if in_loop.contains(&b) {
                        loop_tab_load += 1;
                    } else {
                        pre_tab_load += 1;
                    }
                }
                Op::ArrayLength => {
                    if in_loop.contains(&b) {
                        loop_arr_len += 1;
                    } else {
                        pre_arr_len += 1;
                    }
                }
                _ => {}
            }
        }
    }
    assert_eq!(loop_tab_load, 0, "mapGet: table Load(Ref) must hoist out of loop");
    assert!(pre_tab_load >= 1, "mapGet: hoisted table Load(Ref) missing in preheader");
    assert_eq!(loop_arr_len, 0, "mapGet: ArrayLength must hoist out of loop");
    assert!(pre_arr_len >= 1, "mapGet: hoisted ArrayLength missing in preheader");
}

#[test]
fn sync_loop_drops_dead_cnt_next_caller_saved_home() {
    let (_g, _sched, cm) = opt_and_lower(build_sync_loop(), "sync", 1);
    let mut decoder = Decoder::with_ip(64, cm.code_bytes(), 0x1_0000, DecoderOptions::NONE);
    let mut factory = InstructionInfoFactory::new();
    let mut enter_done_ip = None;
    let mut saw_first_cas = false;
    let mut exit_cmpxchg_ip = None;
    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.has_lock_prefix() && insn.mnemonic() == Mnemonic::Cmpxchg {
            if !saw_first_cas {
                saw_first_cas = true;
            } else if enter_done_ip.is_some_and(|ed| insn.ip() >= ed) && exit_cmpxchg_ip.is_none() {
                exit_cmpxchg_ip = Some(insn.ip());
            }
        } else if saw_first_cas && enter_done_ip.is_none() && insn.mnemonic() == Mnemonic::Jmp {
            enter_done_ip = Some(insn.near_branch_target());
        }
    }
    let enter_done = enter_done_ip.expect("sync: expected thin-lock fast-path done jump after first lock cmpxchg");
    let exit_cmpxchg = exit_cmpxchg_ip.expect("sync: expected MonitorExit lock cmpxchg after enter_done");

    // Walk the FAST path itself (straight-line code and unconditional jumps)
    // from the enter's join to the exit's CAS: the slow path's receiver
    // store-back lies in that address range but is never executed on it.
    let code = cm.code_bytes();
    let mut rbp_stores_in_cs = 0usize;
    let mut ip = enter_done;
    for _ in 0..256 {
        if ip == exit_cmpxchg {
            break;
        }
        let off = (ip - 0x1_0000) as usize;
        let mut d = Decoder::with_ip(64, &code[off..], ip, DecoderOptions::NONE);
        let insn = d.decode();
        let info = factory.info(&insn);
        if info
            .used_memory()
            .iter()
            .any(|m| m.base() == Register::RBP && matches!(m.access(), OpAccess::Write | OpAccess::ReadWrite))
        {
            rbp_stores_in_cs += 1;
        }
        ip = if insn.mnemonic() == Mnemonic::Jmp { insn.near_branch_target() } else { insn.next_ip() };
    }
    assert_eq!(ip, exit_cmpxchg, "sync: the fast path from the enter's join must reach the exit's CAS");
    assert_eq!(
        rbp_stores_in_cs, 0,
        "sync: expected zero [rbp-...] frame stores inside fast-path monitor critical section"
    );
}

#[test]
fn caller_saved_safe_home_drops_multi_use_r8_value() {
    let mut g = Graph::empty(5);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p0 = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let p1 = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let p2 = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let p3 = g.add(Op::Param(3), IrType::Int, vec![start], None);
    let p4 = g.add(Op::Param(4), IrType::Int, vec![start], None);
    let c1 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(13), IrType::Int, vec![], None);
    let t = g.add(Op::Add, IrType::Int, vec![p0, c1], Some(1));
    let u1 = g.add(Op::Xor, IrType::Int, vec![t, c2], Some(2));
    let u2 = g.add(Op::Add, IrType::Int, vec![t, p1], Some(3));
    let s1 = g.add(Op::Add, IrType::Int, vec![u1, u2], Some(4));
    let s2 = g.add(Op::Add, IrType::Int, vec![s1, p2], Some(5));
    let s3 = g.add(Op::Add, IrType::Int, vec![s2, p3], Some(6));
    let s4 = g.add(Op::Add, IrType::Int, vec![s3, p4], Some(7));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, s4], Some(8));

    let sched = ir_schedule::schedule(&g);
    let cm = lower_with_test_direct_helpers(&g, &sched, 5)
        .unwrap_or_else(|| panic!("caller-saved test failed to lower: {:?}", super::last_lower_bail()));
    let mut decoder = Decoder::with_ip(64, cm.code_bytes(), 0x1_0000, DecoderOptions::NONE);
    let mut factory = InstructionInfoFactory::new();
    let mut rbp_writes_after_xor = 0usize;
    let mut saw_xor_imm = false;
    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.mnemonic() == Mnemonic::Xor
            && insn.op_count() == 2
            && matches!(
                insn.op1_kind(),
                iced_x86::OpKind::Immediate8 | iced_x86::OpKind::Immediate8to32 | iced_x86::OpKind::Immediate32
            )
            && insn.immediate32() == 13
        {
            saw_xor_imm = true;
        }
        if saw_xor_imm && insn.mnemonic() != Mnemonic::Push && insn.mnemonic() != Mnemonic::Ret {
            let info = factory.info(&insn);
            if info
                .used_memory()
                .iter()
                .any(|m| m.base() == Register::RBP && matches!(m.access(), OpAccess::Write | OpAccess::ReadWrite))
            {
                rbp_writes_after_xor += 1;
            }
        }
    }
    assert_eq!(rbp_writes_after_xor, 0, "expected zero [rbp-...] stores after XOR in trap-free block");
}

#[test]
fn unsigned_byte_array_load_carry_fusion_and_i2l_zero_ext_elision() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let acc = g.add(Op::Param(2), IrType::Long, vec![start], None);
    let coder0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let mask_ff = g.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let mask_ffff = g.add(Op::Const(0xFFFF), IrType::Int, vec![], None);

    let raw = g.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![ctrl, mem, arr, idx], Some(1));
    let masked = g.add(Op::And, IrType::Int, vec![raw, mask_ff], Some(2));
    let wide = g.add(Op::I2L, IrType::Long, vec![masked], Some(3));
    let sum1 = g.add(Op::Add, IrType::Long, vec![acc, wide], Some(4));

    let str_dec = g.add(Op::StrCharDecode, IrType::Int, vec![ctrl, mem, arr, idx, coder0], Some(5));
    let wide_str = g.add(Op::I2L, IrType::Long, vec![str_dec], Some(6));
    let sum2 = g.add(Op::Add, IrType::Long, vec![sum1, wide_str], Some(7));

    let masked16 = g.add(Op::And, IrType::Int, vec![idx, mask_ffff], Some(8));
    let wide16 = g.add(Op::I2L, IrType::Long, vec![masked16], Some(9));
    let sum3 = g.add(Op::Add, IrType::Long, vec![sum2, wide16], Some(10));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum3], Some(11));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.poison_int_high_on = false;
    lo.use_count = vec![0; g_leak.nodes.len()];
    lo.use_count[raw as usize] = 1;
    lo.deopt_named = vec![false; g_leak.nodes.len()];
    lo.deopt_named_reachable = vec![false; g_leak.nodes.len()];
    lo.home_dropped = vec![false; g_leak.nodes.len()];
    lo.home_dropped[raw as usize] = true;
    lo.home_dropped[masked as usize] = true;
    lo.carry_of = vec![None; g_leak.nodes.len()];
    lo.carry_of[raw as usize] = Some((RAX, masked));
    lo.carry_of[masked as usize] = Some((RAX, wide));
    lo.tail_carry_of = vec![None; g_leak.nodes.len()];

    lo.prepare_unsigned_byte_array_loads();
    assert!(lo.unsigned_byte_array_loads[raw as usize]);
    assert_eq!(lo.elided_byte_mask_ands.get(&masked), Some(&raw));
    assert!(lo.int_already_sign_extended(masked));
    assert!(lo.int_already_sign_extended(str_dec));
    assert!(lo.int_already_sign_extended(masked16));

    lo.poison_int_high_on = true;
    assert!(!lo.int_already_sign_extended(masked));
    assert!(!lo.int_already_sign_extended(str_dec));
    assert!(!lo.int_already_sign_extended(masked16));

    // Verify full lowering emits zero MOVSXD instructions for the I2L chain.
    let mut g2 = Graph::empty(3);
    let s2_start = g2.add(Op::Start, IrType::Control, vec![], None);
    g2.entry = s2_start;
    let c = g2.add(Op::Proj(0), IrType::Control, vec![s2_start], None);
    let m = g2.add(Op::Proj(1), IrType::Memory, vec![s2_start], None);
    let p_arr = g2.add(Op::Param(0), IrType::Ref, vec![s2_start], None);
    let p_idx = g2.add(Op::Param(1), IrType::Int, vec![s2_start], None);
    let p_acc = g2.add(Op::Param(2), IrType::Long, vec![s2_start], None);
    let k0 = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let kf = g2.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let r = g2.add(Op::ArrayLoad(MemKind::Byte), IrType::Int, vec![c, m, p_arr, p_idx], None);
    let a = g2.add(Op::And, IrType::Int, vec![r, kf], None);
    let l = g2.add(Op::I2L, IrType::Long, vec![a], None);
    let s_d = g2.add(Op::StrCharDecode, IrType::Int, vec![c, m, p_arr, p_idx, k0], None);
    let l2 = g2.add(Op::I2L, IrType::Long, vec![s_d], None);
    let t = g2.add(Op::Add, IrType::Long, vec![p_acc, l], None);
    let t2 = g2.add(Op::Add, IrType::Long, vec![t, l2], None);
    g2.exit = g2.add(Op::Return, IrType::Void, vec![c, t2], None);
    let sched2 = ir_schedule::schedule(&g2);
    let cm = lower_with_test_direct_helpers(&g2, &sched2, 3)
        .unwrap_or_else(|| panic!("i2l zero-ext lowering failed: {:?}", super::last_lower_bail()));
    let mut decoder = Decoder::with_ip(64, cm.code_bytes(), 0x1_0000, DecoderOptions::NONE);
    while decoder.can_decode() {
        let insn = decoder.decode();
        assert_ne!(
            insn.mnemonic(),
            Mnemonic::Movsxd,
            "unexpected MOVSXD after zero-ext elision: {insn:?}"
        );
    }
}

#[test]
fn promote_preheader_ref_across_str_char_decode_unbox_and_aaload() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let p_obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let p_idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let scd = g.add(Op::StrCharDecode, IrType::Int, vec![ctrl, mem, p_obj, p_idx, c0], Some(1));
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 1,
        },
        IrType::Int,
        vec![ctrl, mem, p_obj],
        Some(2),
    );
    let aaload = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, p_obj, p_idx], Some(3));
    let sum = g.add(Op::Add, IrType::Int, vec![scd, unbox], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(5));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    assert!(lo.ref_node_never_runs_gc(scd));
    assert!(lo.ref_node_never_runs_gc(unbox));
    lo.aaload = 0x1000_0020;
    assert!(lo.ref_node_never_runs_gc(aaload));
}

#[test]
fn drop_caller_saved_safe_homes_for_masked_array_index() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let i0 = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let mask = g.add(Op::Const(7), IrType::Int, vec![], None);
    let masked = g.add(Op::And, IrType::Int, vec![i0, mask], None);
    let loaded = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![ctrl, mem, arr, masked], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, loaded], None);

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.ls_caller_saved_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.gp_reg_of = vec![None; g_leak.nodes.len()];
    lo.gp_reg_of[masked as usize] = Some(R10);
    lo.home_dropped = vec![false; g_leak.nodes.len()];
    lo.deopt_named_reachable = vec![false; g_leak.nodes.len()];
    lo.elide_held = vec![false; g_leak.nodes.len()];
    lo.elide_excluded = vec![false; g_leak.nodes.len()];
    lo.ls_managed = vec![false; g_leak.nodes.len()];
    lo.phi_coalesced_src = vec![false; g_leak.nodes.len()];
    lo.carry_of = vec![None; g_leak.nodes.len()];
    lo.carry_deferred = vec![false; g_leak.nodes.len()];
    lo.tail_carry_of = vec![None; g_leak.nodes.len()];
    lo.fused_cmp = vec![false; g_leak.nodes.len()];

    super::mir_plan_and_init::w6_residency_helpers::drop_caller_saved_safe_homes(&mut lo);
    assert!(
        lo.home_dropped[masked as usize],
        "expected caller-saved masked index consumed by ArrayLoad(Int) to drop its dead stack home"
    );
}

#[test]
fn drop_caller_saved_safe_homes_for_gc_free_ref_r9_load() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let val_ref = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem, arr, idx], Some(4));
    let ne_zero = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![idx, zero], None);
    let guard = g.add(Op::Guard { bci: 6 }, IrType::Control, vec![ctrl, ne_zero], Some(6));
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 77,
        },
        IrType::Int,
        vec![guard, mem, val_ref],
        Some(8),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, unbox], None);

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    let nn = g_leak.nodes.len();
    lo.ls_caller_saved_on = true;
    lo.ref_residency_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[val_ref as usize] = Some(R9);
    lo.home_dropped = vec![false; nn];
    lo.lazy_ref_home = vec![false; nn];
    lo.deopt_named_reachable = vec![false; nn];
    lo.elide_held = vec![false; nn];
    lo.elide_excluded = vec![false; nn];
    lo.ls_managed = vec![false; nn];
    lo.phi_coalesced_src = vec![false; nn];
    lo.carry_of = vec![None; nn];
    lo.carry_deferred = vec![false; nn];
    lo.tail_carry_of = vec![None; nn];
    lo.fused_cmp = vec![false; nn];

    super::mir_plan_and_init::w6_residency_helpers::drop_caller_saved_safe_homes(&mut lo);
    assert!(
        lo.home_dropped[val_ref as usize],
        "expected GC-free block-local Ref ArrayLoad in R9 consumed by Op::Unbox to drop its dead stack home"
    );
}

#[test]
fn unbox_cse_elides_exact_class_guard_and_outlines_legacy_tail() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let exact = g.add(Op::ExactClassIs { class_id: 77 }, IrType::Int, vec![recv], Some(4));
    let guard = g.add(Op::Guard { bci: 4 }, IrType::Control, vec![ctrl, exact], Some(4));
    let unbox_node = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 77,
        },
        IrType::Int,
        vec![guard, _mem, recv],
        Some(4),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, exact], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.note_fused_exact_class_guard_proven(recv, 77);
    assert!(lo.unbox_exact_class_proven(recv, 77));
    assert!(lo.checkcast_exact_proven(recv, 77));
    assert!(lo.fused_exact_class_guard_proven(guard, Some((77, recv, false))));

    // Verify Op::Unbox delta/access outlines legacy fallback without inline JMP diamond.
    let node = g_leak.nodes[unbox_node as usize].clone();
    let start_pos = lo.buf.pos();
    lo.emit_unbox_delta_and_field_access(&node, UnboxOp::IntValue, recv, 77, 12, 16, 4, false);
    let hot_bytes = lo.buf.as_slice()[start_pos..].to_vec();
    assert_eq!(lo.deferred_unbox_legacy_tails.len(), 1);
    assert!(
        !hot_bytes.contains(&0xE9),
        "compact unbox hot path must not contain an inline JMP rel32 diamond"
    );
    let tail_start = lo.buf.pos();
    lo.emit_deferred_unbox_legacy_tails();
    assert!(lo.deferred_unbox_legacy_tails.is_empty());
    assert!(lo.buf.pos() > tail_start);
}

#[test]
fn aastore_index_skips_redundant_zx_for_nonneg_and_32bit_arg_loads() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let len = g.add(Op::ArrayLength, IrType::Int, vec![ctrl, arr], None);
    let ch = g.add(Op::ArrayLoad(MemKind::Char), IrType::Int, vec![ctrl, mem, arr, idx], None);
    let ushr = g.add(Op::UShr, IrType::Int, vec![idx, c1], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ushr], None);

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.poison_int_high_on = false;
    assert!(lo.index_known_nonneg_i32_masked(c1));
    assert!(lo.index_known_nonneg_i32_masked(len));
    assert!(lo.index_known_nonneg_i32_masked(ch));
    assert!(lo.index_known_nonneg_i32_masked(ushr));

    lo.gp_reg_of = vec![None; g_leak.nodes.len()];
    lo.gp_reg_of[idx as usize] = Some(CALL_ARG_REGS[2]);
    lo.gp_reg_live = vec![false; g_leak.nodes.len()];
    lo.gp_reg_live[idx as usize] = true;
    lo.gp_reg_owner[CALL_ARG_REGS[2] as usize] = Some(idx);

    let p0 = lo.buf.pos();
    assert!(lo.gp_load_index_32_to(CALL_ARG_REGS[2], idx));
    let bytes = &lo.buf.as_slice()[p0..];
    // Should emit a single 32-bit `MOV r32, r32` (never a trailing duplicate).
    assert!(bytes.len() <= 3, "unexpected extra instructions in 32-bit index load: {bytes:?}");
}

#[test]
fn dead_add_remat_and_cold_spill_loop_phis_for_unrolled_getfield() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let head = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let c0_i = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c1_i = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let c2_i = g.add(Op::Const(2), IrType::Int, vec![], Some(0));
    let c0_r = g.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let f_x = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let f_next = g.add(Op::Const(1), IrType::Int, vec![], Some(0));

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_i = g.add(Op::Phi, IrType::Int, vec![hdr, c0_i], Some(4));
    let phi_s = g.add(Op::Phi, IrType::Int, vec![hdr, c0_i], Some(4));
    let phi_p = g.add(Op::Phi, IrType::Ref, vec![hdr, head], Some(4));
    let hdr_if = g.add(Op::If, IrType::Control, vec![hdr, c1_i], Some(4));
    let body_b = g.add(Op::Proj(0), IrType::Control, vec![hdr_if], Some(8));
    let exit_blk = g.add(Op::Proj(1), IrType::Control, vec![hdr_if], Some(16));

    let px = g.add(Op::Load(MemKind::Int), IrType::Int, vec![body_b, mem0, phi_p, f_x], Some(8));
    let add_dead = g.add(Op::Add, IrType::Int, vec![px, c1_i], Some(8));
    let cond = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![px, c0_i], Some(10));
    let guard = g.add(Op::Guard { bci: 10 }, IrType::Control, vec![body_b, cond], Some(10));
    let i2 = g.add(Op::Add, IrType::Int, vec![phi_i, c2_i], Some(12));
    let px2 = g.add(Op::Load(MemKind::Int), IrType::Int, vec![guard, mem0, phi_p, f_x], Some(12));
    let s1 = g.add(Op::Add, IrType::Int, vec![phi_s, px2], Some(12));
    let s2 = g.add(Op::Add, IrType::Int, vec![s1, px], Some(12));
    let p_next = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![guard, mem0, phi_p, f_next], Some(12));
    g.nodes[hdr as usize].inputs.push(body_b);
    g.nodes[phi_i as usize].inputs.push(i2);
    g.nodes[phi_s as usize].inputs.push(s2);
    g.nodes[phi_p as usize].inputs.push(p_next);

    let exit_x = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![phi_p, c0_r], Some(16));
    let exit_sum = g.add(Op::Add, IrType::Int, vec![phi_s, exit_x], Some(16));
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_blk, exit_sum], Some(16));
    g.safepoints
        .push(SafepointSnapshot::new(10, vec![add_dead, phi_s, phi_p], vec![], vec![]));
    g.nodes[guard as usize].frame_snapshot = Some(0);

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 16;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.gp_reg_of = vec![None; g_leak.nodes.len()];
    lo.gp_reg_of[phi_p as usize] = Some(12); // R12
    lo.gp_reg_of[p_next as usize] = Some(12);
    lo.gp_reg_of[phi_s as usize] = Some(13); // R13
    lo.gp_reg_of[s1 as usize] = Some(13);
    lo.gp_reg_of[s2 as usize] = Some(13);
    lo.gp_reg_of[phi_i as usize] = Some(14); // R14
    lo.gp_reg_of[i2 as usize] = Some(14);
    lo.gp_reg_of[px as usize] = Some(15);
    lo.gp_reg_of[add_dead as usize] = Some(11); // Even with a pre-assigned GPR, dead Add remats!
    lo.use_count = vec![1; g_leak.nodes.len()];
    lo.use_count[add_dead as usize] = 0;
    lo.deopt_named = vec![false; g_leak.nodes.len()];
    lo.deopt_named[add_dead as usize] = true;
    lo.deopt_named[phi_s as usize] = true;
    lo.deopt_named[phi_p as usize] = true;
    lo.deopt_named_reachable = vec![false; g_leak.nodes.len()];
    lo.deopt_named_reachable[add_dead as usize] = true;
    lo.deopt_named_reachable[phi_s as usize] = true;
    lo.deopt_named_reachable[phi_p as usize] = true;
    lo.home_dropped = vec![false; g_leak.nodes.len()];
    lo.elide_excluded = vec![false; g_leak.nodes.len()];
    lo.ls_managed = vec![false; g_leak.nodes.len()];
    lo.test_and_remat = vec![false; g_leak.nodes.len()];
    lo.fused_test_and = vec![false; g_leak.nodes.len()];
    lo.carry_of = vec![None; g_leak.nodes.len()];
    lo.carry_deferred = vec![false; g_leak.nodes.len()];
    lo.tail_carry_of = vec![None; g_leak.nodes.len()];
    lo.test_guard_cond = vec![None; g_leak.nodes.len()];
    lo.lazy_ref_home = vec![false; g_leak.nodes.len()];
    lo.site_named = vec![false; g_leak.nodes.len()];
    lo.phi_coalesced_src = vec![false; g_leak.nodes.len()];
    lo.fused_i2l = vec![false; g_leak.nodes.len()];

    let recipes = std::collections::HashSet::new();
    lo.plan_dead_add_pad_remats(&recipes);
    assert!(lo.test_and_remat[add_dead as usize]);
    assert!(lo.gp_reg_of[add_dead as usize].is_none());

    lo.plan_load_and_cold_spill_homes();
    super::mir_plan_and_init::w6_residency_helpers::plan_cold_spill_loop_phis(&mut lo);
    assert!(lo.cold_spill_nodes.contains(&s2));
    assert!(lo.cold_spill_nodes.contains(&p_next));
    assert!(lo.is_cold_spill_only(s2));
    assert!(lo.is_cold_spill_only(p_next));

    let exit_b_idx = sched
        .blocks
        .iter()
        .position(|b| b.ctrl == exit_blk)
        .expect("exit block scheduled");
    let flushes = lo
        .cold_spill_exit_flushes
        .get(&exit_b_idx)
        .expect("expected header-exit flushes on dedicated exit block");
    assert_eq!(flushes.len(), 2, "expected both Int (s) and Ref (p) flushes");
    let phi_s_slot = lo.planned_slot_off(phi_s).expect("phi_s slot");
    let phi_p_slot = lo.planned_slot_off(phi_p).expect("phi_p slot");
    assert!(flushes.contains(&(13, phi_s_slot)));
    assert!(flushes.contains(&(12, phi_p_slot)));

    // Lower `exit_blk` and verify the two `[rbp - phi_slot], reg` flushes are emitted.
    assert!(lo.take_latched_bailout().is_none(), "planning must not latch a bailout");
    lo.alloc_slot(c0_r);
    lo.alloc_slot(phi_p);
    lo.alloc_slot(phi_s);
    lo.defined_nodes = vec![true; g_leak.nodes.len()];
    lo.mark_gp_reg_live(phi_p);
    lo.mark_gp_reg_live(phi_s);
    let exit_start = lo.buf.pos();
    lo.lower_block(exit_b_idx);
    let bail = lo.take_latched_bailout();
    assert!(bail.is_none(), "lowering exit block must not latch a bailout: {bail:?}");
    let mut decoder = Decoder::with_ip(
        64,
        &lo.buf.as_slice()[exit_start..],
        0x1_0000,
        DecoderOptions::NONE,
    );
    let mut factory = InstructionInfoFactory::new();
    let mut flushed_disps = Vec::new();
    while decoder.can_decode() {
        let insn = decoder.decode();
        if insn.mnemonic() == Mnemonic::Ret {
            break;
        }
        let info = factory.info(&insn);
        if info
            .used_memory()
            .iter()
            .any(|m| m.base() == Register::RBP && matches!(m.access(), OpAccess::Write))
        {
            flushed_disps.push(-(insn.memory_displacement64() as i64 as i32));
        }
    }
    assert!(
        flushed_disps.contains(&phi_s_slot) && flushed_disps.contains(&phi_p_slot),
        "expected exit block entry to flush phi_s ({phi_s_slot}) and phi_p ({phi_p_slot}), got {flushed_disps:?}"
    );
}

#[test]
fn cold_spill_loop_phis_rejects_latch_exit_after_overwrite() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let head = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let c0_i = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c1_i = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let f_x = g.add(Op::Const(0), IrType::Int, vec![], Some(0));

    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(4));
    let phi_s = g.add(Op::Phi, IrType::Int, vec![hdr, c0_i], Some(4));
    let px = g.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr, mem0, head, f_x], Some(8));
    let s1 = g.add(Op::Add, IrType::Int, vec![phi_s, px], Some(9));
    // Read `s1` in `hdr_if` so `s1` stays pinned in `hdr` rather than sinking to `latch_b`.
    let hdr_if = g.add(Op::If, IrType::Control, vec![hdr, s1], Some(10));
    let latch_b = g.add(Op::Proj(0), IrType::Control, vec![hdr_if], Some(12));
    let exit_blk = g.add(Op::Proj(1), IrType::Control, vec![hdr_if], Some(16));
    let s2 = g.add(Op::Add, IrType::Int, vec![s1, c1_i], Some(12));
    g.nodes[hdr as usize].inputs.push(latch_b);
    g.nodes[phi_s as usize].inputs.push(s2);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_blk, phi_s], Some(16));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.gp_reg_of = vec![None; g_leak.nodes.len()];
    lo.gp_reg_of[phi_s as usize] = Some(13); // R13 overwritten by s1 inside hdr before exit_blk!
    lo.gp_reg_of[s1 as usize] = Some(13);
    lo.gp_reg_of[s2 as usize] = Some(13);
    lo.deopt_named_reachable = vec![false; g_leak.nodes.len()];
    lo.home_dropped = vec![false; g_leak.nodes.len()];
    lo.elide_excluded = vec![false; g_leak.nodes.len()];
    lo.ls_managed = vec![false; g_leak.nodes.len()];
    lo.test_and_remat = vec![false; g_leak.nodes.len()];
    lo.lazy_ref_home = vec![false; g_leak.nodes.len()];
    lo.site_named = vec![false; g_leak.nodes.len()];
    lo.carry_of = vec![None; g_leak.nodes.len()];
    lo.tail_carry_of = vec![None; g_leak.nodes.len()];

    super::mir_plan_and_init::w6_residency_helpers::plan_cold_spill_loop_phis(&mut lo);
    assert!(lo.cold_spill_nodes.is_empty());
    assert!(lo.cold_spill_backedge_phis.is_empty());
    assert!(lo.cold_spill_exit_flushes.is_empty());

    // Also reject a body/latch conditional exit after overwriting R13 (`!header_only_exits`).
    let mut g2 = Graph::empty(2);
    let st2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    g2.entry = st2;
    let c0_2 = g2.add(Op::Proj(0), IrType::Control, vec![st2], Some(0));
    let m0_2 = g2.add(Op::Proj(1), IrType::Memory, vec![st2], Some(0));
    let hd2 = g2.add(Op::Param(0), IrType::Ref, vec![st2], Some(0));
    let z2 = g2.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let one2 = g2.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let fx2 = g2.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let hdr2 = g2.add(Op::Region, IrType::Control, vec![c0_2], Some(4));
    let phi2 = g2.add(Op::Phi, IrType::Int, vec![hdr2, z2], Some(4));
    let px2 = g2.add(Op::Load(MemKind::Int), IrType::Int, vec![hdr2, m0_2, hd2, fx2], Some(8));
    let s1_2 = g2.add(Op::Add, IrType::Int, vec![phi2, px2], Some(9));
    let body_if = g2.add(Op::If, IrType::Control, vec![hdr2, s1_2], Some(10));
    let body_ok = g2.add(Op::Proj(0), IrType::Control, vec![body_if], Some(12));
    let early_exit = g2.add(Op::Proj(1), IrType::Control, vec![body_if], Some(16));
    let latch_if = g2.add(Op::If, IrType::Control, vec![body_ok, one2], Some(12));
    let latch_back = g2.add(Op::Proj(0), IrType::Control, vec![latch_if], Some(14));
    let latch_exit = g2.add(Op::Proj(1), IrType::Control, vec![latch_if], Some(18));
    let s2_2 = g2.add(Op::Add, IrType::Int, vec![s1_2, one2], Some(14));
    g2.nodes[hdr2 as usize].inputs.push(latch_back);
    g2.nodes[phi2 as usize].inputs.push(s2_2);
    let ret_merge = g2.add(Op::Merge, IrType::Control, vec![early_exit, latch_exit], Some(20));
    g2.exit = g2.add(Op::Return, IrType::Void, vec![ret_merge, phi2], Some(20));
    let g2_leak = Box::leak(Box::new(g2));
    let sched2 = Box::leak(Box::new(ir_schedule::schedule(g2_leak)));
    let plan2 = Box::leak(Box::new(plan_slots(g2_leak, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2_leak, sched2, plan2, 16384);
    lo2.elide_unnamed_homes_on = true;
    lo2.reg_alloc_on = true;
    lo2.publish_at_def_on = true;
    lo2.phi_copy_regs_on = true;
    lo2.mir_mode = MirMode::Off;
    lo2.forced_chain_deopts = false;
    lo2.gp_reg_of = vec![None; g2_leak.nodes.len()];
    lo2.gp_reg_of[phi2 as usize] = Some(13);
    lo2.gp_reg_of[s1_2 as usize] = Some(13);
    lo2.gp_reg_of[s2_2 as usize] = Some(13);
    lo2.deopt_named_reachable = vec![false; g2_leak.nodes.len()];
    lo2.home_dropped = vec![false; g2_leak.nodes.len()];
    lo2.elide_excluded = vec![false; g2_leak.nodes.len()];
    lo2.ls_managed = vec![false; g2_leak.nodes.len()];
    lo2.test_and_remat = vec![false; g2_leak.nodes.len()];
    lo2.lazy_ref_home = vec![false; g2_leak.nodes.len()];
    lo2.site_named = vec![false; g2_leak.nodes.len()];
    lo2.carry_of = vec![None; g2_leak.nodes.len()];
    lo2.tail_carry_of = vec![None; g2_leak.nodes.len()];
    super::mir_plan_and_init::w6_residency_helpers::plan_cold_spill_loop_phis(&mut lo2);
    assert!(lo2.cold_spill_nodes.is_empty());
    assert!(lo2.cold_spill_backedge_phis.is_empty());
    assert!(lo2.cold_spill_exit_flushes.is_empty());
}

/// Tomcat `TestConcurrentDateFormat` / `ValueRange.isValidValue`: a value in a
/// caller-saved residency register (R8-R11) must keep its home, which that
/// plan refills the register from. Dropping it reloaded r10 from a reused slot
/// (the preceding `lcmp` result), so `value <= maxLargest` compared against 1.
#[test]
fn unnamed_load_keeps_home_in_caller_saved_register() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let this = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let v = g.add(Op::Param(1), IrType::Long, vec![start], Some(0));
    let f_max = g.add(Op::Const(4), IrType::Int, vec![], Some(0));
    let max = g.add(Op::Load(MemKind::Long), IrType::Long, vec![ctrl0, mem0, this, f_max], Some(2));
    let le = g.add(Op::Cmp(CmpOp::Le), IrType::Int, vec![v, max], Some(6));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, le], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let n = g_leak.nodes.len();
    let planned = |reg: u8| {
        let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
        lo.elide_unnamed_homes_on = true;
        lo.reg_alloc_on = true;
        lo.publish_at_def_on = true;
        lo.phi_copy_regs_on = true;
        lo.mir_mode = MirMode::Off;
        lo.forced_chain_deopts = false;
        lo.gp_reg_of = vec![None; n];
        lo.gp_reg_of[max as usize] = Some(reg);
        lo.use_count = vec![1; n];
        lo.deopt_named = vec![false; n];
        lo.deopt_named_reachable = vec![false; n];
        lo.home_dropped = vec![false; n];
        lo.elide_excluded = vec![false; n];
        lo.ls_managed = vec![false; n];
        lo.test_and_remat = vec![false; n];
        lo.carry_of = vec![None; n];
        lo.carry_deferred = vec![false; n];
        lo.tail_carry_of = vec![None; n];
        lo.lazy_ref_home = vec![false; n];
        lo.site_named = vec![false; n];
        lo.phi_coalesced_src = vec![false; n];
        lo.fused_i2l = vec![false; n];
        lo.plan_load_and_cold_spill_homes();
        lo.home_dropped[max as usize]
    };
    assert!(planned(IR_LOWER_LS_GPRS[0]), "precondition: the unnamed load's home is droppable");
    for &reg in IR_LS_CALLER_SAVED_GPRS {
        assert!(!planned(reg), "caller-saved r{reg} must keep its home");
    }
}

#[test]
fn unsplit_ls_managed_load_can_drop_unnamed_home() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let this = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let f_off = g.add(Op::Const(4), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let ld = g.add(Op::Load(MemKind::Int), IrType::Int, vec![ctrl0, mem0, this, f_off], Some(2));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![ld, c1], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, cmp], Some(6));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let n = g_leak.nodes.len();
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[ld as usize] = Some(IR_LOWER_LS_GPRS[0]);
    lo.use_count = vec![1; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.ls_managed[ld as usize] = true;
    lo.test_and_remat = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.lazy_ref_home = vec![false; n];
    lo.site_named = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.plan_load_and_cold_spill_homes();
    assert!(
        lo.home_dropped[ld as usize],
        "unsplit ls_managed load with no split transition should drop its unnamed home"
    );
}

#[test]
fn guard_proven_array_bounds_admits_newarray_with_masked_phi() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let c64 = g.add(Op::Const(64), IrType::Int, vec![], Some(0));
    let c97 = g.add(Op::Const(97), IrType::Int, vec![], Some(0));
    let arr = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl0, mem0, c64],
        Some(2),
    );
    let hdr = g.add(Op::Region, IrType::Control, vec![ctrl0], Some(10));
    let idx_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0], Some(10));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx_phi, c64], Some(11));
    let iff = g.add(Op::If, IrType::Control, vec![hdr, cond], Some(11));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(11));
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(11));
    let st = g.add(
        Op::ArrayStore(MemKind::Byte),
        IrType::Memory,
        vec![body, mem0, arr, idx_phi, c97],
        Some(12),
    );
    let next_raw = g.add(Op::Add, IrType::Int, vec![idx_phi, c1], Some(15));
    let next_masked = g.add(Op::And, IrType::Int, vec![next_raw, c63], Some(18));
    g.set_inputs(hdr, vec![ctrl0, body]);
    g.set_inputs(idx_phi, vec![hdr, c0, next_masked]);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_c, st], Some(25));

    let g_leak = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched);
    lo.prepare_guard_bounds_fusions();
    assert!(
        lo.guard_proven_array_bounds.contains(&st),
        "NewArray(64) indexed by Phi(0, And(_, 63)) must prove array bounds"
    );
}

#[test]
fn block_cse_preserves_biased_card_r11_across_bounds_elided_ref_load() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let val = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], Some(0));
    let arr = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 1,
        },
        IrType::Ref,
        vec![ctrl0, mem0, c4],
        Some(1),
    );
    let st0 = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl0, arr, arr, c0, val],
        Some(2),
    );
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, st0, arr, c0],
        Some(4),
    );
    let st1 = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl0, st0, arr, c0, ld],
        Some(6),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, ld], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![val, c0, c4, arr, st0, ld, st1];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.cur_lower_block = 0;
    lo.cur_def = Some(st0);
    lo.block_cse_set_biased_card_r11(0x1234_5678, Some(arr), None);
    lo.buf.emit_byte(0x90);
    lo.cur_def = Some(st1);
    assert!(
        lo.block_cse_biased_card_r11_matches(0x1234_5678, Some(arr))
            .is_some(),
        "bounds/null-elided ArrayLoad(Ref) must preserve biased_card_r11"
    );
}

#[test]
fn w9_object_array_load_static_exact_class_covariance_known_safe() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj_arr = g.add(
        Op::LoadStatic {
            class_id: 17,
            field_index: 3,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![ctrl],
        Some(1),
    );
    let obj_val = g.add(
        Op::LoadStatic {
            class_id: 17,
            field_index: 4,
            type_tag: b'L',
            is_volatile: false,
        },
        IrType::Ref,
        vec![ctrl],
        Some(2),
    );
    g.static_final_exact_classes.insert((17, 3), 901);
    g.static_final_exact_classes.insert((17, 4), 77);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(3));

    crate::register_ir_collection_layouts_with_objects(1, None, None, 901, Some(77));
    assert!(
        aastore_covariance_known_safe(&g, obj_arr, obj_val),
        "Object[] store of exact-class Object static value must discharge covariance check"
    );
}

#[test]
fn w9_sb_append_masked_phi_guard_bounds_elided() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], Some(0));
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let arr = g.add(
        Op::NewArray {
            element_type: 0,
            component_class_id: 1,
        },
        IrType::Ref,
        vec![ctrl0, mem0, c16],
        Some(1),
    );
    let len = g.add(Op::ArrayLength, IrType::Int, vec![ctrl0, mem0, arr], Some(2));
    let merge = g.add(Op::Merge, IrType::Control, vec![ctrl0, ctrl0], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![merge, c0, c0], Some(4));
    let cmp_ge0 = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![i_phi, c0], Some(5));
    let g_ge = g.add(
        Op::Guard { bci: 5 },
        IrType::Control,
        vec![merge, cmp_ge0],
        Some(5),
    );
    let cmp_lt = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, len], Some(6));
    let g_lt = g.add(
        Op::Guard { bci: 6 },
        IrType::Control,
        vec![g_ge, cmp_lt],
        Some(6),
    );
    let next = g.add(Op::Add, IrType::Int, vec![i_phi, c1], Some(7));
    let masked_next = g.add(Op::And, IrType::Int, vec![next, c7], Some(8));
    g.nodes[i_phi as usize].inputs[2] = masked_next;
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![g_lt], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let sched = ir_schedule::schedule(g_leak);
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.prepare_guard_bounds_fusions();
    assert!(
        lo.guard_bounds_elided.contains(&g_ge) && lo.guard_bounds_elided.contains(&g_lt),
        "masked cyclic Phi index < NewArray(16) must elide both ge0 and lt guards"
    );
}

#[test]
fn w9_getfield_chain_cold_spill_handles_orphan_sp_and_load_reuse() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let p_in = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let f_off = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let ld_ref = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, p_in, f_off],
        Some(8),
    );
    let trap_ld = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, ld_ref, f_off],
        Some(12),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, trap_ld], Some(14));
    // Snapshot 0 at orphan bci 10 has no trapping user in block; snapshot 1 at bci 12 names `ld_ref` for `trap_ld`.
    g.push_safepoint(SafepointSnapshot::new(10, vec![ld_ref], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(12, vec![ld_ref], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![p_in, f_off, ld_ref, trap_ld];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    let n = g_leak.nodes.len();
    lo.elide_unnamed_homes_on = true;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.mir_mode = MirMode::Off;
    lo.forced_chain_deopts = false;
    lo.safepoint_first_by_bci.insert(12, 1);
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.lazy_ref_home = vec![false; n];
    lo.site_named = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named[ld_ref as usize] = true;
    lo.deopt_named_reachable = lo.deopt_named.clone();
    lo.gp_reg_of = vec![None; n];
    // Both `ld_ref` and its final base-consuming load `trap_ld` reuse `IR_LOWER_LS_GPRS[1]`.
    lo.gp_reg_of[ld_ref as usize] = Some(IR_LOWER_LS_GPRS[1]);
    lo.gp_reg_of[trap_ld as usize] = Some(IR_LOWER_LS_GPRS[1]);
    lo.use_count = vec![1; n];
    lo.plan_load_and_cold_spill_homes();
    assert!(
        lo.cold_spill_nodes.contains(&ld_ref),
        "Load(Ref) spanning orphan safepoint and reused in-place at final Load(Ref) must use cold spill"
    );
}

#[test]
fn w9_rcx_fused_mask_reuses_disp_zero() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let idx = g.add(Op::Param(0), IrType::Int, vec![start], Some(0));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, idx], Some(2));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.gp_reg_of = vec![Some(IR_LOWER_LS_GPRS[0]); g_leak.nodes.len()];

    lo.emit_fused_index_rcx(idx, 7);
    let p1 = lo.buf.pos();
    lo.emit_fused_index_rcx(idx, 7);
    let p2 = lo.buf.pos();
    assert_eq!(
        p1, p2,
        "repeating emit_fused_index_rcx(idx, 7) with disp=0 must reuse RCX cleanly"
    );
}

#[test]
fn w9_plan_caller_saved_splits_refuses_fused_index_add() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let iv = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(1));
    let and_idx = g.add(Op::And, IrType::Int, vec![add, c7], Some(2));
    let call = g.add(
        Op::Call { info_ptr: 0 },
        IrType::Int,
        vec![ctrl0, mem0],
        Some(3),
    );
    let ld = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl0, mem0, arr, and_idx],
        Some(4),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0, ld], Some(5));
    g.rebuild_use_lists();

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, iv, c1, c7, add, call, and_idx, ld];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let live = crate::regalloc::build_live_model(g_leak, sched_leak);
    let n = g_leak.nodes.len();
    let mut gp_reg_of = vec![None; n];
    let reg_of = vec![None; n];
    let split_managed = vec![false; n];
    let mut cs = super::promoted_pending_mark::CallerSavedPlan::default();
    let _ = super::promoted_pending_mark::plan_caller_saved_splits(
        g_leak,
        sched_leak,
        plan,
        &live,
        &mut gp_reg_of,
        &reg_of,
        &split_managed,
        &mut cs,
    );
    assert!(
        gp_reg_of[add as usize].is_none() && !cs.assigned.iter().any(|&(v, _)| v == add as usize),
        "plan_caller_saved_splits must refuse fused-index Add"
    );
}

#[test]
fn w9_sink_backedge_phi_updates_moves_add_to_latch_end() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let n_lim = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let hdr = g.add(Op::Merge, IrType::Control, vec![ctrl0, ctrl0], Some(1));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![hdr, c0, c0], Some(1));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n_lim], Some(2));
    let if_hdr = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(2));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![if_hdr], Some(3));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![if_hdr], Some(10));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, c4], Some(4));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![body_ctrl, mem0, arr, i_phi],
        Some(6),
    );
    g.nodes[hdr as usize].inputs[1] = body_ctrl;
    g.nodes[i_phi as usize].inputs[2] = i_next;
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, ld], Some(10));

    let sched = ir_schedule::schedule(&g);
    let b_next = sched.node_to_block[i_next as usize];
    let b_ld = sched.node_to_block[ld as usize];
    assert_eq!(b_next, b_ld, "i_next and ld must share latch block");
    let nodes = &sched.blocks[b_next].nodes;
    let p_next = nodes.iter().position(|&x| x == i_next).unwrap();
    let p_ld = nodes.iter().position(|&x| x == ld).unwrap();
    assert!(
        p_next > p_ld,
        "backedge Phi update i_next must sink after loop body load ld (nodes={nodes:?})"
    );
}

#[test]
fn w9_array_load_ref_carries_directly_in_rdx_for_ref_store() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let holder = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl0, mem0, arr, c0],
        Some(4),
    );
    let st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl0, ld, holder, c0, ld],
        Some(8),
    );
    let bad_st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl0, mem0, holder, ld, c0],
        Some(8),
    );
    g.field_decl_class.insert(st, 77);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl0], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    let n = g_leak.nodes.len();
    lo.deopt_named = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[ld as usize] = 1;
    lo.ref_store_gates = Some((0x1000_0000, 0x1000_0008, 0x1000_0010));
    lo.cur_next_node = Some(bad_st);
    assert!(
        !lo.can_carry_ref_array_load_in_rdx(ld),
        "Op::Store(Ref) with ld at inputs[3] (field_index) instead of inputs[4] (value) must be rejected"
    );
    lo.cur_next_node = Some(st);
    assert!(
        lo.can_carry_ref_array_load_in_rdx(ld),
        "single-use ArrayLoad(Ref) immediately preceding Store(Ref) must carry directly in RDX"
    );
    lo.use_count[ld as usize] = 2;
    assert!(
        !lo.can_carry_ref_array_load_in_rdx(ld),
        "multi-use ArrayLoad(Ref) must keep frame home"
    );

    // Compact-latch provenance keyed on `next_id` (Store(Ref)) must satisfy `can_carry_ref_array_load_in_rdx`
    // even when whole-heap card mark is active and `cur_def` is still `ld`.
    let blk = sched_leak.node_to_block[ld as usize];
    lo.cur_lower_block = blk;
    lo.cur_def = Some(ld);
    lo.cur_next_node = Some(st);
    lo.use_count[ld as usize] = 1;
    lo.proven_fields_on = true;
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let hull_view = Box::leak(Box::new(FakeHullView([0; 32])));
    hull_view.0[0] = 0x5745_4956_4452_4143;
    hull_view.0[32 / 8] = 8;
    lo.ir_card_view = Some(((hull_view as *const FakeHullView) as usize, true));
    let _g = cratonvm_types::flags::with_thread_overrides(&[], || {
        lo.opcost_set_compact_latch_for_test(77, sched_leak.blocks.len());
        let res = lo.can_carry_ref_array_load_in_rdx(ld);
        lo.opcost_reset_compile_guards();
        assert!(
            res,
            "compact_latch on next_id (Store(Ref)) must allow carrying ArrayLoad(Ref) in RDX"
        );
    });
}

#[test]
fn w10_aastore_preserves_r11_across_guard_and_load_and_arms_tail_restore() {
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::NewArray { element_type: 0, component_class_id: 1 }, IrType::Ref, vec![ctrl, mem0, start], Some(1));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let guard = g.add(Op::Guard { bci: 2 }, IrType::Void, vec![ctrl, c1], Some(2));
    let ld = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![ctrl, mem0, arr, c0], Some(4));
    let st0 = g.add(Op::ArrayStore(MemKind::Ref), IrType::Memory, vec![ctrl, mem0, arr, c0, arr], Some(6));
    let st1 = g.add(Op::ArrayStore(MemKind::Ref), IrType::Memory, vec![ctrl, st0, arr, c0, ld], Some(8));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[st0 as usize];
    sched.blocks[blk].nodes = vec![arr, c0, c1, st0, guard, ld, st1];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.cur_lower_block = blk;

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
    let biased = crate::ir_lower::fast_barriers::ir_biased_card_base(cards.as_ptr() as usize, 0x1000_0000, 9) as u64;
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.ir_card_view = Some((view, true));

    let mov_biased = {
        let mut v = vec![0x49u8, 0xBB];
        v.extend_from_slice(&biased.to_le_bytes());
        v
    };
    let start_pos = lo.buf.pos();
    let mut done = Vec::new();
    lo.cur_def = Some(st0);
    assert!(lo.emit_ir_whole_heap_card_mark_sib_deferred(view, 9, Some(16), &mut done, true));
    lo.deferred_aastore_tails.push(super::opcost_barrier_fast::DeferredAastoreTail {
        to_helper: vec![0],
        cross_g1: Vec::new(),
        g1_post: None,
        array: arr,
        index: c0,
        value: arr,
        done: lo.buf.pos(),
        exit_bci: 6,
        node_pc: Some(6),
        site_bci: 6,
        map: None,
        slow_map_bytes: Vec::new(),
        pending_shadow: Vec::new(),
        ensure_frame_block: false,
        lazy_spills: Vec::new(),
        cold_ref_reloads: Vec::new(),
        restore_zgc_announce: None,
        restore_r11: None,
        restore_g1_young_r11: None,
        rdx_spill_off: None,
        restore_gen_cursor_r9: None,
    });
    lo.block_cse_attach_r11_tail(super::block_cse::R11TailRef::Aastore(0));
    lo.cur_def = Some(st1);
    assert!(lo.emit_ir_whole_heap_card_mark_sib_deferred(view, 9, Some(16), &mut done, true));
    let emitted = &lo.buf.as_slice()[start_pos..];
    let mov_r11_count = emitted
        .windows(mov_biased.len())
        .filter(|w| *w == mov_biased.as_slice())
        .count();
    assert_eq!(
        mov_r11_count, 1,
        "second ArrayStore(Ref) after Guard + ArrayLoad(Ref) must reuse R11 biased base"
    );
    assert_eq!(
        lo.deferred_aastore_tails[0].restore_r11,
        Some(biased),
        "reusing R11 across DeferredAastoreTail must arm tail.restore_r11"
    );
}

#[test]
fn w10_fused_index_ands_and_dead_add_remat_handle_allocobj_and_aastore() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let i_param = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let obj_arr = g.add(
        Op::New {
            class_id: 1,
            num_fields: 1,
        },
        IrType::Ref,
        vec![ctrl, mem0],
        Some(1),
    );
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    g.trusted_static_array_lengths.push(((99, 0), 64));
    g.const_ref_meta.insert(
        0,
        crate::ir::ConstRefMeta {
            non_null: true,
            exact_class_id: Some(50),
            static_field: Some((99, 0)),
            ..Default::default()
        },
    );
    g.exact_array_components.insert(50, 1);
    let dst = g.add(
        Op::LoadStatic {
            class_id: 99,
            field_index: 0,
            type_tag: b'[',
            is_volatile: false,
        },
        IrType::Ref,
        vec![],
        None,
    );
    let add1 = g.add(Op::Add, IrType::Int, vec![i_param, c1], Some(2));
    let idx0 = g.add(Op::And, IrType::Int, vec![i_param, c63], Some(4));
    let idx1 = g.add(Op::And, IrType::Int, vec![add1, c63], Some(6));
    let st0 = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem0, dst, idx0, obj_arr],
        Some(8),
    );
    let st1 = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, st0, dst, idx1, obj_arr],
        Some(10),
    );
    g.push_safepoint(SafepointSnapshot::new(
        8,
        vec![i_param],
        vec![dst, idx0, obj_arr],
        vec![],
    ));
    let sp0 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(st0, sp0);
    g.push_safepoint(SafepointSnapshot::new(
        10,
        vec![i_param],
        vec![dst, idx1, obj_arr],
        vec![],
    ));
    let sp1 = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(st1, sp1);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.aastore_type_check = 1;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[add1 as usize] = 1;
    lo.use_count[idx0 as usize] = 1;
    lo.use_count[idx1 as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[i_param as usize] = Some(RBX);
    lo.gp_reg_of[dst as usize] = Some(R12);
    lo.gp_reg_of[obj_arr as usize] = Some(R13);
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];

    assert!(lo.node_id_cannot_deopt_here(st0, &g_leak.nodes[st0 as usize]));
    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[idx0 as usize], Some((i_param, 63)));
    assert_eq!(lo.fused_index_and[idx1 as usize], Some((add1, 63)));
    assert_eq!(lo.fused_index_add[add1 as usize], Some((i_param, 1)));

    assert!(
        lo.home_dropped[add1 as usize],
        "plan_fused_index_ands must drop home of fused Add(i, 1) feeding aastore"
    );
}

#[test]
fn w10_fused_index_reg_and_accepts_carried_rax_with_saved_gpr() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let h = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let sh = g.add(Op::UShr, IrType::Int, vec![h, c16], Some(2));
    let xor = g.add(Op::Xor, IrType::Int, vec![h, sh], Some(4));
    let cap_m1 = g.add(Op::Add, IrType::Int, vec![h, c16], Some(6));
    let idx = g.add(Op::And, IrType::Int, vec![xor, cap_m1], Some(8));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem0, arr, idx],
        Some(10),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ld], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[ld as usize];
    sched.blocks[blk].nodes = vec![h, c16, sh, cap_m1, xor, idx, ld];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, true, true);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[xor as usize] = 1;
    lo.use_count[idx as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[cap_m1 as usize] = Some(R13);
    lo.gp_reg_of[arr as usize] = Some(R12);
    lo.carry_of = vec![None; n];
    lo.carry_of[xor as usize] = Some((RAX, idx));
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_reg_and[idx as usize], Some((xor, cap_m1)));
    assert_eq!(lo.carry_of[xor as usize], Some((RAX, ld)));
    assert!(lo.home_dropped[idx as usize]);
}

#[test]
fn w10_fused_i2l_drops_non_byte_and_with_saved_gpr() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let raw = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let acc = g.add(Op::Param(1), IrType::Long, vec![], Some(0));
    let c64 = g.add(Op::Const(64), IrType::Int, vec![], Some(0));
    let and64 = g.add(Op::And, IrType::Int, vec![raw, c64], Some(2));
    let i2l = g.add(Op::I2L, IrType::Long, vec![and64], Some(4));
    let sum = g.add(Op::Add, IrType::Long, vec![acc, i2l], Some(6));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[sum as usize];
    sched.blocks[blk].nodes = vec![raw, acc, c64, and64, i2l, sum];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[and64 as usize] = 1;
    lo.use_count[i2l as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[raw as usize] = Some(R13);
    lo.gp_reg_of[acc as usize] = Some(R14);
    lo.gp_reg_owner[R13 as usize] = Some(raw);
    lo.gp_reg_owner[R14 as usize] = Some(acc);
    lo.gp_reg_live = vec![true; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_index_and = vec![None; n];
    lo.carry_of = vec![None; n];

    lo.plan_fused_i2l_adds();
    assert!(lo.fused_i2l[i2l as usize]);
    assert!(lo.fused_i2l_dropped_ands[and64 as usize]);
    assert_eq!(lo.fused_i2l_and_masks.get(&and64), Some(&(raw, 64)));

    let pos = lo.buf.pos();
    let slot = lo.alloc_slot(sum);
    assert!(lo.try_emit_fused_add_i2l(sum, slot));
    let bytes = &lo.buf.as_slice()[pos..];
    // Expect AND EAX, 64 (`83 E0 40`) and no MOVSXD (`48 63` / `4C 63`).
    assert!(
        bytes.windows(3).any(|w| w == [0x83, 0xE0, 0x40]),
        "fused masked I2L->Add must mask in EAX directly: {bytes:02x?}"
    );
    let _ = mem0;
}

#[test]
fn w11_fused_index_and_uses_int_remat_when_same_block_trap_names_idx() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let i = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let add = g.add(Op::Add, IrType::Int, vec![i, c1], Some(2));
    let idx = g.add(Op::And, IrType::Int, vec![add, c7], Some(4));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem0, arr, idx],
        Some(6),
    );
    let trap_ld = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem0, arr, c7],
        Some(8),
    );
    let sum = g.add(Op::Add, IrType::Int, vec![ld, trap_ld], Some(8));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(
        8,
        vec![arr, idx, add],
        vec![],
        vec![],
    ));
    g.nodes[trap_ld as usize].frame_snapshot = Some(0);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[ld as usize];
    sched.blocks[blk].nodes = vec![arr, i, c1, c7, add, idx, ld, trap_ld, sum];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, true, true);
    let _ = lo.alloc_slot(i);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.deopt_nameable = vec![false; n];
    lo.deopt_nameable[i as usize] = true;
    lo.deopt_named = vec![false; n];
    lo.deopt_named[idx as usize] = true;
    lo.deopt_named[add as usize] = true;
    lo.deopt_named_reachable = lo.deopt_named.clone();
    lo.use_count = vec![0; n];
    lo.use_count[add as usize] = 1;
    lo.use_count[idx as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[i as usize] = Some(R12);
    lo.gp_reg_live = vec![true; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.site_named[idx as usize] = true;
    lo.site_named[add as usize] = true;

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[idx as usize], Some((add, 7)));
    assert_eq!(lo.fused_index_add[add as usize], Some((i, 1)));
    assert!(!lo.site_named[idx as usize]);
    assert!(!lo.site_named[add as usize]);
    assert!(matches!(
        lo.frame_value_for(idx),
        crate::deopt::FrameValue::IntRemat(_)
    ));
}

#[test]
fn w11_fused_index_reg_and_admits_spilled_left_with_ls_managed_mask() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let h = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c16 = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let sh = g.add(Op::UShr, IrType::Int, vec![h, c16], Some(2));
    let xor = g.add(Op::Xor, IrType::Int, vec![h, sh], Some(4));
    let mask = g.add(Op::Add, IrType::Int, vec![h, c16], Some(6));
    let idx = g.add(Op::And, IrType::Int, vec![xor, mask], Some(8));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem0, arr, idx],
        Some(10),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ld], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[ld as usize];
    sched.blocks[blk].nodes = vec![h, c16, sh, mask, xor, idx, ld];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, true, true);
    let _ = lo.alloc_slot(xor);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[xor as usize] = 1;
    lo.use_count[idx as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.ls_managed = vec![false; n];
    lo.ls_managed[mask as usize] = true;
    lo.ls_origin.0.resize(n, None);
    lo.ls_origin.0[mask as usize] = Some(R13);
    lo.ls_block_start = vec![0; sched_leak.blocks.len()];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_reg_and[idx as usize], Some((xor, mask)));
    assert!(lo.home_dropped[idx as usize]);
}

#[test]
fn w12_remat_trap_only_index_and_ignores_trailing_iv_next_clobber() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let iv = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let c4 = g.add(Op::Const(4), IrType::Int, vec![], None);
    let add = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(2));
    let idx = g.add(Op::And, IrType::Int, vec![add, c7], Some(4));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, mem0, arr, idx],
        Some(6),
    );
    let g_cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![iv, c7], Some(8));
    let guard = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![ctrl, g_cmp], Some(10));
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, c4], Some(12));
    g.safepoints.push(SafepointSnapshot::new(10, vec![idx], Vec::new(), Vec::new()));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Int, vec![ctrl, ld], Some(14));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[ld as usize];
    sched.blocks[blk].nodes = vec![iv, c1, c7, c4, add, idx, ld, g_cmp, guard, iv_next];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan_val = plan_slots(g_leak, sched_leak, None);
    let n = g_leak.nodes.len();
    plan_val.node_color.resize(n, None);
    plan_val.node_color[iv as usize] = Some(1);
    plan_val.node_color[iv_next as usize] = Some(1);
    let plan = Box::leak(Box::new(plan_val));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, true, true);
    let _ = lo.alloc_slot(iv);
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named[idx as usize] = true;
    lo.deopt_named_reachable[idx as usize] = true;
    lo.use_count = vec![0; n];
    lo.use_count[add as usize] = 1;
    lo.use_count[idx as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[iv as usize] = Some(RBX);
    lo.gp_reg_of[iv_next as usize] = Some(RBX);
    lo.deopt_nameable = vec![false; n];
    lo.deopt_nameable[iv as usize] = true;
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[add as usize] = true;
    lo.site_named = vec![false; n];

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[idx as usize], Some((add, 7)));
    assert_eq!(lo.fused_index_add[add as usize], Some((iv, 1)));
}

#[test]
fn w12_checkcast_unbox_i2l_add_carries_in_rax_and_drops_home() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let acc = g.add(Op::Param(2), IrType::Long, vec![], Some(0));
    let cast = g.add(
        Op::CheckCast {
            name_ptr: 0x1000,
            name_len: 16,
        },
        IrType::Ref,
        vec![ctrl, obj, mem0],
        Some(4),
    );
    let unbox = g.add(
        Op::Unbox {
            op: UnboxOp::IntValue,
            class_id: 15,
        },
        IrType::Int,
        vec![ctrl, mem0, cast],
        Some(6),
    );
    let i2l = g.add(Op::I2L, IrType::Long, vec![unbox], Some(8));
    let add = g.add(Op::Add, IrType::Long, vec![i2l, acc], Some(10));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Long, vec![ctrl, add], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[unbox as usize];
    sched.blocks[blk].nodes = vec![obj, acc, cast, unbox, i2l, add];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    let n = g_leak.nodes.len();
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.use_count = vec![0; n];
    lo.use_count[unbox as usize] = 1;
    lo.use_count[i2l as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.ls_managed = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.poison_int_high_on = false;
    lo.elide_unnamed_homes_on = true;
    lo.reloc_emit_on = true;
    lo.checkcast = 0x2000;

    lo.opcost_plan_fused_i2l_and_drop_loads();
    assert!(lo.fused_i2l[i2l as usize]);
    assert!(lo.home_dropped[unbox as usize]);
    assert_eq!(lo.carry_of[unbox as usize], Some((RAX, add)));

    let unbox_slot = lo.alloc_slot(unbox);
    let before = lo.buf.pos();
    lo.lower_fused_box_collection_node(
        unbox,
        crate::ir_lower::opcost_box_collections::FusedBoxCollectionKind::CheckCastUnbox {
            cast_id: cast,
            obj,
            cid: 15,
            name_ptr: 0x1000,
            name_len: 16,
            result_forwarded: true,
            uop: UnboxOp::IntValue,
            compact_off: 8,
            legacy_off: 16,
            type_tag: b'I',
        },
    );
    let code = &lo.buf.as_slice()[before..];
    // Home store of `unbox_slot` must be elided; carry in RAX to `add` must be live.
    let home_store_disp = unbox_slot.to_le_bytes();
    assert!(
        !code.windows(4).any(|w| w == home_store_disp),
        "dropped CheckCastUnbox+I2L must not emit home store for slot {unbox_slot}"
    );
    assert_eq!(lo.live_carry.map(|(p, c, r, _)| (p, c, r)), Some((unbox, add, RAX)));
    lo.live_carry = None;
}

#[test]
fn w12_push_deferred_aastore_tail_preserves_block_cse() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let val = g.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let st = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem0, arr, c0, val],
        Some(4),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(8));

    let g_leak = Box::leak(Box::new(g));
    let sched_leak = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let blk = sched_leak.node_to_block[st as usize];
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.cur_lower_block = blk;
    lo.cur_def = Some(st);
    lo.sync_cur_node_meta(st);
    lo.reloc_emit_on = true;
    lo.buf.emit(&[0x48, 0x89, 0xC0]);
    lo.block_cse_set_biased_card_r11(0x1234_0000, None, None);

    let patch = lo.emit_jcc_rel32(0x85);
    let done = lo.buf.pos();
    lo.push_deferred_aastore_tail(vec![patch], Vec::new(), None, arr, c0, val, done);
    assert!(
        lo.block_cse_biased_card_r11_matches(0x1234_0000, None).is_some(),
        "push_deferred_aastore_tail must preserve biased_card_r11 across safepoint map rewind"
    );
}

#[test]
fn w12_block_cse_preserves_biased_card_r11_across_checked_ref_array_load() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem0, arr, c0],
        Some(4),
    );
    let st = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![ctrl, mem0, arr, c0, ld],
        Some(8),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ld], Some(12));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[st as usize];
    sched.blocks[blk].nodes = vec![arr, c0, ld, st];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, false, false);
    lo.cur_lower_block = blk;
    lo.cur_def = Some(c0);
    lo.buf.emit(&[0x48, 0x89, 0xC0]);
    lo.block_cse_set_biased_card_r11(0x1234_0000, None, None);

    // Advance across `ld` (checked ArrayLoad(Ref)) to `st`.
    lo.cur_def = Some(st);
    assert!(
        lo.block_cse_biased_card_r11_matches(0x1234_0000, None).is_some(),
        "biased_card_r11 must survive checked inline ArrayLoad(Ref)"
    );
}

#[test]
fn w12_plan_fused_index_ands_fuses_checked_array_load_with_remat() {
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let iv = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let add = g.add(Op::Add, IrType::Int, vec![iv, c1], Some(2));
    let idx = g.add(Op::And, IrType::Int, vec![add, c63], Some(4));
    let ld = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem0, arr, idx],
        Some(6),
    );
    g.safepoints.push(SafepointSnapshot::new(6, vec![idx], Vec::new(), Vec::new()));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl, ld], Some(10));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[ld as usize];
    sched.blocks[blk].nodes = vec![iv, c1, c63, add, idx, ld];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(ld, false, false);
    let _ = lo.alloc_slot(iv);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.deopt_named[idx as usize] = true;
    lo.deopt_named_reachable[idx as usize] = true;
    lo.use_count = vec![0; n];
    lo.use_count[add as usize] = 1;
    lo.use_count[idx as usize] = 1;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[iv as usize] = Some(RBX);
    lo.deopt_nameable = vec![false; n];
    lo.deopt_nameable[iv as usize] = true;
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[add as usize] = true;
    lo.site_named = vec![false; n];

    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[idx as usize], Some((add, 63)));
    assert_eq!(lo.fused_index_add[add as usize], Some((iv, 1)));
    assert!(matches!(
        lo.frame_value_for(idx),
        crate::deopt::FrameValue::IntRemat(_)
    ));
}

#[test]
fn w13_putref_unrolled_4x_carries_array_load_in_rdx() {
    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let ps = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let objs = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let off_ref = g.add(Op::Const(0), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(0, vec![ps, objs, n, zero], vec![], vec![]));
    let header = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero, NO_NODE], Some(10));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, mem0, NO_NODE], Some(10));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(12));
    let iff = g.add(Op::If, IrType::Control, vec![header, cmp], Some(12));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let idx1 = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(17));
    let ps_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, ps, idx1],
        Some(20),
    );
    let idx2 = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(23));
    let o_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, objs, idx2],
        Some(26),
    );
    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![body, mem_phi, ps_elem, off_ref, o_elem],
        Some(27),
    );
    g.field_decl_class.insert(store, 77);
    g.field_rows.insert(store, (16, true, b'L'));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(30));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(mem_phi, 2, store);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(54));

    g.push_safepoint(SafepointSnapshot::new(10, vec![ps, objs, n, i_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(20, vec![ps, objs, n, i_phi], vec![ps, idx1], vec![]));
    g.push_safepoint(SafepointSnapshot::new(26, vec![ps, objs, n, i_phi], vec![ps_elem, objs, idx2], vec![]));
    g.push_safepoint(SafepointSnapshot::new(27, vec![ps, objs, n, i_phi], vec![ps_elem, o_elem], vec![]));

    let despec = crate::deopt::DespecRegistry::new();
    crate::ir_optimize::optimize_with(
        &mut g,
        crate::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.putRef:(I)J",
            osr_route: false,
        },
    );
    g.loop_carried_regs = ir_loop_carried_regs_enabled();
    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static _ = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan_leak: &'static _ = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let g = g_leak;
    let sched = sched_leak;
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 32768);
    lo.proven_fields_on = true;
    lo.ref_store_gates = Some((0x1000_0000, 0x1000_0008, 0x1000_0010));
    #[repr(C, align(4096))]
    struct FakeHullView([usize; 32]);
    let hull_view = Box::leak(Box::new(FakeHullView([0; 32])));
    hull_view.0[0] = 0x5745_4956_4452_4143;
    hull_view.0[32 / 8] = 8;
    lo.ir_card_view = Some(((hull_view as *const FakeHullView) as usize, true));
    lo.prepare_fusion_tables();
    lo.opcost_set_compact_latch_for_test(77, sched.blocks.len());

    // Check every ArrayLoad(Ref) feeding Store(Ref).inputs[4]
    let mut carried = 0usize;
    let mut refused = Vec::new();
    for blk in &sched.blocks {
        lo.cur_lower_block = blk.id;
        for (off, &nid) in blk.nodes.iter().enumerate() {
            let nd = &g.nodes[nid as usize];
            if nd.op == Op::ArrayLoad(MemKind::Ref) {
                let is_val_load = g.nodes.iter().any(|un| {
                    un.op == Op::Store(MemKind::Ref) && un.input_opt(4) == Some(nid)
                });
                if is_val_load {
                    let next_node = blk.nodes[off + 1..]
                        .iter()
                        .copied()
                        .find(|&m| !lo.opcost_node_emits_nothing_at_def(m));
                    lo.cur_def = Some(nid);
                    lo.cur_next_node = next_node;
                    if lo.can_carry_ref_array_load_in_rdx(nid) {
                        carried += 1;
                    } else {
                        refused.push((
                            nid,
                            next_node,
                            lo.deopt_named.get(nid as usize).copied(),
                            lo.use_count.get(nid as usize).copied(),
                            lo.resident_gpr(nid),
                            lo.carry_names(nid),
                            lo.opcost_compact_latch_proven_here(lo.field_proof_block(), next_node),
                        ));
                    }
                }
            }
        }
    }
    lo.opcost_reset_compile_guards();
    assert!(carried >= 4, "expected >= 4 ArrayLoad(Ref) carried in RDX, got carried={carried} refused={refused:?}");
}

#[test]
fn w14_putref_single_use_array_load_base_gets_lazy_ref_home() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let ps = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let objs = g.add(Op::Param(2), IrType::Ref, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let mask7 = g.add(Op::Const(7), IrType::Int, vec![], None);
    let off_ref = g.add(Op::Const(16), IrType::Long, vec![], None);

    let header = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![header, zero], None);
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![header, m0], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(11));
    let if_h = g.add(Op::If, IrType::Control, vec![header, cmp], Some(11));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_h], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_h], None);

    let idx1 = g.add(Op::And, IrType::Int, vec![i_phi, mask63], Some(17));
    let ps_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, ps, idx1],
        Some(20),
    );
    let idx2 = g.add(Op::And, IrType::Int, vec![i_phi, mask7], Some(23));
    let o_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![body, mem_phi, objs, idx2],
        Some(26),
    );
    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![body, mem_phi, ps_elem, off_ref, o_elem],
        Some(27),
    );
    g.field_decl_class.insert(store, 77);
    g.field_rows.insert(store, (16, true, b'L'));
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(30));
    g.set_input(header, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(mem_phi, 2, store);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(54));

    g.push_safepoint(SafepointSnapshot::new(10, vec![ps, objs, n, i_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(20, vec![ps, objs, n, i_phi], vec![ps, idx1], vec![]));
    g.push_safepoint(SafepointSnapshot::new(26, vec![ps, objs, n, i_phi], vec![ps_elem, objs, idx2], vec![]));
    g.push_safepoint(SafepointSnapshot::new(27, vec![ps, objs, n, i_phi], vec![ps_elem, o_elem], vec![]));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static _ = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan_leak: &'static _ = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let nn = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.ref_residency_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.proven_fields_on = true;
    lo.deopt_regs_base = 64;
    lo.deopt_regs_bytes = 128;
    lo.putfield_object = 0x1000;
    lo.ref_store_gates = Some((0x1000_0000, 0x1000_0008, 0x1000_0010));
    lo.compact_fields.insert((27, true), (16, true, b'L'));
    lo.home_dropped = vec![false; nn];
    lo.ls_managed = vec![false; nn];
    lo.phi_coalesced_src = vec![false; nn];
    lo.deopt_named_reachable = vec![true; nn];
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[ps_elem as usize] = Some(IR_LOWER_LS_GPRS[0]);

    lo.plan_lazy_ref_homes();
    assert!(
        lo.lazy_ref_home.get(ps_elem as usize).copied().unwrap_or(false),
        "single-use ps_elem feeding Store(Ref).base must get lazy ref home"
    );
    assert!(
        lo.lazy_new_ref_sites
            .get(&store)
            .is_some_and(|vs| vs.contains(&ps_elem)),
        "Store(Ref) must own ps_elem in lazy_new_ref_sites"
    );
}

#[test]
fn satb_pre_zero_checked_persists_across_card_r11_and_array_load_until_call() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let st0 = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c0, mem0, arr, idx, arr], Some(1));
    let elem = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c0, st0, arr, idx], Some(2));
    let st1 = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c0, st0, arr, idx, elem], Some(3));
    let call = g.add(Op::Call { info_ptr: 0 }, IrType::Memory, vec![c0, st1], Some(4));
    let st2 = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![c0, call, arr, idx, elem], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, st2], Some(6));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, idx, st0, elem, st1, call, st2];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 4096);
    lo.cur_lower_block = 0;

    lo.cur_def = Some(st0);
    lo.block_cse_set_satb_pre_zero_checked(true);
    lo.block_cse_set_biased_card_r11(0x1234, None, None);

    lo.cur_def = Some(st1);
    assert!(lo.block_cse_satb_pre_zero_checked());

    lo.cur_def = Some(st2);
    assert!(!lo.block_cse_satb_pre_zero_checked());
}

#[test]
fn putfield_ref_direct_rax_mirror_via_allocated_whole_heap_putfield() {
    #[repr(align(16))]
    struct N1aHullView([usize; 32]);

    let make_hull_view = |hull_lo: usize, cards: &mut [u8], summary: &mut [u8]| -> Box<N1aHullView> {
        let mut view = Box::new(N1aHullView([0; 32]));
        view.0[0] = 0x5745_4956_4452_4143; // CARD_VIEW_MAGIC
        view.0[32 / 8] = 8 | 2; // CARD_VIEW_FLAG_WHOLE_HEAP | CARD_VIEW_FLAG_SUMMARY
        view.0[152 / 8] = hull_lo; // CARD_VIEW_HULL_LO
        view.0[160 / 8] = cards.len() << cratonvm_types::CARD_SHIFT; // CARD_VIEW_HULL_LEN
        view.0[168 / 8] = (cards.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_BUF_NEG
        view.0[176 / 8] = (summary.as_mut_ptr() as usize).wrapping_neg(); // CARD_VIEW_HULL_SUMMARY_NEG
        view
    };

    let mut g = Graph::empty(0);
    let st = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c = g.add(Op::Proj(0), IrType::Control, vec![st], Some(0));
    let m = g.add(Op::Proj(1), IrType::Memory, vec![st], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![st], Some(0));
    let base = g.add(Op::Param(1), IrType::Ref, vec![st], Some(0));
    let other_live = g.add(Op::Param(2), IrType::Int, vec![st], Some(0));
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let fidx = g.add(Op::Const(2), IrType::Int, vec![], None);
    let val = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c, m, arr, idx],
        Some(12),
    );
    let put = g.add(
        Op::Store(MemKind::Ref),
        IrType::Void,
        vec![c, m, base, fidx, val],
        Some(16),
    );
    let use_other = g.add(Op::Add, IrType::Int, vec![other_live, idx], Some(20));
    g.entry = st;
    g.exit = g.add(Op::Return, IrType::Int, vec![c, use_other], Some(24));
    g.field_decl_class.insert(put, 1);

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, base, other_live, idx, fidx, val, put, use_other];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.publish_reload_elide_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.ref_residency_on = true;
    lo.operand_in_place_on = true;
    lo.proven_fields_on = true;
    lo.layout_guard_deopt_on = true;
    lo.zgc_fused_gate = None;

    let mut satb_gate: u8 = 0;
    let pre_addr = (&raw mut satb_gate) as usize;
    let mut cards = vec![0u8; 64];
    let mut summary = vec![0u8; 4];
    let view = make_hull_view(0x1000_0000usize, &mut cards, &mut summary);
    let view_addr = (&*view as *const N1aHullView) as usize;
    lo.ref_store_gates = Some((pre_addr, 0, 0));
    lo.ir_card_view = Some((view_addr, false));
    lo.ref_store_post_skip_mask = Some(cratonvm_types::GC_FLAG_OLD_GEN);
    lo.compact_fields.insert((16, true), (16, true, b'L'));
    lo.deopt_regs_base = 8;
    lo.deopt_regs_bytes = 128;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.publish_reload_elided = vec![false; n];
    lo.publish_reload_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.tail_carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[base as usize] = Some(14); // R14
    lo.gp_reg_of[other_live as usize] = Some(R8);
    lo.gp_reg_live[base as usize] = true;
    lo.gp_reg_owner[14] = Some(base);
    lo.gp_reg_live[other_live as usize] = true;
    lo.gp_reg_owner[R8 as usize] = Some(other_live);
    let _ = lo.alloc_slot(base);
    let _ = lo.alloc_slot(other_live);
    let val_slot = lo.alloc_slot(val);

    lo.cur_lower_block = 0;
    lo.cur_def = Some(put);
    lo.check_elision.force_elide_for_test(put, true, false);
    lo.opcost_set_compact_latch_for_test(1, 1);
    lo.block_cse_mark_layout_epoch_checked();
    let start_pos = lo.buf.pos();
    lo.rax_home_mirror_node = Some(val);
    lo.rax_home_mirror = Some((RAX, val_slot, start_pos, start_pos));

    lo.lower_data_node_tracked(put);
    let hot_bytes = lo.buf.as_slice()[start_pos..lo.buf.pos()].to_vec();
    assert!(
        hot_bytes
            .windows(7)
            .any(|w| w == [0x49, 0x89, 0x86, 0x10, 0x00, 0x00, 0x00])
            || hot_bytes.windows(4).any(|w| w == [0x49, 0x89, 0x46, 0x10]),
        "expected direct `mov [r14 + 0x10], rax` in hot path: {hot_bytes:02x?}"
    );
    assert!(
        !hot_bytes
            .windows(3)
            .any(|w| w == [0x48, 0x89, 0xC2] || w == [0x4C, 0x89, 0xF0]),
        "must not emit `mov rdx, rax` or `mov rax, r14`: {hot_bytes:02x?}"
    );
    assert_eq!(lo.publish_reload_elides, vec![(start_pos, val)]);
    assert_eq!(lo.deferred_card_tails.len(), 1);
    assert_eq!(lo.deferred_card_tails[0].null_check_reg, RAX);
    assert!(lo.deferred_card_tails[0].preserve_r8);

    let tail_start = lo.buf.pos();
    lo.emit_deferred_card_tails();
    let tail_bytes = &lo.buf.as_slice()[tail_start..];
    assert!(
        tail_bytes.windows(3).any(|w| w == [0x48, 0x85, 0xC0]),
        "deferred card tail must test RAX directly: {tail_bytes:02x?}"
    );
    assert!(
        tail_bytes.windows(2).any(|w| w == [0x41, 0x50])
            && tail_bytes.windows(2).any(|w| w == [0x41, 0x58]),
        "summary clean-card tail must push/pop live R8: {tail_bytes:02x?}"
    );
    lo.verify_publish_reload_elides();
    assert!(lo.take_latched_bailout().is_none());
    drop(view);
}

#[test]
fn plan_single_use_caller_saved_ref_homes_prefers_r8_and_avoids_r9_on_aastore() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let dst_arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let src_arr = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let idx = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, src_arr, idx],
        Some(4),
    );
    let astore = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![c0, m0, dst_arr, idx, elem],
        Some(8),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, astore], Some(10));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![dst_arr, src_arr, idx, elem, astore];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak: &'static Schedule = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan));

    let make_lo = |r8_busy: bool| {
        let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
        let n = g_leak.nodes.len();
        lo.mir_mode = MirMode::Off;
        lo.reg_alloc_on = true;
        lo.ls_caller_saved_on = true;
        lo.publish_at_def_on = true;
        lo.elide_unnamed_homes_on = true;
        lo.phi_copy_regs_on = true;
        lo.ref_residency_on = true;
        lo.aastore = 0x1000;
        lo.aastore_type_check = 0;
        lo.ref_store_gates = Some((0x4000, 0x4008, 0));
        lo.g1_barrier_addr = 0x3000;
        lo.deopt_named_reachable = vec![false; n];
        lo.home_dropped = vec![false; n];
        lo.ls_managed = vec![false; n];
        lo.phi_coalesced_src = vec![false; n];
        lo.gp_reg_of = vec![None; n];
        lo.gp_reg_of[dst_arr as usize] = Some(12);
        lo.gp_reg_of[src_arr as usize] = Some(13);
        lo.gp_reg_of[idx as usize] = Some(if r8_busy { 8 } else { 3 });
        lo.plan_lazy_ref_homes();
        lo
    };

    let mut lo_r8 = make_lo(false);
    assert_eq!(lo_r8.gp_reg_of[elem as usize], Some(8));
    assert!(lo_r8.is_cold_spill_only(elem));
    assert!(lo_r8
        .lazy_new_ref_sites
        .get(&astore)
        .is_some_and(|v| v.contains(&elem)));
    lo_r8.opcost_reset_compile_guards();

    let mut lo_busy = make_lo(true);
    assert_eq!(lo_busy.gp_reg_of[elem as usize], None);
    lo_busy.opcost_reset_compile_guards();
}

#[test]
fn array_load_ref_with_deferred_rcx_publishes_assigned_r8_not_rdx() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let h = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let mask = g.add(Op::Const(7), IrType::Int, vec![], None);
    let idx = g.add(Op::And, IrType::Int, vec![h, mask], Some(2));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, arr, idx],
        Some(4),
    );
    let dummy_obj = g.add(Op::Param(2), IrType::Ref, vec![start], Some(0));
    let off = g.add(Op::Const(16), IrType::Int, vec![], None);
    let put = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, m0, dummy_obj, off, elem],
        Some(8),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, put], Some(10));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ref_residency_on = true;
    lo.proven_fields_on = true;
    lo.throw_aioobe = 0x1000;
    lo.ref_store_gates = Some((0x4000, 0x4008, 0x4010));
    lo.home_dropped = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_of[idx as usize] = Some((RCX, elem));
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[arr as usize] = Some(12);
    lo.gp_reg_live[arr as usize] = true;
    lo.gp_reg_owner[12] = Some(arr);
    lo.gp_reg_of[elem as usize] = Some(R8);
    lo.cold_spill_nodes.insert(elem);
    lo.use_count = vec![1; n];
    let _ = lo.alloc_slot(arr);
    let _ = lo.alloc_slot(elem);
    lo.check_elision.force_elide_for_test(elem, true, true);
    lo.deferred_rcx = Some((idx, elem, 1));
    lo.cur_def = Some(elem);
    lo.cur_next_node = Some(put);

    assert!(
        !lo.can_carry_ref_array_load_in_rdx(elem),
        "assigned R8 / cold_spill_only ArrayLoad(Ref) must not carry in RDX"
    );
    lo.lower_data_node(elem);
    assert!(lo.gp_reg_live[elem as usize], "elem must be live in R8 after lowering");
    assert_eq!(lo.gp_reg_owner[R8 as usize], Some(elem));
    assert_eq!(lo.pending_putfield_rdx, None);
    assert_eq!(lo.pending_rdx_unspilled, None);
    assert_eq!(lo.ref_def_home_stores, 0, "cold_spill_only elem must not count ref_def_home_stores");
    lo.opcost_reset_compile_guards();
}

#[test]
fn lower_block_preserves_r8_r9_across_inline_ref_array_load() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let key = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, arr, idx],
        Some(4),
    );
    let eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![elem, key], Some(8));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Int, vec![c0, eq], Some(10));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, key, idx, elem, eq];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak: &'static Schedule = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.proven_fields_on = true;
    lo.throw_aioobe = 0x1000;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_dropped[elem as usize] = true;
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[arr as usize] = Some(12);
    lo.gp_reg_live[arr as usize] = true;
    lo.gp_reg_owner[12] = Some(arr);
    lo.gp_reg_of[key as usize] = Some(R9);
    lo.gp_reg_live[key as usize] = true;
    lo.gp_reg_owner[R9 as usize] = Some(key);
    lo.gp_reg_of[elem as usize] = Some(R8);
    lo.gp_reg_of[eq as usize] = Some(13);
    lo.use_count = vec![1; n];
    let _ = lo.alloc_slot(arr);
    let _ = lo.alloc_slot(key);
    let _ = lo.alloc_slot(elem);
    let _ = lo.alloc_slot(eq);
    lo.check_elision.force_elide_for_test(elem, true, true);

    lo.lower_block(0);
    assert!(lo.take_latched_bailout().is_none());
    assert!(
        lo.gp_reg_reads >= 2
            && lo.gp_home_reloads_ref == 0
            && lo.gp_home_reloads_assigned == 0,
        "expected elem (R8) and key (R9) to stay live across inline ArrayLoad(Ref): reads={} reloads={} ref={} assigned={}",
        lo.gp_reg_reads,
        lo.gp_home_reloads,
        lo.gp_home_reloads_ref,
        lo.gp_home_reloads_assigned
    );
    lo.opcost_reset_compile_guards();
}

#[test]
fn plan_lazy_ref_homes_routes_putfield_base_to_cold_spill_when_elide_on() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let ps = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let val = g.add(Op::Param(1), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let off_ref = g.add(Op::Const(16), IrType::Long, vec![], None);
    let ps_elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, ps, idx],
        Some(20),
    );
    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, m0, ps_elem, off_ref, val],
        Some(27),
    );
    g.field_decl_class.insert(store, 77);
    g.field_rows.insert(store, (16, true, b'L'));
    g.exit = g.add(Op::Return, IrType::Void, vec![c0, store], Some(30));

    g.push_safepoint(SafepointSnapshot::new(20, vec![ps, val], vec![ps, idx], vec![]));
    g.push_safepoint(SafepointSnapshot::new(27, vec![ps, val], vec![ps_elem, val], vec![]));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static _ = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan_leak: &'static _ = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let nn = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.elide_unnamed_homes_on = true;
    lo.ref_residency_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.proven_fields_on = true;
    lo.deopt_regs_base = 64;
    lo.deopt_regs_bytes = 128;
    lo.putfield_object = 0x1000;
    lo.ref_store_gates = Some((0x1000_0000, 0x1000_0008, 0x1000_0010));
    lo.compact_fields.insert((27, true), (16, true, b'L'));
    lo.home_dropped = vec![false; nn];
    lo.ls_managed = vec![false; nn];
    lo.phi_coalesced_src = vec![false; nn];
    lo.deopt_named_reachable = vec![true; nn];
    lo.gp_reg_of = vec![None; nn];
    lo.gp_reg_of[ps_elem as usize] = Some(IR_LOWER_LS_GPRS[0]);
    let _ = lo.alloc_slot(ps_elem);

    lo.plan_lazy_ref_homes();
    assert!(
        lo.is_cold_spill_only(ps_elem),
        "with elide_unnamed_homes_on=true, putfield base ps_elem must route to cold_spill_nodes"
    );
    assert!(
        !lo.home_dropped[ps_elem as usize],
        "cold_spill_nodes putfield base must keep home_dropped == false so helper/cold pads have a frame slot"
    );
    assert!(
        lo.lazy_ref_sites
            .get(&store)
            .is_some_and(|vs| vs.contains(&ps_elem)),
        "Store(Ref) must hook ps_elem in lazy_ref_sites"
    );
    lo.opcost_reset_compile_guards();
}

#[test]
fn drop_caller_saved_safe_homes_promotes_trap_free_ref_aload_for_exact_class_and_skips_putfield() {
    if cratonvm_types::narrow_oops_enabled()
        || crate::x64::zgc_ref_element_load_calls_helper()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let base = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let idx = g.add(Op::Const(0), IrType::Int, vec![], None);
    let elem_ok = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, arr, idx],
        Some(4),
    );
    let exact = g.add(
        Op::ExactClassIs { class_id: 25 },
        IrType::Int,
        vec![elem_ok],
        Some(8),
    );
    let elem_put = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![c0, m0, arr, idx],
        Some(12),
    );
    let put = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![c0, m0, base, idx, elem_put],
        Some(16),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Int, vec![c0, exact, put], Some(20));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![arr, base, idx, elem_ok, exact, elem_put, put];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak: &'static Schedule = Box::leak(Box::new(sched));
    let mut plan = plan_slots(g_leak, sched_leak, None);
    for &nid in &sched_leak.blocks[0].nodes {
        if plan.node_color[nid as usize].is_none() {
            plan.node_color[nid as usize] = Some(10 + nid);
        }
    }
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.ref_residency_on = true;
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.fused_cmp = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[arr as usize] = Some(12);
    lo.gp_reg_of[base as usize] = Some(13);

    super::w6_residency_helpers::drop_caller_saved_safe_homes(&mut lo);
    assert_eq!(lo.gp_reg_of[elem_ok as usize], Some(R8));
    assert!(lo.home_dropped[elem_ok as usize]);
    assert_eq!(lo.gp_reg_of[elem_put as usize], None);
    assert!(!lo.home_dropped[elem_put as usize]);
    lo.opcost_reset_compile_guards();
}

#[test]
fn integer_result_gpr_allows_unrelated_deferred_rcx_and_blocks_target_consumer() {
    let mut g = Graph::empty(0);
    let st = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![st], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![st], Some(0));
    let p0 = g.add(Op::Param(0), IrType::Int, vec![st], Some(0));
    let p1 = g.add(Op::Param(1), IrType::Int, vec![st], Some(0));
    let f1 = g.add(Op::Add, IrType::Int, vec![p0, p1], Some(2));
    let f2 = g.add(Op::Add, IrType::Int, vec![p0, p1], Some(4));
    let other_cons = g.add(Op::Add, IrType::Int, vec![f1, p1], Some(6));
    g.entry = st;
    g.exit = g.add(Op::Return, IrType::Int, vec![c0, m0, other_cons], Some(8));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 4096);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.publish_at_def_on = true;
    lo.ls_managed = vec![false; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[f1 as usize] = Some(12);
    lo.gp_reg_of[f2 as usize] = Some(13);
    let slot1 = lo.alloc_slot(f1);
    let slot2 = lo.alloc_slot(f2);
    lo.deferred_rcx = Some((p0, other_cons, 1));

    lo.cur_def = Some(f1);
    assert_eq!(lo.integer_result_gpr(IrType::Int, slot1), Some(12));
    lo.cur_def = Some(other_cons);
    lo.gp_reg_of[other_cons as usize] = Some(14);
    let slot_cons = lo.alloc_slot(other_cons);
    assert_eq!(lo.integer_result_gpr(IrType::Int, slot_cons), None);
    let _ = slot2;
    lo.opcost_reset_compile_guards();
}

#[test]
fn spread_and_hash_bucket_index_fuses_into_four_insns_and_cold_arg() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let tbl = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let h = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let mask = g.add(Op::Param(2), IrType::Int, vec![], Some(0));
    let s16 = g.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let ushr = g.add(Op::UShr, IrType::Int, vec![h, s16], Some(4));
    let xor = g.add(Op::Xor, IrType::Int, vec![h, ushr], Some(8));
    let and = g.add(Op::And, IrType::Int, vec![xor, mask], Some(12));
    let load = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, tbl, and],
        Some(16),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(20));

    let g_leak = Box::leak(Box::new(g));
    let mut sched = crate::ir_schedule::schedule(g_leak);
    sched.blocks[0].nodes = vec![tbl, h, mask, s16, ushr, xor, and, load];
    for &nid in &sched.blocks[0].nodes {
        sched.node_to_block[nid as usize] = 0;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let plan_leak = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));

    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 16384);
    let n = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reg_alloc_on = true;
    lo.ls_caller_saved_on = true;
    lo.publish_at_def_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.use_count = vec![1; n];
    lo.use_count[h as usize] = 2;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[tbl as usize] = Some(13); // R13
    lo.gp_reg_of[h as usize] = Some(9); // R9
    lo.gp_reg_of[mask as usize] = Some(12); // R12
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_live[h as usize] = true;
    lo.gp_reg_live[mask as usize] = true;
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];

    assert!(super::opcost_barrier_fast::opcost_fused_index_refused(g_leak, sched_leak, and as usize, 1));
    lo.plan_fused_index_ands();
    assert_eq!(lo.fused_index_and[and as usize], Some((xor, mask)));
    assert_eq!(lo.fused_index_add[xor as usize], Some((h, 16)));
    assert_eq!(lo.fused_index_add[ushr as usize], Some((h, 16)));
    assert!(lo.home_dropped[and as usize]);
    assert!(lo.home_dropped[xor as usize]);
    assert!(lo.opcost_node_emits_nothing_at_def(ushr));
    assert!(lo.opcost_node_emits_nothing_at_def(xor));

    let emit_start = lo.buf.pos();
    lo.gp_load_index_rcx(and);
    let bytes = &lo.buf.as_slice()[emit_start..];
    assert_eq!(
        bytes,
        &[
            0x44, 0x89, 0xC9, // mov ecx, r9d
            0xC1, 0xE9, 0x10, // shr ecx, 16
            0x44, 0x31, 0xC9, // xor ecx, r9d
            0x44, 0x21, 0xE1, // and ecx, r12d
        ]
    );
    assert_eq!(lo.index_zx_at, Some(lo.buf.pos()));

    let _ = lo.alloc_slot(h);
    let _ = lo.alloc_slot(mask);
    let cold_start = lo.buf.pos();
    lo.load_remat_int_or_fused_index(CALL_ARG_REGS[2], and);
    assert!(lo.buf.pos() > cold_start);
    assert!(lo.take_latched_bailout().is_none());
    lo.opcost_reset_compile_guards();
}

#[test]
fn opcost_zgc_newarray_split_leaves_an_oversized_const_length_to_the_stub_arm() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    // `new int[16384]` (`CompressLZF.HASH_SIZE`): exceeds `IR_INLINE_ARRAY_TLAB_MAX_ALLOC`
    // (`max_len == 8188`), so `const_size` is `None` and the fast path loads
    // `[RBP - length_off]` into `ECX` for the `CMP ECX, max_len; JA .slow` guard.
    let len = g.add(Op::Const(16384), IrType::Int, vec![], Some(0));
    let arr = g.add(
        Op::NewArray {
            element_type: 10, // T_INT
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl0, mem0, len],
        Some(3),
    );
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Ref, vec![ctrl0, mem0, arr], Some(6));

    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static _ = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan_leak: &'static _ = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 8192);
    let nn = g_leak.nodes.len();
    lo.mir_mode = MirMode::Off;
    lo.reloc_emit_on = true;
    lo.frame_block = vec![-8];
    lo.frame_block_shared = true;
    lo.shadow_thread_slot_off = 8;
    lo.tlab_cursor_off = 16;
    lo.tlab_end_off = 24;
    lo.context_slot_off = 32;
    lo.phi_copy_scratch_slot_off = 48;
    lo.newarray = 0x1000;
    lo.zgc_note_tlab_object = 0x2000;
    lo.zgc_fused_gate = None;
    lo.pending_shadow.clear();
    lo.home_dropped = vec![false; nn];
    lo.home_dropped[len as usize] = true;

    // A constant length past `max_len` always takes `.slow`, so the split
    // leaves the site to the stub-only arm: no fast-path CMP can read an
    // unstaged length (and allocate int[0]).
    assert!(
        !lo.try_lower_zgc_newarray_split_with_reg(arr, len, 10, 0, true),
        "an oversized const length belongs to the stub-only arm"
    );
    assert!(lo.deferred_zgc_alloc_tails.is_empty());
}

#[test]
fn w4_tail_carry_ref_load_to_guard_cmp_and_rax_index_and_drop_chain_unbox() {
    let mut g = Graph::empty(32);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let key = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let mask = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let h = g.add(Op::Param(3), IrType::Int, vec![start], Some(0));
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let xor = g.add(Op::Xor, IrType::Int, vec![h, c1], Some(4));
    let idx = g.add(Op::And, IrType::Int, vec![xor, mask], Some(5));
    let node_ref = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![c0, m0, arr, idx], Some(6));
    let exact_cls = g.add(Op::ExactClassIs { class_id: 38 }, IrType::Int, vec![node_ref], Some(7));
    let guard_cls = g.add(Op::Guard { bci: 7 }, IrType::Control, vec![c0, exact_cls], Some(7));
    let off_key = g.add(Op::Const(0), IrType::Int, vec![], None);
    let nk = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![guard_cls, m0, node_ref, off_key], Some(8));
    let cmp_key = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![nk, key], Some(9));
    let guard_key = g.add(Op::Guard { bci: 9 }, IrType::Control, vec![guard_cls, cmp_key], Some(9));
    let c5 = g.add(Op::Const(5), IrType::Int, vec![], None);
    let s1 = g.add(Op::Add, IrType::Int, vec![h, c5], Some(10));
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 15,
        },
        IrType::Int,
        vec![guard_key, m0, nk],
        Some(12),
    );
    let header = g.add(Op::Merge, IrType::Control, vec![guard_key, NO_NODE], Some(10));
    g.set_input(header, 1, header);
    g.exit = g.add(Op::Return, IrType::Int, vec![header, unbox], Some(14));
    g.safepoints.push(SafepointSnapshot::new(12, vec![s1], Vec::new(), Vec::new()));
    g.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());

    let g_leak = Box::leak(Box::new(g));
    let mut sched = ir_schedule::schedule(g_leak);
    let blk = sched.node_to_block[nk as usize];
    sched.blocks[blk].nodes = vec![arr, key, mask, h, xor, idx, node_ref, exact_cls, guard_cls, nk, cmp_key, guard_key, s1, unbox];
    for &nid in &sched.blocks[blk].nodes {
        sched.node_to_block[nid as usize] = blk;
    }
    let sched_leak = Box::leak(Box::new(sched));
    let mut plan_val = plan_slots(g_leak, sched_leak, None);
    let n = g_leak.nodes.len();
    plan_val.node_color.resize(n, None);
    let plan = Box::leak(Box::new(plan_val));
    let mut lo = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo.mir_mode = MirMode::Off;
    lo.ref_residency_on = true;
    lo.elide_unnamed_homes_on = true;
    lo.publish_at_def_on = true;
    lo.phi_copy_regs_on = true;
    lo.reg_alloc_on = true;
    lo.deopt_regs_base = 64;
    lo.deopt_regs_bytes = 128;
    lo.deopt_named = vec![false; n];
    lo.deopt_named_reachable = vec![false; n];
    lo.elide_reach = vec![false; n];
    lo.elide_held = vec![false; n];
    lo.elide_excluded = vec![false; n];
    lo.use_count = vec![1; n];
    lo.use_count[arr as usize] = 2;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[arr as usize] = Some(R12);
    lo.gp_reg_of[mask as usize] = Some(R13);
    lo.gp_reg_of[s1 as usize] = Some(IR_LOWER_LS_GPRS[3]);
    lo.ls_managed = vec![false; n];
    lo.phi_coalesced_src = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.site_named = vec![false; n];
    lo.test_and_remat = vec![false; n];
    lo.fused_test_and = vec![false; n];
    lo.fused_i2l = vec![false; n];
    lo.fused_i2l_dropped_ands = vec![false; n];
    lo.fused_cmp = vec![false; n];
    lo.fused_cmp[cmp_key as usize] = true;
    lo.carry_of = vec![None; n];
    lo.carry_deferred = vec![false; n];
    lo.tail_carry_of = vec![None; n];
    lo.test_guard_cond = vec![None; n];
    lo.fused_index_and = vec![None; n];
    lo.fused_index_add = vec![None; n];
    lo.fused_index_reg_and = vec![None; n];
    lo.fused_index_reg_and[idx as usize] = Some((xor, mask));
    lo.carry_of[xor as usize] = Some((RAX, idx));

    let _ = lo.alloc_slot(key);
    let _ = lo.alloc_slot(s1);
    lo.compact_fields.insert((8, true), (8, true, b'L'));
    lo.plan_tail_carries();
    assert_eq!(lo.tail_carry_of[nk as usize], Some(guard_key));

    lo.cur_def = Some(node_ref);
    lo.live_carry = Some((xor, node_ref, RAX, lo.buf.pos()));
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_live[arr as usize] = true;
    lo.gp_reg_live[mask as usize] = true;
    lo.check_elision = crate::ir_check_elim::analyze(g_leak, sched_leak);
    lo.check_elision.force_elide_for_test(node_ref, true, true);
    let before = lo.buf.pos();
    let pair = lo.try_bind_rax_fused_reg_and_index(node_ref, &g_leak.nodes[node_ref as usize], 6, true, Some(R12));
    assert_eq!(pair, Some((R12, RAX)));
    assert_eq!(
        &lo.buf.as_slice()[before..lo.buf.pos()],
        &[0x44, 0x21, 0xE8],
        "expected single `and eax, r13d` without mov ecx, eax"
    );

    let mut lo2 = super::tests::lowerer_over(g_leak, sched_leak, plan, 16384);
    lo2.mir_mode = MirMode::Off;
    lo2.reg_alloc_on = true;
    lo2.elide_unnamed_homes_on = true;
    lo2.proven_fields_on = true;
    lo2.layout_guard_deopt_on = true;
    lo2.getfield = 0x1000;
    lo2.g1_barrier_addr = 0x1000;
    lo2.read_bounds_addr = 0x1000_0000;
    lo2.compact_fields.insert((8, true), (8, true, b'L'));
    lo2.layout_proven.push((arr, blk));
    lo2.deopt_named = vec![false; n];
    lo2.deopt_named_reachable = vec![false; n];
    lo2.elide_reach = vec![false; n];
    lo2.elide_held = vec![false; n];
    lo2.elide_excluded = vec![false; n];
    lo2.gp_reg_of = vec![None; n];
    lo2.home_dropped = vec![false; n];
    lo2.carry_of = vec![None; n];
    lo2.tail_carry_of = vec![None; n];
    lo2.fused_cmp = vec![false; n];
    lo2.fused_cmp[exact_cls as usize] = true;
    lo2.cur_lower_block = blk;
    lo2.cur_def = Some(node_ref);
    let node_slot = lo2.alloc_slot(node_ref);
    let lowered_rdx = lo2.try_lower_unspilled_rdx_ref_array_load(node_ref, R12, RAX, node_slot);
    assert!(lowered_rdx, "expected unspilled RDX ArrayLoad(Ref) to lower in place");
    assert!(lo2.home_dropped[node_ref as usize], "expected home_dropped on node_ref");
    lo2.cur_def = Some(nk);
    assert_eq!(lo2.can_bind_rdx_ref_mirror(node_ref), Some(node_slot));

    let mut pos_of = vec![None; n];
    pos_of[s1 as usize] = Some(10);
    pos_of[unbox as usize] = Some(12);
    let mut sl_facts = std::collections::HashMap::new();
    sl_facts.insert(s1, (vec![13], vec![false; sched_leak.blocks.len()]));
    lo.site_live = Some(super::promoted_pending_mark::SiteLive {
        pos_of,
        span: vec![(0, 20); sched_leak.blocks.len()],
        block_of_pos: vec![blk; 24],
        facts: sl_facts,
    });
    lo.w4_drop_non_rejoining_chain_homes_for_block(blk);
    assert!(lo.home_dropped[s1 as usize], "s1 must drop home across Op::Unbox");
    assert!(lo.site_named[s1 as usize], "s1 must become site_named across Op::Unbox");
}

#[test]
fn w14_putref_lazy_ref_home_survives_shared_gpr_frame_value_lookup() {
    let g = Box::leak(Box::new(Graph::empty(4)));
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = 10;
    let ps_elem = g.add(Op::ArrayLoad(MemKind::Ref), IrType::Ref, vec![entry], None);
    let sched = Box::leak(Box::new(ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 1024);
    lo.deopt_nameable = vec![false; n];
    lo.lazy_ref_home = vec![false; n];
    lo.lazy_ref_home[ps_elem as usize] = true;
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_of[ps_elem as usize] = Some(R14);
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_live[ps_elem as usize] = true;
    lo.gp_reg_owner = [None; 16];
    lo.gp_reg_owner[R14 as usize] = Some(ps_elem);
    lo.ref_residency_on = true;

    let fval = lo.register_frame_value(ps_elem, IrType::Ref);
    assert_eq!(fval, Some(FrameValue::RegisterRef(R14)));
}

#[test]
fn aastore_deferrable_accepts_pending_rdx_unspilled() {
    let g = Box::leak(Box::new(Graph::empty(4)));
    let sched = Box::leak(Box::new(ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let n = 10;
    let val = g.add(Op::Load(MemKind::Ref), IrType::Ref, vec![], None);
    let mut lo = super::tests::lowerer_over(g, sched, plan, 1024);
    lo.home_dropped = vec![false; n];
    lo.home_dropped[val as usize] = true;
    lo.pending_rdx_unspilled = None;
    assert!(!lo.opcost_arg_deferrable(val));
    lo.pending_rdx_unspilled = Some((val, 128));
    assert!(lo.opcost_arg_deferrable(val));
}

#[test]
fn pick_cmp_form_and_fused_compare_use_rax_home_mirror() {
    let g = Box::leak(Box::new(Graph::empty(4)));
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let n = 10;
    let x = g.add(Op::Const(0), IrType::Ref, vec![entry], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let sched = Box::leak(Box::new(ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 1024);
    lo.mir_mode = MirMode::Off;
    lo.publish_reload_elide_on = true;
    let slot = lo.alloc_slot(x);
    lo.rax_home_mirror = Some((RAX, slot, 0, lo.buf.pos()));
    lo.publish_reload_excluded = vec![true; n];
    lo.publish_reload_excluded[x as usize] = false;

    let form = lo.pick_cmp_form(x, zero);
    assert_eq!(form, Some(CmpForm::RegImm(RAX, 0)));
}

#[test]
fn assign_remaining_free_gprs_refuses_fused_index_candidates() {
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let limit = g.add(Op::Const(100), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(63), IrType::Int, vec![], None);

    let hdr = g.add(Op::Merge, IrType::Control, vec![c0], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![hdr, m0], None);
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let acc = g.add(Op::Phi, IrType::Int, vec![hdr, zero], None);
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, limit], None);
    let loop_if = g.add(Op::If, IrType::Control, vec![hdr, cmp], None);
    let body = g.add(Op::Proj(0), IrType::Control, vec![loop_if], None);
    let exit_c = g.add(Op::Proj(1), IrType::Control, vec![loop_if], None);

    let idx = g.add(Op::And, IrType::Int, vec![iv, mask], None);
    let elem = g.add(Op::ArrayLoad(MemKind::Int), IrType::Int, vec![body, m_phi, arr, idx], None);
    let acc_next = g.add(Op::Add, IrType::Int, vec![acc, elem], None);
    let iv_next = g.add(Op::Add, IrType::Int, vec![iv, one], None);
    g.nodes[hdr as usize].inputs.push(body);
    g.nodes[m_phi as usize].inputs.push(m_phi);
    g.nodes[iv as usize].inputs.push(iv_next);
    g.nodes[acc as usize].inputs.push(acc_next);

    let ret = g.add(Op::Return, IrType::Void, vec![exit_c, acc], None);
    g.exit = ret;

    let sched = ir_schedule::schedule(&g);
    let plan = plan_slots(&g, &sched, None);
    let mut live = crate::regalloc::build_live_model(&g, &sched);
    let res = super::plan_register_residency_with(&g, &sched, &plan, &mut live, true, None)
        .expect("residency")
        .expect("residency plan");
    assert!(
        res.gp_reg_of[idx as usize].is_none(),
        "assign_remaining_free_gprs must not allocate a GPR to single-use fused index {idx}"
    );
}
