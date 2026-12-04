// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn lengths_cover_fixed_switch_and_wide_forms() {
    assert_eq!(insn_len(&[0x00], 0), Ok(1));
    assert_eq!(insn_len(&[0x10, 5], 0), Ok(2));
    assert_eq!(insn_len(&[0xB8, 0, 1], 0), Ok(3));
    assert_eq!(insn_len(&[0xB9, 0, 1, 1, 0], 0), Ok(5));
    assert_eq!(insn_len(&[0xC4, 0x15, 0, 1], 0), Ok(4));
    assert_eq!(insn_len(&[0xC4, 0x84, 0, 1, 0, 1], 0), Ok(6));
    // tableswitch at bci 1: 2 pad bytes, default, lo=0, hi=1, two offsets.
    let mut t = vec![0x00, 0xAA, 0, 0];
    for w in [10i32, 0, 1, 20, 30] {
        t.extend_from_slice(&w.to_be_bytes());
    }
    assert_eq!(insn_len(&t, 1), Ok(3 + 20));
    // lookupswitch at bci 0: 3 pad bytes, default, npairs=1, one pair.
    let mut l = vec![0xAB, 0, 0, 0];
    for w in [10i32, 1, 7, 20] {
        l.extend_from_slice(&w.to_be_bytes());
    }
    assert_eq!(insn_len(&l, 0), Ok(20));
    assert!(insn_len(&[0xB8, 0], 0).is_err());
    assert!(insn_len(&[0xFE], 0).is_err());
}

#[test]
fn a_wide_prefix_widens_the_local_operand() {
    // iinc 5, 1; wide iinc 0x0102, 1000; aload_0
    let code = [0x84, 5, 1, 0xC4, 0x84, 1, 2, 3, 0xE8, 0x2A];
    assert_eq!(local_operand(&code, 0), (0x84, Some(5)));
    assert_eq!(local_operand(&code, 3), (0x84, Some(0x0102)));
    assert_eq!(local_operand(&code, 9), (0x2A, None));
}
