// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The Intel LIBM routines HotSpot's x86-64 stubs run, reproduced bit for bit.
//!
//! HotSpot 25 answers `Math.pow` on x86-64 from `StubRoutines::dpow`, Intel's
//! LIBM `pow` in its interpreter, C1 and C2 alike. That algorithm is not
//! correctly rounded, and no libm but its own reproduces it: glibc rounds the
//! near-halfway `pow(0.49999999999999994, -3.0)` down a last ulp where Intel's
//! rounds up, and Intel's rounds others down where the exact result rounds up
//! (`docs/feature-designs/jit-ir-optimizations.md`).
//!
//! Intel published the same routines under BSD-3-Clause in Android's bionic
//! (`libm/x86_64/e_pow.S`, Copyright (c) 2014 Intel Corporation; see
//! `THIRD-PARTY-NOTICES.md`). `tools/libm-port/asm2rust.py` translates that
//! assembly instruction for instruction into Rust over the register machine
//! below ([`Cpu`]); the generated file carries Intel's notice. On the 64.177
//! host, bionic's assembled `pow` and HotSpot 25's `Math.pow` agreed on all
//! 4,000,000 general-case rows of a mixed random sweep; the only disagreements
//! were the special rows HotSpot settles before the routine runs (`y == 2`,
//! `y == 0.5`, a unit base with a NaN or infinite exponent), which
//! `native_math_pow` keeps doing first.
//!
//! The model: `xmm` registers are SSE registers (`__m128i`), moved, shuffled
//! and masked with the SSE2 intrinsics of the same instructions (bit
//! operations, exact under any optimization); every floating-point
//! instruction runs as itself through `asm!` ([`sse`]), so NaN bits and
//! `rcpps`'s approximation are the CPU's own, as they are for the stub;
//! general registers are plain integers with the 32-bit ALU flags the routine
//! branches on; memory is the routine's stack frame and its read-only tables.

#![allow(clippy::many_single_char_names)]

#[cfg(target_arch = "x86_64")]
// Generated; `tools/libm-port/asm2rust.py` is its source of truth.
#[rustfmt::skip]
mod pow;
#[cfg(target_arch = "x86_64")]
use pow::intel_pow;

#[cfg(target_arch = "x86_64")]
use core::arch::x86_64::{
    __m128i, _mm_cvtsi128_si64, _mm_cvtsi64_si128, _mm_loadu_si128, _mm_setzero_si128,
};

#[cfg(target_arch = "x86_64")]
/// Where the routine's read-only data sits in the modelled address space.
pub(crate) const IMAGE_BASE: u64 = 0x1000_0000_0000;
#[cfg(target_arch = "x86_64")]
/// The routine's frame: `rsp` after its `subq $40, %rsp`, up to its return
/// address.
const FRAME_LEN: usize = 48;

#[cfg(target_arch = "x86_64")]
/// The register file, flags and frame of one call.
#[cfg(target_arch = "x86_64")]
pub(crate) struct Cpu {
    /// `xmm0`..`xmm7`.
    pub x: [__m128i; 8],
    /// `rax`, `rcx`, `rdx`, `rbx`, `rsp`, `rbp`, `rsi`, `rdi`, `r8`..`r15`.
    pub g: [u64; 16],
    pub zf: bool,
    pub sf: bool,
    pub cf: bool,
    pub of: bool,
    frame: [u8; FRAME_LEN],
}

#[cfg(target_arch = "x86_64")]
/// The low 64 bits of `x`.
#[inline(always)]
pub(crate) fn lo64(x: __m128i) -> u64 {
    // SAFETY: SSE2 is the x86-64 baseline. Cast: the register's bits.
    unsafe { _mm_cvtsi128_si64(x) as u64 }
}

#[cfg(target_arch = "x86_64")]
/// `v` in the low 64 bits, the rest zero (`movq`).
#[inline(always)]
pub(crate) fn from64(v: u64) -> __m128i {
    // SAFETY: SSE2 is the x86-64 baseline. Cast: the register's bits.
    unsafe { _mm_cvtsi64_si128(v as i64) }
}

#[cfg(target_arch = "x86_64")]
impl Cpu {
    /// The state at entry: `x` in `xmm0`, `y` in `xmm1`.
    #[inline(always)]
    pub(crate) fn new(x: f64, y: f64) -> Self {
        // SAFETY: SSE2 is the x86-64 baseline.
        let zero = unsafe { _mm_setzero_si128() };
        let mut c = Cpu {
            x: [zero; 8],
            g: [0; 16],
            zf: false,
            sf: false,
            cf: false,
            of: false,
            frame: [0; FRAME_LEN],
        };
        c.x[0] = from64(x.to_bits());
        c.x[1] = from64(y.to_bits());
        c
    }

    /// The `N` frame bytes at `disp(%rsp)` as a little-endian integer.
    #[inline(always)]
    pub(crate) fn frame_ld<const N: usize>(&self, disp: usize) -> u64 {
        let mut b = [0u8; 8];
        match self.frame.get(disp..disp + N) {
            Some(s) => b[..N].copy_from_slice(s),
            None => debug_assert!(false, "intel_libm: frame load at {disp}"),
        }
        u64::from_le_bytes(b)
    }

    /// Store the low `N` bytes of `v` at `disp(%rsp)`.
    #[inline(always)]
    pub(crate) fn frame_st<const N: usize>(&mut self, disp: usize, v: u64) {
        match self.frame.get_mut(disp..disp + N) {
            Some(s) => s.copy_from_slice(&v.to_le_bytes()[..N]),
            None => debug_assert!(false, "intel_libm: frame store at {disp}"),
        }
    }

    /// ZF and SF of a `BITS`-wide result.
    #[inline(always)]
    fn set_zs<const BITS: u32>(&mut self, r: u32) {
        self.zf = r == 0;
        self.sf = (r >> (BITS - 1)) & 1 == 1;
    }

    #[inline(always)]
    fn set_zs32(&mut self, r: u32) {
        self.set_zs::<32>(r);
    }

    #[inline(always)]
    pub(crate) fn add32(&mut self, a: u32, b: u32) -> u32 {
        let (r, carry) = a.overflowing_add(b);
        self.cf = carry;
        self.of = ((a ^ r) & (b ^ r)) >> 31 == 1;
        self.set_zs32(r);
        r
    }

    #[inline(always)]
    pub(crate) fn sub32(&mut self, a: u32, b: u32) -> u32 {
        let r = a.wrapping_sub(b);
        self.cf = a < b;
        self.of = ((a ^ b) & (a ^ r)) >> 31 == 1;
        self.set_zs32(r);
        r
    }

    #[inline(always)]
    fn logic32(&mut self, r: u32) -> u32 {
        self.cf = false;
        self.of = false;
        self.set_zs32(r);
        r
    }

    #[inline(always)]
    pub(crate) fn and32(&mut self, a: u32, b: u32) -> u32 {
        self.logic32(a & b)
    }

    #[inline(always)]
    pub(crate) fn or32(&mut self, a: u32, b: u32) -> u32 {
        self.logic32(a | b)
    }

    #[inline(always)]
    pub(crate) fn xor32(&mut self, a: u32, b: u32) -> u32 {
        self.logic32(a ^ b)
    }

    #[inline(always)]
    fn set_zs16(&mut self, r: u16) {
        self.set_zs::<16>(u32::from(r));
    }

    #[inline(always)]
    pub(crate) fn sub16(&mut self, a: u16, b: u16) -> u16 {
        let r = a.wrapping_sub(b);
        self.cf = a < b;
        self.of = ((a ^ b) & (a ^ r)) >> 15 == 1;
        self.set_zs16(r);
        r
    }

    #[inline(always)]
    pub(crate) fn and16(&mut self, a: u16, b: u16) -> u16 {
        let r = a & b;
        self.cf = false;
        self.of = false;
        self.set_zs16(r);
        r
    }

    /// `shl r32, n`: a masked count of 0 changes nothing, flags included.
    #[inline(always)]
    pub(crate) fn shl32(&mut self, a: u32, n: u32) -> u32 {
        let n = n & 31;
        if n == 0 {
            return a;
        }
        let r = a << n;
        self.cf = (a >> (32 - n)) & 1 == 1;
        self.of = (r >> 31 == 1) != self.cf;
        self.set_zs32(r);
        r
    }

    #[inline(always)]
    pub(crate) fn shr32(&mut self, a: u32, n: u32) -> u32 {
        let n = n & 31;
        if n == 0 {
            return a;
        }
        let r = a >> n;
        self.cf = (a >> (n - 1)) & 1 == 1;
        self.of = a >> 31 == 1;
        self.set_zs32(r);
        r
    }

    #[inline(always)]
    pub(crate) fn sar32(&mut self, a: u32, n: u32) -> u32 {
        let n = n & 31;
        if n == 0 {
            return a;
        }
        // Casts: an arithmetic shift is a signed shift of the same bits.
        let s = a as i32;
        let r = (s >> n) as u32;
        self.cf = (s >> (n - 1)) & 1 == 1;
        self.of = false;
        self.set_zs32(r);
        r
    }

    /// `bsr src32, dst32`: a zero source sets ZF and leaves the destination.
    #[inline(always)]
    pub(crate) fn bsr32(&mut self, src: usize, dst: usize) {
        // Cast: the low 32 bits.
        let s = self.g[src] as u32;
        if s == 0 {
            self.zf = true;
        } else {
            self.zf = false;
            self.g[dst] = u64::from(31 - s.leading_zeros());
        }
    }
}

/// The `N` image bytes at `addr` (`N` <= 8) as a little-endian integer. An
/// address outside the image is a translation bug: debug builds stop, release
/// builds read zero.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn image_ld<const N: usize>(image: &[u8], addr: u64) -> u64 {
    let mut b = [0u8; 8];
    let off = usize::try_from(addr.wrapping_sub(IMAGE_BASE)).unwrap_or(usize::MAX);
    match off.checked_add(N).and_then(|end| image.get(off..end)) {
        Some(s) => b[..N].copy_from_slice(s),
        None => debug_assert!(false, "intel_libm: image load at {addr:#x}"),
    }
    u64::from_le_bytes(b)
}

/// The 16 image bytes at `addr`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub(crate) fn image_ld128(image: &[u8], addr: u64) -> __m128i {
    let off = usize::try_from(addr.wrapping_sub(IMAGE_BASE)).unwrap_or(usize::MAX);
    match off.checked_add(16).and_then(|end| image.get(off..end)) {
        // SAFETY: the slice holds 16 readable bytes; the load is unaligned.
        Some(s) => unsafe { _mm_loadu_si128(s.as_ptr().cast::<__m128i>()) },
        None => {
            debug_assert!(false, "intel_libm: image load at {addr:#x}");
            // SAFETY: SSE2 is the x86-64 baseline.
            unsafe { _mm_setzero_si128() }
        }
    }
}

/// The routine's floating-point instructions, executed as themselves.
///
/// Rust leaves the bits of a NaN result unspecified, and LLVM constant-folds
/// and commutes float arithmetic: with the routine's constants in a `static`,
/// a release build folded the invalid operation of `pow(-3.0, 0.5x)` to
/// 7ff8000000000000 where the instruction (and HotSpot) give x86's default
/// NaN fff8000000000000 (212,603 of 2,933,711 rows of a HotSpot sweep on the
/// 64.177 host differed in a release build before this module), and a
/// commuted `addsd` of two NaNs would pass on the other operand's payload.
/// Each helper is the one instruction, opaque to the optimizer, with the
/// destination as the first operand as the routine has it; lanes the
/// instruction does not write keep the destination's bits.
#[cfg(target_arch = "x86_64")]
pub(crate) mod sse {
    use core::arch::asm;
    use core::arch::x86_64::__m128i;

    macro_rules! sse_op {
        ($name:ident) => {
            #[inline(always)]
            pub(crate) fn $name(mut d: __m128i, s: __m128i) -> __m128i {
                // SAFETY: SSE/SSE2 are the x86-64 baseline; the instruction
                // reads and writes registers only.
                unsafe {
                    asm!(
                        concat!(stringify!($name), " {0}, {1}"),
                        inout(xmm_reg) d,
                        in(xmm_reg) s,
                        options(pure, nomem, nostack, preserves_flags),
                    );
                }
                d
            }
        };
    }

    sse_op!(addsd);
    sse_op!(subsd);
    sse_op!(mulsd);
    sse_op!(divsd);
    sse_op!(addpd);
    sse_op!(subpd);
    sse_op!(mulpd);
    sse_op!(divpd);
    sse_op!(addss);
    sse_op!(subss);
    sse_op!(mulss);

    /// `rcpps src, dst`: the CPU's own approximate reciprocal, lane by lane,
    /// as the stub computes it.
    #[inline(always)]
    pub(crate) fn rcpps(mut x: __m128i) -> __m128i {
        // SAFETY: as for the arithmetic above.
        unsafe {
            asm!(
                "rcpps {0}, {0}",
                inout(xmm_reg) x,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        x
    }

    /// `cvtsi2sd r32, xmm`: the low lane becomes the signed 32-bit value.
    #[inline(always)]
    pub(crate) fn cvtsi2sd32(mut d: __m128i, v: u32) -> __m128i {
        // Cast: the register's bits, read as signed by the instruction.
        let v = v as i32;
        // SAFETY: as for the arithmetic above.
        unsafe {
            asm!(
                "cvtsi2sd {0}, {1:e}",
                inout(xmm_reg) d,
                in(reg) v,
                options(pure, nomem, nostack, preserves_flags),
            );
        }
        d
    }
}

const QUIET_NAN_BIT: u64 = 0x0008_0000_0000_0000;

/// `java.lang.Math.pow`, as HotSpot 25 answers it on x86-64. Pure.
#[inline]
pub fn java_math_pow(a: f64, b: f64) -> f64 {
    if let Some(r) = stub_pre_checks(a, b) {
        return r;
    }
    if let Some(r) = jls_special_rows(a, b) {
        return r;
    }
    general_pow(a, b)
}

fn stub_pre_checks(a: f64, b: f64) -> Option<f64> {
    if b.to_bits() == 2.0f64.to_bits() {
        return Some(a * a);
    }
    if b.to_bits() == 0.5f64.to_bits() && (a.to_bits() as i64) >= 0 {
        return Some(a.sqrt());
    }
    signed_zero_or_infinity_base_quirk(a, b)
}

fn signed_zero_or_infinity_base_quirk(a: f64, b: f64) -> Option<f64> {
    if !(a.is_sign_negative()
        && (a == 0.0 || a.is_infinite())
        && ((b.to_bits() >> 52) & 0x7ff) == 0x432)
    {
        return None;
    }
    let odd = b < 0.0 && (b.to_bits() & 1) == 1;
    let magnitude = if (a == 0.0) == (b < 0.0) {
        f64::INFINITY
    } else {
        0.0
    };
    Some(if odd { -magnitude } else { magnitude })
}

fn jls_special_rows(a: f64, b: f64) -> Option<f64> {
    if a.abs() == 1.0 && b.is_infinite() {
        return Some(f64::NAN);
    }
    if a == 1.0 && b.is_nan() {
        return Some(f64::NAN);
    }
    if a.is_nan() && b != 0.0 {
        return Some(f64::from_bits(a.to_bits() | QUIET_NAN_BIT));
    }
    None
}

fn general_pow(a: f64, b: f64) -> f64 {
    #[cfg(target_arch = "x86_64")]
    {
        if a == -1.0 && b.is_nan() {
            return b;
        }
        return intel_pow(a, b);
    }
    #[cfg(not(target_arch = "x86_64"))]
    host_libm_pow(a, b)
}

#[cfg(not(target_arch = "x86_64"))]
fn host_libm_pow(a: f64, b: f64) -> f64 {
    let b_abs = b.abs();
    if b_abs == 0.0 || b_abs == 1.0 {
        return a.powi(b as i32);
    }
    a.powf(b)
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests;
