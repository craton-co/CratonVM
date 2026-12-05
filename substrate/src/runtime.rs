// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Image entry, allocation, and the runtime helpers compiled code calls.
//! Each helper's link symbol is the `pub const` next to it; the builder
//! names helpers only through these constants.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::{Mutex, OnceLock};

use crate::gc::{self, ImageMeta};
use crate::image::{ImageHeader, HEADER_LEN};
use crate::layout::{
    array_shift, byte_array_object, string_bytes, string_object, string_parts, string_value,
    ARRAY_DATA_OFFSET, ARRAY_LEN_OFFSET, BYTE_ARRAY_ID, LATIN1, REF_ARRAY_ID, STRING_BYTES,
    STRING_ID, UTF16,
};

/// The compiled entry thunk: initializes the main class, runs `main(args)`,
/// and returns the exit status (1 after reporting an uncaught exception).
pub type JavaMain = extern "C" fn(args: *mut u8) -> i32;

pub const ENTRY: &str = "cvm_substrate_main";
/// The three allocating helpers are entered through the collector's frame
/// anchors (`gc.rs`), which is where these symbols are defined.
pub const ALLOC_OBJECT: &str = "cvm_rt_new";
pub const ALLOC_ARRAY: &str = "cvm_rt_new_array";
pub const CONCAT: &str = "cvm_rt_concat";
pub const CLONE_ARRAY: &str = "cvm_rt_clone_array";
pub const MULTI_ARRAY: &str = "cvm_rt_new_multi_array";
/// `athrow`: dispatch to the nearest matching handler (`unwind.rs`).
pub const THROW: &str = "cvm_rt_throw";

/// An object of `size` bytes (header included) whose class id is `class_id`
/// ([`ALLOC_OBJECT`]).
pub extern "C" fn new_object(size: u64, class_id: u64) -> *mut u8 {
    // Cast: sizes come from the image's own layouts.
    let p = gc::alloc(size as usize);
    // SAFETY: fresh, 8-aligned allocation of at least the header.
    unsafe { (p as *mut u32).write(class_id as u32) };
    p
}

fn array_bytes(count: i32, class_id: u32) -> usize {
    // Cast: count is non-negative; ids are array ids (`layout`).
    ARRAY_DATA_OFFSET as usize + ((count as usize) << array_shift(class_id).unwrap_or(3))
}

/// An array of `count` elements with array class id `class_id`
/// ([`ALLOC_ARRAY`]). Compiled code has already thrown
/// `NegativeArraySizeException` for a negative count.
///
/// # Safety
/// `count` is non-negative.
pub unsafe extern "C" fn new_array(count: i64, class_id: u64) -> *mut u8 {
    // Cast: compiled code passes a sign-extended int.
    let count = count as i32;
    let p = gc::alloc(array_bytes(count, class_id as u32));
    // SAFETY: fresh allocation holding the header.
    unsafe { init_array(p, count, class_id as u32) };
    p
}

/// `multianewarray` ([`MULTI_ARRAY`]): `dims` nested arrays whose counts
/// sit at `counts` as on the operand stack (innermost dimension first),
/// level `k` (outermost first) of class id `ids[k]`.
/// The whole tree is reserved at once, so no collection runs while parts of
/// it are held only here. Compiled code has thrown
/// `NegativeArraySizeException` for a negative count.
///
/// # Safety
/// `counts` holds `dims` (at least 1) non-negative sign-extended ints and
/// `ids` `dims` array class ids.
pub unsafe extern "C" fn new_multi_array(
    counts: *const i64,
    dims: i64,
    ids: *const u32,
) -> *mut u8 {
    // Cast: compiled code passes a small positive count and ints.
    let dims = dims as usize;
    // SAFETY: caller contract; outermost dimension first.
    let c: Vec<i32> = (0..dims)
        .map(|k| unsafe { counts.add(dims - 1 - k).read() } as i32)
        .collect();
    // SAFETY: caller contract.
    let level_ids: Vec<u32> = (0..dims).map(|k| unsafe { ids.add(k).read() }).collect();
    let id = |k: usize| level_ids[k];
    let mut total = 0usize;
    let mut arrays = 1usize;
    for (k, &n) in c.iter().enumerate() {
        let each = array_bytes(n, id(k)).next_multiple_of(8);
        total = total.saturating_add(arrays.saturating_mul(each));
        // Cast: n is non-negative.
        arrays = arrays.saturating_mul(n as usize);
    }
    gc::reserve(total);
    fn build(c: &[i32], k: usize, id: &dyn Fn(usize) -> u32) -> *mut u8 {
        let a = gc::bump(array_bytes(c[k], id(k)));
        // SAFETY: fresh, reserved allocation holding the array.
        unsafe { init_array(a, c[k], id(k)) };
        if k + 1 < c.len() {
            // Cast: counts are non-negative.
            for i in 0..c[k] as usize {
                let child = build(c, k + 1, id);
                // SAFETY: element i of a reference array of c[k] elements.
                unsafe { (a.add(ARRAY_DATA_OFFSET as usize + 8 * i) as *mut *mut u8).write(child) };
            }
        }
        a
    }
    build(&c, 0, &id)
}

/// # Safety
/// `p` is a fresh allocation of at least the array header.
unsafe fn init_array(p: *mut u8, count: i32, class_id: u32) {
    // SAFETY: caller contract.
    unsafe {
        (p as *mut u32).write(class_id);
        (p.add(ARRAY_LEN_OFFSET as usize) as *mut u32).write(count as u32);
    }
}

/// `array.clone()` ([`CLONE_ARRAY`]): `slot` holds the array and is a
/// collector root, so it is read again after the allocation.
///
/// # Safety
/// `slot` points at a live, non-null array reference.
pub unsafe extern "C" fn clone_array(slot: *const *const u8) -> *mut u8 {
    // SAFETY: caller contract.
    let (id, count) = unsafe {
        let a = slot.read();
        (
            (a as *const u32).read(),
            (a.add(ARRAY_LEN_OFFSET as usize) as *const i32).read(),
        )
    };
    let bytes = array_bytes(count, id);
    let p = gc::alloc(bytes);
    // SAFETY: the (possibly moved) original and the fresh copy both hold
    // `bytes`; the copy's mark word must start clear.
    unsafe {
        std::ptr::copy_nonoverlapping(slot.read(), p, bytes);
        (p.add(8) as *mut u64).write(0);
    }
    p
}

/// Heap bytes [`place_string`] takes for `text`.
fn string_space(text: &[u8]) -> usize {
    byte_array_object(&string_value(text).1).len() + STRING_BYTES
}

/// `Object.clone()` of a `Cloneable` object (`Object.cvmClone`, anchored
/// entry `cvm_rt_clone_object`): a shallow copy with a fresh mark word.
/// Null when making room ran a collection, which may have moved `o`: the
/// caller asks again and the room is there.
///
/// # Safety
/// `o` is a live, non-null object.
pub unsafe extern "C" fn clone_object(o: *const u8) -> *mut u8 {
    let classes = gc::Table(gc::meta().map_or(std::ptr::null(), |m| m.classes));
    // SAFETY: caller contract.
    let size = unsafe { gc::size_of(o, classes) };
    let collections = gc::collections();
    gc::reserve(size);
    if gc::collections() != collections {
        return std::ptr::null_mut();
    }
    let p = gc::bump(size);
    // SAFETY: both hold `size` bytes; the copy's mark word must start clear.
    unsafe {
        std::ptr::copy_nonoverlapping(o, p, size);
        (p.add(8) as *mut u64).write(0);
    }
    p
}

/// A string holding `text` (its `byte[]`, then the `String`), in space
/// already reserved.
fn place_string(text: &[u8]) -> *mut u8 {
    let (coder, value) = string_value(text);
    let arr = byte_array_object(&value);
    let a = gc::bump(arr.len());
    let s = gc::bump(STRING_BYTES);
    // SAFETY: `a` and `s` have room for their objects.
    unsafe {
        std::ptr::copy_nonoverlapping(arr.as_ptr(), a, arr.len());
        let obj = string_object(a as u64, coder);
        std::ptr::copy_nonoverlapping(obj.as_ptr(), s, STRING_BYTES);
    }
    s
}

/// A new string holding UTF-8 `text`; may collect.
pub(crate) fn new_string(text: &[u8]) -> *mut u8 {
    gc::reserve(string_space(text));
    place_string(text)
}

/// Text of a non-`String` concatenation argument of plan kind `kind`
/// (`I`, `J`, `Z`, `C`) held in an 8-byte slot as compiled code keeps it.
pub fn primitive_text(kind: u8, v: u64) -> Vec<u8> {
    match kind {
        b'J' => format!("{}", v as i64).into_bytes(),
        b'Z' => if v as i32 != 0 {
            &b"true"[..]
        } else {
            b"false"
        }
        .to_vec(),
        b'C' => char_bytes(v as u16),
        _ => format!("{}", v as i32).into_bytes(),
    }
}

/// Split a concatenation plan into its kinds and recipe.
pub fn split_plan(plan: &[u8]) -> (&[u8], &[u8]) {
    let split = plan.iter().position(|&b| b == 0).unwrap_or(plan.len());
    (&plan[..split], plan.get(split + 1..).unwrap_or(&[]))
}

/// The recipe with argument `i`'s text at its `\u{1}` marker.
pub fn splice(recipe: &[u8], args: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut next = args.iter();
    for &b in recipe {
        if b == 1 {
            out.extend_from_slice(next.next().map_or(&[][..], Vec::as_slice));
        } else {
            out.push(b);
        }
    }
    out
}

/// String concatenation planned at build time (`StringConcatFactory`)
/// ([`CONCAT`]).
///
/// `plan` is a string object: one kind byte per argument (`I` int, `J`
/// long, `Z` boolean, `C` char, `S` String), `\0`, then the recipe with
/// `\u{1}` marking each argument and constants already inlined. `args`
/// points at the arguments on the caller's operand stack, last argument
/// first. Every argument is read before the result is allocated, so a
/// collection during that allocation leaves no stale argument behind.
///
/// # Safety
/// `plan` is a string object; `args` holds one 8-byte slot per kind.
pub unsafe extern "C" fn concat(plan: *const u8, args: *const u64) -> *mut u8 {
    // SAFETY: caller contract.
    let plan = unsafe { string_bytes(plan) };
    let (kinds, recipe) = split_plan(&plan);
    let n = kinds.len();
    if recipe.is_ascii() {
        // SAFETY: caller contract.
        return unsafe { concat_ascii(kinds, recipe, args) };
    }
    let texts: Vec<Vec<u8>> = kinds
        .iter()
        .enumerate()
        .map(|(i, &k)| {
            // SAFETY: `n` slots were pushed; argument i is n-1-i slots up.
            let v = unsafe { args.add(n - 1 - i).read() };
            match k {
                // SAFETY: an `S` slot holds a string object or null.
                b'S' => unsafe { string_bytes(v as *const u8) }.to_vec(),
                k => primitive_text(k, v),
            }
        })
        .collect();
    new_string(&splice(recipe, &texts))
}

/// A concatenation argument: digits and other short text, or the chars of a
/// string.
enum Piece<'a> {
    Short([u8; 20], usize),
    Latin1(&'a [u8]),
    Utf16(&'a [u8]),
}

impl Piece<'_> {
    /// The argument of kind `kind` in slot `v`.
    ///
    /// # Safety
    /// An `S` slot holds a string object or null, which does not move while
    /// the piece is used.
    unsafe fn of(kind: u8, v: u64) -> Self {
        let mut buf = [0; 20];
        // Casts: an int slot's low half is the int, and digits fit a byte.
        let (number, negative) = match kind {
            b'J' => ((v as i64).unsigned_abs(), (v as i64) < 0),
            b'Z' if v as i32 != 0 => return Piece::Latin1(b"true"),
            b'Z' => return Piece::Latin1(b"false"),
            b'C' if v as u16 > 0xFF => {
                buf[..2].copy_from_slice(&(v as u16).to_le_bytes());
                return Piece::Short(buf, usize::MAX);
            }
            b'C' => {
                buf[19] = v as u8;
                return Piece::Short(buf, 19);
            }
            b'S' if v == 0 => return Piece::Latin1(b"null"),
            b'S' => {
                // SAFETY: caller contract.
                let (coder, value) = unsafe { string_parts(v as *const u8) };
                return if coder == LATIN1 {
                    Piece::Latin1(value)
                } else {
                    Piece::Utf16(value)
                };
            }
            _ => (u64::from((v as i32).unsigned_abs()), (v as i32) < 0),
        };
        let mut at = buf.len();
        let mut rest = number;
        while rest > 0 || at == buf.len() {
            at -= 1;
            buf[at] = b'0' + (rest % 10) as u8;
            rest /= 10;
        }
        if negative {
            at -= 1;
            buf[at] = b'-';
        }
        Piece::Short(buf, at)
    }

    /// Its chars as Latin-1 or UTF-16 bytes.
    fn chars(&self) -> (&[u8], bool) {
        match self {
            // One char beyond Latin-1.
            Piece::Short(b, usize::MAX) => (&b[..2], true),
            Piece::Short(b, at) => (&b[*at..], false),
            Piece::Latin1(b) => (b, false),
            Piece::Utf16(b) => (b, true),
        }
    }
}

/// [`concat`] with an ASCII recipe: measure, reserve, then write the string
/// in place, reading the arguments again as the reservation may move them.
///
/// # Safety
/// As [`concat`].
unsafe fn concat_ascii(kinds: &[u8], recipe: &[u8], args: *const u64) -> *mut u8 {
    let n = kinds.len();
    // SAFETY: caller contract; argument i is n-1-i slots up.
    let piece = |i: usize| unsafe { Piece::of(kinds[i], args.add(n - 1 - i).read()) };
    let mut chars = recipe.len() - recipe.iter().filter(|&&b| b == 1).count();
    let mut wide = false;
    for i in 0..n {
        let p = piece(i);
        let (b, w) = p.chars();
        chars += if w { b.len() / 2 } else { b.len() };
        wide |= w;
    }
    let bytes = chars << u32::from(wide);
    let array = (ARRAY_DATA_OFFSET as usize + bytes).next_multiple_of(8);
    gc::reserve(array + STRING_BYTES);
    let a = gc::bump(array);
    let s = gc::bump(STRING_BYTES);
    // SAFETY: `a` and `s` have room for their zeroed objects.
    let out = unsafe {
        (a as *mut u32).write(BYTE_ARRAY_ID);
        // Cast: string payloads are far below 2 GiB.
        (a.add(ARRAY_LEN_OFFSET as usize) as *mut u32).write(bytes as u32);
        let obj = string_object(a as u64, if wide { UTF16 } else { LATIN1 });
        std::ptr::copy_nonoverlapping(obj.as_ptr(), s, STRING_BYTES);
        std::slice::from_raw_parts_mut(a.add(ARRAY_DATA_OFFSET as usize), bytes)
    };
    let mut at = 0;
    let mut put = |b: &[u8], w: bool| {
        if w == wide {
            out[at..at + b.len()].copy_from_slice(b);
            at += b.len();
        } else {
            // Latin-1 chars in a UTF-16 string.
            for &c in b {
                out[at..at + 2].copy_from_slice(&[c, 0]);
                at += 2;
            }
        }
    };
    for (i, text) in recipe.split(|&b| b == 1).enumerate() {
        if i > 0 {
            let p = piece(i - 1);
            let (b, w) = p.chars();
            put(b, w);
        }
        put(text, false);
    }
    s
}

/// `c` in UTF-8; a lone surrogate is '?', as in HotSpot's encoder.
fn char_bytes(c: u16) -> Vec<u8> {
    char::decode_utf16([c])
        .next()
        .and_then(Result::ok)
        .unwrap_or('?')
        .to_string()
        .into_bytes()
}

/// The program's arguments: `argv[1..]` without the `-Xmx` options before the
/// program's own, which are applied.
///
/// # Safety
/// `argv` holds `argc` C strings that live as long as the process.
unsafe fn arguments(argc: i32, argv: *const *const u8) -> Vec<&'static [u8]> {
    let mut options = true;
    let mut out = Vec::new();
    // Cast: a count.
    for i in 1..argc.max(1) as usize {
        // SAFETY: caller contract.
        let arg = unsafe { std::ffi::CStr::from_ptr(argv.add(i).read().cast()) }.to_bytes();
        let heap = arg.strip_prefix(b"-Xmx").filter(|_| options);
        options &= heap.is_some() || arg.starts_with(b"-D");
        let Some(heap) = heap else {
            out.push(arg);
            continue;
        };
        let heap = String::from_utf8_lossy(heap);
        match crate::process::size_option(&heap) {
            // HotSpot's least.
            Some(bytes) if bytes >= 2 << 20 => gc::set_max_heap(bytes),
            size => {
                let what = match size {
                    Some(_) => "Too small maximum heap".to_string(),
                    None => format!("Invalid maximum heap size: -Xmx{heap}"),
                };
                let _ = writeln!(std::io::stderr(), "Error: {what}");
                std::process::exit(1);
            }
        }
    }
    out
}

/// Build `String[] args`, reserving all of it first so no collection runs
/// while the array is only held here.
fn java_args(args: &[&[u8]]) -> *mut u8 {
    // Cast: the system allows far fewer than i32::MAX arguments.
    let n = args.len() as i32;
    // `String[]`, or `Object[]` without image tables (tests).
    let id = gc::meta()
        .map(|m| m.string_array_id as u32)
        .filter(|&id| id != 0)
        .unwrap_or(REF_ARRAY_ID);
    let total = array_bytes(n, id).next_multiple_of(8)
        + args.iter().map(|a| string_space(a)).sum::<usize>();
    gc::reserve(total);
    let arr = gc::bump(array_bytes(n, id));
    // SAFETY: fresh allocation holding the header.
    unsafe { init_array(arr, n, id) };
    for (i, arg) in args.iter().enumerate() {
        let s = place_string(arg);
        // SAFETY: element i of an n-element reference array.
        unsafe { (arr.add(ARRAY_DATA_OFFSET as usize + 8 * i) as *mut *mut u8).write(s) };
    }
    arr
}

/// Entry called by the image's C `main`.
///
/// # Safety
/// `header` points at the image's `.craton.header` section, `meta` at its
/// collector tables; `argv` holds `argc` C strings.
#[no_mangle]
pub unsafe extern "C" fn cvm_substrate_main(
    argc: i32,
    argv: *const *const u8,
    header: *const u8,
    java_main: JavaMain,
    meta: *const ImageMeta,
) -> i32 {
    // SAFETY: caller contract; the section is at least HEADER_LEN bytes.
    let bytes = unsafe { std::slice::from_raw_parts(header, HEADER_LEN) };
    if let Err(e) = ImageHeader::decode(bytes) {
        let _ = writeln!(std::io::stderr(), "Error: {e}");
        return 1;
    }
    gc::install(meta);
    let signals = gc::meta().map_or(0, |m| m.signals);
    crate::process::prepare(signals != 0);
    // SAFETY: forwarded caller contract.
    let args = unsafe { arguments(argc, argv) };
    // This frame is within a few KiB of the stack top.
    let limit = crate::unwind::main_stack_limit(&argc as *const i32 as usize);
    crate::threads::init_main(limit);
    let references = gc::meta().map_or(0, |m| m.reference_handler);
    for start in [references, signals].into_iter().filter(|&s| s != 0) {
        // SAFETY: the builder's `CvmReference.start()` or `CvmSignals.start()`,
        // which take nothing.
        unsafe { crate::unwind::cvm_call_java(start, 0, &crate::threads::current().ctx) };
    }
    // SAFETY: forwarded caller contract.
    let status = unsafe {
        crate::unwind::cvm_call_java(
            java_main as usize,
            java_args(&args) as usize,
            &crate::threads::current().ctx,
        )
    };
    // HotSpot's DestroyJavaVM: non-daemon threads run to their end.
    crate::threads::await_non_daemon();
    if let Some(shutdown) = gc::meta().map(|m| m.shutdown).filter(|&s| s != 0) {
        // SAFETY: the builder's `Shutdown.shutdown()`, which takes nothing.
        unsafe { crate::unwind::cvm_call_java(shutdown, 0, &crate::threads::current().ctx) };
    }
    status
}

/// The strings `String.intern` has returned that are not constants, by
/// contents. They are objects like others: the collector updates the table and
/// takes out what nothing else refers to ([`keep_interned`]).
static INTERNED: Mutex<BTreeMap<(u8, Vec<u8>), usize>> = Mutex::new(BTreeMap::new());

/// Keep the interned strings whose place `now` tells, 0 for those that are gone.
pub(crate) fn keep_interned(now: impl Fn(usize) -> usize) {
    let mut table = INTERNED.lock().unwrap_or_else(|p| p.into_inner());
    table.retain(|_, s| {
        *s = now(*s);
        *s != 0
    });
}

/// `String.intern()`: the canonical string equal to `s`: the image's constant,
/// as `"ab".intern() == "ab"`, or the first such string that was interned.
///
/// # Safety
/// `s` is a non-null string object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_intern(s: *const u8) -> *const u8 {
    // SAFETY: caller contract; this thread is running, so `s` does not move.
    let (coder, value) = unsafe { string_parts(s) };
    let table: &[u64] = match gc::meta().filter(|m| !m.literals.is_null()) {
        // SAFETY: the builder's table: a count, then string addresses.
        Some(meta) => unsafe {
            std::slice::from_raw_parts(meta.literals.add(1), meta.literals.read() as usize)
        },
        None => &[],
    };
    // SAFETY: the table holds string objects.
    if let Some(constant) = unsafe { image_constant(table, (coder, value)) } {
        return constant;
    }
    let mut table = INTERNED.lock().unwrap_or_else(|p| p.into_inner());
    *table.entry((coder, value.to_vec())).or_insert(s as usize) as *const u8
}

/// The image's string constant equal to `key`, by binary search of `table`,
/// which the builder sorts by `(coder, value)` (`Heap::literal_table`).
///
/// # Safety
/// `table` holds addresses of string objects.
unsafe fn image_constant(table: &[u64], key: (u8, &[u8])) -> Option<*const u8> {
    // SAFETY: caller contract.
    let i = table
        .binary_search_by(|&c| unsafe { string_parts(c as *const u8) }.cmp(&key))
        .ok()?;
    Some(table[i] as *const u8)
}

/// Uncaught exception: HotSpot's report on stderr, exit status 1.
pub(crate) fn die_uncaught(exception: &[u8], frame: Option<&[u8]>) -> ! {
    let mut text = b"Exception in thread \"main\" ".to_vec();
    text.extend_from_slice(exception);
    if let Some(frame) = frame {
        text.extend_from_slice(b"\n\tat ");
        text.extend_from_slice(frame);
    }
    text.push(b'\n');
    let _ = std::io::stderr().write_all(&text);
    let _ = std::io::stderr().flush();
    std::process::exit(1)
}

#[cfg(test)]
mod tests;
