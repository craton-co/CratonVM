// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use std::sync::atomic::AtomicU64;

/// Other tests use the process's one world too.
static WORLD: Mutex<()> = Mutex::new(());

#[test]
fn a_stopped_world_stands_still_until_started() {
    let _one = WORLD.lock().unwrap_or_else(|p| p.into_inner());
    static STEPS: AtomicU64 = AtomicU64::new(0);
    static DONE: AtomicBool = AtomicBool::new(false);
    let threads: Vec<_> = (0..3)
        .map(|_| {
            std::thread::spawn(|| {
                attach_for_test();
                while !DONE.load(Ordering::Relaxed) {
                    STEPS.fetch_add(1, Ordering::Relaxed);
                    if STOP.load(Ordering::Relaxed) != 0 {
                        poll();
                    }
                }
                detach_for_test();
            })
        })
        .collect();
    attach_for_test();
    for _ in 0..50 {
        if stop_world() {
            let at = STEPS.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_micros(200));
            assert_eq!(STEPS.load(Ordering::Relaxed), at, "a thread ran on");
            start_world();
        }
        while STOP.load(Ordering::Relaxed) != 0 {
            std::hint::spin_loop();
        }
    }
    DONE.store(true, Ordering::Relaxed);
    detach_for_test();
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn one_thread_initializes_a_class_and_the_others_wait() {
    let _one = WORLD.lock().unwrap_or_else(|p| p.into_inner());
    static STATE_BYTE: AtomicU8 = AtomicU8::new(0);
    static VALUE: AtomicU64 = AtomicU64::new(0);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(|| {
                attach_for_test();
                // SAFETY: a class state byte.
                unsafe {
                    if clinit_begin(&STATE_BYTE) == 0 {
                        assert_eq!(clinit_begin(&STATE_BYTE), 2, "recursion goes on");
                        std::thread::sleep(Duration::from_millis(20));
                        VALUE.fetch_add(7, Ordering::Relaxed);
                        cvm_rt_clinit_end(&STATE_BYTE, 2);
                    }
                }
                let seen = VALUE.load(Ordering::Relaxed);
                detach_for_test();
                seen
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), 7);
    }
}
