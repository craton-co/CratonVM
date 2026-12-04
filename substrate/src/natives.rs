// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Statically linked natives an image may call, and their link symbols.
//!
//! [`NATIVES`] is the single table: the builder maps a call site to its row
//! index (`NativeMethodId`) and the row's `symbol`; the functions below are
//! those symbols.
//!
//! Strings use the [`crate::layout`] string object format.

use std::ffi::c_void;

pub struct NativeDesc {
    pub class: &'static str,
    pub name: &'static str,
    pub descriptor: &'static str,
    pub symbol: &'static str,
}

const fn unsafe_native(
    name: &'static str,
    descriptor: &'static str,
    symbol: &'static str,
) -> NativeDesc {
    NativeDesc {
        class: "jdk/internal/misc/Unsafe",
        name,
        descriptor,
        symbol,
    }
}

pub const NATIVES: &[NativeDesc] = &[
    // Image class library natives (`cratonvm-aot` classlib); `unwind.rs`.
    NativeDesc {
        class: "java/lang/Throwable",
        name: "cvmBacktrace",
        descriptor: "()[I",
        symbol: "cvm_rt_backtrace",
    },
    NativeDesc {
        class: "java/lang/Throwable",
        name: "cvmMethodPart",
        descriptor: "(II)Ljava/lang/Object;",
        symbol: "cvm_rt_method_part",
    },
    NativeDesc {
        class: "java/lang/Throwable",
        name: "cvmClassName",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/String;",
        symbol: "cvm_rt_class_name",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmIdentityHash",
        descriptor: "(Ljava/lang/Object;)I",
        symbol: "cvm_rt_identity_hash",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "nanoTime",
        descriptor: "()J",
        symbol: "cvm_rt_nano_time",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "currentTimeMillis",
        descriptor: "()J",
        symbol: "cvm_rt_current_time_millis",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmArrayKind",
        descriptor: "(Ljava/lang/Object;)I",
        symbol: "cvm_rt_array_kind",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmArrayLength",
        descriptor: "(Ljava/lang/Object;)I",
        symbol: "cvm_rt_array_length",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmCopy",
        descriptor: "(Ljava/lang/Object;ILjava/lang/Object;II)V",
        symbol: "cvm_rt_array_copy",
    },
    // Float and double values already sit in slots as their bits.
    NativeDesc {
        class: "java/lang/Float",
        name: "floatToRawIntBits",
        descriptor: "(F)I",
        symbol: "cvm_rt_same_bits",
    },
    NativeDesc {
        class: "java/lang/Float",
        name: "intBitsToFloat",
        descriptor: "(I)F",
        symbol: "cvm_rt_same_bits",
    },
    NativeDesc {
        class: "java/lang/Double",
        name: "doubleToRawLongBits",
        descriptor: "(D)J",
        symbol: "cvm_rt_same_bits",
    },
    NativeDesc {
        class: "java/lang/Double",
        name: "longBitsToDouble",
        descriptor: "(J)D",
        symbol: "cvm_rt_same_bits",
    },
    NativeDesc {
        class: "java/lang/Runtime",
        name: "availableProcessors",
        descriptor: "()I",
        symbol: "cvm_rt_available_processors",
    },
    NativeDesc {
        class: "jdk/internal/misc/Unsafe",
        name: "cvmStatics",
        descriptor: "()J",
        symbol: "cvm_rt_statics",
    },
    NativeDesc {
        class: "java/lang/ref/Reference",
        name: "getAndClearReferencePendingList",
        descriptor: "()Ljava/lang/ref/Reference;",
        symbol: "cvm_rt_take_references",
    },
    NativeDesc {
        class: "java/lang/ref/Reference",
        name: "hasReferencePendingList",
        descriptor: "()Z",
        symbol: "cvm_rt_has_references",
    },
    NativeDesc {
        class: "java/lang/ref/Reference",
        name: "waitForReferencePendingList",
        descriptor: "()V",
        symbol: "cvm_rt_wait_references",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmGc",
        descriptor: "()V",
        symbol: "cvm_rt_gc",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmHeap",
        descriptor: "(I)J",
        symbol: "cvm_rt_heap_size",
    },
    NativeDesc {
        class: "java/util/zip/CvmZip",
        name: "deflater",
        descriptor: "(IIZ)J",
        symbol: "cvm_zip_deflater",
    },
    NativeDesc {
        class: "java/util/zip/CvmZip",
        name: "inflater",
        descriptor: "(Z)J",
        symbol: "cvm_zip_inflater",
    },
    NativeDesc {
        class: "java/util/zip/CvmZip",
        name: "run",
        descriptor: "(JLjava/lang/Object;JLjava/lang/Object;JJ)J",
        symbol: "cvm_zip_run",
    },
    NativeDesc {
        class: "java/util/zip/CvmZip",
        name: "dictionary",
        descriptor: "(JLjava/lang/Object;JI)V",
        symbol: "cvm_zip_dictionary",
    },
    NativeDesc {
        class: "java/util/zip/CvmZip",
        name: "control",
        descriptor: "(JI)J",
        symbol: "cvm_zip_control",
    },
    // Threads and monitors (`threads`).
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmEnter",
        descriptor: "(Ljava/lang/Object;)V",
        symbol: "cvm_rt_monitor_enter",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmExit",
        descriptor: "(Ljava/lang/Object;)Z",
        symbol: "cvm_rt_monitor_exit",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmWait",
        descriptor: "(Ljava/lang/Object;J)I",
        symbol: "cvm_rt_wait",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmNotify",
        descriptor: "(Ljava/lang/Object;Z)Z",
        symbol: "cvm_rt_notify",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmCurrent",
        descriptor: "()Ljava/lang/Thread;",
        symbol: "cvm_rt_thread_current",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmSetCurrent",
        descriptor: "(Ljava/lang/Thread;)V",
        symbol: "cvm_rt_thread_set_current",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmStart",
        descriptor: "(Ljava/lang/Thread;ZZ)V",
        symbol: "cvm_rt_thread_start",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmSleep",
        descriptor: "(J)Z",
        symbol: "cvm_rt_sleep",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmYield",
        descriptor: "()V",
        symbol: "cvm_rt_yield",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmInterrupt",
        descriptor: "(Ljava/lang/Thread;)V",
        symbol: "cvm_rt_thread_interrupt",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmIsInterrupted",
        descriptor: "(Ljava/lang/Thread;Z)Z",
        symbol: "cvm_rt_thread_interrupted",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmStartVirtual",
        descriptor: "(Ljava/lang/Thread;Z)V",
        symbol: "cvm_rt_vthread_start",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmBlocking",
        descriptor: "(Ljava/lang/Thread;)I",
        symbol: "cvm_rt_thread_blocking",
    },
    NativeDesc {
        class: "java/lang/Thread",
        name: "cvmHoldsLock",
        descriptor: "(Ljava/lang/Object;)Z",
        symbol: "cvm_rt_holds_lock",
    },
    unsafe_native(
        "getReference",
        "(Ljava/lang/Object;J)Ljava/lang/Object;",
        "cvm_unsafe_get_long",
    ),
    unsafe_native(
        "putReference",
        "(Ljava/lang/Object;JLjava/lang/Object;)V",
        "cvm_unsafe_put_ref",
    ),
    unsafe_native(
        "compareAndSetInt",
        "(Ljava/lang/Object;JII)Z",
        "cvm_unsafe_cas_int",
    ),
    unsafe_native(
        "compareAndExchangeInt",
        "(Ljava/lang/Object;JII)I",
        "cvm_unsafe_cae_int",
    ),
    unsafe_native(
        "getAndSetInt",
        "(Ljava/lang/Object;JI)I",
        "cvm_unsafe_gas_int",
    ),
    unsafe_native(
        "compareAndSetLong",
        "(Ljava/lang/Object;JJJ)Z",
        "cvm_unsafe_cas_long",
    ),
    unsafe_native(
        "compareAndExchangeLong",
        "(Ljava/lang/Object;JJJ)J",
        "cvm_unsafe_cae_long",
    ),
    unsafe_native(
        "getAndSetLong",
        "(Ljava/lang/Object;JJ)J",
        "cvm_unsafe_gas_long",
    ),
    unsafe_native(
        "compareAndSetReference",
        "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Z",
        "cvm_unsafe_cas_ref",
    ),
    unsafe_native(
        "compareAndExchangeReference",
        "(Ljava/lang/Object;JLjava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
        "cvm_unsafe_cae_ref",
    ),
    unsafe_native(
        "getAndSetReference",
        "(Ljava/lang/Object;JLjava/lang/Object;)Ljava/lang/Object;",
        "cvm_unsafe_gas_ref",
    ),
    unsafe_native(
        "getAndAddInt",
        "(Ljava/lang/Object;JI)I",
        "cvm_unsafe_gaa_int",
    ),
    unsafe_native(
        "getAndAddLong",
        "(Ljava/lang/Object;JJ)J",
        "cvm_unsafe_gaa_long",
    ),
    unsafe_native("fullFence", "()V", "cvm_unsafe_full_fence"),
    unsafe_native("allocateMemory", "(J)J", "cvm_unsafe_allocate"),
    unsafe_native("reallocateMemory", "(JJ)J", "cvm_unsafe_reallocate"),
    unsafe_native("freeMemory", "(J)V", "cvm_unsafe_free"),
    unsafe_native(
        "setMemory",
        "(Ljava/lang/Object;JJB)V",
        "cvm_unsafe_set_memory",
    ),
    unsafe_native(
        "copyMemory",
        "(Ljava/lang/Object;JLjava/lang/Object;JJ)V",
        "cvm_unsafe_copy_memory",
    ),
    NativeDesc {
        class: "jdk/internal/misc/CvmSys",
        name: "call0",
        descriptor: "(JJJJJJ)J",
        symbol: "cvm_rt_syscall",
    },
    NativeDesc {
        class: "jdk/internal/misc/CvmSys",
        name: "block0",
        descriptor: "(JJJJJJ)J",
        symbol: "cvm_rt_syscall_blocking",
    },
    NativeDesc {
        class: "jdk/internal/misc/CvmSys",
        name: "mmap",
        descriptor: "(JJJJJ)J",
        symbol: "cvm_rt_mmap",
    },
    NativeDesc {
        class: "java/net/CvmInet",
        name: "cvmLookup",
        descriptor: "(JJI)I",
        symbol: "cvm_rt_lookup",
    },
    NativeDesc {
        class: "java/lang/System",
        name: "cvmExit",
        descriptor: "(I)V",
        symbol: "cvm_rt_exit",
    },
    unsafe_native("park", "(ZJ)V", "cvm_rt_park"),
    unsafe_native("unpark", "(Ljava/lang/Object;)V", "cvm_rt_unpark"),
    // `jdk.internal.misc.Unsafe` substitute; one symbol per width.
    unsafe_native("getByte", "(Ljava/lang/Object;J)B", "cvm_unsafe_get_byte"),
    unsafe_native("putByte", "(Ljava/lang/Object;JB)V", "cvm_unsafe_put_byte"),
    unsafe_native("getShort", "(Ljava/lang/Object;J)S", "cvm_unsafe_get_short"),
    unsafe_native(
        "putShort",
        "(Ljava/lang/Object;JS)V",
        "cvm_unsafe_put_short",
    ),
    unsafe_native(
        "getShortUnaligned",
        "(Ljava/lang/Object;J)S",
        "cvm_unsafe_get_short",
    ),
    unsafe_native(
        "putShortUnaligned",
        "(Ljava/lang/Object;JS)V",
        "cvm_unsafe_put_short",
    ),
    unsafe_native("getChar", "(Ljava/lang/Object;J)C", "cvm_unsafe_get_char"),
    unsafe_native("putChar", "(Ljava/lang/Object;JC)V", "cvm_unsafe_put_char"),
    unsafe_native(
        "getCharUnaligned",
        "(Ljava/lang/Object;J)C",
        "cvm_unsafe_get_char",
    ),
    unsafe_native(
        "putCharUnaligned",
        "(Ljava/lang/Object;JC)V",
        "cvm_unsafe_put_char",
    ),
    unsafe_native("getInt", "(Ljava/lang/Object;J)I", "cvm_unsafe_get_int"),
    unsafe_native("putInt", "(Ljava/lang/Object;JI)V", "cvm_unsafe_put_int"),
    unsafe_native(
        "getIntUnaligned",
        "(Ljava/lang/Object;J)I",
        "cvm_unsafe_get_int",
    ),
    unsafe_native(
        "putIntUnaligned",
        "(Ljava/lang/Object;JI)V",
        "cvm_unsafe_put_int",
    ),
    unsafe_native("getLong", "(Ljava/lang/Object;J)J", "cvm_unsafe_get_long"),
    unsafe_native("putLong", "(Ljava/lang/Object;JJ)V", "cvm_unsafe_put_long"),
    unsafe_native(
        "getLongUnaligned",
        "(Ljava/lang/Object;J)J",
        "cvm_unsafe_get_long",
    ),
    unsafe_native(
        "putLongUnaligned",
        "(Ljava/lang/Object;JJ)V",
        "cvm_unsafe_put_long",
    ),
    NativeDesc {
        class: "java/lang/String",
        name: "intern",
        descriptor: "()Ljava/lang/String;",
        symbol: "cvm_rt_intern",
    },
    NativeDesc {
        class: "java/lang/Class",
        name: "cvmNewArray",
        descriptor: "(II)Ljava/lang/Object;",
        symbol: "cvm_rt_new_array",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmClone",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Object;",
        symbol: "cvm_rt_clone_object",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmClassOf",
        descriptor: "(Ljava/lang/Object;)Ljava/lang/Class;",
        symbol: "cvm_rt_class_of",
    },
    NativeDesc {
        class: "java/lang/Object",
        name: "cvmIdentityHash",
        descriptor: "(Ljava/lang/Object;)I",
        symbol: "cvm_rt_identity_hash",
    },
    NativeDesc {
        class: "java/lang/ClassCastException",
        name: "cvmMessage",
        descriptor: "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/String;",
        symbol: "cvm_rt_cast_message",
    },
];

/// Row index of `class.name descriptor`, if the substrate links it.
pub fn native_id(class: &str, name: &str, descriptor: &str) -> Option<u32> {
    NATIVES
        .iter()
        .position(|n| n.class == class && n.name == name && n.descriptor == descriptor)
        // Cast: the table has a handful of rows.
        .map(|i| i as u32)
}

#[cfg(test)]
mod tests;

/// `System.cvmArrayKind(Object)`: the array class id of `o`, -1 for a
/// non-array.
///
/// # Safety
/// `o` is a live object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_array_kind(o: *const u8) -> i64 {
    // SAFETY: caller contract.
    let id = unsafe { (o as *const u32).read() };
    if crate::layout::is_ref_array(id) {
        // Every reference array is one kind; System.arraycopy checks the
        // element types itself.
        i64::from(crate::layout::REF_ARRAY_ID)
    } else if crate::layout::array_shift(id).is_some() {
        i64::from(id)
    } else {
        -1
    }
}

/// `System.cvmArrayLength(Object)`.
///
/// # Safety
/// `o` is a live array.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_array_length(o: *const u8) -> i64 {
    // SAFETY: caller contract.
    i64::from(unsafe { (o.add(crate::layout::ARRAY_LEN_OFFSET as usize) as *const i32).read() })
}

/// `System.cvmCopy(...)`: overlap-safe copy of `length` elements; the
/// caller has checked kinds and bounds.
///
/// # Safety
/// `src` and `dest` are live arrays of the same kind with the ranges in
/// bounds.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_array_copy(
    src: *const u8,
    src_pos: i64,
    dest: *mut u8,
    dest_pos: i64,
    length: i64,
) {
    use crate::layout::{array_shift, ARRAY_DATA_OFFSET};
    // SAFETY: caller contract; positions and length are non-negative ints.
    unsafe {
        let shift = array_shift((src as *const u32).read()).unwrap_or(3);
        let data = ARRAY_DATA_OFFSET as usize;
        std::ptr::copy(
            src.add(data + ((src_pos as usize) << shift)),
            dest.add(data + ((dest_pos as usize) << shift)),
            (length as usize) << shift,
        );
    }
}

/// `Object.cvmIdentityHash(Object)`: a nonzero 31-bit value, made on first
/// use and kept in bits 8.. of the mark word, which collections copy with
/// the object (bit 0 marks a forwarded from-space copy only).
///
/// # Safety
/// `o` is a live object.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_identity_hash(o: *mut u8) -> i64 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEED: AtomicU32 = AtomicU32::new(0x2545_F491);
    // SAFETY: caller contract; the mark word is at offset 8.
    let mark = unsafe { &*(o.add(8) as *const std::sync::atomic::AtomicU64) };
    // Bits 8..39 hold the hash; bits 40.. a lock (`monitors`).
    const HASH: u64 = 0x7FFF_FFFF << 8;
    let mut now = mark.load(Ordering::Relaxed);
    if now & HASH == 0 {
        // Marsaglia xorshift, as HotSpot's default identity hash.
        let mut x = SEED.load(Ordering::Relaxed);
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        SEED.store(x, Ordering::Relaxed);
        let hash = u64::from((x & 0x7FFF_FFFF).max(1)) << 8;
        // The first thread's hash stays.
        while now & HASH == 0 {
            match mark.compare_exchange_weak(now, now | hash, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => now |= hash,
                Err(changed) => now = changed,
            }
        }
    }
    // Cast: 31 bits.
    ((now & HASH) >> 8) as i64
}

/// `Unsafe.get*` / `put*` (`jdk.internal.misc.Unsafe` substitute): the
/// value at byte `offset` of `o`, or at address `offset` when `o` is null.
/// Values arrive and leave in 64-bit slots as compiled code keeps them
/// (sub-int values sign- or zero-extended per their Java type).
macro_rules! unsafe_access {
    ($($get:ident, $put:ident, $t:ty, $ext:ty);* $(;)?) => {$(
        /// # Safety
        /// `o + offset` addresses a live `$t` (Unsafe's own contract).
        #[no_mangle]
        pub unsafe extern "C" fn $get(_unsafe: *const u8, o: *const u8, offset: i64) -> i64 {
            // SAFETY: caller contract; x86-64 allows unaligned loads.
            // Cast: the Java value widened as its type is.
            unsafe { i64::from(o.wrapping_offset(offset as isize).cast::<$t>().read_unaligned() as $ext) }
        }

        /// # Safety
        /// As for the getter.
        #[no_mangle]
        pub unsafe extern "C" fn $put(_unsafe: *const u8, o: *mut u8, offset: i64, x: i64) {
            // SAFETY: caller contract.
            unsafe {
                if is_field(o) {
                    // A field slot holds the value widened as its type is.
                    // Cast: truncate to the Java type, then widen.
                    at(o, offset).cast::<i64>().write_unaligned(x as $t as $ext);
                } else {
                    // Cast: truncation recovers the Java value.
                    o.wrapping_offset(offset as isize).cast::<$t>().write_unaligned(x as $t)
                }
            }
        }
    )*};
}

unsafe_access! {
    cvm_unsafe_get_byte, cvm_unsafe_put_byte, i8, i64;
    cvm_unsafe_get_short, cvm_unsafe_put_short, i16, i64;
    cvm_unsafe_get_char, cvm_unsafe_put_char, u16, i64;
    cvm_unsafe_get_int, cvm_unsafe_put_int, i32, i64;
    cvm_unsafe_get_long, cvm_unsafe_put_long, i64, i64;
}

/// `System.nanoTime()`: a monotonic clock, as HotSpot uses on Linux.
#[no_mangle]
pub extern "C" fn cvm_rt_nano_time() -> i64 {
    use std::sync::OnceLock;
    use std::time::Instant;
    // shortcut: an arbitrary origin (the first call) rather than boot time;
    // nanoTime values are only meaningful as differences.
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = *ORIGIN.get_or_init(Instant::now);
    // Cast: an image runs far less than 292 years.
    origin.elapsed().as_nanos() as i64
}

/// `System.currentTimeMillis()`: milliseconds since the Unix epoch.
#[no_mangle]
pub extern "C" fn cvm_rt_current_time_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        // Cast: milliseconds since 1970 fit an i64 for 292 million years.
        .map_or(0, |d| d.as_millis() as i64)
}

/// Whether `o + offset` is an instance field slot: fields are 8-byte slots
/// holding ints sign-extended (chars zero-extended), so sub-long stores
/// there write the whole slot; arrays and raw memory hold their width.
///
/// # Safety
/// `o` is null or a live object.
unsafe fn is_field(o: *const u8) -> bool {
    // SAFETY: caller contract.
    !o.is_null() && crate::layout::array_shift(unsafe { (o as *const u32).read() }).is_none()
}

/// The address of `o + offset` (or `offset` itself for null `o`).
fn at(o: *const u8, offset: i64) -> *mut u8 {
    // Cast: an offset into the object.
    o.wrapping_offset(offset as isize) as *mut u8
}

/// Read an int (4 bytes) or long (8 bytes) as compiled code keeps it.
///
/// # Safety
/// `o + offset` addresses a live value of that width.
unsafe fn read(o: *const u8, offset: i64, long: bool) -> i64 {
    // SAFETY: caller contract.
    unsafe {
        if long {
            at(o, offset).cast::<i64>().read_unaligned()
        } else {
            i64::from(at(o, offset).cast::<i32>().read_unaligned())
        }
    }
}

/// Write an int or long; an int into a field fills the sign-extended slot.
///
/// # Safety
/// As [`read`].
unsafe fn write(o: *const u8, offset: i64, long: bool, x: i64) {
    // SAFETY: caller contract.
    unsafe {
        if long || is_field(o) {
            // Cast: the slot holds the int sign-extended.
            let v = if long { x } else { i64::from(x as i32) };
            at(o, offset).cast::<i64>().write_unaligned(v);
        } else {
            // Cast: truncation recovers the int.
            at(o, offset).cast::<i32>().write_unaligned(x as i32);
        }
    }
}

/// Atomically replace the int or long at `o + offset` by `f` of it (`None`
/// leaves it); what was there.
///
/// # Safety
/// As [`read`]; the value is aligned.
unsafe fn update(o: *const u8, offset: i64, long: bool, f: impl Fn(i64) -> Option<i64>) -> i64 {
    use std::sync::atomic::{AtomicI32, AtomicI64, Ordering::SeqCst};
    // SAFETY: caller contract; a field slot is 8 bytes.
    unsafe {
        if long || is_field(o) {
            let a = &*at(o, offset).cast::<AtomicI64>();
            let mut now = a.load(SeqCst);
            while let Some(x) = f(now) {
                // Cast: the slot holds an int sign-extended.
                let x = if long { x } else { i64::from(x as i32) };
                match a.compare_exchange_weak(now, x, SeqCst, SeqCst) {
                    Ok(_) => break,
                    Err(changed) => now = changed,
                }
            }
            now
        } else {
            let a = &*at(o, offset).cast::<AtomicI32>();
            let mut now = a.load(SeqCst);
            while let Some(x) = f(i64::from(now)) {
                // Cast: truncation recovers the int.
                match a.compare_exchange_weak(now, x as i32, SeqCst, SeqCst) {
                    Ok(_) => break,
                    Err(changed) => now = changed,
                }
            }
            i64::from(now)
        }
    }
}

/// Whether slot values `a` and `b` are the same long, or the same int.
fn same(a: i64, b: i64, long: bool) -> bool {
    // Cast: an int is its slot's low half.
    if long {
        a == b
    } else {
        a as i32 == b as i32
    }
}

macro_rules! unsafe_atomics {
    ($($cas:ident, $cae:ident, $gas:ident, $long:expr);* $(;)?) => {$(
        /// # Safety
        /// `o + offset` addresses a live value (Unsafe's contract).
        #[no_mangle]
        pub unsafe extern "C" fn $cas(_u: *const u8, o: *const u8, offset: i64, expected: i64, x: i64) -> i64 {
            // SAFETY: caller contract.
            i64::from(same(unsafe { $cae(_u, o, offset, expected, x) }, expected, $long))
        }

        /// # Safety
        /// As above.
        #[no_mangle]
        pub unsafe extern "C" fn $cae(_u: *const u8, o: *const u8, offset: i64, expected: i64, x: i64) -> i64 {
            // SAFETY: caller contract.
            unsafe { update(o, offset, $long, |now| same(now, expected, $long).then_some(x)) }
        }

        /// # Safety
        /// As above.
        #[no_mangle]
        pub unsafe extern "C" fn $gas(_u: *const u8, o: *const u8, offset: i64, x: i64) -> i64 {
            // SAFETY: caller contract.
            unsafe { update(o, offset, $long, |_| Some(x)) }
        }
    )*};
}

unsafe_atomics! {
    cvm_unsafe_cas_int, cvm_unsafe_cae_int, cvm_unsafe_gas_int, false;
    cvm_unsafe_cas_long, cvm_unsafe_cae_long, cvm_unsafe_gas_long, true;
    cvm_unsafe_cas_ref, cvm_unsafe_cae_ref, cvm_unsafe_gas_ref, true;
}

/// `Unsafe.getAndAddInt`.
///
/// # Safety
/// `o + offset` addresses a live int.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_gaa_int(
    _u: *const u8,
    o: *const u8,
    offset: i64,
    delta: i64,
) -> i64 {
    // SAFETY: caller contract; `update` wraps the sum to an int.
    unsafe { update(o, offset, false, |now| Some(now.wrapping_add(delta))) }
}

/// `Unsafe.getAndAddLong`.
///
/// # Safety
/// `o + offset` addresses a live long.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_gaa_long(
    _u: *const u8,
    o: *const u8,
    offset: i64,
    delta: i64,
) -> i64 {
    // SAFETY: caller contract.
    unsafe { update(o, offset, true, |now| Some(now.wrapping_add(delta))) }
}

/// `Unsafe.fullFence()`: on x86-64 the other fences need no instruction.
#[no_mangle]
pub extern "C" fn cvm_unsafe_full_fence(_u: *const u8) {
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// `Unsafe.putReference`: a reference is one 8-byte word.
///
/// # Safety
/// `o + offset` addresses a live reference slot.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_put_ref(_u: *const u8, o: *const u8, offset: i64, x: i64) {
    // SAFETY: caller contract.
    unsafe { write(o, offset, true, x) }
}

extern "C" {
    fn malloc(size: usize) -> *mut c_void;
    fn realloc(p: *mut c_void, size: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

/// `Unsafe.allocateMemory`.
#[no_mangle]
pub extern "C" fn cvm_unsafe_allocate(_u: *const u8, bytes: i64) -> i64 {
    // SAFETY: any size is valid. Cast: sizes are non-negative.
    unsafe { malloc(bytes.max(1) as usize) as i64 }
}

/// `Unsafe.reallocateMemory`.
///
/// # Safety
/// `p` is 0 or from `allocateMemory`.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_reallocate(_u: *const u8, p: i64, bytes: i64) -> i64 {
    // SAFETY: caller contract. Cast: as above.
    unsafe { realloc(p as *mut c_void, bytes.max(1) as usize) as i64 }
}

/// `Unsafe.freeMemory`.
///
/// # Safety
/// `p` is 0 or from `allocateMemory`.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_free(_u: *const u8, p: i64) {
    // SAFETY: caller contract.
    unsafe { free(p as *mut c_void) }
}

/// `Unsafe.setMemory`.
///
/// # Safety
/// `o + offset` addresses `bytes` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_set_memory(
    _u: *const u8,
    o: *const u8,
    offset: i64,
    bytes: i64,
    value: i64,
) {
    // SAFETY: caller contract. Casts: a byte and a non-negative size.
    unsafe { at(o, offset).write_bytes(value as u8, bytes as usize) }
}

/// `Unsafe.copyMemory`.
///
/// # Safety
/// Both sides address `bytes` bytes.
#[no_mangle]
pub unsafe extern "C" fn cvm_unsafe_copy_memory(
    _u: *const u8,
    from: *const u8,
    from_offset: i64,
    to: *const u8,
    to_offset: i64,
    bytes: i64,
) {
    // SAFETY: caller contract. Cast: a non-negative size.
    unsafe { std::ptr::copy(at(from, from_offset), at(to, to_offset), bytes as usize) }
}

/// System call `nr` (`CvmSys.call0`): its result, or minus the error number.
///
/// # Safety
/// The arguments are valid for the call.
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_syscall(nr: i64, a: i64, b: i64, c: i64, d: i64, e: i64) -> i64 {
    // SAFETY: caller contract.
    unsafe { syscall(nr, [a, b, c, d, e, 0]) }
}

/// `CvmSys.mmap`: map part of a file anywhere.
///
/// # Safety
/// As [`cvm_rt_syscall`].
#[no_mangle]
pub unsafe extern "C" fn cvm_rt_mmap(
    length: i64,
    protection: i64,
    flags: i64,
    fd: i64,
    offset: i64,
) -> i64 {
    // SAFETY: caller contract; the kernel picks free addresses.
    unsafe { syscall(9, [0, length, protection, flags, fd, offset]) }
}

/// # Safety
/// The arguments are valid for system call `nr`.
unsafe fn syscall(nr: i64, args: [i64; 6]) -> i64 {
    let [a, b, c, d, e, f] = args;
    let result: i64;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    // SAFETY: caller contract; the kernel keeps all registers but these.
    unsafe {
        std::arch::asm!(
            "syscall",
            inlateout("rax") nr => result,
            in("rdi") a,
            in("rsi") b,
            in("rdx") c,
            in("r10") d,
            in("r8") e,
            in("r9") f,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack)
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = (nr, a, b, c, d, e, f);
        result = -38; // ENOSYS
    }
    result
}

/// [`cvm_rt_syscall`] for one that may wait (anchored entry
/// `cvm_rt_syscall_blocking`): other threads can collect meanwhile, so the
/// arguments address no heap objects.
///
/// # Safety
/// As [`cvm_rt_syscall`].
pub unsafe extern "C" fn syscall_blocking(nr: i64, a: i64, b: i64, c: i64, d: i64, e: i64) -> i64 {
    // SAFETY: caller contract.
    crate::threads::outside(|| unsafe { cvm_rt_syscall(nr, a, b, c, d, e) })
}

/// `CvmInet.cvmLookup` (anchored entry `cvm_rt_lookup`): the IPv4 addresses of
/// the host the C string `name` names, at `to`; how many, at most `most`.
///
/// # Safety
/// `name` is a C string and `to` has room for `most` addresses.
pub unsafe extern "C" fn lookup(name: *const std::ffi::c_char, to: *mut [u8; 4], most: i64) -> i64 {
    use std::net::{SocketAddr, ToSocketAddrs};
    // SAFETY: caller contract.
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
    let found: Vec<SocketAddr> = crate::threads::outside(|| {
        (name.as_ref(), 0)
            .to_socket_addrs()
            .map(|a| a.collect())
            .unwrap_or_default()
    });
    let mut addresses: Vec<[u8; 4]> = found
        .iter()
        .filter_map(|a| match a {
            SocketAddr::V4(a) => Some(a.ip().octets()),
            SocketAddr::V6(_) => None,
        })
        .collect();
    addresses.dedup();
    let mut count = 0;
    for a in addresses
        .into_iter()
        .take(usize::try_from(most).unwrap_or(0))
    {
        // SAFETY: caller contract.
        unsafe { to.add(count).write(a) };
        count += 1;
    }
    // Cast: at most `most`.
    count as i64
}

/// `System.cvmExit`: end the process.
#[no_mangle]
pub extern "C" fn cvm_rt_exit(status: i64) {
    // Cast: an int.
    std::process::exit(status as i32)
}

/// `Unsafe.cvmStatics()`: where the image's static fields are.
#[no_mangle]
pub extern "C" fn cvm_rt_statics() -> i64 {
    // Cast: an address.
    crate::gc::meta().map_or(0, |m| m.statics as i64)
}

/// `Runtime.availableProcessors()`: the CPUs this process may use.
#[no_mangle]
pub extern "C" fn cvm_rt_available_processors(_runtime: *const u8) -> i64 {
    std::thread::available_parallelism().map_or(1, |n| i64::try_from(n.get()).unwrap_or(1))
}
