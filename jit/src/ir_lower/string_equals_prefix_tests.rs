use super::*;
use crate::ir::IrBuilder;
use crate::{
    ir_splice_nested_case_prefix_stays_call, ir_string_prefix_site_stays_a_call,
    ir_string_search_prefix_kind, IrStringSearchKind as K,
};
use cratonvm_types::flags::with_thread_overrides;

#[test]
fn string_latin1_equals_prefix_kind_facts() {
    let k = with_thread_overrides(&[], || {
        ir_string_search_prefix_kind("java/lang/StringLatin1", "equals", "([B[B)Z")
    });
    assert_eq!(k, Some(K::Latin1Equals));

    assert_eq!(K::Latin1Equals.num_params(), 1);
    for invoke_kind in 0..=5u8 {
        assert_eq!(
            K::Latin1Equals.admits_invoke_kind(invoke_kind),
            invoke_kind == 3,
            "invoke_kind={invoke_kind}"
        );
    }
    for opcode in [0xb6u8, 0xb7, 0xb8, 0xb9] {
        assert_eq!(
            K::Latin1Equals.admits_opcode(opcode),
            opcode == 0xb8,
            "opcode={opcode:#x}"
        );
    }
    assert!(
        ir_string_prefix_site_stays_a_call(K::Latin1Equals),
        "spliced StringLatin1.equals must stay a call so its inline prefix fires"
    );
    assert!(ir_splice_nested_case_prefix_stays_call(
        "java/lang/StringLatin1",
        "equals",
        "([B[B)Z",
        3,
    ));
}

#[test]
fn string_latin1_equals_prefix_executes_inline_and_declines_null_or_wrong_kind() {
    crate::x64::set_moving_young_override(Some(false));
    if crate::x64::narrow_oops_block_inline_fields() {
        return;
    }
    const MARKER: i32 = 0x5EED_1234;
    extern "C" fn dispatch(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        i64::from(MARKER)
    }
    extern "C" fn guard_ok(_vm: i64, _ctor_receiver: i64) -> i64 {
        0
    }
    let tagged = |desc: &str, elems: &[i64]| -> Vec<u8> {
        let mut v = crate::tests::synthetic_array(1, elems);
        v[cratonvm_types::KIND_TAGS_BYTE_OFFSET] =
            cratonvm_types::primitive_array_kind_tags_byte(desc).expect("primitive");
        v
    };

    // static boolean eq(byte[] a, byte[] b) { return StringLatin1.equals(a, b); }
    let code = [0x2a, 0x2b, 0xb8, 0x00, 0x02, 0xac];
    let info: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/StringLatin1",
        method_name: "equals",
        descriptor: "([B[B)Z",
        num_jit_args: 2,
        return_type: b'Z',
        invoke_kind: 3,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));

    let mut builder = IrBuilder::new(2, 2);
    builder.set_param_types(&[IrType::Ref, IrType::Ref]);
    let mut invoke_info = HashMap::new();
    invoke_info.insert(2usize, (info as *const JitInvokeInfo as usize, 2usize, b'Z'));
    builder.set_invoke_info(invoke_info);
    let graph = builder.build(&code, code.len()).expect("IR build");
    let schedule = crate::ir_schedule::schedule(&graph);
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.invoke_dispatch = dispatch as *const () as usize;
    helpers.self_call_stack_guard = guard_ok as *const () as usize;
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    let cm = lower_inner_with_array_list(
        &crate::DirectHelperTable::EMPTY,
        &graph,
        &schedule,
        2,
        2,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("StringLatin1.equals lowers");

    let run = |a: i64, b: i64| -> i32 {
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        unsafe { cm.try_call_with_context(0, &[a, b]).expect("call") as i32 }
    };
    let ptr = |v: &Vec<u8>| v.as_ptr() as i64;
    let elems = |n: usize| -> Vec<i64> { (0..n).map(|k| ((k * 37) ^ 0x5A) as i64).collect() };

    for n in [0usize, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 31, 32, 33, 64] {
        let xs = elems(n);
        let a = tagged("[B", &xs);
        let b = tagged("[B", &xs);
        assert_eq!(run(ptr(&a), ptr(&b)), 1, "n={n} equal");
        assert_eq!(run(ptr(&a), ptr(&a)), 1, "n={n} same ref");
        for k in [0, n / 2, n.saturating_sub(1)] {
            if n == 0 {
                break;
            }
            let mut ys = xs.clone();
            ys[k] ^= 0x80;
            let c = tagged("[B", &ys);
            assert_eq!(run(ptr(&a), ptr(&c)), 0, "n={n} differ at {k}");
        }
        let longer = tagged("[B", &elems(n + 1));
        assert_eq!(run(ptr(&a), ptr(&longer)), 0, "n={n} unequal len");
        // Null arguments must decline to dispatch (Java NPE semantics), including (null, null).
        assert_eq!(run(ptr(&a), 0), MARKER, "n={n} null second");
        assert_eq!(run(0, ptr(&a)), MARKER, "n={n} null first");
        let wrong = tagged("[Z", &xs);
        assert_eq!(run(ptr(&a), ptr(&wrong)), MARKER, "n={n} wrong kind");
    }
    assert_eq!(run(0, 0), MARKER, "two nulls must decline for NPE");
}
