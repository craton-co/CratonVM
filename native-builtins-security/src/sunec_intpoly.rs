// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Native intrinsic for the SunEC P-256 Montgomery field multiply/square —
//! `sun.security.util.math.intpoly.MontgomeryIntegerPolynomialP256.{mult,square}`.
//!
//! These two methods dominate EC keygen/sign/verify time: a single keygen pays a
//! one-time generator-table precompute (`Secp256R1GeneratorMontgomeryMultiplier
//! .<clinit>`) that calls them hundreds of thousands of times, and every ECDHE /
//! ECDSA operation of a TLS 1.3 handshake runs its point arithmetic on them.
//! `mult` is an `@IntrinsicCandidate` in JDK 25 (HotSpot's
//! `_intpoly_montgomeryMult_P256`, AVX-512 IFMA); `square` is `mult(a, a, r)`.
//!
//! ## Exact by transcription (SBR wave 5, lane bigint, 2026-09-29)
//!
//! The Rust body is the JDK 25 Java body of `mult`, statement for statement:
//! the same five unrolled rows, the same `Math.unsignedMultiplyHigh` splits at
//! 52 bits, the same `long` arithmetic wrapping, the same final one-modulus
//! subtraction and constant-time mask select. It therefore returns the JDK's
//! limbs for EVERY input, not only for canonical ones.
//!
//! The previous body decoded the limbs to a `num-bigint` value, reduced
//! `a*b*R^-1 mod p` and re-encoded canonically. That equals the Java body only
//! when the inputs are canonical field elements, and the argument for it
//! (`MAX_ADDS = 0`, so every stored element is reduced) did not cover the
//! Java body's own contract: `SbrW5Bigint.java` (3,000 random,
//! any-64-bit and edge-limb calls each for `mult` and `square`) measured its
//! hash different from HotSpot 25.0.4+7 running the Java body (`-Xint`, and C2
//! with the intrinsic disabled) on both methods, and a `BigUint` allocation per
//! call. Exceptions are the Java body's too: `a`, `b` are read in full
//! (`a[0..5)`, then `b[0..5)`) before `r[0..5)` is stored, so a short `a`/`b`
//! throws `Index i out of bounds for length i` with nothing written, a short
//! `r` keeps the stores below its length, and a null array gets HotSpot's
//! helpful-NPE text naming the JDK parameter (`"a"`, `"b"`, `"r"`).

use cratonvm_native_api::{NativeContext, NativeMethodRegistry};
use cratonvm_types::error::{MethodCallFailed, MethodCallResult, RuntimeError};
use cratonvm_types::{ObjectRef, Value};

const CLASS: &str = "sun/security/util/math/intpoly/MontgomeryIntegerPolynomialP256";
const NUM_LIMBS: usize = 5;
const BITS_PER_LIMB: u32 = 52;
const LIMB_MASK: i64 = (1i64 << BITS_PER_LIMB) - 1;

/// `MontgomeryIntegerPolynomialP256.modulus` (the P-256 prime in 52-bit limbs).
const MODULUS: [i64; NUM_LIMBS] = [
    0x000f_ffff_ffff_ffff,
    0x0000_0fff_ffff_ffff,
    0x0000_0000_0000_0000,
    0x0000_0010_0000_0000,
    0x0000_ffff_ffff_0000,
];

/// `Math.unsignedMultiplyHigh(a, b)`.
#[inline(always)]
fn umulh(a: i64, b: i64) -> i64 {
    (((a as u64 as u128) * (b as u64 as u128)) >> 64) as u64 as i64
}

/// `d = x * y; dd = unsignedMultiplyHigh(x, y) << 12 | (d >>> 52); d &= LIMB_MASK`
/// — the split every row of the Java body opens with.
#[inline(always)]
fn split(x: i64, y: i64) -> (i64, i64) {
    let d = x.wrapping_mul(y);
    let dd = umulh(x, y).wrapping_shl(64 - BITS_PER_LIMB) | ((d as u64) >> BITS_PER_LIMB) as i64;
    (d & LIMB_MASK, dd)
}

/// One row of the Java body: multiply `b` by `aa`, add `cin` into the low
/// digit, and add `n * modulus` where `n = d0 & LIMB_MASK` (row 0 has
/// `cin == 0`, where `n = d0` is the same value).
#[inline(always)]
fn row(aa: i64, b: &[i64; NUM_LIMBS], cin: i64) -> ([i64; NUM_LIMBS], [i64; NUM_LIMBS]) {
    let mut d = [0i64; NUM_LIMBS];
    let mut dd = [0i64; NUM_LIMBS];
    for j in 0..NUM_LIMBS {
        let (lo, hi) = split(aa, b[j]);
        d[j] = lo;
        dd[j] = hi;
    }
    d[0] = d[0].wrapping_add(cin);
    let n = d[0] & LIMB_MASK;
    for j in 0..NUM_LIMBS {
        let nj = n.wrapping_mul(MODULUS[j]);
        dd[j] = dd[j].wrapping_add(
            umulh(n, MODULUS[j]).wrapping_shl(64 - BITS_PER_LIMB)
                | ((nj as u64) >> BITS_PER_LIMB) as i64,
        );
        d[j] = d[j].wrapping_add(nj & LIMB_MASK);
    }
    (d, dd)
}

#[inline(always)]
fn ushr52(x: i64) -> i64 {
    ((x as u64) >> BITS_PER_LIMB) as i64
}

/// `protected void mult(long[] a, long[] b, long[] r)`, JDK 25, transcribed.
/// Returns the five limbs the Java body stores into `r`.
pub fn jdk_mult(a: &[i64; NUM_LIMBS], b: &[i64; NUM_LIMBS]) -> [i64; NUM_LIMBS] {
    #[cfg(target_arch = "x86_64")]
    let _scrub = cratonvm_native_builtins_crypto::scrub::ScrubOnDrop;
    #[cfg(target_arch = "x86_64")]
    if cratonvm_native_builtins_crypto::avx512::ec_enabled()
        && a.iter().chain(b).all(|v| (*v as u64) <= LIMB_MASK as u64)
    {
        return mult_rows(a, b, row_ifma);
    }
    mult_rows(a, b, row)
}

// IFMA truncates its operands to 52 bits. The dispatcher preserves the exact
// Java transcription for negative or oversized limbs (including reflection).
#[cfg(target_arch = "x86_64")]
fn row_ifma(aa: i64, b: &[i64; NUM_LIMBS], cin: i64) -> ([i64; NUM_LIMBS], [i64; NUM_LIMBS]) {
    use cratonvm_native_builtins_crypto::avx512::products52;
    let mut bs = [0u64; 8];
    let mut modulus = [0u64; 8];
    for j in 0..NUM_LIMBS {
        bs[j] = b[j] as u64;
        modulus[j] = MODULUS[j] as u64;
    }
    // SAFETY: the dispatcher checked CPU/OS IFMA support and 52-bit operands.
    let (mut d, mut dd) = unsafe { products52(&[aa as u64; 8], &bs) };
    d[0] = d[0].wrapping_add(cin as u64);
    let n = d[0] & LIMB_MASK as u64;
    // SAFETY: n is masked; all modulus digits fit in 52 bits.
    let (lo, hi) = unsafe { products52(&[n; 8], &modulus) };
    for j in 0..NUM_LIMBS {
        d[j] = d[j].wrapping_add(lo[j]);
        dd[j] = dd[j].wrapping_add(hi[j]);
    }
    (
        std::array::from_fn(|j| d[j] as i64),
        std::array::from_fn(|j| dd[j] as i64),
    )
}

fn mult_rows(
    a: &[i64; NUM_LIMBS],
    b: &[i64; NUM_LIMBS],
    row: impl Fn(i64, &[i64; NUM_LIMBS], i64) -> ([i64; NUM_LIMBS], [i64; NUM_LIMBS]),
) -> [i64; NUM_LIMBS] {
    // c[k] is the Java body's `ck`.
    let mut c = [0i64; 10];
    // Rows 0..3: c[r+1] += d1 + dd0 + (d0 >>> 52); c[r+2] += d2 + dd1;
    // c[r+3] += d3 + dd2; c[r+4] += d4 + dd3; c[r+5] = dd4. (Row 0's `=` on
    // c1..c5 is `+=` from zero; row r's `c[r+5] =` is the first touch.)
    for r in 0..4 {
        let (d, dd) = row(a[r], b, if r == 0 { 0 } else { c[r] });
        c[r + 1] = c[r + 1].wrapping_add(d[1].wrapping_add(dd[0]).wrapping_add(ushr52(d[0])));
        c[r + 2] = c[r + 2].wrapping_add(d[2].wrapping_add(dd[1]));
        c[r + 3] = c[r + 3].wrapping_add(d[3].wrapping_add(dd[2]));
        c[r + 4] = c[r + 4].wrapping_add(d[4].wrapping_add(dd[3]));
        c[r + 5] = dd[4];
    }
    // Row 4 and the final carry propagation.
    let (d, dd) = row(a[4], b, c[4]);
    c[5] = c[5].wrapping_add(d[1].wrapping_add(dd[0]).wrapping_add(ushr52(d[0])));
    c[6] = c[6].wrapping_add(d[2].wrapping_add(dd[1]).wrapping_add(ushr52(c[5])));
    c[7] = c[7].wrapping_add(d[3].wrapping_add(dd[2]).wrapping_add(ushr52(c[6])));
    c[8] = c[8].wrapping_add(d[4].wrapping_add(dd[3]).wrapping_add(ushr52(c[7])));
    c[9] = dd[4].wrapping_add(ushr52(c[8]));
    c[5] &= LIMB_MASK;
    c[6] &= LIMB_MASK;
    c[7] &= LIMB_MASK;
    c[8] &= LIMB_MASK;
    // Subtract one modulus (signed limbs, arithmetic carries) into e0..e4.
    let mut e0 = c[5].wrapping_sub(MODULUS[0]);
    let mut e1 = c[6]
        .wrapping_sub(MODULUS[1])
        .wrapping_add(e0 >> BITS_PER_LIMB);
    e0 &= LIMB_MASK;
    let mut e2 = c[7]
        .wrapping_sub(MODULUS[2])
        .wrapping_add(e1 >> BITS_PER_LIMB);
    e1 &= LIMB_MASK;
    let mut e3 = c[8]
        .wrapping_sub(MODULUS[3])
        .wrapping_add(e2 >> BITS_PER_LIMB);
    e2 &= LIMB_MASK;
    let e4 = c[9]
        .wrapping_sub(MODULUS[4])
        .wrapping_add(e3 >> BITS_PER_LIMB);
    e3 &= LIMB_MASK;
    let mask = e4 >> 63;
    [
        (c[5] & mask) | (e0 & !mask),
        (c[6] & mask) | (e1 & !mask),
        (c[7] & mask) | (e2 & !mask),
        (c[8] & mask) | (e3 & !mask),
        (c[9] & mask) | (e4 & !mask),
    ]
}

fn npe(what: &str, who: &str) -> MethodCallFailed {
    RuntimeError::NullPointerException {
        message: Some(format!(
            "Cannot {what} long array because \"{who}\" is null"
        )),
    }
    .into()
}

/// Read `a[0..N)` in order (`BYTES == N * 8`).
fn read_limbs_n<const N: usize, const BYTES: usize>(
    ctx: &dyn NativeContext,
    v: Option<&Value>,
    who: &str,
) -> Result<[i64; N], MethodCallFailed> {
    let arr = match v {
        Some(Value::Object(Some(o))) => *o,
        _ => return Err(npe("load from", who)),
    };
    let len = ctx.array_length(arr);
    if len < N {
        return Err(RuntimeError::aioobe(len as i32, len as i32).into());
    }
    let mut out = [0i64; N];
    let mut bytes = [0u8; BYTES];
    if ctx.read_primitive_array_bytes(arr, 0, &mut bytes) == BYTES {
        for (i, slot) in out.iter_mut().enumerate() {
            let mut w = [0u8; 8];
            w.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            *slot = i64::from_ne_bytes(w);
        }
        return Ok(out);
    }
    for (i, slot) in out.iter_mut().enumerate() {
        match ctx.get_array_element(arr, i) {
            Value::Long(v) => *slot = v,
            _ => {
                return Err(RuntimeError::IllegalArgumentException {
                    message: "expected a long[] argument".to_string(),
                }
                .into());
            }
        }
    }
    Ok(out)
}

/// Store `limbs[0..N)` in order (`BYTES == N * 8`); a short `arr` keeps stores
/// below its length and throws at the first index past it, as Java's `r[i] = ...`.
fn write_limbs_n<const N: usize, const BYTES: usize>(
    ctx: &mut dyn NativeContext,
    v: Option<&Value>,
    who: &str,
    limbs: &[i64; N],
) -> Result<(), MethodCallFailed> {
    let arr: ObjectRef = match v {
        Some(Value::Object(Some(o))) => *o,
        _ => return Err(npe("store to", who)),
    };
    let len = ctx.array_length(arr);
    if len >= N {
        let mut bytes = [0u8; BYTES];
        for (i, l) in limbs.iter().enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&l.to_ne_bytes());
        }
        if ctx.write_primitive_array_bytes(arr, 0, &bytes) {
            return Ok(());
        }
    }
    for (i, l) in limbs.iter().enumerate() {
        if i >= len {
            return Err(RuntimeError::aioobe(i as i32, len as i32).into());
        }
        ctx.set_array_element(arr, i, Value::Long(*l));
    }
    Ok(())
}

/// `protected void mult(long[] a, long[] b, long[] r)` — args = [this, a, b, r].
fn native_mont_mult(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<NUM_LIMBS, 40>(ctx, args.get(1), "a")?;
    let bv = read_limbs_n::<NUM_LIMBS, 40>(ctx, args.get(2), "b")?;
    let rv = jdk_mult(&av, &bv);
    write_limbs_n::<NUM_LIMBS, 40>(ctx, args.get(3), "r", &rv)?;
    Ok(None)
}

/// `protected void square(long[] a, long[] r)` — args = [this, a, r].
fn native_mont_square(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<NUM_LIMBS, 40>(ctx, args.get(1), "a")?;
    let rv = jdk_mult(&av, &av);
    write_limbs_n::<NUM_LIMBS, 40>(ctx, args.get(2), "r", &rv)?;
    Ok(None)
}

// ---------------------------------------------------------------------------
// IntegerPolynomial25519 (10 limbs, 26 bits/limb, p = 2^255 - 19)
// ---------------------------------------------------------------------------

const CLASS_25519: &str = "sun/security/util/math/intpoly/IntegerPolynomial25519";
const LIMBS_25519: usize = 10;
const CARRY_ADD_25519: i64 = 1i64 << 25;
const LIMB_MASK_25519: i64 = (1i64 << 26) - 1;

fn carry_reduce_25519_19(mut c: [i64; 19]) -> [i64; LIMBS_25519] {
    let mut t0 = 19i64.wrapping_mul(c[17]);
    c[7] = c[7].wrapping_add(t0.wrapping_shl(5) & LIMB_MASK_25519);
    c[8] = c[8].wrapping_add(t0 >> 21);
    t0 = 19i64.wrapping_mul(c[18]);
    c[8] = c[8].wrapping_add(t0.wrapping_shl(5) & LIMB_MASK_25519);
    c[9] = c[9].wrapping_add(t0 >> 21);

    t0 = c[8].wrapping_add(CARRY_ADD_25519) >> 26;
    c[8] = c[8].wrapping_sub(t0.wrapping_shl(26));
    c[9] = c[9].wrapping_add(t0);
    t0 = c[9].wrapping_add(CARRY_ADD_25519) >> 26;
    c[9] = c[9].wrapping_sub(t0.wrapping_shl(26));
    c[10] = c[10].wrapping_add(t0);

    for k in 10..=16 {
        t0 = 19i64.wrapping_mul(c[k]);
        c[k - 10] = c[k - 10].wrapping_add(t0.wrapping_shl(5) & LIMB_MASK_25519);
        c[k - 9] = c[k - 9].wrapping_add(t0 >> 21);
    }
    for k in 0..=8 {
        t0 = c[k].wrapping_add(CARRY_ADD_25519) >> 26;
        c[k] = c[k].wrapping_sub(t0.wrapping_shl(26));
        c[k + 1] = c[k + 1].wrapping_add(t0);
    }
    [c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9]]
}

/// `IntegerPolynomial25519.reduce(long[] a)`, JDK 25 transcribed.
pub fn jdk_25519_reduce(a: &[i64; LIMBS_25519]) -> [i64; LIMBS_25519] {
    let mut c = *a;
    let mut t0 = c[8].wrapping_add(CARRY_ADD_25519) >> 26;
    c[8] = c[8].wrapping_sub(t0.wrapping_shl(26));
    c[9] = c[9].wrapping_add(t0);
    t0 = c[9].wrapping_add(CARRY_ADD_25519) >> 26;
    c[9] = c[9].wrapping_sub(t0.wrapping_shl(26));
    let c10 = t0;
    t0 = 19i64.wrapping_mul(c10);
    c[0] = c[0].wrapping_add(t0.wrapping_shl(5) & LIMB_MASK_25519);
    c[1] = c[1].wrapping_add(t0 >> 21);
    for k in 0..=8 {
        t0 = c[k].wrapping_add(CARRY_ADD_25519) >> 26;
        c[k] = c[k].wrapping_sub(t0.wrapping_shl(26));
        c[k + 1] = c[k + 1].wrapping_add(t0);
    }
    c
}

/// `IntegerPolynomial25519.mult(long[] a, long[] b, long[] r)`, JDK 25 transcribed.
pub fn jdk_25519_mult(a: &[i64; LIMBS_25519], b: &[i64; LIMBS_25519]) -> [i64; LIMBS_25519] {
    let mut c = [0i64; 19];
    for k in 0usize..19 {
        let lo = k.saturating_sub(9);
        let hi = k.min(9);
        let mut acc = 0i64;
        for i in lo..=hi {
            acc = acc.wrapping_add(a[i].wrapping_mul(b[k - i]));
        }
        c[k] = acc;
    }
    carry_reduce_25519_19(c)
}

/// `IntegerPolynomial25519.square(long[] a, long[] r)`, JDK 25 transcribed.
pub fn jdk_25519_square(a: &[i64; LIMBS_25519]) -> [i64; LIMBS_25519] {
    let mut c = [0i64; 19];
    for k in 0usize..19 {
        let lo = k.saturating_sub(9);
        let pairs_hi = if k >= 1 { (k - 1) / 2 } else { 0 };
        let mut pairs = 0i64;
        if k >= 1 && lo <= pairs_hi {
            for i in lo..=pairs_hi {
                pairs = pairs.wrapping_add(a[i].wrapping_mul(a[k - i]));
            }
        }
        let mut val = pairs.wrapping_mul(2);
        if k % 2 == 0 {
            let mid = k / 2;
            val = val.wrapping_add(a[mid].wrapping_mul(a[mid]));
        }
        c[k] = val;
    }
    carry_reduce_25519_19(c)
}

fn native_25519_mult(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_25519, 80>(ctx, args.get(1), "a")?;
    let bv = read_limbs_n::<LIMBS_25519, 80>(ctx, args.get(2), "b")?;
    let rv = jdk_25519_mult(&av, &bv);
    write_limbs_n::<LIMBS_25519, 80>(ctx, args.get(3), "r", &rv)?;
    Ok(None)
}

fn native_25519_square(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_25519, 80>(ctx, args.get(1), "a")?;
    let rv = jdk_25519_square(&av);
    write_limbs_n::<LIMBS_25519, 80>(ctx, args.get(2), "r", &rv)?;
    Ok(None)
}

fn native_25519_reduce(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_25519, 80>(ctx, args.get(1), "a")?;
    let rv = jdk_25519_reduce(&av);
    write_limbs_n::<LIMBS_25519, 80>(ctx, args.get(1), "a", &rv)?;
    Ok(None)
}

// ---------------------------------------------------------------------------
// IntegerPolynomialP384 (14 limbs, 28 bits/limb)
// ---------------------------------------------------------------------------

const CLASS_P384: &str = "sun/security/util/math/intpoly/IntegerPolynomialP384";
const LIMBS_P384: usize = 14;
const CARRY_ADD_P384: i64 = 1i64 << 27;
const LIMB_MASK_P384: i64 = (1i64 << 28) - 1;

#[inline(always)]
fn p384_reduce_pos(c: &mut [i64; 28], i: usize) {
    let v = c[i];
    c[i - 10] = c[i - 10].wrapping_add(v.wrapping_shl(24) & LIMB_MASK_P384);
    c[i - 9] = c[i - 9].wrapping_add(v >> 4);
    c[i - 11] = c[i - 11].wrapping_add(v.wrapping_shl(20) & LIMB_MASK_P384);
    c[i - 10] = c[i - 10].wrapping_add(v >> 8);
    c[i - 13] = c[i - 13].wrapping_sub(v.wrapping_shl(12) & LIMB_MASK_P384);
    c[i - 12] = c[i - 12].wrapping_sub(v >> 16);
    c[i - 14] = c[i - 14].wrapping_add(v.wrapping_shl(8) & LIMB_MASK_P384);
    c[i - 13] = c[i - 13].wrapping_add(v >> 20);
}

fn carry_reduce0_p384(c: &mut [i64; 28]) -> [i64; LIMBS_P384] {
    let mut t0 = c[12].wrapping_add(CARRY_ADD_P384) >> 28;
    c[12] = c[12].wrapping_sub(t0.wrapping_shl(28));
    c[13] = c[13].wrapping_add(t0);
    t0 = c[13].wrapping_add(CARRY_ADD_P384) >> 28;
    c[13] = c[13].wrapping_sub(t0.wrapping_shl(28));
    c[14] = c[14].wrapping_add(t0);

    p384_reduce_pos(c, 14);

    for k in 0..=12 {
        t0 = c[k].wrapping_add(CARRY_ADD_P384) >> 28;
        c[k] = c[k].wrapping_sub(t0.wrapping_shl(28));
        c[k + 1] = c[k + 1].wrapping_add(t0);
    }
    let mut out = [0i64; LIMBS_P384];
    out.copy_from_slice(&c[..LIMBS_P384]);
    out
}

fn carry_reduce_p384_27(mut c: [i64; 28]) -> [i64; LIMBS_P384] {
    for k in (14..=26).rev() {
        p384_reduce_pos(&mut c, k);
    }
    c[14] = 0;
    carry_reduce0_p384(&mut c)
}

/// `IntegerPolynomialP384.reduce(long[] a)`, JDK 25 transcribed.
pub fn jdk_p384_reduce(a: &[i64; LIMBS_P384]) -> [i64; LIMBS_P384] {
    let mut c = [0i64; 28];
    c[..LIMBS_P384].copy_from_slice(a);
    carry_reduce0_p384(&mut c)
}

/// `IntegerPolynomialP384.mult(long[] a, long[] b, long[] r)`, JDK 25 transcribed.
pub fn jdk_p384_mult(a: &[i64; LIMBS_P384], b: &[i64; LIMBS_P384]) -> [i64; LIMBS_P384] {
    let mut c = [0i64; 28];
    for k in 0usize..27 {
        let lo = k.saturating_sub(13);
        let hi = k.min(13);
        let mut acc = 0i64;
        for i in lo..=hi {
            acc = acc.wrapping_add(a[i].wrapping_mul(b[k - i]));
        }
        c[k] = acc;
    }
    carry_reduce_p384_27(c)
}

/// `IntegerPolynomialP384.square(long[] a, long[] r)`, JDK 25 transcribed.
pub fn jdk_p384_square(a: &[i64; LIMBS_P384]) -> [i64; LIMBS_P384] {
    let mut c = [0i64; 28];
    for k in 0usize..27 {
        let lo = k.saturating_sub(13);
        let pairs_hi = if k >= 1 { (k - 1) / 2 } else { 0 };
        let mut pairs = 0i64;
        if k >= 1 && lo <= pairs_hi {
            for i in lo..=pairs_hi {
                pairs = pairs.wrapping_add(a[i].wrapping_mul(a[k - i]));
            }
        }
        let mut val = pairs.wrapping_mul(2);
        if k % 2 == 0 {
            let mid = k / 2;
            val = val.wrapping_add(a[mid].wrapping_mul(a[mid]));
        }
        c[k] = val;
    }
    carry_reduce_p384_27(c)
}

fn native_p384_mult(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_P384, 112>(ctx, args.get(1), "a")?;
    let bv = read_limbs_n::<LIMBS_P384, 112>(ctx, args.get(2), "b")?;
    let rv = jdk_p384_mult(&av, &bv);
    write_limbs_n::<LIMBS_P384, 112>(ctx, args.get(3), "r", &rv)?;
    Ok(None)
}

fn native_p384_square(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_P384, 112>(ctx, args.get(1), "a")?;
    let rv = jdk_p384_square(&av);
    write_limbs_n::<LIMBS_P384, 112>(ctx, args.get(2), "r", &rv)?;
    Ok(None)
}

fn native_p384_reduce(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let av = read_limbs_n::<LIMBS_P384, 112>(ctx, args.get(1), "a")?;
    let rv = jdk_p384_reduce(&av);
    write_limbs_n::<LIMBS_P384, 112>(ctx, args.get(1), "a", &rv)?;
    Ok(None)
}

// ---------------------------------------------------------------------------
// IntegerPolynomial.{conditionalAssign,conditionalSwap}(int, long[], long[])
// ---------------------------------------------------------------------------

const CLASS_BASE: &str = "sun/security/util/math/intpoly/IntegerPolynomial";

fn conditional_limbs(ctx: &mut dyn NativeContext, args: &[Value], swap: bool) -> MethodCallResult {
    let flag = match args.first() {
        Some(Value::Int(v)) => *v,
        _ => 0,
    };
    let a = match args.get(1) {
        Some(Value::Object(Some(o))) => *o,
        _ => {
            return Err(RuntimeError::NullPointerException {
                message: Some("Cannot read the array length because \"a\" is null".to_string()),
            }
            .into());
        }
    };
    let a_len = ctx.array_length(a);
    if a_len == 0 {
        return Ok(None);
    }
    let b = match args.get(2) {
        Some(Value::Object(Some(o))) => *o,
        _ => return Err(npe("load from", "b")),
    };
    let b_len = ctx.array_length(b);
    let done = a_len.min(b_len);
    let mask = i64::from(flag.wrapping_neg());
    if done > 0 && a != b {
        let byte_len = done * 8;
        let mut a_stack = [0u8; 128];
        let mut b_stack = [0u8; 128];
        let mut a_heap = Vec::new();
        let mut b_heap = Vec::new();
        let (abuf, bbuf): (&mut [u8], &mut [u8]) = if byte_len <= 128 {
            (&mut a_stack[..byte_len], &mut b_stack[..byte_len])
        } else {
            a_heap.resize(byte_len, 0);
            b_heap.resize(byte_len, 0);
            (&mut a_heap[..], &mut b_heap[..])
        };
        let fast = ctx.read_primitive_array_bytes(a, 0, abuf) == byte_len
            && ctx.read_primitive_array_bytes(b, 0, bbuf) == byte_len;
        if fast {
            for (ac, bc) in abuf.chunks_exact_mut(8).zip(bbuf.chunks_exact_mut(8)) {
                let mut aw = [0u8; 8];
                let mut bw = [0u8; 8];
                aw.copy_from_slice(ac);
                bw.copy_from_slice(bc);
                let av = i64::from_ne_bytes(aw);
                let bv = i64::from_ne_bytes(bw);
                let dummy = mask & (av ^ bv);
                ac.copy_from_slice(&(dummy ^ av).to_ne_bytes());
                if swap {
                    bc.copy_from_slice(&(dummy ^ bv).to_ne_bytes());
                }
            }
            let _ = ctx.write_primitive_array_bytes(a, 0, abuf);
            if swap {
                let _ = ctx.write_primitive_array_bytes(b, 0, bbuf);
            }
        } else {
            for i in 0..done {
                let av = match ctx.get_array_element(a, i) {
                    Value::Long(x) => x,
                    _ => 0,
                };
                let bv = match ctx.get_array_element(b, i) {
                    Value::Long(x) => x,
                    _ => 0,
                };
                let dummy = mask & (av ^ bv);
                ctx.set_array_element(a, i, Value::Long(dummy ^ av));
                if swap {
                    ctx.set_array_element(b, i, Value::Long(dummy ^ bv));
                }
            }
        }
    }
    if b_len < a_len {
        return Err(RuntimeError::aioobe(b_len as i32, b_len as i32).into());
    }
    Ok(None)
}

fn native_cond_assign(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    conditional_limbs(ctx, args, false)
}

fn native_cond_swap(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    conditional_limbs(ctx, args, true)
}

pub(crate) fn register_sunec_intpoly_with_jit_policy(
    registry: &mut NativeMethodRegistry,
    jit_enabled: bool,
) {
    use cratonvm_native_api::NativeKind::Intrinsic;
    registry.register(CLASS, "mult", "([J[J[J)V", native_mont_mult, Intrinsic);
    registry.register(CLASS, "square", "([J[J)V", native_mont_square, Intrinsic);
    registry.register(CLASS_P384, "mult", "([J[J[J)V", native_p384_mult, Intrinsic);
    registry.register(CLASS_P384, "square", "([J[J)V", native_p384_square, Intrinsic);
    registry.register(CLASS_P384, "reduce", "([J)V", native_p384_reduce, Intrinsic);
    // Straight-line 10-limb 25519 and constant-time limb swap/assign have no
    // `unsignedMultiplyHigh` calls: when JIT is enabled, C2 compiles them to
    // in-register x86_64 without VM/native-bridge transition overhead (while
    // `XECOperations.pointMultiply` handles X25519/X448 ladders directly).
    if !jit_enabled {
        registry.register(CLASS_25519, "mult", "([J[J[J)V", native_25519_mult, Intrinsic);
        registry.register(CLASS_25519, "square", "([J[J)V", native_25519_square, Intrinsic);
        registry.register(CLASS_25519, "reduce", "([J)V", native_25519_reduce, Intrinsic);
        registry.register(CLASS_BASE, "conditionalAssign", "(I[J[J)V", native_cond_assign, Intrinsic);
        registry.register(CLASS_BASE, "conditionalSwap", "(I[J[J)V", native_cond_swap, Intrinsic);
    }
}

/// Register the SunEC `IntegerPolynomial` field intrinsics.
pub fn register_sunec_intpoly_intrinsics(registry: &mut NativeMethodRegistry) {
    register_sunec_intpoly_with_jit_policy(registry, !cratonvm_types::flags().jit.disable_jit);
}

#[cfg(test)]
mod tests;
