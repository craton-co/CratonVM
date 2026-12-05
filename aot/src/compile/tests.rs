// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use Kind::{Int, Long, Ref};

#[test]
fn descriptors_map_to_machine_kinds() {
    assert_eq!(parse_descriptor("()V"), Ok((vec![], None)));
    assert_eq!(
        parse_descriptor("(IJLjava/lang/String;[[DZ)J"),
        Ok((vec![Int, Long, Ref, Ref, Int], Some(Long)))
    );
    assert_eq!(
        parse_descriptor("([Ljava/lang/String;)V"),
        Ok((vec![Ref], None))
    );
    // A float travels as its bits in an int slot, a double in a long one.
    assert_eq!(parse_descriptor("(FD)F"), Ok((vec![Int, Long], Some(Int))));
    assert!(parse_descriptor("(I").is_err());
    assert!(parse_descriptor("()Q").is_err());
}

#[test]
fn locals_sit_below_the_frame_pointer() {
    assert_eq!(local_disp(0), -8);
    assert_eq!(local_disp(3), -32);
}

#[test]
fn literal_table_is_sorted_by_string_contents() {
    let mut heap = Heap::default();
    let texts: [&[u8]; 4] = [b"b", "\u{3A9}".as_bytes(), b"a", "\u{E9}".as_bytes()];
    let offsets: Vec<u64> = texts.iter().map(|t| heap.string(t).0).collect();
    heap.literal_table();
    let table = heap.literal_table.unwrap().0 as usize;
    assert_eq!(heap.ro[table..table + 8], 4u64.to_le_bytes());
    let order: Vec<&[u8]> = (0..texts.len())
        .map(|i| {
            let slot = table + 8 * (i + 1);
            let target = heap.refs.iter().find(|r| r.0 == slot).unwrap().1 .0;
            texts[offsets.iter().position(|&o| o == target).unwrap()]
        })
        .collect();
    // Latin-1 strings by their bytes, then UTF-16 ones: `cvm_rt_intern`'s order.
    assert_eq!(
        order,
        [b"a", b"b", "\u{E9}".as_bytes(), "\u{3A9}".as_bytes()]
    );
}
