// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn every_native_resolves_to_its_own_row() {
    for (i, n) in NATIVES.iter().enumerate() {
        assert_eq!(native_id(n.class, n.name, n.descriptor), Some(i as u32));
        assert!(n.symbol.starts_with("cvm_"));
    }
}

#[test]
fn identity_hashes_are_stable_nonzero_and_kept_in_the_mark_word() {
    let mut a = [0u64; 2];
    let mut b = [0u64; 2];
    let pa = a.as_mut_ptr() as *mut u8;
    let pb = b.as_mut_ptr() as *mut u8;
    // SAFETY: 16-byte object headers.
    let (ha, hb, again) = unsafe {
        (
            cvm_rt_identity_hash(pa),
            cvm_rt_identity_hash(pb),
            cvm_rt_identity_hash(pa),
        )
    };
    assert!(ha > 0 && hb > 0 && ha <= i64::from(i32::MAX));
    assert_ne!(ha, hb);
    assert_eq!(ha, again);
    // Bit 0 stays clear: the collector's forwarding mark.
    assert_eq!(a[1] & 1, 0);
    // A copy (what a collection makes) answers the same hash.
    let mut c = a;
    // SAFETY: as above.
    assert_eq!(
        unsafe { cvm_rt_identity_hash(c.as_mut_ptr() as *mut u8) },
        ha
    );
}

#[test]
fn unsafe_accessors_read_and_write_array_elements_by_offset() {
    // A byte[8] in the image layout: 16-byte header, then the data.
    let mut arr = [0u64; 3];
    let o = arr.as_mut_ptr() as *mut u8;
    // SAFETY: offsets stay inside `arr`; unaligned access is allowed.
    unsafe {
        cvm_unsafe_put_byte(std::ptr::null(), o, 16, -2);
        assert_eq!(cvm_unsafe_get_byte(std::ptr::null(), o, 16), -2);
        cvm_unsafe_put_char(std::ptr::null(), o, 17, 0xFFFF);
        assert_eq!(cvm_unsafe_get_char(std::ptr::null(), o, 17), 0xFFFF);
        assert_eq!(cvm_unsafe_get_short(std::ptr::null(), o, 17), -1);
        cvm_unsafe_put_long(std::ptr::null(), o, 16, 0x0102_0304_0506_0708);
        assert_eq!(cvm_unsafe_get_int(std::ptr::null(), o, 16), 0x0506_0708);
        assert_eq!(
            cvm_unsafe_get_long(std::ptr::null(), o, 16),
            0x0102_0304_0506_0708
        );
    }
}
