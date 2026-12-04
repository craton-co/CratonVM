// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::deopt::DespecRegistry;
use crate::ir::{MemKind, SafepointSnapshot};

#[test]
fn cha_leaf_instanceof_and_checkcast_strengthen_to_exact_class() {
    let (ptr, len) = crate::intern_typecheck_target_with_finality("w2/ChaLeafBox", Some(313), false);
    let mut g = Graph::empty(1);
    g.cha_leaf_classes.insert(313);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: ptr as usize,
            name_len: len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem, obj],
        Some(1),
    );
    let iff = g.add(Op::If, IrType::Control, vec![ctrl, inst], Some(2));
    let hit_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(2));
    let miss_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(2));
    g.push_safepoint(SafepointSnapshot::new(3, vec![obj], vec![], vec![]));
    let cast = g.add(
        Op::CheckCast {
            name_ptr: ptr as usize,
            name_len: len,
        },
        IrType::Ref,
        vec![hit_ctrl, mem, obj],
        Some(3),
    );
    let unbox = g.add(
        Op::Unbox {
            op: crate::ir::UnboxOp::IntValue,
            class_id: 313,
        },
        IrType::Int,
        vec![hit_ctrl, cast, cast],
        Some(4),
    );
    let join = g.add(Op::Merge, IrType::Control, vec![hit_ctrl, miss_ctrl], Some(5));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let phi = g.add(Op::Phi, IrType::Int, vec![join, unbox, zero], Some(5));
    g.exit = g.add(Op::Return, IrType::Void, vec![join, phi], Some(6));

    let folded = final_typecheck_fold(&mut g);
    assert_eq!(folded, 1);
    assert_eq!(g.nodes[inst as usize].op, Op::ExactClassIs { class_id: 313 });

    let despec = crate::deopt::DespecRegistry::new();
    let strengthened = strengthen_final_checkcast_to_guard(&mut g, &despec, "w2/Test.m:()V");
    assert_eq!(strengthened, 1);
    assert_eq!(
        g.nodes[cast as usize].op,
        Op::Guard { bci: 3 },
        "CheckCast must be converted in-place into Op::Guard retaining its earlier NodeId"
    );
    assert!(cast < unbox);

    let sched = crate::ir_schedule::schedule(&g);
    let unbox_blk = sched.node_to_block[unbox as usize];
    let guard_pos = sched.blocks[unbox_blk]
        .nodes
        .iter()
        .position(|&id| id == cast)
        .expect("Guard in same block as Unbox");
    let unbox_pos = sched.blocks[unbox_blk]
        .nodes
        .iter()
        .position(|&id| id == unbox)
        .expect("Unbox scheduled");
    assert!(
        guard_pos < unbox_pos,
        "Guard(ExactClassIs) must schedule ahead of Op::Unbox"
    );
}

#[test]
fn non_leaf_non_final_instanceof_stays_unchanged() {
    let (ptr, len) = crate::intern_typecheck_target_with_finality("w2/OpenBase", Some(314), false);
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let inst = g.add(
        Op::InstanceOf {
            name_ptr: ptr as usize,
            name_len: len,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl, mem, obj],
        Some(1),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, inst], Some(2));

    assert_eq!(
        checkcast_exact_target_in_graph(&g, ptr as usize, len),
        None
    );
    assert_eq!(final_typecheck_fold(&mut g), 0);
}

#[test]
fn strengthen_final_checkcast_licenses_downstream_load_after_guard() {
    let (name_ptr, name_len) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(42), true);
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let off = g.add(Op::Const(12), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![obj], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(14, vec![obj], vec![], vec![]));
    let sp14 = (g.safepoints.len() - 1) as u32;

    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![ctrl, mem0, obj],
        Some(10),
    );
    g.set_node_frame_snapshot(cast, sp10);

    let load = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, cast, cast, off],
        Some(14),
    );
    g.set_node_frame_snapshot(load, sp14);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, load], Some(20));

    let despec = DespecRegistry::default();
    let converted = strengthen_final_checkcast_to_guard(&mut g, &despec, "T.f(Object)I");
    assert_eq!(converted, 1);

    let guard = g
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Guard { bci: 10 }))
        .expect("strengthened ExactClassIs guard") as NodeId;
    assert_eq!(
        g.nodes[load as usize].inputs.as_slice(),
        &[ctrl, mem0, obj, off, guard]
    );

    let sched = schedule(&g);
    let b = sched.node_to_block[guard as usize];
    assert_eq!(b, sched.node_to_block[load as usize]);
    let g_pos = sched.blocks[b]
        .nodes
        .iter()
        .position(|&id| id == guard)
        .expect("guard in block");
    let l_pos = sched.blocks[b]
        .nodes
        .iter()
        .position(|&id| id == load)
        .expect("load in block");
    assert!(g_pos < l_pos, "ir_schedule must emit guard before licensed Load");

    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("IR must verify with licensed 5-input Load");
}

#[test]
fn strengthen_final_checkcast_in_place_keeps_guard_before_store() {
    let (name_ptr, name_len) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(42), true);
    let mut g = Graph::empty(2);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let val = g.add(Op::Param(1), IrType::Int, vec![start], None);
    let off = g.add(Op::Const(12), IrType::Int, vec![], None);

    g.push_safepoint(SafepointSnapshot::new(10, vec![obj], vec![], vec![]));
    let sp10 = (g.safepoints.len() - 1) as u32;
    g.push_safepoint(SafepointSnapshot::new(14, vec![obj], vec![], vec![]));
    let sp14 = (g.safepoints.len() - 1) as u32;

    let cast = g.add(
        Op::CheckCast {
            name_ptr: name_ptr as usize,
            name_len,
        },
        IrType::Ref,
        vec![ctrl, mem0, obj],
        Some(10),
    );
    g.set_node_frame_snapshot(cast, sp10);

    let store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![ctrl, cast, cast, off, val],
        Some(14),
    );
    g.set_node_frame_snapshot(store, sp14);
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl], Some(20));

    let despec = DespecRegistry::default();
    let converted = strengthen_final_checkcast_to_guard(&mut g, &despec, "T.put(Object,I)V");
    assert_eq!(converted, 1);
    assert!(matches!(g.nodes[cast as usize].op, Op::Guard { bci: 10 }));
    assert_eq!(
        g.nodes[store as usize].inputs.as_slice(),
        &[ctrl, mem0, obj, off, val]
    );

    let sched = schedule(&g);
    let b = sched.node_to_block[cast as usize];
    assert_eq!(b, sched.node_to_block[store as usize]);
    let g_pos = sched.blocks[b]
        .nodes
        .iter()
        .position(|&id| id == cast)
        .expect("guard in block");
    let s_pos = sched.blocks[b]
        .nodes
        .iter()
        .position(|&id| id == store)
        .expect("store in block");
    assert!(
        g_pos < s_pos,
        "in-place guard must still schedule strictly before Op::Store"
    );

    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("IR must verify with in-place guard before Op::Store");
}

#[test]
fn chained_final_instanceof_ladder_rewires_memory_phi_to_live_memory_token() {
    let (p_int, l_int) =
        crate::intern_typecheck_target_with_finality("java/lang/Integer", Some(15), true);
    let (p_str, l_str) =
        crate::intern_typecheck_target_with_finality("java/lang/String", Some(6), true);
    let (p_lng, l_lng) =
        crate::intern_typecheck_target_with_finality("java/lang/Long", Some(16), true);

    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));

    let inst1 = g.add(
        Op::InstanceOf {
            name_ptr: p_int as usize,
            name_len: l_int,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![ctrl0, mem0, obj],
        Some(1),
    );
    let if1 = g.add(Op::If, IrType::Control, vec![ctrl0, inst1], Some(2));
    let hit1 = g.add(Op::Proj(0), IrType::Control, vec![if1], Some(2));
    let miss1 = g.add(Op::Proj(1), IrType::Control, vec![if1], Some(2));

    let inst2 = g.add(
        Op::InstanceOf {
            name_ptr: p_str as usize,
            name_len: l_str,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![miss1, inst1, obj],
        Some(4),
    );
    let if2 = g.add(Op::If, IrType::Control, vec![miss1, inst2], Some(5));
    let hit2 = g.add(Op::Proj(0), IrType::Control, vec![if2], Some(5));
    let miss2 = g.add(Op::Proj(1), IrType::Control, vec![if2], Some(5));

    let inst3 = g.add(
        Op::InstanceOf {
            name_ptr: p_lng as usize,
            name_len: l_lng,
            seen_cell: 0,
            header_only: false,
        },
        IrType::Int,
        vec![miss2, inst2, obj],
        Some(7),
    );
    let if3 = g.add(Op::If, IrType::Control, vec![miss2, inst3], Some(8));
    let hit3 = g.add(Op::Proj(0), IrType::Control, vec![if3], Some(8));
    let miss3 = g.add(Op::Proj(1), IrType::Control, vec![if3], Some(8));

    let join = g.add(
        Op::Merge,
        IrType::Control,
        vec![hit1, hit2, hit3, miss3],
        Some(10),
    );
    let mem_phi = g.add(
        Op::Phi,
        IrType::Memory,
        vec![join, inst1, inst2, inst3, inst3],
        Some(10),
    );
    let c1 = g.add(Op::Const(1), IrType::Int, vec![], None);
    let c2 = g.add(Op::Const(2), IrType::Int, vec![], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let c0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let val_phi = g.add(
        Op::Phi,
        IrType::Int,
        vec![join, c1, c2, c3, c0],
        Some(10),
    );
    let off = g.add(Op::Const(12), IrType::Int, vec![], None);
    let _st = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![join, mem_phi, obj, off, val_phi],
        Some(11),
    );
    g.exit = g.add(Op::Return, IrType::Void, vec![join, val_phi], Some(12));

    let folded = final_typecheck_fold(&mut g);
    assert_eq!(folded, 3);
    assert_eq!(
        &g.nodes[mem_phi as usize].inputs[1..],
        &[mem0, mem0, mem0, mem0],
        "every arm of Memory Phi must be rewired to mem0, never a mutated ExactClassIs"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("chained final InstanceOf ladder must pass post-optimize IR verification");
}

/// H2 `ObjectDataType.getTypeId`: `instanceof Integer` then `instanceof String`,
/// the second threading memory through the first. Both strengthen, and the
/// call after them must end up on the entry memory, not on the first
/// (now pure) `ExactClassIs` — the verifier rejected the whole compile.
#[test]
fn chained_final_instanceofs_rewire_memory_past_each_other() {
    let (pa, la) = crate::intern_typecheck_target_with_finality("w2/ChainA", Some(315), true);
    let (pb, lb) = crate::intern_typecheck_target_with_finality("w2/ChainB", Some(316), true);
    let mut g = Graph::empty(1);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let inst = |g: &mut Graph, p: usize, l, m, bci| {
        g.add(
            Op::InstanceOf { name_ptr: p, name_len: l, seen_cell: 0, header_only: false },
            IrType::Int,
            vec![ctrl, m, obj],
            Some(bci),
        )
    };
    let a = inst(&mut g, pa as usize, la, mem, 1);
    let b = inst(&mut g, pb as usize, lb, a, 2);
    let call = g.add(Op::Call { info_ptr: 0 }, IrType::Void, vec![ctrl, b, obj], Some(3));
    let sum = g.add(Op::Add, IrType::Int, vec![a, b], Some(4));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, sum], Some(5));

    assert_eq!(strengthen_final_instanceof(&mut g), 2);
    assert_eq!(g.nodes[a as usize].op, Op::ExactClassIs { class_id: 315 });
    assert_eq!(g.nodes[b as usize].op, Op::ExactClassIs { class_id: 316 });
    assert_eq!(g.nodes[call as usize].inputs[1], mem);
}
