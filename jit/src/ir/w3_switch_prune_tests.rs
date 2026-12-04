// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use std::sync::Arc;

fn lookupswitch_body(keys: &[i32]) -> Vec<u8> {
    let n = keys.len();
    let pad = 2usize;
    let switch_pc = 1usize;
    let table_len = 1 + pad + 8 + 8 * n;
    let arm_base = switch_pc + table_len;
    let default_pc = arm_base + 4 * n;
    let end_pc = default_pc + 2;

    let mut code = vec![0x1a, 0xab, 0x00, 0x00];
    let default_off = (default_pc - switch_pc) as i32;
    code.extend_from_slice(&default_off.to_be_bytes());
    code.extend_from_slice(&(n as i32).to_be_bytes());
    for (i, &k) in keys.iter().enumerate() {
        let target = (arm_base + 4 * i - switch_pc) as i32;
        code.extend_from_slice(&k.to_be_bytes());
        code.extend_from_slice(&target.to_be_bytes());
    }
    for i in 0..n {
        let arm_pc = arm_base + 4 * i;
        code.push(0x03 + (i as u8 % 5));
        let goto_pc = arm_pc + 1;
        let off = (end_pc - goto_pc) as i16;
        code.push(0xa7);
        code.extend_from_slice(&off.to_be_bytes());
    }
    code.push(0x02);
    code.push(0xac);
    code.push(0xac);
    code
}

fn tableswitch_body(low: i32, high: i32) -> (Vec<u8>, usize, Vec<usize>, usize) {
    let n = (high - low + 1) as usize;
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
        code.push(0x03 + (i as u8 % 5));
        code.push(0xac);
    }
    code.push(0x02);
    code.push(0xac);
    // Pad each arm is 2 bytes: iconst_i + ireturn; default is 2 bytes: iconst_m1 + ireturn.
    for (i, &arm_pc) in arm_pcs.iter().enumerate() {
        let off = (arm_pc - switch_pc) as i32;
        let slot = switch_pc + 1 + pad + 12 + 4 * i;
        code[slot..slot + 4].copy_from_slice(&off.to_be_bytes());
    }
    (code, switch_pc, arm_pcs, default_pc)
}

#[test]
fn lookupswitch_prunes_untaken_arms_and_default_to_single_guard() {
    let keys = [10, 20, 30, 40];
    let code = lookupswitch_body(&keys);
    let table = crate::bytecode_analysis::switch_table(&code, code.len(), 1).expect("switch");
    let pruned: Vec<(usize, usize)> = table
        .cases
        .iter()
        .skip(1)
        .map(|&(_, target)| (1usize, target))
        .chain(std::iter::once((1usize, table.default)))
        .collect();

    let mut padded = code.clone();
    padded.extend_from_slice(&[0, 0]);
    let graph = with_top_level_pruned_switch_edges(&code, pruned, || {
        IrBuilder::new(1, 1)
            .build(&padded, code.len())
            .expect("pruned switch graph should build")
    });

    assert!(
        !graph.nodes.iter().any(|n| matches!(n.op, Op::Switch { .. })),
        "pruned switch should not emit Op::Switch"
    );
    assert!(
        !graph.nodes.iter().any(|n| n.op == Op::If),
        "single-live-arm switch with pruned default should lower to Guard, not Op::If"
    );
    let guards: Vec<_> = graph
        .nodes
        .iter()
        .filter(|n| n.op == Op::Guard { bci: 1 })
        .collect();
    assert_eq!(guards.len(), 1);
    assert_eq!(graph.unstable_if_trap_pcs, vec![1]);
}

#[test]
fn tableswitch_prunes_until_despec_withdraws_pc() {
    let (code, sw_pc, arm_pcs, default_pc) = tableswitch_body(0, 3);
    let mut padded = code.clone();
    padded.extend_from_slice(&[0, 0]);
    let pruned = vec![
        (sw_pc, arm_pcs[1]),
        (sw_pc, arm_pcs[2]),
        (sw_pc, arm_pcs[3]),
        (sw_pc, default_pc),
    ];

    let graph = with_top_level_pruned_switch_edges(&code, pruned.clone(), || {
        IrBuilder::new(1, 1)
            .build(&padded, code.len())
            .expect("pruned tableswitch graph should build")
    });
    assert!(!graph.nodes.iter().any(|n| matches!(n.op, Op::Switch { .. })));
    assert_eq!(graph.unstable_if_trap_pcs, vec![sw_pc]);

    // Once `despec` marks `sw_pc`, pruning is withdrawn cleanly.
    let despec = Arc::new(crate::deopt::DespecRegistry::new());
    despec.insert(
        "probe/Target.run:(I)I",
        u32::try_from(sw_pc).expect("bci"),
        crate::deopt::SPECULATION_ID_ANY,
    );
    let mut builder = IrBuilder::new(1, 1);
    builder.set_frozen_receivers(None, Some(despec), "probe/Target.run:(I)I".to_string());
    let withdrawn_graph = with_top_level_pruned_switch_edges(&code, pruned, || {
        builder
            .build(&padded, code.len())
            .expect("withdrawn switch graph should build")
    });
    assert!(
        withdrawn_graph
            .nodes
            .iter()
            .any(|n| matches!(n.op, Op::Switch { .. })),
        "withdrawn pc must fall back to full Op::Switch"
    );
}

#[test]
fn switch_prune_accepts_target_immediately_after_switch_instruction() {
    let keys = [10, 20, 30, 40];
    let code = lookupswitch_body(&keys);
    let table = crate::bytecode_analysis::switch_table(&code, code.len(), 1).expect("switch");
    // Prune `cases[0]` (which sits directly at `sw_pc + len`) and leave only `cases[1]`.
    let pruned: Vec<(usize, usize)> = table
        .cases
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != 1)
        .map(|(_, &(_, target))| (1usize, target))
        .chain(std::iter::once((1usize, table.default)))
        .collect();
    let mut padded = code.clone();
    padded.extend_from_slice(&[0, 0]);
    let graph = with_top_level_pruned_switch_edges(&code, pruned, || {
        IrBuilder::new(1, 1)
            .build(&padded, code.len())
            .expect("pruned lookupswitch with adjacent target should build")
    });
    assert!(!graph.nodes.iter().any(|n| matches!(n.op, Op::Switch { .. })));
    assert!(!graph.nodes.iter().any(|n| n.op == Op::If));
    assert_eq!(
        graph.nodes.iter().filter(|n| n.op == Op::Guard { bci: 1 }).count(),
        1
    );

    let (tcode, sw_pc, arm_pcs, default_pc) = tableswitch_body(0, 3);
    let mut tpadded = tcode.clone();
    tpadded.extend_from_slice(&[0, 0]);
    let tpruned = vec![
        (sw_pc, arm_pcs[0]),
        (sw_pc, arm_pcs[2]),
        (sw_pc, arm_pcs[3]),
        (sw_pc, default_pc),
    ];
    let tgraph = with_top_level_pruned_switch_edges(&tcode, tpruned, || {
        IrBuilder::new(1, 1)
            .build(&tpadded, tcode.len())
            .expect("pruned tableswitch with adjacent target should build")
    });
    assert!(!tgraph.nodes.iter().any(|n| matches!(n.op, Op::Switch { .. })));
    assert!(!tgraph.nodes.iter().any(|n| n.op == Op::If));
    assert_eq!(
        tgraph.nodes.iter().filter(|n| n.op == Op::Guard { bci: sw_pc }).count(),
        1
    );
}
