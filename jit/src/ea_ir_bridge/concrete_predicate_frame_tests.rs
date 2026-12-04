use super::*;
use crate::ir::{Graph, IrType, MemKind, Op, SafepointSnapshot};

#[test]
fn a_moved_frame_retains_allocation_and_stores_but_still_forwards_loads() {
    for array in [false, true] {
        for preserve in [false, true] {
            let mut g = Graph::empty(0);
            let start = g.add(Op::Start, IrType::Control, vec![], None);
            let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
            let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
            let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
            let seven = g.add(Op::Const(7), IrType::Int, vec![], None);
            let one = g.add(Op::Const(1), IrType::Int, vec![], None);
            let op = if array {
                Op::NewArray {
                    element_type: 10,
                    component_class_id: 0,
                }
            } else {
                Op::New {
                    class_id: 7,
                    num_fields: 1,
                }
            };
            let mut inputs = vec![ctrl, mem];
            if array {
                inputs.push(one);
            }
            let allocation = g.add(op, IrType::Ref, inputs, Some(1));
            let store = g.add(
                if array {
                    Op::ArrayStore(MemKind::Int)
                } else {
                    Op::Store(MemKind::Int)
                },
                IrType::Memory,
                vec![ctrl, mem, allocation, zero, seven],
                Some(2),
            );
            let load = g.add(
                if array {
                    Op::ArrayLoad(MemKind::Int)
                } else {
                    Op::Load(MemKind::Int)
                },
                IrType::Int,
                vec![ctrl, store, allocation, zero],
                Some(3),
            );
            let ret = g.add(Op::Return, IrType::Int, vec![ctrl, load], Some(4));
            g.entry = start;
            g.exit = ret;
            let mut frame = SafepointSnapshot::new(3, vec![allocation], vec![], vec![]);
            frame.preserve_allocations = preserve;
            g.push_safepoint(frame);
            let guard = g.add(Op::Guard { bci: 3 }, IrType::Void, vec![ctrl, one], Some(3));
            assert!(g.set_node_frame_snapshot(guard, 0));
            let (ea, ids) = escape_analysis_from_ir(&g);
            let result = escape_analysis::analyze_escapes(&ea);
            assert_eq!(
                result.scalar_replaceable.len(),
                1,
                "array={array} preserve={preserve}"
            );
            let (map, plans) =
                build_scalar_replacement_map_with_plans(&g, &ids, &result, &Default::default());
            assert_eq!(plans.len(), 1, "still forwards the field read");
            assert_eq!(
                map.objects.contains_key(&allocation),
                !preserve,
                "concrete allocation has no virtual recipe"
            );
            apply_ea_to_ir_planned(&mut g, &ids, &result, &Default::default(), Some(plans));
            assert_eq!(
                g.nodes[allocation as usize].op == Op::Dead,
                !preserve,
                "retain original identity"
            );
            assert_eq!(
                g.nodes[store as usize].op == Op::Dead,
                !preserve,
                "retain initialized heap state"
            );
            assert_eq!(g.nodes[load as usize].op, Op::Dead);
            assert_eq!(g.nodes[ret as usize].inputs[1], seven);
        }
    }
}

#[test]
fn a_required_chain_holding_a_monitor_retains_allocation_while_forwarding_loads() {
    let mut g = Graph::empty(0);
    let start = g.add(Op::Start, IrType::Control, vec![], None);
    let ctrl = g.add(Op::Proj(0), IrType::Control, vec![start], None);
    let mem = g.add(Op::Proj(1), IrType::Memory, vec![start], None);
    let zero = g.add(Op::Const(0), IrType::Int, vec![], None);
    let nine = g.add(Op::Const(9), IrType::Int, vec![], None);
    let one = g.add(Op::Const(1), IrType::Int, vec![], None);
    let lock_obj = g.add(Op::Param(0), IrType::Ref, vec![start], None);
    let alloc = g.add(
        Op::New {
            class_id: 7,
            num_fields: 1,
        },
        IrType::Ref,
        vec![ctrl, mem],
        Some(1),
    );
    let store = g.add(
        Op::Store(MemKind::Int),
        IrType::Memory,
        vec![ctrl, mem, alloc, zero, nine],
        Some(2),
    );
    let load = g.add(
        Op::Load(MemKind::Int),
        IrType::Int,
        vec![ctrl, store, alloc, zero],
        Some(3),
    );
    let guard = g.add(Op::Guard { bci: 5 }, IrType::Void, vec![ctrl, one], Some(5));
    let ret = g.add(Op::Return, IrType::Int, vec![ctrl, load], Some(6));
    g.entry = start;
    g.exit = ret;
    let mut chain_sp = SafepointSnapshot::new(5, vec![alloc], vec![], vec![lock_obj]);
    chain_sp.splice_scope = Some(std::sync::Arc::new(crate::ir::SpliceScopeChain {
        scopes: vec![
            crate::ir::SpliceScopeFrame {
                class_id: 1,
                method_key: "Callee.fmt:()V".to_string(),
                bci: 2,
                code_len: 10,
                max_locals: 1,
                locals_len: 0,
                stack_len: 0,
            },
            crate::ir::SpliceScopeFrame {
                class_id: 0,
                method_key: String::new(),
                bci: 5,
                code_len: 0,
                max_locals: 0,
                locals_len: 0,
                stack_len: 0,
            },
        ],
    }));
    g.push_safepoint(chain_sp);
    assert!(g.set_node_frame_snapshot(guard, 0));

    let (ea, ids) = escape_analysis_from_ir(&g);
    let result = escape_analysis::analyze_escapes(&ea);
    assert_eq!(result.scalar_replaceable.len(), 1);
    let (map, plans) =
        build_scalar_replacement_map_with_plans(&g, &ids, &result, &Default::default());
    assert_eq!(plans.len(), 1, "field load forwarding still applies");
    assert!(
        !map.objects.contains_key(&alloc),
        "monitor-bearing chain must keep heap allocation concrete"
    );
    apply_ea_to_ir_planned(&mut g, &ids, &result, &Default::default(), Some(plans));
    assert_ne!(g.nodes[alloc as usize].op, Op::Dead);
    assert_eq!(g.nodes[load as usize].op, Op::Dead);
    assert_eq!(g.nodes[ret as usize].inputs[1], nine);
}
