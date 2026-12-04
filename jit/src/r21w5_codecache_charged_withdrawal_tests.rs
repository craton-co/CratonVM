use super::*;

#[derive(Default)]
struct CountingSink {
    charged: parking_lot::Mutex<usize>,
}

impl JitBodyWithdrawalSink for CountingSink {
    fn bodies_withdrawn(&self, _keys: &[WithdrawnMethodKey]) {}
    fn optimizing_bodies_invalidated(&self, keys: &[WithdrawnMethodKey]) {
        *self.charged.lock() += keys.len();
    }
}

fn key(name: &str) -> WithdrawnMethodKey {
    (
        Arc::from("r21w5/Charged"),
        Arc::from(name),
        Arc::from("()V"),
        cratonvm_types::ClassId::new(0),
    )
}

#[test]
fn cc21_7_report_osr_memo_invalidated_charges_sink_and_distinguishes_unload() {
    let cache = JitCache::new();
    let sink = Arc::new(CountingSink::default());
    let weak_sink: std::sync::Weak<dyn JitBodyWithdrawalSink> =
        Arc::downgrade(&sink) as std::sync::Weak<dyn JitBodyWithdrawalSink>;
    cache.install_withdrawal_sink(weak_sink);

    cache.report_osr_memo_invalidated("r21w5/Charged", "osrLoop", "()V", cratonvm_types::ClassId::new(1));
    assert_eq!(*sink.charged.lock(), 1);

    let buf = ExecutableBuffer::new(64).expect("exec buf");
    let mut cm = CompiledMethod::new(buf);
    cm.inlined_methods = vec![(
        "r21w5/Callee".to_string(),
        "m".to_string(),
        "()V".to_string(),
    )];
    let since_unload = jit_invalidation_epoch();
    cache.log_invalidation(InvalidationRecord::UnloadedClass {
        class_id: cratonvm_types::ClassId::new(99),
        class_name: Arc::from("r21w5/Callee"),
    });
    assert_eq!(
        cache.body_dependencies_check(
            "r21w5/Charged",
            "osrLoop",
            "()V",
            cratonvm_types::ClassId::new(1),
            &cm,
            since_unload,
            true,
        ),
        Err(false),
        "unload is withdrawn but not chargeable"
    );

    let since_subtype = jit_invalidation_epoch();
    cache.log_invalidation(InvalidationRecord::NewSubtypeOf {
        class_name: Arc::from("r21w5/Callee"),
        fixed: Arc::from([]),
    });
    assert_eq!(
        cache.body_dependencies_check(
            "r21w5/Charged",
            "osrLoop",
            "()V",
            cratonvm_types::ClassId::new(1),
            &cm,
            since_subtype,
            true,
        ),
        Err(true),
        "subtype invalidation is withdrawn and chargeable"
    );
}

