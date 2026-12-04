// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{IrType, SafepointSnapshot};

#[test]
fn default_on_kill_switch_disables_tail_cleanup() {
    assert!(drop_orphaned_frame_copies_enabled());
    let direct = cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT_IR_DROP_ORPHANED_FRAME_COPIES", Some("0"))],
        drop_orphaned_frame_copies_enabled,
    );
    assert!(!direct);
    let grouped = cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT", Some("-ir-drop-orphaned-frame-copies"))],
        drop_orphaned_frame_copies_enabled,
    );
    assert!(!grouped);
}

#[test]
fn removes_a_previously_named_duplicate_frame_orphaned_by_the_pipeline() {
    let mut graph = Graph::empty(0);
    let value = graph.add(Op::Const(7), IrType::Int, vec![], None);
    let removed = graph.add(Op::Const(8), IrType::Int, vec![], None);
    graph.push_safepoint(SafepointSnapshot::new(2, vec![value], vec![], vec![]));
    graph.push_safepoint(SafepointSnapshot::new(2, vec![removed], vec![], vec![]));
    graph.nodes[value as usize].frame_snapshot = Some(0);
    graph.nodes[removed as usize].frame_snapshot = Some(1);
    let named_before = snapshot_named_mask(&graph);
    graph.nodes[removed as usize].op = Op::Dead;

    assert_eq!(drop_orphaned_frame_copies(&mut graph, &named_before, None), 1);
    assert_eq!(graph.safepoints.len(), 1);
    assert_eq!(graph.nodes[value as usize].frame_snapshot, Some(0));
}
