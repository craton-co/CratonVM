// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::super::switch_profile::SwitchProfileStore;
use crate::jit::deopt::{DespecRegistry, SPECULATION_ID_ANY};
use crate::jit::profile::MethodKey;
use rustc_hash::FxHashSet;
use std::sync::Arc;

fn tableswitch_bytecode() -> (Vec<u8>, usize, Vec<usize>, usize) {
    let low = 0i32;
    let high = 3i32;
    let n = 4usize;
    let switch_pc = 1usize;
    let pad = 2usize;
    let table_len = 1 + pad + 12 + 4 * n;
    let arm_base = switch_pc + table_len;
    let default_pc = arm_base + 2 * n;

    let mut code = vec![0x1a, 0xaa, 0x00, 0x00];
    code.extend_from_slice(&((default_pc - switch_pc) as i32).to_be_bytes());
    code.extend_from_slice(&low.to_be_bytes());
    code.extend_from_slice(&high.to_be_bytes());
    code.resize(arm_base, 0);
    let mut arm_pcs = Vec::with_capacity(n);
    for i in 0..n {
        let arm_pc = arm_base + 2 * i;
        arm_pcs.push(arm_pc);
        code.push(0x03 + i as u8);
        code.push(0xac);
    }
    code.push(0x02);
    code.push(0xac);
    for (i, &arm_pc) in arm_pcs.iter().enumerate() {
        let slot = switch_pc + 1 + pad + 12 + 4 * i;
        code[slot..slot + 4].copy_from_slice(&((arm_pc - switch_pc) as i32).to_be_bytes());
    }
    (code, switch_pc, arm_pcs, default_pc)
}

#[test]
fn switch_profile_store_records_deopt_seen_arm_after_saturation_and_respects_despec() {
    let (code, sw_pc, arm_pcs, default_pc) = tableswitch_bytecode();
    let store = SwitchProfileStore::default();
    let key = MethodKey {
        class_id: 91,
        method_name: Arc::from("dispatch"),
        descriptor: Arc::from("(I)I"),
    };

    // Saturate past SATURATE_TOTAL with arm 0 only.
    for _ in 0..5000 {
        store.record(key.clone(), code.len(), sw_pc, arm_pcs[0]);
    }
    let mut pruned = Vec::new();
    store.extend_pruned_edges_for_method(
        91,
        "dispatch",
        "(I)I",
        &code,
        code.len(),
        cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE,
        None,
        &mut pruned,
    );
    assert_eq!(
        pruned,
        vec![
            (sw_pc, arm_pcs[1]),
            (sw_pc, arm_pcs[2]),
            (sw_pc, arm_pcs[3]),
            (sw_pc, default_pc),
        ]
    );

    // An uncommon trap resuming interpreter on arm 2 must still be recorded
    // even past saturation so the recompile keeps arm 2 unpruned.
    store.record(key.clone(), code.len(), sw_pc, arm_pcs[2]);
    let mut after_deopt = Vec::new();
    store.extend_pruned_edges_for_method(
        91,
        "dispatch",
        "(I)I",
        &code,
        code.len(),
        cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE,
        None,
        &mut after_deopt,
    );
    assert_eq!(
        after_deopt,
        vec![(sw_pc, arm_pcs[1]), (sw_pc, arm_pcs[3]), (sw_pc, default_pc)]
    );

    // Despec withdrawal suppresses pruning at `sw_pc`.
    let despec = DespecRegistry::new();
    despec.insert(
        "probe/Test.dispatch:(I)I",
        sw_pc as u32,
        SPECULATION_ID_ANY,
    );
    let mut withdrawn = Vec::new();
    store.extend_pruned_edges_for_method(
        91,
        "dispatch",
        "(I)I",
        &code,
        code.len(),
        cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE,
        Some((&despec, "probe/Test.dispatch:(I)I")),
        &mut withdrawn,
    );
    assert!(withdrawn.is_empty());

    // Invalidation clears the class's switch profile.
    let mut gone = FxHashSet::default();
    gone.insert(91);
    store.invalidate_classes(&gone);
    let mut post_invalidate = Vec::new();
    store.extend_pruned_edges_for_method(
        91,
        "dispatch",
        "(I)I",
        &code,
        code.len(),
        cratonvm_jit::ir::MIN_OBSERVATIONS_TO_PRUNE,
        None,
        &mut post_invalidate,
    );
    assert!(post_invalidate.is_empty());
}
