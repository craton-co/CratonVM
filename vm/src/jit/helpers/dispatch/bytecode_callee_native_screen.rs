// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Class-hierarchy-aware native/intrinsic shadow screen for JIT bytecode-callee
//! templates (`resolve_virtual_bytecode_callee`, `resolve_special_bytecode_callee`,
//! `resolve_static_bytecode_callee`).
//!
//! Previously, all three template resolvers rejected any `(method_name,
//! descriptor)` matching `NativeMethodRegistry::might_have_method_descriptor`
//! regardless of receiver or declaring class — forcing every polymorphic or
//! uncompiled `.toString()`, `.equals(Object)`, `.hashCode()`, `.get(...)`,
//! `.put(...)`, `.size()`, `.write(...)`, `.read(...)`, `.run()` call on user
//! or unshadowed JDK classes down the slow by-name `invoke_or_native` path on
//! every call.

use cratonvm_types::ClassId;

use super::*;

/// Pre-check before resolving `owner` / `receiver_class_id`: when
/// `(method_name, descriptor)` collides with *some* registered native or table
/// intrinsic, require no class redefinition in the process and (for statically
/// bound `static` / `special` sites) no native or intrinsic registered on the
/// symbolic `cp_class_name`.
#[inline]
pub(super) fn bytecode_callee_site_may_admit(
    vm: &SharedVm,
    cp_class_name: Option<&str>,
    method_name: &str,
    descriptor: &str,
) -> bool {
    let any_native = vm
        .natives
        .native_methods
        .might_have_method_descriptor(method_name, descriptor);
    let any_intrinsic =
        cratonvm_native_builtins::intrinsics::might_have_method_descriptor(method_name, descriptor);
    if !any_native && !any_intrinsic {
        return true;
    }
    if crate::classloading::any_class_redefined() {
        return false;
    }
    if let Some(cp_name) = cp_class_name {
        if (any_native
            && vm
                .natives
                .native_methods
                .find(cp_name, method_name, descriptor)
                .is_some())
            || (any_intrinsic
                && cratonvm_native_builtins::intrinsics::lookup(cp_name, method_name, descriptor)
                    .is_some())
        {
            return false;
        }
    }
    true
}

/// Post-check after `build_bytecode_callee_cached` has already verified no
/// `native_methods` entry exists on `start_class_id ..= declaring_class_id` or
/// `declaring_class_id`: when `(method_name, descriptor)` is present in the
/// global native or intrinsic name sets, also verify every class along
/// `start_class_id ..= declaring_class_id` (and `declaring_class_id` itself for
/// interface defaults) has a real class file, is not a `record` (whose
/// generated `equals`/`hashCode`/`toString` dispatch through
/// `record_object_intrinsic`), and carries no table intrinsic.
pub(super) fn bytecode_callee_chain_admits(
    vm: &SharedVm,
    start_class_id: ClassId,
    declaring_class_id: ClassId,
    method_name: &str,
    descriptor: &str,
) -> bool {
    let any_native = vm
        .natives
        .native_methods
        .might_have_method_descriptor(method_name, descriptor);
    let any_intrinsic =
        cratonvm_native_builtins::intrinsics::might_have_method_descriptor(method_name, descriptor);
    if !any_native && !any_intrinsic {
        return true;
    }
    if crate::classloading::any_class_redefined() {
        return false;
    }
    let cm = vm.classes.class_manager.read();
    let store = cm.class_store();
    let mut probe = Some(start_class_id);
    let mut reached_declaring = false;
    let mut steps = 0usize;
    while let Some(cid) = probe {
        steps += 1;
        if steps > 64 {
            return false;
        }
        let Some(cls) = store.get(cid) else {
            return false;
        };
        if cls.dispatch_lacks_class_file() || cls.is_record() {
            return false;
        }
        if any_intrinsic
            && cratonvm_native_builtins::intrinsics::lookup(&cls.name, method_name, descriptor)
                .is_some()
        {
            return false;
        }
        if cid == declaring_class_id {
            reached_declaring = true;
            break;
        }
        probe = cls.superclass;
    }
    if !reached_declaring {
        let Some(decl_cls) = store.get(declaring_class_id) else {
            return false;
        };
        if decl_cls.dispatch_lacks_class_file()
            || decl_cls.is_record()
            || (any_intrinsic
                && cratonvm_native_builtins::intrinsics::lookup(
                    &decl_cls.name,
                    method_name,
                    descriptor,
                )
                .is_some())
        {
            return false;
        }
    }
    true
}
