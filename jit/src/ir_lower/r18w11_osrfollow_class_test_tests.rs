use super::*;

/// Every jump of the fused class test lands where its comment says: the
/// null arm on `OR EAX, 1`, the non-plain arm and the compare's exit on the
/// end, and the class id is the compare's immediate.
#[test]
fn the_fused_class_test_jumps_land_on_their_targets() {
    let b = exact_class_test_flags_bytes(0x1234_5678);
    let target = |at: usize| at + 2 + usize::from(b[at + 1]);
    assert_eq!(&b[..3], &[0x48, 0x85, 0xC0]);
    assert_eq!(b[3], 0x74, "JZ");
    assert_eq!(
        &b[target(3)..target(3) + 3],
        &[0x83, 0xC8, 0x01],
        "null -> OR EAX, 1"
    );
    assert_eq!(b[9], 0x75, "JNE");
    assert_eq!(target(9), b.len(), "non-plain -> done with ZF=0");
    assert_eq!(&b[11..14], &[0x81, 0x78, 0x00]);
    assert_eq!(&b[14..18], &0x1234_5678u32.to_le_bytes());
    assert_eq!(b[18], 0xEB, "JMP");
    assert_eq!(target(18), b.len(), "compare -> done");
    assert_eq!(b[7], cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8);
    assert_eq!(b[8], cratonvm_types::KIND_TAG_BYTE_MASK);
}

// Default ON (`=0` kills), and only the `If` arm reads a fused `ExactClassIs`: its own arm
// emits nothing when fused, and the branch takes `JE`.

#[cfg(target_arch = "x86_64")]
#[test]
fn direct_branch_exact_class_is_and_cmp_zero_omit_or_eax_and_jmp_diamond() {
    use crate::ir::{CmpOp, Graph, IrType, Op};

    enum Form {
        Direct,
        CmpNeZero,
        CmpEqZero,
    }

    let build_and_run = |form: Form, non_null: bool| {
        let mut g = Graph::empty(0);
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let _mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
        if non_null {
            g.receiver_param = Some(0);
        }
        let cls = g.add(Op::ExactClassIs { class_id: 77 }, IrType::Int, vec![obj], Some(0));
        let cond = match form {
            Form::Direct => cls,
            Form::CmpNeZero => {
                let z = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
                g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cls, z], Some(0))
            }
            Form::CmpEqZero => {
                let z = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
                g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![cls, z], Some(0))
            }
        };
        let iff = g.add(Op::If, IrType::Control, vec![ctrl, cond], Some(0));
        let t_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
        let f_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
        let one = g.add(Op::Const(1), IrType::Int, vec![], Some(1));
        let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(2));
        let merge = g.add(Op::Merge, IrType::Control, vec![t_ctrl, f_ctrl], Some(3));
        let phi = g.add(Op::Phi, IrType::Int, vec![merge, one, zero], Some(3));
        g.entry = start;
        g.exit = g.add(Op::Return, IrType::Void, vec![merge, phi], Some(3));
        let schedule = crate::ir_schedule::schedule(&g);
        // SAFETY: zeroed helpers are valid for this helper-free graph.
        let helpers: crate::JitRuntimeHelpers = unsafe { std::mem::zeroed() };
        let cm = super::lower(&g, &schedule, 1, 1, &helpers).expect("lowers");
        let code = cm.code_bytes();
        assert!(
            !code.windows(3).any(|w| w == [0x83, 0xC8, 0x01]),
            "direct branch must not emit OR EAX, 1"
        );
        assert!(
            !code.windows(2).any(|w| w == [0xEB, 0x03]),
            "direct branch must not emit JMP +3 diamond"
        );
        if non_null {
            assert!(
                !code.windows(3).any(|w| w == [0x48, 0x85, 0xC0]),
                "non-null receiver must elide TEST RAX, RAX"
            );
        }

        let call_obj = |class_id: u32, kind_byte: u8| -> i32 {
            let mut header = [0u64; 4];
            let base = header.as_mut_ptr().cast::<u8>();
            // SAFETY: writes fit inside the 32-byte aligned buffer.
            unsafe {
                base.cast::<u32>().write(class_id);
                *base.add(cratonvm_types::KIND_TAGS_BYTE_OFFSET) = kind_byte;
                cm.try_call(&[base as i64]).expect("call") as i32
            }
        };
        let plain = cratonvm_types::ObjectKind::Object as u8;
        let expected_hit = if matches!(form, Form::CmpEqZero) { 0 } else { 1 };
        let expected_miss = 1 - expected_hit;
        assert_eq!(call_obj(77, plain), expected_hit, "exact class hit");
        assert_eq!(call_obj(78, plain), expected_miss, "wrong class miss");
        assert_eq!(call_obj(77, plain | 1), expected_miss, "array miss");
        if !non_null {
            // SAFETY: null pointer is handled without dereferencing.
            let null_ans = unsafe { cm.try_call(&[0]).expect("call") as i32 };
            assert_eq!(null_ans, expected_miss, "null miss");
        }
    };

    build_and_run(Form::Direct, false);
    build_and_run(Form::Direct, true);
    build_and_run(Form::CmpNeZero, false);
    build_and_run(Form::CmpEqZero, false);
    build_and_run(Form::CmpEqZero, true);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn exact_class_resident_gpr_and_guard_non_null_elision() {
    use crate::ir::{CmpOp, Graph, IrType, Op};

    // 1. Resident GPR (R12) + Guard(ExactClassIs) non-null elision and propagation.
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let null = g.add(Op::Const(0), IrType::Ref, vec![], Some(0));
    let nn_cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![obj, null], Some(0));
    let _nn_guard = g.add(Op::Guard { bci: 0 }, IrType::Void, vec![ctrl, nn_cmp], Some(0));
    let cls = g.add(Op::ExactClassIs { class_id: 99 }, IrType::Int, vec![obj], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(0));
    let cls_ne = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![cls, zero], Some(0));
    let guard = g.add(Op::Guard { bci: 1 }, IrType::Void, vec![ctrl, cls_ne], Some(1));
    g.entry = start;
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, obj], Some(2));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(0, vec![obj], vec![], vec![]));
    g.push_safepoint(crate::ir::SafepointSnapshot::new(1, vec![obj], vec![], vec![]));

    let g = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 16384);
    lo.prepare_fusion_tables();
    let n = g.nodes.len();
    let mut gp_reg_of = vec![None; n];
    gp_reg_of[obj as usize] = Some(12); // R12
    lo.set_residency(super::RegResidency {
        reg_of: vec![None; n],
        gp_reg_of,
        promoted: 1,
        demoted: 0,
        peak_live: 0,
        splits: Default::default(),
        phi_census: Default::default(),
        poll_fp_reloads: Default::default(),
        caller_saved_republish: Vec::new(),
    });
    lo.alloc_slot(obj);
    lo.mark_gp_reg_live(obj);
    lo.cur_lower_block = 0;

    let pos0 = lo.buf.pos();
    lo.cur_def = Some(guard);
    lo.emit_exact_class_guard_branches(obj, 99, false, 0x1000);
    let guard_bytes = &lo.buf.as_slice()[pos0..];
    // `block_guard_proves_non_null` sees `_nn_guard`, so no TEST R12, R12 (`4D 85 E4`).
    assert!(
        !guard_bytes.windows(3).any(|w| w == [0x4D, 0x85, 0xE4]),
        "non-null block guard must elide TEST R12, R12"
    );
    // Tests R12 directly (`41 F6 44 24 <kind> <mask>` and `41 81 3C 24 <99>`).
    assert!(
        guard_bytes.windows(6).any(|w| {
            w == [
                0x41,
                0xF6,
                0x44,
                0x24,
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                cratonvm_types::KIND_TAG_BYTE_MASK,
            ]
        }),
        "must test kind tags byte via resident R12"
    );
    assert!(
        guard_bytes
            .windows(4)
            .any(|w| w == [0x41, 0x81, 0x3C, 0x24]),
        "must compare class word via resident R12"
    );
    assert!(
        !guard_bytes.windows(3).any(|w| w == [0x83, 0xC8, 0x01]),
        "must not emit OR EAX, 1"
    );

    // Unfused ExactClassIs Guard also notes receiver non-null.
    lo.null_proven_receivers.clear();
    assert!(!lo.receiver_already_non_null(obj));
    lo.note_unfused_exact_class_guard_if_proven(cls_ne);
    assert!(lo.receiver_already_non_null(obj));

    // ClassWordOf on resident R12 with non-null elides TEST R12, R12 and uses MOVSXD RAX, [R12].
    let cw_pos = lo.buf.pos();
    lo.emit_class_word_of_for(obj);
    let cw_bytes = &lo.buf.as_slice()[cw_pos..];
    assert!(
        !cw_bytes.windows(3).any(|w| w == [0x4D, 0x85, 0xE4]),
        "ClassWordOf on non-null R12 must elide null test"
    );
    assert!(
        cw_bytes.windows(4).any(|w| w == [0x49, 0x63, 0x04, 0x24]),
        "ClassWordOf must emit MOVSXD RAX, DWORD [R12]"
    );
}
