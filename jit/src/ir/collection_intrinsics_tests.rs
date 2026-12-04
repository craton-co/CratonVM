// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use crate::ir::{CmpOp, Graph, IrBuilder, IrType, JitInvokeInfo, MemKind, Op};
use crate::ir_verify::verify_graph_at_phase;
use std::collections::HashMap;

#[test]
fn pre_splice_collection_intrinsics_expand_hashmap_and_sb_before_splice() {
    let hm = crate::IrHashMapLayout {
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
    let _col = crate::enter_ir_collection_layouts_scope(Some(crate::IrCollectionLayouts {
        vm_ctx: 0,
        array_list: None,
        hash_map: Some(hm),
        object_array_class_id: 0,
        object_class_id: None,
        integer_array_class_id: 0,
    }));
    let sb = crate::tests::synthetic_string_builder_layout(24);
    let str_layout = crate::tests::synthetic_string_layout(25).with_builder(Some(sb));

    // 0: aload_0; 1: aload_1; 2: invokeinterface Map.get; 7: pop;
    // 8: aload_2; 9: bipush 65; 11: invokevirtual SB.append(C); 14: invokevirtual SB.length()I; 17: ireturn
    let code = [
        0x2a, 0x2b, 0xb9, 0x00, 0x01, 0x02, 0x00, 0x57, 0x2c, 0x10, 0x41, 0xb6, 0x00, 0x02, 0xb6,
        0x00, 0x03, 0xac,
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
    let info_append = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "append",
        descriptor: "(C)Ljava/lang/StringBuilder;",
        num_jit_args: 2,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;
    let info_len = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/StringBuilder",
        method_name: "length",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;

    let mut b = IrBuilder::new(3, 3);
    b.set_string_layout(Some(str_layout));
    b.set_invoke_info(HashMap::from([
        (2usize, (info_get, 2usize, b'L')),
        (11usize, (info_append, 2usize, b'L')),
        (14usize, (info_len, 1usize, b'I')),
    ]));
    b.set_return_descriptor("(Ljava/util/Map;Ljava/lang/Object;Ljava/lang/StringBuilder;)I");
    let g = b.build(&code, code.len()).expect("graph builds");
    assert!(!g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })));
    assert!(g.nodes.iter().any(|n| n.op == Op::ArrayLoad(MemKind::Ref)));
    assert!(g
        .nodes
        .iter()
        .any(|n| n.op == Op::ArrayStore(MemKind::Byte)));
    assert!(verify_graph_at_phase(&g, "build").is_ok());

    // SAFETY: these pointers came from Box::into_raw and are reclaimed once after graph construction.
    unsafe {
        drop(Box::from_raw(info_get as *mut JitInvokeInfo));
        drop(Box::from_raw(info_append as *mut JitInvokeInfo));
        drop(Box::from_raw(info_len as *mut JitInvokeInfo));
    }

    // Verify `String.equals(Object)Z` expands to pointer-identity diamond.
    let eq_code = [0x2a, 0x2b, 0xb6, 0x00, 0x01, 0xac];
    let info_eq = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "equals",
        descriptor: "(Ljava/lang/Object;)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;

    let mut eq_b = IrBuilder::new(2, 2);
    eq_b.set_param_types(&[IrType::Ref, IrType::Ref]);
    eq_b.set_invoke_info(HashMap::from([(2usize, (info_eq, 2usize, b'Z'))]));
    eq_b.set_return_descriptor("(Ljava/lang/String;Ljava/lang/Object;)Z");
    let eq_g = eq_b.build(&eq_code, eq_code.len()).expect("graph builds");
    assert!(eq_g.nodes.iter().any(|n| n.op == Op::If));
    assert!(eq_g.nodes.iter().any(|n| n.op == Op::Cmp(CmpOp::Eq)));
    assert!(eq_g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })));
    assert!(verify_graph_at_phase(&eq_g, "build").is_ok());

    // Verify `String.equals("throwCatch")` expands without any `Op::Call` using
    // aligned Long + Short byte-chunk loads when `ldc_string_texts` supplies UTF-16.
    // 0: aload_0; 1: ldc #2; 3: invokevirtual String.equals; 6: ireturn
    let const_eq_code = [0x2a, 0x12, 0x02, 0xb6, 0x00, 0x01, 0xac];
    let mut ce_b = IrBuilder::new(1, 2);
    ce_b.set_param_types(&[IrType::Ref]);
    ce_b.set_string_layout(Some(str_layout));
    ce_b.set_ldc_string_info(HashMap::from([(1usize, (77u32, 2u16))]));
    ce_b.set_ldc_string_texts(HashMap::from([(
        (77u32, 2u16),
        "throwCatch".encode_utf16().collect::<Vec<u16>>(),
    )]));
    ce_b.set_invoke_info(HashMap::from([(3usize, (info_eq, 2usize, b'Z'))]));
    ce_b.set_return_descriptor("(Ljava/lang/String;)Z");
    let ce_g = ce_b
        .build(&const_eq_code, const_eq_code.len())
        .expect("const equals graph builds");
    assert!(
        !ce_g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })),
        "const String.equals must eliminate Op::Call"
    );
    assert!(
        ce_g.synthetic_field_access_pcs.contains(&3),
        "const String.equals must register invoke pc in synthetic_field_access_pcs"
    );
    assert!(
        !ce_g.field_rows.is_empty(),
        "const String.equals must populate field_rows for String.coder and String.value"
    );
    assert!(
        ce_g.nodes
            .iter()
            .any(|n| n.op == Op::ArrayLoad(MemKind::Long)),
        "10-byte const String.equals emits 8-byte Long chunk load"
    );
    assert!(
        ce_g.nodes
            .iter()
            .any(|n| n.op == Op::ArrayLoad(MemKind::Short)),
        "10-byte const String.equals emits 2-byte Short chunk load"
    );
    assert!(verify_graph_at_phase(&ce_g, "build").is_ok());

    // Verify `"a".equals(arg)` uses `If(ExactClassIs)` (never deopting on null/non-String)
    // and handles UTF-16 literals via `MemKind::Int` (4 bytes for 2 UTF-16 chars).
    // 0: ldc #2; 2: aload_0; 3: invokevirtual String.equals; 6: ireturn
    let rev_eq_code = [0x12, 0x02, 0x2a, 0xb6, 0x00, 0x01, 0xac];
    let mut re_b = IrBuilder::new(1, 2);
    re_b.set_param_types(&[IrType::Ref]);
    re_b.set_string_layout(Some(str_layout));
    re_b.set_ldc_string_info(HashMap::from([(0usize, (77u32, 3u16))]));
    re_b.set_ldc_string_texts(HashMap::from([(
        (77u32, 3u16),
        vec![0x0100u16, b'a' as u16],
    )]));
    re_b.set_invoke_info(HashMap::from([(3usize, (info_eq, 2usize, b'Z'))]));
    re_b.set_return_descriptor("(Ljava/lang/Object;)Z");
    let re_g = re_b
        .build(&rev_eq_code, rev_eq_code.len())
        .expect("reversed UTF-16 const equals graph builds");
    assert!(!re_g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })));
    assert!(re_g
        .nodes
        .iter()
        .any(|n| n.op == Op::ArrayLoad(MemKind::Int)));
    // ExactClassIs must feed an Op::If, not Op::Guard, when arg is arbitrary Object.
    let exact_id = re_g
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::ExactClassIs { .. }))
        .expect("ExactClassIs node") as u32;
    assert!(re_g
        .nodes
        .iter()
        .any(|n| n.op == Op::If && n.inputs.get(1) == Some(&exact_id)));
    assert!(!re_g
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::Guard { .. }) && n.inputs.get(1) == Some(&exact_id)));
    assert!(verify_graph_at_phase(&re_g, "build").is_ok());

    // SAFETY: this pointer came from Box::into_raw and is reclaimed once after graph construction.
    unsafe {
        drop(Box::from_raw(info_eq as *mut JitInvokeInfo));
    }
}

#[test]
fn final_array_element_exact_if_nonnull_simplifies_hashmap_get_key_guard() {
    let hm = crate::IrHashMapLayout {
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
    let _col = crate::enter_ir_collection_layouts_scope(Some(crate::IrCollectionLayouts {
        vm_ctx: 0,
        array_list: None,
        hash_map: Some(hm),
        object_array_class_id: 0,
        object_class_id: None,
        integer_array_class_id: 0,
    }));

    // Build `new Integer[1][0]` (`anewarray`, `aaload`) -> `Map.get(key)`.
    // 0: iconst_1; 1: anewarray 1; 4: iconst_0; 5: aaload; 6: astore_1;
    // 7: aload_0; 8: aload_1; 9: invokeinterface Map.get; 14: areturn
    let code = [
        0x04, 0xbd, 0x00, 0x01, 0x03, 0x32, 0x4c, 0x2a, 0x2b, 0xb9, 0x00, 0x02, 0x02, 0x00, 0xb0,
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

    let mut b = IrBuilder::new(2, 2);
    b.set_anewarray_info(HashMap::from([(1usize, 23u32)]));
    b.final_component_classes.insert(23u32, true);
    b.set_invoke_info(HashMap::from([(9usize, (info_get, 2usize, b'L'))]));
    b.set_return_descriptor("(Ljava/util/Map;)Ljava/lang/Object;");
    let g = b.build(&code, code.len()).expect("graph builds");

    let key_load = g
        .nodes
        .iter()
        .enumerate()
        .find_map(|(id, n)| {
            (n.op == Op::ArrayLoad(MemKind::Ref) && n.bytecode_pc == Some(5)).then_some(id as u32)
        })
        .expect("aaload exists");
    assert_eq!(g.exact_if_nonnull.get(&key_load), Some(&23u32));
    // Key guard must use null-only compare (`Cmp(Ne, key, null)`), not `ExactClassIs(key, 23)`.
    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op == Op::ExactClassIs { class_id: 23 }),
        "FinalClass[] key must not emit ExactClassIs(23)"
    );
    assert!(verify_graph_at_phase(&g, "build").is_ok());

    // Also verify `one_class_receiver_test` emits `Cmp(Ne, key, null)` on `exact_if_nonnull`.
    let mut b2 = IrBuilder::new(1, 1);
    let s = b2.graph.add(Op::Start, IrType::Control, vec![], None);
    let _c = b2.graph.add(Op::Proj(0), IrType::Control, vec![s], None);
    let p = b2.graph.add(Op::Param(0), IrType::Ref, vec![s], None);
    b2.graph.exact_if_nonnull.insert(p, 23);
    let test = b2.one_class_receiver_test(p, 23, 1);
    assert_eq!(b2.graph.nodes[test as usize].op, Op::Cmp(CmpOp::Ne));

    // SAFETY: reclaimed once after graph construction.
    unsafe {
        drop(Box::from_raw(info_get as *mut JitInvokeInfo));
    }
}

#[test]
fn spliced_string_equals_const_uses_non_trapping_exact_class_is_branch() {
    let str_layout = crate::tests::synthetic_string_layout(11);
    let info_eq = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "equals",
        descriptor: "(Ljava/lang/Object;)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 0,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;

    // Caller [0, 5): 0: aload_0; 1: invokestatic run(String)Z; 4: ireturn
    // Spliced callee [6, 13): 6: aload_0; 7: ldc #2; 9: invokevirtual String.equals; 12: ireturn
    let code = [
        0x2a, 0xb8, 0x00, 0x01, 0xac, 0x00, 0x2a, 0x12, 0x02, 0xb6, 0x00, 0x03, 0xac,
    ];
    let site = crate::ir::IrInlineSite {
        base: 6,
        code_len: 7,
        num_args: 1,
        max_locals: 1,
        arg_local_slots: vec![0],
        returns_value: true,
        receiver_is_arg0: false,
        method_key: "OpCostRows.run:(Ljava/lang/String;)Z".to_string(),
        class_id: 77,
    };
    let mut tables = crate::ir::IrInlineTables::default();
    tables.sites.insert(1, site);
    tables.ldc_ref_string.insert(7, (77, 2));
    tables.ldc_ref_slots.insert((77, 2), 0x1000usize);
    tables.invoke_info.insert(9, (info_eq, 2, b'Z'));

    let mut b = IrBuilder::new(1, 2);
    b.set_param_types(&[IrType::Ref]);
    b.set_string_layout(Some(str_layout));
    b.apply_inline_tables(tables);
    b.set_ldc_string_texts(HashMap::from([(
        (77u32, 2u16),
        "throwCatch".encode_utf16().collect::<Vec<u16>>(),
    )]));
    b.set_return_descriptor("(Ljava/lang/String;)Z");
    let g = b
        .build(&code, 5)
        .expect("spliced String.equals(\"throwCatch\") builds");

    assert!(
        !g.nodes
            .iter()
            .any(|n| matches!(n.op, Op::Guard { .. }) && n.bytecode_pc == Some(9)),
        "spliced String.equals(const) must not emit Op::Guard at spliced invoke pc"
    );
    let exact_id = g
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::ExactClassIs { class_id: 11 }))
        .expect("ExactClassIs(String) emitted") as u32;
    assert!(g
        .nodes
        .iter()
        .any(|n| n.op == Op::If && n.inputs.get(1) == Some(&exact_id)));
    assert!(g.nodes.iter().any(|n| n.op == Op::ArrayLoad(MemKind::Long)));
    assert!(g
        .nodes
        .iter()
        .any(|n| n.op == Op::ArrayLoad(MemKind::Short)));
    assert!(g
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::Call { info_ptr } if info_ptr == info_eq)));
    assert!(verify_graph_at_phase(&g, "build").is_ok());

    // When `ldc_slot_info` supplies a resolved non-zero slot, `String`-typed `str.equals("throwCatch")`
    // kills the unused `Op::ConstString` node; untyped `other.equals("throwCatch")` keeps it
    // because the deopting receiver guard's frame at `pc` may exit on a non-String.
    // 0: getstatic #1; 3: ldc #2; 5: invokevirtual String.equals; 8: ireturn
    let str_eq_code = [0xb2, 0x00, 0x01, 0x12, 0x02, 0xb6, 0x00, 0x01, 0xac];
    let mut ce_slot_b = IrBuilder::new(0, 2);
    ce_slot_b.set_string_layout(Some(str_layout));
    ce_slot_b.set_static_field_info(HashMap::from([(0usize, (9u32, 0usize, b'L', false))]));
    ce_slot_b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 11u32)]));
    ce_slot_b.set_ldc_string_info(HashMap::from([(3usize, (77u32, 2u16))]));
    ce_slot_b.set_ldc_slot_info(HashMap::from([((77u32, 2u16), 0x1000usize)]));
    ce_slot_b.set_ldc_string_texts(HashMap::from([(
        (77u32, 2u16),
        "throwCatch".encode_utf16().collect::<Vec<u16>>(),
    )]));
    ce_slot_b.set_invoke_info(HashMap::from([(5usize, (info_eq, 2usize, b'Z'))]));
    ce_slot_b.set_return_descriptor("()Z");
    let ce_slot_g = ce_slot_b
        .build(&str_eq_code, str_eq_code.len())
        .expect("resolved-slot String const equals graph builds");
    assert!(
        !ce_slot_g
            .nodes
            .iter()
            .any(|n| matches!(n.op, Op::ConstString { .. })),
        "resolved-slot String.equals(const) with String receiver must kill unused Op::ConstString"
    );
    assert!(verify_graph_at_phase(&ce_slot_g, "build").is_ok());

    let const_eq_code = [0x2a, 0x12, 0x02, 0xb6, 0x00, 0x01, 0xac];
    let mut untyped_b = IrBuilder::new(1, 2);
    untyped_b.set_param_types(&[IrType::Ref]);
    untyped_b.set_string_layout(Some(str_layout));
    untyped_b.set_ldc_string_info(HashMap::from([(1usize, (77u32, 2u16))]));
    untyped_b.set_ldc_slot_info(HashMap::from([((77u32, 2u16), 0x1000usize)]));
    untyped_b.set_ldc_string_texts(HashMap::from([(
        (77u32, 2u16),
        "throwCatch".encode_utf16().collect::<Vec<u16>>(),
    )]));
    untyped_b.set_invoke_info(HashMap::from([(3usize, (info_eq, 2usize, b'Z'))]));
    untyped_b.set_return_descriptor("(Ljava/lang/Object;)Z");
    let untyped_g = untyped_b
        .build(&const_eq_code, const_eq_code.len())
        .expect("untyped receiver const equals graph builds");
    assert!(
        untyped_g
            .nodes
            .iter()
            .any(|n| matches!(n.op, Op::ConstString { .. })),
        "untyped other.equals(const) outside splice must preserve Op::ConstString for deopt frame"
    );
    assert!(verify_graph_at_phase(&untyped_g, "build").is_ok());

    // SAFETY: reclaimed once after graph construction.
    unsafe {
        drop(Box::from_raw(info_eq as *mut JitInvokeInfo));
    }
}

#[test]
fn string_equals_const_wide_chunk_load_does_not_miscompile_fresh_byte_array_in_ea() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let len4 = g.add(Op::Const(4), IrType::Int, vec![], None);
    let bytes = g.add(
        Op::NewArray {
            element_type: 8,
            component_class_id: 0,
        },
        IrType::Ref,
        vec![ctrl, mem, len4],
        Some(1),
    );
    let mut cur_mem = bytes;
    for (idx, bch) in (*b"abcd").into_iter().enumerate() {
        let idx_n = g.add(Op::Const(idx as i64), IrType::Int, vec![], None);
        let val_n = g.add(Op::Const(i64::from(bch as i8)), IrType::Int, vec![], None);
        cur_mem = g.add(
            Op::ArrayStore(MemKind::Byte),
            IrType::Memory,
            vec![ctrl, cur_mem, bytes, idx_n, val_n],
            Some(2 + idx),
        );
    }
    let idx0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let wide_load = g.add(
        Op::ArrayLoad(MemKind::Int),
        IrType::Int,
        vec![ctrl, cur_mem, bytes, idx0],
        Some(10),
    );
    let exp = g.add(
        Op::Const(i32::from_le_bytes(*b"abcd") as i64),
        IrType::Int,
        vec![],
        None,
    );
    let eq = g.add(Op::Cmp(CmpOp::Eq), IrType::Int, vec![wide_load, exp], Some(12));
    g.exit = g.add(Op::Return, IrType::Void, vec![ctrl, eq], Some(14));

    let (ea, id_map) = crate::ea_ir_bridge::escape_analysis_from_ir(&g);
    let ea_res = crate::escape_analysis::analyze_escapes(&ea);
    crate::ea_ir_bridge::apply_ea_to_ir(&mut g, &id_map, &ea_res);
    assert_eq!(
        g.nodes[wide_load as usize].op,
        Op::ArrayLoad(MemKind::Int),
        "EA must not fold a 4-byte chunk read on a byte[] to single element bytes[0]"
    );
    assert!(verify_graph_at_phase(&g, "post-escape-analysis").is_ok());
}

#[test]
fn string_hashcode_intrinsic_tests() {
    let str_layout = crate::tests::synthetic_string_layout(77);

    let info_hc = Box::into_raw(Box::new(JitInvokeInfo {
        class_name: "java/lang/String",
        method_name: "hashCode",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: 0,
        owner_class_id: 0,
    })) as usize;

    // 1. Constant literal `"throwCatch".hashCode()` folds at IR build time to exact Java hash with zero `Op::Call`.
    // 0: ldc #2; 2: invokevirtual String.hashCode; 5: ireturn
    let const_hc_code = [0x12, 0x02, 0xb6, 0x00, 0x01, 0xac];
    let mut cb = IrBuilder::new(0, 1);
    cb.set_string_layout(Some(str_layout));
    cb.set_ldc_string_info(HashMap::from([(0usize, (77u32, 2u16))]));
    cb.set_ldc_string_texts(HashMap::from([(
        (77u32, 2u16),
        "throwCatch".encode_utf16().collect::<Vec<u16>>(),
    )]));
    cb.set_invoke_info(HashMap::from([(2usize, (info_hc, 1usize, b'I'))]));
    cb.set_return_descriptor("()I");
    let cg = cb
        .build(&const_hc_code, const_hc_code.len())
        .expect("const hashCode graph builds");
    assert!(
        !cg.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })),
        "const String.hashCode must eliminate Op::Call"
    );
    let expected_h = "throwCatch"
        .encode_utf16()
        .fold(0i32, |acc, u| acc.wrapping_mul(31).wrapping_add(i32::from(u)));
    assert!(
        cg.nodes.iter().any(|n| matches!(n.op, Op::Const(v) if v == i64::from(expected_h))),
        "const String.hashCode must produce the exact Java hash constant"
    );
    assert!(verify_graph_at_phase(&cg, "build").is_ok());

    // 2. Variable `String.hashCode()` emits `Guard`, `Op::Load(MemKind::Int)`, `field_rows`, `If(Ne 0)`, and cold `Op::Call` fallback.
    // 0: aload_0; 1: invokevirtual String.hashCode; 4: ireturn
    let var_hc_code = [0x2a, 0xb6, 0x00, 0x01, 0xac];
    let mut vb = IrBuilder::new(1, 1);
    vb.set_param_types(&[IrType::Ref]);
    vb.set_string_layout(Some(str_layout));
    vb.set_invoke_info(HashMap::from([(1usize, (info_hc, 1usize, b'I'))]));
    vb.set_return_descriptor("()I");
    let vg = vb
        .build(&var_hc_code, var_hc_code.len())
        .expect("variable hashCode graph builds");
    assert!(
        vg.nodes.iter().any(|n| matches!(n.op, Op::Guard { .. })),
        "variable String.hashCode must emit Guard"
    );
    let hash_load_id = vg
        .nodes
        .iter()
        .position(|n| n.op == Op::Load(MemKind::Int))
        .expect("Load(MemKind::Int) for hash field") as u32;
    assert!(
        !vg.field_rows.is_empty(),
        "variable String.hashCode must populate field_rows for hash field"
    );
    assert!(
        vg.nodes.iter().any(|n| n.op == Op::If),
        "variable String.hashCode must emit If"
    );
    assert!(
        vg.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })),
        "variable String.hashCode must emit fallback Op::Call"
    );
    assert!(
        vg.nodes.iter().any(|n| n.op == Op::Phi && n.ty == IrType::Memory && n.inputs.contains(&hash_load_id)),
        "variable String.hashCode must wire hash_load into memory phi"
    );
    assert!(verify_graph_at_phase(&vg, "build").is_ok());

    // SAFETY: the pointer came from this test's own `Box::into_raw`, and is freed once.
    unsafe {
        drop(Box::from_raw(info_hc as *mut JitInvokeInfo));
    }
}

#[test]
fn hashmap_remove_empty_table_intrinsic_lowers_hashmap_and_map() {
    let hm = crate::IrHashMapLayout {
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
    let _col = crate::enter_ir_collection_layouts_scope(Some(crate::IrCollectionLayouts {
        vm_ctx: 0,
        array_list: None,
        hash_map: Some(hm),
        object_array_class_id: 0,
        object_class_id: None,
        integer_array_class_id: 0,
    }));
    let str_layout = crate::tests::synthetic_string_layout(25);

    // 0: aload_0; 1: aload_1; 2: invokevirtual HashMap.remove / invokeinterface Map.remove; ...; areturn
    let cases = [
        (
            "java/util/HashMap",
            0u8,
            vec![0x2a, 0x2b, 0xb6, 0x00, 0x01, 0xb0],
        ),
        (
            "java/util/Map",
            2u8,
            vec![0x2a, 0x2b, 0xb9, 0x00, 0x01, 0x02, 0x00, 0xb0],
        ),
    ];

    for (class_name, invoke_kind, code) in cases {
        let info_rm = Box::into_raw(Box::new(JitInvokeInfo {
            class_name,
            method_name: "remove",
            descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
            num_jit_args: 2,
            return_type: b'L',
            invoke_kind,
            declaring_class_id: 0,
            owner_class_id: 0,
        })) as usize;

        let mut b = IrBuilder::new(2, 2);
        b.set_param_types(&[IrType::Ref, IrType::Ref]);
        b.set_string_layout(Some(str_layout));
        b.set_invoke_info(HashMap::from([(2usize, (info_rm, 2usize, b'L'))]));
        b.set_return_descriptor("(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;");
        let g = b.build(&code, code.len()).expect("graph builds");

        assert!(
            !g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })),
            "{class_name}.remove should lower without Op::Call"
        );
        assert!(g.nodes.iter().any(|n| n.op == Op::Load(MemKind::Ref)));
        assert!(g
            .nodes
            .iter()
            .any(|n| n.op == Op::ExactClassIs { class_id: 23 }));
        assert!(g
            .nodes
            .iter()
            .any(|n| n.op == Op::ExactClassIs { class_id: 25 }));
        assert!(g.nodes.iter().any(|n| n.op == Op::Or));
        assert!(g.synthetic_field_access_pcs.contains(&2));
        assert!(verify_graph_at_phase(&g, "build").is_ok());

        // SAFETY: the pointer came from this test's own `Box::into_raw`, and is freed once.
        unsafe {
            drop(Box::from_raw(info_rm as *mut JitInvokeInfo));
        }
    }
}
