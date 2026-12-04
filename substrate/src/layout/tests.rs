// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn every_primitive_array_type_has_its_own_id_and_width() {
    let ids: Vec<u32> = (4..=11).map(|t| primitive_array_id(t).unwrap()).collect();
    assert_eq!(ids, (3..=10).collect::<Vec<_>>());
    assert_eq!(primitive_array_id(3), None);
    // boolean, char, float, double, byte, short, int, long
    let shifts: Vec<u32> = ids.iter().map(|&i| array_shift(i).unwrap()).collect();
    assert_eq!(shifts, [0, 1, 2, 3, 0, 1, 2, 3]);
    assert_eq!(
        array_element_name(primitive_array_id(10).unwrap()),
        Some("int")
    );
    assert_eq!(array_element_name(REF_ARRAY_ID), Some("object array"));
    assert_eq!(array_shift(STRING_ID), None);
    assert_eq!(array_shift(FIRST_CLASS_ID), None);
}

/// A string laid out in 8-aligned words: `[byte[]][String]`, with the
/// value pointer patched to the array's address.
fn build(text: &str) -> (Vec<u64>, usize) {
    let (coder, value) = string_value(text.as_bytes());
    let arr = byte_array_object(&value);
    let mut words: Vec<u64> = vec![0; (arr.len() + STRING_BYTES) / 8];
    let base = words.as_mut_ptr() as *mut u8;
    // SAFETY: `words` holds both objects.
    unsafe {
        std::ptr::copy_nonoverlapping(arr.as_ptr(), base, arr.len());
        let s = string_object(base as u64, coder);
        std::ptr::copy_nonoverlapping(s.as_ptr(), base.add(arr.len()), STRING_BYTES);
    }
    (words, arr.len() / 8)
}

fn text_of((words, arr_words): &(Vec<u64>, usize)) -> Vec<u8> {
    // SAFETY: `build` laid out a well-formed string after the array.
    unsafe { string_bytes(words.as_ptr().add(*arr_words) as *const u8) }.into_owned()
}

#[test]
fn latin1_strings_round_trip() {
    let (coder, value) = string_value("héllo".as_bytes());
    assert_eq!((coder, value.as_slice()), (LATIN1, &b"h\xe9llo"[..]));
    let built = build("héllo");
    assert_eq!(text_of(&built), "héllo".as_bytes());
    assert_eq!(built.0[built.1] as u32, STRING_ID);
    assert_eq!(built.0[0] as u32, BYTE_ARRAY_ID);
    // SAFETY: null is allowed.
    assert_eq!(&*unsafe { string_bytes(std::ptr::null()) }, b"null");
}

#[test]
fn strings_beyond_latin1_are_utf16() {
    let (coder, value) = string_value("a€".as_bytes());
    assert_eq!(
        (coder, value.as_slice()),
        (UTF16, &[0x61, 0, 0xAC, 0x20][..])
    );
    assert_eq!(text_of(&build("a€😀")), "a€😀".as_bytes());
}

#[test]
fn reference_arrays_are_object_array_plus_the_image_range() {
    assert!(is_ref_array(REF_ARRAY_ID));
    assert!(!is_ref_array(FIRST_CLASS_ID + 50));
    set_ref_array_ids(FIRST_CLASS_ID + 40, FIRST_CLASS_ID + 60);
    assert!(is_ref_array(FIRST_CLASS_ID + 50));
    assert_eq!(array_shift(FIRST_CLASS_ID + 50), Some(3));
    assert_eq!(
        array_element_name(FIRST_CLASS_ID + 59),
        Some("object array")
    );
    assert!(!is_ref_array(FIRST_CLASS_ID + 60));
    assert!(!is_ref_array(primitive_array_id(10).unwrap()));
    set_ref_array_ids(0, 0);
}
