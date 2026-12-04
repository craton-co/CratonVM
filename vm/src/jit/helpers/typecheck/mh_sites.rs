// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// Resolve a `VarHandle` access-mode call site to the erased native the
/// registry actually holds, mirroring `invoke_on_class_shared_inner`'s
/// signature-polymorphic arm: base class first, then the exact receiver class.
///
/// `None` for anything that is not a `VarHandle` receiver carrying a
/// polymorphic method name, which keeps every other site on the behaviour it
/// had. `prefers_exact_signature_polymorphic_receiver` names only
/// `java/lang/foreign/DowncallHandle`, a `MethodHandle` receiver, so the
/// exact-first ordering that predicate selects cannot apply here.
pub fn resolve_signature_polymorphic_native_site(
    vm: &SharedVm,
    dispatch_class: &str,
    info: &JitInvokeInfo,
) -> Option<(
    String,
    cratonvm_native_api::NativeMethodId,
    Option<&'static str>,
)> {
    if !crate::vm::vm_exec::is_var_handle_signature_polymorphic_receiver(dispatch_class)
        || !crate::vm::vm_exec::is_signature_polymorphic_method_name(info.method_name)
    {
        return None;
    }
    let registry = &vm.natives.native_methods;
    pub(super) const BASE: &str = "java/lang/invoke/VarHandle";
    for owner in [BASE, dispatch_class] {
        for poly_desc in crate::vm::vm_exec::SIGNATURE_POLYMORPHIC_NATIVE_DESCRIPTORS {
            if let Some(id) = registry.resolve_id(owner, info.method_name, poly_desc) {
                return Some((owner.to_string(), id, Some(poly_desc)));
            }
        }
    }
    None
}

/// Round 13 wave 10 (lane callcost4; the "compiled caller's path into the
/// door" of `r12w7-mh5-invoke-door-rows-time-is-mostly-throws-CLOSED-20261006.md`):
/// may this cache serve an `invokevirtual MethodHandle.invoke` /
/// `invokeExact` site whose receiver's class is `lookup_class`?
///
/// Only for the VM's own carrier, whose class IS `java/lang/invoke/MethodHandle`
/// (`lang_invoke::alloc_method_handle`, and `panama`'s downcall carrier, which
/// the door itself routes). For such a receiver every arm `invoke_or_native` and
/// `invoke_on_class_shared_inner` ask before their signature-polymorphic block
/// declines -- the `DowncallHandle` arms test another class name, the carrier is
/// not a lambda or annotation proxy, `MethodHandle` declares no method of the
/// site's concrete descriptor and inherits no native under it -- so the call
/// always ends in that block: the call-site descriptor armed
/// (`arms_poly_call_site`), `MethodHandle`'s erased native run through the
/// funnel, its result through `unbox_poly_return_checked`. This entry is that
/// ending, and the receiver-class guard every virtual entry carries keeps a
/// real JDK `MethodHandle` subclass (a `DirectMethodHandle`, a `Species_L`) on
/// the by-name route. `CRATONVM_JIT_SITE_CACHE_MH_INVOKE=0` refuses the family
/// again, as before (read on the cold fill only).
pub fn method_handle_carrier_site(lookup_class: &str) -> bool {
    lookup_class == "java/lang/invoke/MethodHandle" && true
}

/// SBR3 wave 2 (lane mhperf): the same site cache for a REAL JDK `MethodHandle`
/// receiver (`DirectMethodHandle`, a `BoundMethodHandle` species, an adapter): a
/// subclass of `java/lang/invoke/MethodHandle` in `java.lang.invoke`. `invoke` /
/// `invokeExact` are `final` natives of `MethodHandle` that no subclass can declare
/// or override, so for such a receiver too every arm `invoke_or_native` asks before
/// its signature-polymorphic block declines, and the call ends in that block; the
/// entry is that ending, guarded on the receiver's class like every virtual entry.
/// `CRATONVM_JIT_SITE_CACHE_MH_REAL=0` sends these receivers by name again. Read on
/// the cold fill only.
pub fn real_method_handle_site(
    vm: &SharedVm,
    lookup_class: &str,
    receiver_class_id: Option<ClassId>,
) -> bool {
    let Some(cid) = receiver_class_id else {
        return false;
    };
    lookup_class.starts_with("java/lang/invoke/")
        && lookup_class != "java/lang/invoke/MethodHandle"
        && vm
            .classes
            .class_manager
            .try_read()
            .is_some_and(|cm| cm.is_subclass_of_by_name(cid, "java/lang/invoke/MethodHandle"))
}

/// The erased native a [`method_handle_carrier_site`] resolves to: the
/// signature-polymorphic block's own lookup (`SIGNATURE_POLYMORPHIC_NATIVE_DESCRIPTORS`
/// in order, on `MethodHandle`, which for the carrier is also the exact
/// receiver class). Cold: fill time only.
pub fn resolve_method_handle_carrier_native(
    vm: &SharedVm,
    info: &JitInvokeInfo,
) -> Option<(
    String,
    cratonvm_native_api::NativeMethodId,
    Option<&'static str>,
)> {
    let registry = &vm.natives.native_methods;
    pub(super) const BASE: &str = "java/lang/invoke/MethodHandle";
    for poly_desc in crate::vm::vm_exec::SIGNATURE_POLYMORPHIC_NATIVE_DESCRIPTORS {
        if let Some(id) = registry.resolve_id(BASE, info.method_name, poly_desc) {
            return Some((BASE.to_string(), id, Some(poly_desc)));
        }
    }
    None
}
