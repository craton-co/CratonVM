// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{zgc_crl_liveness_check_enabled, zgc_crl_walk_check_enabled};

#[test]
fn concurrent_relocation_checks_follow_their_flags() {
    cratonvm_types::flags::with_thread_overrides(
        &[
            ("CRATONVM_DBG_ZGC_CRL_WALK_CHECK", Some("1")),
            ("CRATONVM_DBG_ZGC_CRL_LIVENESS_CHECK", Some("1")),
        ],
        || {
            assert!(zgc_crl_walk_check_enabled());
            assert!(zgc_crl_liveness_check_enabled());
        },
    );
}
