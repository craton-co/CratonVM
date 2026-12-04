// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use crate::lang_class;
use cratonvm_native_api::NativeContext;
use cratonvm_types::{error::MethodCallResult, Value};

/// Helper for the `proxy.getClass().getInterfaces()` round-trip:
/// fetch the interfaces array stored on the proxy at field 1.
pub(super) fn native_proxy_get_interfaces(
    ctx: &mut dyn NativeContext,
    args: &[Value],
) -> MethodCallResult {
    let arr = match args.first() {
        Some(Value::Object(Some(proxy))) => ctx.get_field(*proxy, 1),
        _ => Value::Object(None),
    };
    Ok(Some(arr))
}

/// proxy-real-classfile increment 2 — body for the synthetic
/// `Proxy$Instance.<init>(InvocationHandler, Class[])V` super constructor
/// that every generated `$ProxyN.<init>` delegates to via `INVOKESPECIAL`.
pub(super) fn native_proxy_instance_init(
    ctx: &mut dyn NativeContext,
    args: &[Value],
) -> MethodCallResult {
    let this = match args.first() {
        Some(Value::Object(Some(p))) => *p,
        _ => {
            return Err(cratonvm_types::error::RuntimeError::NullPointerException {
                message: Some("Proxy$Instance.<init>: null receiver".to_string()),
            }
            .into());
        }
    };
    let handler = args.get(1).cloned().unwrap_or(Value::Object(None));
    let interfaces = args.get(2).cloned().unwrap_or(Value::Object(None));

    ctx.set_field(this, 0, handler);
    ctx.set_field(this, 1, interfaces);
    ctx.set_field(this, 2, Value::Int(0));

    // Keep the global "last-proxy interfaces" cache populated for legacy
    // readers (lang_class synthetic-mode `getInterfaces` fallback), mirroring
    // `native_proxy_new_instance`.
    if let Value::Object(Some(arr)) = interfaces {
        lang_class::set_proxy_last_interfaces(ctx.vm_identity(), arr);
    }

    Ok(None)
}
