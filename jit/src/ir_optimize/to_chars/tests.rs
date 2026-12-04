// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

static TO_CHARS: crate::JitInvokeInfo = crate::JitInvokeInfo {
    class_name: "java/lang/Character",
    method_name: "toChars",
    descriptor: "(I)[C",
    num_jit_args: 1,
    return_type: b'[',
    invoke_kind: 3,
    declaring_class_id: 0,
    owner_class_id: 0,
};

#[test]
fn to_chars_exposes_bmp_and_supplementary_arrays_with_ordered_stores() {
    for (cp, index, width) in [(0xd800, 0, 1), (0x10ffff, 1, 2)] {
        let (mut graph, call, length, load) = call_and_reads(cp, index);
        // SAFETY: every call's info pointer in this test graph belongs to this compilation.
        assert_eq!(unsafe { expose_local_arrays(&mut graph, |_| true) }, [call]);
        let array = &graph.nodes[call as usize];
        assert!(matches!(
            array.op,
            Op::NewArray {
                element_type: 5,
                ..
            }
        ));
        assert_eq!(graph.nodes[array.inputs[2] as usize].op, Op::Const(width));
        let memory = graph.nodes[load as usize].inputs[1];
        assert_ne!(memory, call);
        assert_eq!(graph.nodes[length as usize].inputs[1], memory);
        assert_eq!(
            graph.nodes[memory as usize].op,
            Op::ArrayStore(MemKind::Char)
        );
    }
}

#[test]
fn to_chars_preserves_invalid_unresolved_out_of_bounds_and_escaping_calls() {
    for (cp, index, resolved, escaping) in [
        (-1, 0, true, false),
        (0x110000, 0, true, false),
        (65, 1, true, false),
        (65, 0, false, false),
        (65, 0, true, true),
    ] {
        let (mut graph, call, _, _) = call_and_reads(cp, index);
        if escaping {
            graph.add(Op::Return, IrType::Void, vec![graph.entry, call], None);
        }
        // SAFETY: every call's info pointer in this test graph belongs to this compilation.
        assert!(unsafe { expose_local_arrays(&mut graph, |_| resolved) }.is_empty());
        assert!(matches!(graph.nodes[call as usize].op, Op::Call { .. }));
    }
}

#[test]
fn to_chars_uses_static_owner_at_spliced_pc() {
    let (mut graph, call, _, _) = call_and_reads(65, 0);
    let pc = 64;
    graph.nodes[call as usize].bytecode_pc = Some(pc);
    let rows = crate::ir::IrInlineTables {
        static_invoke_owners: [(pc, 19)].into(),
        ..Default::default()
    };
    let mut merged = crate::ir::IrInlineTables::default();
    crate::merge_ir_inline_tables(&mut merged, rows);
    assert_eq!(
        // SAFETY: every call's info pointer in this test graph belongs to this compilation.
        unsafe {
            expose_local_arrays(&mut graph, |pc| {
                merged.static_invoke_owners.get(&pc) == Some(&19)
            })
        },
        [call]
    );
}

#[test]
fn to_chars_prunes_post_call_of_safepoint_snapshot() {
    let (mut graph, call, _, _) = call_and_reads(65, 0);
    let mut sp = crate::ir::SafepointSnapshot::new(2, vec![crate::ir::NO_NODE], vec![call], vec![]);
    sp.post_call_of = call;
    graph.push_safepoint(sp);
    // SAFETY: every call's info pointer in this test graph belongs to this compilation.
    assert_eq!(unsafe { expose_local_arrays(&mut graph, |_| true) }, [call]);
    assert!(
        !graph.safepoints.iter().any(|s| s.post_call_of == call),
        "post_call_of snapshot referencing rewritten Op::NewArray must be pruned"
    );
}

fn call_and_reads(cp: i64, index: i64) -> (Graph, NodeId, NodeId, NodeId) {
    let mut graph = Graph::empty(0);
    let start = graph.add(Op::Start, IrType::Control, vec![], None);
    graph.entry = start;
    let ctrl = graph.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = graph.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let cp = int_const(&mut graph, cp);
    let index = int_const(&mut graph, index);
    let call = graph.add(
        Op::Call {
            info_ptr: &TO_CHARS as *const _ as usize,
        },
        IrType::Ref,
        vec![ctrl, mem, cp],
        Some(1),
    );
    let length = graph.add(
        Op::ArrayLength,
        IrType::Int,
        vec![ctrl, call, call],
        Some(5),
    );
    let load = graph.add(
        Op::ArrayLoad(MemKind::Char),
        IrType::Int,
        vec![ctrl, call, call, index],
        Some(7),
    );
    (graph, call, length, load)
}
