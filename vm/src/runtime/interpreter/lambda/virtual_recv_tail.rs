// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl LambdaVirtualReceiver {
}


/// The receiver class of a virtual lambda arm (see [`lambda_receiver_present`]
/// for the shared refusals): its id from the heap header, nothing else.
#[inline]
pub(super) fn lambda_virtual_receiver(shared: &SharedVm, receiver: &Value) -> LambdaVirtualReceiver {
    LambdaVirtualReceiver {
        class_id: match receiver {
            Value::Object(Some(r)) => Some(shared.mem.heap.class_id_of(*r)),
            _ => None,
        },
    }
}

pub(super) fn try_lambda_dispatch_inner(
    shared: &SharedVm,
    thread: &mut JvmThread,
    obj_ref: ObjectRef,
    obj_class_id: ClassId,
    method_name: &str,
    method_descriptor: &str,
    call_args: &[Value],
) -> Result<Option<Option<Value>>, MethodCallFailed> {
    // S-bytebuddy r4 — independent recursion guard for lambda dispatch.
    // Lambda SAM implementations can re-enter `try_lambda_dispatch` via
    // `invoke_or_native` / `invoke_shared` when the impl body itself
    // invokes another lambda (the common `stream.map(x -> ...).filter(y
    // -> ...)` shape). The aggregate EXEC_DEPTH guard catches this only
    // after the Rust stack has grown by ~10 frames per turn. A dedicated
    // counter trips much earlier with a tight cap.
    thread_local! {
        static LAMBDA_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    struct LambdaDepthGuard;
    impl Drop for LambdaDepthGuard {
        fn drop(&mut self) {
            LAMBDA_DEPTH.with(|d| {
                let v = d.get();
                d.set(v.saturating_sub(1));
            });
        }
    }
    let ldepth = LAMBDA_DEPTH.with(|d| {
        let v = d.get();
        d.set(v + 1);
        v
    });
    if ldepth > 2_000 {
        LAMBDA_DEPTH.with(|d| {
            let v = d.get();
            d.set(v.saturating_sub(1));
        });
        return Err(MethodCallFailed::InternalError(VmError::Runtime(
            RuntimeError::StackOverflowError,
        )));
    }
    let _lambda_depth_guard = LambdaDepthGuard;

    struct LambdaDispatchGuard;
    impl Drop for LambdaDispatchGuard {
        fn drop(&mut self) {
            LAMBDA_DISPATCH_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    LAMBDA_DISPATCH_DEPTH.with(|depth| depth.set(depth.get() + 1));
    let _lambda_dispatch_guard = LambdaDispatchGuard;

    // `CRATONVM_DBG=lambda-prof` — see [`lambda_prof`]. The guard measures the
    // whole call on every exit path (including the `return Ok(None)` fallthroughs
    // that hand the call back to ordinary interface dispatch), because a term
    // that only shows up on one arm would otherwise be invisible.
    let prof = lambda_prof::on();
    let prof_entry = prof.then(std::time::Instant::now);
    struct ProfTotalGuard(Option<std::time::Instant>);
    impl Drop for ProfTotalGuard {
        fn drop(&mut self) {
            let Some(t0) = self.0 else { return };
            lambda_prof::add(&lambda_prof::TOTAL_NS, t0.elapsed().as_nanos() as u64);
            let n = lambda_prof::CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n % lambda_prof::REPORT_EVERY == 0 {
                lambda_prof::report();
            }
        }
    }
    let _prof_total_guard = ProfTotalGuard(prof_entry);

    // nio21 wave 16 L2: a compiled impl of a shape `LambdaJitSite` recognizes
    // is entered here, before the call-site lookup, the descriptor walks and
    // the argument coercion below (which compute the identity for such a
    // shape). Under the dispatch guards above, so `lambda_dispatch_active` and
    // the recursion cap hold exactly as for the arms below.
    if let Some(answer) = try_lambda_site_oneshot(
        shared,
        thread,
        obj_ref,
        obj_class_id,
        method_name,
        method_descriptor,
        call_args,
    ) {
        return answer;
    }

    // Look up the lambda proxy metadata for this ClassId.
    let lookup_start = prof.then(std::time::Instant::now);
    // r9w2-vm2: `lambda_call_site_for` answers an ordinary receiver (every id
    // below `LAMBDA_PROXY_ID_BASE`) with one compare instead of an `RwLock`
    // acquisition and a hash probe; a proxy still pays the real lookup.
    let Some(call_site) = shared.classes.lambda_call_site_for(obj_class_id) else {
        return Ok(None); // Not a lambda proxy
    };
    if let Some(t) = lookup_start {
        lambda_prof::add(&lambda_prof::LOOKUP_NS, t.elapsed().as_nanos() as u64);
    }
    // Marks the end of "prep" and the start of "target" for whichever
    // MethodHandleKind arm runs below; each arm stamps it immediately before its
    // own invoke. Left `None` on the arms that are not instrumented, which then
    // report their whole cost under `other`.
    let prep_start = prof.then(std::time::Instant::now);
    if crate::runtime::env_cache::lambda_dbg() {
        eprintln!(
            "[cratonvm-dbg] lambda dispatch entry: cid={} sam={}.{} impl={}.{}{} kind={:?}",
            obj_class_id,
            call_site.functional_interface,
            method_name,
            call_site.impl_handle.class_name,
            call_site.impl_handle.member_name,
            call_site.impl_handle.descriptor,
            call_site.impl_handle.kind,
        );
    }

    // A functional interface may declare same-named default overloads of its
    // SAM. Dispatching a lambda by method name, arity, or runtime argument
    // assignability is unsound: null is assignable to both `InetAddress` and
    // `InetSocketAddress`, so the latter default could be skipped entirely.
    // The bytecode call-site descriptor is the authoritative identity. Only the
    // exact SAM descriptor, or a `FLAG_BRIDGES` bridge the spun class would
    // implement, may enter the lambda body; any other descriptor must fall
    // through to ordinary interface/default-method dispatch.
    if method_name == &*call_site.sam_method_name
        && !lambda_accepts_descriptor(
            shared,
            obj_class_id,
            &call_site,
            method_name,
            method_descriptor,
        )
    {
        return Ok(None);
    }

    // Only intercept calls to the SAM (single abstract method). Default
    // methods on the functional interface (e.g. Function.andThen,
    // Predicate.and) are dispatched directly via the native registry on
    // the functional interface class.
    if method_name != &*call_site.sam_method_name {
        // RScala.1 bridge: Scala 3 produces lambdas whose functional
        // interface is `scala/runtime/java8/JFunctionN$mcXYZ$sp`, which
        // declares the SAM as a primitive-specialized method (e.g.
        // `apply$mcII$sp(I)I`). The Scala stdlib's `Function1` has a
        // default `apply$mcII$sp(int)` that boxes + calls `apply(Object)`,
        // while `JFunction1$mcII$sp` has a default `apply(Object)` that
        // unboxes + calls `apply$mcII$sp(int)`. Without picking the
        // maximally-specific default, they ping-pong until StackOverflow.
        // Bridge here: if a non-SAM method is `apply` on a Scala
        // specialized function interface, unbox args → call SAM → box.
        if method_name == "apply"
            && call_site
                .functional_interface
                .starts_with("scala/runtime/java8/JFunction")
            && call_site.sam_method_name.starts_with("apply$mc")
        {
            // Parse the specialization tag from the SAM name, e.g.
            // "apply$mcII$sp" → ("I","I") for (I)I.
            // Format: apply$mc<RET><ARG...>$sp.
            let tag = call_site
                .sam_method_name
                .strip_prefix("apply$mc")
                .and_then(|s| s.strip_suffix("$sp"));
            if let Some(tag) = tag {
                // First char = return type, rest = arg types.
                let mut chars = tag.chars();
                let ret_ch = chars.next().unwrap_or('V');
                let arg_chars: Vec<char> = chars.collect();

                // Unbox each argument (call_args are all boxed Object).
                let mut unboxed: Vec<Value> = Vec::with_capacity(arg_chars.len());
                for (i, &ac) in arg_chars.iter().enumerate() {
                    let v = call_args.get(i).copied().unwrap_or(Value::Object(None));
                    let u = match (ac, v) {
                        ('I' | 'Z' | 'B' | 'S' | 'C', Value::Object(Some(b))) => {
                            shared.mem.heap.get_field(b, 0)
                        }
                        ('J', Value::Object(Some(b))) => shared.mem.heap.get_field(b, 0),
                        ('F', Value::Object(Some(b))) => shared.mem.heap.get_field(b, 0),
                        ('D', Value::Object(Some(b))) => shared.mem.heap.get_field(b, 0),
                        (_, other) => other,
                    };
                    unboxed.push(u);
                }

                // Reenter lambda dispatch with the SAM method name and
                // unboxed args. Note: call_args we pass are the SAM's
                // primitive args (captures are read inside).
                let sam_name = call_site.sam_method_name.clone();
                // Drop call_site borrow before recursing indirectly.
                // Recursion depth is bounded (one hop to SAM path).
                drop(call_site);
                // Reborrow fresh to avoid use-after-move.
                let lcs = {
                    let proxies = shared.classes.lambda_proxies.read();
                    proxies.get(&obj_class_id).cloned()
                };
                let lcs = match lcs {
                    Some(l) => l,
                    None => {
                        crate::runtime::diagnostics::record_swallow(
                            shared,
                            "lambda-dispatch",
                            "proxy-lost-mid-dispatch",
                            &format!("class_id={} method={}", obj_class_id, method_name),
                        );
                        return Ok(None);
                    }
                };

                // Execute the SAM path directly (mirrors the code below).
                let num_captures = lcs.capture_types.len();
                let mut full_args: Vec<Value> = Vec::with_capacity(num_captures + unboxed.len());
                for i in 0..num_captures {
                    full_args.push(shared.mem.heap.get_field(obj_ref, i));
                }
                full_args.extend(unboxed);
                let _ = sam_name; // sam path uses lcs.impl_handle

                // Dispatch to the implementation handle.
                let result_val = match lcs.impl_handle.kind {
                    MethodHandleKind::InvokeStatic => {
                        if let Some(impl_cid) = lambda_impl_dispatch_override(shared, &lcs) {
                            // Initializes the declaring class, as the by-name
                            // arm below does (JVMS §5.5; wave 15).
                            crate::vm::invoke_static_on_class_no_retarget(
                                shared,
                                thread,
                                impl_cid,
                                &lcs.impl_handle.class_name,
                                &lcs.impl_handle.member_name,
                                &lcs.impl_handle.descriptor,
                                &full_args,
                            )?
                        } else {
                            // REF_invokeStatic initializes the DECLARING class
                            // only (JVMS §5.5; wave 14).
                            crate::vm::invoke_static_shared(
                                shared,
                                thread,
                                &lcs.impl_handle.class_name,
                                &lcs.impl_handle.member_name,
                                &lcs.impl_handle.descriptor,
                                &full_args,
                            )?
                        }
                    }
                    MethodHandleKind::InvokeVirtual | MethodHandleKind::InvokeInterface => {
                        // The shared receiver prologue (`lambda_receiver_present`,
                        // `lambda_virtual_receiver`). This arm's own decisions:
                        // no receiver at all is a recorded swallow handed back
                        // to ordinary dispatch (the ordinary arm below calls it
                        // an internal error), and a receiver that is itself a
                        // lambda proxy is not re-dispatched through its SAM
                        // here (the ordinary arm does that).
                        if !lambda_receiver_present(&full_args)? {
                            crate::runtime::diagnostics::record_swallow(
                                shared,
                                "lambda-dispatch",
                                "virtual-no-receiver",
                                &format!(
                                    "class={} member={}",
                                    lcs.impl_handle.class_name, lcs.impl_handle.member_name
                                ),
                            );
                            return Ok(None);
                        }
                        let receiver = lambda_virtual_receiver(shared, &full_args[0]);
                        // JIT round 20 wave 12 (lane qLam; correctness): JVMS
                        // §5.4.6 selection, as in the ordinary virtual arm below.
                        let selected = receiver
                            .class_id
                            .filter(|rcv| {
                                *rcv != ClassId::new(0)
                                    && !shared.classes.is_lambda_proxy_class(*rcv)
                            })
                            .and_then(|rcv| lambda_virtual_selection_moves_to(shared, &lcs, rcv));
                        if let Some(selected) = selected {
                            crate::vm::invoke_on_class_shared_no_retarget(
                                shared,
                                thread,
                                selected,
                                &lcs.impl_handle.member_name,
                                &lcs.impl_handle.descriptor,
                                &full_args,
                            )?
                        } else if let Some(rcv_cid) = receiver.virtual_override(shared, &|cid| {
                            shared.classes.is_lambda_proxy_class(cid)
                        }) {
                            invoke_on_class_shared(
                                shared,
                                thread,
                                rcv_cid,
                                &lcs.impl_handle.member_name,
                                &lcs.impl_handle.descriptor,
                                &full_args,
                            )?
                        } else {
                            invoke_or_native(
                                shared,
                                thread,
                                &receiver.class_name(shared, &lcs.impl_handle.class_name),
                                &lcs.impl_handle.member_name,
                                &lcs.impl_handle.descriptor,
                                &full_args,
                            )?
                        }
                    }
                    other => {
                        crate::runtime::diagnostics::record_swallow(
                            shared,
                            "lambda-dispatch",
                            "unsupported-handle-kind",
                            &format!(
                                "kind={:?} class={} member={}",
                                other, lcs.impl_handle.class_name, lcs.impl_handle.member_name
                            ),
                        );
                        return Ok(None);
                    }
                };

                // Box the primitive return to match apply(Object)Object
                // by invoking the respective `valueOf` static.
                let box_one = |shared: &SharedVm,
                               thread: &mut JvmThread,
                               cls: &str,
                               desc: &str,
                               prim: Value|
                 -> Result<Value, MethodCallFailed> {
                    let r = invoke_shared(shared, thread, cls, "valueOf", desc, &[prim])?;
                    Ok(r.unwrap_or(Value::Object(None)))
                };
                let raw = result_val.unwrap_or(Value::Object(None));
                let boxed = match (ret_ch, raw) {
                    ('V', _) => Some(Value::Object(None)),
                    ('Z', Value::Int(i)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Boolean",
                        "(Z)Ljava/lang/Boolean;",
                        Value::Int(i),
                    )?),
                    ('B', Value::Int(i)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Byte",
                        "(B)Ljava/lang/Byte;",
                        Value::Int(i),
                    )?),
                    ('S', Value::Int(i)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Short",
                        "(S)Ljava/lang/Short;",
                        Value::Int(i),
                    )?),
                    ('C', Value::Int(i)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Character",
                        "(C)Ljava/lang/Character;",
                        Value::Int(i),
                    )?),
                    ('I', Value::Int(i)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Integer",
                        "(I)Ljava/lang/Integer;",
                        Value::Int(i),
                    )?),
                    ('J', Value::Long(l)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Long",
                        "(J)Ljava/lang/Long;",
                        Value::Long(l),
                    )?),
                    ('F', Value::Float(f)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Float",
                        "(F)Ljava/lang/Float;",
                        Value::Float(f),
                    )?),
                    ('D', Value::Double(d)) => Some(box_one(
                        shared,
                        thread,
                        "java/lang/Double",
                        "(D)Ljava/lang/Double;",
                        Value::Double(d),
                    )?),
                    (_, v) => Some(v),
                };
                return Ok(Some(boxed));
            }
        }

        // A native registered for a self-typed default method of the
        // functional interface: `(L<iface>;)L<iface>;` (andThen/compose/and/or)
        // or `()L<iface>;` (negate/identity).
        //
        // Probed with the CALL's OWN descriptor, and only when that descriptor
        // has one of those two shapes. This used to probe both shapes whatever
        // was called, so e.g. `thenComparing(Function)` on a `Comparator`
        // lambda would dispatch a native registered for the
        // `thenComparing(Comparator)` overload, handing it a `Function`. It also
        // built both probe descriptors with `format!`, plus the argument
        // vector, on every non-SAM call on every lambda -- before knowing
        // whether anything was registered at all.
        //
        // Every such default (`Function.andThen`, `Predicate.negate`,
        // `Comparator.reversed`, ...) has a real `Code` body in `java.base`, so
        // this door makes a registered native beat concrete bytecode -- the
        // force-intercept shape. It is admitted through the same §7 helper the
        // force interceptors use (`admit_forced_native`, `bytecode_available:
        // true`): `Compatible` is unchanged (a registered native still wins),
        // `--real-jdk` hands a `Bridge` back to the real default body and
        // rejects a `SyntheticStub`, and the dispatch is counted in the census.
        // It used to call the callback bare -- no policy, no census, and no
        // argument pinning for a native that re-enters Java.
        let iface = &*call_site.functional_interface;
        if is_self_typed_default_descriptor(iface, method_descriptor) {
            let callback = match super::native_override::admit_forced_native(
                shared,
                iface,
                method_name,
                method_descriptor,
            ) {
                Ok(Some(callback)) => Some(callback),
                Ok(None) => None,
                Err(violation) => {
                    return Err(MethodCallFailed::InternalError(
                        crate::error::VmError::JdkOnly(violation),
                    ));
                }
            };
            if let Some(callback) = callback {
                // Receiver prepended.
                let mut full_args = Vec::with_capacity(1 + call_args.len());
                full_args.push(Value::Object(Some(obj_ref)));
                full_args.extend_from_slice(call_args);
                let result = crate::vm::safe_native_call(shared, thread, callback, &full_args)?;
                return Ok(Some(result));
            }
        }
        // Not found in native registry — fall through to normal dispatch
        return Ok(None);
    }

    // Read captured values from the proxy object's fields.
    let num_captures = call_site.capture_types.len();
    let mut full_args: Vec<Value> = Vec::with_capacity(num_captures + call_args.len());
    for i in 0..num_captures {
        full_args.push(shared.mem.heap.get_field(obj_ref, i));
    }
    // Append the invocation arguments (passed by the caller after the receiver).
    full_args.extend_from_slice(call_args);

    // Dispatch based on the implementation method handle kind.
    //
    // The CALL's descriptor stands in for the SAM's: it IS the SAM descriptor,
    // or a recorded bridge, whose conversions to the impl types are then the
    // ones `coerce_lambda_args` / `coerce_return` perform (see
    // `lambda_accepts_descriptor`).
    let sam_desc: &str = method_descriptor;
    let impl_desc = call_site.impl_handle.descriptor.clone();
    // Only the RETURN token is read here. This used to be two
    // `split_method_descriptor` calls, i.e. a full parameter walk plus a `Vec`
    // plus a `String` per parameter of both descriptors, allocated and dropped
    // on every lambda invocation, for two `&str`s.
    let sam_ret = descriptor_return_ref(&sam_desc);
    let impl_ret = descriptor_return_ref(&impl_desc);
    match call_site.impl_handle.kind {
        MethodHandleKind::InvokeStatic => {
            // Static method: all args are parameters (no receiver).
            coerce_lambda_args_at_site(
                shared,
                thread,
                &call_site,
                sam_desc,
                &mut full_args,
                false,
                num_captures,
            )?;
            if crate::runtime::env_cache::lambda_dbg() {
                eprintln!(
                    "[cratonvm-dbg] lambda static-pre-invoke: {}.{}{} args={}",
                    call_site.impl_handle.class_name,
                    call_site.impl_handle.member_name,
                    call_site.impl_handle.descriptor,
                    full_args.len(),
                );
            }
            let target_start = prep_start.map(|t| {
                lambda_prof::add(&lambda_prof::PREP_NS, t.elapsed().as_nanos() as u64);
                std::time::Instant::now()
            });
            // gen r4w3/rooting: `lambda_impl_dispatch_override_driven` can drive
            // a user loader's `loadClass` (Java, so a moving GC) while
            // `full_args` — captures plus call args — sits in a bare Vec. Pin
            // its objects across that call and write the current addresses
            // back before any branch below consumes it; the guard's drop
            // restores the pin watermark on every exit.
            let full_args_root = InvokeArgsRootGuard::new(thread, &full_args);
            let override_cid = lambda_impl_dispatch_override_driven(shared, thread, &call_site);
            full_args_root.refresh(&mut full_args);
            drop(full_args_root);
            let result = if let Some(impl_cid) = override_cid {
                // Loader-faithful: the enclosing class was defined by a user
                // loader whose copy of the impl owner diverges from the global
                // one; dispatch on the exact loader-local class (static → no
                // receiver retarget), initializing the declaring class first
                // as the by-name arm below does (JVMS §5.5; wave 15).
                crate::vm::invoke_static_on_class_no_retarget(
                    shared,
                    thread,
                    impl_cid,
                    &call_site.impl_handle.class_name,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )?
            } else if let Some(owner) = lambda_global_impl_owner(shared, &call_site) {
                // Steady state. Reaching here at all means a previous dispatch
                // already went through `invoke_shared` below, which loaded the
                // class, ran `<clinit>`, and dispatched — so from the second call
                // on, everything `invoke_shared` does before the actual invoke is
                // re-derivation of a constant, and `lambda-prof` measured that
                // re-derivation plus the by-name method lookup at ~2.8 us of a
                // ~3.6 us dispatch.
                //
                // The cached-bytecode path is the same one the
                // Virtual/Interface arm already uses; it enters the impl body
                // with a pooled prebuilt frame and no name lookup at all. It
                // declines (`Ok(None)`) for anything it cannot serve — a native
                // shadow, a `synchronized` or abstract body, an arity mismatch, a
                // redefined class — and then the generic path below runs.
                match try_invoke_cached_lambda_impl(
                    shared,
                    thread,
                    obj_class_id,
                    owner,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )? {
                    Some(v) => v,
                    None => invoke_on_class_shared(
                        shared,
                        thread,
                        owner,
                        &call_site.impl_handle.member_name,
                        &call_site.impl_handle.descriptor,
                        &full_args,
                    )?,
                }
            } else {
                // JIT round 23 wave 5, lane L6 (`CRATONVM_LAMBDA_OWNER_MEMO_BEFORE_CALL`,
                // default ON, `=0` off; page
                // `r23-w2-lambda-recursion-overflows-at-380-levels-FIXED-20261021.md`, "rep 0"):
                // when the named class is ALREADY initialized, file the owner
                // BEFORE the call, under the yield arm's rule (an initialized
                // class proves what a return would). A recursion through the SAM
                // then finds the memo at its second level instead of after the
                // first throw unwinds the whole chain, so the deeper levels take
                // the memoised / compiled direct arm from the first run on.
                if lambda_owner_memo_before_call_enabled(shared) {
                    record_lambda_global_impl_owner_on_yield(shared, &call_site);
                }
                // REF_invokeStatic initializes the DECLARING class only
                // (JVMS §5.5): `C::m` for an `m` inherited from `P` runs
                // `P.<clinit>`, never `C.<clinit>` (wave 14).
                let r = crate::vm::invoke_static_shared(
                    shared,
                    thread,
                    &call_site.impl_handle.class_name,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                );
                // `CRATONVM_LAMBDA_OWNER_MEMO_ON_YIELD` (interpreter round i6
                // wave 125, lane L6; default ON since i7 wave 144): a park inside the impl
                // leaves through the `?` below, so a lambda that parks on
                // every call never reaches the record after it. Recorded on
                // the yield too, once the class is initialized
                // (`record_lambda_global_impl_owner_on_yield`). Off: one
                // per-VM bool load on a yield only.
                if shared.lambda_switches.owner_memo_on_yield
                    && matches!(
                        r,
                        Err(MethodCallFailed::InternalError(
                            VmError::ContinuationYield { .. }
                        ))
                    )
                {
                    record_lambda_global_impl_owner_on_yield(shared, &call_site);
                }
                // JIT round 23 wave 2, lane L3
                // (`r23-w2-lambda-recursion-overflows-at-380-levels-FIXED-20261021.md`;
                // `CRATONVM_LAMBDA_OWNER_MEMO_ON_THROW`, default ON, `=0` off):
                // an impl that left by a THROW never reached the record below,
                // so a lambda whose every call ends exceptionally -- above all
                // a recursion through the SAM that ends in StackOverflowError,
                // where no level ever returns -- never filled the memo. The
                // compiled direct arm (`lambda_jit_site`) waits on the memo
                // (`NotYet`), so every level took this by-name path: about
                // 11 KiB of Rust frames per level (dispatch helper, lambda
                // dispatch, `invoke_static_on_owner`,
                // `invoke_on_class_shared_inner`, `execute`), and compiled
                // recursion through a method ref overflowed at ~380 levels.
                // Recorded under the yield arm's rule: only once the named
                // class is fully initialized (a throw out of its own
                // `<clinit>` leaves it uninitialized and records nothing).
                if r.is_err() {
                    record_lambda_global_impl_owner_on_yield(shared, &call_site);
                }
                let r = r?;
                // Only after it succeeded: a name that failed to resolve or
                // whose `<clinit>` threw must not be remembered as an answer.
                record_lambda_global_impl_owner(shared, &call_site);
                r
            };
            if let Some(t) = target_start {
                lambda_prof::add(&lambda_prof::TARGET_NS, t.elapsed().as_nanos() as u64);
            }
            if crate::runtime::env_cache::lambda_dbg() {
                eprintln!(
                    "[cratonvm-dbg] lambda static-post-invoke: {}.{}{} result={:?}",
                    call_site.impl_handle.class_name,
                    call_site.impl_handle.member_name,
                    call_site.impl_handle.descriptor,
                    result.is_some(),
                );
            }
            Ok(Some(coerce_return(
                shared, thread, &sam_ret, &impl_ret, result,
            )?))
        }
        MethodHandleKind::InvokeVirtual | MethodHandleKind::InvokeInterface => {
            // Virtual/interface: first arg is receiver, rest are parameters.
            // The null refusal is `lambda_receiver_present`'s, shared with
            // the Scala bridge arm above; no receiver at all is an internal
            // error here (that arm records a swallow and declines).
            if !lambda_receiver_present(&full_args)? {
                return Err(VmError::Internal {
                    message: "lambda dispatch: InvokeVirtual/InvokeInterface with no args"
                        .to_string(),
                }
                .into());
            }
            // Coerce args (keep receiver at [0] unchanged for virtual dispatch).
            coerce_lambda_args_at_site(
                shared,
                thread,
                &call_site,
                sam_desc,
                &mut full_args,
                true,
                num_captures,
            )?;
            let private_impl_class = lambda_private_impl_dispatch_class(shared, &call_site);
            // Round 7 — if the receiver is itself a lambda proxy whose SAM
            // matches the impl_handle's member name, recurse through
            // try_lambda_dispatch directly. Without this, downstream
            // `invoke_or_native` falls back to the cp interface name (because
            // class_manager.get_class fails on lambda-proxy class_ids), then
            // resolves the abstract interface declaration with no Code attribute
            // and surfaces an AbstractMethodError. Concrete tripwire: Spring
            // Boot's `CacheOverrides.close()` does
            // `forEach(CacheOverride::close)` and the iterated items are
            // themselves NOOP `CacheOverride` lambdas declared as static
            // fields on `SoftReferenceConfigurationPropertyCache` — every
            // item is a lambda proxy, never a concrete CacheOverride.
            // nio21 w15 L5: the answer is kept for the two later receiver
            // screens below, which asked `is_lambda_proxy_class` (an `RwLock`
            // read for every id at or above the proxy base) of the same class
            // id again. Proxy registration is never undone, so the answer
            // cannot change in between.
            let mut recv_proxy_answer: Option<(ClassId, bool)> = None;
            if let Value::Object(Some(r)) = &full_args[0] {
                let rcv_class_id = shared.mem.heap.class_id_of(*r);
                let recv_is_lambda = shared.classes.is_lambda_proxy_class(rcv_class_id);
                recv_proxy_answer = Some((rcv_class_id, recv_is_lambda));
                if recv_is_lambda {
                    let inner = try_lambda_dispatch(
                        shared,
                        thread,
                        *r,
                        rcv_class_id,
                        &call_site.impl_handle.member_name,
                        &call_site.impl_handle.descriptor,
                        &full_args[1..],
                    )?;
                    if let Some(inner_v) = inner {
                        return Ok(Some(coerce_return(
                            shared, thread, &sam_ret, &impl_ret, inner_v,
                        )?));
                    }
                }
            }
            // Resolve the actual class of the receiver for virtual dispatch:
            // its class id, its interned name (the class's own `Arc<str>`, not
            // a `String` copy: this allocated a heap `String` on every call
            // through a virtual method reference such as `map(String::trim)`)
            // and the loader-faithful override (`lambda_virtual_receiver`).
            let recv_is_proxy = |cid: ClassId| match recv_proxy_answer {
                Some((known, answer)) if known == cid => answer,
                _ => shared.classes.is_lambda_proxy_class(cid),
            };
            let receiver = lambda_virtual_receiver(shared, &full_args[0]);
            let recv_class_id_opt = receiver.class_id;
            let receiver_class = || receiver.class_name(shared, &call_site.impl_handle.class_name);
            // Diagnostic (CRATONVM_DBG_LAMBDA): when a lambda dispatch receiver
            // resolves to an unknown/zero class (the stale-captured-reference
            // family — NoSuchMethodError like "java/lang/Object.get(I)D"),
            // dump the raw pointer, its class id, the load_and_forward result,
            // and a FRESH re-read of the proxy's capture field. Discriminates
            // "stale baked into the proxy field" (fresh re-read returns the
            // same dead pointer) from a transient Rust-local staleness.
            if crate::runtime::env_cache::lambda_dbg() {
                if let (Some(cid), Value::Object(Some(r))) = (recv_class_id_opt, &full_args[0]) {
                    if cid == ClassId::new(0) {
                        let fwd = shared.mem.heap.load_and_forward(*r);
                        let fwd_cid = shared.mem.heap.class_id_of(fwd);
                        let fresh = shared.mem.heap.get_field(obj_ref, 0);
                        let (fresh_ptr, fresh_cid) = match fresh {
                            Value::Object(Some(f)) => {
                                (f.as_ptr() as usize, Some(shared.mem.heap.class_id_of(f)))
                            }
                            _ => (0, None),
                        };
                        eprintln!(
                            "[lambda-nsme-diag] recv={:p} cid={:?} fwd={:p} fwd_cid={:?} \
                             proxy={:p} fresh_field=0x{:x} fresh_cid={:?} impl={}.{}{}",
                            r.as_ptr(),
                            cid,
                            fwd.as_ptr(),
                            fwd_cid,
                            obj_ref.as_ptr(),
                            fresh_ptr,
                            fresh_cid,
                            call_site.impl_handle.class_name,
                            call_site.impl_handle.member_name,
                            call_site.impl_handle.descriptor,
                        );
                    }
                }
            }
            // A private instance lambda body is encoded by javac as an
            // InvokeVirtual handle, but it retains invokespecial semantics:
            // resolve it on the handle's declaring class, not by walking the
            // captured receiver's hierarchy. Synthetic lambda names are not
            // unique across a hierarchy (for example both Spring Data's
            // AnnotationBasedPersistentProperty and AbstractPersistentProperty
            // have lambda$new$2), so receiver-based lookup can execute a
            // different private body with the same name and descriptor.
            //
            // `private_impl_class` (computed above) IS that owner. This used to
            // be followed by a second derivation, `private_impl_owner`: the
            // same owner expression (`lambda_impl_dispatch_override`, else the
            // by-name loaded id), then the owner's OWN `find_method` tested for
            // `PRIVATE`. It could never add an answer: a private method is
            // never abstract (JVMS §4.6), so when the owner declares it,
            // `find_method_recursive` returns the owner's own declaration
            // first and `private_impl_class` is already `Some(owner)`. It cost
            // two `class_manager` read acquisitions, a by-name class hash and a
            // method walk on every virtual-arm lambda call (lambda dispatch
            // plan, stage 2).
            // JIT round 20 wave 12 (lane qLam;
            // `jr20-lambda-virtual-arm-selects-by-name-not-by-override-20261012`,
            // correctness, unconditional): every branch below selects the body
            // by NAME on the receiver's chain (`find_method_recursive`), which
            // takes a non-overriding method -- a package-private one of another
            // runtime package, a private one -- for the override. Where JVMS
            // §5.4.6 selects another declaration, that class's own method is
            // bound exactly as a private impl's owner is (no retarget).
            let exact_impl_owner = private_impl_class.or_else(|| {
                recv_class_id_opt
                    .filter(|rcv| *rcv != ClassId::new(0) && !recv_is_proxy(*rcv))
                    .and_then(|rcv| lambda_virtual_selection_moves_to(shared, &call_site, rcv))
            });
            // THE RECEIVER-KEYED NATIVE. An ordinary `it.remove()` is an
            // `invokeinterface`, and `dispatch_virtual.rs` probes the registry
            // with the RECEIVER's runtime class. A bound method reference
            // `it::remove` arrives HERE, where every remaining branch resolves
            // the method first and so probes with the class that DECLARES it.
            // For this VM's collection iterators those are different names:
            // the native is registered on `java/util/HashMap$KeyIterator`
            // (`MAP_KEY_ITR_CARRIERS`), which does not declare `remove()` --
            // `java/util/HashMap$HashIterator` does. Resolution walked past the
            // registration and ran the real body against an instance this VM
            // minted, which raised `IllegalStateException` off a `lastReturned`
            // field nothing had written.
            //
            // MEASURED (`probes/MethodRefDoorProbe`, HotSpot 25.0.4+7,
            // IDENTICAL in both modes): `it::remove` threw ISE for `HashSet`,
            // `HashMap.keySet()` and `Properties.keySet()` where the direct
            // `it.remove()` worked. `ArrayList` and `Hashtable` passed for
            // opposite reasons, which is what makes the pair a discriminator
            // rather than a guess -- `ArrayList$Itr` DECLARES its own
            // `remove()`, so the two class names coincide, and `Hashtable`'s
            // view iterator is java.base's own `Hashtable$Enumerator` with no
            // native in front of it at all.
            //
            // SCOPED to the case where the receiver's exact class does NOT
            // declare the method. When it does declare one, the native and the
            // body are both on the same class, resolution lands on the name the
            // registration is keyed to, and the existing native-precedence
            // rules downstream already decide between them -- this must not
            // pre-empt that decision. What is left is exactly the case where
            // the registration is the only thing registered for the receiver's
            // own class and nothing downstream will ever look at it.
            //
            // The receiver's class inherits a concrete body for this method, so
            // a native here beats bytecode: admitted through the §7
            // force-intercept helper like every other such door (`Compatible`
            // unchanged; `--real-jdk` hands a `Bridge` to the inherited body and
            // rejects a `SyntheticStub`; the dispatch is counted). It was a
            // bare `find`.
            //
            // The "does the receiver's class declare it, and which registry
            // id" half is memoised (`lambda_receiver_native_id`, dispatch plan
            // stage 3); the admission still runs on every call.
            let receiver_native_id = if exact_impl_owner.is_none() {
                recv_class_id_opt
                    .filter(|rcv| *rcv != ClassId::new(0))
                    .and_then(|rcv| {
                        lambda_receiver_native_id(
                            shared,
                            call_site.proxy_class_id,
                            rcv,
                            &receiver_class,
                            &call_site.impl_handle.member_name,
                            &call_site.impl_handle.descriptor,
                        )
                    })
            } else {
                None
            };
            let receiver_native = match receiver_native_id {
                Some(id) => match super::native_override::admit_forced_native_id(
                    shared,
                    id,
                    &receiver_class(),
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                ) {
                    Ok(callback) => callback,
                    Err(violation) => {
                        return Err(MethodCallFailed::InternalError(VmError::JdkOnly(violation)));
                    }
                },
                None => None,
            };
            // W3A: an exactly-bound owner (a private `lambda$..` body, the
            // javac shape of every capturing lambda) takes the cached template
            // too, keyed by the owner: the walk from the owner lands on its own
            // declaration, as `invoke_on_class_shared_no_retarget` binds it, and
            // the builder declines every shape that call must keep (native
            // shadow, synchronized, abstract). It used to enter the by-name door
            // (`invoke_on_class_shared_inner`) on every call.
            let cached_result = if receiver_native.is_none() {
                exact_impl_owner
                    .or_else(|| recv_class_id_opt.filter(|rcv| *rcv != ClassId::new(0)))
                    .map(|rcv| {
                        try_invoke_cached_lambda_impl(
                            shared,
                            thread,
                            obj_class_id,
                            rcv,
                            &call_site.impl_handle.member_name,
                            &call_site.impl_handle.descriptor,
                            &full_args,
                        )
                    })
                    .transpose()?
                    .flatten()
            } else {
                None
            };
            // gen r4w3/rooting: the NoSuchMethodError retry below re-sends
            // `full_args` after a first dispatch attempt that can already have
            // run Java (class loading / `<clinit>`) and so moved its objects.
            // Pin them across that attempt and refresh before the retry; the
            // guard is dropped (watermark restored) right after the retry.
            let full_args_root = InvokeArgsRootGuard::new(thread, &full_args);
            let result = if let Some(callback) = receiver_native {
                // `safe_native_call` rather than a bare `callback(..)`: it is
                // what every other door uses, and it owns the argument pinning
                // a native that re-enters Java needs.
                crate::vm::safe_native_call(shared, thread, callback, &full_args)
            } else if let Some(result) = cached_result {
                Ok(result)
            } else if let Some(owner_id) = exact_impl_owner {
                crate::vm::invoke_on_class_shared_no_retarget(
                    shared,
                    thread,
                    owner_id,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )
            } else if let Some(rcv_cid) = receiver.virtual_override(shared, &recv_is_proxy) {
                invoke_on_class_shared(
                    shared,
                    thread,
                    rcv_cid,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )
            } else if let Some(rcv_cid) = recv_class_id_opt.filter(|rcv| {
                *rcv != ClassId::new(0)
                    && !recv_is_proxy(*rcv)
                    && shared
                        .classes
                        .class_manager
                        .read()
                        .get_class(*rcv)
                        .is_some()
            }) {
                // The captured receiver is already a loaded, concrete object.
                // Dispatch by its ClassId instead of converting it back to a class
                // name and re-entering invoke_shared's class-loader path for every
                // SAM call. invoke_on_class_shared keeps the normal native
                // precedence, virtual retargeting, monitor, and exception rules.
                invoke_on_class_shared(
                    shared,
                    thread,
                    rcv_cid,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )
            } else {
                invoke_or_native(
                    shared,
                    thread,
                    &receiver_class(),
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )
            };
            // If receiver's class didn't have the SAM method, fall back to the
            // class specified in the lambda call site. Handles objects with
            // generic ClassId (stub/Object) targeting a specific class.
            //
            // HIB-CV-31 FIX: the retry must fire ONLY when the SAM itself failed
            // to resolve on the receiver — i.e. the `NoSuchMethodError` names
            // exactly `(receiver_class, member_name)`. The old guard fired for
            // ANY `NoSuchMethodError`, including one raised deep INSIDE a
            // successfully-dispatched `onFlush` body (e.g. H2's `IOUtils.readFully`
            // calling `in.read()` on a corrupted `InputStream` reference →
            // `java/lang/Object.read()I` NSME). Because `receiver_class`
            // (`DefaultFlushEventListener`) != `impl_handle.class_name`
            // (the abstract `FlushEventListener`), the old guard re-dispatched
            // `onFlush` onto the abstract interface — which has no Code attribute
            // — fabricating a misleading `AbstractMethodError` that both masked
            // the real in-body error and reported a phantom dispatch failure.
            // Constraining the NSME to the SAM's own (class, method) makes the
            // retry serve only its intended case (generic-ClassId receiver) and
            // lets genuine in-body linkage errors propagate unchanged.
            let result = match &result {
                Err(MethodCallFailed::InternalError(VmError::Linkage(
                    LinkageError::NoSuchMethodError {
                        class_name: nsme_class,
                        method_name: nsme_method,
                        ..
                    },
                ))) if nsme_method.as_str() == &*call_site.impl_handle.member_name
                    && *receiver_class() != *call_site.impl_handle.class_name
                    && nsme_class.as_str() == &*receiver_class() =>
                {
                    // gen r4w3/rooting: current addresses, not the pre-attempt ones.
                    full_args_root.refresh(&mut full_args);
                    invoke_or_native(
                        shared,
                        thread,
                        &call_site.impl_handle.class_name,
                        &call_site.impl_handle.member_name,
                        &call_site.impl_handle.descriptor,
                        &full_args,
                    )
                }
                _ => result,
            };
            drop(full_args_root);
            let r = result?;
            Ok(Some(coerce_return(shared, thread, &sam_ret, &impl_ret, r)?))
        }
        MethodHandleKind::InvokeSpecial => {
            // Special: dispatch on the declaring class (no virtual lookup).
            //
            // `invokespecial` always targets an instance method (private or
            // super-call); the lambda capture list therefore begins with the
            // bound `this`, which sits at `full_args[0]` once captures are
            // prepended.  `coerce_lambda_args` must skip that slot — passing
            // `receiver_present=false` here causes the argument-to-parameter
            // index map to slide by one, leaving the last SAM-supplied arg
            // unconverted.  Concrete failure: Flink's `getRawValueFromOption`
            // lambda binds `getRawValue(String, Z)` from a
            // `BiFunction<String, Boolean, ...>`; with the off-by-one the
            // trailing `Boolean` reaches the impl's `boolean` slot still
            // boxed, and `iload_2` later raises
            // "expected int on stack, got ref(...)".
            coerce_lambda_args_at_site(
                shared,
                thread,
                &call_site,
                sam_desc,
                &mut full_args,
                true,
                num_captures,
            )?;
            // Loader-faithful owner resolution (gated): prefer the enclosing
            // loader's copy of the impl class when it diverges from the global.
            //
            // gen r4w3/rooting: owner resolution can drive a user loader's
            // `loadClass` (Java, so a moving GC); pin `full_args` across it and
            // write the current addresses back before the dispatch reads them.
            // The guard's drop restores the watermark on the `?` exit too.
            let full_args_root = InvokeArgsRootGuard::new(thread, &full_args);
            let class_id = lambda_impl_owner_class_id(shared, thread, &call_site)?;
            full_args_root.refresh(&mut full_args);
            drop(full_args_root);
            // JIT r23 w4 review (lane L2; `CRATONVM_LAMBDA_SPECIAL_FORWARDER_WMTE`):
            // HotSpot's forwarder `invokeExact`s the handle at a type naming
            // the member's declaring class, so a handle narrowed to another
            // caller throws `WrongMethodTypeException` on every call, after
            // the receiver casts above and before any null check.
            if let Some(refusal) =
                lambda_special_forwarder_type_refusal(shared, thread, &call_site, class_id)
            {
                return Err(refusal);
            }
            // A REF_invokeSpecial lambda target is statically bound to its
            // implementation owner.  In particular, an Interface.crate::runtime::m
            // method reference must reach that interface default method even
            // when the receiver overrides m.  Retargeting here can resolve a
            // same-named synthetic lambda helper on the receiver instead and
            // recurse through the default method indefinitely.
            // W3A: the cached template first (keyed by the bound class, as the
            // virtual arm's exact owner): the walk from `class_id` is the one
            // the no-retarget door makes, and the builder declines whatever
            // that door must keep (native shadow, synchronized, abstract).
            let result = match full_args.first() {
                Some(Value::Object(Some(_))) => try_invoke_cached_lambda_impl(
                    shared,
                    thread,
                    obj_class_id,
                    class_id,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )?,
                _ => None,
            };
            let result = match result {
                Some(v) => v,
                None => crate::vm::invoke_on_class_shared_no_retarget(
                    shared,
                    thread,
                    class_id,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &full_args,
                )?,
            };
            Ok(Some(coerce_return(
                shared, thread, &sam_ret, &impl_ret, result,
            )?))
        }
        MethodHandleKind::NewInvokeSpecial => {
            // Constructor reference: allocate object, call <init>, return the object.
            // Loader-faithful owner resolution (gated), same rationale as above.
            //
            // Residual 4 (2026-07-20, core-spring-boot-test-config-data-and-classpath-scan-cluster-FIXED.md):
            // this used the PASSIVE-only `lambda_impl_dispatch_override` (cache
            // read, never drives a cold miss) with a loader-blind
            // `load_class(name)` fallback — the exact InvokeStatic gap already
            // fixed by `lambda_impl_dispatch_override_driven` (see that
            // function's own doc comment), just never mirrored onto this sibling
            // MethodHandleKind. A constructor-reference lambda
            // (`SomeType::new`, e.g. Spring AOT's generated
            // `AotApplicationContextInitializer::new` factory) whose impl class
            // is the very FIRST thing touched from a fork loader's namespace hit
            // the same loader-blind fallback and minted an Application-loader
            // copy instead of the fork's own. (Independently fixed upstream on
            // origin/dev with the same shape; kept in sync here.)
            //
            // GC-safety: `full_args` is a bare `Vec<Value>` — the proxy's
            // captured fields plus the call arguments — and it is NOT a GC
            // root. Everything from here to the `<init>` dispatch can run a
            // moving young collection: owner resolution below can drive a
            // user loader's `loadClass`, `ensure_class_initialized_shared`
            // runs the class's `<clinit>`, and `gc_alloc_object` allocates. A
            // collection there relocates the captured objects and leaves every
            // entry in this vector naming the pre-move address, which is then
            // laid straight into `<init>`'s locals.
            //
            // MEASURED on BindableTests under `CRATONVM_DBG_GC_STRESS=262144`:
            // `TestMethodTestDescriptor::new`, reached as a constructor
            // reference, received `arg[4]` — the `enclosingInstanceTypes`
            // `Supplier` — at the address a collection had moved it away from
            // one cycle earlier, and every later `get()` on it dispatched
            // through an all-zero header. The `new_obj` pin below already
            // documents exactly this hazard for the receiver; the arguments
            // needed the same protection and did not have it.
            //
            // gen r4w3/rooting: the pins are taken BEFORE owner resolution
            // (which can run Java); they used to be taken after it, so they
            // captured addresses a collection there had already vacated.
            //
            // `fa_base` is the group base, so one `truncate` releases the whole
            // set — including `new_obj`'s pin — on every exit from here on.
            //
            // First the SAM-to-`<init>` conversions every other kind applies:
            // unboxing (`Function<Integer, Foo> f = Foo::new` over `Foo(int)`)
            // and the instantiated-type `checkcast`. This arm skipped them
            // until wave 17 (the native-callback copy, now deleted, did not).
            // No receiver: captures and SAM arguments are all `<init>`
            // parameters. It pins and releases its own roots.
            coerce_lambda_args_at_site(
                shared,
                thread,
                &call_site,
                sam_desc,
                &mut full_args,
                false,
                num_captures,
            )?;
            let fa_base = thread.native_pin_roots.len();
            // JIT round 23 wave 4 (lane L2): inline storage -- a constructor
            // reference rarely has more than eight arguments, and these two
            // per-call `Vec`s were heap allocations on every `Foo::new` call
            // (`RtlAllocateHeap` + `RtlFreeHeap` 15 % of the w2 sample).
            let fa_handles: smallvec::SmallVec<[Option<usize>; 8]> = full_args
                .iter()
                .map(|v| match v {
                    Value::Object(Some(o)) => {
                        let h = thread.native_pin_roots.len();
                        thread.native_pin_roots.push(*o);
                        Some(h)
                    }
                    _ => None,
                })
                .collect();
            let class_id = match lambda_impl_owner_class_id(shared, thread, &call_site) {
                Ok(cid) => cid,
                Err(e) => {
                    thread.native_pin_roots.truncate(fa_base);
                    return Err(e);
                }
            };
            // Array-constructor reference (`SomeType[]::new`, e.g. as an
            // `IntFunction<SomeType[]>` — the mechanism behind
            // `Collection.toArray(SomeType[]::new)` and any direct user code).
            // `load_class` already resolves an array-shaped impl class name
            // (e.g. "[Ljava/nio/ByteBuffer;") to its synthesized array
            // ClassId (JVMS 5.3.3 — array classes are never loaded from a
            // class file), but everything below this point assumes a
            // REGULAR object: it allocates `num_total_fields` (0 for an
            // array class) object slots and dispatches `<init>`, which does
            // not exist for arrays. That produced a zero-field object
            // wearing the array's ClassId — no length header, no element
            // storage, and the requested length (the sole `IntFunction`
            // argument) silently discarded — which a later `checkcast` to
            // the real array type then rejects
            // (`ClassCastException: ... cannot be cast to [Lyour/Type;`).
            // Detect the array case up front and dispatch to real array
            // allocation instead.
            let array_info = shared
                .classes
                .class_manager
                .read()
                .get_class(class_id)
                .and_then(|c| c.array_info.clone());
            if let Some(array_info) = array_info {
                // gen r4w3/rooting: this branch reads only the int length
                // from `full_args`, so it needs none of the argument pins.
                thread.native_pin_roots.truncate(fa_base);
                let length =
                    full_args
                        .first()
                        .and_then(Value::as_int)
                        .ok_or_else(|| VmError::Internal {
                            message: "array-constructor-reference: missing length arg".to_string(),
                        })?;
                if length < 0 {
                    return Err(RuntimeError::NegativeArraySizeException { size: length }.into());
                }
                let (element_type, component_class_id) = if array_info.array_dimension == 1 {
                    match &*array_info.leaf_component_name {
                        "boolean" => (ArrayElementType::Boolean, ClassId::new(0)),
                        "char" => (ArrayElementType::Char, ClassId::new(0)),
                        "float" => (ArrayElementType::Float, ClassId::new(0)),
                        "double" => (ArrayElementType::Double, ClassId::new(0)),
                        "byte" => (ArrayElementType::Byte, ClassId::new(0)),
                        "short" => (ArrayElementType::Short, ClassId::new(0)),
                        "int" => (ArrayElementType::Int, ClassId::new(0)),
                        "long" => (ArrayElementType::Long, ClassId::new(0)),
                        _ => (ArrayElementType::Reference, array_info.component_class_id),
                    }
                } else {
                    (ArrayElementType::Reference, array_info.component_class_id)
                };
                let arr = gc_alloc_array(
                    shared,
                    thread,
                    component_class_id,
                    element_type,
                    length as usize,
                )?;
                // gen r4w3/rooting: `maybe_gc` can collect and `arr` is only a
                // Rust local; pin it across and return the current address.
                let arr_pin = thread.native_pin_roots.len();
                thread.native_pin_roots.push(arr);
                maybe_gc(shared, thread);
                let arr = thread.native_pin_roots[arr_pin];
                thread.native_pin_roots.truncate(arr_pin);
                return Ok(Some(Some(Value::Object(Some(arr)))));
            }
            // (The argument pins `fa_base`/`fa_handles` were taken above,
            // before owner resolution — see the GC-safety note there.)
            if let Err(e) = ensure_class_initialized_shared(shared, thread, class_id) {
                thread.native_pin_roots.truncate(fa_base);
                return Err(e);
            }
            // Use `num_total_fields` (inherited + declared instance fields),
            // matching the `New` opcode. `c.fields.len()` is wrong here: it
            // counts this class's declared fields *including statics* while
            // omitting inherited instance fields, so a subclass constructor
            // reference would under-allocate and trip the GC `get_field`
            // bounds guard on any inherited-field access.
            let num_fields = shared
                .classes
                .class_manager
                .read()
                .get_class(class_id)
                .map(|c| c.num_total_fields)
                .unwrap_or(0);
            let new_obj = match gc_alloc_object(shared, thread, class_id, num_fields) {
                Ok(o) => o,
                Err(e) => {
                    thread.native_pin_roots.truncate(fa_base);
                    return Err(e);
                }
            };
            // Refresh the arguments from their pins — the read that makes the
            // pinning above worth anything.
            for (j, h) in fa_handles.iter().enumerate() {
                if let Some(h) = *h {
                    if let Some(cur) = thread.native_pin_roots.get(h).copied() {
                        full_args[j] = Value::Object(Some(cur));
                    }
                }
            }
            // Build <init> args: [new_obj, ...full_args]. The constructor body
            // can allocate and trigger a moving GC; the Java frame/locals are
            // remapped, but this Rust local `new_obj` is not. Pin the receiver
            // across `<init>` and return the forwarded object ref. (Since wave
            // 17 this is also the native-callback path: `vm_exec.rs`'s copy of
            // this arm is gone.)
            let new_obj_pin = thread.native_pin_roots.len();
            thread.native_pin_roots.push(new_obj);
            // A virtual thread whose `<init>` parks or sleeps must not unmount
            // here: `<init>` returns `void` to a remounted caller that was
            // owed the new object, which this Rust frame hands back only after
            // the call (interpreter round i1 wave 26, lane L4; the
            // `ContinuationReturnAdapter` the value-return arms apply cannot
            // carry an object into a `void` return). The continuation is
            // pinned for the call, as HotSpot pins one with a native frame on
            // it: the park blocks the carrier (`native_callee_memo::
            // pin_continuation`). One thread-kind test per constructor
            // reference on a platform thread.
            let continuation_pin = matches!(thread.kind, crate::threading::ThreadKind::Virtual)
                .then(crate::runtime::native_callee_memo::pin_continuation);
            let init_result = (|| -> Result<(), MethodCallFailed> {
                // Inline storage, as `fa_handles` above (wave 4).
                let mut init_args: smallvec::SmallVec<[Value; 8]> = smallvec::SmallVec::new();
                init_args.push(Value::Object(Some(new_obj)));
                init_args.extend(full_args.iter().cloned());
                // JIT round 23 wave 3c (L2W3B-1): the memoised `<init>`
                // (`lambda_ctor_ref_shape_enabled`); `None` -- a body it does
                // not serve -- falls through to the by-name call below.
                if lambda_ctor_ref_shape_enabled(shared)
                    && try_invoke_cached_lambda_impl(
                        shared,
                        thread,
                        obj_class_id,
                        class_id,
                        &call_site.impl_handle.member_name,
                        &call_site.impl_handle.descriptor,
                        &init_args,
                    )?
                    .is_some()
                {
                    return Ok(());
                }
                invoke_on_class_shared(
                    shared,
                    thread,
                    class_id,
                    &call_site.impl_handle.member_name,
                    &call_site.impl_handle.descriptor,
                    &init_args,
                )?;
                Ok(())
            })();
            drop(continuation_pin);
            let forwarded = thread
                .native_pin_roots
                .get(new_obj_pin)
                .copied()
                .unwrap_or(new_obj);
            // Releases `new_obj`'s pin and the argument pins together —
            // `fa_base` is below `new_obj_pin`.
            thread.native_pin_roots.truncate(fa_base);
            init_result?;
            // A `void` SAM (`Consumer<String> c = Foo::new`) discards the new
            // object: `coerce_return` answers `None` for it, as for every other
            // kind, where this arm answered the object and the invoke door
            // pushed it onto the caller's operand stack (wave 17).
            let made = Some(Value::Object(Some(forwarded)));
            Ok(Some(coerce_return(
                shared, thread, &sam_ret, &impl_ret, made,
            )?))
        }
        MethodHandleKind::GetField => {
            // Field getter: first arg is the object, return the field value.
            if full_args.is_empty() {
                return Err(VmError::Internal {
                    message: "lambda dispatch: GetField with no args".to_string(),
                }
                .into());
            }
            match &full_args[0] {
                Value::Object(Some(target_ref)) => {
                    // We need to resolve the field index. For simplicity, do a field lookup.
                    let target_class_id = shared.mem.heap.class_id_of(*target_ref);
                    let field_index = {
                        let cm = shared.classes.class_manager.read();
                        find_field_recursive(
                            target_class_id,
                            &call_site.impl_handle.member_name,
                            &cm.class_store,
                        )
                        .map(|(idx, _, _)| idx)
                        .ok_or_else(|| VmError::Internal {
                            message: format!(
                                "lambda dispatch: field {} not found",
                                call_site.impl_handle.member_name
                            ),
                        })?
                    };
                    let value = shared.mem.heap.get_field(*target_ref, field_index);
                    // zt t32 (2b): resurrection blocked until the after-release
                    // referent clear has run.
                    let value = crate::memory::ref_discovery::gate_referent_read(
                        shared,
                        *target_ref,
                        field_index,
                        value,
                        || shared.mem.heap.get_field(*target_ref, field_index),
                    );
                    // zt t3/nd (`zgc-zt1mk-referent-reads-*`, its last item): a
                    // getter impl over `Reference.referent` (slot 0) keeps the
                    // referent alive on ZGC, the rule of the Unsafe / reflective /
                    // handle reads (`slot0_read_keep_alive`). G1 and Generational:
                    // dev's referent-read keep-alive (`ref_discovery`, slot
                    // resolved).
                    if shared.mem.heap.is_zgc() {
                        if field_index == 0 {
                            // zt t23/zb7: the load barrier's mark under the color flip.
                            shared.mem.heap.referent_keep_alive(value);
                        }
                    } else {
                        crate::memory::ref_discovery::keep_alive_referent_read(
                            shared,
                            *target_ref,
                            field_index,
                            value,
                        );
                    }
                    Ok(Some(Some(value)))
                }
                _ => Err(VmError::Internal {
                    message: "lambda dispatch: GetField on null".to_string(),
                }
                .into()),
            }
        }
        MethodHandleKind::GetStatic => {
            let class_id = lambda_impl_owner_class_id(shared, thread, &call_site)?;
            ensure_class_initialized_shared(shared, thread, class_id)?;
            let field_index = {
                let cm = shared.classes.class_manager.read();
                find_field_recursive(
                    class_id,
                    &call_site.impl_handle.member_name,
                    &cm.class_store,
                )
                .map(|(idx, _, _)| idx)
                .ok_or_else(|| VmError::Internal {
                    message: format!(
                        "lambda dispatch: static field {} not found",
                        call_site.impl_handle.member_name
                    ),
                })?
            };
            let value = crate::vm::get_static_shared(shared, class_id, field_index);
            Ok(Some(Some(value)))
        }
        MethodHandleKind::PutField => {
            if full_args.len() < 2 {
                return Err(VmError::Internal {
                    message: "lambda dispatch: PutField needs object + value".to_string(),
                }
                .into());
            }
            match &full_args[0] {
                Value::Object(Some(target_ref)) => {
                    let target_class_id = shared.mem.heap.class_id_of(*target_ref);
                    let field_index = {
                        let cm = shared.classes.class_manager.read();
                        find_field_recursive(
                            target_class_id,
                            &call_site.impl_handle.member_name,
                            &cm.class_store,
                        )
                        .map(|(idx, _, _)| idx)
                        .ok_or_else(|| VmError::Internal {
                            message: format!(
                                "lambda dispatch: field {} not found",
                                call_site.impl_handle.member_name
                            ),
                        })?
                    };
                    shared
                        .mem
                        .heap
                        .set_field(*target_ref, field_index, full_args[1]);
                    Ok(Some(None))
                }
                _ => Err(VmError::Internal {
                    message: "lambda dispatch: PutField on null".to_string(),
                }
                .into()),
            }
        }
        MethodHandleKind::PutStatic => {
            if full_args.is_empty() {
                return Err(VmError::Internal {
                    message: "lambda dispatch: PutStatic needs a value".to_string(),
                }
                .into());
            }
            // gen r4w4/rooting2 (residual item 7): owner resolution can run a
            // user `loadClass` and `ensure_class_initialized_shared` runs
            // `<clinit>`, both Java, so the value about to be stored is pinned
            // across them and refreshed before the store -- the same guard the
            // invoke arms above use.
            let full_args_root = InvokeArgsRootGuard::new(thread, &full_args);
            let class_id = lambda_impl_owner_class_id(shared, thread, &call_site)?;
            ensure_class_initialized_shared(shared, thread, class_id)?;
            full_args_root.refresh(&mut full_args);
            drop(full_args_root);
            let field_index = {
                let cm = shared.classes.class_manager.read();
                find_field_recursive(
                    class_id,
                    &call_site.impl_handle.member_name,
                    &cm.class_store,
                )
                .map(|(idx, _, _)| idx)
                .ok_or_else(|| VmError::Internal {
                    message: format!(
                        "lambda dispatch: static field {} not found",
                        call_site.impl_handle.member_name
                    ),
                })?
            };
            crate::vm::set_static_shared(shared, class_id, field_index, full_args[0]);
            Ok(Some(None))
        }
    }
}
