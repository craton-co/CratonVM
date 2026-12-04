use super::*;

fn task(name: &str, tier: CompilationTier, osr_bci: Option<u32>) -> CompilationTask {
    CompilationTask {
        method_key: MethodKey::new("craton/test/Conf21Subject", name, "()V"),
        target_tier: tier,
        priority: CompilationPriority::Normal,
        enqueue_time_ms: 0,
        osr_bci,
    }
}

#[test]
fn the_sink_sees_each_admission_and_marks_the_optimizing_ones() {
    let mgr = TieredCompilationManager::new(CompilationPolicy::default());
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = Arc::clone(&seen);
    assert!(mgr.set_compile_admission_sink(Box::new(move |key: &MethodKey, optimizing| {
        sink_seen.lock().push((key.method_name.to_string(), optimizing));
    })));
    // A second installation is refused; the first stays.
    assert!(!mgr.set_compile_admission_sink(Box::new(|_: &MethodKey, _| {})));
    assert!(mgr.enqueue_compilation(task("single", CompilationTier::C1, None)));
    assert!(mgr.enqueue_compilation(task("optimizing", CompilationTier::C2, None)));
    assert!(mgr.enqueue_compilation(task("loop", CompilationTier::C1, Some(7))));
    // A refused duplicate is not an admission.
    assert!(!mgr.enqueue_compilation(task("optimizing", CompilationTier::C2, None)));
    assert_eq!(
        *seen.lock(),
        vec![
            ("single".to_string(), false),
            ("optimizing".to_string(), true),
            ("loop".to_string(), true),
        ]
    );
}

#[test]
fn default_policy_arms_drain_c2_bar_only_when_c2_threshold_is_20k() {
    let default_mgr = TieredCompilationManager::with_default_policy();
    assert_eq!(
        default_mgr.c2_drain_trip_bar(),
        TIER4_I_PLUS_B_COMPILE_THRESHOLD
    );

    let custom_mgr = TieredCompilationManager::new(CompilationPolicy {
        c2_threshold: 80_000,
        c2_min_invocations: 80_000,
        ..CompilationPolicy::default()
    });
    assert_eq!(custom_mgr.c2_drain_trip_bar(), 80_000);

    let policy = CompilationPolicy {
        c2_threshold: 20_000,
        ..CompilationPolicy::default()
    };
    let mgr = TieredCompilationManager::new(policy);
    assert_eq!(mgr.c2_drain_trip_bar(), OUTSIDE_C1_DRAIN_C2_BAR);

    let key = MethodKey::new("craton/test/OpCostRun", "run", "(Ljava/lang/String;I)J");
    let c1_threshold = mgr.policy().c1_threshold;
    let mut rec = None;
    for _ in 0..c1_threshold {
        rec = mgr.on_method_invocation(&key);
    }
    assert_eq!(rec, Some(CompilationTier::C1));
    let _c1_task = mgr.next_fresh_task().expect("C1 task");
    mgr.compilation_complete(&key, CompilationTier::C1, 1);
    assert_eq!(mgr.current_tier(&key), CompilationTier::C1);

    let verdict = mgr.on_observed_invocations(&key, OUTSIDE_C1_DRAIN_C2_BAR);
    assert_eq!(verdict.recommended, Some(CompilationTier::C2));
    let c2_task = mgr.next_fresh_task().expect("drain C2 task");
    assert_eq!(c2_task.method_key, key);
    assert_eq!(c2_task.target_tier, CompilationTier::C2);
    assert_eq!(
        c2_task.priority,
        CompilationPriority::Normal,
        "proven-hot drain promotions queue ahead of speculative Low C1->C2 upgrades"
    );
}

#[test]
fn optimizing_osr_publication_queues_c2_and_skips_c1_from_interpreter() {
    let mgr = TieredCompilationManager::with_default_policy();
    let key = MethodKey::new("craton/test/OpCostSpin", "spin", "(Ljava/lang/String;J)J");
    assert!(!mgr.optimizing_osr_published(&key));
    let osr = mgr.request_osr(&key, 8).expect("OSR task");
    assert_eq!(osr.target_tier, CompilationTier::C2);
    assert!(
        mgr.optimizing_osr_published(&key),
        "in-flight optimizing OSR must already steer concurrent C1 entry tasks to C2"
    );
    let popped = mgr.next_fresh_task().expect("pop OSR task");
    assert!(popped.osr_bci.is_some());

    mgr.core
        .complete_task(&key, CompilationTier::C2, 1, true, true, false);
    assert_eq!(mgr.current_tier(&key), CompilationTier::Interpreter);
    assert!(mgr.optimizing_osr_published(&key));
}

#[test]
fn default_policy_promotes_genuinely_hot_drained_bodies_at_tier4_threshold() {
    let mgr = TieredCompilationManager::with_default_policy();
    let c1_key = MethodKey::new("craton/test/CodeWriter", "emit", "(I)V");
    for _ in 0..mgr.policy().c1_threshold {
        let _ = mgr.on_method_invocation(&c1_key);
    }
    let _ = mgr.next_fresh_task().expect("C1 task");
    mgr.compilation_complete(&c1_key, CompilationTier::C1, 1);

    // Lukewarm (2,000 calls) stays at C1 under default 1M policy.
    assert_eq!(
        mgr.on_observed_invocations(&c1_key, OUTSIDE_C1_DRAIN_C2_BAR)
            .recommended,
        None
    );
    // Genuinely hot (15,000 calls) promotes to C2 at Normal priority.
    assert_eq!(
        mgr.on_observed_invocations(&c1_key, TIER4_I_PLUS_B_COMPILE_THRESHOLD)
            .recommended,
        Some(CompilationTier::C2)
    );
    let task = mgr.next_fresh_task().expect("hot C1 -> C2 task");
    assert_eq!(task.priority, CompilationPriority::Normal);

    // Unrecorded drained baseline body (`current_tier == Interpreter`) also promotes at 15,000.
    let unrec_key = MethodKey::new("craton/test/Tokenizer", "readToken", "()I");
    assert_eq!(
        mgr.on_observed_invocations(&unrec_key, OUTSIDE_C1_DRAIN_C2_BAR)
            .recommended,
        None
    );
    assert_eq!(
        mgr.on_observed_invocations(&unrec_key, TIER4_I_PLUS_B_COMPILE_THRESHOLD)
            .recommended,
        Some(CompilationTier::C2)
    );

    // `--compatible` policy (`c2_threshold = 50_000`, `c2_min_invocations = 5_000`)
    // also promotes hot drained C1 bodies at 15,000.
    let compat_mgr = TieredCompilationManager::new(CompilationPolicy {
        c2_threshold: 50_000,
        c2_min_invocations: 5_000,
        ..CompilationPolicy::default()
    });
    assert_eq!(
        compat_mgr.c2_drain_trip_bar(),
        TIER4_I_PLUS_B_COMPILE_THRESHOLD
    );
    let compat_key = MethodKey::new("craton/test/CompatHot", "step", "(I)I");
    for _ in 0..compat_mgr.policy().c1_threshold {
        let _ = compat_mgr.on_method_invocation(&compat_key);
    }
    let _ = compat_mgr.next_fresh_task().expect("compat C1 task");
    compat_mgr.compilation_complete(&compat_key, CompilationTier::C1, 1);
    assert_eq!(
        compat_mgr
            .on_observed_invocations(&compat_key, OUTSIDE_C1_DRAIN_C2_BAR)
            .recommended,
        None
    );
    assert_eq!(
        compat_mgr
            .on_observed_invocations(&compat_key, TIER4_I_PLUS_B_COMPILE_THRESHOLD)
            .recommended,
        Some(CompilationTier::C2)
    );

    // `SharedVm`'s 25,000 C2 policy (`c2_threshold = 25_000`, `c2_min_invocations = 2_500`)
    // also promotes hot drained C1 and unrecorded bodies at 15,000.
    let vm_mgr = TieredCompilationManager::new(CompilationPolicy {
        c1_threshold: 32,
        c2_threshold: 25_000,
        c2_min_invocations: 2_500,
        ..CompilationPolicy::default()
    });
    let vm_unrec = MethodKey::new("java/util/LinkedHashMap", "put", "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;");
    assert_eq!(
        vm_mgr
            .on_observed_invocations(&vm_unrec, TIER4_I_PLUS_B_COMPILE_THRESHOLD)
            .recommended,
        Some(CompilationTier::C2)
    );
}

