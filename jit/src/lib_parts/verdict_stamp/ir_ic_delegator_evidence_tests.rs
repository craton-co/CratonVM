// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::ir_ic_delegator_evidence;

#[test]
fn accepts_small_c1_superseded_ic_delegator_without_cost_regression() {
    // Visitor `accept` (9 bytes) and generic bridge (10 bytes) superseding C1.
    assert!(ir_ic_delegator_evidence(true, 9, 256, Some(416), 0));
    assert!(ir_ic_delegator_evidence(true, 10, 416, Some(416), -4));
    // Standalone backend compile (no prior C1 body) stays untouched.
    assert!(!ir_ic_delegator_evidence(true, 9, 256, None, 0));
    // Non-IC body, oversized body, grown frame, or positive added_ns are refused.
    assert!(!ir_ic_delegator_evidence(false, 9, 256, Some(416), 0));
    assert!(!ir_ic_delegator_evidence(true, 65, 256, Some(416), 0));
    assert!(!ir_ic_delegator_evidence(true, 9, 432, Some(416), 0));
    assert!(!ir_ic_delegator_evidence(true, 9, 256, Some(416), 1));
}
