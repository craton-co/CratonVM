// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ir::{CmpOp, IrBuilder, IrType, MemKind, Op, NO_NODE};
use cratonvm_types::{
    compact_ref_fields_enabled, register_class_layout, single_layout_domain,
    unregister_class_layout, CompactLayout, FieldStorageKind, FIRST_LAYOUT_DOMAIN,
};
use std::collections::HashMap;
use std::sync::Arc;

struct LayoutGuard(u32);

impl Drop for LayoutGuard {
    fn drop(&mut self) {
        unregister_class_layout(self.0);
    }
}

#[test]
#[cfg(target_arch = "x86_64")]
fn synthetic_store_with_field_row_pcs_lowers_inline_via_compact_row() {
    unsafe extern "C" fn fake_putfield_int(_obj: i64, _idx: i64, _val: i64) {}
    let mut b = IrBuilder::new(2, 4);
    b.set_param_types(&[IrType::Ref, IrType::Int]);
    b.set_field_info(HashMap::from([(2usize, (0usize, b'I'))]));
    let code = [0x2a, 0x1b, 0xb5, 0x00, 0x02, 0xb1, 0, 0];
    let mut graph = b.build(&code, 6).expect("int putfield builds");
    graph.proven_compact_withdrawn_pcs = Some(std::collections::HashSet::new());

    let orig_store = graph
        .nodes
        .iter()
        .position(|n| matches!(n.op, Op::Store(MemKind::Int)))
        .expect("store present") as NodeId;
    let ctrl = graph.nodes[orig_store as usize].inputs[0];
    let mem = graph.nodes[orig_store as usize].inputs[1];
    let base = graph.nodes[orig_store as usize].inputs[2];
    let fidx = graph.nodes[orig_store as usize].inputs[3];
    let val = graph.nodes[orig_store as usize].inputs[4];

    // Clone into a synthetic loop-exit write-back at `header_bci = 99` carrying
    // only `field_row_pcs` -> `2`, matching `loop_field_forward::add_cell_writeback`.
    let syn_store = graph.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![ctrl, mem, base, fidx, val],
        Some(99),
    );
    graph.synthetic_field_access_pcs.insert(99);
    graph.field_row_pcs.insert(syn_store, 2);
    graph.set_input(orig_store, 1, mem);
    graph.set_input(
        graph
            .nodes
            .iter()
            .position(|n| matches!(n.op, Op::Return))
            .unwrap() as NodeId,
        0,
        ctrl,
    );

    let graph = Box::leak(Box::new(graph));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(graph)));
    let plan = Box::leak(Box::new(plan_slots(graph, schedule, None)));
    let mut lo = super::tests::lowerer_over(graph, schedule, plan, 4096);
    lo.reg_alloc_on = true;
    lo.proven_fields_on = true;
    lo.putfield_int = fake_putfield_int as *const () as usize;
    let table: &'static [u64; 6] = Box::leak(Box::new([0u64; 6]));
    lo.read_bounds_addr = table.as_ptr() as usize;
    lo.compact_fields.insert((2usize, false), (12u32, false, b'I'));
    lo.gp_reg_of = vec![None; graph.nodes.len()];
    lo.gp_reg_live = vec![false; graph.nodes.len()];
    lo.gp_reg_of[base as usize] = Some(13);
    lo.gp_reg_of[val as usize] = Some(12);
    lo.mark_gp_reg_live(base);
    lo.mark_gp_reg_live(val);
    lo.alloc_slot(base);
    lo.alloc_slot(val);

    assert_eq!(
        lo.resolve_store_compact_row(syn_store, false),
        Some((12u32, false, b'I'))
    );

    let start_pos = lo.buf.pos();
    lo.cur_def = Some(syn_store);
    lo.lower_data_node(syn_store);
    let emitted = &lo.buf.as_slice()[start_pos..];
    assert!(
        !emitted.windows(2).any(|w| w == [0xff, 0xd0]),
        "synthetic putfield writeback with field_row_pcs must not emit helper CALL"
    );
    assert!(
        emitted
            .windows(7)
            .any(|w| w == [0x45, 0x89, 0xa5, 0x0c, 0x00, 0x00, 0x00]),
        "synthetic putfield writeback must write [R13 + 12] directly from R12D"
    );
}

#[test]
fn exact_if_nonnull_propagates_across_phi_cycle_and_requires_non_null_for_compact_proof() {
    let cid = 77_701u32;
    let _guard = LayoutGuard(cid);
    register_class_layout(
        FIRST_LAYOUT_DOMAIN,
        cid,
        Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![false],
            field_kinds: vec![FieldStorageKind::Int],
            ref_disps: vec![],
            total_size: 16,
        }),
    );

    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], Some(0));
    g.entry = start;
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![start], Some(0));
    let m0 = g.add(Op::Proj(1), IrType::Memory, vec![start], Some(0));
    let null = g.add(Op::Const(0), IrType::Ref, vec![], None);
    let fidx = g.add(Op::Const(0), IrType::Int, vec![], None);

    let head = g.add(
        Op::LoadStatic {
            class_id: 1,
            field_index: 0,
            type_tag: b'L',
            is_volatile: false,
        },
        IrType::Ref,
        vec![c0, m0],
        Some(1),
    );
    g.exact_if_nonnull.insert(head, cid);

    let region = g.add(Op::Region, IrType::Control, vec![c0, NO_NODE], Some(4));
    let phi = g.add(Op::Phi, IrType::Ref, vec![region, head, NO_NODE], Some(4));
    let mem = g.add(Op::Phi, IrType::Memory, vec![region, m0, head], Some(4));

    let cmp = g.add(Op::Cmp(CmpOp::Ne), IrType::Int, vec![phi, null], Some(6));
    let iff = g.add(Op::If, IrType::Control, vec![region, cmp], Some(6));
    let stay = g.add(Op::Proj(0), IrType::Control, vec![iff], Some(6));
    let exit = g.add(Op::Proj(1), IrType::Control, vec![iff], Some(6));

    let next = g.add(
        Op::Load(MemKind::Ref),
        IrType::Ref,
        vec![stay, mem, phi, fidx],
        Some(9),
    );
    g.exact_if_nonnull.insert(next, cid);
    g.set_input(region, 1, stay);
    g.set_input(phi, 2, next);
    g.exit = g.add(Op::Return, IrType::Void, vec![exit, phi], Some(12));

    assert_eq!(crate::ir::exact_if_nonnull_in_graph(&g, head, 0), Some(cid));
    assert_eq!(crate::ir::exact_if_nonnull_in_graph(&g, phi, 0), Some(cid));
    assert_eq!(crate::ir::exact_if_nonnull_in_graph(&g, next, 0), Some(cid));

    let g = Box::leak(Box::new(g));
    let schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g)));
    let plan = Box::leak(Box::new(plan_slots(g, schedule, None)));
    let mut lo = super::tests::lowerer_over(g, schedule, plan, 4096);

    // At the non-null compare itself, `phi` is still nullable -> must NOT
    // report plain compact (which allows eliding the null check!).
    lo.cur_def = Some(cmp);
    assert_eq!(
        lo.exact_class_from_nonnull_cmp(&g.nodes[cmp as usize], true),
        Some((phi, cid))
    );
    assert!(
        !lo.dominating_exact_class_is_plain_compact(phi),
        "nullable phi before non-null proof must not be treated as proven compact"
    );

    // Inside the non-null arm (`next`), `Cmp(Ne, phi, null)` dominates and
    // proves `phi` non-null; `exact_if_nonnull` then proves `cid`.
    lo.cur_def = Some(next);
    lo.note_receiver_non_null(phi);
    assert!(
        !lo.dominating_exact_class_is_plain_compact(phi),
        "class-level exact_if_nonnull must not prove per-instance compactness"
    );
}
