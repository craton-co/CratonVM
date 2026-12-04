// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::above_chain_scan_cap_bytes_from;

#[test]
fn cap_is_positive_kib_and_rejects_overflow() {
    assert_eq!(above_chain_scan_cap_bytes_from(None), None);
    assert_eq!(above_chain_scan_cap_bytes_from(Some(" 4 ")), Some(4096));
    assert_eq!(above_chain_scan_cap_bytes_from(Some("0")), None);
    assert_eq!(above_chain_scan_cap_bytes_from(Some("nope")), None);
    assert_eq!(above_chain_scan_cap_bytes_from(Some(usize::MAX.to_string().as_str())), None);
}
