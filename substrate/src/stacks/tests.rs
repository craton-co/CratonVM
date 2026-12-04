// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

static MAIN_SP: AtomicUsize = AtomicUsize::new(0);
static CO_SP: AtomicUsize = AtomicUsize::new(0);
static STEPS: AtomicUsize = AtomicUsize::new(0);

/// A coroutine: count, hand back, count again, then hand back for good.
extern "C" fn coroutine(arg: usize) {
    STEPS.fetch_add(arg, Ordering::SeqCst);
    // A deep-ish frame to touch the stack well below its top.
    let buf = std::hint::black_box([7u8; 64 << 10]);
    STEPS.fetch_add(usize::from(buf[100]), Ordering::SeqCst);
    // SAFETY: the main context saved its pointer before switching here.
    unsafe { cvm_switch(CO_SP.as_ptr(), MAIN_SP.load(Ordering::SeqCst)) };
    STEPS.fetch_add(100, Ordering::SeqCst);
    // SAFETY: as above; this context is never resumed again.
    unsafe { cvm_switch(CO_SP.as_ptr(), MAIN_SP.load(Ordering::SeqCst)) };
    unreachable!("a finished coroutine was resumed");
}

#[test]
fn contexts_switch_back_and_forth_on_their_own_stacks() {
    let base = alloc().expect("stack");
    let sp = prepare(base, coroutine, 5);
    // SAFETY: a prepared context, then the coroutine's saved one.
    unsafe {
        cvm_switch(MAIN_SP.as_ptr(), sp);
        assert_eq!(STEPS.load(Ordering::SeqCst), 12);
        let co = CO_SP.load(Ordering::SeqCst);
        assert!(
            co > base && co < base + STACK,
            "the coroutine ran on its slot"
        );
        cvm_switch(MAIN_SP.as_ptr(), co);
    }
    assert_eq!(STEPS.load(Ordering::SeqCst), 112);
    free(base);
}

#[test]
fn many_stacks_share_one_reservation() {
    let bases: Vec<usize> = (0..1000).map(|_| alloc().expect("stack")).collect();
    let mut sorted = bases.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), 1000);
    for b in bases {
        free(b);
    }
}
