use super::*;
use crate::sb_chain_fuse::{recognize_sb_chain, SbAppendKind, SbChainCode, SbChainFusion};
use std::collections::{HashMap, HashSet};

fn call_row() -> usize {
    let info: &'static crate::JitInvokeInfo = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "p/Host",
        method_name: "g",
        descriptor: "(I)I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 3,
        declaring_class_id: 0x7101,
        owner_class_id: 0,
    }));
    info as *const crate::JitInvokeInfo as usize
}

fn resolve_member(cp: u16) -> Option<(String, String, String)> {
    Some(match cp {
        1 => (
            "java/lang/StringBuilder".to_string(),
            "<init>".to_string(),
            "()V".to_string(),
        ),
        2 => (
            "java/lang/StringBuilder".to_string(),
            "append".to_string(),
            "(I)Ljava/lang/StringBuilder;".to_string(),
        ),
        3 => ("p/Host".to_string(), "g".to_string(), "(I)I".to_string()),
        4 => (
            "java/lang/StringBuilder".to_string(),
            "toString".to_string(),
            "()Ljava/lang/String;".to_string(),
        ),
        _ => return None,
    })
}

fn build_with_call_operand(code: &[u8], call_pc: usize) -> Graph {
    let targets = crate::bytecode_analysis::branch_target_map(code, code.len());
    let src = SbChainCode {
        code,
        branch_targets: &targets,
        handlers: &[],
    };
    let invoke_at = |pc: usize| {
        let cp = u16::from_be_bytes([code[pc + 1], code[pc + 2]]);
        resolve_member(cp)
    };
    let chain = recognize_sb_chain(&src, 0, &invoke_at, &|_| None, &|_| None)
        .expect("call-operand chain recognizes");
    assert!(chain.has_call);

    let mut b = IrBuilder::new(1, 2);
    b.set_param_types(&[IrType::Int]);
    b.set_new_info(HashMap::from([(0usize, (7u32, 0usize))]), HashSet::new());
    b.set_invoke_info(HashMap::from([(call_pc, (call_row(), 1usize, b'I'))]));
    b.set_sb_chain_fusions(HashMap::from([(0usize, SbChainFusion { chain, site: 1 })]));
    b.build(code, code.len()).expect("IR build succeeds")
}

#[test]
fn stack_call_operand_chain_attaches_virtual_builder_snapshot() {
    // new StringBuilder; dup; invokespecial <init>;
    // iload_0; append(I);
    // iload_0; invokestatic g(I)I; append(I);
    // toString(); areturn
    let code: [u8; 23] = [
        0xbb, 0x00, 0x09, // 0: new #9
        0x59, // 3: dup
        0xb7, 0x00, 0x01, // 4: invokespecial #1 <init>()V
        0x1a, // 7: iload_0
        0xb6, 0x00, 0x02, // 8: invokevirtual #2 append(I)
        0x1a, // 11: iload_0
        0xb8, 0x00, 0x03, // 12: invokestatic #3 g(I)I
        0xb6, 0x00, 0x02, // 15: invokevirtual #2 append(I)
        0xb6, 0x00, 0x04, // 18: invokevirtual #4 toString()
        0xb0, // 21: areturn
        0x00, // 22: pad
    ];
    let g = build_with_call_operand(&code[..22], 12);
    let sp = g
        .safepoints
        .iter()
        .find(|s| s.bci == 12)
        .expect("call-site safepoint at pc 12");
    assert_eq!(sp.sb_virtual_builders.len(), 1);
    let vb = &sp.sb_virtual_builders[0];
    assert_eq!(vb.stack_slot, Some(0));
    assert_eq!(vb.local_slot, None);
    assert_eq!(vb.parts.len(), 1);
    assert!(matches!(
        vb.parts[0],
        SbVirtualPart::Value {
            kind: SbAppendKind::Int,
            ..
        }
    ));
}

#[test]
fn local_call_operand_chain_attaches_virtual_builder_to_stack_and_local() {
    // new StringBuilder; dup; invokespecial <init>; astore_1;
    // aload_1; iload_0; append(I); pop;
    // aload_1; iload_0; invokestatic g(I)I; append(I); pop;
    // aload_1; toString(); areturn
    let code: [u8; 29] = [
        0xbb, 0x00, 0x09, // 0: new #9
        0x59, // 3: dup
        0xb7, 0x00, 0x01, // 4: invokespecial #1 <init>()V
        0x4c, // 7: astore_1
        0x2b, // 8: aload_1
        0x1a, // 9: iload_0
        0xb6, 0x00, 0x02, // 10: invokevirtual #2 append(I)
        0x57, // 13: pop
        0x2b, // 14: aload_1
        0x1a, // 15: iload_0
        0xb8, 0x00, 0x03, // 16: invokestatic #3 g(I)I
        0xb6, 0x00, 0x02, // 19: invokevirtual #2 append(I)
        0x57, // 22: pop
        0x2b, // 23: aload_1
        0xb6, 0x00, 0x04, // 24: invokevirtual #4 toString()
        0xb0, // 27: areturn
        0x00, // 28: pad
    ];
    let g = build_with_call_operand(&code[..28], 16);
    let sp = g
        .safepoints
        .iter()
        .find(|s| s.bci == 16)
        .expect("call-site safepoint at pc 16");
    assert_eq!(sp.sb_virtual_builders.len(), 1);
    let vb = &sp.sb_virtual_builders[0];
    assert_eq!(vb.stack_slot, Some(0));
    assert_eq!(vb.local_slot, Some(1));
    assert_eq!(vb.parts.len(), 1);
    assert!(matches!(
        vb.parts[0],
        SbVirtualPart::Value {
            kind: SbAppendKind::Int,
            ..
        }
    ));
}

#[test]
fn call_free_chain_with_getfield_operand_stamps_pre_new_snapshot_for_post_optimize_verify() {
    // Mirrors `java/util/Calendar$Builder.build()` (`new StringBuilder().append(i).append(h.s).toString()`):
    // a call-free fused StringBuilder chain suppresses intermediate snapshots in `(new_pc..=to_string_pc)`,
    // so an interior `getfield` (`Op::Load(MemKind::Ref)`) must receive the pre-`new` snapshot and `bci`
    // for `ir_verify::verify(..., PHASE_POST_OPTIMIZE)` to accept the graph.
    let code: [u8; 22] = [
        0xbb, 0x00, 0x09, // 0: new #9
        0x59, // 3: dup
        0xb7, 0x00, 0x01, // 4: invokespecial #1 <init>()V
        0x1b, // 7: iload_1
        0xb6, 0x00, 0x02, // 8: invokevirtual #2 append(I)Ljava/lang/StringBuilder;
        0x2a, // 11: aload_0 (nullable static param `p/Host`)
        0xb4, 0x00, 0x05, // 12: getfield #5 p/Host.type:Ljava/lang/String;
        0xb6, 0x00, 0x06, // 15: invokevirtual #6 append(Ljava/lang/String;)Ljava/lang/StringBuilder;
        0xb6, 0x00, 0x04, // 18: invokevirtual #4 toString()Ljava/lang/String;
        0xb0, // 21: areturn
    ];
    let targets = crate::bytecode_analysis::branch_target_map(&code, code.len());
    let src = SbChainCode {
        code: &code,
        branch_targets: &targets,
        handlers: &[],
    };
    let invoke_at = |pc: usize| {
        let cp = u16::from_be_bytes([code[pc + 1], code[pc + 2]]);
        match cp {
            6 => Some((
                "java/lang/StringBuilder".to_string(),
                "append".to_string(),
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;".to_string(),
            )),
            _ => resolve_member(cp),
        }
    };
    let chain = recognize_sb_chain(
        &src,
        0,
        &invoke_at,
        &|_| None,
        &|cp| (cp == 5).then_some(b'L'),
    )
    .expect("call-free chain with getfield operand must recognize");
    assert!(!chain.has_call);

    let mut b = IrBuilder::new(2, 3);
    b.set_param_types(&[IrType::Ref, IrType::Int]);
    b.set_new_info(HashMap::from([(0usize, (7u32, 0usize))]), HashSet::new());
    b.set_field_info(HashMap::from([(12usize, (0usize, b'L'))]));
    b.set_sb_chain_fusions(HashMap::from([(0usize, SbChainFusion { chain, site: 1 })]));
    let g = b.build(&code, code.len()).expect("IR build succeeds");

    let verify_res = crate::ir_verify::verify_graph(
        &g,
        crate::ir_verify::PHASE_POST_OPTIMIZE,
        crate::ir_verify::VerifyOptions::all(),
    );
    assert!(
        verify_res.is_ok(),
        "call-free fused StringBuilder chain with interior getfield must pass post-optimize IR verify: {verify_res:?}"
    );
}
