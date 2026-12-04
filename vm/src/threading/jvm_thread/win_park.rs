// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use std::time::Duration;

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        attrs: *mut core::ffi::c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> isize;
    fn SetEvent(handle: isize) -> i32;
    fn ResetEvent(handle: isize) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn CreateWaitableTimerExW(
        attrs: *mut core::ffi::c_void,
        name: *const u16,
        flags: u32,
        desired_access: u32,
    ) -> isize;
    fn SetWaitableTimer(
        timer: isize,
        due_time: *const i64,
        period: i32,
        routine: *mut core::ffi::c_void,
        arg: *mut core::ffi::c_void,
        resume: i32,
    ) -> i32;
    fn CancelWaitableTimer(timer: isize) -> i32;
    fn WaitForMultipleObjects(count: u32, handles: *const isize, wait_all: i32, millis: u32)
        -> u32;
}

const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
const INFINITE: u32 = 0xFFFF_FFFF;

/// `CRATONVM_WIN_HIRES_PARK=0` reverts every timed park to the condvar
/// path this module replaces (the pre-2026-08-29 behaviour).
pub(crate) fn enabled() -> bool {
    use std::sync::OnceLock;
    static G: OnceLock<bool> = OnceLock::new();
    *G.get_or_init(|| {
        cratonvm_types::flags::runtime_var_os("CRATONVM_WIN_HIRES_PARK")
            .map(|v| v != *"0")
            .unwrap_or(true)
    })
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
    fn timeEndPeriod(period: u32) -> u32;
}

/// HotSpot 25's Windows `HighResolutionInterval` (os_windows.cpp), held
/// around one wait (interpreter round i5 wave 109, lane L6,
/// `CRATONVM_SLEEP_HIGH_RESOLUTION_INTERVAL`, default off): a wait of
/// `millis` that is not a multiple of 10 raises the system timer
/// resolution to 1 ms (`timeBeginPeriod(1)`) and drops it again on drop
/// (`timeEndPeriod(1)`), as `PlatformEvent::park(jlong)` does for every
/// `Thread.sleep` and timed `Object.wait` there. It does not make the
/// wait itself more accurate (the high-resolution timer already is, see
/// the module comment): what it changes is the clock interrupt rate for
/// the wait's length, and with it how deep the idle processors sleep --
/// i.e. how fast a thread readied right after the sleep (the sleeper's
/// `unpark` of a parked peer) starts running.
pub(crate) struct HighResolutionInterval {
    raised: bool,
}

impl HighResolutionInterval {
    /// Raise the resolution for a wait of `millis` ms when HotSpot would
    /// (`millis % 10 != 0`).
    pub(crate) fn new(millis: u64) -> Self {
        if millis % 10 == 0 {
            return Self { raised: false };
        }
        // SAFETY: a documented winmm call with a constant argument;
        // `TIMERR_NOERROR` (0) means it must be paired with
        // `timeEndPeriod(1)`, which `Drop` does.
        let rc = unsafe { timeBeginPeriod(1) };
        Self { raised: rc == 0 }
    }
}

impl Drop for HighResolutionInterval {
    fn drop(&mut self) {
        if self.raised {
            // SAFETY: pairs the successful `timeBeginPeriod(1)` above.
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// Per-VM 1 ms timer resolution guard (`timeBeginPeriod(1)` /
/// `timeEndPeriod(1)`), matching the 1 ms resolution HotSpot 25's
/// `WatcherThread` holds via `HighResolutionInterval` for the VM's lifetime.
/// On Windows 10 2004+ / Windows 11 `timeBeginPeriod` is process-local and
/// reference-counted by `winmm`, so both `park_lazily` (`WaitOnAddress`)
/// and `wait_event_coarse` (`WaitForMultipleObjects`) wake on 1 ms ticks
/// instead of 15.625 ms ticks, and dropping the last `ThreadRegistry`
/// restores the process default.
pub(crate) struct VmTimerPeriod {
    raised: bool,
}

impl VmTimerPeriod {
    pub(crate) fn new() -> Self {
        if !cratonvm_types::flags::runtime_flag_default_on("CRATONVM_WIN_HIRES_PARK") {
            return Self { raised: false };
        }
        // SAFETY: documented winmm call; paired in `Drop` when `rc == 0`.
        let rc = unsafe { timeBeginPeriod(1) };
        Self { raised: rc == 0 }
    }
}

impl Drop for VmTimerPeriod {
    fn drop(&mut self) {
        if self.raised {
            // SAFETY: pairs the successful `timeBeginPeriod(1)` in `new`.
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// An auto-reset event for one `ParkState`, or 0 if it could not be made
/// (every caller then takes the condvar path).
pub(crate) fn create_wake_event() -> isize {
    if !enabled() {
        return 0;
    }
    // SAFETY: a documented Win32 call with a null security descriptor and
    // a null name; it only creates a kernel object and returns its handle.
    unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) }
}

/// Release a handle from `create_wake_event`.
pub(crate) fn close(handle: isize) {
    if handle != 0 {
        // SAFETY: `handle` came from `CreateEventW` above and is closed
        // exactly once, from `ParkState`'s `Drop`.
        unsafe { CloseHandle(handle) };
    }
}

/// Signal a parked thread's wake event. Since interpreter round i3 wave
/// 73 (lane L6; page
/// `i72-L6-windows-park-event-left-signalled-by-a-lazy-park-20261105`)
/// `ParkState` signals only while a parker is on the accurate path
/// (`ParkState::event_waiter`), and resets a signal that wait did not
/// consume, so a permit taken off the event path (the permit fast path,
/// the lazy running phase) no longer leaves the event set for the
/// thread's next timed park to wake on spuriously.
pub(crate) fn signal(handle: isize) {
    if handle != 0 {
        // SAFETY: `handle` is a live auto-reset event owned by the
        // `ParkState` this call reached through an `Arc`.
        unsafe { SetEvent(handle) };
    }
}

/// Clear a signal nobody consumed (interpreter round i3 wave 73, lane
/// L6): `ParkState::accurate_wait` after its wait ended on the timer, or
/// never started, while an `unpark` had signalled the event.
pub(crate) fn reset(handle: isize) {
    if handle != 0 {
        // SAFETY: as in `signal`: a live auto-reset event owned by the
        // `ParkState` the caller borrows.
        unsafe { ResetEvent(handle) };
    }
}

/// Test hook: is the event signalled now? Consumes the signal (an
/// auto-reset event), as a wait would.
#[cfg(test)]
pub(crate) fn is_signalled(handle: isize) -> bool {
    if handle == 0 {
        return false;
    }
    let handles = [handle];
    // SAFETY: a live event handle in a one-element array; a zero timeout
    // only polls.
    unsafe { WaitForMultipleObjects(1, handles.as_ptr(), 0, 0) == 0 }
}

thread_local! {
    /// One high-resolution timer per parking thread, reused across parks.
    /// `-1` means "not probed yet"; `0` means the OS refused one, so the
    /// probe runs once per thread and never again.
    static HIRES_TIMER: std::cell::Cell<isize> = const { std::cell::Cell::new(-1) };
}

/// This thread's high-resolution timer, or 0 if the OS has none.
fn timer() -> isize {
    HIRES_TIMER.with(|c| {
        let cached = c.get();
        if cached != -1 {
            return cached;
        }
        // SAFETY: documented Win32 call, null attributes and null name.
        let h = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null_mut(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        c.set(h);
        h
    })
}

/// How [`wait_until_reporting`] ended (interpreter round i3 wave 73, lane
/// L6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Woke {
    /// The accurate path is unavailable; nothing was waited on.
    Unavailable,
    /// The wake event was signalled (and the wait consumed the signal).
    Event,
    /// The timer fired (or the wait failed) without the event.
    Timer,
}

/// Wait until `dur` elapses or `wake_event` is signalled, whichever comes
/// first. Returns `false` when the accurate path is unavailable and the
/// caller must fall back to the condvar.
pub(crate) fn wait_until(wake_event: isize, dur: Duration) -> bool {
    wait_until_reporting(wake_event, dur) != Woke::Unavailable
}

/// [`wait_until`], saying which handle ended the wait, so a caller can
/// reset a signal the wait did not consume.
pub(crate) fn wait_until_reporting(wake_event: isize, dur: Duration) -> Woke {
    if wake_event == 0 || !enabled() {
        return Woke::Unavailable;
    }
    let timer = timer();
    if timer == 0 {
        return Woke::Unavailable;
    }
    // A negative due time is a RELATIVE interval in 100 ns units.
    let hundred_nanos = (dur.as_nanos() / 100).min(i64::MAX as u128) as i64;
    let due: i64 = -hundred_nanos.max(1);
    // SAFETY: `timer` is this thread's live timer handle and `due` points
    // at a live local for the duration of the call.
    let armed = unsafe {
        SetWaitableTimer(
            timer,
            &due,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    if armed == 0 {
        return Woke::Unavailable;
    }
    let handles = [wake_event, timer];
    // SAFETY: both handles are live for the call; `handles` is a valid
    // two-element array and the count matches.
    let which = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
    // SAFETY: same live timer handle; cancelling an already-signalled
    // timer is defined and leaves it unsignalled for the next park.
    unsafe { CancelWaitableTimer(timer) };
    // `WAIT_OBJECT_0 + 0`: the event (the lowest index wins when both are
    // signalled, and the auto-reset event is then consumed).
    if which == 0 {
        Woke::Event
    } else {
        Woke::Timer
    }
}

/// One wait of at most `millis` milliseconds on `wake_event` alone, at
/// the default system timer resolution: HotSpot 25's Windows
/// `Parker::park` (os_windows.cpp), whose one
/// `WaitForSingleObject(_ParkHandle, time)` neither uses a
/// high-resolution timer nor raises the timer resolution, so it ends on
/// a clock tick, possibly before `millis` have passed (interpreter round
/// i4 wave 99, lane L6; page `i98-L6-windows-parknanos-whole-milliseconds`).
/// `Woke::Unavailable` when there is no event (the caller then waits on
/// the condvar once instead). `millis` is capped below `INFINITE`.
pub(crate) fn wait_event_coarse(wake_event: isize, millis: u64) -> Woke {
    if wake_event == 0 {
        return Woke::Unavailable;
    }
    let millis = u32::try_from(millis)
        .unwrap_or(INFINITE - 1)
        .min(INFINITE - 1);
    let handles = [wake_event];
    // SAFETY: a live event handle in a one-element array; the count
    // matches and the timeout is finite.
    let which = unsafe { WaitForMultipleObjects(1, handles.as_ptr(), 0, millis) };
    if which == 0 {
        Woke::Event
    } else {
        Woke::Timer
    }
}

/// One untimed wait on `wake_event` alone: HotSpot 25's Windows
/// `Parker::park` with no deadline (`WaitForSingleObject(_ParkHandle,
/// INFINITE)`). Interpreter round i5 wave 107, lane L6
/// (`CRATONVM_PARK_UNTIMED_EVENT`). `Woke::Unavailable` when there is no
/// event or the wait FAILED (nothing was waited on: the caller falls back
/// to the condvar); `Woke::Timer` cannot come back from an infinite wait
/// otherwise (`WAIT_ABANDONED` is for mutexes), but is answered for any
/// other code so the caller re-checks and waits again.
pub(crate) fn wait_event_untimed(wake_event: isize) -> Woke {
    const WAIT_FAILED: u32 = 0xFFFF_FFFF;
    if wake_event == 0 {
        return Woke::Unavailable;
    }
    let handles = [wake_event];
    // SAFETY: a live event handle in a one-element array; the count
    // matches.
    let which = unsafe { WaitForMultipleObjects(1, handles.as_ptr(), 0, INFINITE) };
    match which {
        0 => Woke::Event,
        WAIT_FAILED => Woke::Unavailable,
        _ => Woke::Timer,
    }
}
