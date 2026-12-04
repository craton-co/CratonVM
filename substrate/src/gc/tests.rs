// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::layout::{FIRST_CLASS_ID, HEADER_BYTES, REF_ARRAY_ID};

#[test]
fn tables_find_rows_by_key_whatever_the_input_order() {
    let bytes = encode_table(&[
        Row {
            key: 40,
            extra: 7,
            offsets: vec![-8, -24],
        },
        Row {
            key: 3,
            extra: 0,
            offsets: vec![],
        },
        Row {
            key: 17,
            extra: 32,
            offsets: vec![16],
        },
    ]);
    // Tables are read 8-aligned, as the linker places them.
    let words: Vec<u64> = bytes
        .chunks(8)
        .map(|c| {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            u64::from_le_bytes(w)
        })
        .collect();
    let t = Table(words.as_ptr() as *const u8);
    // SAFETY: an encoded table that outlives the lookups.
    unsafe {
        assert_eq!(t.find(40), Some((7, &[-8, -24][..])));
        assert_eq!(t.find(17), Some((32, &[16][..])));
        assert_eq!(t.find(3), Some((0, &[][..])));
        assert_eq!(t.find(4), None);
        assert_eq!(Table(std::ptr::null()).find(4), None);
    }
}

/// A `Node { Node next; long value; }` class, statics with one reference
/// slot, and no compiled frames.
fn install_test_image() -> &'static mut [usize; 2] {
    let leak = |rows: &[Row]| -> *const u8 {
        let bytes = encode_table(rows);
        let words: Vec<u64> = bytes
            .chunks(8)
            .map(|c| {
                let mut w = [0u8; 8];
                w[..c.len()].copy_from_slice(c);
                u64::from_le_bytes(w)
            })
            .collect();
        Box::leak(words.into_boxed_slice()).as_ptr() as *const u8
    };
    let statics: &'static mut [usize; 2] = Box::leak(Box::new([0; 2]));
    let meta = ImageMeta {
        text: std::ptr::null(),
        stack_maps: std::ptr::null(),
        handlers: std::ptr::null(),
        heap_ro: std::ptr::null(),
        class_table: std::ptr::null(),
        classes: leak(&[Row {
            key: FIRST_CLASS_ID,
            extra: HEADER_BYTES + 16,
            offsets: vec![HEADER_BYTES as i32],
        }]),
        statics: statics.as_mut_ptr() as *mut u8,
        static_refs: leak(&[Row {
            key: 0,
            extra: 0,
            offsets: vec![8],
        }]),
        objects: std::ptr::null_mut(),
        objects_len: 0,
        literals: std::ptr::null(),
        ref_arrays: 0,
        string_array_id: 0,
        thread_run: 0,
        thread_id_offset: 0,
        reference_handler: 0,
        discovered_offset: 0,
        shutdown: 0,
        signals: 0,
        out_of_memory: 0,
    };
    install(Box::leak(Box::new(meta)));
    statics
}

#[test]
fn collection_moves_reachable_graphs_and_drops_garbage() {
    let _heap = TEST_HEAP.lock().unwrap_or_else(|p| p.into_inner());
    let statics = install_test_image();
    let node = |next: usize, value: u64| {
        let p = alloc((HEADER_BYTES + 16) as usize);
        // SAFETY: fresh node-sized allocation.
        unsafe {
            (p as *mut u32).write(FIRST_CLASS_ID);
            (p.add(16) as *mut usize).write(next);
            (p.add(24) as *mut u64).write(value);
        }
        p as usize
    };
    // A three-node cycle rooted in the reference static, plus garbage.
    let c = node(0, 3);
    let b = node(c, 2);
    let a = node(b, 1);
    // SAFETY: `c` is a live node.
    unsafe { (c as *mut usize).add(2).write(a) };
    for i in 0..1000 {
        node(0, i);
    }
    let arr = alloc(16 + 8 * 2);
    // SAFETY: fresh two-element reference array; slot 1 is not a reference.
    unsafe {
        (arr as *mut u32).write(REF_ARRAY_ID);
        (arr.add(4) as *mut u32).write(2);
        (arr.add(16) as *mut usize).write(a);
    }
    statics[1] = arr as usize;
    statics[0] = 12345; // a non-reference slot keeps its bits
    collect_now();
    let arr2 = statics[1];
    assert_ne!(arr2, arr as usize, "the array moved");
    assert_eq!(statics[0], 12345);
    // SAFETY: the collector rewrote every root to the new copies.
    unsafe {
        let a2 = (arr2 as *const usize).add(2).read();
        let mut at = a2;
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push((at as *const u64).add(3).read());
            assert_eq!((at as *const u64).add(1).read(), 0, "mark cleared");
            at = (at as *const usize).add(2).read();
        }
        assert_eq!(seen, [1, 2, 3]);
        assert_eq!(at, a2, "the cycle closes on the same copy");
    }
    // Only the array and three nodes survived.
    assert_eq!(used(), 32 + 3 * 32);
}

#[test]
fn room_for_one_more_object_is_enough() {
    let _heap = TEST_HEAP.lock().unwrap_or_else(|p| p.into_inner());
    install_test_image();
    const MAX: usize = 64 << 20;
    set_max_heap(MAX);
    let before = collections();
    for _ in 0..3 {
        alloc(MAX / 5 * 3);
    }
    set_max_heap(default_max_heap(crate::process::memory()));
    assert!(collections() - before <= 3);
}
