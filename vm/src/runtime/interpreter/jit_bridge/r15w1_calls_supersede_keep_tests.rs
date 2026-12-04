use super::{
    fall_through_clears_deferred_fields, fall_through_resolves_more_calls,
    fall_through_sheds_branch_profile,
};

fn body(inlined_sites: u32, direct: usize, ir: bool) -> cratonvm_jit::CompiledMethod {
    let mut buf = cratonvm_jit::ExecutableBuffer::new(64).unwrap();
    buf.emit(&[0xC3]); // ret -- metadata-only fixture, never executed
    let mut cm = cratonvm_jit::CompiledMethod::new(buf);
    cm.inline_tally.inlined_sites = inlined_sites;
    cm._direct_callee_entries = (0..direct).map(|i| 0x1000 + i).collect();
    cm.used_ir_backend = ir;
    cm
}

/// The `R12Mega4OneSite.entStatic24` shape: a stripped baseline (no
/// splice, no bind) is replaced by a fall-through that splices or binds;
/// an equal or poorer recompile is abandoned as before, and a published
/// optimizing body is never displaced by a single-pass one.
#[test]
fn only_a_fall_through_that_resolves_more_calls_is_kept() {
    let stripped = body(0, 0, false);
    assert!(fall_through_resolves_more_calls(
        &body(1, 0, false),
        &stripped
    ));
    assert!(fall_through_resolves_more_calls(
        &body(0, 1, false),
        &stripped
    ));
    assert!(!fall_through_resolves_more_calls(
        &body(1, 2, false),
        &body(1, 2, false)
    ));
    assert!(!fall_through_resolves_more_calls(
        &body(0, 0, false),
        &body(1, 1, false)
    ));
    assert!(!fall_through_resolves_more_calls(
        &body(3, 3, false),
        &body(0, 0, true)
    ));
}

/// Outside any compile a pending verdict is stale: taken and not handed
/// back, so the compile that follows reads only its own.
#[test]
fn a_stale_verdict_is_discarded_at_a_top_level_compile() {
    assert_eq!(cratonvm_jit::jit_active_compile_depth(), 0);
    cratonvm_jit::ir_evidence::publish_verdict(false);
    drop(super::NestedVerdictHandOff::take_for_this_compile());
    assert_eq!(cratonvm_jit::ir_evidence::take_last_verdict(), None);
}

#[test]
fn only_a_fall_through_that_clears_deferred_fields_is_kept() {
    let mut deferred = body(0, 0, false);
    deferred.has_deferred_field_sites = true;
    let resolved = body(0, 0, false);
    assert!(fall_through_clears_deferred_fields(&resolved, &deferred));
    assert!(!fall_through_clears_deferred_fields(&deferred, &deferred));
    assert!(!fall_through_clears_deferred_fields(&resolved, &resolved));
    let mut ir_published = body(0, 0, true);
    ir_published.has_deferred_field_sites = true;
    assert!(!fall_through_clears_deferred_fields(&resolved, &ir_published));
}

#[test]
fn c1_dedup_does_not_skip_body_with_deferred_field_sites() {
    let clean = body(0, 0, false);
    assert_eq!(super::c1_duplicate_unbound_statics(&clean), Some(0));
    let mut deferred = body(0, 0, false);
    deferred.has_deferred_field_sites = true;
    assert_eq!(super::c1_duplicate_unbound_statics(&deferred), None);
}

#[test]
fn c1_unsound_rerun_bar_is_per_vm_and_redefine_epoch_scoped() {
    let vm_a = crate::vm::SharedVm::new(crate::config::VmConfig::default());
    let vm_b = crate::vm::SharedVm::new(crate::config::VmConfig::default());
    let cid = cratonvm_types::ClassId::new(42);
    assert!(!super::is_c1_unsound_rerun_barred(&vm_a, cid, "dfs", "()V"));
    super::note_c1_unsound_rerun_barred(&vm_a, cid, "dfs", "()V");
    assert!(super::is_c1_unsound_rerun_barred(&vm_a, cid, "dfs", "()V"));
    assert!(!super::is_c1_unsound_rerun_barred(&vm_b, cid, "dfs", "()V"));
}

#[test]
fn mic_callee_probes_route_through_manager_door_miss_policy() {
    let src = crate::jit::helpers::HELPERS_SRC.replace("\r\n", "\n");
    let start = src
        .find("\nunsafe fn jit_invoke_virtual_mic_body_inner(")
        .expect("MIC helper exists");
    let body = &src[start..];
    assert!(
        body.matches("try_jit_compile_callee_for_class_on_miss(").count() >= 2,
        "MIC callee probes must route through try_jit_compile_callee_for_class_on_miss"
    );
    assert_eq!(
        body.matches("try_jit_compile_callee_for_class(").count(),
        0,
        "no unthrottled 1st-invocation callee compile door may remain in MIC"
    );
    assert!(
        body.matches(".or_else(|| probe_selected_declaring_body(vm, info, receiver_class_id))")
            .count()
            >= 3,
        "MIC cold and warm probe arms must fall back to declaring-class body after probe"
    );
}

#[test]
fn refused_optimizing_publication_round_trips_for_baseline_free_drop() {
    let key = Some((
        "org/hibernate/internal/util/collections/CycleBreaker",
        "depthFirstSearchForCycle",
        "(Ljava/lang/Object;)Z",
    ));
    assert!(!super::take_refused_optimizing_publication(key));
    super::note_refused_optimizing_publication(
        "org/hibernate/internal/util/collections/CycleBreaker",
        "depthFirstSearchForCycle",
        "(Ljava/lang/Object;)Z",
    );
    assert!(super::take_refused_optimizing_publication(key));
    assert!(!super::take_refused_optimizing_publication(key));
}

#[test]
fn only_a_fall_through_that_sheds_branch_counters_is_kept() {
    let mut profiled = body(0, 0, false);
    profiled._jit_c1_branch_counters =
        Some(std::sync::Arc::new(cratonvm_jit::profile::BranchCounters::new(4)));
    let plain = body(0, 0, false);
    assert!(fall_through_sheds_branch_profile(&plain, &profiled));
    assert!(!fall_through_sheds_branch_profile(&profiled, &profiled));
    assert!(!fall_through_sheds_branch_profile(&plain, &plain));
    assert!(!fall_through_sheds_branch_profile(&plain, &body(0, 0, true)));
}
