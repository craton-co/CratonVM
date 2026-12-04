use super::super::*;
use std::cell::Cell;

#[test]
#[cfg(target_arch = "x86_64")]
fn deferred_splice_bind_skips_callee_compiler_when_spliced_and_binds_when_unspliced() {
    let _accept = crate::ir_evidence::AcceptAlways::on();
    crate::x64::set_moving_young_override(Some(false));

    // public static int caller() { return callee(); }
    // 0: invokestatic #2
    // 3: ireturn
    let code = Arc::from([0xb8, 0x00, 0x02, 0xac, 0x00, 0x00].as_slice());
    let cached = CachedBytecodeMethod::from_parts(cratonvm_jit_api::CachedMethodParts {
        declaring_class_id: cratonvm_types::ClassId::new(100),
        class_name: Arc::from("T"),
        method_name: Arc::from("caller"),
        method_descriptor: Arc::from("()I"),
        source_file: None,
        code,
        exception_table: Arc::from(Vec::new().as_slice()),
        max_stack: 1,
        max_locals: 0,
        num_params: 0,
        is_synchronized: false,
        is_static: true,
    });

    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.invoke_dispatch = 1;

    let cp_invoke = |cp: u16| -> Option<(String, String, String)> {
        (cp == 2).then(|| ("T".to_string(), "callee".to_string(), "()I".to_string()))
    };

    let run = |splice_ok: bool| -> (bool, u32) {
        let calls = Cell::new(0u32);
        let compiler = |cn: &str, mn: &str, desc: &str| -> Option<(usize, bool)> {
            if cn == "T" && mn == "callee" && desc == "()I" {
                calls.set(calls.get() + 1);
                return Some((0x1234_0000usize, false));
            }
            None
        };
        let inline_res = |cn: &str, mn: &str, desc: &str| -> Option<InlineSite> {
            (splice_ok && cn == "T" && mn == "callee" && desc == "()I").then(|| InlineSite {
                class_name: "T".to_string(),
                method_name: "callee".to_string(),
                descriptor: "()I".to_string(),
                callee_code: vec![0x10, 42, 0xac, 0x00, 0x00],
                callee_code_len: 3,
                callee_max_locals: 0,
                callee_num_args: 0,
                callee_is_static: true,
                return_type: b'I',
                ..Default::default()
            })
        };
        let compiled = try_compile_request(&CompileRequest {
            cp_invoke_resolver: Some(&cp_invoke),
            callee_compiler: Some(&compiler),
            ir_inline_resolver: Some(&inline_res),
            ir_emit_calls: true,
            optimize: true,
            ..CompileRequest::new(&cached, &helpers, CompileRealm::process())
        });
        (
            compiled.as_ref().is_some_and(|m| m.used_ir_backend),
            calls.get(),
        )
    };

    assert_eq!(
        run(true),
        (true, 0),
        "spliced static call must not eagerly invoke callee_compiler"
    );
    assert_eq!(
        run(false),
        (true, 1),
        "unspliced static call must resolve direct bind via callee_compiler"
    );

    crate::x64::set_moving_young_override(None);
}
