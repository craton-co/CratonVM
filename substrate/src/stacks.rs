// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Virtual-thread stacks and the switch between them (`threads`' carrier).
//!
//! Stacks are [`STACK`]-byte slots of large anonymous `MAP_NORESERVE`
//! reservations: one mapping per [`CHUNK_SLOTS`] stacks keeps the process
//! far below `vm.max_map_count`, and the kernel backs only the pages a
//! virtual thread touches, so a parked one costs its live frames. A freed
//! slot returns its pages (`MADV_DONTNEED`) and is reused. Slots have no
//! guard page: compiled code checks its stack limit at every entry
//! (`unwind`), which leaves [`unwind::STACK_RESERVE`] for the runtime.
//!
//! [`cvm_switch`] saves the callee-saved registers and stack pointer of the
//! running context and resumes another; a fresh stack starts in
//! `cvm_stack_start`, which calls the entry function with its argument.

use std::sync::Mutex;

/// Bytes of one virtual-thread stack (address space; pages on touch).
pub(crate) const STACK: usize = 1 << 20;
/// Stacks per reservation (64 GiB of address space).
const CHUNK_SLOTS: usize = 1 << 16;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const MAP_PRIVATE: i32 = 2;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_NORESERVE: i32 = 0x4000;
const MADV_DONTNEED: i32 = 4;
const MADV_NOHUGEPAGE: i32 = 15;

extern "C" {
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32;
    /// Save the running context's callee-saved registers and stack pointer
    /// in `*save`, then resume the context whose stack pointer is `to`.
    pub(crate) fn cvm_switch(save: *mut usize, to: usize);
    fn cvm_stack_start();
}

std::arch::global_asm!(
    ".globl cvm_switch",
    "cvm_switch:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "mov [rdi], rsp",
    "mov rsp, rsi",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
    // A fresh stack's first switch lands here with the entry in r13 and its
    // argument in r12; rbp is 0, which ends frame walks.
    ".globl cvm_stack_start",
    "cvm_stack_start:",
    "mov rdi, r12",
    "call r13",
    "ud2",
);

struct Arena {
    free: Vec<usize>,
    next: usize,
    end: usize,
}

static ARENA: Mutex<Arena> = Mutex::new(Arena {
    free: Vec::new(),
    next: 0,
    end: 0,
});

/// A stack's base (lowest address); its top is `base + STACK`. `None` when
/// the address space is exhausted.
pub(crate) fn alloc() -> Option<usize> {
    let mut a = ARENA.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(base) = a.free.pop() {
        return Some(base);
    }
    if a.next == a.end {
        let len = STACK * CHUNK_SLOTS;
        // SAFETY: a fresh anonymous mapping; nothing else refers to it.
        let p = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE,
                -1,
                0,
            )
        };
        // Cast: MAP_FAILED is (void *) -1.
        if p as isize == -1 || p.is_null() {
            return None;
        }
        // One touch must not back a 2 MiB huge page, two whole stacks.
        // SAFETY: the mapping just made; advice only.
        unsafe { madvise(p, len, MADV_NOHUGEPAGE) };
        a.next = p as usize;
        a.end = a.next + len;
    }
    let base = a.next;
    a.next += STACK;
    Some(base)
}

/// Return a stack no context runs on any more: its pages go back to the
/// kernel and the slot to the free list.
pub(crate) fn free(base: usize) {
    // SAFETY: `base` is a slot of this arena that nothing runs on.
    unsafe { madvise(base as *mut u8, STACK, MADV_DONTNEED) };
    ARENA
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .free
        .push(base);
}

/// Lay out a fresh context on the stack at `base` that, when switched to,
/// calls `entry(arg)`; the stack pointer to switch to. `entry` must never
/// return (it switches away for good).
pub(crate) fn prepare(base: usize, entry: extern "C" fn(usize), arg: usize) -> usize {
    let top = (base + STACK) & !15;
    // Popped by cvm_switch: r15, r14, r13 (entry), r12 (arg), rbx, rbp (0),
    // then `ret` to cvm_stack_start with rsp back at `top`.
    let words = [0, 0, entry as usize, arg, 0, 0, cvm_stack_start as usize];
    let sp = top - 8 * words.len();
    for (i, w) in words.iter().enumerate() {
        // SAFETY: inside the slot, below its top.
        unsafe { ((sp + 8 * i) as *mut usize).write(*w) };
    }
    sp
}

#[cfg(test)]
mod tests;
