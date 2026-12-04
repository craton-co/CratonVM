// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::frozen_facts::{CHA_FIELD_DEP_PREFIX, FrozenFacts, FrozenObject, FrozenValue};
use std::collections::HashMap;
use std::sync::Arc;

#[test]
fn folded_const_ref_static_final_resolves_frozen_object_and_key_cha_deps() {
    let slot_addr = 0x1234_5678usize;
    let mut b = IrBuilder::new(0, 2);
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    b.set_frozen_facts(Arc::new(FrozenFacts {
        roots: HashMap::from([((9, 0), 0)]),
        root_owners: HashMap::from([((9, 0), Arc::from("pkg/Holder"))]),
        objects: vec![
            FrozenObject {
                addr: slot_addr,
                slot_addr,
                class_id: 10,
                array_len: Some(2),
                elements: vec![Some(FrozenValue::Ref(1)), Some(FrozenValue::Ref(1))],
                elem_cha_owner: Some(Arc::from("pkg/Keys")),
                ..Default::default()
            },
            FrozenObject {
                class_id: 11,
                ..Default::default()
            },
        ],
        ..Default::default()
    }));

    let arr = b
        .graph
        .add(Op::Const(slot_addr as i64), IrType::Ref, vec![], None);
    b.graph.const_ref_meta.insert(
        slot_addr,
        ConstRefMeta {
            non_null: true,
            exact_class_id: Some(10),
            static_field: Some((9, 0)),
            ..Default::default()
        },
    );

    assert_eq!(b.static_final_exact_class_of(arr), Some(10));
    assert_eq!(b.frozen_def_object_of(arr), Some(0));
    let resolved = b.resolve_frozen_object(arr).map(|(id, known, _)| (id, known));
    assert_eq!(resolved, Some((0, true)));
    assert!(
        b.graph
            .frozen_cha_deps
            .contains(&format!("{CHA_FIELD_DEP_PREFIX}pkg/Holder"))
    );

    b.graph.frozen_cha_deps.clear();
    let ctrl = b.graph.add(Op::Start, IrType::Control, vec![], None);
    let mem = b.graph.add(Op::Proj(1), IrType::Memory, vec![ctrl], None);
    let idx = b.graph.add(Op::Const(0), IrType::Int, vec![], None);
    let aload = b.graph.add(
        Op::ArrayLoad(MemKind::Ref),
        IrType::Ref,
        vec![ctrl, mem, arr, idx],
        Some(5),
    );
    assert!(b.key_from_frozen_exact_array(ctrl, aload, 11, 5));
    assert!(
        b.graph
            .frozen_cha_deps
            .contains(&format!("{CHA_FIELD_DEP_PREFIX}pkg/Holder"))
    );
    assert!(
        b.graph
            .frozen_cha_deps
            .contains(&format!("{CHA_FIELD_DEP_PREFIX}pkg/Keys"))
    );
}
