// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Exception dispatch, stack-trace capture, and the class-library natives
//! that need the image tables.
//!
//! Throwing walks the compiled frames (the same `rbp` chain and frame table
//! the collector uses). Each frame's return address gives its function and
//! bytecode index; the function's handler table, in exception-table order,
//! gives the first handler whose bytecode range covers that index and whose
//! catch class range holds the exception's class id. The frame is resumed at
//! the handler with only the exception on its operand stack. Compiled code
//! keeps nothing in callee-saved registers but `rbp`, so restoring `rbp` and
//! `rsp` restores the frame. The entry function catches everything, so a
//! throw always finds a handler.

use crate::frames::{Line, METHOD_PARTS, NO_PART};
use crate::gc::{self, ImageMeta, Table};
use crate::layout::{string_bytes, ARRAY_DATA_OFFSET, CLASS_NAME_OFFSET, INT_ARRAY_ID, STRING_ID};
use crate::runtime::die_uncaught;
use crate::threads::{current, Context};
use std::sync::atomic::Ordering;

/// Stack kept free below the limit for throwing: the factory, the
/// `Throwable` constructor, trace capture and the unwinder.
const STACK_RESERVE: usize = 256 << 10;

/// HotSpot's `MaxJavaStackTraceDepth`.
const MAX_TRACE_DEPTH: usize = 1024;

/// The main thread's maximum stack size: the soft `RLIMIT_STACK`, 8 MiB
/// when unlimited or unknown.
fn stack_size() -> usize {
    std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|l| {
            l.lines()
                .find(|x| x.starts_with("Max stack size"))
                .and_then(|x| x.split_whitespace().nth(3)?.parse::<usize>().ok())
        })
        .unwrap_or(8 << 20)
}

/// The stack limit for the thread running main, whose stack top is about
/// `top`.
pub(crate) fn main_stack_limit(top: usize) -> usize {
    limit_below(top, stack_size())
}

/// The limit of a stack of `size` bytes whose top is about `top`.
pub(crate) fn limit_below(top: usize, size: usize) -> usize {
    top.saturating_sub(size) + STACK_RESERVE
}

extern "C" {
    /// Continue at `pc` in the frame `fp` with `rsp = sp` and `exception`
    /// pushed as its operand stack, in thread context `ctx` (`global_asm`
    /// below).
    fn cvm_rt_resume(fp: usize, sp: usize, pc: usize, exception: *mut u8, ctx: *const Context)
        -> !;
    /// Call compiled function `entry(arg)` in thread context `ctx`, which
    /// compiled code keeps in `r15`, keeping the callee-saved
    /// registers: compiled code leaves them alone, but resuming a handler
    /// skips the runtime frames that had saved them. All Rust calls into
    /// Java go through here.
    pub(crate) fn cvm_call_java(entry: usize, arg: usize, ctx: *const Context) -> i32;
    /// Enter compiled function `entry()`, which does not return, as if the
    /// compiled frame anchored at `(sp, fp)` had called it in place of the
    /// runtime.
    pub(crate) fn cvm_enter_java(entry: usize, sp: usize, fp: usize, ctx: *const Context) -> !;
}

#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".globl cvm_rt_resume",
    "cvm_rt_resume:",
    "mov rbp, rdi",
    "mov rsp, rsi",
    "push rcx",
    "mov r15, r8",
    "jmp rdx",
    ".globl cvm_enter_java",
    "cvm_enter_java:",
    "mov rsp, rsi",
    "mov rbp, rdx",
    "mov r15, rcx",
    "jmp rdi",
    ".globl cvm_call_java",
    "cvm_call_java:",
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 8",
    "mov rax, rdi",
    "mov rdi, rsi",
    "mov r15, rdx",
    "call rax",
    "add rsp, 8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret",
);

fn tables() -> &'static ImageMeta {
    gc::meta().unwrap_or_else(|| die_uncaught(b"java.lang.InternalError: no image tables", None))
}

/// `athrow` and the exception factories (anchored entry `cvm_rt_throw`).
///
/// # Safety
/// `exception` is a live `Throwable`; called from compiled code.
pub unsafe extern "C" fn throw(exception: *mut u8) -> ! {
    let meta = tables();
    // SAFETY: a live object starts with its class id.
    let class = unsafe { (exception as *const u32).read() };
    let handlers = Table(meta.handlers);
    let mut target = None;
    // SAFETY: called through the anchored entry from compiled code.
    unsafe {
        gc::walk_frames(meta, |f| {
            let bci = f.site.bci;
            if let Some((frame_bytes, h)) = handlers.find(f.site.function) {
                let base = h[0] as usize;
                for e in h[1..].chunks_exact(5) {
                    let covers = e[0] <= bci && bci < e[1];
                    let catches = class.wrapping_sub(e[3] as u32) < e[4] as u32;
                    if covers && catches {
                        target = Some((f.fp, f.fp - frame_bytes as usize, base + e[2] as usize));
                        return false;
                    }
                }
            }
            true
        });
    }
    let ctx = &current().ctx;
    ctx.limit
        .store(ctx.armed.load(Ordering::Relaxed), Ordering::Relaxed);
    match target {
        // SAFETY: the frame is live and the handler expects exactly this.
        Some((fp, sp, off)) => unsafe {
            cvm_rt_resume(fp, sp, meta.text as usize + off, exception, ctx)
        },
        None => die_uncaught(
            b"java.lang.InternalError: no handler for an exception",
            None,
        ),
    }
}

/// `Throwable.cvmBacktrace()`: the method ([`Line::method`]) and the line of
/// each visible frame, innermost first, as an `int[]` (anchored entry
/// `cvm_rt_backtrace`). Leading `Throwable` constructor and
/// `fillInStackTrace` frames are dropped, as HotSpot's are.
pub extern "C" fn backtrace() -> *mut u8 {
    let mut lines: Vec<Line> = Vec::new();
    // SAFETY: called through the anchored entry from compiled code.
    unsafe {
        gc::walk_frames(tables(), |f| {
            let skipped = usize::from(lines.is_empty() && f.site.throwable_init);
            lines.extend(f.site.lines().skip(skipped));
            lines.len() < MAX_TRACE_DEPTH
        });
    }
    lines.truncate(MAX_TRACE_DEPTH);
    // Cast: a stack has far fewer than i32::MAX frames.
    // SAFETY: a non-negative count.
    let arr = unsafe { crate::runtime::new_array(2 * lines.len() as i64, u64::from(INT_ARRAY_ID)) };
    for (i, l) in lines.into_iter().enumerate() {
        // SAFETY: elements 2i and 2i + 1 of that array.
        unsafe {
            (arr.add(ARRAY_DATA_OFFSET as usize + 8 * i) as *mut [u32; 2])
                .write_unaligned([l.method, l.line])
        };
    }
    arr
}

/// `Throwable.cvmMethodPart(int method, int part)`: one of the
/// [`METHOD_PARTS`] objects that describe a method, or null.
#[no_mangle]
pub extern "C" fn cvm_rt_method_part(method: i32, part: i32) -> *const u8 {
    debug_assert!((part as usize) < METHOD_PARTS);
    let heap = tables().heap_ro;
    // SAFETY: `method` is from `cvmBacktrace`.
    match unsafe {
        (heap.add(method as usize) as *const u32)
            .add(part as usize)
            .read()
    } {
        NO_PART => std::ptr::null(),
        // SAFETY: the offset of a string there.
        at => unsafe { heap.add(at as usize) },
    }
}

/// The class-name string object of `object`'s class.
fn class_of(meta: &ImageMeta, object: *const u8) -> *const u8 {
    // SAFETY: a live object starts with its class id; the class table has
    // a row for every id the image uses.
    unsafe {
        let id = u64::from((object as *const u32).read());
        let table = meta.class_table;
        if table.is_null() || id >= table.read() {
            return std::ptr::null();
        }
        (table as *const u8).add(table.add(1 + id as usize).read() as usize)
    }
}

/// The name string of `object`'s class.
fn class_name(meta: &ImageMeta, object: *const u8) -> *const u8 {
    let class = class_of(meta, object);
    if class.is_null() {
        return class;
    }
    // SAFETY: a Class object's `name` slot holds a string.
    unsafe { (class.add(CLASS_NAME_OFFSET) as *const *const u8).read() }
}

/// `Object.cvmClassOf(Object)`: `object.getClass()`.
///
/// # Safety
/// `object` is a live object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_class_of(object: *const u8) -> *const u8 {
    class_of(tables(), object)
}

/// `Throwable.cvmClassName(Object)`: `getClass().getName()`.
///
/// # Safety
/// `object` is a live object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_class_name(object: *const u8) -> *const u8 {
    class_name(tables(), object)
}

/// HotSpot's `ClassCastException` message for `object` cast to `target`.
pub fn cast_text(class: &[u8], target: &[u8]) -> String {
    // An array is in its element class's module; primitive arrays and
    // java.* classes are java.base's.
    let module = |n: &[u8]| -> &'static str {
        let dims = n.iter().take_while(|&&b| b == b'[').count();
        let element = if dims > 0 && n.get(dims) == Some(&b'L') {
            &n[dims + 1..]
        } else {
            n
        };
        if element.starts_with(b"java.") || (dims > 0 && n.get(dims) != Some(&b'L')) {
            "in module java.base of loader 'bootstrap'"
        } else {
            "in unnamed module of loader 'app'"
        }
    };
    let (n, t) = (
        String::from_utf8_lossy(class),
        String::from_utf8_lossy(target),
    );
    let detail = if module(class) == module(target) {
        format!("{n} and {t} are {}", module(class))
    } else {
        format!("{n} is {}; {t} is {}", module(class), module(target))
    };
    format!("class {n} cannot be cast to class {t} ({detail})")
}

/// `ClassCastException.cvmMessage(Object, String)` (anchored entry
/// `cvm_rt_cast_message`).
///
/// # Safety
/// `object` is a live object and `target` a string object.
pub unsafe extern "C" fn cast_message(object: *const u8, target: *const u8) -> *mut u8 {
    let meta = tables();
    // SAFETY: caller contract.
    let (id, target) = unsafe { ((object as *const u32).read(), string_bytes(target).to_vec()) };
    let name = if id == STRING_ID {
        b"java.lang.String".to_vec()
    } else {
        // SAFETY: a names-table string object or null.
        unsafe { string_bytes(class_name(meta, object)) }.to_vec()
    };
    let text = cast_text(&name, &target);
    crate::runtime::new_string(text.as_bytes())
}

#[cfg(test)]
mod tests;
