// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

pub(super) fn tmf_engine_get_trust_managers(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let this = this_arg(args)?;
    let id = get_tm_id(ctx, this);
    if crate::nbflags().dbg_tls_auth_ok {
        eprintln!(
            "[dbg-tls-auth] tmf_engine_get_trust_managers this_ptr={:?} read_id={}",
            this.as_ptr(),
            id
        );
    }

    let cls_id = ctx
        .ensure_class_initialized("javax/net/ssl/TrustManager")
        .unwrap_or(cratonvm_types::ClassId::new(0));
    // GC NOTE: same rooting as `kmf_engine_get_key_managers` above.
    let mut scope = cratonvm_native_api::NativeHandleScope::new(ctx);
    let arr = scope.new_ref_array(cls_id, 1);
    let arr_h = scope.root(arr);
    let tm = try_alloc_concurrent_synthetic(&mut *scope, FQN_X509_TM, 2)?;
    let tm_h = scope.root(tm);
    let tm = scope.get(&tm_h);
    set_tm_id(&mut *scope, tm, id);
    let tm = scope.get(&tm_h);
    if crate::nbflags().dbg_tls_auth_ok {
        eprintln!(
            "[dbg-tls-auth] tmf_engine_get_trust_managers stamped tm_ptr={:?} id={}",
            tm.as_ptr(),
            id
        );
    }
    let arr = scope.get(&arr_h);
    scope.set_array_element(arr, 0, Value::Object(Some(tm)));
    Ok(Some(Value::Object(Some(scope.get(&arr_h)))))
}

pub(super) fn tmf_engine_init(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    tmf_engine_init_kind(ctx, args, false)
}

/// `TrustManagerFactoryImpl$PKIXFactory.engineInit(KeyStore)`: the state is
/// marked PKIX (see [`TrustManagerState::pkix`]; nio20 wave 4, L4).
pub(super) fn tmf_engine_init_pkix(
    ctx: &mut dyn NativeContext,
    args: &[Value],
) -> MethodCallResult {
    tmf_engine_init_kind(ctx, args, true)
}

fn tmf_engine_init_kind(
    ctx: &mut dyn NativeContext,
    args: &[Value],
    pkix: bool,
) -> MethodCallResult {
    let this = this_arg(args)?;
    // gc-common w13-a: `this` is written through and recorded as the state's
    // carrier by `set_tm_id` below, so it is pinned before anything here can
    // reach Java, and re-read after.
    let this_pin = ctx.pin_native_root(this);
    let ks_id = match args.get(1) {
        Some(Value::Object(Some(ks))) => read_keystore_id(ctx, *ks),
        _ => 0,
    };
    let mut state = build_trust_manager_state(ks_id);
    state.pkix = pkix;
    crate::t27_tls::set_pending_tm_trust_roots(state.anchor_ders.clone());
    let id = register_trust_manager_state_in_vm(ctx.vm_identity(), state);
    let this = ctx.read_native_pin(this_pin, this);
    ctx.unpin_native_roots(this_pin);
    if crate::nbflags().dbg_tls_auth_ok {
        eprintln!(
            "[dbg-tls-auth] tmf_engine_init this_ptr={:?} ks_id={} new_tm_id={}",
            this.as_ptr(),
            ks_id,
            id
        );
    }
    set_tm_id(ctx, this, id);
    Ok(Some(Value::Object(None)))
}
