use super::*;
use crate::ir::{CmpOp, IrType, SafepointSnapshot};

fn bare() -> Graph {
    let mut g = Graph::empty(0);
    g.entry = NO_NODE;
    g
}

/// The defect's shape: a guard at pc 5 whose snapshot names a compare
/// created after it (a higher id, no data user). The compare must come
/// first; with nothing named the order is untouched.
#[test]
fn named_compare_moves_ahead_of_its_guard() {
    let mut g = bare();
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let b = g.add(Op::Param(1), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let late = g.add(Op::Add, IrType::Int, vec![b, one], None);
    let cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![a, late], Some(2));
    g.safepoints.push(SafepointSnapshot::new(5, vec![a, b], vec![cmp], vec![]));
    let by_bci = snapshots_by_bci(&g);
    let mut nodes = vec![a, b, zero, guard, one, late, cmp];
    let moved = hoist_named_before_anchors(&g, &mut nodes, &by_bci);
    let at = |n: NodeId| nodes.iter().position(|&x| x == n).unwrap();
    assert_eq!(moved, 3, "cmp and its two in-block inputs after the guard");
    assert!(at(cmp) < at(guard), "{nodes:?}");
    assert!(at(late) < at(cmp) && at(one) < at(late), "inputs stay before users: {nodes:?}");
    assert_eq!(nodes.len(), 7);

    let mut g2 = bare();
    let z = g2.add(Op::Const(0), IrType::Int, vec![], None);
    let gd = g2.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, z], Some(5));
    let c = g2.add(Op::Const(7), IrType::Int, vec![], None);
    let mut plain = vec![z, gd, c];
    assert_eq!(hoist_named_before_anchors(&g2, &mut plain, &snapshots_by_bci(&g2)), 0);
    assert_eq!(plain, vec![z, gd, c], "an unnamed value keeps its place");
}

/// A named value computed from an effect after the anchor cannot move.
#[test]
fn named_value_over_an_effect_stays() {
    let mut g = bare();
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    let other = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![NO_NODE, zero], Some(9));
    let v = g.add(Op::Neg, IrType::Int, vec![other], None);
    g.safepoints.push(SafepointSnapshot::new(5, vec![v], vec![], vec![]));
    let mut nodes = vec![zero, guard, other, v];
    assert_eq!(hoist_named_before_anchors(&g, &mut nodes, &snapshots_by_bci(&g)), 0);
    assert_eq!(nodes, vec![zero, guard, other, v]);
}

/// A named value computed from the anchor's own result (a post-call frame
/// naming the call's value) is never moved ahead of the anchor.
#[test]
fn value_of_the_anchor_itself_stays() {
    let mut g = bare();
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let anchor = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    let v = g.add(Op::Neg, IrType::Int, vec![anchor], None);
    g.safepoints.push(SafepointSnapshot::new(5, vec![], vec![v], vec![]));
    let mut nodes = vec![zero, anchor, v];
    assert_eq!(hoist_named_before_anchors(&g, &mut nodes, &snapshots_by_bci(&g)), 0);
    assert_eq!(nodes, vec![zero, anchor, v]);
}

#[test]
fn unrolled_per_copy_frame_snapshots_are_isolated_from_by_bci() {
    let mut g = bare();
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let b = g.add(Op::Param(1), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let pre_shared_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    // Copy 0 uses the unnamed bci-5 snapshot (also claimed by `pre_shared_guard`, matching
    // `charat_trap`); copy 1 owns its own `copy_frame` `frame_snapshot`.
    let copy0_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    let copy1_val = g.add(Op::Add, IrType::Int, vec![b, one], None);
    let copy1_guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![NO_NODE, zero], Some(5));
    let copy1_late = g.add(Op::Add, IrType::Int, vec![copy1_val, one], None);
    g.safepoints.push(SafepointSnapshot::new(5, vec![a], vec![], vec![]));
    let mut copy_sp = SafepointSnapshot::new(5, vec![copy1_val], vec![], vec![]);
    copy_sp.copy_frame = true;
    g.safepoints.push(copy_sp);
    let sp1 = (g.safepoints.len() - 1) as u32;
    assert!(g.set_node_frame_snapshot(pre_shared_guard, 0));
    assert!(g.set_node_frame_snapshot(copy1_guard, sp1));

    let by_bci = snapshots_by_bci(&g);
    assert_eq!(
        by_bci.get(&5),
        Some(&vec![0]),
        "shared non-copy snapshot 0 must stay in snapshots_by_bci while copy_frame 1 is excluded"
    );

    let mut nodes = vec![
        a,
        b,
        zero,
        one,
        pre_shared_guard,
        copy0_guard,
        copy1_val,
        copy1_guard,
        copy1_late,
    ];
    let moved = hoist_named_before_anchors(&g, &mut nodes, &by_bci);
    assert_eq!(moved, 0, "copy0_guard must not pull copy1_val before copy0_guard");
    assert_eq!(
        nodes,
        vec![
            a,
            b,
            zero,
            one,
            pre_shared_guard,
            copy0_guard,
            copy1_val,
            copy1_guard,
            copy1_late,
        ]
    );
}

#[test]
fn guard_without_bytecode_pc_and_sb_virtual_builder_hoist_named_values() {
    let mut g = bare();
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    // `Op::Guard { bci: 9 }` with `bytecode_pc: None` (the common builder shape).
    let guard = g.add(Op::Guard { bci: 9 }, IrType::Void, vec![NO_NODE, zero], None);
    let c3 = g.add(Op::Const(3), IrType::Int, vec![], None);
    let sb_val = g.add(Op::Add, IrType::Int, vec![a, c3], None);
    let mut sp = SafepointSnapshot::new(9, vec![a], vec![], vec![]);
    sp.sb_virtual_builders.push(crate::ir::SbVirtualBuilder {
        id: 0,
        local_slot: Some(0),
        stack_slot: None,
        parts: vec![crate::ir::SbVirtualPart::Value {
            kind: crate::sb_chain_fuse::SbAppendKind::Int,
            val: sb_val,
        }],
    });
    g.safepoints.push(sp);
    let by_bci = snapshots_by_bci(&g);
    let mut nodes = vec![a, zero, guard, c3, sb_val];
    let moved = hoist_named_before_anchors(&g, &mut nodes, &by_bci);
    let at = |n: NodeId| nodes.iter().position(|&x| x == n).unwrap();
    assert_eq!(moved, 2);
    assert!(at(c3) < at(sb_val) && at(sb_val) < at(guard), "{nodes:?}");
}

#[test]
fn guard_bci_without_bytecode_pc_hoists_named_pure_value_before_anchor() {
    let mut g = bare();
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let b = g.add(Op::Param(1), IrType::Int, vec![], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    // LICM-planted loop predicate (`Op::Guard { bci: 19 }` with `bytecode_pc == None`).
    let guard = g.add(Op::Guard { bci: 19 }, IrType::Void, vec![NO_NODE, zero], None);
    let cmp = g.add(Op::Cmp(CmpOp::Gt), IrType::Int, vec![a, b], Some(19));
    g.safepoints
        .push(SafepointSnapshot::new(19, vec![a, b], vec![cmp], vec![]));
    let by_bci = snapshots_by_bci(&g);
    let mut nodes = vec![a, b, zero, guard, cmp];
    let moved = hoist_named_before_anchors(&g, &mut nodes, &by_bci);
    let at = |n: NodeId| nodes.iter().position(|&x| x == n).unwrap();
    assert_eq!(moved, 1);
    assert!(at(cmp) < at(guard), "{nodes:?}");
}

#[test]
fn spliced_anchor_hoists_outer_flat_snapshot_locals_before_raising_call() {
    let mut g = bare();
    let a = g.add(Op::Param(0), IrType::Int, vec![], None);
    let b = g.add(Op::Param(1), IrType::Int, vec![], None);
    let mem = g.add(Op::Start, IrType::Memory, vec![], None);
    // Spliced `Op::Call` at combined pc 500 whose `frame_snapshot` is a `SpliceScopeChain`
    // with outermost caller bci 110, while `PendingException` / flat fallback consults the
    // flat root snapshot at bci 110 naming `cmp`.
    let call = g.add(
        Op::Call { info_ptr: 0x1000 },
        IrType::Int,
        vec![NO_NODE, mem, a],
        Some(500),
    );
    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![a, b], Some(108));

    // Flat root snapshot at bci 110 naming `cmp` in local 2:
    g.safepoints
        .push(SafepointSnapshot::new(110, vec![a, b, cmp], vec![], vec![]));

    // Spliced chain snapshot at combined pc 500 (outermost caller at bci 110, not naming `cmp`
    // if `snapshot liveness` pruned a dead slot in the chain or only the flat handler reads it):
    let mut chain_sp = SafepointSnapshot::new(500, vec![a, a, b], vec![], vec![]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 7,
                method_key: "Callee.m:(I)I".to_string(),
                bci: 12,
                code_len: 30,
                max_locals: 1,
                locals_len: 1,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 110,
                code_len: 200,
                max_locals: 2,
                locals_len: 2,
                stack_len: 0,
            },
        ],
    }));
    g.safepoints.push(chain_sp);
    let chain_si = (g.safepoints.len() - 1) as u32;
    g.nodes[call as usize].frame_snapshot = Some(chain_si);

    let by_bci = snapshots_by_bci(&g);
    let mut nodes = vec![a, b, mem, call, cmp];
    let moved = hoist_named_before_anchors(&g, &mut nodes, &by_bci);
    let at = |n: NodeId| nodes.iter().position(|&x| x == n).unwrap();
    assert_eq!(moved, 1, "cmp named by outer flat snapshot at bci 110 must hoist before call");
    assert!(at(cmp) < at(call), "{nodes:?}");
}

