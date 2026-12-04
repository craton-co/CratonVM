use super::{
    arm_trap_capture, bind_trap_capture_owner, osr_dedupe_inputs, osr_dedupe_matches,
    suspend_trap_capture_for_foreign_checked, trap_capture_armed, BacktraceFrame, OsrDedupeInput,
    StackTraceEntry,
};
use crate::classloading::ClassId;
use crate::jit::conservative_roots::{ActiveCompiledFrame, InlinedLevel};
use crate::runtime::frame::Frame;
use crate::vm::realms::backtrace_ids::{BacktraceFrameIds, HOLDER_HEADER_WORDS, HOLDER_MAGIC};
use std::sync::Arc;

fn frame_with_code(code: &[u8], last_instr_pc: usize) -> Frame {
    let mut f = Frame::new(
        ClassId::new(1),
        "probe/Target".to_string(),
        "run".to_string(),
        "()V".to_string(),
        None,
        code.to_vec(),
        vec![],
        2,
        2,
        &[],
    );
    f.last_instr_pc = last_instr_pc;
    f
}

fn compiled_at_interp_depth(interp_depth: u32, method: &str) -> ActiveCompiledFrame {
    ActiveCompiledFrame {
        inline_chain_shared: None,
        frame_rbp: None,
        interp_depth,
        chain_index: 0,
        label: Arc::from(format!("probe/Target.{method}:()V")),
        owner_class_id: 1,
        cm_ptr: 0,
        bci: 4,
        inline_chain: vec![InlinedLevel {
            label: Arc::from("java/lang/Throwable.<init>:()V"),
            bci: 0,
            class_id: 2,
            hidden: None,
        }],
        chain_exact: true,
        trap_site_exact: false,
        chain_poisoned: false,
        compile_cp_stamp: Some(0),
        fast_throw_c2_tier: false,
        artifact_id: 0,
    }
}

#[test]
fn osr_dedupe_matches_agrees_with_osr_dedupe_inputs() {
    // 0xb6 = invokevirtual, 0xb1 = return
    let frames = vec![
        frame_with_code(&[0xb6, 0x00, 0x01, 0xb1], 0),
        frame_with_code(&[0xb1], 0),
    ];
    let compiled = vec![
        compiled_at_interp_depth(0, "a"),
        compiled_at_interp_depth(1, "run"),
        compiled_at_interp_depth(2, "run"),
        compiled_at_interp_depth(99, "d"),
    ];
    let expected = osr_dedupe_inputs(&frames, &compiled, &mut |i| Some(i + 10));
    assert_eq!(expected.len(), 2);
    assert!(osr_dedupe_matches(
        &frames,
        &compiled,
        &expected,
        &mut |i| Some(i + 10)
    ));
    assert!(!osr_dedupe_matches(
        &frames,
        &compiled,
        &expected[..1],
        &mut |i| Some(i + 10)
    ));
    let mut wrong_len = expected.clone();
    wrong_len.push(OsrDedupeInput {
        live: None,
        can_osr_enter: false,
        suspended_at_invoke: false,
    });
    assert!(!osr_dedupe_matches(
        &frames,
        &compiled,
        &wrong_len,
        &mut |i| Some(i + 10)
    ));
    assert!(!osr_dedupe_matches(
        &frames,
        &compiled,
        &expected,
        &mut |_| None
    ));
}

#[test]
fn backtrace_frame_ids_encode_rejects_entry_frames() {
    let ids = BacktraceFrameIds::default();
    let encodable = vec![
        BacktraceFrame::Compiled {
            label: Arc::from("probe/Target.spin:()V"),
            owner_class_id: 1,
            bci: 12,
            cp_stamp: Some(3),
        },
        BacktraceFrame::Inlined {
            label: Arc::from("probe/Target.throwNew:()V"),
            class_id: 1,
            bci: 4,
            cp_stamp: Some(3),
            hidden: Some(false),
        },
    ];
    let full = ids.encode(&encodable, 42).expect("encoded");
    assert_eq!(full.len(), HOLDER_HEADER_WORDS + encodable.len());
    assert_eq!(full[0], HOLDER_MAGIC);
    assert_eq!(full[1], 42);

    let with_entry = vec![
        encodable[0].clone(),
        BacktraceFrame::Entry(StackTraceEntry {
            class_name: Arc::from("probe/Entry"),
            method_name: Arc::from("main"),
            method_descriptor: Some(Arc::from("([Ljava/lang/String;)V")),
            source_file: None,
            line_number: -1,
            byte_code_index: 0,
            class_id: None,
            method_index: None,
        }),
    ];
    assert!(ids.encode(&with_entry, 42).is_none());
}

#[test]
fn suspend_trap_capture_for_foreign_checked_matches_state() {
    let owner = ClassId::new(11);
    let foreign = ClassId::new(12);
    assert!(!trap_capture_armed());
    let (armed, guard) = suspend_trap_capture_for_foreign_checked(foreign);
    assert!(!armed && guard.is_none());

    let armed_handle = arm_trap_capture(Vec::new(), 0).expect("armed");
    bind_trap_capture_owner(owner);
    assert!(trap_capture_armed());
    let (armed_owner, guard_owner) = suspend_trap_capture_for_foreign_checked(owner);
    assert!(armed_owner && guard_owner.is_none());

    let (armed_foreign, guard_foreign) = suspend_trap_capture_for_foreign_checked(foreign);
    assert!(!armed_foreign && guard_foreign.is_some());
    assert!(!trap_capture_armed());
    drop(guard_foreign);
    assert!(trap_capture_armed());
    let _ = armed_handle.disarm();
}
