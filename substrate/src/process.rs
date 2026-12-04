// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! What the process asks of the system before any Java code runs: how much
//! memory there is, how many files it may open, and the signals that end it.

use std::path::Path;

/// The memory this process may use: the machine's, or less where its control
/// groups (a container) limit it.
pub(crate) fn memory() -> usize {
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
    let machine = read("/proc/meminfo")
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<usize>().ok())
        .map_or(4 << 30, |kb| kb * 1024);
    group_memory(Path::new("/sys/fs/cgroup"), &read("/proc/self/cgroup"))
        .map_or(machine, |m| m.min(machine))
}

/// The least memory limit of the control groups `/proc/self/cgroup` lists as
/// `groups`, and of those they are in, under their mount point `root`.
fn group_memory(root: &Path, groups: &str) -> Option<usize> {
    let mut limits = Vec::new();
    for line in groups.lines() {
        let mut parts = line.splitn(3, ':').skip(1);
        let (Some(kinds), Some(group)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (root, file) = if kinds.is_empty() {
            (root.to_path_buf(), "memory.max")
        } else if kinds.split(',').any(|k| k == "memory") {
            (root.join("memory"), "memory.limit_in_bytes")
        } else {
            continue;
        };
        for dir in Path::new(group.trim_start_matches('/')).ancestors() {
            let limit = std::fs::read_to_string(root.join(dir).join(file)).ok();
            // "max" is no limit.
            limits.extend(limit.and_then(|l| l.trim().parse::<usize>().ok()));
        }
    }
    limits.into_iter().min()
}

/// The size an option like `-Xmx64m` gives.
pub(crate) fn size_option(value: &str) -> Option<usize> {
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let shift = match &value[digits.len()..] {
        "" => 0,
        "k" | "K" => 10,
        "m" | "M" => 20,
        "g" | "G" => 30,
        "t" | "T" => 40,
        _ => return None,
    };
    digits.parse::<usize>().ok()?.checked_mul(1 << shift)
}

#[cfg(target_os = "linux")]
mod linux {
    extern "C" {
        fn signal(number: i32, handler: usize) -> usize;
        fn pthread_sigmask(how: i32, set: *const [u64; 16], old: *mut [u64; 16]) -> i32;
        fn getrlimit(which: i32, limit: *mut [u64; 2]) -> i32;
        fn setrlimit(which: i32, limit: *const [u64; 2]) -> i32;
        fn _exit(status: i32) -> !;
    }

    const IGNORED: usize = 1;
    /// `SIGHUP`, `SIGINT` and `SIGTERM`, which end a JVM in an orderly way.
    const ENDING: [i32; 3] = [1, 2, 15];

    extern "C" fn end(signal: i32) {
        // SAFETY: allowed in a signal handler.
        unsafe { _exit(128 + signal) }
    }

    /// Prepare the process as HotSpot does. With `hooks`, the signals that end
    /// it are left to `CvmSignals`, which runs the shutdown hooks; every later
    /// thread inherits that. Called before any other thread runs.
    pub(crate) fn prepare(hooks: bool) {
        let mut waited = [0u64; 16];
        // SAFETY: plain calls with valid arguments; the sets are glibc's 128 bytes.
        unsafe {
            // Writing to a closed socket or pipe is an IOException, not the end.
            signal(13, IGNORED);
            for s in ENDING {
                // Ignored signals, as under nohup, stay ignored. A handler also
                // ends a container's first process, which has no default action.
                if signal(s, end as *const () as usize) == IGNORED {
                    signal(s, IGNORED);
                } else {
                    waited[0] |= 1 << (s - 1);
                }
            }
            if hooks {
                // SIG_BLOCK
                pthread_sigmask(0, &waited, std::ptr::null_mut());
            }
            // RLIMIT_NOFILE: as many open files as the process may have.
            let mut files = [0; 2];
            if getrlimit(7, &mut files) == 0 && files[0] < files[1] {
                files[0] = files[1];
                setrlimit(7, &files);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::prepare;

#[cfg(not(target_os = "linux"))]
pub(crate) fn prepare(_hooks: bool) {}

#[cfg(test)]
mod tests;
