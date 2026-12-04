// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Java threads: they run in parallel, stop together for a collection, and
//! block and wake one by one.
//!
//! Every thread has a [`Context`] compiled code reaches through `r15`: its
//! frame anchor, stack limit and allocation buffer. A thread counts as
//! running ([`State`]) while it may touch the heap. It leaves that state
//! ([`leave`]) when it blocks, always inside an anchored entry, so its
//! frames stay walkable, and comes back with [`enter`]. A collection
//! ([`stop_world`]) sets [`STOP`], which compiled code polls at method entry
//! and loop headers, and waits until no other thread is running.
//!
//! Platform threads are OS threads. Virtual threads (on Linux x86-64) are
//! continuations: each has its own small stack ([`crate::stacks`]), and
//! carrier OS threads, one per processor at most, switch between them. A
//! thread that blocks is parked, whichever kind it is: a platform thread
//! sleeps on its own condition variable, a virtual thread switches back to
//! its carrier, which resumes another. Wake-ups name their thread ([`wake`])
//! and virtual threads' deadlines sit in a timer heap, so parked threads
//! cost no scan. Like the JDK's, virtual threads are not time sliced; on
//! other targets they are OS threads.
//!
//! All shared state lives under [`STATE`], whose mutex is held only briefly
//! and never while allocating. Uncontended monitors do not take it
//! ([`crate::monitors`]).
//!
//! shortcut: one mutex for all blocking and waking; split it when programs
//! that mostly park threads stop scaling on it.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::gc;
use crate::monitors::{self, Monitor};

/// Set while a collection waits for the other threads to stop; compiled
/// code polls it and calls [`poll`] when set.
#[export_name = "cvm_stop_requested"]
pub static STOP: AtomicU8 = AtomicU8::new(0);

/// The safepoint poll entry and the flag compiled code tests before it.
pub const POLL: &str = "cvm_rt_poll";
pub const STOP_FLAG: &str = "cvm_stop_requested";

/// [`clinit_begin`]'s and [`cvm_rt_clinit_end`]'s symbols.
pub const CLINIT_BEGIN: &str = "cvm_rt_clinit_begin";
pub const CLINIT_END: &str = "cvm_rt_clinit_end";

/// Stack size of a started platform thread (and of a carrier).
const THREAD_STACK: usize = 8 << 20;

/// What compiled code reaches through `r15` while a thread runs.
#[repr(C)]
#[derive(Default)]
pub(crate) struct Context {
    /// `rsp` and `rbp` of the compiled frame that last entered an anchored
    /// helper (0 before any compiled code runs): where the collector and
    /// the unwinder start walking.
    pub anchor_sp: AtomicUsize,
    pub anchor_fp: AtomicUsize,
    /// Lowest `rsp` a compiled function may start with; below it the
    /// function throws `StackOverflowError` (0 disables the check).
    pub limit: AtomicUsize,
    /// The limit while armed; compiled code zeroes `limit` before it throws
    /// `StackOverflowError`, and resuming a handler restores it.
    pub armed: AtomicUsize,
    /// The allocation buffer: next free byte and end (`gc`).
    pub top: AtomicUsize,
    pub end: AtomicUsize,
}

// Casts: the context is 48 bytes.
/// [`Context`] offsets compiled code uses.
pub const CONTEXT_LIMIT: u8 = std::mem::offset_of!(Context, limit) as u8;
pub const CONTEXT_TOP: u8 = std::mem::offset_of!(Context, top) as u8;
pub const CONTEXT_END: u8 = std::mem::offset_of!(Context, end) as u8;

/// One Java thread.
pub(crate) struct JThread {
    pub ctx: Context,
    pub id: u64,
    /// Its thin-lock owner number ([`monitors`]), 0 for none.
    pub slot: u32,
    /// Its `java.lang.Thread` object (a collector root), 0 until known.
    java: AtomicUsize,
    pub interrupted: AtomicBool,
    /// `LockSupport` permit.
    permit: AtomicBool,
    daemon: bool,
    /// Why it is blocked (`Thread.getState`): [`RUNNING`], [`BLOCKED`],
    /// [`WAITING`] or [`TIMED_WAITING`].
    blocking: AtomicU8,
    /// What a parked platform thread sleeps on.
    woken: Condvar,
    /// A virtual thread's continuation; `None` for a platform thread.
    virt: Option<Continuation>,
}

/// A virtual thread's stack and saved contexts.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
pub(crate) struct Continuation {
    /// Its stack slot ([`crate::stacks`]).
    base: usize,
    /// The stack pointer to resume it at, while switched out.
    sp: AtomicUsize,
    /// Its carrier's stack pointer, while switched in.
    carrier_sp: AtomicUsize,
    /// A carrier is on its stack. A thread can be woken before it has
    /// switched out; the carrier resuming it waits for that.
    mounted: AtomicBool,
    /// Set once its body has ended, so the carrier frees the stack.
    finished: AtomicBool,
}

pub(crate) const RUNNING: u8 = 0;
pub(crate) const BLOCKED: u8 = 1;
pub(crate) const WAITING: u8 = 2;
pub(crate) const TIMED_WAITING: u8 = 3;

/// A parked thread.
pub(crate) struct Parked {
    pub thread: Arc<JThread>,
    /// Which park this is, so an old deadline does not end a new one.
    pub epoch: u64,
    /// Waiting to enter a monitor: only its release wakes the thread.
    pub entering: bool,
}

/// A class initialization in progress.
struct Initializing {
    owner: u64,
    waiters: Vec<u64>,
}

pub(crate) struct State {
    /// Threads that may touch the heap.
    running: usize,
    /// A collection is stopping or has stopped the others.
    stopping: bool,
    /// Live threads by id.
    threads: BTreeMap<u64, Arc<JThread>>,
    /// The thread id behind each thin-lock owner number, and free numbers.
    pub slots: Vec<u64>,
    free_slots: Vec<u32>,
    /// Fat monitors ([`monitors`]).
    pub monitors: Vec<Monitor>,
    /// Indices in `monitors` no object has any more.
    pub free_monitors: Vec<usize>,
    live_non_daemon: usize,
    next_id: u64,
    /// Virtual threads a carrier may resume, in order.
    pub runnable: VecDeque<Arc<JThread>>,
    /// Parked threads by id.
    pub parked: BTreeMap<u64, Parked>,
    /// Deadlines of parked virtual threads: `(deadline, id, epoch)`.
    timers: BinaryHeap<Reverse<(Instant, u64, u64)>>,
    epoch: u64,
    carriers: usize,
    /// Carriers sleeping on [`RUNNABLE`].
    idle: usize,
    /// The earliest deadline an idle carrier sleeps until.
    alarm: Option<Instant>,
    /// Class initializations in progress, by their state byte's address.
    initializing: BTreeMap<usize, Initializing>,
}

impl State {
    /// The earliest deadline, if no idle carrier sleeps until it.
    fn unwatched(&self) -> Option<Instant> {
        let first = self.timers.peek()?.0 .0;
        self.alarm.is_none_or(|a| first < a).then_some(first)
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    running: 0,
    stopping: false,
    threads: BTreeMap::new(),
    slots: Vec::new(),
    free_slots: Vec::new(),
    monitors: Vec::new(),
    free_monitors: Vec::new(),
    live_non_daemon: 0,
    next_id: 1,
    runnable: VecDeque::new(),
    parked: BTreeMap::new(),
    timers: BinaryHeap::new(),
    epoch: 0,
    carriers: 0,
    idle: 0,
    alarm: None,
    initializing: BTreeMap::new(),
});
/// The last running thread but the collecting one has stopped.
static STOPPED: Condvar = Condvar::new();
/// The collection is over.
static RESUMED: Condvar = Condvar::new();
/// A carrier has something to do.
static RUNNABLE: Condvar = Condvar::new();

thread_local! {
    static CURRENT: Cell<*const JThread> = const { Cell::new(std::ptr::null()) };
    /// A carrier's allocation buffer while no thread runs on it:
    /// `(top, end, collections when it was kept)`.
    static BUFFER: Cell<(usize, usize, usize)> = const { Cell::new((0, 0, 0)) };
}

pub(crate) fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|p| p.into_inner())
}

// Never inlined, as are all uses of thread locals here: a virtual thread may
// change OS threads between two of them, and the compiler may keep a thread
// local's address within one function.
#[inline(never)]
pub(crate) fn current() -> &'static JThread {
    let mut t = CURRENT.get();
    if t.is_null() {
        // A thread the image did not start (unit tests).
        t = Box::leak(Box::new(new_thread(0, 0, true, false, None)));
        CURRENT.set(t);
    }
    // SAFETY: set by whoever keeps the thread alive while it runs (`run`,
    // `carrier`, `init_main`), or leaked above.
    unsafe { &*t }
}

#[inline(never)]
pub(crate) fn set_current(t: *const JThread) {
    CURRENT.set(t);
}

/// Hand the carrier's allocation buffer to `t`, which it resumes.
#[inline(never)]
fn take_buffer(t: &JThread) {
    let (top, end, collections) = BUFFER.replace((0, 0, 0));
    if collections == gc::collections() {
        t.ctx.top.store(top, Ordering::Relaxed);
        t.ctx.end.store(end, Ordering::Relaxed);
    }
}

/// Take `t`'s allocation buffer back, as parked threads keep none.
#[inline(never)]
fn keep_buffer(t: &JThread) {
    let top = t.ctx.top.swap(0, Ordering::Relaxed);
    let end = t.ctx.end.swap(0, Ordering::Relaxed);
    BUFFER.set((top, end, gc::collections()));
}

pub(crate) fn new_thread(
    id: u64,
    java: usize,
    daemon: bool,
    interrupted: bool,
    virt: Option<Continuation>,
) -> JThread {
    JThread {
        ctx: Context::default(),
        id,
        slot: 0,
        java: AtomicUsize::new(java),
        interrupted: AtomicBool::new(interrupted),
        permit: AtomicBool::new(false),
        daemon,
        blocking: AtomicU8::new(RUNNING),
        woken: Condvar::new(),
        virt,
    }
}

/// Register a thread for Java object `java`, stamping its id there.
fn register(
    g: &mut State,
    java: usize,
    daemon: bool,
    interrupted: bool,
    limit: usize,
    virt: Option<Continuation>,
) -> Arc<JThread> {
    let id = g.next_id;
    g.next_id += 1;
    let mut t = new_thread(id, java, daemon, interrupted, virt);
    if let Some(slot) = g.free_slots.pop() {
        t.slot = slot;
    } else {
        // Number 0 means none.
        g.slots.resize(g.slots.len().max(1), 0);
        if g.slots.len() <= monitors::MAX_SLOT {
            // Cast: at most MAX_SLOT.
            t.slot = g.slots.len() as u32;
            g.slots.push(0);
        }
    }
    if t.slot != 0 {
        g.slots[t.slot as usize] = id;
    }
    t.ctx.limit = AtomicUsize::new(limit);
    t.ctx.armed = AtomicUsize::new(limit);
    stamp(java, id);
    let t = Arc::new(t);
    g.threads.insert(id, t.clone());
    t
}

// ------------------------------------------------------- running and stopping

/// Start running `me`: wait out a collection, then count as running.
fn enter(mut g: MutexGuard<'static, State>, me: &JThread) -> MutexGuard<'static, State> {
    while g.stopping {
        g = RESUMED.wait(g).unwrap_or_else(|p| p.into_inner());
    }
    g.running += 1;
    if me.virt.is_some() {
        take_buffer(me);
    }
    g
}

/// Stop running `me`: until [`enter`] it does not touch the heap, and its
/// frames are walkable from its anchor.
fn leave(g: &mut State, me: &JThread) {
    if me.virt.is_some() {
        keep_buffer(me);
    }
    g.running -= 1;
    if g.stopping && g.running == 1 {
        STOPPED.notify_one();
    }
}

/// Stop every other thread for a collection. False when another thread has
/// collected instead.
pub(crate) fn stop_world() -> bool {
    let mut g = state();
    if g.stopping {
        let me = current();
        leave(&mut g, me);
        drop(enter(g, me));
        return false;
    }
    g.stopping = true;
    STOP.store(1, Ordering::Relaxed);
    while g.running > 1 {
        g = STOPPED.wait(g).unwrap_or_else(|p| p.into_inner());
    }
    true
}

/// Let the threads [`stop_world`] stopped run again.
pub(crate) fn start_world() {
    let mut g = state();
    g.stopping = false;
    STOP.store(0, Ordering::Relaxed);
    RESUMED.notify_all();
}

/// Run `f`, which touches no heap object and may take long, while other
/// threads can collect (called from anchored entries).
pub(crate) fn outside<T>(f: impl FnOnce() -> T) -> T {
    let me = current();
    leave(&mut state(), me);
    let out = f();
    drop(enter(state(), me));
    out
}

/// The safepoint poll (anchored entry `cvm_rt_poll`): stand still for a
/// collection.
pub extern "C" fn poll() {
    let me = current();
    let mut g = state();
    leave(&mut g, me);
    drop(enter(g, me));
}

/// A collector root a thread holds.
pub(crate) enum Root {
    /// A slot holding its `Thread` object.
    Slot(*mut usize),
    /// The anchor `(sp, fp)` of a thread blocked in an anchored helper.
    Frames(usize, usize),
}

/// The roots of every thread for the collector: its `Thread` object and the
/// frames below its anchor. Every other thread has stopped.
pub(crate) fn roots() -> Vec<Root> {
    let g = state();
    let mut out = Vec::new();
    for t in g.threads.values() {
        out.push(Root::Slot(t.java.as_ptr()));
        let sp = t.ctx.anchor_sp.load(Ordering::Relaxed);
        if sp != 0 {
            let fp = t.ctx.anchor_fp.load(Ordering::Relaxed);
            out.push(Root::Frames(sp, fp));
        }
    }
    out
}

/// Take every thread's allocation buffer away (a collection moved the heap).
pub(crate) fn drop_buffers() {
    let g = state();
    let all = g.threads.values().map(|t| &t.ctx);
    for c in all.chain([&current().ctx]) {
        c.top.store(0, Ordering::Relaxed);
        c.end.store(0, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- blocking

/// Make parked thread `id` runnable (it checks its own wait when resumed);
/// nothing for a thread that is not parked or that waits to enter a monitor
/// ([`monitors`]).
pub(crate) fn wake(g: &mut State, id: u64) {
    if g.parked.get(&id).is_some_and(|p| !p.entering) {
        unpark(g, id);
    }
}

/// Resume parked thread `id`.
pub(crate) fn unpark(g: &mut State, id: u64) {
    if let Some(p) = g.parked.remove(&id) {
        if p.thread.virt.is_some() {
            make_runnable(g, p.thread);
        } else {
            p.thread.woken.notify_one();
        }
    }
}

/// Block the current thread until `ready` holds or `deadline` passes;
/// returns running, with whether `ready` held. A thread waiting for monitor
/// `entering` to be free queues there to be woken.
pub(crate) fn block_until(
    me: &JThread,
    deadline: Option<Instant>,
    why: u8,
    entering: Option<usize>,
    mut ready: impl FnMut(&mut State) -> bool,
) -> (MutexGuard<'static, State>, bool) {
    let mut g = state();
    if ready(&mut g) {
        return (g, true);
    }
    me.blocking.store(why, Ordering::Relaxed);
    let held = loop {
        let Some(thread) = g.threads.get(&me.id).cloned() else {
            crate::runtime::die_uncaught(b"java.lang.InternalError: unknown thread blocks", None)
        };
        g.epoch += 1;
        let epoch = g.epoch;
        g.parked.insert(
            me.id,
            Parked {
                thread,
                epoch,
                entering: entering.is_some(),
            },
        );
        if let Some(m) = entering {
            g.monitors[m].entering.push_back(me.id);
        }
        leave(&mut g, me);
        if me.virt.is_some() {
            if let Some(d) = deadline {
                g.timers.push(Reverse((d, me.id, epoch)));
            }
            drop(g);
            switch_to_carrier(me);
            // The carrier entered for this thread before resuming it.
            g = state();
        } else {
            g = enter(sleep_parked(g, me, deadline), me);
        }
        if ready(&mut g) {
            break true;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break false;
        }
    };
    me.blocking.store(RUNNING, Ordering::Relaxed);
    (g, held)
}

/// Sleep until platform thread `me` is no longer parked; at the deadline it
/// unparks itself.
fn sleep_parked(
    mut g: MutexGuard<'static, State>,
    me: &JThread,
    deadline: Option<Instant>,
) -> MutexGuard<'static, State> {
    while g.parked.contains_key(&me.id) {
        g = match deadline {
            None => me.woken.wait(g).unwrap_or_else(|p| p.into_inner()),
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    g.parked.remove(&me.id);
                    break;
                }
                me.woken
                    .wait_timeout(g, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
        };
    }
    g
}

// ---------------------------------------------------------------- carriers

/// Let a carrier resume virtual thread `t`.
fn make_runnable(g: &mut State, t: Arc<JThread>) {
    g.runnable.push_back(t);
    employ(g);
}

/// Wake or start a carrier if there is work for one more.
fn employ(g: &mut State) {
    if g.idle > 0 {
        if !g.runnable.is_empty() || g.unwatched().is_some() {
            RUNNABLE.notify_one();
        }
        return;
    }
    if g.runnable.is_empty() || g.carriers >= processors() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("carrier".into())
        .stack_size(THREAD_STACK)
        .spawn(carrier);
    if spawned.is_ok() {
        g.carriers += 1;
    } else if g.carriers == 0 {
        out_of_threads();
    }
}

fn processors() -> usize {
    static COUNT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *COUNT.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

fn out_of_threads() -> ! {
    crate::runtime::die_uncaught(
        b"java.lang.OutOfMemoryError: unable to create native thread",
        None,
    )
}

/// Make the parked virtual threads whose deadline has passed runnable.
fn ring(g: &mut State) {
    let now = Instant::now();
    while let Some(&Reverse((d, id, epoch))) = g.timers.peek() {
        if d > now {
            break;
        }
        g.timers.pop();
        if g.parked.get(&id).is_some_and(|p| p.epoch == epoch) {
            if let Some(p) = g.parked.remove(&id) {
                g.runnable.push_back(p.thread);
            }
        }
    }
}

/// The next virtual thread to resume; sleeps until there is one.
fn next_runnable(mut g: MutexGuard<'static, State>) -> (MutexGuard<'static, State>, Arc<JThread>) {
    loop {
        if !g.timers.is_empty() {
            ring(&mut g);
        }
        if let Some(t) = g.runnable.pop_front() {
            // Others may have to share the work or watch the clock.
            employ(&mut g);
            return (g, t);
        }
        g.idle += 1;
        g = match g.unwatched() {
            Some(d) => {
                g.alarm = Some(d);
                let left = d.saturating_duration_since(Instant::now());
                let mut g = RUNNABLE
                    .wait_timeout(g, left)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
                if g.alarm == Some(d) {
                    g.alarm = None;
                }
                g
            }
            None => RUNNABLE.wait(g).unwrap_or_else(|p| p.into_inner()),
        };
        g.idle -= 1;
    }
}

/// A carrier: resume runnable virtual threads one at a time, each until it
/// parks or ends.
fn carrier() {
    loop {
        let (g, t) = next_runnable(state());
        drop(enter(g, &t));
        set_current(Arc::as_ptr(&t));
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if let Some(v) = &t.virt {
            while v.mounted.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            v.mounted.store(true, Ordering::Relaxed);
            // SAFETY: `v.sp` is the context the thread saved when it parked
            // (or its prepared start), now complete; it runs until it
            // switches back here.
            unsafe {
                crate::stacks::cvm_switch(v.carrier_sp.as_ptr(), v.sp.load(Ordering::Relaxed))
            };
            if v.finished.load(Ordering::Relaxed) {
                crate::stacks::free(v.base);
            }
            v.mounted.store(false, Ordering::Release);
        }
        set_current(std::ptr::null());
    }
}

/// Save this virtual thread's context and resume its carrier.
fn switch_to_carrier(me: &JThread) {
    let Some(v) = &me.virt else {
        return;
    };
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: this thread runs on the carrier that saved its own context in
    // `carrier_sp` before switching here.
    unsafe {
        crate::stacks::cvm_switch(v.sp.as_ptr(), v.carrier_sp.load(Ordering::Relaxed));
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = v;
}

/// A virtual thread's body on its own stack: run `Thread.cvmRun`, end, and
/// hand the carrier back for good.
#[cfg_attr(
    not(all(target_os = "linux", target_arch = "x86_64")),
    allow(dead_code)
)]
extern "C" fn virtual_main(arg: usize) {
    // SAFETY: the carrier keeps the thread alive until it has switched back
    // and freed this stack.
    let t = unsafe { &*(arg as *const JThread) };
    call_thread_run(t);
    finish(t);
    if let Some(v) = &t.virt {
        v.finished.store(true, Ordering::Relaxed);
    }
    switch_to_carrier(t);
    unreachable!("a finished virtual thread was resumed");
}

// ---------------------------------------------------------------- threads

/// The main thread, which [`await_non_daemon`] blocks.
const MAIN: u64 = 1;

/// Register the thread running `main` and start running it (image entry).
pub(crate) fn init_main(limit: usize) {
    let mut g = state();
    let me = register(&mut g, 0, false, false, limit, None);
    // Kept for as long as the process: it waits for the others to end.
    set_current(Arc::into_raw(me));
    drop(enter(g, current()));
}

/// After `main`: wait until every non-daemon thread has ended (HotSpot's
/// `DestroyJavaVM`).
pub(crate) fn await_non_daemon() {
    let me = current();
    // Its compiled frames are gone.
    me.ctx.anchor_sp.store(0, Ordering::Relaxed);
    let (_g, _) = block_until(me, None, WAITING, None, |s| s.live_non_daemon == 0);
}

/// The offset of `Thread.cvmId`, where the substrate keeps a started
/// thread's id (0: the image has no such field).
fn id_offset() -> usize {
    // Cast: a field offset.
    gc::meta().map_or(0, |m| m.thread_id_offset as usize)
}

/// Record `id` in Java thread `java` (`Thread.cvmId`).
fn stamp(java: usize, id: u64) {
    let off = id_offset();
    if off != 0 && java != 0 {
        // SAFETY: a live `Thread`, whose `cvmId` slot is at `off`.
        unsafe { ((java + off) as *mut u64).write(id) };
    }
}

fn find(g: &State, java: *const u8) -> Option<Arc<JThread>> {
    let off = id_offset();
    if off != 0 && !java.is_null() {
        // SAFETY: a live `Thread`, whose `cvmId` slot is at `off`.
        let id = unsafe { (java.add(off) as *const u64).read() };
        return g
            .threads
            .get(&id)
            .filter(|t| t.java.load(Ordering::Relaxed) == java as usize)
            .cloned();
    }
    g.threads
        .values()
        .find(|t| t.java.load(Ordering::Relaxed) == java as usize)
        .cloned()
}

/// `Thread.cvmStart(thread, daemon, interrupted)`: run `thread` on a new OS
/// thread, which calls the image's `Thread.cvmRun(thread)`.
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_thread_start(thread: *mut u8, daemon: i64, interrupted: i64) {
    let mut g = state();
    let (daemon, interrupted) = (daemon != 0, interrupted != 0);
    let t = register(&mut g, thread as usize, daemon, interrupted, 0, None);
    if !daemon {
        g.live_non_daemon += 1;
    }
    drop(g);
    let spawned = std::thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(move || run(t));
    if spawned.is_err() {
        out_of_threads();
    }
}

/// `Thread.cvmStartVirtual(thread, interrupted)`: run virtual thread
/// `thread` as a continuation on a carrier (an OS thread where
/// continuations are not available).
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_vthread_start(thread: *mut u8, interrupted: i64) {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if let Some(base) = crate::stacks::alloc() {
        let cont = Continuation {
            base,
            sp: AtomicUsize::new(0),
            carrier_sp: AtomicUsize::new(0),
            mounted: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        };
        let limit = crate::unwind::limit_below(base + crate::stacks::STACK, crate::stacks::STACK);
        let mut g = state();
        let t = register(
            &mut g,
            thread as usize,
            true,
            interrupted != 0,
            limit,
            Some(cont),
        );
        if let Some(c) = &t.virt {
            let sp = crate::stacks::prepare(base, virtual_main, Arc::as_ptr(&t) as usize);
            c.sp.store(sp, Ordering::Relaxed);
        }
        make_runnable(&mut g, t);
        return;
    }
    // No continuations here: an OS thread.
    // SAFETY: caller contract.
    unsafe { cvm_rt_thread_start(thread, 1, interrupted) };
}

/// Run `Thread.cvmRun` for `t`, the image's thread body.
fn call_thread_run(t: &JThread) {
    let entry = gc::meta().map(|m| m.thread_run).unwrap_or(0);
    if entry != 0 {
        // Running, so the Thread object does not move before the call.
        let java = t.java.load(Ordering::Relaxed);
        // SAFETY: the builder's `Thread.cvmRun(Thread)`, a compiled
        // function taking the thread in rdi.
        unsafe { crate::unwind::cvm_call_java(entry, java, &t.ctx) };
    }
}

/// End thread `t` (its body returned): leave the registry and stop running.
fn finish(t: &JThread) {
    let mut g = state();
    g.threads.remove(&t.id);
    if t.slot != 0 {
        g.free_slots.push(t.slot);
    }
    if !t.daemon {
        g.live_non_daemon -= 1;
        if g.live_non_daemon == 0 {
            wake(&mut g, MAIN);
        }
    }
    leave(&mut g, t);
}

/// A started platform thread's body: run `Thread.cvmRun`, end.
fn run(t: Arc<JThread>) {
    let top = &t as *const _ as usize;
    let limit = crate::unwind::limit_below(top, THREAD_STACK);
    t.ctx.limit.store(limit, Ordering::Relaxed);
    t.ctx.armed.store(limit, Ordering::Relaxed);
    set_current(Arc::as_ptr(&t));
    drop(enter(state(), &t));
    call_thread_run(&t);
    finish(&t);
}

/// `Thread.cvmCurrent()`: the current thread's `Thread` object, or null
/// before `main`'s has been made.
#[no_mangle]
pub extern "C" fn cvm_rt_thread_current() -> usize {
    current().java.load(Ordering::Relaxed)
}

/// `Thread.cvmSetCurrent(thread)`: record the main thread's object.
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_thread_set_current(thread: *mut u8) {
    let me = current();
    me.java.store(thread as usize, Ordering::Relaxed);
    stamp(thread as usize, me.id);
}

/// `Thread.sleep` (anchored entry `cvm_rt_sleep`): 1 when interrupted
/// (the flag is cleared), else 0 after `millis`.
pub extern "C" fn sleep(millis: i64) -> i64 {
    let me = current();
    // Cast: a non-negative duration.
    let deadline = Instant::now() + Duration::from_millis(millis.max(0) as u64);
    let (_g, woke) = block_until(me, Some(deadline), TIMED_WAITING, None, |_| {
        me.interrupted.load(Ordering::Relaxed)
    });
    i64::from(woke && me.interrupted.swap(false, Ordering::Relaxed))
}

/// `Thread.yield` (anchored entry `cvm_rt_yield`): let others run first.
pub extern "C" fn yield_now() {
    let me = current();
    let mut g = state();
    if me.virt.is_some() {
        if let Some(t) = g.threads.get(&me.id).cloned() {
            g.runnable.push_back(t);
        }
        leave(&mut g, me);
        drop(g);
        switch_to_carrier(me);
    } else {
        leave(&mut g, me);
        drop(g);
        std::thread::yield_now();
        drop(enter(state(), me));
    }
}

/// `Thread.interrupt` of a started thread: set its flag and wake it.
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_thread_interrupt(thread: *mut u8) {
    let mut g = state();
    if let Some(t) = find(&g, thread) {
        t.interrupted.store(true, Ordering::Relaxed);
        wake(&mut g, t.id);
    }
}

/// `Thread.isInterrupted` of a started thread, clearing it when `clear`.
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_thread_interrupted(thread: *mut u8, clear: i64) -> i64 {
    let g = state();
    let Some(t) = find(&g, thread) else {
        return 0;
    };
    let was = if clear != 0 {
        t.interrupted.swap(false, Ordering::Relaxed)
    } else {
        t.interrupted.load(Ordering::Relaxed)
    };
    i64::from(was)
}

/// `Thread.cvmBlocking`: why started thread `thread` is blocked
/// ([`RUNNING`] when it is not), -1 once it has ended.
///
/// # Safety
/// `thread` is a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_thread_blocking(thread: *mut u8) -> i64 {
    find(&state(), thread).map_or(-1, |t| i64::from(t.blocking.load(Ordering::Relaxed)))
}

/// `Unsafe.park(absolute, time)` (anchored entry `cvm_rt_park`): return
/// once the permit is available (consuming it), the thread is interrupted,
/// or the time passes (`time` 0 relative: no limit).
pub extern "C" fn park(_unsafe: *const u8, absolute: i64, time: i64) {
    let me = current();
    if me.permit.swap(false, Ordering::Relaxed) {
        return;
    }
    let deadline = if absolute != 0 {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            // Cast: milliseconds since 1970 fit an i64.
            .map_or(0, |d| d.as_millis() as i64);
        // Cast: a non-negative remainder.
        Some(Instant::now() + Duration::from_millis((time - now_ms).max(0) as u64))
    } else if time > 0 {
        // Cast: positive nanoseconds.
        Some(Instant::now() + Duration::from_nanos(time as u64))
    } else {
        None
    };
    if absolute != 0 || time >= 0 {
        let why = if deadline.is_some() {
            TIMED_WAITING
        } else {
            WAITING
        };
        let (_g, _) = block_until(me, deadline, why, None, |_| {
            me.permit.load(Ordering::Relaxed) || me.interrupted.load(Ordering::Relaxed)
        });
    }
    // An exchange, which what the caller reads next cannot pass: else a permit
    // given after that read could be lost here.
    me.permit.swap(false, Ordering::SeqCst);
}

/// `Unsafe.unpark(thread)`: make its permit available.
///
/// # Safety
/// `thread` is null or a live `java.lang.Thread`.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_unpark(_unsafe: *const u8, thread: *mut u8) {
    let mut g = state();
    if let Some(t) = find(&g, thread) {
        t.permit.store(true, Ordering::Relaxed);
        wake(&mut g, t.id);
    }
}

// ---------------------------------------------------------------- classes

/// Start initializing the class with state byte `state` (anchored entry
/// `cvm_rt_clinit_begin`): 0 when this thread must run it, 2 when there is
/// nothing to do (it is done, or this thread is already at it), 3 when it
/// has failed. Waits while another thread initializes the class.
///
/// # Safety
/// `state` is a class's state byte: 0 uninitialized, 1 in progress, 2 done,
/// 3 failed.
pub unsafe extern "C" fn clinit_begin(state: *const AtomicU8) -> i64 {
    let me = current();
    let at = state as usize;
    let (mut g, _) = block_until(me, None, RUNNING, None, |s| {
        match s.initializing.get_mut(&at) {
            Some(i) if i.owner != me.id => {
                i.waiters.push(me.id);
                false
            }
            _ => true,
        }
    });
    // SAFETY: caller contract; the image's own data.
    let state = unsafe { &*state };
    match state.load(Ordering::Relaxed) {
        0 => {
            state.store(1, Ordering::Relaxed);
            let i = Initializing {
                owner: me.id,
                waiters: Vec::new(),
            };
            g.initializing.insert(at, i);
            0
        }
        3 => 3,
        _ => 2,
    }
}

/// The initialization this thread began has ended in `outcome` (2 done, 3
/// failed).
///
/// # Safety
/// As [`clinit_begin`].
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_clinit_end(state: *const AtomicU8, outcome: i64) {
    let mut g = self::state();
    // SAFETY: caller contract.
    // Cast: 2 or 3.
    unsafe { (*state).store(outcome as u8, Ordering::Release) };
    if let Some(i) = g.initializing.remove(&(state as usize)) {
        for id in i.waiters {
            wake(&mut g, id);
        }
    }
}

/// Run this OS thread as a Java thread (tests).
#[cfg(test)]
pub(crate) fn attach_for_test() {
    let mut g = state();
    let t = register(&mut g, 0, true, false, 0, None);
    set_current(Arc::into_raw(t));
    drop(enter(g, current()));
}

/// End what [`attach_for_test`] began.
#[cfg(test)]
pub(crate) fn detach_for_test() {
    finish(current());
    set_current(std::ptr::null());
}

/// A thread with a given id and lock number (tests).
#[cfg(test)]
pub(crate) fn test_thread(id: u64, slot: u32) -> &'static JThread {
    let mut t = new_thread(id, 0, true, false, None);
    t.slot = slot;
    Box::leak(Box::new(t))
}

#[cfg(test)]
mod tests;
