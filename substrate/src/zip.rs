// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! `java.util.zip.Deflater` and `Inflater` over zlib, as the JDK's own
//! natives (`aot/classlib/java/util/zip/CvmZip.java` has the rest).

use std::ffi::{c_char, c_int, c_void};

use libz_sys as z;

/// What a `Deflater` or `Inflater` holds. The first fields are read and
/// written by `CvmZip`.
#[repr(C)]
pub struct Stream {
    /// The last call's zlib status.
    status: i32,
    /// `Deflater`: the flush mode and the parameters to change first.
    flush: i32,
    params: i32,
    deflates: i32,
    /// zlib's text for the last error.
    message: *const c_char,
    /// Zero-initialized C memory, as zlib expects.
    stream: z::z_stream,
}

extern "C" {
    fn calloc(count: usize, size: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

/// zlib's window of 2^15 bytes, negative without its header and trailer.
fn window(nowrap: i64) -> c_int {
    if nowrap as i32 != 0 {
        -15
    } else {
        15
    }
}

fn create(deflates: i32, init: impl Fn(z::z_streamp) -> c_int) -> i64 {
    // SAFETY: zlib initializes zeroed memory of the right size.
    unsafe {
        let s = calloc(1, std::mem::size_of::<Stream>()).cast::<Stream>();
        if s.is_null() || init(std::ptr::addr_of_mut!((*s).stream)) != z::Z_OK {
            crate::gc::oom();
        }
        (*s).deflates = deflates;
        s as i64
    }
}

// Cast: a struct's size.
const SIZE: c_int = std::mem::size_of::<z::z_stream>() as c_int;

#[no_mangle]
pub extern "C" fn cvm_zip_deflater(level: i64, strategy: i64, nowrap: i64) -> i64 {
    let (level, strategy) = (level as c_int, strategy as c_int);
    create(1, |s| {
        // SAFETY: `create`'s stream. 8 is zlib's default memory level.
        unsafe {
            let version = z::zlibVersion();
            z::deflateInit2_(s, level, 8, window(nowrap), 8, strategy, version, SIZE)
        }
    })
}

#[no_mangle]
pub extern "C" fn cvm_zip_inflater(nowrap: i64) -> i64 {
    // SAFETY: `create`'s stream.
    create(0, |s| unsafe {
        z::inflateInit2_(s, window(nowrap), z::zlibVersion(), SIZE)
    })
}

/// Run the stream over the input at `from` and the output at `to` (an object,
/// or null, and an offset each); `lengths` is the input's times 2^32 and the
/// output's. Bytes read and, times 2^31, written; the status is in the stream.
///
/// # Safety
/// `s` is a stream and both sides address their lengths.
#[no_mangle]
pub unsafe extern "C" fn cvm_zip_run(
    s: *mut Stream,
    from: *const u8,
    from_at: i64,
    to: *mut u8,
    to_at: i64,
    lengths: i64,
) -> i64 {
    // SAFETY: caller contract. Casts: the two halves are non-negative ints.
    unsafe {
        let (input, output) = ((lengths >> 32) as u32, lengths as u32);
        let p = std::ptr::addr_of_mut!((*s).stream);
        (*p).next_in = from.wrapping_offset(from_at as isize).cast_mut();
        (*p).avail_in = input;
        (*p).next_out = to.wrapping_offset(to_at as isize);
        (*p).avail_out = output;
        (*s).status = if (*s).deflates == 0 {
            z::inflate(p, z::Z_SYNC_FLUSH)
        } else if (*s).params & 1 != 0 {
            z::deflateParams(p, (*s).params >> 3, (*s).params >> 1 & 3)
        } else {
            z::deflate(p, (*s).flush)
        };
        (*s).message = (*p).msg;
        i64::from(input - (*p).avail_in) | i64::from(output - (*p).avail_out) << 31
    }
}

/// # Safety
/// `s` is a stream and `from + at` addresses `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn cvm_zip_dictionary(s: *mut Stream, from: *const u8, at: i64, len: i64) {
    // SAFETY: caller contract.
    unsafe {
        let p = std::ptr::addr_of_mut!((*s).stream);
        let from = from.wrapping_offset(at as isize);
        (*s).status = if (*s).deflates == 0 {
            z::inflateSetDictionary(p, from, len as u32)
        } else {
            z::deflateSetDictionary(p, from, len as u32)
        };
    }
}

/// The stream's checksum (0), after a reset (1) or its end (2).
///
/// # Safety
/// `s` is a stream, gone after 2.
#[no_mangle]
pub unsafe extern "C" fn cvm_zip_control(s: *mut Stream, what: i64) -> i64 {
    // SAFETY: caller contract.
    unsafe {
        let p = std::ptr::addr_of_mut!((*s).stream);
        let deflates = (*s).deflates != 0;
        match what {
            0 => return (*p).adler as i64,
            1 if deflates => z::deflateReset(p),
            1 => z::inflateReset(p),
            _ => {
                if deflates {
                    z::deflateEnd(p);
                } else {
                    z::inflateEnd(p);
                }
                free(s.cast());
                0
            }
        };
    }
    0
}
