use super::*;
use crate::ir::{CmpOp, Graph, IrType, Op, SafepointSnapshot};

#[test]
fn a_compare_loses_only_its_unconsumable_frame_reader() {
    for reader in 0..8 {
        let mut g = Graph::empty(0);
        let start = g.add(Op::Start, IrType::Control, vec![], None);
        g.entry = start;
        let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
        let arg = g.add(Op::Param(0), IrType::Int, vec![start], None);
        let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
        let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![arg, zero], Some(1));
        g.exit = g.add(Op::Return, IrType::Void,
            vec![ctrl, if reader == 2 { cmp } else { arg }], Some(3));
        let mut sp = SafepointSnapshot::new(2, vec![], vec![cmp], vec![]);
        if reader == 6 {
            sp.stack.clear();
            sp.monitors.push(cmp);
        }
        g.push_safepoint(sp);
        if reader == 1 || reader == 6 {
            g.add(Op::Guard { bci: 2 }, IrType::Void, vec![ctrl, arg], Some(2));
        }
        let mut map = ir_lower::ScalarReplacementMap::default();
        if (3..=5).contains(&reader) {
            map.objects.insert(zero, ir_lower::VirtualObjectInfo {
                class_id: 1, array_element_type: None, num_fields: 1,
                field_values: if reader == 3 { vec![Some(cmp)] } else { vec![] },
                new_ctrl: ctrl, store_ctrls: vec![], store_nodes: vec![],
                store_fields: if reader == 4 { vec![Some((0, Some(cmp)))] } else { vec![] },
                loop_phis: (reader == 5).then_some(vec![(0, cmp)]),
                non_null_cond: None,
            });
        }
        if reader == 7 { g.wide_entry.insert(arg, cmp); }
        let removed = ir_prune_unconsumable_snapshots_described(&mut g, &[], Some(&map));
        assert_eq!(removed, usize::from(reader != 1 && reader != 6));
        assert_eq!(g.nodes[cmp as usize].op == Op::Dead, reader == 0,
            "a comparison whose only reader was a dropped frame must disappear; actual data, frame, recipe and entry readers retain it (reader={reader})");
        assert!(g.verify_use_lists().is_ok());
    }
}

#[test]
fn bci_zero_param_snapshot_retained_for_entry_layout_epoch_hoist() {
    use crate::deopt::DeoptReason;
    use crate::ir::{MemKind, NO_NODE};

    unsafe extern "C" fn dummy_getfield(_ctx: usize, _base: usize, _idx: u64) -> i64 {
        0
    }
    unsafe extern "C" fn dummy_dispatch_threw() -> i64 {
        0
    }

    let build_loop_without_bci0_trap = |osr: bool| {
        let mut g = Graph::empty(0);
        g.osr_compile = osr;
        let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
        let entry_ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
        let entry_mem = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
        let param = g.add(Op::Param(0), IrType::Ref, vec![], Some(0));
        let off = g.add(Op::Const(16), IrType::Int, vec![], Some(1));
        let hdr = g.add(
            Op::Region,
            IrType::Control,
            vec![entry_ctrl, NO_NODE],
            Some(4),
        );
        let mem_phi = g.add(
            Op::Phi,
            IrType::Memory,
            vec![hdr, entry_mem, NO_NODE],
            Some(4),
        );
        let one = g.add(Op::Const(1), IrType::Int, vec![], Some(4));
        let zero = g.add(Op::Const(0), IrType::Int, vec![], Some(4));
        let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![one, zero], Some(4));
        let iff = g.add(Op::If, IrType::Control, vec![hdr, cmp], Some(4));
        let body_ctrl = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(7));
        let exit_ctrl = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(12));
        let load = g.add(
            Op::Load(MemKind::Int),
            IrType::Int,
            vec![body_ctrl, mem_phi, param, off],
            Some(7),
        );
        g.set_input(hdr, 1, body_ctrl);
        g.set_input(mem_phi, 2, load);
        g.entry = start;
        g.exit = g.add(Op::Return, IrType::Void, vec![exit_ctrl, mem_phi], Some(12));
        // bci 0 has no trapping node; only bci 7 (loop load) traps.
        g.push_safepoint(SafepointSnapshot::new(0, vec![param], vec![], vec![]));
        g.push_safepoint(SafepointSnapshot::new(7, vec![param], vec![], vec![]));
        g
    };

    // Normal compile with a loop hoists the single method-entry layout_epoch
    // guard to bci 0, whether the prune kept the Param-only bci 0 snapshot or
    // the lowerer synthesizes the entry frame from the params.
    let mut g = build_loop_without_bci0_trap(false);
    let _ = ir_prune_unconsumable_snapshots_described(&mut g, &[], None);

    let sched = crate::ir_schedule::schedule(&g);
    // SAFETY: `JitRuntimeHelpers` is `#[repr(C)]` of `usize` function pointers.
    let mut helpers: crate::JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.getfield = dummy_getfield as *const () as usize;
    helpers.dispatch_threw = dummy_dispatch_threw as *const () as usize;
    let cm = ir_lower::lower(&g, &sched, 1, 1, &helpers).expect("loop compiles cleanly");
    let pts: Vec<_> = cm
        ._deopt_point_boxes
        .iter()
        .map(|p| &**p)
        .chain(cm.deopt_points.iter())
        .map(|p| (p.bci, p.reason))
        .collect();
    assert!(
        pts.iter()
            .any(|&(bci, reason)| bci == 0 && reason == DeoptReason::ClassLoading),
        "the entry layout_epoch guard must hoist to bci 0; got {pts:?}"
    );
    assert!(
        !cm.deopt_points
            .iter()
            .any(|p| p.reason == DeoptReason::ClassLoading && p.bci == 7),
        "loop load at bci 7 must not emit its own ClassLoading layout_epoch guard"
    );

    // OSR compile still prunes the unreachable bci 0 snapshot.
    let mut g_osr = build_loop_without_bci0_trap(true);
    let removed_osr = ir_prune_unconsumable_snapshots_described(&mut g_osr, &[], None);
    assert_eq!(removed_osr, 1, "osr compile must still prune bci 0");
}
