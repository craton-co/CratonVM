//! JIT round 21 wave 17 (lane records, IN16-6;
//! `CRATONVM_JIT_IR_INDY_RECORD_FOLD`): a record's generated `hashCode` /
//! `equals` `invokedynamic` built as the field-wise fold.
use super::*;
use std::collections::HashMap;

/// `0: aload_0  1: invokedynamic #1 (R)I  6: ireturn`.
const HASH: [u8; 9] = [0x2a, 0xba, 0x00, 0x01, 0x00, 0x00, 0xac, 0, 0];
/// `0: aload_0  1: aload_1  2: invokedynamic #1 (R,Object)Z  7: ireturn`.
const EQUALS: [u8; 10] = [0x2a, 0x2b, 0xba, 0x00, 0x01, 0x00, 0x00, 0xac, 0, 0];
const RECORD: u32 = 0x4321;
/// A stand-in `JitInvokeInfo` address: the builder only carries it.
const OBJECTS_CALL: usize = 0x1000;

fn fold(equals: bool, components: &[(u32, u8)]) -> IndyRecordFold {
    IndyRecordFold {
        equals,
        record_class_id: RECORD,
        components: components.to_vec(),
        string_components: Vec::new(),
        string_hash_slot: None,
        string_equals_info_ptr: None,
        to_string_concat_site: None,
        compact_offsets: Vec::new(),
    }
}

fn build(
    equals: bool,
    row: Option<IndyRecordFold>,
    invoke_row: bool,
    wide: (bool, bool),
) -> Option<Graph> {
    let (code, len, pc, args, ret) = if equals {
        (&EQUALS[..], 8usize, 2usize, 2usize, b'Z')
    } else {
        (&HASH[..], 7, 1, 1, b'I')
    };
    let mut b = IrBuilder::new(args, args);
    b.set_param_types(&vec![IrType::Ref; args]);
    b.set_wide_field_gates(wide.0, wide.1);
    b.set_indy_trap_sites(HashMap::from([(pc, (args, ret))]));
    if invoke_row {
        b.set_invoke_info(HashMap::from([(pc, (OBJECTS_CALL, args, ret))]));
    }
    if let Some(row) = row {
        b.set_indy_record_folds(HashMap::from([(pc, row)]));
    }
    b.build(code, len)
}

fn loads(g: &Graph) -> Vec<&Node> {
    g.nodes
        .iter()
        .filter(|n| matches!(n.op, Op::Load(_)))
        .collect()
}

fn calls(g: &Graph) -> usize {
    g.nodes
        .iter()
        .filter(|n| {
            n.op == Op::Call {
                info_ptr: OBJECTS_CALL,
            }
        })
        .count()
}

fn offset_of(g: &Graph, load: &Node) -> Op {
    g.nodes[load.inputs[3] as usize].op.clone()
}

#[test]
fn jr21_records_hash_code_is_loads_and_one_objects_call_per_reference() {
    let row = fold(false, &[(0, b'I'), (1, b'L'), (2, b'Z')]);
    let g = build(false, Some(row), true, (false, false)).expect("builds");
    assert!(!g
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::IndyBridge { .. })));
    assert!(g.site_trap_pcs.is_empty(), "no trap planted");
    let loads = loads(&g);
    assert_eq!(loads.len(), 3, "one load per component");
    let offsets: Vec<Op> = loads.iter().map(|l| offset_of(&g, l)).collect();
    assert_eq!(
        offsets,
        vec![Op::Const(0), Op::Const(1), Op::Const(2)],
        "the getters in order"
    );
    assert_eq!(loads[1].op, Op::Load(MemKind::Ref));
    assert_eq!(calls(&g), 1, "Objects.hashCode for the reference only");
    assert_eq!(g.record_fold_call_pcs, vec![1], "no post-call exit");
    assert!(g.synthetic_field_access_pcs.contains(&1));
}

#[test]
fn jr21_records_a_primitive_record_needs_no_call_row() {
    let row = fold(false, &[(0, b'I'), (1, b'C')]);
    let g = build(false, Some(row), false, (false, false)).expect("builds");
    assert_eq!(loads(&g).len(), 2);
    assert_eq!(calls(&g), 0);
}

#[test]
fn jr21_records_refusals_keep_the_old_arm() {
    // A reference component with no `Objects` row, a `long` without the
    // long gate, a float without the FP gate: no fold.
    for (row, wide) in [
        (fold(false, &[(0, b'L')]), (true, true)),
        (fold(false, &[(0, b'J')]), (false, true)),
        (fold(false, &[(0, b'F')]), (true, false)),
        // The equals shape planned at a hashCode site.
        (fold(true, &[(0, b'I')]), (true, true)),
    ] {
        if let Some(g) = build(false, Some(row), false, wide) {
            assert!(loads(&g).is_empty(), "the fold was refused");
        }
    }
}

#[test]
fn jr21_records_equals_tests_identity_then_the_class_then_the_last_component_first() {
    let row = fold(true, &[(0, b'I'), (1, b'J'), (2, b'L')]);
    let g = build(true, Some(row), true, (true, false)).expect("builds");
    assert!(g
        .nodes
        .iter()
        .any(|n| n.op == Op::ExactClassIs { class_id: RECORD }));
    let loads = loads(&g);
    assert_eq!(loads.len(), 6, "two loads per component");
    let first: Vec<Op> = loads.iter().step_by(2).map(|l| offset_of(&g, l)).collect();
    assert_eq!(
        first,
        vec![Op::Const(2), Op::Const(1), Op::Const(0)],
        "the LAST getter is compared first"
    );
    assert_eq!(calls(&g), 1, "Objects.equals for the reference only");
    // Same object, not an instance, one difference per component, and
    // the all-equal edge.
    assert!(g
        .nodes
        .iter()
        .any(|n| n.op == Op::Merge && n.inputs.len() == 6));
    assert_eq!(g.record_fold_call_pcs, vec![2]);
}

#[test]
fn jr21_records_fold_works_inside_a_splice_for_primitives_and_references() {
    let pt_hash = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "Pt",
        method_name: "hashCode",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: RECORD,
        owner_class_id: RECORD,
    })) as *const crate::JitInvokeInfo as usize;
    // Caller: `0: aload_0  1: invokespecial Pt.hashCode()I  4: ireturn`
    // Callee (spliced at pc 1 -> combined pc 10..17): `aload_0; invokedynamic #1; ireturn`
    let mut combined = vec![0x2a, 0xb7, 0x00, 0x01, 0xac, 0, 0, 0, 0, 0];
    let base = combined.len();
    combined.extend_from_slice(&HASH[..7]);

    let prim_fold = fold(false, &[(0, b'I'), (1, b'I')]);
    let mut b = IrBuilder::new(1, 1);
    b.set_param_types(&[IrType::Ref]);
    b.set_wide_field_gates(true, true);
    b.set_invoke_info(HashMap::from([(1, (pt_hash, 1, b'I'))]));
    let mut tables = IrInlineTables::default();
    tables.sites.insert(
        1,
        IrInlineSite {
            base,
            code_len: 7,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: true,
            receiver_is_arg0: true,
            method_key: "Pt.hashCode:()I".to_string(),
            class_id: RECORD,
        },
    );
    tables.indy_trap_sites.insert(base + 1, (1, b'I'));
    tables.indy_record_folds.insert(base + 1, prim_fold);
    b.apply_inline_tables(tables);

    let g = b.build(&combined, 5).expect("spliced primitive fold builds");
    assert_eq!(loads(&g).len(), 2, "two field loads inside splice");
    assert_eq!(calls(&g), 0, "no call for primitive record in splice");
    assert_eq!(g.record_fold_call_pcs, vec![base + 1]);

    // Reference component in splice: needs invoke_info at combined pc.
    let ref_fold = fold(false, &[(0, b'I'), (1, b'L')]);
    let mut b2 = IrBuilder::new(1, 1);
    b2.set_param_types(&[IrType::Ref]);
    b2.set_wide_field_gates(true, true);
    b2.set_invoke_info(HashMap::from([(1, (pt_hash, 1, b'I'))]));
    let mut tables2 = IrInlineTables::default();
    tables2.sites.insert(
        1,
        IrInlineSite {
            base,
            code_len: 7,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: true,
            receiver_is_arg0: true,
            method_key: "Pt.hashCode:()I".to_string(),
            class_id: RECORD,
        },
    );
    tables2.indy_trap_sites.insert(base + 1, (1, b'I'));
    tables2.indy_record_folds.insert(base + 1, ref_fold);
    tables2.invoke_info.insert(base + 1, (OBJECTS_CALL, 1, b'I'));
    b2.apply_inline_tables(tables2);

    let g2 = b2.build(&combined, 5).expect("spliced ref fold builds");
    assert_eq!(loads(&g2).len(), 2);
    assert_eq!(calls(&g2), 1, "one Objects.hashCode call at combined pc");
    assert_eq!(g2.record_fold_call_pcs, vec![base + 1]);
}

#[test]
fn jr21_records_to_string_builds_component_loads_and_indy_bridge() {
    /// `0: aload_0  1: invokedynamic #1 (R)Ljava/lang/String;  6: areturn`
    const TO_STRING: [u8; 9] = [0x2a, 0xba, 0x00, 0x01, 0x00, 0x00, 0xb0, 0, 0];
    const CONCAT_SITE: usize = 0x5170;
    let mut row = fold(false, &[(0, b'I'), (1, b'L')]);
    row.to_string_concat_site = Some(CONCAT_SITE);

    let mut b = IrBuilder::new(1, 1);
    b.set_param_types(&[IrType::Ref]);
    b.set_wide_field_gates(true, true);
    b.set_indy_trap_sites(HashMap::from([(1, (1, b'L'))]));
    b.set_indy_record_folds(HashMap::from([(1, row)]));
    let g = b.build(&TO_STRING, 7).expect("toString fold builds");

    assert_eq!(loads(&g).len(), 2, "two component loads");
    assert!(
        g.nodes
            .iter()
            .any(|n| n.op == Op::IndyBridge { site: CONCAT_SITE } && n.inputs.len() == 4),
        "Op::IndyBridge carries ctrl, mem, and both component loads"
    );
    assert!(g.sb_chain_fused_sites.contains(&CONCAT_SITE));
    assert_eq!(g.record_fold_call_pcs, vec![1]);
}

#[test]
fn jr21_records_spliced_hash_code_allows_scalar_replacement_of_fresh_record() {
    let pt_init = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "Pt",
        method_name: "<init>",
        descriptor: "(II)V",
        num_jit_args: 3,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: RECORD,
        owner_class_id: RECORD,
    })) as *const crate::JitInvokeInfo as usize;
    let pt_hash = Box::leak(Box::new(crate::JitInvokeInfo {
        class_name: "Pt",
        method_name: "hashCode",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 1,
        declaring_class_id: RECORD,
        owner_class_id: RECORD,
    })) as *const crate::JitInvokeInfo as usize;
    // Caller (len 14):
    //   0: new #1  3: dup  4: iload_0  5: iload_0  6: invokespecial Pt.<init>(II)V
    //   9: invokespecial Pt.hashCode()I  12: ireturn
    // Spliced Pt.<init> at base1=16 (len 10):
    //   0: aload_0  1: iload_1  2: putfield #2  5: aload_0  6: iload_2  7: putfield #3  10: return
    // Spliced Pt.hashCode at base2=28 (len 7):
    //   0: aload_0  1: invokedynamic #4  6: ireturn
    let mut combined = vec![
        0xbb, 0x00, 0x01, 0x59, 0x1a, 0x1a, 0xb7, 0x00, 0x02, 0xb7, 0x00, 0x03, 0xac, 0, 0, 0,
    ];
    let base1 = combined.len();
    combined.extend_from_slice(&[
        0x2a, 0x1b, 0xb5, 0x00, 0x02, 0x2a, 0x1c, 0xb5, 0x00, 0x03, 0xb1, 0,
    ]);
    let base2 = combined.len();
    combined.extend_from_slice(&HASH[..7]);

    let mut b = IrBuilder::new(1, 1);
    b.set_param_types(&[IrType::Int]);
    b.set_wide_field_gates(true, true);
    b.set_new_info(
        HashMap::from([(0, (RECORD, 2))]),
        std::collections::HashSet::new(),
    );
    b.set_invoke_info(HashMap::from([
        (6, (pt_init, 3, b'V')),
        (9, (pt_hash, 1, b'I')),
    ]));
    let mut tables = IrInlineTables::default();
    tables.sites.insert(
        6,
        IrInlineSite {
            base: base1,
            code_len: 11,
            num_args: 3,
            max_locals: 3,
            arg_local_slots: vec![0, 1, 2],
            returns_value: false,
            receiver_is_arg0: true,
            method_key: "Pt.<init>:(II)V".to_string(),
            class_id: RECORD,
        },
    );
    tables.field_info.insert(base1 + 2, (0, b'I'));
    tables.field_info.insert(base1 + 7, (1, b'I'));
    tables.sites.insert(
        9,
        IrInlineSite {
            base: base2,
            code_len: 7,
            num_args: 1,
            max_locals: 1,
            arg_local_slots: vec![0],
            returns_value: true,
            receiver_is_arg0: true,
            method_key: "Pt.hashCode:()I".to_string(),
            class_id: RECORD,
        },
    );
    tables.indy_trap_sites.insert(base2 + 1, (1, b'I'));
    tables
        .indy_record_folds
        .insert(base2 + 1, fold(false, &[(0, b'I'), (1, b'I')]));
    b.apply_inline_tables(tables);

    let g = b.build(&combined, 13).expect("spliced new Pt + hashCode builds");
    let new_id = (0..g.nodes.len())
        .find(|&i| matches!(g.nodes[i].op, Op::New { class_id: RECORD, .. }))
        .expect("Op::New present") as NodeId;
    let (ea_graph, id_map) = crate::ea_ir_bridge::escape_analysis_from_ir(&g);
    let ea = crate::escape_analysis::analyze_escapes(&ea_graph);
    let ea_new_id = id_map[new_id as usize];
    assert!(
        ea.scalar_replaceable
            .iter()
            .any(|info| info.alloc_node == ea_new_id),
        "new Pt(i, i).hashCode() with spliced record fold must be scalar-replaceable"
    );
    let sr_map = crate::ea_ir_bridge::build_scalar_replacement_map(
        &g,
        &id_map,
        &ea,
        &std::collections::HashSet::new(),
    );
    assert!(
        sr_map.objects.contains_key(&new_id),
        "build_scalar_replacement_map must scalar-replace Op::New"
    );
}
