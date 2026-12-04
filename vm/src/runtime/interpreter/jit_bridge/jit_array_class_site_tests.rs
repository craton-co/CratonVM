// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{CpResolvers, SubstitutedOwners};
use crate::classloading::{Class, ClassId, ClassLoaderId, ClassState};
use crate::config::VmConfig;
use crate::vm::SharedVm;
use cratonvm_jit::JitNewSite;
use cratonvm_reader::class_access_flags::ClassAccessFlags;
use cratonvm_reader::class_file_version::ClassFileVersion;
use cratonvm_reader::constant_pool::{ConstantPool, ConstantPoolEntry};

fn define_with_flags(
    shared: &SharedVm,
    name: &str,
    loader: ClassLoaderId,
    access_flags: ClassAccessFlags,
    pool: Vec<ConstantPoolEntry>,
) -> ClassId {
    let mut cm = shared.classes.class_manager.write();
    let id = cm.class_store.next_id();
    cm.class_store.add(Class {
        id,
        loader_id: loader,
        name: cratonvm_types::intern_arc(name),
        source_file: None,
        version: ClassFileVersion::JAVA_8,
        state: ClassState::Initialized,
        initializing_thread: None,
        constant_pool: ConstantPool::new(pool),
        access_flags,
        superclass: None,
        interfaces: vec![],
        fields: vec![],
        methods: vec![],
        first_field_index: 0,
        num_total_fields: 0,
        bootstrap_methods: vec![],
        signature: None,
        annotations: Vec::new(),
        nest_host: None,
        nest_members: Vec::new(),
        record_components: Vec::new(),
        permitted_subclasses: Vec::new(),
        inner_classes: Vec::new(),
        enclosing_method: None,
        hidden: false,
        module_name: None,
        origin: cratonvm_classloading::ClassOrigin::default(),
        has_finalizer: false,
        code_source: None,
        array_info: None,
        record_object_methods: std::sync::atomic::AtomicU8::new(0),
        init_state: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
    });
    cm.register_class_name(loader, name, id);
    id
}

fn cp_resolvers<'a>(shared: &'a SharedVm, class_id: ClassId) -> CpResolvers<'a> {
    CpResolvers {
        shared,
        class_id,
        substituted_owners: SubstitutedOwners::default(),
        method_name: "probe",
        method_descriptor: "(Ljava/lang/Object;)I",
        code: &[],
        ldc2w_trace: None,
        invoke_operands: Default::default(),
        first_calls_seen: Default::default(),
        deferred_fields_seen: Default::default(),
    }
}

#[test]
fn cp_new_site_synthesizes_prim_and_loaded_ref_arrays_without_loading_unloaded_or_inaccessible() {
    let shared = SharedVm::new(VmConfig::default());
    const LOADED_ELEM: &str = "cratonvm/jit_arr_test/LoadedElem";
    const UNLOADED_ELEM: &str = "cratonvm/jit_arr_test/UnloadedElem";
    const SECRET_ELEM: &str = "cratonvm/other_pkg/SecretElem";

    let _loaded_elem_id = define_with_flags(
        &shared,
        LOADED_ELEM,
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::SUPER,
        vec![ConstantPoolEntry::Tombstone],
    );
    let _secret_elem_id = define_with_flags(
        &shared,
        SECRET_ELEM,
        ClassLoaderId::Application,
        ClassAccessFlags::SUPER, // package-private in another package
        vec![ConstantPoolEntry::Tombstone],
    );

    let pool = vec![
        ConstantPoolEntry::Tombstone,
        ConstantPoolEntry::Utf8("[B".into()),                        // 1
        ConstantPoolEntry::ClassReference { name_index: 1 },         // 2: [B
        ConstantPoolEntry::Utf8("[[I".into()),                       // 3
        ConstantPoolEntry::ClassReference { name_index: 3 },         // 4: [[I
        ConstantPoolEntry::Utf8(format!("[L{LOADED_ELEM};").into()), // 5
        ConstantPoolEntry::ClassReference { name_index: 5 },         // 6: [LLoadedElem;
        ConstantPoolEntry::Utf8(format!("[L{UNLOADED_ELEM};").into()), // 7
        ConstantPoolEntry::ClassReference { name_index: 7 },         // 8: [LUnloadedElem;
        ConstantPoolEntry::Utf8(format!("[L{SECRET_ELEM};").into()), // 9
        ConstantPoolEntry::ClassReference { name_index: 9 },         // 10: [LSecretElem;
        ConstantPoolEntry::Utf8(format!("[[L{LOADED_ELEM};").into()), // 11
        ConstantPoolEntry::ClassReference { name_index: 11 },        // 12: [[LLoadedElem;
    ];

    let holder = define_with_flags(
        &shared,
        "cratonvm/jit_arr_test/Holder",
        ClassLoaderId::Application,
        ClassAccessFlags::PUBLIC | ClassAccessFlags::SUPER,
        pool,
    );

    let cp = cp_resolvers(&shared, holder);

    // 1. Primitive 1-D and multi-D arrays synthesize and resolve on demand.
    assert!(matches!(
        cp.new_site(2),
        Some(JitNewSite::Resolved { class_id, .. }) if class_id != 0
    ));
    assert!(matches!(
        cp.new_site(4),
        Some(JitNewSite::Resolved { class_id, .. }) if class_id != 0
    ));

    // 2. Reference 1-D and 2-D arrays over an already-loaded accessible component resolve.
    assert!(matches!(
        cp.new_site(6),
        Some(JitNewSite::Resolved { class_id, .. }) if class_id != 0
    ));
    assert!(matches!(
        cp.new_site(12),
        Some(JitNewSite::Resolved { class_id, .. }) if class_id != 0
    ));

    // 3. Reference array over an UNLOADED component stays Deferred and never loads it.
    assert!(matches!(cp.new_site(8), Some(JitNewSite::Deferred { .. })));
    assert!(
        shared
            .classes
            .class_manager
            .read()
            .loaded_class_under_exact_key(UNLOADED_ELEM, ClassLoaderId::Application)
            .is_none()
    );

    // 4. Reference array over an INACCESSIBLE package-private component stays Deferred
    //    so runtime JVMS §5.4.4 raises IllegalAccessError.
    assert!(matches!(cp.new_site(10), Some(JitNewSite::Deferred { .. })));
}
