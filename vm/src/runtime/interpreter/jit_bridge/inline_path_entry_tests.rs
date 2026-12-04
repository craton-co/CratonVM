use super::{CompilingMethodScope, InlinePathEntry, INLINE_RESOLVE_STATE};
use cratonvm_jit::ir::IR_RECURSIVE_INLINE_MAX_COPIES;
use cratonvm_types::ClassId;

#[test]
fn a_method_stacks_to_the_recursive_bound_and_depth_zero_starts_fresh() {
    let c = ClassId::new(7);
    let mut held = vec![InlinePathEntry::enter(0, c, "as", "(I)V").expect("first copy")];
    for depth in 1..=IR_RECURSIVE_INLINE_MAX_COPIES {
        held.push(InlinePathEntry::enter(depth, c, "as", "(I)V").expect("within the bound"));
    }
    let past = IR_RECURSIVE_INLINE_MAX_COPIES + 1;
    assert!(InlinePathEntry::enter(past, c, "as", "(I)V").is_none());
    // Another descriptor, class or method is another method.
    assert!(InlinePathEntry::enter(past, c, "as", "(J)V").is_some());
    assert!(InlinePathEntry::enter(past, ClassId::new(8), "as", "(I)V").is_some());
    // A depth-0 resolution nested here does not inherit the path, and gives
    // it back whole.
    let fresh = InlinePathEntry::enter(0, c, "as", "(I)V").expect("a fresh path");
    assert_eq!(INLINE_RESOLVE_STATE.with(|s| s.borrow().inline_path.len()), 1);
    drop(fresh);
    assert_eq!(INLINE_RESOLVE_STATE.with(|s| s.borrow().inline_path.len()), past);
    held.into_iter().rev().for_each(drop);
    assert_eq!(INLINE_RESOLVE_STATE.with(|s| s.borrow().inline_path.len()), 0);
}

#[test]
fn foreign_and_mutual_recursion_stop_after_one_occurrence_while_root_self_and_siblings_pass() {
    let cls = ClassId::new(1056);
    {
        let _root = CompilingMethodScope::enter(cls, "jj_2_1", "(I)Z");
        let e0 = InlinePathEntry::enter_with_max(0, cls, "jj_3_1", "()Z", 4)
            .expect("first occurrence of foreign callee on path");
        let e1 = InlinePathEntry::enter_with_max(1, cls, "jj_3R_Assignment_115", "()Z", 4)
            .expect("first occurrence of mutual callee 1");
        let e2 = InlinePathEntry::enter_with_max(2, cls, "jj_3R_Assignment_116", "()Z", 4)
            .expect("first occurrence of mutual callee 2");
        assert!(
            InlinePathEntry::enter_with_max(3, cls, "jj_3_1", "()Z", 4).is_none(),
            "mutual recursion back-edge to foreign callee must be refused immediately"
        );
        drop(e2);
        drop(e1);
        drop(e0);

        // A sibling call branch (not on the active stack) is a DAG diamond, not recursion.
        let other = InlinePathEntry::enter_with_max(0, cls, "jj_3_other", "()Z", 4)
            .expect("sibling caller");
        assert!(
            InlinePathEntry::enter_with_max(1, cls, "jj_3_1", "()Z", 4).is_some(),
            "DAG diamond reuse in a sibling branch must still be admitted"
        );
        drop(other);
    }

    // Direct self-recursion of the compiling root keeps its full `max_copies` budget,
    // whereas an indirect cycle through another method (`fib -> helper -> fib -> fib`) stops.
    {
        let _root = CompilingMethodScope::enter(cls, "fib", "(I)I");
        let mut self_chain = Vec::new();
        for depth in 0..=4 {
            self_chain.push(
                InlinePathEntry::enter_with_max(depth, cls, "fib", "(I)I", 4)
                    .expect("pure root self-recursion within max_copies"),
            );
        }
        assert!(InlinePathEntry::enter_with_max(5, cls, "fib", "(I)I", 4).is_none());
        self_chain.into_iter().rev().for_each(drop);

        let h0 = InlinePathEntry::enter_with_max(0, cls, "helper", "(I)I", 4).unwrap();
        let f1 = InlinePathEntry::enter_with_max(1, cls, "fib", "(I)I", 4)
            .expect("one occurrence of root after helper");
        assert!(
            InlinePathEntry::enter_with_max(2, cls, "helper", "(I)I", 4).is_none(),
            "indirect mutual cycle helper -> fib -> helper must stop"
        );
        assert!(
            InlinePathEntry::enter_with_max(2, cls, "fib", "(I)I", 4).is_none(),
            "self-recursion underneath an indirect cycle must also stop"
        );
        drop(f1);
        drop(h0);
    }
}

#[test]
fn compatible_real_jdk_synthetic_stub_yields_in_inline_and_final_devirt_gates() {
    use cratonvm_native_api::NativeKind;

    let real_vm = crate::vm::Vm::new(crate::config::VmConfig::with_host_jdk_default());
    let shared = &real_vm.shared;
    let cls_cid = {
        let mut cm = shared.classes.class_manager_write();
        cm.load_class("java/lang/Class")
            .expect("host JDK java/lang/Class must load")
    };
    assert_eq!(
        shared
            .natives
            .native_methods
            .kind_of("java/lang/Class", "getSimpleName", "()Ljava/lang/String;"),
        Some(NativeKind::SyntheticStub),
        "java/lang/Class.getSimpleName()Ljava/lang/String; is a SyntheticStub in --compatible"
    );
    assert!(
        !super::inline_screen_native_shadows(
            shared,
            None,
            "java/lang/Class",
            "getSimpleName",
            "()Ljava/lang/String;",
        ),
        "loaded real-JDK Class.getSimpleName() must yield its SyntheticStub in inline_screen_native_shadows"
    );
    {
        let cm = shared.classes.class_manager.read();
        let owner = crate::runtime::interpreter::invokevirtual_site_final_owner(
            shared,
            &cm,
            cls_cid,
            "java/lang/Class",
            "getSimpleName",
            "()Ljava/lang/String;",
        );
        assert_eq!(
            owner,
            Some(("java/lang/Class".to_string(), cls_cid)),
            "loaded real-JDK Class.getSimpleName() must yield its SyntheticStub in final_devirt_native_shadow"
        );
    }

    let synth_vm = crate::vm::Vm::new(crate::config::VmConfig::default());
    assert!(
        super::inline_screen_native_shadows(
            &synth_vm.shared,
            None,
            "java/lang/Class",
            "getSimpleName",
            "()Ljava/lang/String;",
        ),
        "synthetic-JDK Class.getSimpleName() must still shadow inline_screen_native_shadows"
    );
}


