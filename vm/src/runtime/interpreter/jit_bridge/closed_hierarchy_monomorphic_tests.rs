// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::closed_hierarchy_monomorphic::{
    nested_unprofiled_cha_guard_class, site_target_is_permanently_monomorphic,
};
use crate::classloading::{Class, ClassId, ClassLoaderId, ClassState};
use cratonvm_classloading::ClassOrigin;
use crate::config::VmConfig;
use crate::vm::SharedVm;
use cratonvm_reader::attribute::{Attribute, CodeAttribute, LazyAttribute};
use cratonvm_reader::class_access_flags::{ClassAccessFlags, MethodAccessFlags};
use cratonvm_reader::class_file_version::ClassFileVersion;
use cratonvm_reader::constant_pool::{ConstantPool, ConstantPoolEntry};
use cratonvm_reader::method::ClassFileMethod;
use std::sync::Arc;

fn make_int_getter(name: &str) -> ClassFileMethod {
    ClassFileMethod {
        name: Arc::from(name),
        descriptor: Arc::from("()I"),
        access_flags: MethodAccessFlags::PUBLIC,
        attributes: vec![LazyAttribute::Decoded(Attribute::Code(Box::new(
            CodeAttribute {
                max_stack: 1,
                max_locals: 1,
                code: cratonvm_reader::ByteView::from_vec(vec![0x07, 0xac]), // iconst_4; ireturn
                exception_table: vec![],
                attributes: vec![],
            },
        )))],
    }
}

#[allow(clippy::too_many_arguments)]
fn define_real_class(
    shared: &SharedVm,
    name: &str,
    loader: ClassLoaderId,
    access_flags: ClassAccessFlags,
    superclass: Option<ClassId>,
    interfaces: Vec<ClassId>,
    permitted_subclasses: Vec<String>,
    methods: Vec<ClassFileMethod>,
) -> ClassId {
    let mut cm = shared.classes.class_manager.write();
    let id = cm.class_store.next_id();
    let mut cls = Class {
        id,
        loader_id: loader,
        name: cratonvm_types::intern_arc(name),
        source_file: None,
        version: ClassFileVersion::JAVA_21,
        state: ClassState::Initialized,
        initializing_thread: None,
        constant_pool: ConstantPool::new(vec![ConstantPoolEntry::Tombstone]),
        access_flags,
        superclass: None,
        interfaces: vec![],
        fields: vec![],
        methods,
        first_field_index: 0,
        num_total_fields: 0,
        bootstrap_methods: vec![],
        signature: None,
        annotations: Vec::new(),
        nest_host: None,
        nest_members: Vec::new(),
        record_components: Vec::new(),
        permitted_subclasses,
        inner_classes: Vec::new(),
        enclosing_method: None,
        hidden: false,
        module_name: None,
        origin: ClassOrigin::default(),
        has_finalizer: false,
        code_source: None,
        array_info: None,
        record_object_methods: std::sync::atomic::AtomicU8::new(0),
        init_state: Arc::new(std::sync::atomic::AtomicU8::new(0)),
    };
    cm.class_store.add(cls);
    if let Some(sup) = superclass {
        cm.set_superclass(id, Some(sup));
    }
    if !interfaces.is_empty() {
        cm.set_interfaces(id, interfaces);
    }
    cm.register_class_name(loader, name, id);
    id
}

#[test]
fn sealed_hierarchy_is_monomorphic_only_when_all_permitted_leaves_are_loaded_closed_and_non_overriding()
{
    let shared = SharedVm::new(VmConfig::default());
    let obj_id = shared
        .classes
        .class_manager
        .read()
        .loaded_class_under_exact_key("java/lang/Object", ClassLoaderId::Bootstrap)
        .expect("Object loaded");

    const BASE: &str = "cratonvm/chm_test/SealedBase";
    const SUB_A: &str = "cratonvm/chm_test/FinalSubA";
    const SUB_B: &str = "cratonvm/chm_test/FinalSubB";

    let base_id = define_real_class(
        &shared,
        BASE,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::ABSTRACT | ClassAccessFlags::SUPER,
        Some(obj_id),
        vec![],
        vec![SUB_A.to_string(), SUB_B.to_string()],
        vec![make_int_getter("sharedVal"), make_int_getter("overriddenVal")],
    );
    let _sub_a = define_real_class(
        &shared,
        SUB_A,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::FINAL | ClassAccessFlags::SUPER,
        Some(base_id),
        vec![],
        vec![],
        vec![],
    );

    // Before SubB is loaded, the sealed subtree is incomplete -> NOT monomorphic.
    {
        let cm = shared.classes.class_manager.read();
        assert!(!site_target_is_permanently_monomorphic(
            &shared,
            &cm,
            base_id,
            base_id,
            "sharedVal",
            "()I",
        ));
    }

    // Load final SubB overriding `overriddenVal` but inheriting `sharedVal`.
    let _sub_b = define_real_class(
        &shared,
        SUB_B,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::FINAL | ClassAccessFlags::SUPER,
        Some(base_id),
        vec![],
        vec![],
        vec![make_int_getter("overriddenVal")],
    );

    {
        let cm = shared.classes.class_manager.read();
        // `sharedVal` has no override in any permitted final leaf -> permanently monomorphic!
        assert!(site_target_is_permanently_monomorphic(
            &shared,
            &cm,
            base_id,
            base_id,
            "sharedVal",
            "()I",
        ));
        // `overriddenVal` is overridden by SubB -> NOT monomorphic!
        assert!(!site_target_is_permanently_monomorphic(
            &shared,
            &cm,
            base_id,
            base_id,
            "overriddenVal",
            "()I",
        ));
    }
}

#[test]
fn sealed_interface_is_refused_for_unguarded_splice_and_served_by_cha_guard() {
    let shared = SharedVm::new(VmConfig::default());
    let obj_id = shared
        .classes
        .class_manager
        .read()
        .loaded_class_under_exact_key("java/lang/Object", ClassLoaderId::Bootstrap)
        .expect("Object loaded");

    const IFACE: &str = "cratonvm/chm_test/SingleImplIface";
    const IMPL_1: &str = "cratonvm/chm_test/ImplOne";
    const IMPL_2: &str = "cratonvm/chm_test/ImplTwo";

    let iface_id = define_real_class(
        &shared,
        IFACE,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::INTERFACE | ClassAccessFlags::ABSTRACT,
        Some(obj_id),
        vec![],
        vec![IMPL_1.to_string()],
        vec![make_int_getter("run")],
    );
    let impl1_id = define_real_class(
        &shared,
        IMPL_1,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::FINAL | ClassAccessFlags::SUPER,
        Some(obj_id),
        vec![iface_id],
        vec![],
        vec![make_int_getter("run")],
    );

    // Interfaces are never unguarded-monomorphic (JVMS §4.9.2).
    {
        let cm = shared.classes.class_manager.read();
        assert!(!site_target_is_permanently_monomorphic(
            &shared,
            &cm,
            iface_id,
            impl1_id,
            "run",
            "()I",
        ));
    }

    let target = cratonvm_jit::InlineInvokeTarget {
        class_name: IFACE.to_string(),
        method_name: "run".to_string(),
        descriptor: "()I".to_string(),
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 2,
        declaring_class_id: impl1_id.as_u32(),
        target_class_id: 0,
        resolved_class_id: 0,
        owner_class_id: 0,
        direct_entry: None,
    };

    // Unprofiled nested CHA guard finds the single concrete implementor `impl1_id`.
    assert_eq!(
        nested_unprofiled_cha_guard_class(&shared, impl1_id, false, None, &target),
        Some(impl1_id.as_u32())
    );

    // Once a second implementor loads, CHA refuses cleanly.
    let _impl2_id = define_real_class(
        &shared,
        IMPL_2,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::FINAL | ClassAccessFlags::SUPER,
        Some(obj_id),
        vec![iface_id],
        vec![],
        vec![make_int_getter("run")],
    );
    assert_eq!(
        nested_unprofiled_cha_guard_class(&shared, impl1_id, false, None, &target),
        None
    );
}
