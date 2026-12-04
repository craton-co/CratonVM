// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::jit_poison_free_enabled;

#[test]
fn poison_free_follows_the_declared_jit_flag() {
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_JIT_POISON_FREE", Some("1"))],
        || assert!(jit_poison_free_enabled()),
    );
}
