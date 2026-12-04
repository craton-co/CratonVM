// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::parse_osr_optimizing_tier_enabled;

#[test]
fn optimizing_osr_switch_defaults_on_and_honors_false_values() {
    assert!(parse_osr_optimizing_tier_enabled(None));
    assert!(parse_osr_optimizing_tier_enabled(Some("1")));
    assert!(parse_osr_optimizing_tier_enabled(Some(" true ")));
    assert!(!parse_osr_optimizing_tier_enabled(Some("0")));
    assert!(!parse_osr_optimizing_tier_enabled(Some("false")));
    assert!(!parse_osr_optimizing_tier_enabled(Some(" FALSE ")));
}
