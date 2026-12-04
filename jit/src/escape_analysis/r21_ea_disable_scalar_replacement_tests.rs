use super::*;

#[test]
fn scalar_replacement_kill_switch_reaches_ir_escape_analysis() {
    let disabled = cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_DISABLE_SCALAR_REPLACEMENT", Some("1"))],
        ir_scalar_replacement_disabled,
    );
    assert!(disabled);
    let grouped = cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT", Some("-ir-scalar-replacement"))],
        ir_scalar_replacement_disabled,
    );
    assert!(grouped);
}

fn replaceable_object() -> Graph {
    let mut g = Graph::new();
    let alloc = g.add_node(
        Op::New {
            class_id: 1,
            num_fields: 1,
        },
        vec![],
    );
    let c = g.add_node(Op::Const(42), vec![]);
    let _st = g.add_node(Op::Store(0), vec![alloc, c]);
    let _ld = g.add_node(Op::Load(0), vec![alloc]);
    g
}
