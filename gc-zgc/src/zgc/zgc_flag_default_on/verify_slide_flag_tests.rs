// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[test]
fn verify_slide_flag_reads_its_value() {
    cratonvm_types::flags::with_thread_overrides(
        &[("CRATONVM_DBG_ZGC_VERIFY_SLIDE", Some("1"))],
        || assert!(super::zgc_verify_slide_enabled_requested()),
    );
}
