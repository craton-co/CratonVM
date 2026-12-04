// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use cratonvm_native_api::{NativeContext, NativeKind, NativeMethodRegistry};
use cratonvm_types::{error::MethodCallResult, Value};

// ── Round 63: WildFly `WildFlySecurityManager` <clinit> NPE ────────────
//
// `org.wildfly.security.manager._private.JDKSpecific.getCallerClass(int n)`
// is the per-JDK shim WildFly uses to find the call-site that triggered
// a permission check. WildFlySecurityManager's `<clinit>` block calls
// `getCallerClass(2)` to seed a class reference; return the @CallerSensitive
// caller class via stack-trace capture, falling back to `java.lang.Object`
// when no Java frame is available. Register `org.jboss.modules.JDKSpecific`
// with the identical signature as well.
pub(super) fn register_jdkspecific_caller_class_natives(registry: &mut NativeMethodRegistry) {
    registry.register(
        "org/wildfly/security/manager/_private/JDKSpecific",
        "getCallerClass",
        "(I)Ljava/lang/Class;",
        native_jdkspecific_get_caller_class,
        NativeKind::Bridge,
    );
    registry.register(
        "org/jboss/modules/JDKSpecific",
        "getCallerClass",
        "(I)Ljava/lang/Class;",
        native_jdkspecific_get_caller_class,
        NativeKind::Bridge,
    );
}

fn native_jdkspecific_get_caller_class(
    ctx: &mut dyn NativeContext,
    args: &[Value],
) -> MethodCallResult {
    let depth = match args.first() {
        Some(Value::Int(d)) => *d as i64,
        _ => 0,
    };
    let frames = ctx.capture_stack_trace();
    // Frames are bottom-up (main at [0], innermost top at [len-1]).
    // The native frame itself isn't recorded, so frames[len-1] is the
    // @CallerSensitive method that invoked us. WildFly's `n` counts
    // outward from that point: n=0 -> its own frame, n=1 -> its caller.
    let target = if !frames.is_empty() {
        let len = frames.len() as i64;
        let idx = (len - 1 - depth).max(0) as usize;
        frames.get(idx).cloned()
    } else {
        None
    };
    let class_name = target
        .map(|f| f.class_name.replace('.', "/"))
        .unwrap_or_else(|| "java/lang/Object".to_string());
    let cid = ctx
        .ensure_class_initialized(&class_name)
        .or_else(|_| ctx.ensure_class_initialized("java/lang/Object"))
        .unwrap_or(cratonvm_types::ClassId::new(0));
    let mirror = ctx.get_class_mirror(cid);
    Ok(Some(Value::Object(Some(mirror))))
}
