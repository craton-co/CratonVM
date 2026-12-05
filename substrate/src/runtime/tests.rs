// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::layout::primitive_array_id;

#[test]
fn allocations_are_zeroed_aligned_and_typed() {
    let _heap = crate::gc::TEST_HEAP
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let a = new_object(40, 99);
    let b = new_object(24, 7);
    assert_eq!(a as usize % 8, 0);
    assert!(b as usize >= a as usize + 40);
    // SAFETY: 40-byte object.
    unsafe {
        assert_eq!((a as *const u32).read(), 99);
        assert!((1..40).all(|i| i < 4 || a.add(i).read() == 0));
    }
    let id = primitive_array_id(10).unwrap(); // int[]
                                              // SAFETY: non-negative count.
    let arr = unsafe { new_array(3, u64::from(id)) };
    // SAFETY: array header.
    unsafe {
        assert_eq!((arr as *const u32).read(), id);
        assert_eq!((arr.add(4) as *const u32).read(), 3);
    }
}

#[test]
fn concat_follows_the_recipe_and_java_formatting() {
    let _heap = crate::gc::TEST_HEAP
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let plan = new_string(b"IJZCS\0a=\x01 b=\x01 c=\x01\x01\x01!");
    let s = new_string(b"str");
    // Last argument first, as on the operand stack.
    let args: [u64; 5] = [
        s as u64,
        'x' as u64,
        1,
        (-5i64) as u64,
        (-7i32) as i64 as u64,
    ];
    // SAFETY: well-formed plan and five slots.
    let out = unsafe { concat(plan, args.as_ptr()) };
    // SAFETY: a string object.
    assert_eq!(&*unsafe { string_bytes(out) }, b"a=-7 b=-5 c=truexstr!");
    // A null String argument prints "null".
    let plan = new_string(b"S\0[\x01]");
    // SAFETY: one null slot.
    let out = unsafe { concat(plan, [0u64].as_ptr()) };
    // SAFETY: a string object.
    assert_eq!(&*unsafe { string_bytes(out) }, b"[null]");
}

#[test]
fn splice_places_each_argument_at_its_marker() {
    assert_eq!(
        splice(
            b"<\x01|\x01>",
            &[b"a".to_vec(), primitive_text(b'C', 0x263A)]
        ),
        "<a|\u{263A}>".as_bytes()
    );
    assert_eq!(split_plan(b"IS\0x\x01"), (&b"IS"[..], &b"x\x01"[..]));
}

#[test]
fn multi_arrays_nest_and_share_nothing() {
    let _heap = crate::gc::TEST_HEAP
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // new int[2][3], counts as on the operand stack: innermost first.
    let counts = [3i64, 2];
    let int_id = crate::layout::primitive_array_id(10).unwrap();
    // SAFETY: two non-negative counts.
    let outer = unsafe { new_multi_array(counts.as_ptr(), 2, [REF_ARRAY_ID, int_id].as_ptr()) };
    let read_u32 = |p: *const u8, off: usize| unsafe { (p.add(off) as *const u32).read() };
    assert_eq!(read_u32(outer, 0), REF_ARRAY_ID);
    assert_eq!(read_u32(outer, ARRAY_LEN_OFFSET as usize), 2);
    let row = |i: usize| unsafe {
        (outer.add(ARRAY_DATA_OFFSET as usize + 8 * i) as *const *const u8).read()
    };
    assert_ne!(row(0), row(1));
    for i in 0..2 {
        assert_eq!(read_u32(row(i), 0), int_id);
        assert_eq!(read_u32(row(i), ARRAY_LEN_OFFSET as usize), 3);
    }
    // new long[0][5]: no inner arrays.
    let empty = unsafe { new_multi_array([5i64, 0].as_ptr(), 2, [REF_ARRAY_ID, 10].as_ptr()) };
    assert_eq!(read_u32(empty, ARRAY_LEN_OFFSET as usize), 0);
}

#[test]
fn interned_strings_are_canonical_until_nothing_refers_to_them() {
    let _heap = crate::gc::TEST_HEAP
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let a = new_string("héllo".as_bytes());
    let b = new_string("héllo".as_bytes());
    assert_ne!(a, b);
    // SAFETY: live string objects.
    let (ia, ib) = unsafe { (cvm_rt_intern(a), cvm_rt_intern(b)) };
    assert_eq!((ia, ib), (a.cast_const(), a.cast_const()));
    // A string that moved is still canonical.
    let moved = new_string("héllo".as_bytes()).cast_const();
    keep_interned(|s| if s == a as usize { moved as usize } else { s });
    // SAFETY: live string objects.
    assert_eq!(unsafe { cvm_rt_intern(b) }, moved);
    keep_interned(|s| if s == moved as usize { 0 } else { s });
    // SAFETY: live string objects.
    assert_eq!(unsafe { cvm_rt_intern(b) }, b.cast_const());
    // Nothing refers to them: a collection takes them out.
    crate::gc::collect_now();
    let c = new_string("héllo".as_bytes());
    // SAFETY: a live string object.
    assert_eq!(unsafe { cvm_rt_intern(c) }, c.cast_const());
}

#[test]
fn image_constants_are_found_by_contents() {
    let _heap = crate::gc::TEST_HEAP
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    // In the builder's order: Latin-1 by bytes, then UTF-16.
    let sorted = ["", "a", "ab", "b", "\u{E9}", "\u{3A9}"].map(|t| new_string(t.as_bytes()));
    let table: Vec<u64> = sorted.iter().map(|&s| s as u64).collect();
    for (i, t) in ["", "a", "ab", "b", "\u{E9}", "\u{3A9}"].iter().enumerate() {
        let probe = new_string(t.as_bytes());
        // SAFETY: live string objects.
        let found = unsafe { image_constant(&table, string_parts(probe)) };
        assert_eq!(found, Some(sorted[i].cast_const()), "{t}");
    }
    let missing = new_string(b"c");
    // SAFETY: live string objects.
    assert_eq!(
        unsafe { image_constant(&table, string_parts(missing)) },
        None
    );
}
