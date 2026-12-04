// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{
    dbg_jit_code_free_enabled, jit_names_enabled, parse_jit_code_cache_cap_bytes,
    DEFAULT_JIT_CODE_CACHE_CAP_BYTES,
};

#[test]
fn jit_name_and_code_free_diagnostics_follow_their_flags() {
    cratonvm_types::flags::with_thread_overrides(
        &[
            ("CRATONVM_DBG_JIT_NAMES", Some("1")),
            ("CRATONVM_DBG_JIT_CODE_FREE", Some("1")),
        ],
        || {
            assert!(jit_names_enabled());
            assert!(dbg_jit_code_free_enabled());
        },
    );
}

#[test]
fn jit_code_cache_cap_bytes_follows_declared_flag_and_zero_disables_cap() {
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT_CODE_CACHE_MAX_MB", None)],
        || {
            assert_eq!(
                parse_jit_code_cache_cap_bytes(),
                DEFAULT_JIT_CODE_CACHE_CAP_BYTES
            );
        },
    );
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT_CODE_CACHE_MAX_MB", Some("240"))],
        || {
            assert_eq!(parse_jit_code_cache_cap_bytes(), 240 * 1024 * 1024);
        },
    );
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT_CODE_CACHE_MAX_MB", Some("0"))],
        || {
            assert_eq!(parse_jit_code_cache_cap_bytes(), usize::MAX);
        },
    );
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT", Some("code-cache-max-mb=128"))],
        || {
            assert_eq!(parse_jit_code_cache_cap_bytes(), 128 * 1024 * 1024);
        },
    );
}
