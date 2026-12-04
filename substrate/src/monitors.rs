// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Object monitors.
//!
//! A free monitor costs nothing and an uncontended one only the object's
//! mark word, changed with compare-and-set: bits 40.. hold its owner's
//! number and how often it entered, and [`THIN`] says so. A monitor becomes
//! fat, an entry in `State::monitors` whose index replaces the owner, when a
//! second thread wants it, a thread waits on it, or it is entered more than
//! [`MAX_COUNT`] times; it goes back to free when no thread uses it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::threads::{
    block_until, current, state, unpark, wake, JThread, State, BLOCKED, TIMED_WAITING, WAITING,
};

/// Mark-word bit: bits 40.. are a thin lock, not a monitor index.
const THIN: u64 = 2;
const SHIFT: u32 = 40;
const LOW: u64 = (1 << SHIFT) - 1;
/// How often a thin lock can be entered; its count takes 4 bits.
const MAX_COUNT: u64 = 15;
/// The highest thin-lock owner number: 20 bits.
pub(crate) const MAX_SLOT: usize = (1 << 20) - 1;
/// How often to retry a thin lock before blocking.
const SPINS: u32 = 100;

/// A fat monitor.
#[derive(Default)]
pub(crate) struct Monitor {
    /// Owning thread id, 0 when free.
    owner: u64,
    count: u32,
    /// Threads in `wait` on it: `(thread id, notified)`.
    waiters: Vec<(u64, bool)>,
    /// Threads parked until it is free, first come first served.
    pub entering: VecDeque<u64>,
    /// Threads blocked entering it or in `wait` on it: they hold its index.
    users: u32,
}

/// The mark word of `o`.
///
/// # Safety
/// `o` is a live object that does not move while the result is used.
unsafe fn mark<'a>(o: *mut u8) -> &'a AtomicU64 {
    // SAFETY: caller contract; the mark word is at offset 8.
    unsafe { &*(o.add(8) as *const AtomicU64) }
}

/// What a mark word says about the monitor.
#[derive(Debug, PartialEq)]
enum Lock {
    Free,
    Thin {
        slot: u32,
        count: u64,
    },
    /// Index in `State::monitors`.
    Fat(usize),
}

fn lock(mark: u64) -> Lock {
    let high = mark >> SHIFT;
    if mark & THIN != 0 {
        Lock::Thin {
            // Cast: 20 bits.
            slot: (high >> 4) as u32,
            count: high & MAX_COUNT,
        }
    } else if high == 0 {
        Lock::Free
    } else {
        // Cast: 24 bits.
        Lock::Fat(high as usize - 1)
    }
}

/// `mark` with the monitor thinly locked `count` times by `slot` (free for
/// count 0).
fn thin(mark: u64, slot: u32, count: u64) -> u64 {
    let rest = mark & LOW & !THIN;
    if count == 0 {
        rest
    } else {
        rest | THIN | (u64::from(slot) << 4 | count) << SHIFT
    }
}

fn swap(m: &AtomicU64, from: u64, to: u64) -> bool {
    m.compare_exchange(from, to, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
}

/// Enter through the mark word alone: whether the monitor was taken, `None`
/// when it has to be fat.
fn enter_thin(m: &AtomicU64, me: &JThread) -> Option<bool> {
    let now = m.load(Ordering::Relaxed);
    match lock(now) {
        Lock::Free if me.slot != 0 => Some(swap(m, now, thin(now, me.slot, 1))),
        Lock::Thin { slot, count } if slot == me.slot => {
            (count < MAX_COUNT).then(|| swap(m, now, thin(now, slot, count + 1)))
        }
        Lock::Thin { .. } => Some(false),
        _ => None,
    }
}

/// The index of `o`'s fat monitor, made from what the mark word says on
/// first use.
///
/// # Safety
/// `o` is a live object and this thread is running.
unsafe fn monitor_of(g: &mut State, o: *mut u8) -> usize {
    // SAFETY: caller contract.
    let m = unsafe { mark(o) };
    let mut made = None;
    loop {
        let now = m.load(Ordering::Acquire);
        let (owner, count) = match lock(now) {
            Lock::Fat(index) => {
                g.free_monitors.extend(made);
                return index;
            }
            Lock::Free => (0, 0),
            // Cast: at most MAX_COUNT.
            Lock::Thin { slot, count } => (g.slots[slot as usize], count as u32),
        };
        let index = *made.get_or_insert_with(|| {
            g.free_monitors.pop().unwrap_or_else(|| {
                g.monitors.push(Monitor::default());
                g.monitors.len() - 1
            })
        });
        g.monitors[index].owner = owner;
        g.monitors[index].count = count;
        // Cast: far below 2^24 monitors.
        let fat = (now & LOW & !THIN) | ((index as u64 + 1) << SHIFT);
        if swap(m, now, fat) {
            return index;
        }
    }
}

/// Take monitor `m` off object `o` once no thread owns, enters or waits on
/// it, so indices bound the objects contended at once, not ever.
///
/// # Safety
/// `o` is a live object whose monitor is `m`, and this thread is running.
unsafe fn retire(g: &mut State, o: *mut u8, m: usize) {
    if g.monitors[m].owner == 0 && g.monitors[m].users == 0 {
        // SAFETY: caller contract. Only holders of the state lock change a
        // fat monitor's bits.
        unsafe { mark(o) }.fetch_and(LOW, Ordering::Release);
        g.free_monitors.push(m);
    }
}

/// Free monitor `m` and resume the first thread waiting to enter it. One is
/// enough, as whoever takes the monitor next resumes another when releasing
/// it, and a thread that finds it taken queues again.
fn free(g: &mut State, m: usize) {
    g.monitors[m].owner = 0;
    g.monitors[m].count = 0;
    if let Some(id) = g.monitors[m].entering.pop_front() {
        unpark(g, id);
    }
}

/// `monitorenter` (anchored entry `cvm_rt_monitor_enter`).
///
/// # Safety
/// `o` is a live, non-null object.
pub unsafe extern "C" fn monitor_enter(o: *mut u8) {
    let me = current();
    // SAFETY: caller contract; the object does not move until this thread
    // blocks, after which only its monitor's index is used.
    let word = unsafe { mark(o) };
    for _ in 0..SPINS {
        match enter_thin(word, me) {
            Some(true) => return,
            Some(false) => std::hint::spin_loop(),
            None => break,
        }
    }
    let m = {
        let mut g = state();
        // SAFETY: as above.
        let m = unsafe { monitor_of(&mut g, o) };
        g.monitors[m].users += 1;
        m
    };
    let (mut g, _) = block_until(me, None, BLOCKED, Some(m), |s| {
        s.monitors[m].owner == 0 || s.monitors[m].owner == me.id
    });
    let mon = &mut g.monitors[m];
    mon.users -= 1;
    mon.owner = me.id;
    mon.count += 1;
}

/// `monitorexit`: false when this thread does not own the monitor.
///
/// # Safety
/// `o` is a live, non-null object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_monitor_exit(o: *mut u8) -> i64 {
    let me = current();
    // SAFETY: caller contract; this thread is running.
    let word = unsafe { mark(o) };
    loop {
        let now = word.load(Ordering::Relaxed);
        match lock(now) {
            Lock::Thin { slot, count } if slot == me.slot => {
                if swap(word, now, thin(now, slot, count - 1)) {
                    return 1;
                }
            }
            Lock::Fat(_) => break,
            _ => return 0,
        }
    }
    let mut g = state();
    // SAFETY: as above.
    let m = unsafe { monitor_of(&mut g, o) };
    if g.monitors[m].owner != me.id {
        return 0;
    }
    g.monitors[m].count -= 1;
    if g.monitors[m].count == 0 {
        free(&mut g, m);
        // SAFETY: as above.
        unsafe { retire(&mut g, o, m) };
    }
    1
}

/// Whether `me` owns `o`'s monitor.
///
/// # Safety
/// `o` is a live, non-null object and this thread is running.
unsafe fn holds(g: &State, o: *mut u8, me: &JThread) -> bool {
    // SAFETY: caller contract.
    match lock(unsafe { mark(o) }.load(Ordering::Relaxed)) {
        Lock::Free => false,
        Lock::Thin { slot, .. } => slot == me.slot,
        Lock::Fat(m) => g.monitors[m].owner == me.id,
    }
}

/// `Thread.holdsLock`.
///
/// # Safety
/// `o` is a live, non-null object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_holds_lock(o: *mut u8) -> i64 {
    // SAFETY: caller contract.
    i64::from(unsafe { holds(&state(), o, current()) })
}

/// `Object.wait(millis)` (anchored entry `cvm_rt_wait`): 0 when notified or
/// timed out, 1 when this thread does not own the monitor, 2 when
/// interrupted (the flag is cleared). The monitor is held again on return.
///
/// # Safety
/// `o` is a live, non-null object.
pub unsafe extern "C" fn wait(o: *mut u8, millis: i64) -> i64 {
    let me = current();
    let mut g = state();
    // SAFETY: caller contract.
    if !unsafe { holds(&g, o, me) } {
        return 1;
    }
    if me.interrupted.swap(false, Ordering::Relaxed) {
        return 2;
    }
    // SAFETY: caller contract.
    let m = unsafe { monitor_of(&mut g, o) };
    let count = g.monitors[m].count;
    g.monitors[m].waiters.push((me.id, false));
    g.monitors[m].users += 1;
    free(&mut g, m);
    drop(g);
    // Cast: a non-negative timeout.
    let deadline = (millis > 0).then(|| Instant::now() + Duration::from_millis(millis as u64));
    let notified = |s: &mut State| {
        s.monitors[m]
            .waiters
            .iter()
            .any(|&(id, n)| id == me.id && n)
            || me.interrupted.load(Ordering::Relaxed)
    };
    let why = if deadline.is_some() {
        TIMED_WAITING
    } else {
        WAITING
    };
    let (mut g, _) = block_until(me, deadline, why, None, notified);
    let told = g.monitors[m].waiters.contains(&(me.id, true));
    g.monitors[m].waiters.retain(|&(id, _)| id != me.id);
    drop(g);
    // Take the monitor back.
    let (mut g, _) = block_until(me, None, BLOCKED, Some(m), |s| s.monitors[m].owner == 0);
    g.monitors[m].users -= 1;
    g.monitors[m].owner = me.id;
    g.monitors[m].count = count;
    // A notified thread returns as such and stays interrupted, as on HotSpot:
    // otherwise the notification would reach no thread.
    if !told && me.interrupted.swap(false, Ordering::Relaxed) {
        2
    } else {
        0
    }
}

/// `Object.notify` (`all` false) / `notifyAll`: false when this thread does
/// not own the monitor.
///
/// # Safety
/// `o` is a live, non-null object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_notify(o: *mut u8, all: i64) -> i64 {
    let me = current();
    let mut g = state();
    // SAFETY: caller contract.
    if !unsafe { holds(&g, o, me) } {
        return 0;
    }
    // SAFETY: as above. Threads wait only on fat monitors.
    let Lock::Fat(m) = lock(unsafe { mark(o) }.load(Ordering::Relaxed)) else {
        return 1;
    };
    let mut woken = Vec::new();
    for w in g.monitors[m].waiters.iter_mut().filter(|w| !w.1) {
        w.1 = true;
        woken.push(w.0);
        if all == 0 {
            break;
        }
    }
    for id in woken {
        wake(&mut g, id);
    }
    1
}

#[cfg(test)]
mod tests;
