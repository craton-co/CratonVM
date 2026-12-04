// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! JIT rx27 wave 9, lane regalloc (`CRATONVM_JIT_IR_PUBLISH_RELOAD_ELIDE`):
//! A read immediately behind its own register or home publish is omitted.
//! Native leaves pin elimination, fallback, and the GC-visible home; arithmetic
//! loops retain their reference answers.

use super::edge_loop_fixture::{lower_int_method, run};


/// `REX.W 89 /r` register-to-register moves as `(dst, src)`, in order, with
/// their offsets (the encoding `emit_mov_reg_reg64_raw` writes: `reg` is the
/// source, `r/m` the destination).
fn reg_movs(code: &[u8]) -> Vec<(usize, u8, u8)> {
    (2..code.len())
        .filter(|&p| code[p - 2] & 0xFA == 0x48 && code[p - 1] == 0x89 && code[p] & 0xC0 == 0xC0)
        .map(|p| {
            let rex = code[p - 2];
            let src = ((code[p] >> 3) & 7) | (((rex >> 2) & 1) << 3);
            let dst = (code[p] & 7) | ((rex & 1) << 3);
            (p - 2, dst, src)
        })
        .collect()
}

/// Adjacent `MOV reg, RAX` / `MOV RAX, reg` pairs: a publish and its
/// immediate read back.
fn publish_reload_pairs(code: &[u8]) -> usize {
    reg_movs(code)
        .windows(2)
        .filter(|w| {
            let ((a, d0, s0), (b, d1, s1)) = (w[0], w[1]);
            b == a + 3 && s0 == 0 && d0 != 0 && d1 == 0 && s1 == d0
        })
        .count()
}

/// `static int fa(int n)`, from `javac`: `t = i * 5 + n` is read twice, the
/// second time right behind its definition.
const FA: [u8; 33] = [
    0x03, 0x3c, 0x03, 0x3d, 0x1c, 0x1a, 0xa2, 0x00, 0x17, 0x1c, 0x08, 0x68, 0x1a, 0x60, 0x3e, 0x1b,
    0x1d, 0x1d, 0x68, 0x1d, 0x60, 0x60, 0x3c, 0x84, 0x02, 0x01, 0xa7, 0xff, 0xea, 0x1b, 0xac, 0, 0,
];
const FA_LEN: usize = 31;

fn fa_ref(n: i32) -> i32 {
    let mut s = 0i32;
    for i in 0..n {
        let t = i.wrapping_mul(5).wrapping_add(n);
        s = s.wrapping_add(t.wrapping_mul(t).wrapping_add(t));
    }
    s
}

/// `static int fc(int n)`, from `javac`: `t = i * 7 + 3` and `w = t ^ u` are
/// each read twice, the second time away from the definition.
const FC: [u8; 50] = [
    0x03, 0x3c, 0x04, 0x3d, 0x03, 0x3e, 0x1d, 0x1a, 0xa2, 0x00, 0x24, 0x1d, 0x10, 0x07, 0x68, 0x06,
    0x60, 0x36, 0x04, 0x15, 0x04, 0x1c, 0x82, 0x36, 0x05, 0x1b, 0x15, 0x05, 0x15, 0x04, 0x64, 0x60,
    0x3c, 0x1c, 0x15, 0x05, 0x60, 0x3d, 0x84, 0x03, 0x01, 0xa7, 0xff, 0xdd, 0x1b, 0x1c, 0x60, 0xac,
    0, 0,
];
const FC_LEN: usize = 48;

fn fc_ref(n: i32) -> i32 {
    let (mut s, mut u) = (0i32, 1i32);
    for i in 0..n {
        let t = i.wrapping_mul(7).wrapping_add(3);
        let w = t ^ u;
        s = s.wrapping_add(w.wrapping_sub(t));
        u = u.wrapping_add(w);
    }
    s.wrapping_add(u)
}


/// The scanner on hand-written bytes.
#[test]
fn rx27w9_the_scanner() {
    // mov rbx,rax; mov rax,rbx; mov r12,rax; mov [rbp-8],rax; mov rax,r12; mov rcx,rax
    let code = [
        0x48, 0x89, 0xC3, 0x48, 0x89, 0xD8, 0x49, 0x89, 0xC4, 0x48, 0x89, 0x45, 0xF8, 0x4C, 0x89,
        0xE0, 0x48, 0x89, 0xC1,
    ];
    let movs = reg_movs(&code);
    assert_eq!(
        movs.iter().map(|&(_, d, s)| (d, s)).collect::<Vec<_>>(),
        vec![(3, 0), (0, 3), (12, 0), (0, 12), (1, 0)]
    );
    assert_eq!(
        publish_reload_pairs(&code),
        1,
        "the r12 pair has a store between"
    );
}

/// The 2026-10-29 regalloc flip: the four switches are default ON, `=0`
/// kills each one, and `=1` keeps it on.
fn unresident_reference_home() -> (super::Lowerer<'static>, super::NodeId, i32) {
    use super::*;
    let mut builder = crate::ir::IrBuilder::new(1, 1);
    builder.set_param_types(&[IrType::Ref]);
    let graph = Box::leak(Box::new(
        builder.build(&[0x2a, 0xb0], 2).expect("reference IR"),
    ));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(graph)));
    let plan = Box::leak(Box::new(plan_slots(graph, schedule, None)));
    let id = graph
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Param(0)))
        .expect("parameter") as NodeId;
    let mut lo = super::tests::lowerer_over(graph, schedule, plan, 4096);
    lo.gp_reg_of = vec![None; graph.nodes.len()];
    lo.gp_reg_live = vec![false; graph.nodes.len()];
    lo.home_reload_forward_on = true;
    lo.publish_reload_elide_on = true;
    lo.publish_reload_elided = vec![false; graph.nodes.len()];
    lo.publish_reload_excluded = vec![false; graph.nodes.len()];
    lo.cur_def = Some(id);
    let slot = lo.alloc_slot(id);
    (lo, id, slot)
}

#[test]
fn adjacent_reference_reloads_keep_their_home_and_omit_the_read() {
    use super::*;
    for resident in [false, true] {
        for enabled in [false, true] {
            for excluded in [false, true] {
                for clobber in [false, true] {
                    for bits in [0_u64, 1, 0x1234_5678_abcdef00, u64::MAX] {
                        let (mut lo, id, slot) = unresident_reference_home();
                        lo.publish_reload_elide_on = enabled;
                        lo.publish_at_def_on = true;
                        lo.ref_residency_on = resident;
                        if resident {
                            lo.gp_reg_of[id as usize] = Some(3);
                        }
                        lo.publish_reload_excluded[id as usize] = excluded;
                        lo.buf.emit(&[0x55, 0x53]); // preserve RBP/RBX
                        lo.emit_mov_reg_reg64(5, ENTRY_ABI_REGS[0]);
                        lo.emit_mov_reg_imm64(RAX, bits);
                        lo.store_rax(slot);
                        if clobber {
                            lo.emit_mov_reg_imm64(RAX, 0xBAD);
                        }
                        let before = lo.buf.pos();
                        lo.gp_load_value(RAX, id);
                        let skipped = enabled && !excluded && !clobber;
                        assert_eq!(
                            lo.buf.pos() == before,
                            skipped,
                            "resident={resident} enabled={enabled} excluded={excluded} clobber={clobber}"
                        );
                        assert_eq!(lo.publish_reload_elides.len(), usize::from(skipped));
                        lo.buf.emit(&[0x5b, 0x5d, 0xc3]);
                        lo.verify_publish_reload_elides();
                        assert!(lo.take_latched_bailout().is_none());
                        lo.buf.finalize();
                        let mut frame = vec![0x55AA_55AA_55AA_55AA_u64; slot as usize / 8 + 16];
                        let word = frame.len() - slot as usize / 8;
                        let mut expected = frame.clone();
                        expected[word] = bits;
                        // SAFETY: this leaf preserves RBP/RBX, writes only its valid
                        // supplied frame home, and never dereferences the reference.
                        let f: unsafe extern "C" fn(*mut u64) -> u64 =
                            unsafe { std::mem::transmute(lo.buf.as_ptr()) };
                        // SAFETY: this offset stays within the live fixture buffer used as the leaf frame.
                        let got = unsafe { f(frame.as_mut_ptr().add(frame.len())) };
                        assert_eq!(got, bits);
                        assert_eq!(frame, expected, "the GC-visible home remains written");
                    }
                }
            }
        }
    }
}

#[test]
fn a_branch_into_an_omitted_unresident_reference_reload_requires_a_retry() {
    use super::*;
    let (mut lo, id, slot) = unresident_reference_home();
    let branch = lo.emit_jmp_rel32();
    lo.emit_mov_reg_imm64(RAX, 123);
    lo.store_rax(slot);
    let read = lo.buf.pos();
    lo.gp_load_value(RAX, id);
    assert_eq!(lo.publish_reload_elides, vec![(read, id)]);
    lo.buf.emit_byte(0xc3);
    lo.patch_rel32_to_target(branch, read);
    lo.verify_publish_reload_elides();
    assert!(
        lo.take_latched_bailout().is_some(),
        "the branch bypasses the store that proves RAX"
    );
    assert_eq!(lo.publish_reload_refused, 1);
}

/// The final retry must not reintroduce a skipped read after the per-value
/// retry scope is gone. Exercise the production attempt with both policies.
#[test]
fn a_data_immediate_is_not_a_branch_into_a_skipped_reload() {
    use super::*;
    let (mut lo, id, slot) = unresident_reference_home();
    lo.buf.emit_byte(0x55); // preserve RBP
    lo.emit_mov_reg_reg64(5, ENTRY_ABI_REGS[0]);
    lo.buf.emit_byte(0xb9); // MOV ECX,imm32: data, not a relative address
    let immediate = lo.buf.pos();
    lo.buf.emit(&[0, 0, 0, 0]);
    let value = 0x1234_5678_abcd_ef00_u64;
    lo.emit_mov_reg_imm64(RAX, value);
    lo.store_rax(slot);
    let read = lo.buf.pos();
    lo.gp_load_value(RAX, id);
    assert_eq!(lo.publish_reload_elides, vec![(read, id)]);
    lo.buf.emit(&[0x5d, 0xc3]);
    // As a rel32 this ordinary integer would point at the omitted read.
    lo.buf
        .try_patch_i32(immediate, (read - immediate - 4) as i32)
        .unwrap();
    lo.verify_publish_reload_elides();
    let refusal = lo.take_latched_bailout();
    lo.buf.finalize();
    let mut frame = vec![0_u64; slot as usize / 8 + 16];
    let word = frame.len() - slot as usize / 8;
    // SAFETY: the leaf preserves RBP, writes only the supplied frame home,
    // and returns the value without dereferencing it or calling any helper.
    let f: unsafe extern "C" fn(*mut u64) -> u64 = unsafe { std::mem::transmute(lo.buf.as_ptr()) };
    // SAFETY: this offset stays within the live fixture buffer used as the leaf frame.
    assert_eq!(unsafe { f(frame.as_mut_ptr().add(frame.len())) }, value);
    assert_eq!(
        frame[word], value,
        "the authoritative home is still written"
    );
    assert!(
        refusal.is_none(),
        "a data immediate must not refuse an omitted reload: {refusal:?}"
    );
}

#[test]
fn load_to_rax_elides_upfront_without_home_reload_nops() {
    use super::*;
    let (mut lo, id, slot) = unresident_reference_home();
    lo.buf.emit(&[0x55]); // preserve RBP
    lo.emit_mov_reg_imm64(RAX, 0x1122_3344_5566_7788);
    lo.store_rax(slot);
    assert_eq!(lo.rax_home_mirror_node, Some(id));

    let before_rax = lo.buf.pos();
    lo.load_to_rax(slot);
    assert_eq!(
        lo.buf.pos(),
        before_rax,
        "load_to_rax must emit 0 bytes (not a 7-byte HOME_RELOAD_NOPS) when rax_home_mirror matches"
    );
    assert!(
        lo.home_reload_forwards.is_empty(),
        "upfront elision must not queue a HOME_RELOAD_NOPS forward"
    );
    assert_eq!(lo.publish_reload_elides, vec![(before_rax, id)]);

    let before_rcx = lo.buf.pos();
    lo.load_to_rcx(slot);
    assert_eq!(
        &lo.buf.as_slice()[before_rcx..],
        &[0x48, 0x89, 0xC1],
        "load_to_rcx after store_rax must emit MOV RCX, RAX with no NOP padding"
    );
    assert!(lo.home_reload_forwards.is_empty());

    lo.buf.emit(&[0x5D, 0xC3]);
    lo.verify_publish_reload_elides();
    assert!(lo.take_latched_bailout().is_none());
}

#[test]
fn rax_home_mirror_survives_pure_rax_guard_and_elides_trailing_reload() {
    use super::*;
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let exact = g.add(
        Op::ExactClassIs { class_id: 42 },
        IrType::Int,
        vec![recv],
        Some(1),
    );
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Control, vec![ctrl, exact], Some(1));
    g.safepoints
        .push(SafepointSnapshot::new(1, vec![recv], vec![], vec![]));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![guard, recv], Some(2));

    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 4096);
    let n = g.nodes.len();
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.home_dropped = vec![false; n];
    lo.home_reload_forward_on = true;
    lo.publish_reload_elide_on = true;
    lo.publish_reload_elided = vec![false; n];
    lo.publish_reload_excluded = vec![false; n];
    lo.fused_cmp = vec![false; n];
    lo.fused_cmp[exact as usize] = true;

    lo.cur_def = Some(recv);
    let slot = lo.alloc_slot(recv);
    lo.defined_nodes[recv as usize] = true;
    lo.emit_mov_reg_imm64(RAX, 0x1000);
    lo.store_rax(slot);

    let pos_before = lo.buf.pos();
    let mirror_before = lo.rax_home_mirror;
    let mirror_node_before = lo.rax_home_mirror_node;
    let reg_mirror_before = lo.rax_reg_mirror;
    lo.lower_data_node_through_mir(0, guard);
    lo.preserve_rax_mirror_after_node(
        guard,
        pos_before,
        mirror_before,
        mirror_node_before,
        reg_mirror_before,
        false,
    );
    assert!(lo.buf.pos() > pos_before, "guard emitted inline checks");
    assert_eq!(lo.rax_home_mirror_node, Some(recv));
    assert!(lo
        .rax_home_mirror
        .is_some_and(|(src, off, _, end)| src == RAX && off == slot && end == lo.buf.pos()));

    let before_trailing = lo.buf.pos();
    lo.gp_load_value(RAX, recv);
    assert_eq!(
        lo.buf.pos(),
        before_trailing,
        "trailing gp_load_value(RAX, recv) after pure-RAX ExactClassIs guard must elide completely"
    );
    lo.buf.emit_byte(0xC3); // RET (body end before out-of-line deopt pads)
    lo.emit_deopt_pads();
    for (early_patch, primary_patch) in std::mem::take(&mut lo.shared_deopt_pad_patches) {
        // SAFETY: in bounds of the code buffer this test emitted.
        let rel =
            unsafe { std::ptr::read_unaligned(lo.buf.as_ptr().add(primary_patch) as *const i32) };
        let target = usize::try_from(primary_patch as i64 + 4 + i64::from(rel)).unwrap();
        lo.patch_rel32_to_target(early_patch, target);
    }
    lo.verify_publish_reload_elides();
    let bail = lo.take_latched_bailout();
    assert!(bail.is_none(), "unexpected bailout: {bail:?}");
}

#[test]
fn poll_stub_and_loop_header_preserve_invariant_ref_residency() {
    use super::*;
    unsafe extern "C" fn dummy_poll(_flag: i64, _body: i64) -> i64 {
        0
    }

    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let recv = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
    let n_param = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));

    let hdr_merge = g.add(Op::Merge, IrType::Control, vec![ctrl0], Some(1));
    let iv = g.add(Op::Phi, IrType::Int, vec![hdr_merge, zero], Some(1));
    let cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n_param], Some(1));
    let br = g.add(Op::If, IrType::Control, vec![hdr_merge, cmp], Some(1));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![br], Some(2));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![br], Some(5));

    let len = g.add(Op::ArrayLength, IrType::Int, vec![body_ctrl, recv], Some(2));
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(3));
    g.nodes[hdr_merge as usize].inputs.push(body_ctrl);
    g.nodes[iv as usize].inputs.push(next_iv);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, iv], Some(5));
    let _ = len;

    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 8192);
    let n = g.nodes.len();

    let hdr_blk = sched
        .blocks
        .iter()
        .position(|b| b.ctrl == hdr_merge)
        .expect("header block");
    let latch_blk = sched
        .blocks
        .iter()
        .position(|b| b.ctrl == body_ctrl)
        .expect("latch block");

    let mut gp_reg_of = vec![None; n];
    gp_reg_of[recv as usize] = Some(13); // R13
    gp_reg_of[iv as usize] = Some(3); // RBX
    lo.set_residency(RegResidency {
        reg_of: vec![None; n],
        gp_reg_of,
        promoted: 2,
        demoted: 0,
        peak_live: 2,
        splits: LsSplitPlan::default(),
        phi_census: PhiCensus::default(),
        poll_fp_reloads: HashMap::new(),
        caller_saved_republish: Vec::new(),
    });
    lo.reg_alloc_on = true;
    lo.ref_residency_on = true;
    lo.phi_copy_regs_on = true;
    lo.reloc_emit_on = true;
    lo.sp_id_slot_off = 24;
    let mut poll_word: u64 = 0;
    lo.safepoint_flag_addr = &mut poll_word as *mut u64 as usize;
    lo.safepoint_slow_path = dummy_poll as *const () as usize;

    lo.prealloc_phi_slots().expect("phi slots");
    let _ = lo.alloc_slot(next_iv);
    let slot = lo.alloc_slot(recv);
    lo.defined_nodes[recv as usize] = true;
    let slot16 = i16::try_from(slot).unwrap();
    lo.mark_gp_reg_live(recv);
    lo.record_block_exit_ref_owners(0);
    lo.restore_block_entry_ref_residency(hdr_blk);

    assert_eq!(lo.gp_reg_owner[13], Some(recv));
    assert!(lo.gp_reg_live[recv as usize]);

    let reloads = lo.poll_ref_phi_reloads(Some((latch_blk, hdr_blk)), &[]);
    assert!(
        reloads.contains(&(13, slot16)),
        "poll_ref_phi_reloads must reload invariant Ref GPR r13 from home {slot16}: {reloads:?}"
    );
    lo.emit_safepoint_poll(Some(latch_blk), Some(hdr_blk));
    assert!(
        lo.gp_reg_live[recv as usize],
        "invariant Ref r13 must remain live across back-edge poll when cold stub reloads it"
    );
    lo.verify_loop_header_kept_ref_owners(latch_blk);
    let bail = lo.take_latched_bailout();
    assert!(bail.is_none(), "unexpected bailout: {bail:?}");
}

#[test]
fn diamond_phi_coalescing_and_slot_coalescing_elide_copies() {
    use super::*;
    // Loop with header phi `h` fed by diamond phi `j = Phi(a1, a2)` where `a1 = h + 1`, `a2 = h + 2`.
    let mut g = Graph::empty(0);
    g.loop_carried_regs = true;
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let cond_p = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let n_p = g.add(Op::Param(1), IrType::Int, vec![], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let one = g.add(Op::Const(1), IrType::Int, vec![], Some(0));
    let two = g.add(Op::Const(2), IrType::Int, vec![], Some(0));

    let hdr_merge = g.add(Op::Merge, IrType::Control, vec![ctrl0], Some(1));
    let h = g.add(Op::Phi, IrType::Int, vec![hdr_merge, zero], Some(1));
    let loop_cmp = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![h, n_p], Some(1));
    let loop_br = g.add(Op::If, IrType::Control, vec![hdr_merge, loop_cmp], Some(1));
    let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![loop_br], Some(2));
    let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![loop_br], Some(9));

    let d_cmp = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cond_p, zero], Some(2));
    let d_br = g.add(Op::If, IrType::Control, vec![body_ctrl, d_cmp], Some(2));
    let arm1_ctrl = g.add(Op::Proj(0), IrType::Control, vec![d_br], Some(3));
    let arm2_ctrl = g.add(Op::Proj(1), IrType::Control, vec![d_br], Some(4));
    let a1 = g.add(Op::Add, IrType::Int, vec![h, one], Some(3));
    let a2 = g.add(Op::Add, IrType::Int, vec![h, two], Some(4));
    let d_merge = g.add(
        Op::Merge,
        IrType::Control,
        vec![arm1_ctrl, arm2_ctrl],
        Some(5),
    );
    let j = g.add(Op::Phi, IrType::Int, vec![d_merge, a1, a2], Some(5));
    g.nodes[hdr_merge as usize].inputs.push(d_merge);
    g.nodes[h as usize].inputs.push(j);
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, h], Some(9));

    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 8192);
    let n = g.nodes.len();

    let hdr_blk = sched
        .blocks
        .iter()
        .position(|b| b.ctrl == hdr_merge)
        .expect("header block");
    let merge_blk = sched
        .blocks
        .iter()
        .position(|b| b.ctrl == d_merge)
        .expect("diamond merge block");

    let mut gp_reg_of = vec![None; n];
    gp_reg_of[h as usize] = Some(12); // R12
    gp_reg_of[j as usize] = Some(13); // R13 (distinct before coalescing)
    lo.phi_copy_regs_on = true;
    lo.set_residency(RegResidency {
        reg_of: vec![None; n],
        gp_reg_of,
        promoted: 2,
        demoted: 0,
        peak_live: 2,
        splits: LsSplitPlan::default(),
        phi_census: PhiCensus::default(),
        poll_fp_reloads: HashMap::new(),
        caller_saved_republish: Vec::new(),
    });

    assert_eq!(lo.gp_reg_of[j as usize], Some(12));
    assert!(lo.phi_coalesced_src[j as usize]);
    assert_eq!(lo.gp_reg_of[a1 as usize], Some(12));
    assert_eq!(lo.gp_reg_of[a2 as usize], Some(12));

    lo.prealloc_phi_slots().expect("phi slots");
    lo.mark_gp_reg_live(j);
    let before = lo.buf.pos();
    lo.emit_phi_copies(merge_blk, hdr_blk);
    assert_eq!(
        lo.buf.pos(),
        before,
        "coalesced diamond-to-header phi back edge must emit 0 bytes"
    );

    // Also test forward-diamond Ref Phi slot coalescing (`dst == src_slot`).
    let mut g2 = Graph::empty(0);
    let s2 = g2.add(Op::Start, IrType::Control, vec![], Some(0));
    let c2 = g2.add(Op::Proj(0), IrType::Control, vec![s2], Some(0));
    let p_cond = g2.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let r_a = g2.add(Op::Param(1), IrType::Ref, vec![], Some(0));
    let r_b = g2.add(Op::Param(2), IrType::Ref, vec![], Some(0));
    let z2 = g2.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let cmp2 = g2.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![p_cond, z2], Some(1));
    let br2 = g2.add(Op::If, IrType::Control, vec![c2, cmp2], Some(1));
    let b1 = g2.add(Op::Proj(0), IrType::Control, vec![br2], Some(2));
    let b2 = g2.add(Op::Proj(1), IrType::Control, vec![br2], Some(3));
    let off_k = g2.add(Op::Const(16), IrType::Int, vec![], Some(0));
    let ld1 = g2.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![b1, c2, r_a, off_k],
        Some(2),
    );
    let ld2 = g2.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![b2, c2, r_b, off_k],
        Some(3),
    );
    let m2 = g2.add(Op::Merge, IrType::Control, vec![b1, b2], Some(4));
    let phi_ref = g2.add(Op::Phi, IrType::Ref, vec![m2, ld1, ld2], Some(4));
    g2.entry = s2;
    g2.exit = g2.add(Op::Return, IrType::Void, vec![m2, phi_ref], Some(5));

    let g2 = Box::leak(Box::new(g2));
    let sched2 = Box::leak(Box::new(crate::ir_schedule::schedule(g2)));
    let plan2 = Box::leak(Box::new(plan_slots(g2, sched2, None)));
    let mut lo2 = super::tests::lowerer_over(g2, sched2, plan2, 4096);
    lo2.prealloc_phi_slots().expect("ref phi slot");
    let phi_slot = lo2.node_slot[phi_ref as usize].expect("phi slot").get() as i32;
    let ld1_slot = lo2.alloc_slot_checked(ld1).expect("ld1 slot");
    assert_eq!(
        ld1_slot, phi_slot,
        "diamond arm ref value must coalesce onto spilled diamond phi slot"
    );
    let arm1_b = sched2.blocks.iter().position(|b| b.ctrl == b1).unwrap();
    let merge_b = sched2.blocks.iter().position(|b| b.ctrl == m2).unwrap();
    let before2 = lo2.buf.pos();
    lo2.emit_phi_copies(arm1_b, merge_b);
    assert_eq!(
        lo2.buf.pos(),
        before2,
        "diamond Ref phi edge with coalesced arm slot must emit 0 edge-copy bytes"
    );
}

#[test]
fn gp_load_index_rcx_folds_remat_add_inside_fused_index_and() {
    use super::*;
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let i = g.add(Op::Param(0), IrType::Int, vec![], Some(0));
    let k3 = g.add(Op::Const(3), IrType::Int, vec![], Some(0));
    let add = g.add(Op::Add, IrType::Int, vec![i, k3], Some(1));
    let m63 = g.add(Op::Const(63), IrType::Int, vec![], Some(0));
    let and = g.add(Op::And, IrType::Int, vec![add, m63], Some(2));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, and], Some(3));

    let g = Box::leak(Box::new(g));
    let sched = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, sched, None)));
    let mut lo = super::tests::lowerer_over(g, sched, plan, 4096);
    let n = g.nodes.len();
    lo.gp_reg_of = vec![None; n];
    lo.gp_reg_live = vec![false; n];
    lo.gp_reg_of[i as usize] = Some(3); // RBX
    lo.mark_gp_reg_live(i);
    lo.test_and_remat = vec![false; n];
    lo.test_and_remat[add as usize] = true;
    lo.fused_index_and = vec![None; n];
    lo.fused_index_and[and as usize] = Some((add, 63));

    lo.gp_load_index_rcx(and);
    assert_eq!(
        lo.buf.as_slice(),
        &[
            0x8D, 0x4B, 0x03, // LEA ECX, [RBX + 3]
            0x83, 0xE1, 0x3F, // AND ECX, 63
        ],
        "gp_load_index_rcx must fold Add(base, Const(3)) + And(63) into LEA + AND with zero spills"
    );
    assert_eq!(lo.index_zx_at, Some(lo.buf.pos()));
}
