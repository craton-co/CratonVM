// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, Graph, IrBuilder, IrType, MemKind, Op, SafepointSnapshot};
use crate::{
    enter_ir_collection_layouts_scope, intern_typecheck_target_with_finality, IrCollectionLayouts,
    IrHashMapLayout, JitInvokeInfo,
};
use std::collections::HashMap;

#[test]
fn store_ref_counted_loop_unrolls_4x_and_preserves_mem_chain() {
    // `for (int i = 0; i < n; i++) obj.ref = arr[i & 1023]; return s;`
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let arr = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let obj = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(1023), IrType::Int, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![arr, obj, n], vec![], vec![]));

    let region = g.add(Op::Region, IrType::Control, vec![c0], Some(1));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(1));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(1));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(1));
    g.push_input(region, stay);

    let idx = g.add(Op::And, IrType::Int, vec![iv, mask], Some(2));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem, arr, idx],
        Some(2),
    );
    g.push_safepoint(SafepointSnapshot::new(2, vec![arr, obj, n, iv], vec![], vec![]));
    let si_load = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(elem, si_load);

    let store = g.add(
        Op::Store(MemKind::Ref),
        IrType::Memory,
        vec![stay, mem, obj, fidx, elem],
        Some(3),
    );
    g.push_safepoint(SafepointSnapshot::new(
        3,
        vec![arr, obj, n, iv],
        vec![elem],
        vec![],
    ));
    let si_store = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(store, si_store);

    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(4));
    g.push_input(iv, next_iv);
    g.push_input(mem, store);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, zero], Some(5));

    assert!(
        unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true),
        "Store(Ref) loop must unroll 4x"
    );
    assert!(
        !g.partially_unrolled_headers.is_empty(),
        "partial unroll headers must be recorded"
    );
    let store_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::Store(MemKind::Ref)))
        .count();
    assert!(
        store_count >= 5,
        "expected >= 5 Store(Ref) nodes (4 main + 1 post), got {store_count}"
    );
    assert!(crate::ir_verify::verify_graph_at_phase(&g, "unroll_store_ref").is_ok());
}

#[test]
fn arraystore_ref_counted_loop_unrolls_4x_and_preserves_mem_chain() {
    // `for (int i = 0; i < n; i++) dst[i & 1023] = src[i & 1023]; return 0;`
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let src = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let dst = g.add(Op::Param(1), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(2), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let mask = g.add(Op::Const(1023), IrType::Int, vec![], None);
    g.push_safepoint(SafepointSnapshot::new(0, vec![src, dst, n], vec![], vec![]));

    let region = g.add(Op::Region, IrType::Control, vec![c0], Some(1));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(1));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(1));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(1));
    g.push_input(region, stay);

    let idx = g.add(Op::And, IrType::Int, vec![iv, mask], Some(2));
    let elem = g.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem, src, idx],
        Some(2),
    );
    g.push_safepoint(SafepointSnapshot::new(2, vec![src, dst, n, iv], vec![], vec![]));
    let si_load = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(elem, si_load);

    let astore = g.add(
        Op::ArrayStore(MemKind::Ref),
        IrType::Memory,
        vec![stay, mem, dst, idx, elem],
        Some(3),
    );
    g.push_safepoint(SafepointSnapshot::new(
        3,
        vec![src, dst, n, iv],
        vec![elem],
        vec![],
    ));
    let si_store = (g.safepoints.len() - 1) as u32;
    g.set_node_frame_snapshot(astore, si_store);

    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(4));
    g.push_input(iv, next_iv);
    g.push_input(mem, astore);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, zero], Some(5));

    assert!(
        unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true),
        "ArrayStore(Ref) loop must unroll 4x"
    );
    assert!(
        !g.partially_unrolled_headers.is_empty(),
        "partial unroll headers must be recorded"
    );
    let astore_count = g
        .nodes
        .iter()
        .filter(|nd| matches!(nd.op, Op::ArrayStore(MemKind::Ref)))
        .count();
    assert!(
        astore_count >= 5,
        "expected >= 5 ArrayStore(Ref) nodes (4 main + 1 post), got {astore_count}"
    );
    assert!(crate::ir_verify::verify_graph_at_phase(&g, "unroll_astore_ref").is_ok());
}

#[test]
fn off_chain_store_is_rejected_from_partial_unroll() {
    let mut g = Graph::empty(3);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let obj = g.add(Op::Param(0), IrType::Ref, vec![start], Some(0));
    let n = g.add(Op::Param(1), IrType::Int, vec![start], Some(0));
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);

    let region = g.add(Op::Region, IrType::Control, vec![c0], Some(1));
    let iv = g.add(Op::Phi, IrType::Int, vec![region, zero], Some(1));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0], Some(1));
    let cond = g.add(Op::Cmp(CmpOp::Lt), IrType::Int, vec![iv, n], Some(1));
    let iff = g.add(Op::If, IrType::Control, vec![region, cond], Some(1));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(1));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(1));
    g.push_input(region, stay);

    // Side store feeds `exit` instead of looping back through `mem`.
    let orphan_store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![stay, mem, obj, fidx, iv],
        Some(2),
    );
    let next_iv = g.add(Op::Add, IrType::Int, vec![iv, one], Some(3));
    g.push_input(iv, next_iv);
    g.push_input(mem, m0);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, orphan_store], Some(4));

    assert!(
        !unroll_wide_pure::unroll_in_yielding_iota(&mut g, None, true),
        "in-loop store off the single mem_phi chain must not unroll"
    );
}

#[test]
fn map_get_real_jdk_loop_unrolls_4x() {
    let hm = IrHashMapLayout {
        hashmap_class_id: 21,
        table_field_index: 0,
        table_compact_offset: 16,
        node_class_id: 22,
        node_hash_field_index: 0,
        node_hash_compact_offset: 12,
        node_key_field_index: 1,
        node_key_compact_offset: 16,
        node_value_field_index: 2,
        node_value_compact_offset: 24,
        integer_class_id: 23,
        integer_value_field_index: 0,
        integer_value_compact_offset: 12,
    };
    let _col = enter_ir_collection_layouts_scope(Some(IrCollectionLayouts {
        vm_ctx: 0,
        array_list: None,
        hash_map: Some(hm),
        object_array_class_id: 0,
        object_class_id: None,
        integer_array_class_id: 0,
    }));

    // `long mapGet(Map m, Integer[] k, int n)`
    // locals: 0=m, 1=k, 2=n, 3-4=s, 5=i
    // 0: lconst_0; 1: lstore_3; 2: iconst_0; 3: istore 5;
    // 5: iload 5; 7: iload_2; 8: if_icmpge +27 (35)
    // 11: aload_0; 12: aload_1; 13: iload 5; 15: sipush 1023; 18: iand; 19: aaload;
    // 20: invokeinterface Map.get; 25: checkcast Integer; 28: invokevirtual Integer.intValue;
    // 31: i2l; 32: lload_3; 33: ladd; 34: lstore_3;
    // (Wait: recalculate jumps cleanly!)
    // Let's lay out exact offsets:
    //  0: lconst_0 (1)
    //  1: lstore_3 (1)
    //  2: iconst_0 (1)
    //  3: istore 5 (2) -> 5
    //  5: iload 5 (2)  -> 7
    //  7: iload_2 (1)  -> 8
    //  8: if_icmpge +31 -> 39
    // 11: aload_0 (1)  -> 12
    // 12: aload_1 (1)  -> 13
    // 13: iload 5 (2)  -> 15
    // 15: sipush 1023 (3) -> 18
    // 18: iand (1)     -> 19
    // 19: aaload (1)   -> 20
    // 20: invokeinterface #1, 2, 0 (5) -> 25
    // 25: checkcast #2 (3) -> 28
    // 28: invokevirtual #3 (3) -> 31
    // 31: i2l (1)      -> 32
    // 32: lload_3 (1)  -> 33
    // 33: ladd (1)     -> 34
    // 34: lstore_3 (1) -> 35
    // 35: iinc 5, 1 (3) -> 38... wait: backward jump goto -36 at 38!
    // Let's put goto at 38 -> target 5 (-33 = 0xffdf), and if_icmpge +33 -> 41!
    let code = [
        0x09, 0x42, 0x03, 0x36, 0x05, // 0..5
        0x15, 0x05, 0x1c, 0xa2, 0x00, 0x21, // 5..11 (8 + 33 = 41)
        0x2a, 0x2b, 0x15, 0x05, 0x11, 0x03, 0xff, 0x7e, 0x32, // 11..20
        0xb9, 0x00, 0x01, 0x02, 0x00, // 20..25
        0xc0, 0x00, 0x02, // 25..28
        0xb6, 0x00, 0x03, // 28..31
        0x85, 0x21, 0x61, 0x42, // 31..35 (i2l; lload_3; ladd; lstore_3)
        0x84, 0x05, 0x01, // 35..38
        0xa7, 0xff, 0xdf, // 38..41 (38 - 33 = 5)
        0x21, 0xad, // 41..43: lload_3; lreturn
    ];
    let info_get = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/util/Map",
        method_name: "get",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 2,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;
    let info_intval = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/Integer",
        method_name: "intValue",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 23,
        owner_class_id: 23,
    })) as usize;

    let mut b = IrBuilder::new(3, 6);
    b.set_param_types(&[IrType::Ref, IrType::Ref, IrType::Int]);
    b.set_return_descriptor("(Ljava/util/Map;[Ljava/lang/Integer;I)J");
    b.set_invoke_info(HashMap::from([
        (20usize, (info_get, 2usize, b'L')),
        (28usize, (info_intval, 1usize, b'I')),
    ]));
    let (np, nl) = intern_typecheck_target_with_finality("java/lang/Integer", Some(23), true);
    b.set_checkcast_info(HashMap::from([(25usize, (np as usize, nl))]));
    b.set_unbox_intrinsics(HashMap::from([(28usize, (crate::ir::UnboxOp::IntValue, 23u32))]));

    let mut g = b.build(&code, code.len()).expect("mapGet loop builds");
    if !g.safepoints.iter().any(|sp| sp.bci == 25) {
        g.push_safepoint(SafepointSnapshot::new(25, vec![], vec![], vec![]));
    }
    let despec = crate::deopt::DespecRegistry::new();
    crate::ir_optimize::optimize_with(
        &mut g,
        crate::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "OpCostRows.mapGet:(Ljava/util/Map;[Ljava/lang/Integer;I)J",
            osr_route: false,
        },
    );

    // SAFETY: the pointer came from this test's own `Box::into_raw`, and is freed once.
    unsafe {
        drop(Box::from_raw(info_get as *mut JitInvokeInfo));
        drop(Box::from_raw(info_intval as *mut JitInvokeInfo));
    }

    let ops: Vec<String> = g
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.op != Op::Dead)
        .map(|(i, n)| format!("{i}:{:?}{:?}", n.op, n.inputs))
        .collect();
    assert!(
        !g.partially_unrolled_headers.is_empty(),
        "OpCostRows.mapGet Real-JDK loop must partially unroll; nodes={}\n{}",
        g.nodes.len(),
        ops.join("\n")
    );
}
