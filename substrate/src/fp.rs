// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Java `float` and `double` semantics on raw bits, as images keep them: a
//! `float` is its IEEE bits in an `int` slot (sign-extended, like any
//! `int`), a `double` its bits in a `long` slot.
//!
//! Compiled code does `+ - * /` and negation inline; everything here is
//! what it calls ([`REM`], [`CONVERT`], [`COMPARE`]) and what the
//! build-time evaluator uses, so both share one definition. Opcodes are the
//! JVM's.

pub const REM: &str = "cvm_rt_fp_rem";
pub const CONVERT: &str = "cvm_rt_fp_convert";
pub const COMPARE: &str = "cvm_rt_fp_compare";

fn f(slot: i64) -> f32 {
    // Cast: the low 32 bits are the float's.
    f32::from_bits(slot as u32)
}

fn d(slot: i64) -> f64 {
    // Cast: bit pattern.
    f64::from_bits(slot as u64)
}

/// The `int` slot holding `x`.
pub fn f_slot(x: f32) -> i64 {
    // Cast: bit pattern, then sign-extended as every int slot is.
    i64::from(x.to_bits() as i32)
}

/// The `long` slot holding `x`.
pub fn d_slot(x: f64) -> i64 {
    // Cast: bit pattern.
    x.to_bits() as i64
}

/// `fadd`..`drem` (0x62..=0x73, float and double forms).
pub fn arith(op: u8, a: i64, b: i64) -> Option<i64> {
    let is_double = op & 1 == 1;
    Some(if is_double {
        let (a, b) = (d(a), d(b));
        d_slot(match op {
            0x63 => a + b,
            0x67 => a - b,
            0x6B => a * b,
            0x6F => a / b,
            // Rust's `%` is C's fmod, which is Java's drem.
            0x73 => a % b,
            _ => return None,
        })
    } else {
        let (a, b) = (f(a), f(b));
        f_slot(match op {
            0x62 => a + b,
            0x66 => a - b,
            0x6A => a * b,
            0x6E => a / b,
            0x72 => a % b,
            _ => return None,
        })
    })
}

/// `fneg` (0x76) / `dneg` (0x77): flips the sign bit, NaN included.
pub fn neg(op: u8, a: i64) -> i64 {
    if op == 0x76 {
        f_slot(-f(a))
    } else {
        d_slot(-d(a))
    }
}

/// `i2f`..`d2f` among 0x86..=0x90 (not `l2i`, 0x88). Rust's float-to-int
/// casts saturate and send NaN to 0, exactly as Java's do.
pub fn convert(op: u8, x: i64) -> Option<i64> {
    // Cast: an int slot's low 32 bits are the int.
    let i = x as i32;
    Some(match op {
        0x86 => f_slot(i as f32),
        0x87 => d_slot(f64::from(i)),
        0x89 => f_slot(x as f32),
        0x8A => d_slot(x as f64),
        0x8B => i64::from(f(x) as i32),
        0x8C => f(x) as i64,
        0x8D => d_slot(f64::from(f(x))),
        0x8E => i64::from(d(x) as i32),
        0x8F => d(x) as i64,
        0x90 => f_slot(d(x) as f32),
        _ => return None,
    })
}

/// `fcmpl`, `fcmpg`, `dcmpl`, `dcmpg` (0x95..=0x98): -1, 0 or 1; NaN gives
/// -1 for the `l` forms and 1 for the `g` forms.
pub fn compare(op: u8, a: i64, b: i64) -> Option<i64> {
    let order = match op {
        0x95 | 0x96 => f(a).partial_cmp(&f(b)),
        0x97 | 0x98 => d(a).partial_cmp(&d(b)),
        _ => return None,
    };
    Some(match order {
        Some(o) => o as i64,
        None if op == 0x95 || op == 0x97 => -1,
        None => 1,
    })
}

/// [`REM`]: `frem` / `drem` for compiled code.
#[no_mangle]
pub extern "C" fn cvm_rt_fp_rem(op: i64, a: i64, b: i64) -> i64 {
    // Cast: compiled code passes the opcode.
    arith(op as u8, a, b).unwrap_or(0)
}

/// [`CONVERT`]: the conversions compiled code does not inline.
#[no_mangle]
pub extern "C" fn cvm_rt_fp_convert(op: i64, x: i64) -> i64 {
    // Cast: as above.
    convert(op as u8, x).unwrap_or(0)
}

/// [`COMPARE`]: `fcmpl`..`dcmpg` for compiled code.
#[no_mangle]
pub extern "C" fn cvm_rt_fp_compare(op: i64, a: i64, b: i64) -> i64 {
    // Cast: as above.
    compare(op as u8, a, b).unwrap_or(0)
}

/// `Float.floatToRawIntBits` and friends: slots already hold the bits.
#[no_mangle]
pub extern "C" fn cvm_rt_same_bits(x: i64) -> i64 {
    x
}

#[cfg(test)]
mod tests;
