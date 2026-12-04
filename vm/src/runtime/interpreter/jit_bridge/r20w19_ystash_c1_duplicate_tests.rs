use super::c1_duplicate_unbound_statics;

/// `MOV EAX, 7; RET`.
fn body() -> cratonvm_jit::CompiledMethod {
    let mut buf = cratonvm_jit::ExecutableBuffer::new(64).expect("executable buffer");
    buf.emit(&[0xB8, 0x07, 0x00, 0x00, 0x00, 0xC3]);
    cratonvm_jit::CompiledMethod::new(buf)
}

fn site(invoke_kind: u8) -> Box<cratonvm_jit::JitInvokeInfo> {
    Box::new(cratonvm_jit::JitInvokeInfo {
        class_name: "r20w19/C",
        method_name: "m",
        descriptor: "()V",
        num_jit_args: 0,
        return_type: b'V',
        invoke_kind,
        declaring_class_id: 0,
        owner_class_id: 0,
    })
}

/// Only a live single-pass body is a duplicate candidate, and only its
/// statically bound sites still on the dispatch helper (invokespecial 1,
/// invokestatic 3) keep a recompile worth running.
#[test]
fn a_single_pass_body_is_a_duplicate_only_with_no_static_site_on_the_helper() {
    assert_eq!(c1_duplicate_unbound_statics(&body()), Some(0));
    let mut virtuals = body();
    virtuals._jit_invoke_infos.push(site(0));
    virtuals._jit_invoke_infos.push(site(2));
    assert_eq!(
        c1_duplicate_unbound_statics(&virtuals),
        Some(0),
        "virtual and interface sites are the inline caches' either way"
    );
    let mut statics = body();
    statics._jit_invoke_infos.push(site(3));
    statics._jit_invoke_infos.push(site(1));
    statics._jit_invoke_infos.push(site(0));
    assert_eq!(c1_duplicate_unbound_statics(&statics), Some(2));
    let mut optimizing = body();
    optimizing.used_ir_backend = true;
    assert_eq!(c1_duplicate_unbound_statics(&optimizing), None);
    let mut wrapped = body();
    wrapped.requires_wrapped_entry = true;
    assert_eq!(c1_duplicate_unbound_statics(&wrapped), None);
    let retired = body();
    retired
        .retired
        .store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(c1_duplicate_unbound_statics(&retired), None);
    let superseded = body();
    superseded
        .superseded
        .store(true, std::sync::atomic::Ordering::Release);
    assert_eq!(c1_duplicate_unbound_statics(&superseded), None);
}

#[test]
fn a64_c1_live_body_stays_at_c1_tier_and_promotes_to_c2() {
    use crate::jit::tiered::{CompilationTier, MethodKey};
    use std::sync::Arc;

    let full_vm = crate::vm::Vm::new(crate::config::VmConfig::default());
    let vm = &full_vm.shared;
    let cid = cratonvm_types::ClassId::new(77);
    let key = MethodKey::with_class_id(cid, "pkg/Mapper", "compareIgnoreCase", "()I");

    let mut a64_c1 = body();
    a64_c1.used_ir_backend = true;
    a64_c1.is_a64_c1_body = true;
    vm.jit.jit_cache.write().put(
        Arc::from("pkg/Mapper"),
        Arc::from("compareIgnoreCase"),
        Arc::from("()I"),
        cid,
        a64_c1,
    );

    vm.jit.tiered_manager.on_method_invocation(&key);
    vm.jit
        .tiered_manager
        .compilation_complete(&key, CompilationTier::C1, 1);
    assert_eq!(
        vm.jit.tiered_manager.current_tier(&key),
        CompilationTier::C1,
        "AArch64 C1 IR body must remain at C1 in live_entry_probe so hot methods promote to C2"
    );
}

#[test]
fn a64_c1_bound_site_ic_invokespecial_is_not_counted_as_unbound_duplicate() {
    let mut a64_c1 = body();
    a64_c1.used_ir_backend = true;
    a64_c1.is_a64_c1_body = true;
    a64_c1._jit_invoke_infos.push(site(1));
    a64_c1
        ._jit_mic_slots
        .push(Box::new(cratonvm_jit::JitMICSlot::new()));
    assert_eq!(
        c1_duplicate_unbound_statics(&a64_c1),
        Some(0),
        "AArch64 C1 invokespecial bound to ir-bound-site-ic must not trigger a C1 duplicate recompile"
    );
    a64_c1.a64_c1_unbound_statics = 2;
    assert_eq!(
        c1_duplicate_unbound_statics(&a64_c1),
        Some(2),
        "AArch64 C1 generic-dispatch static/special sites must still report their exact unbound count"
    );
}

