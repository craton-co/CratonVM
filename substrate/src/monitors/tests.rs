// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::threads::{JThread, Parked};
use std::sync::Arc;

/// An object header whose mark word is `mark`, and its monitor's state.
struct Obj([u64; 2]);

impl Obj {
    fn at(&mut self) -> *mut u8 {
        self.0.as_mut_ptr() as *mut u8
    }
}

/// The current thread, with a lock number of its own: other tests run threads
/// at the same time.
fn thread(id: u64) -> &'static JThread {
    let mut g = state();
    let slot = g.slots.len().max(1);
    g.slots.resize(slot, 0);
    g.slots.push(id);
    drop(g);
    let t = crate::threads::test_thread(id, slot as u32);
    crate::threads::set_current(t);
    t
}

#[test]
fn uncontended_locks_live_in_the_mark_word() {
    let me = thread(1 << 40);
    let mut obj = Obj([0, 0x55 << 8]);
    let o = obj.at();
    // SAFETY: an object header; nothing else locks it.
    unsafe {
        monitor_enter(o);
        monitor_enter(o);
        assert_eq!(
            lock(*o.add(8).cast()),
            Lock::Thin {
                slot: me.slot,
                count: 2
            }
        );
        assert!(holds(&state(), o, me));
        assert_eq!(cvm_rt_notify(o, 1), 1);
        assert_eq!(cvm_rt_monitor_exit(o), 1);
        assert_eq!(cvm_rt_monitor_exit(o), 1);
        assert_eq!(cvm_rt_monitor_exit(o), 0, "not held any more");
        assert_eq!(cvm_rt_notify(o, 0), 0);
    }
    assert_eq!(obj.0[1], 0x55 << 8, "the hash stays, the lock is gone");
}

#[test]
fn a_lock_entered_deeply_becomes_fat_and_free_again() {
    let me = thread((1 << 40) + 1);
    let mut obj = Obj([0, 0x77 << 8]);
    let o = obj.at();
    // SAFETY: as above.
    unsafe {
        for _ in 0..40 {
            monitor_enter(o);
        }
        assert!(matches!(lock(*o.add(8).cast()), Lock::Fat(_)));
        assert!(holds(&state(), o, me));
        for _ in 0..40 {
            assert_eq!(cvm_rt_monitor_exit(o), 1);
        }
        assert_eq!(cvm_rt_monitor_exit(o), 0);
    }
    assert_eq!(obj.0[1], 0x77 << 8);
}

#[test]
fn a_second_thread_finds_the_owner_and_count_of_a_thin_lock() {
    thread((1 << 40) + 2);
    let mut obj = Obj([0, 0]);
    let o = obj.at();
    // SAFETY: as above.
    unsafe {
        monitor_enter(o);
        monitor_enter(o);
        let mut g = state();
        let m = monitor_of(&mut g, o);
        assert_eq!(
            (g.monitors[m].owner, g.monitors[m].count),
            ((1 << 40) + 2, 2)
        );
        assert_eq!(monitor_of(&mut g, o), m);
        drop(g);
        // The owner releases the fat lock it took thinly.
        assert_eq!(cvm_rt_monitor_exit(o), 1);
        assert_eq!(cvm_rt_monitor_exit(o), 1);
    }
    assert_eq!(obj.0[1], 0);
}

#[test]
fn a_release_resumes_one_entering_thread_and_nothing_else_does() {
    let mut obj = Obj([0, 0]);
    let mut g = state();
    // SAFETY: as above.
    let m = unsafe { monitor_of(&mut g, obj.at()) };
    let ids = [(1 << 41) + 1, (1 << 41) + 2];
    for id in ids {
        let thread = Arc::new(crate::threads::new_thread(id, 0, true, false, None));
        g.parked.insert(
            id,
            Parked {
                thread,
                epoch: 0,
                entering: true,
            },
        );
        g.monitors[m].entering.push_back(id);
    }
    // An unpark or interrupt must not use up the release's wake-up.
    wake(&mut g, ids[0]);
    assert!(g.parked.contains_key(&ids[0]));
    for id in ids {
        free(&mut g, m);
        assert!(!g.parked.contains_key(&id));
    }
}

#[test]
fn os_threads_exclude_each_other() {
    static OBJ: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let o = OBJ.as_ptr() as usize;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                crate::threads::attach_for_test();
                for _ in 0..20_000 {
                    // SAFETY: an object header that does not move.
                    unsafe { monitor_enter(o as *mut u8) };
                    // Not atomic together: lost updates would show.
                    COUNT.store(COUNT.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
                    // SAFETY: as above.
                    assert_eq!(unsafe { cvm_rt_monitor_exit(o as *mut u8) }, 1);
                }
                crate::threads::detach_for_test();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(COUNT.load(Ordering::Relaxed), 80_000);
    assert_eq!(OBJ[1].load(Ordering::Relaxed), 0);
}
