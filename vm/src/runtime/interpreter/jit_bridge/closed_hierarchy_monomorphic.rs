// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Closed-hierarchy monomorphism proof for unguarded C2 IR splicing, and
//! guarded CHA single-target fallback for unprofiled nested call sites.
//!
//! 1. **Unguarded closed-hierarchy monomorphism (`site_target_is_permanently_monomorphic`):**
//!    `IrBuilder` splices an unguarded constant-pool `invokevirtual` body with
//!    no runtime class compare, so the target MUST remain the unique selected
//!    method for every future subclass load without relying on deopt-forcing
//!    CHA invalidation (`invalidate_forcing_exits` only withdraws published
//!    entries and cannot rewrite live stack frames). A class subtree is
//!    permanently closed forever when:
//!    - bytecode verification is active (`!skip_verification`) and `cp_class_id`
//!      is a non-interface class (JVMS §4.9.2 verifies `invokevirtual` receiver
//!      assignability, whereas `invokeinterface` receivers are not verified), AND
//!    - every class from `cp_class_id` downward is either `final`, `sealed`
//!      (`PermittedSubclasses`, JVMS §5.3.5) with all permitted subclasses
//!      already loaded in the same defining loader and recursively closed, or
//!      `java/lang/AbstractStringBuilder` in `Bootstrap` with only its two
//!      `final` `java.base` subclasses (`StringBuilder`, `StringBuffer`), AND
//!    - no proper subtype in that closed subtree declares `(callee_method,
//!      callee_desc)`.
//!
//! 2. **Guarded CHA single-target fallback for unprofiled nested sites
//!    (`nested_unprofiled_cha_guard_class`):**
//!    When an `invokevirtual` / `invokeinterface` inside a spliced callee has
//!    fewer than `MIN_GUARDED_RECEIVER_EVIDENCE` profile observations (e.g. a
//!    delegation wrapper like `ReflectionFactory` -> `JavaLangReflectAccess`),
//!    query CHA for a unique loaded concrete implementor and route it through
//!    the guarded `ExactClassIs` + fallback `Op::Call` path (100% sound even if
//!    a second implementor loads later).

use cratonvm_types::{ClassId, ClassLoaderId};

use super::*;

const MAX_CLOSED_SUBTREE_CLASSES: usize = 16;
const MAX_CLOSED_SUBTREE_DEPTH: usize = 8;

/// Prove that an unguarded `invokevirtual` against `cp_class_id` whose lookup
/// resolved `declaring_id`'s `(callee_method, callee_desc)` can never select
/// any other body for the lifetime of the VM.
pub(in crate::runtime::interpreter::jit_bridge) fn site_target_is_permanently_monomorphic(
    shared: &SharedVm,
    cm: &crate::classloading::ClassManager,
    cp_class_id: ClassId,
    declaring_id: ClassId,
    callee_method: &str,
    callee_desc: &str,
) -> bool {
    if shared.config.skip_verification {
        return false;
    }
    let Some(cp_cls) = cm.get_class(cp_class_id) else {
        return false;
    };
    let Some(decl_cls) = cm.get_class(declaring_id) else {
        return false;
    };
    // `invokeinterface` receivers are not verifier-checked on the operand stack
    // (JVMS §4.9.2), and an interface default method could be overridden by an
    // unrelated interface in a diamond; restrict unguarded proof to class methods
    // invoked on a non-interface static receiver class.
    if cp_cls.is_interface()
        || decl_cls.is_interface()
        || cp_cls.dispatch_lacks_class_file()
        || decl_cls.dispatch_lacks_class_file()
    {
        return false;
    }

    let mut visited: Vec<ClassId> = Vec::with_capacity(4);
    if !collect_closed_subtree_without_override(
        cm,
        cp_class_id,
        declaring_id,
        callee_method,
        callee_desc,
        &mut visited,
        0,
    ) {
        return false;
    }

    // Record bytecode-copied dependency on every class in the closed subtree so
    // any JVMTI `redefineClass` withdraws the compiled artifact cleanly.
    for id in visited {
        shared.jit.jit_cache.note_bytecode_copied(id);
    }
    true
}

fn collect_closed_subtree_without_override(
    cm: &crate::classloading::ClassManager,
    cid: ClassId,
    declaring_id: ClassId,
    callee_method: &str,
    callee_desc: &str,
    visited: &mut Vec<ClassId>,
    depth: usize,
) -> bool {
    if depth > MAX_CLOSED_SUBTREE_DEPTH || visited.len() >= MAX_CLOSED_SUBTREE_CLASSES {
        return false;
    }
    if visited.contains(&cid) {
        return true;
    }
    let Some(cls) = cm.get_class(cid) else {
        return false;
    };
    if cls.is_interface() || cls.dispatch_lacks_class_file() {
        return false;
    }
    if cid != declaring_id && cls.find_method(callee_method, callee_desc).is_some() {
        return false;
    }
    visited.push(cid);

    if cls.is_final() {
        return true;
    }

    // Arm 1: JEP 409 `sealed` class (`PermittedSubclasses` attribute).
    // JVMS §5.3.5 requires every direct subclass to be listed in
    // `permitted_subclasses` and defined by the same defining loader.
    if cls.is_sealed() {
        let loader = cls.loader_id;
        let start_idx = visited.len();
        for sub_name in &cls.permitted_subclasses {
            let Some(sub_id) = cm.loaded_class_under_exact_key(sub_name, loader) else {
                return false;
            };
            let Some(sub_cls) = cm.get_class(sub_id) else {
                return false;
            };
            if sub_cls.superclass != Some(cid) || sub_cls.loader_id != loader {
                return false;
            }
            if !collect_closed_subtree_without_override(
                cm,
                sub_id,
                declaring_id,
                callee_method,
                callee_desc,
                visited,
                depth + 1,
            ) {
                return false;
            }
        }
        // Belt-and-suspenders: ensure no synthetic/test class in `ClassStore`
        // registered itself as a subtype outside `permitted_subclasses`.
        let Some(loaded_subs) = cm
            .class_store()
            .subtypes_of(cid, MAX_CLOSED_SUBTREE_CLASSES + 1)
        else {
            return false;
        };
        return loaded_subs
            .iter()
            .all(|s| *s == cid || visited[start_idx..].contains(s) || visited.contains(s));
    }

    // Arm 2: `java/lang/AbstractStringBuilder` is package-private in the
    // prohibited `java.lang` bootstrap package; its only `java.base` subclasses
    // are `java/lang/StringBuilder` and `java/lang/StringBuffer` (both `final`).
    if cls.loader_id == ClassLoaderId::Bootstrap
        && cls.name.as_ref() == "java/lang/AbstractStringBuilder"
    {
        for sub_name in ["java/lang/StringBuilder", "java/lang/StringBuffer"] {
            let Some(sub_id) = cm.loaded_class_under_exact_key(sub_name, ClassLoaderId::Bootstrap)
            else {
                return false;
            };
            let Some(sub_cls) = cm.get_class(sub_id) else {
                return false;
            };
            if sub_cls.superclass != Some(cid)
                || !sub_cls.is_final()
                || sub_cls.dispatch_lacks_class_file()
                || sub_cls.find_method(callee_method, callee_desc).is_some()
            {
                return false;
            }
            if !visited.contains(&sub_id) {
                visited.push(sub_id);
            }
        }
        let Some(loaded_subs) = cm.class_store().subtypes_of(cid, 4) else {
            return false;
        };
        return loaded_subs.iter().all(|s| visited.contains(s));
    }

    false
}

/// For an unprofiled virtual/interface call site inside a spliced body, return
/// CHA's unique concrete receiver `ClassId` (`u32`) to guard with
/// `ExactClassIs` + fallback `Op::Call`.
pub(in crate::runtime::interpreter::jit_bridge) fn nested_unprofiled_cha_guard_class(
    shared: &SharedVm,
    declaring_id: ClassId,
    profile_spoke_poly: bool,
    receiver_row: Option<&cratonvm_jit::profile::ReceiverCounts>,
    target: &cratonvm_jit::InlineInvokeTarget,
) -> Option<u32> {
    if profile_spoke_poly
        || !crate::runtime::env_cache::jit_cha()
        || !cratonvm_jit::ir_cha_guarded_splice_enabled()
    {
        return None;
    }
    let unprofiled = match receiver_row {
        None => true,
        Some(counts) => {
            cratonvm_jit::profile::ReceiverEvidence::of(counts)
                .summary()
                .observations
                < cratonvm_jit::MIN_GUARDED_RECEIVER_EVIDENCE
        }
    };
    if !unprofiled {
        return None;
    }
    resolve_unique_concrete_bind(
        shared,
        declaring_id,
        &target.class_name,
        &target.method_name,
        &target.descriptor,
    )
    .map(|b| b.implementor_class_id)
    .filter(|&id| id != 0)
}
