use super::*;
use crate::ir::{Graph, IrType, MemKind, Op};

/// `v = new V(); v.out = m;` plus a store to slot 0 of the same reference
/// whose value is `kind`/`ty` and whose declaring class is `decl`.
fn two_slot0_stores(kind: MemKind, ty: IrType, decl: Option<u32>) -> (Graph, Vec<ir::NodeId>) {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let new = |g: &mut Graph, cid| {
        g.add(Op::New { class_id: cid, num_fields: 1 }, IrType::Ref, vec![ctrl, mem], None)
    };
    let m = new(&mut g, 8);
    let v = new(&mut g, 7);
    let off0 = g.add(Op::Const(0), IrType::Int, vec![], None);
    let own = g.add(Op::Store(MemKind::Ref), IrType::Memory, vec![ctrl, mem, v, off0, m], None);
    g.field_decl_class.insert(own, 7);
    let value = g.add(Op::Const(1), ty, vec![], None);
    let foreign = g.add(Op::Store(kind), IrType::Memory, vec![ctrl, own, v, off0, value], None);
    if let Some(c) = decl {
        g.field_decl_class.insert(foreign, c);
    }
    (g, vec![own, foreign])
}

fn agree(g: &Graph, stores: &[ir::NodeId]) -> bool {
    field_accesses_agree(g, &[], stores, &|id| ir_load_store_field_index(g, id))
}

#[test]
fn a_foreign_int_store_into_a_reference_slot_refuses() {
    let (g, stores) = two_slot0_stores(MemKind::Int, IrType::Int, None);
    assert!(!agree(&g, &stores));
}

#[test]
fn a_store_declared_by_another_class_refuses() {
    let (g, stores) = two_slot0_stores(MemKind::Ref, IrType::Ref, Some(9));
    assert!(!agree(&g, &stores));
}

#[test]
fn stores_of_one_field_agree() {
    let (g, stores) = two_slot0_stores(MemKind::Ref, IrType::Ref, Some(7));
    assert!(agree(&g, &stores));
}
