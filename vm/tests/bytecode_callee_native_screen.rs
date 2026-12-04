// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use cratonvm_classloading::ClassOrigin;
use cratonvm_jit::JitInvokeInfo;
use cratonvm_reader::attribute::{Attribute, CodeAttribute, LazyAttribute};
use cratonvm_reader::class_access_flags::{ClassAccessFlags, MethodAccessFlags};
use cratonvm_reader::class_file_version::ClassFileVersion;
use cratonvm_reader::constant_pool::{ConstantPool, ConstantPoolEntry};
use cratonvm_reader::method::ClassFileMethod;
use cratonvm_vm::classloading::{Class, ClassId, ClassLoaderId, ClassState};
use cratonvm_vm::jit::helpers::resolve_virtual_bytecode_callee;
use cratonvm_vm::vm::SharedVm;
use std::sync::Arc;

fn to_string_method() -> ClassFileMethod {
    ClassFileMethod {
        name: Arc::from("toString"),
        descriptor: Arc::from("()Ljava/lang/String;"),
        access_flags: MethodAccessFlags::PUBLIC,
        attributes: vec![LazyAttribute::Decoded(Attribute::Code(Box::new(
            CodeAttribute {
                max_stack: 1,
                max_locals: 1,
                code: cratonvm_reader::ByteView::from_vec(vec![0x01, 0xb0]), // aconst_null; areturn
                exception_table: vec![],
                attributes: vec![],
            },
        )))],
    }
}

fn define_class(
    vm: &SharedVm,
    name: &str,
    superclass: Option<ClassId>,
    methods: Vec<ClassFileMethod>,
) -> ClassId {
    let mut cm = vm.classes.class_manager.write();
    let id = cm.class_store.next_id();
    cm.class_store.add(Class {
        id,
        loader_id: ClassLoaderId::Application,
        name: cratonvm_types::intern_arc(name),
        source_file: None,
        version: ClassFileVersion::JAVA_21,
        state: ClassState::Initialized,
        initializing_thread: None,
        constant_pool: ConstantPool::new(vec![ConstantPoolEntry::Tombstone]),
        access_flags: ClassAccessFlags::PUBLIC | ClassAccessFlags::SUPER,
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
        record_components: vec![],
        permitted_subclasses: vec![],
        inner_classes: Vec::new(),
        enclosing_method: None,
        hidden: false,
        module_name: None,
        origin: ClassOrigin::default(),
        has_finalizer: false,
        code_source: None,
        array_info: None,
        record_object_methods: std::sync::atomic::AtomicU8::new(0),
        init_state: Arc::new(std::sync::atomic::AtomicU8::new(
            cratonvm_classloading::CLASS_INIT_INITIALIZED,
        )),
    });
    if let Some(sup) = superclass {
        cm.set_superclass(id, Some(sup));
    }
    cm.register_class_name(ClassLoaderId::Application, name, id);
    id
}

#[test]
fn virtual_bytecode_callee_admits_unshadowed_tostring_override_and_refuses_object_tostring() {
    let vm = SharedVm::new(cratonvm_vm::config::VmConfig::default());
    let obj_id = vm
        .classes
        .class_manager
        .read()
        .loaded_class_under_exact_key("java/lang/Object", ClassLoaderId::Bootstrap)
        .expect("Object loaded");

    let overriding = define_class(
        &vm,
        "cratonvm/bc_screen/OverridesToString",
        Some(obj_id),
        vec![to_string_method()],
    );
    let inheriting = define_class(
        &vm,
        "cratonvm/bc_screen/InheritsObjectToString",
        Some(obj_id),
        vec![],
    );

    let info = JitInvokeInfo {
        class_name: "java/lang/Object",
        method_name: "toString",
        descriptor: "()Ljava/lang/String;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: overriding.as_u32(),
        owner_class_id: 0,
    };

    let mut init_pending = false;
    let resolved_override =
        resolve_virtual_bytecode_callee(&vm, &info, overriding, false, &mut init_pending);
    assert!(
        resolved_override.is_some(),
        "unshadowed toString() override must resolve to a cached bytecode template"
    );

    let mut init_pending2 = false;
    let resolved_inherited =
        resolve_virtual_bytecode_callee(&vm, &info, inheriting, false, &mut init_pending2);
    assert!(
        resolved_inherited.is_none(),
        "class inheriting Object.toString() must still yield to Object's registered native"
    );
}
