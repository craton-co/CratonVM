#[allow(unused_imports)]
use super::*;

/// Promote a published baseline (`!used_ir_backend`) direct callee to `full/ir`
/// when an optimizing caller binds it and the baseline body is already C2-warm
/// (by invocation count or executed loop back-edges) and C2-eligible.
pub(in crate::runtime::interpreter::jit_bridge) fn maybe_promote_published_baseline_callee(
    shared: &SharedVm,
    declaring_class: &str,
    declaring_id: ClassId,
    callee_class: &str,
    callee_class_id: ClassId,
    callee_method: &str,
    callee_desc: &str,
    bytecode: &[u8],
    baseline: std::sync::Arc<cratonvm_jit::CompiledMethod>,
) -> std::sync::Arc<cratonvm_jit::CompiledMethod> {
    use std::sync::atomic::Ordering::Acquire;
    if baseline.is_c2_ir_body()
        || baseline.has_indy_trap
        || baseline.retired.load(Acquire)
        || baseline.superseded.load(Acquire)
    {
        return baseline;
    }
    if cratonvm_jit::jit_active_compile_depth() > MAX_EAGER_CALLEE_CHAIN_DEPTH {
        return baseline;
    }
    if cratonvm_jit::jit_active_compile_contains(declaring_class, callee_method, callee_desc) {
        return baseline;
    }
    let ir_eligible = cratonvm_jit::c2_upgrade_would_engage(
        bytecode,
        bytecode.len(),
        callee_desc,
        crate::runtime::env_cache::jit_ir_long(),
        true,
        crate::runtime::env_cache::jit_ir_call_virtual(),
    );
    if !ir_eligible {
        return baseline;
    }
    let bar = shared.jit.tiered_manager.policy().c2_min_invocations;
    let key_u128 =
        cratonvm_jit_api::invoc_key_parts(declaring_id.as_u32(), callee_method, callee_desc);
    let prof_invocs = shared.jit.profile_store.invocation_count(key_u128);
    let entry_invocs = baseline.entry_count().min(u64::from(u32::MAX)) as u32;
    let total_invocs = prof_invocs.saturating_add(entry_invocs);
    let hot_loop = baseline.entry_back_edges() >= u64::from(bar);
    let mgr_key = crate::jit::tiered::MethodKey::with_class_id(
        declaring_id,
        declaring_class,
        callee_method,
        callee_desc,
    );
    if !shared.jit.tiered_manager.baseline_callee_may_promote(&mgr_key) {
        return baseline;
    }
    let mgr_invocs = shared.jit.tiered_manager.invocation_count_of(&mgr_key);
    let promo_bar = bar.min(1_000);
    if total_invocs < promo_bar && !hot_loop && mgr_invocs < u64::from(promo_bar) {
        return baseline;
    }
    let (compile_class_id, compile_class) = eager_callee_compile_key(
        callee_class_id,
        callee_class,
        declaring_id,
        declaring_class,
    );
    if jit_verdicts(shared).ir_already_refused(
        compile_class,
        callee_method,
        callee_desc,
        compile_class_id,
    ) {
        return baseline;
    }
    if !eager_callee_chain_try_spend() {
        return baseline;
    }
    let compiled = cratonvm_jit::tiered::contain_compile_panic(|| {
        let mut cache_neg = false;
        let mut policy_declined = false;
        try_jit_compile_callee_slow(
            shared,
            Some(compile_class_id),
            compile_class,
            callee_method,
            callee_desc,
            true,
            &mut cache_neg,
            &mut policy_declined,
            false,
            false,
        )
    })
    .ok()
    .flatten();
    if let Some((upgraded, _entry, _needs_ctx)) = compiled {
        note_callee_publish_to_tiered_manager(
            shared,
            compile_class_id,
            compile_class,
            callee_method,
            callee_desc,
            &upgraded,
        );
        if upgraded.is_c2_ir_body() && !upgraded.has_indy_trap {
            return upgraded;
        }
        // IR declined or fell back to single-pass: settle the tiered state at C2
        // (matching `background_compile_task` on an abandoned supersede) so later
        // optimizing callers do not repeatedly recompile the same baseline body.
        shared
            .jit
            .tiered_manager
            .note_published_outside_manager_gated(
                &mgr_key,
                crate::jit::tiered::CompilationTier::C2,
                false,
                false,
                false,
            );
    }
    baseline
}

/// Resolve callee metadata and promote a warm baseline direct callee to `full/ir`
/// for optimizing callers.
pub(in crate::runtime::interpreter::jit_bridge) fn promote_baseline_direct_callee_bind(
    shared: &SharedVm,
    substituted: &SubstitutedOwners,
    holder: ClassId,
    callee_class: &str,
    callee_method: &str,
    callee_desc: &str,
    baseline: std::sync::Arc<cratonvm_jit::CompiledMethod>,
) -> std::sync::Arc<cratonvm_jit::CompiledMethod> {
    use std::sync::atomic::Ordering::Acquire;
    if baseline.is_c2_ir_body()
        || baseline.has_indy_trap
        || baseline.retired.load(Acquire)
        || baseline.superseded.load(Acquire)
    {
        return baseline;
    }
    let resolved = {
        let cm = shared.classes.class_manager.read();
        let Some(bind_class) = direct_bind_callee_class(
            shared,
            &cm,
            substituted,
            holder,
            callee_class,
            callee_method,
            callee_desc,
        ) else {
            return baseline;
        };
        let store = cm.class_store();
        let Some((method, declaring_id)) = crate::classloading::find_method_recursive(
            bind_class.id,
            callee_method,
            callee_desc,
            store,
        ) else {
            return baseline;
        };
        let initialized = store
            .get(declaring_id)
            .map(crate::vm::is_class_initialized_fast)
            .unwrap_or(false);
        if direct_bind_method_refusal(method, initialized).is_some() {
            return baseline;
        }
        let Some(code_attr) = method.code() else {
            return baseline;
        };
        let Some(declaring) = store.get(declaring_id) else {
            return baseline;
        };
        (
            bind_class.id,
            declaring_id,
            declaring.name.clone(),
            code_attr.code.clone(),
        )
    };
    maybe_promote_published_baseline_callee(
        shared,
        &resolved.2,
        resolved.1,
        callee_class,
        resolved.0,
        callee_method,
        callee_desc,
        &resolved.3,
        baseline,
    )
}
