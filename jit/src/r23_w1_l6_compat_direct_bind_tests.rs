use super::{direct_native_helper, direct_native_helper_for_impl};

const ENTRY: usize = 0x1234;

#[test]
fn compat_binds_only_what_the_vm_admits() {
    let refuse_all = |_: &str, _: &str, _: &str| false;
    let admit_all = |_: &str, _: &str, _: &str| true;
    assert_eq!(direct_native_helper(ENTRY, false, Some(&refuse_all), "a/B", "m", "()V"), 0);
    assert_eq!(
        direct_native_helper(ENTRY, false, Some(&admit_all), "a/B", "m", "()V"),
        ENTRY
    );
    // No admission closure (hand-built request): the old unconditional bind.
    assert_eq!(direct_native_helper(ENTRY, false, None, "a/B", "m", "()V"), ENTRY);
    // An unwired cell stays unwired without asking.
    let panics = |_: &str, _: &str, _: &str| -> bool { panic!("not asked for a zero cell") };
    assert_eq!(direct_native_helper(0, false, Some(&panics), "a/B", "m", "()V"), 0);
}

#[test]
fn compat_for_impl_asks_the_implementing_row() {
    let asked = std::cell::RefCell::new(Vec::<String>::new());
    let only_impl = |c: &str, _: &str, _: &str| {
        asked.borrow_mut().push(c.to_string());
        c == "java/util/concurrent/ConcurrentHashMap"
    };
    let entry = direct_native_helper_for_impl(
        ENTRY,
        false,
        Some(&only_impl),
        "java/util/concurrent/ConcurrentMap",
        "java/util/concurrent/ConcurrentHashMap",
        "get",
        "(Ljava/lang/Object;)Ljava/lang/Object;",
    );
    assert_eq!(entry, ENTRY);
    assert_eq!(*asked.borrow(), vec!["java/util/concurrent/ConcurrentHashMap".to_string()]);
}

#[test]
#[cfg(target_arch = "x86_64")]
fn digest_update_can_optimize_when_the_bridge_yields_to_bytecode() {
    use super::*;

    let _accept = ir_evidence::AcceptAlways::on();
    x64::set_moving_young_override(Some(false));
    // static void update(MessageDigest digest, byte b) { digest.update(b); }
    let cached = CachedBytecodeMethod::from_parts(cratonvm_jit_api::CachedMethodParts {
        declaring_class_id: cratonvm_types::ClassId::new(100),
        class_name: Arc::from("DigestCaller"),
        method_name: Arc::from("update"),
        method_descriptor: Arc::from("(Ljava/security/MessageDigest;B)V"),
        source_file: None,
        code: Arc::from([0x2a, 0x1b, 0xb6, 0x00, 0x02, 0xb1, 0x00, 0x00].as_slice()),
        exception_table: Arc::from([]),
        max_stack: 2,
        max_locals: 2,
        num_params: 2,
        is_synchronized: false,
        is_static: true,
    });
    let resolve = |index| {
        assert_eq!(index, 2);
        Some(("java/security/MessageDigest".into(), "update".into(), "(B)V".into()))
    };
    let refuse_bridge = |_: &str, _: &str, _: &str| false;
    let direct_helpers = DirectHelperTable {
        md_update_byte: ENTRY,
        ..DirectHelperTable::EMPTY
    };
    // Only addresses and flags. This test compiles the call and never executes it.
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.invoke_dispatch = 1;
    let optimized = [false, true].map(|jdk_only| {
        try_compile_request(&CompileRequest {
            cp_invoke_resolver: Some(&resolve),
            direct_bind_admission: Some(&refuse_bridge),
            direct_helpers: &direct_helpers,
            ir_emit_virtual_calls: true,
            jdk_only,
            optimize: true,
            ..CompileRequest::new(&cached, &helpers, CompileRealm::process())
        })
        .is_some_and(|method| method.used_ir_backend)
    });
    x64::set_moving_young_override(None);
    assert_eq!(optimized, [true, true]);
}
