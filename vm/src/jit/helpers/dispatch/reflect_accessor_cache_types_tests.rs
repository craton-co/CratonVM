//! Unit tests for `reflect_accessor_cache_link_target` return-type parity,
//! pre-call `Boolean` cache initialization, `Long.MIN_VALUE` sentinel disambiguation,
//! and `CRATONVM_JIT_MH_COMPILED_LINK_LINKER_BY_ID` default enablement.

use crate::jit::helpers::{
    jit_dispatch_threw, set_jit_deopt_pending, take_jit_deopt_pending, HELPERS_SRC,
};

#[test]
fn linker_by_id_flag_defaults_on_and_honours_zero_kill_switch() {
    let flags = cratonvm_types::flags::VmFlags::from_env_with_edits(&[(
        "CRATONVM_JIT_MH_COMPILED_LINK_LINKER_BY_ID",
        None,
    )]);
    assert!(flags.natives.jit_mh_compiled_link_linker_by_id);

    let killed = cratonvm_types::flags::VmFlags::from_env_with_edits(&[(
        "CRATONVM_JIT_MH_COMPILED_LINK_LINKER_BY_ID",
        Some("0"),
    )]);
    assert!(!killed.natives.jit_mh_compiled_link_linker_by_id);
}

#[test]
fn reflect_accessor_cache_link_target_admits_long_and_boolean_and_prechecks_booleans() {
    let cache_fn = HELPERS_SRC
        .split("fn reflect_accessor_cache_link_target(")
        .nth(1)
        .expect("reflect_accessor_cache_link_target");
    let cache_fn = &cache_fn[..cache_fn.find("\n}\n").expect("end")];
    assert!(
        cache_fn.contains("b'V' | b'I' | b'J' | b'Z' | b'L' | b'['"),
        "cached accessor link target must admit long and boolean returns in parity with reflect_accessor_link_target"
    );

    let redir = HELPERS_SRC
        .split("pub unsafe fn reflect_accessor_link_redirect(")
        .nth(1)
        .expect("reflect_accessor_link_redirect");
    let redir = &redir[..redir.find("\n}\n").expect("end")];
    let pre_bool = redir
        .find("entry.ret == b'Z' && !ensure_booleans_cached(vm)")
        .expect("pre-call boolean cache check");
    let direct_call = redir
        .find("mh_bind_direct_call(")
        .expect("mh_bind_direct_call");
    assert!(
        pre_bool < direct_call,
        "boolean cache initialization must happen before invoking a side-effecting target"
    );
    assert!(
        redir.contains("jit_dispatch_threw() != 0"),
        "long return must disambiguate Long.MIN_VALUE from exception/deopt sentinel via jit_dispatch_threw"
    );
}

#[test]
fn jit_dispatch_threw_distinguishes_long_min_value_from_pending_deopt() {
    let _ = take_jit_deopt_pending();
    assert_eq!(
        jit_dispatch_threw(),
        0,
        "with no signal pending, i64::MIN is a genuine Long.MIN_VALUE return"
    );
    set_jit_deopt_pending();
    assert_eq!(
        jit_dispatch_threw(),
        1,
        "with deopt pending, i64::MIN is an uncommon-trap sentinel"
    );
    assert!(take_jit_deopt_pending());
}
