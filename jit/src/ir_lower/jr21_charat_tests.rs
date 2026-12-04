use super::{lower, CompiledMethod, JitRuntimeHelpers};
use crate::ir::{CmpOp, Graph, IrType, Op, SafepointSnapshot};
use crate::ir_schedule;

fn no_helpers() -> JitRuntimeHelpers {
    // SAFETY: `JitRuntimeHelpers` is `#[repr(C)]` and every field is a `usize`, so all-zero is a valid value; these bodies reach no helper.
    unsafe { std::mem::zeroed() }
}

/// `(value, index, coder) -> Op::StrCharDecode`, and nothing else.
fn decode_body() -> CompiledMethod {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let index = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let coder = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![ctrl, mem, value, index, coder],
        Some(0),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ch], Some(1));
    let schedule = ir_schedule::schedule(&g);
    lower(&g, &schedule, 3, 3, &no_helpers()).expect("the decode lowers")
}

/// LATIN1 (`coder == 0`) reads the byte zero-extended -- `0xE9` is 233,
/// never -23 -- and UTF16 (`coder != 0`) the little-endian unit at byte
/// `2 * index`, the two answers the branchless combine gave.
#[test]
#[cfg(target_arch = "x86_64")]
fn jr21_charat_the_decode_reads_the_latin1_byte_or_the_utf16_unit() {
    let cm = decode_body();
    let call = |a: &[u8], index: usize, coder: i64| -> i32 {
        // Cast: a test array's address, and a small index.
        let args = [a.as_ptr() as i64, index as i64, coder];
        // SAFETY: `a` is a synthetic byte array (length word and elements at the layout's offsets) that outlives the call; the body reads one element of it inside its length and calls nothing.
        let r = unsafe { cm.try_call(&args) }.expect("the decode runs");
        r as i32 // Cast: an `int` result in the low half
    };
    let latin1 = [0x48u8, 0xE9, 0xFF, 0x00, 0x7A];
    let elems: Vec<i64> = latin1.iter().map(|&b| i64::from(b)).collect();
    let a = crate::tests::synthetic_array(1, &elems);
    for (k, &b) in latin1.iter().enumerate() {
        assert_eq!(call(&a, k, 0), i32::from(b), "LATIN1 char {k}");
    }
    let units = [0x0041u16, 0x20AC, 0xFFFF, 0xD800, 0x00E9];
    let le: Vec<i64> = units
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .map(i64::from)
        .collect();
    let u = crate::tests::synthetic_array(1, &le);
    for (k, &c) in units.iter().enumerate() {
        assert_eq!(call(&u, k, 1), i32::from(c), "UTF16 char {k}");
    }
}

/// `Guard(recv != null)` at bci 2 and again at bci 5 in one block: the
/// second is proven by the first (`ir_check_elim::guard_proven`) and emits
/// no deopt point; `CRATONVM_JIT_IR_GUARD_FACT_ELIDE=0` emits both.
fn twice_guarded() -> Graph {
    let mut g = Graph::empty(12);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null], None);
    g.add(Op::Guard { bci: 2 }, IrType::Void, vec![ctrl, nn], Some(2));
    g.add(Op::Guard { bci: 5 }, IrType::Void, vec![ctrl, nn], Some(5));
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, one], Some(8));
    for bci in [2, 5] {
        g.safepoints.push(SafepointSnapshot::new(
            bci,
            vec![recv],
            Vec::new(),
            Vec::new(),
        ));
    }
    g
}

#[test]
fn jr21_charat_twice_guarded_elides_second_guard() {
    let g = twice_guarded();
    let schedule = ir_schedule::schedule(&g);
    let out = crate::ir_check_elim::analyze(&g, &schedule);
    // Node 5 is Guard{bci: 2}, Node 6 is Guard{bci: 5}.
    assert!(!out.guard_elided(5), "first guard must stay");
    assert!(out.guard_elided(6), "second guard must be elided by first");

    cratonvm_types::flags::with_thread_overrides(&[("CRATONVM_JIT_IR_GUARD_FACT_ELIDE", Some("0"))], || {
        let out_off = crate::ir_check_elim::analyze(&g, &schedule);
        assert!(!out_off.guard_elided(6), "=0 must emit both guards");
    });
}

#[test]
fn jr21_charat_guard_fact_dominating_preheader_elides_in_loop_and_body_guards() {
    use crate::ir::NO_NODE;

    let mut g = Graph::empty(16);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let recv = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let count = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    // Pre-header guard on recv != null
    let nn_pre = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null], None);
    let g_pre = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![c0, nn_pre], Some(1));

    // Loop header
    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));

    // Header guard on recv != null
    let nn_hdr = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null], None);
    let g_hdr = g.add(Op::Guard { bci: 10 }, IrType::Void, vec![region, nn_hdr], Some(10));

    // Loop test and split
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, count], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(20));

    // Body guard on recv != null
    let nn_body = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![recv, null], None);
    let g_body = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![body, nn_body], Some(12));

    // Body guard on unproven condition: other > 0
    let other = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let other_cond = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![other, zero], None);
    let g_unproven = g.add(Op::Guard { bci: 12 }, IrType::Void, vec![body, other_cond], Some(12));

    // Loop backedge
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(15));
    let back = g.add(Op::Merge, IrType::Control, vec![body], Some(15));
    g.set_input(region, 1, back);
    g.set_input(i_phi, 2, next_i);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit], Some(20));

    g.safepoints.push(SafepointSnapshot::new(1, vec![recv, count], vec![], vec![]));
    g.safepoints.push(SafepointSnapshot::new(10, vec![recv, count, i_phi], vec![], vec![]));
    g.safepoints.push(SafepointSnapshot::new(12, vec![recv, count, i_phi, other], vec![], vec![]));

    let schedule = ir_schedule::schedule(&g);
    let out = crate::ir_check_elim::analyze(&g, &schedule);

    assert!(!out.guard_elided(g_pre), "pre-header guard must stay");
    assert!(out.guard_elided(g_hdr), "header guard must be elided by pre-header guard");
    assert!(out.guard_elided(g_body), "body guard must be elided by pre-header guard");
    assert!(!out.guard_elided(g_unproven), "unproven guard must not be elided");

    cratonvm_types::flags::with_thread_overrides(&[("CRATONVM_JIT_IR_GUARD_FACT_ELIDE", Some("0"))], || {
        let out_off = crate::ir_check_elim::analyze(&g, &schedule);
        assert!(!out_off.guard_elided(g_hdr), "=0 must not elide header guard");
        assert!(!out_off.guard_elided(g_body), "=0 must not elide body guard");
    });
}

fn str_char_decode_reduce_graph() -> Graph {
    use crate::ir::NO_NODE;

    let mut g = Graph::empty(20);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let count = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let coder = g.add(Op::Param(2), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(10));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let acc_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(10));
    let m_phi = g.add(Op::Phi, IrType::Memory, vec![region, m0, NO_NODE], Some(10));

    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, count], Some(10));
    let if_loop = g.add(Op::If, IrType::Control, vec![region, cond], Some(10));
    let body = g.add(Op::Proj(0), IrType::Control, vec![if_loop], Some(12));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![if_loop], Some(20));

    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, m_phi, value, i_phi, coder],
        Some(12),
    );
    let next_acc = g.add(Op::Add, IrType::Int, vec![acc_phi, ch], Some(14));
    let next_i = g.add(Op::Add, IrType::Int, vec![i_phi, one], Some(15));
    g.set_input(region, 1, body);
    g.set_input(i_phi, 2, next_i);
    g.set_input(acc_phi, 2, next_acc);
    g.set_input(m_phi, 2, m_phi);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, acc_phi], Some(20));
    g
}

#[test]
fn jr21_charat_vector_loop_admits_str_char_decode_and_emits_vpmovzxbd() {
    let g = str_char_decode_reduce_graph();
    let schedule = ir_schedule::schedule(&g);
    let (plans, refusals) =
        crate::ir_vector_loop::plan_vector_loops(&g, &schedule, &|c| super::ctrl_block_of(&g, &schedule, c));
    assert_eq!(plans.len(), 1, "expected 1 vector plan, refusals={refusals:?}");
    let p = &plans[0];
    assert!(p.str_coder.is_some(), "expected str_coder on plan");
    assert_eq!(p.str_bases_mask, 1, "expected base 0 marked as StrCharDecode");

    let mut signed_bytes = Vec::new();
    let mut unsigned_bytes = Vec::new();
    crate::ir_vector_loop::emit_widen_load_signedness(
        &mut signed_bytes,
        crate::ir_vector_loop::VecKind::Int,
        crate::ir::MemKind::Byte,
        0,
        0,
        16,
        false,
    )
    .expect("VPMOVSXBD");
    crate::ir_vector_loop::emit_widen_load_signedness(
        &mut unsigned_bytes,
        crate::ir_vector_loop::VecKind::Int,
        crate::ir::MemKind::Byte,
        0,
        0,
        16,
        true,
    )
    .expect("VPMOVZXBD");
    assert_ne!(signed_bytes, unsigned_bytes);
    assert!(unsigned_bytes.contains(&0x31), "expected VPMOVZXBD opcode 0x31");
}

#[test]
#[cfg(target_arch = "x86_64")]
fn jr21_charat_vector_loop_executes_latin1_and_utf16_with_tail() {
    let g = str_char_decode_reduce_graph();
    let schedule = ir_schedule::schedule(&g);
    let cm = lower(&g, &schedule, 3, 3, &no_helpers()).expect("vector StrCharDecode loop lowers");

    let call = |a: &[u8], count: i32, coder: i32| -> i32 {
        let args = [a.as_ptr() as i64, i64::from(count), i64::from(coder)];
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        let r = unsafe { cm.try_call(&args) }.expect("vector StrCharDecode loop runs");
        r as i32
    };

    // 19 bytes: 2x8 AVX2 steps + 3 scalar tail elements; includes > 127 bytes (0xE9, 0xFF).
    let latin1: Vec<u8> = (0..19u8)
        .map(|i| match i % 4 {
            0 => 0x48,
            1 => 0xE9,
            2 => 0xFF,
            _ => i,
        })
        .collect();
    let l1_elems: Vec<i64> = latin1.iter().map(|&b| i64::from(b)).collect();
    let l1_arr = crate::tests::synthetic_array(1, &l1_elems);
    let expected_l1: i32 = latin1.iter().map(|&b| i32::from(b)).sum();
    assert_eq!(call(&l1_arr, latin1.len() as i32, 0), expected_l1, "LATIN1 sum");

    // 19 UTF-16LE chars (38 bytes): 2x8 AVX2 steps + 3 scalar tail elements.
    let units: Vec<u16> = (0..19u16)
        .map(|i| match i % 4 {
            0 => 0x0041,
            1 => 0x20AC,
            2 => 0xFFFF,
            _ => 0xD800 + i,
        })
        .collect();
    let le: Vec<i64> = units
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .map(i64::from)
        .collect();
    let u16_arr = crate::tests::synthetic_array(1, &le);
    let expected_u16: i32 = units.iter().map(|&c| i32::from(c)).sum();
    assert_eq!(call(&u16_arr, units.len() as i32, 1), expected_u16, "UTF16 sum");
}

fn decode_const_coder_body(coder_val: i64) -> CompiledMethod {
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let index = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let coder = g.add(Op::Const(coder_val), IrType::Int, vec![], None);
    let ch = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![ctrl, mem, value, index, coder],
        Some(0),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, ch], Some(1));
    let schedule = ir_schedule::schedule(&g);
    lower(&g, &schedule, 2, 2, &no_helpers()).expect("const-coder decode lowers")
}

#[test]
#[cfg(target_arch = "x86_64")]
fn jr21_charat_const_coder_specializes_without_runtime_test() {
    let latin1_cm = decode_const_coder_body(0);
    assert!(
        !latin1_cm._buffer_slice_for_debug().windows(2).any(|w| w == [0x85, 0xD2]),
        "Const(0) coder must not emit TEST EDX, EDX"
    );
    let utf16_cm = decode_const_coder_body(1);
    assert!(
        !utf16_cm._buffer_slice_for_debug().windows(2).any(|w| w == [0x85, 0xD2]),
        "Const(1) coder must not emit TEST EDX, EDX"
    );

    let a = crate::tests::synthetic_array(1, &[0x48, 0xE9, 0xFF]);
    let args = [a.as_ptr() as i64, 1];
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let r = unsafe { latin1_cm.try_call(&args) }.expect("const latin1 runs");
    assert_eq!(r as i32, 0xE9);

    let le: Vec<i64> = [0x0041u16, 0x20ACu16]
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .map(i64::from)
        .collect();
    let u = crate::tests::synthetic_array(1, &le);
    let args = [u.as_ptr() as i64, 1];
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let r = unsafe { utf16_cm.try_call(&args) }.expect("const utf16 runs");
    assert_eq!(r as i32, 0x20AC);
}

#[test]
#[cfg(target_arch = "x86_64")]
fn charat_byte_load_mask_i2l_fuses_movzx_and_drops_movsxd() {
    use crate::ir::{MemKind, NO_NODE};
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx_param = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let acc = g.add(Op::Param(2), IrType::Long, vec![start], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let cff = g.add(Op::Const(0xFF), IrType::Int, vec![], None);

    let alen = g.add(Op::ArrayLength, IrType::Int, vec![entry, mem0, value], Some(0));
    let lt = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![c3, alen], None);
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![entry, lt], Some(1));
    let idx = g.add(Op::And, IrType::Int, vec![idx_param, c3], None);
    let raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![entry, mem0, value, idx, guard],
        None,
    );
    let ch = g.add(Op::And, IrType::Int, vec![raw, cff], None);
    let ext = g.add(Op::I2L, IrType::Long, vec![ch], None);
    let sum = g.add(Op::Add, IrType::Long, vec![acc, ext], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![entry, sum], Some(5));
    g.entry = start;
    g.safepoints.push(SafepointSnapshot::new(
        0,
        vec![value, idx_param, acc],
        vec![],
        vec![],
    ));
    g.safepoints.push(SafepointSnapshot::new(
        1,
        vec![value, idx_param, acc],
        vec![],
        vec![],
    ));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(super::plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    lo.prepare_fusion_tables();
    assert!(
        lo.fused_i2l[ext as usize],
        "I2L(And(ArrayLoad(Byte), 0xFF)) must fuse into Long Add even when And was carried"
    );
    assert!(
        lo.unsigned_byte_array_loads[raw as usize],
        "ArrayLoad(Byte) -> And(0xFF) -> I2L -> Add must fuse into unsigned MOVZX"
    );
    assert!(
        lo.int_already_sign_extended(ch),
        "elided 0xFF mask over MOVZX must count as already sign-extended for I2L"
    );
    let _ = NO_NODE;

    let cm =
        lower(g_leak, schedule, 3, 4, &no_helpers()).expect("charAt MOVZX+I2L pipeline lowers");
    let a = crate::tests::synthetic_array(1, &[0x10, 0xE9, 0x7F, 0x80]);
    let args = [a.as_ptr() as i64, 1, 1000];
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let r = unsafe { cm.try_call(&args) }.expect("executes");
    assert_eq!(r, 1233, "0xE9 must add +233, never -23");
}

#[test]
#[cfg(target_arch = "x86_64")]
fn elided_byte_mask_and_with_dst_gpr_consumes_raw_tail_carry_zero_extended() {
    use crate::ir::MemKind;
    let mut g = Graph::empty(8);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let value = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let idx = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let cff = g.add(Op::Const(0xFF), IrType::Int, vec![], None);
    let raw = g.add(
        Op::ArrayLoad(MemKind::Byte),
        IrType::Int,
        vec![entry, mem0, value, idx],
        Some(0),
    );
    let ch = g.add(Op::And, IrType::Int, vec![raw, cff], None);
    g.exit = g.add(Op::Return, IrType::Void, vec![entry, ch], Some(1));
    g.entry = start;
    g.push_safepoint(SafepointSnapshot::new(0, vec![value, idx], vec![], vec![]));

    let g_leak = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(ir_schedule::schedule(g_leak)));
    let plan = Box::leak(Box::new(super::plan_slots(g_leak, schedule, None)));
    let mut lo = super::tests::lowerer_over(g_leak, schedule, plan, 16384);
    lo.prepare_fusion_tables();
    lo.tail_carry_of[raw as usize] = Some(ch);
    lo.tail_carry_of[ch as usize] = None;
    lo.carry_of[ch as usize] = None;
    lo.ls_managed = vec![false; g_leak.nodes.len()];
    lo.gp_reg_of = vec![None; g_leak.nodes.len()];
    lo.unsigned_byte_array_loads[raw as usize] = true;
    lo.elided_byte_mask_ands.insert(ch, raw);
    const RBX: u8 = 3;
    lo.gp_reg_of[ch as usize] = Some(RBX);

    lo.cur_lower_block = schedule.node_to_block[raw as usize];
    lo.cur_def = Some(raw);
    let raw_slot = lo.alloc_slot(raw);
    lo.buf.emit(&[0x0F, 0xB6, 0x05, 0, 0, 0, 0]);
    lo.store_rax(raw_slot);
    assert!(lo.tail_carry.is_some());

    lo.cur_def = Some(ch);
    let p0 = lo.buf.pos();
    lo.emit_elided_byte_mask_and(ch, raw, IrType::Int);
    assert!(lo.tail_carry.is_none(), "tail_carry must be consumed cleanly in RAX");
    assert_eq!(lo.tail_carries_refused, 0);
    // MOV RBX, RAX (`48 89 C3`) moves zero-extended 64-bit value into dst GPR.
    assert!(
        lo.buf.as_slice()[p0..].windows(3).any(|w| w == [0x48, 0x89, 0xC3]),
        "dst != RAX must consume tail_carry in RAX and copy 64-bit zero-extended result to dst"
    );
}

#[test]
#[cfg(target_arch = "x86_64")]
fn charat_opcost_full_pipeline_verifies_unrolls_accepts_and_lowers_movzx() {
    use crate::ir::{MemKind, NO_NODE};
    use std::collections::HashMap;

    let mut g = Graph::empty(4);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let entry = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let n = g.add(Op::Param(0), IrType::Int, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let zero_l = g.add(Op::Const(0), IrType::Long, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask63 = g.add(Op::Const(63), IrType::Int, vec![], None);
    let coder_off = g.add(Op::Const(1), IrType::Int, vec![], None);
    let value_off = g.add(Op::Const(0), IrType::Int, vec![], None);
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);

    let region = g.add(Op::Merge, IrType::Control, vec![entry, NO_NODE], Some(4));
    let i_phi = g.add(Op::Phi, IrType::Int, vec![region, zero, NO_NODE], Some(4));
    let s_phi = g.add(Op::Phi, IrType::Long, vec![region, zero_l, NO_NODE], Some(4));
    let mem_phi = g.add(Op::Phi, IrType::Memory, vec![region, mem0, NO_NODE], Some(4));

    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![i_phi, n], Some(5));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(5));
    let body = g.add(Op::Proj(0), IrType::Control, vec![iff], None);
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], None);

    let t = g.add(
        Op::LoadStatic {
            class_id: 9,
            field_index: 0,
            type_tag: b'L',
            is_volatile: false,
        },
        IrType::Ref,
        vec![body, mem_phi],
        Some(6),
    );
    let t_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![t, null], None);
    let recv_guard = g.add(Op::Guard { bci: 7 }, IrType::Void, vec![body, t_nn], Some(7));
    let coder = g.add(
        Op::Load(MemKind::Byte),
        IrType::Int,
        vec![body, t, t, coder_off, recv_guard],
        Some(7),
    );
    let value = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![body, coder, t, value_off, recv_guard],
        Some(7),
    );
    let val_nn = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![value, null], None);
    let val_guard = g.add(Op::Guard { bci: 7 }, IrType::Void, vec![body, val_nn], Some(7));
    let byte_len = g.add(
        Op::ArrayLength,
        IrType::Int,
        vec![body, value, value, val_guard],
        Some(7),
    );
    let char_count = g.add(Op::UShr, IrType::Int, vec![byte_len, coder], None);
    let idx = g.add(Op::And, IrType::Int, vec![i_phi, mask63], None);
    let non_neg = g.add(Op::Cmp(CmpOp::Ge), IrType::Int, vec![idx, zero], None);
    g.add(Op::Guard { bci: 7 }, IrType::Void, vec![body, non_neg], Some(7));
    let in_bounds = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![idx, char_count], None);
    let bounds_guard = g.add(Op::Guard { bci: 7 }, IrType::Void, vec![body, in_bounds], Some(7));
    let decode = g.add(
        Op::StrCharDecode,
        IrType::Int,
        vec![body, value, value, idx, coder, bounds_guard],
        Some(7),
    );
    let ext = g.add(Op::I2L, IrType::Long, vec![decode], None);
    let s_next = g.add(Op::Add, IrType::Long, vec![s_phi, ext], None);
    let i_next = g.add(Op::Add, IrType::Int, vec![i_phi, one], None);
    g.set_input(region, 1, body);
    g.set_input(i_phi, 2, i_next);
    g.set_input(s_phi, 2, s_next);
    g.set_input(mem_phi, 2, value);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, s_phi], Some(12));
    g.direct_static_fields = vec![(9, 0)];
    g.static_final_non_null.insert((9, 0));

    g.push_safepoint(SafepointSnapshot::new(4, vec![n, i_phi, s_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(6, vec![n, i_phi, s_phi], vec![], vec![]));
    g.push_safepoint(SafepointSnapshot::new(7, vec![n, i_phi, s_phi], vec![], vec![]));

    let despec = crate::deopt::DespecRegistry::new();
    let _scope = crate::ir_evidence::begin_compile_scope();
    crate::ir_optimize::optimize_with(
        &mut g,
        crate::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.charAt:(I)J",
            osr_route: false,
        },
    );
    assert_eq!(
        g.partially_unrolled_headers.len(),
        2,
        "OpCostRows.charAt loop must unroll into [post, main]: {:?}",
        g.partially_unrolled_headers
    );
    assert!(
        !g.nodes.iter().any(|nd| nd.op == Op::StrCharDecode),
        "charat_trap must lower StrCharDecode into guarded byte loads"
    );
    assert!(
        g.nodes.iter().any(|nd| nd.op == Op::ArrayLoad(MemKind::Byte)),
        "expected hoisted-masked ArrayLoad(Byte) loads"
    );

    crate::ir_verify::verify_graph(
        &g,
        "pre-lower",
        crate::ir_verify::VerifyOptions::for_phase("pre-lower"),
    )
    .expect("optimized OpCostRows.charAt graph must pass pre-lower verification");

    let sched = ir_schedule::schedule(&g);
    let compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let inline_frames = crate::ir::IrInlineFrameSites::default();
    extern "C" fn stub_static_base(ctx: i64, class_id: i64, field_idx: i64) -> i64 {
        if class_id == 9 && field_idx == 0 {
            ctx
        } else {
            0
        }
    }
    extern "C" fn stub_helper() {}
    let fake_cell = 0u64;
    let mut direct = crate::DirectHelperTable::EMPTY;
    direct.static_base_resolver = stub_static_base as *const () as usize;
    direct.static_base_resolver_ctx = (&fake_cell as *const u64) as usize;
    let mut helpers = no_helpers();
    helpers.getstatic = stub_helper as *const () as usize;
    helpers.getfield = stub_helper as *const () as usize;
    let cm = super::lower_inner_with_array_list(
        &direct,
        &g,
        &sched,
        1,
        5,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &compact,
        &inline_frames,
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .unwrap_or_else(|| {
        panic!(
            "OpCostRows.charAt must lower cleanly without bailout: {:?}",
            super::last_lower_bail()
        )
    });
    let rec = crate::ir_evidence::take();
    assert!(
        crate::ir_evidence::accept(rec),
        "ir_evidence::accept must accept optimized OpCostRows.charAt"
    );
    assert!(
        cm._buffer_slice_for_debug().windows(2).any(|w| w == [0x0F, 0xB6]),
        "lowered OpCostRows.charAt must emit unsigned MOVZX byte loads"
    );
}

#[test]
#[cfg(target_arch = "x86_64")]
fn jr21_charat_const_coder_lowers_branchless_without_test_edx_or_jne() {
    for (coder_val, label) in [(0, "LATIN1"), (1, "UTF16")] {
        let cm = decode_const_coder_body(coder_val);
        let code = cm.code_bytes();
        // `TEST EDX, EDX` is `[0x85, 0xD2]` and `JNZ rel32` is `[0x0F, 0x85, ...]`.
        assert!(
            !code.windows(2).any(|w| w == [0x85, 0xD2]),
            "{label} Const({coder_val}) must not emit TEST EDX, EDX"
        );
        assert!(
            !code.windows(2).any(|w| w == [0x0F, 0x85]),
            "{label} Const({coder_val}) must not emit JNZ"
        );
    }

    let cm_latin1 = decode_const_coder_body(0);
    let latin1 = [0x48u8, 0xE9, 0xFF, 0x00, 0x7A];
    let elems: Vec<i64> = latin1.iter().map(|&b| i64::from(b)).collect();
    let a = crate::tests::synthetic_array(1, &elems);
    for (k, &b) in latin1.iter().enumerate() {
        let args = [a.as_ptr() as i64, k as i64];
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        let r = unsafe { cm_latin1.try_call(&args) }.expect("const-0 decode runs") as i32;
        assert_eq!(r, i32::from(b), "const-0 LATIN1 char {k}");
    }

    let cm_utf16 = decode_const_coder_body(1);
    let units = [0x0041u16, 0x20AC, 0xFFFF, 0xD800, 0x00E9];
    let le: Vec<i64> = units
        .iter()
        .flat_map(|u| u.to_le_bytes())
        .map(i64::from)
        .collect();
    let u = crate::tests::synthetic_array(1, &le);
    for (k, &c) in units.iter().enumerate() {
        let args = [u.as_ptr() as i64, k as i64];
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        let r = unsafe { cm_utf16.try_call(&args) }.expect("const-1 decode runs") as i32;
        assert_eq!(r, i32::from(c), "const-1 UTF16 char {k}");
    }
}

