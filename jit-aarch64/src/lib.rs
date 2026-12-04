// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! ARM64 (AArch64) code emitter — Phase 7.2.
//!
//! This module contains the ARM64 instruction encoder and code generator,
//! mirroring `x64.rs` for the AArch64 instruction set. The target-independent
//! analysis passes (JIT scan, IR, optimization, scheduling) are shared;
//! only the final machine code emission differs per architecture.
//!
//! ## ARM64 Register Convention
//!
//! | Register | Role |
//! |----------|------|
//! | X0–X7 | Arguments / return values |
//! | X8 | Indirect result location |
//! | X9–X15 | Caller-saved temporaries |
//! | X16–X17 | Intra-procedure-call scratch (IP0/IP1) |
//! | X18 | Platform register (reserved on macOS) |
//! | X19–X28 | Callee-saved |
//! | X29 (FP) | Frame pointer |
//! | X30 (LR) | Link register (return address) |
//! | SP | Stack pointer |
//!
//! ## Key Differences from x86-64
//!
//! - Fixed-width 32-bit instructions (vs variable-length x86).
//! - Flags live in NZCV, set only by the `S` forms (`SUBS`/`CMP`, `ADDS`/`CMN`,
//!   `ANDS`/`TST`, `FCMP`); plain `ADD`/`SUB`/`STR` never touch them. A value
//!   can be materialized from flags without a branch (`CSET`, `CSNEG`, ...).
//! - Separate instruction and data caches — must flush icache after writing code.
//! - W^X on Apple Silicon — handled by `platform::make_executable`.
//! - NEON (128-bit SIMD) instead of AVX2 (256-bit).

// ---------------------------------------------------------------------------
// Register definitions
// ---------------------------------------------------------------------------

/// An ARM64 general-purpose register (X0–X30), SP, or XZR.
///
/// The encoding value matches the 5-bit field used in ARM64 instructions.
/// SP and XZR share encoding 31 but are distinguished by context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
pub enum Reg {
    X0 = 0,
    X1 = 1,
    X2 = 2,
    X3 = 3,
    X4 = 4,
    X5 = 5,
    X6 = 6,
    X7 = 7,
    X8 = 8,
    X9 = 9,
    X10 = 10,
    X11 = 11,
    X12 = 12,
    X13 = 13,
    X14 = 14,
    X15 = 15,
    X16 = 16,
    X17 = 17,
    X18 = 18,
    X19 = 19,
    X20 = 20,
    X21 = 21,
    X22 = 22,
    X23 = 23,
    X24 = 24,
    X25 = 25,
    X26 = 26,
    X27 = 27,
    X28 = 28,
    X29 = 29, // FP
    X30 = 30, // LR
              // No `SP = 31`. Encoding 31 is not a general-purpose register: it is the
              // zero register in some fields and the stack pointer in others, and those
              // are [`RegZr::Zr`] and [`RegSp::Sp`]. See the A8 block below.
}

/// The zero register. Accepted only by fields that read 31 as XZR.
///
/// # Register 31, and the two bugs it cost before it was a type
///
/// Encoding 31 is the zero register in some fields and the stack pointer in
/// others, and which one is a property of the *field*, not of the operand:
///
/// * data-processing **shifted-register** forms (`ADD`/`SUB`/`ADDS`/`SUBS`,
///   `ORR`/`AND`/`EOR`), 2-/3-source, bitfield, conditional-select and
///   move-wide read 31 as **XZR** in every field;
/// * data-processing **extended-register** forms ([`Aarch64Emitter::add_ext`],
///   [`Aarch64Emitter::sub_ext`]) read 31 as **SP** in `rd` and `rn`;
/// * add/sub **immediate** reads 31 as **SP** in `rn`, and in `rd` unless it
///   sets flags (`CMP`/`CMN` write to XZR);
/// * load/store **base** registers read 31 as **SP**; the data register `Rt`
///   reads it as XZR.
///
/// Until A8, `XZR` and `Reg::SP` were the SAME VALUE, so nothing could say which
/// one a caller meant. Both recorded failures were a dynamic register that
/// happened to be SP reaching a shifted form: `ADD X16, SP, X16` computed
/// `0 + X16` and sent an access to an absolute address, and the frame-record
/// rebase (parity doc section 8).
///
/// # A8: the split, done
///
/// `Reg` is now X0..X30 only. A field that reads 31 as XZR takes [`RegZr`]; a
/// field that reads it as SP takes [`RegSp`]; `Reg` converts into both, and
/// there is no conversion between the two. So SP reaching a zero-register field
/// -- the bug class above -- is a COMPILE ERROR, proven by the `compile_fail`
/// doctests on [`RegZr`] and [`RegSp`], each with a positive twin that differs
/// in one token and compiles.
///
/// The split was previously costed and declined with one reason, and the reason
/// was right: "a half-finished split is silently wrong in exactly the direction
/// the type exists to prevent", so it had to be done with a compiler in the
/// loop. It was, on 2026-09-17 -- and the warning came true twice even so, both
/// times caught by a test rather than by the compiler:
///
/// 1. The backend's `r()` built its register through `Reg::from_u8`. Removing
///    `SP` from `Reg` made `from_u8(31)` answer `None`, which still COMPILED --
///    and would have turned every prologue's `SUB SP, SP, #n` into a refused
///    compile encoding X16. `r()` now answers a `RegSp`.
/// 2. A first pass sent every non-SP backend field through the GP-only
///    `r_gp()`. But the stack-bang probe stores zero with `STR XZR, [X16]`, and
///    `r_gp` refused it; `a_large_frame_bangs_every_page_before_moving_sp`
///    caught it. Those fields now go through `r_zr()`, which yields a
///    [`RegZr`] and encodes 31 exactly as before.
///
/// Every aarch64 test asserts exact instruction words, and all 226 pass, so the
/// encodings are byte-identical on every tested path.
///
/// One deliberate behaviour change, on an input that cannot occur: the 32-bit
/// add/sub/compare helpers and `and_imm` in `aarch64_backend` take a GP-only
/// `Reg` and refuse 31. They act on Java `int`/`long` values, which never live
/// in register 31, and their fallbacks mixed SP-reading immediate forms with
/// XZR-reading shifted forms -- the same latent inconsistency as bug 1 above.
/// Refusing turns that into a declined compile rather than silent wrong code.
#[allow(dead_code)]
pub const XZR: RegZr = RegZr::Zr;

// ---------------------------------------------------------------------------
// A8: register 31 as a TYPE, not a convention
// ---------------------------------------------------------------------------
//
// Encoding 31 is the zero register in some fields and the stack pointer in
// others, and which one is a property of the FIELD, never of the operand. So
// the field says which it accepts, and `Reg` -- X0..X30 -- converts into both:
//
// * [`RegZr`] is a field that reads 31 as XZR: every data-processing
//   shifted-register, 2-/3-source, bitfield, conditional-select and move-wide
//   field; an extended-register `Rm`; a load/store `Rt`/`Rt2` and index `Rm`;
//   and the `Rd` of a FLAG-SETTING add/sub immediate (`CMP`, `CMN`).
// * [`RegSp`] is a field that reads 31 as SP: an extended-register `Rd`/`Rn`,
//   an add/sub immediate `Rn` and non-flag-setting `Rd`, and every load/store
//   base `Rn`.
//
// There is no conversion between the two. Handing [`SP`] to a zero-register
// field is a compile error, which is the whole point: both recorded failures
// (`ADD X16, SP, X16` computing `0 + X16`, and the frame-record rebase) were a
// dynamic register that happened to be SP reaching a shifted form, and before
// this split nothing could say so.

/// A register field that reads encoding 31 as the ZERO register.
///
/// # The guarantee, as a compile error
///
/// Both recorded register-31 bugs were the stack pointer reaching a
/// shifted-register field, which reads 31 as XZR and so computed `0 + x`. That
/// no longer compiles:
///
/// ```compile_fail
/// use cratonvm_jit_aarch64::{Aarch64Emitter, Reg, SP};
/// let mut e = Aarch64Emitter::new();
/// e.add(Reg::X16, SP, Reg::X16); // SP cannot reach a zero-register field
/// ```
///
/// The twin below differs in that one token and DOES compile. It is what stops
/// the block above passing for the wrong reason: a `compile_fail` doctest passes
/// on ANY compile error, a mistyped import included.
///
/// ```
/// use cratonvm_jit_aarch64::{Aarch64Emitter, Reg, XZR};
/// let mut e = Aarch64Emitter::new();
/// e.add(Reg::X16, XZR, Reg::X16);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegZr {
    /// X0..X30.
    X(Reg),
    /// XZR / WZR.
    Zr,
}

impl RegZr {
    /// The 5-bit field value.
    #[inline]
    pub const fn enc(self) -> u32 {
        match self {
            RegZr::X(r) => r.enc(),
            RegZr::Zr => 31,
        }
    }
}

impl From<Reg> for RegZr {
    #[inline]
    fn from(r: Reg) -> RegZr {
        RegZr::X(r)
    }
}

/// A register field that reads encoding 31 as the STACK POINTER.
///
/// The converse guarantee: the zero register cannot reach an SP field, where
/// it would name the stack pointer.
///
/// ```compile_fail
/// use cratonvm_jit_aarch64::{Aarch64Emitter, Extend, Reg, XZR};
/// let mut e = Aarch64Emitter::new();
/// e.add_ext(Reg::X16, XZR, Reg::X16, Extend::UXTX, 0); // Rn reads 31 as SP
/// ```
///
/// ```
/// use cratonvm_jit_aarch64::{Aarch64Emitter, Extend, Reg, SP};
/// let mut e = Aarch64Emitter::new();
/// e.add_ext(Reg::X16, SP, Reg::X16, Extend::UXTX, 0);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegSp {
    /// X0..X30.
    X(Reg),
    /// SP / WSP.
    Sp,
}

impl RegSp {
    /// The 5-bit field value.
    #[inline]
    pub const fn enc(self) -> u32 {
        match self {
            RegSp::X(r) => r.enc(),
            RegSp::Sp => 31,
        }
    }
}

impl From<Reg> for RegSp {
    #[inline]
    fn from(r: Reg) -> RegSp {
        RegSp::X(r)
    }
}

impl RegSp {
    /// Construct from a raw 0..=31 encoding, reading 31 as the STACK POINTER.
    ///
    /// For a caller converting a FRAME-LAYOUT decision, where 31 legitimately
    /// names SP. A caller converting a register-ALLOCATOR number uses
    /// [`Reg::from_u8`], which refuses 31 -- no allocator in this tree has it in
    /// its file, so a 31 there is a bug. Before A8 those were the same
    /// function asked two different questions; now the return type says which
    /// question was asked.
    #[inline]
    pub fn from_u8(n: u8) -> Option<RegSp> {
        if n == 31 {
            Some(RegSp::Sp)
        } else {
            Reg::from_u8(n).map(RegSp::X)
        }
    }
}

/// The stack pointer. Accepted only by fields that read 31 as SP.
pub const SP: RegSp = RegSp::Sp;

// Convenience aliases
#[allow(dead_code)]
pub const FP: Reg = Reg::X29;
#[allow(dead_code)]
pub const LR: Reg = Reg::X30;

impl Reg {
    /// Return the 5-bit encoding value.
    #[inline]
    pub const fn enc(self) -> u32 {
        self as u32
    }

    /// Construct a `Reg` from a raw 0..=31 encoding without using `transmute`.
    ///
    /// Returns `None` if `n` is out of range. Used by the ARM64 backend to
    /// convert register-allocator outputs (`Arm64Register`) into emitter
    /// `Reg` values without panicking on regalloc bugs — the JIT contract is
    /// "never panic in production; bail to interpreter instead" (C11).
    #[inline]
    pub fn from_u8(n: u8) -> Option<Reg> {
        match n {
            0 => Some(Reg::X0),
            1 => Some(Reg::X1),
            2 => Some(Reg::X2),
            3 => Some(Reg::X3),
            4 => Some(Reg::X4),
            5 => Some(Reg::X5),
            6 => Some(Reg::X6),
            7 => Some(Reg::X7),
            8 => Some(Reg::X8),
            9 => Some(Reg::X9),
            10 => Some(Reg::X10),
            11 => Some(Reg::X11),
            12 => Some(Reg::X12),
            13 => Some(Reg::X13),
            14 => Some(Reg::X14),
            15 => Some(Reg::X15),
            16 => Some(Reg::X16),
            17 => Some(Reg::X17),
            18 => Some(Reg::X18),
            19 => Some(Reg::X19),
            20 => Some(Reg::X20),
            21 => Some(Reg::X21),
            22 => Some(Reg::X22),
            23 => Some(Reg::X23),
            24 => Some(Reg::X24),
            25 => Some(Reg::X25),
            26 => Some(Reg::X26),
            27 => Some(Reg::X27),
            28 => Some(Reg::X28),
            29 => Some(Reg::X29),
            30 => Some(Reg::X30),
            // 31 is not a general-purpose register -- see `RegSp::from_u8`.
            _ => None,
        }
    }

    /// Construct a `Reg` from a raw 0..=31 encoding, **refusing 31**.
    ///
    /// Since A8 this is exactly [`Reg::from_u8`]: `Reg` has no 31 at all, so
    /// both refuse it. It is kept because its NAME states the caller's question
    /// -- "this number came out of a register ALLOCATOR" -- and no allocator in
    /// this tree has 31 in its file (`regalloc::ARM64_LOCAL_GPRS` is X19-X28,
    /// `regalloc::ARM64_GP_LINEAR_SCAN` excludes it), so a 31 here is a bug.
    ///
    /// Before A8 it was the one place provenance could be checked: `XZR` and
    /// `Reg::SP` were the same value, and `from_u8` answered `Reg::SP` for a
    /// frame-layout caller while this refused for an allocator caller. That
    /// distinction is now carried by the return TYPE instead: a frame-layout
    /// caller that means SP asks [`RegSp::from_u8`].
    #[inline]
    pub fn from_u8_gp(n: u8) -> Option<Reg> {
        if n == 31 {
            return None;
        }
        Reg::from_u8(n)
    }

    // `is_sp_or_zr` used to live here: "is this `Reg` encoding 31?". After A8 a
    // `Reg` cannot be 31, so it answered `false` for every value it could be
    // given. It had no caller outside its own test and was removed rather than
    // left as a predicate that looks like it checks something.
}

/// An ARM64 FP/SIMD register (D0–D31 for double, S0–S31 for single,
/// V0–V31 for NEON vector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
pub enum FpReg {
    D0 = 0,
    D1 = 1,
    D2 = 2,
    D3 = 3,
    D4 = 4,
    D5 = 5,
    D6 = 6,
    D7 = 7,
    D8 = 8,
    D9 = 9,
    D10 = 10,
    D11 = 11,
    D12 = 12,
    D13 = 13,
    D14 = 14,
    D15 = 15,
    D16 = 16,
    D17 = 17,
    D18 = 18,
    D19 = 19,
    D20 = 20,
    D21 = 21,
    D22 = 22,
    D23 = 23,
    D24 = 24,
    D25 = 25,
    D26 = 26,
    D27 = 27,
    D28 = 28,
    D29 = 29,
    D30 = 30,
    D31 = 31,
}

impl FpReg {
    #[inline]
    pub const fn enc(self) -> u32 {
        self as u32
    }

    /// Construct an `FpReg` from a raw 0..=31 encoding without using `transmute`.
    ///
    /// Returns `None` if `n` is out of range. Used by the ARM64 backend to
    /// convert register-allocator outputs (`Arm64Register` with the FP-bias
    /// stripped) into emitter `FpReg` values without panicking on regalloc
    /// bugs — the JIT contract is "never panic in production; bail to
    /// interpreter instead" (C11).
    #[inline]
    pub fn from_u8(n: u8) -> Option<FpReg> {
        match n {
            0 => Some(FpReg::D0),
            1 => Some(FpReg::D1),
            2 => Some(FpReg::D2),
            3 => Some(FpReg::D3),
            4 => Some(FpReg::D4),
            5 => Some(FpReg::D5),
            6 => Some(FpReg::D6),
            7 => Some(FpReg::D7),
            8 => Some(FpReg::D8),
            9 => Some(FpReg::D9),
            10 => Some(FpReg::D10),
            11 => Some(FpReg::D11),
            12 => Some(FpReg::D12),
            13 => Some(FpReg::D13),
            14 => Some(FpReg::D14),
            15 => Some(FpReg::D15),
            16 => Some(FpReg::D16),
            17 => Some(FpReg::D17),
            18 => Some(FpReg::D18),
            19 => Some(FpReg::D19),
            20 => Some(FpReg::D20),
            21 => Some(FpReg::D21),
            22 => Some(FpReg::D22),
            23 => Some(FpReg::D23),
            24 => Some(FpReg::D24),
            25 => Some(FpReg::D25),
            26 => Some(FpReg::D26),
            27 => Some(FpReg::D27),
            28 => Some(FpReg::D28),
            29 => Some(FpReg::D29),
            30 => Some(FpReg::D30),
            31 => Some(FpReg::D31),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Condition codes
// ---------------------------------------------------------------------------

/// ARM64 condition codes matching the 4-bit encoding in the ISA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
pub enum Cond {
    /// Equal (Z == 1)
    EQ = 0b0000,
    /// Not equal (Z == 0)
    NE = 0b0001,
    /// Carry set / unsigned higher or same (C == 1)
    HS = 0b0010,
    /// Carry clear / unsigned lower (C == 0)
    LO = 0b0011,
    /// Minus / negative (N == 1)
    MI = 0b0100,
    /// Plus / positive or zero (N == 0)
    PL = 0b0101,
    /// Overflow (V == 1)
    VS = 0b0110,
    /// No overflow (V == 0)
    VC = 0b0111,
    /// Unsigned higher (C == 1 && Z == 0)
    HI = 0b1000,
    /// Unsigned lower or same (C == 0 || Z == 1)
    LS = 0b1001,
    /// Signed greater or equal (N == V)
    GE = 0b1010,
    /// Signed less than (N != V)
    LT = 0b1011,
    /// Signed greater than (Z == 0 && N == V)
    GT = 0b1100,
    /// Signed less or equal (Z == 1 || N != V)
    LE = 0b1101,
    /// Always (unconditional)
    AL = 0b1110,
    /// Never (unconditional, rarely used)
    NV = 0b1111,
}

impl Cond {
    #[inline]
    pub fn enc(self) -> u32 {
        self as u32
    }

    /// The logical negation of this condition (the ISA flips bit 0). `AL` and
    /// `NV` invert to each other, and both mean "always" in A64.
    #[inline]
    pub fn invert(self) -> Cond {
        match self {
            Cond::EQ => Cond::NE,
            Cond::NE => Cond::EQ,
            Cond::HS => Cond::LO,
            Cond::LO => Cond::HS,
            Cond::MI => Cond::PL,
            Cond::PL => Cond::MI,
            Cond::VS => Cond::VC,
            Cond::VC => Cond::VS,
            Cond::HI => Cond::LS,
            Cond::LS => Cond::HI,
            Cond::GE => Cond::LT,
            Cond::LT => Cond::GE,
            Cond::GT => Cond::LE,
            Cond::LE => Cond::GT,
            Cond::AL => Cond::NV,
            Cond::NV => Cond::AL,
        }
    }
}

// Aliases
#[allow(dead_code)]
pub const CS: Cond = Cond::HS;
#[allow(dead_code)]
pub const CC: Cond = Cond::LO;

// ---------------------------------------------------------------------------
// NEON arrangement specifiers
// ---------------------------------------------------------------------------

/// NEON vector arrangement for LD1/ST1/vector-ALU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum VectorArrangement {
    S4,  // 4xS (i32x4 / f32x4)
    D2,  // 2xD (i64x2 / f64x2)
    H8,  // 8xH (i16x8)
    B16, // 16xB (i8x16)
}

/// Complete 64/128-bit AdvSIMD lane arrangement specifier (`8B`, `16B`, `8H`, `4S`, `2D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonArr {
    B8,
    B16,
    H8,
    S4,
    D2,
}

impl NeonArr {
    #[inline]
    const fn q_size(self) -> (u32, u32) {
        match self {
            Self::B8 => (0, 0b00),
            Self::B16 => (1, 0b00),
            Self::H8 => (1, 0b01),
            Self::S4 => (1, 0b10),
            Self::D2 => (1, 0b11),
        }
    }
}

// ---------------------------------------------------------------------------
// Emitter
// ---------------------------------------------------------------------------

/// ARM64 instruction emitter. Appends encoded instructions to an internal
/// byte buffer that can later be copied into executable memory.
pub struct Aarch64Emitter {
    code: Vec<u8>,
    /// Sticky flag set when a branch/patch target offset does not fit the
    /// instruction's immediate field (e.g. a B/BL beyond ±128 MB, a
    /// conditional/CBZ branch beyond ±1 MB, or a TBZ beyond ±32 KB).
    ///
    /// AArch64 branch immediates are masked into a fixed-width field, so an
    /// out-of-range offset would silently wrap to a wrong target and corrupt
    /// control flow. Rather than miscompile, the encoder/patcher records the
    /// overflow here (in addition to a hard `debug_assert!`) and the codegen
    /// driver bails to the interpreter — mirroring the x86-64 backend's
    /// `ExecutableBuffer::overflowed` rel8/rel32 `DisplacementOverflow`
    /// handling (`jit/src/lib.rs`).
    overflow: bool,
}

#[allow(dead_code)]
impl Aarch64Emitter {
    /// Create a new emitter with an empty code buffer.
    pub fn new() -> Self {
        Self {
            code: Vec::with_capacity(1024),
            overflow: false,
        }
    }

    /// Create a new emitter pre-sized to `capacity` bytes.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            code: Vec::with_capacity(capacity),
            overflow: false,
        }
    }

    /// Consume the emitter and return its generated machine code buffer.
    pub fn into_code(self) -> Vec<u8> {
        self.code
    }

    /// Return a reference to the generated machine code.
    pub fn code(&self) -> &[u8] {
        &self.code
    }

    /// Whether any branch encoder or patch helper has seen an out-of-range
    /// offset since this emitter was created. When `true`, the generated code
    /// contains at least one truncated branch target and MUST NOT be executed;
    /// the codegen driver should discard it and fall back to the interpreter.
    ///
    /// The flag is sticky: once set it stays set, so a single check after all
    /// emission/patching is sufficient.
    ///
    /// The production reader is `aarch64_backend::emit_machine_code`, which
    /// checks it after the branch/literal patch loops and returns `None`
    /// (bail to the interpreter) when set. That check was missing until
    /// 2026-07-26 — this flag existed, was documented as the release-build
    /// protection, and had no caller outside these tests, so a release
    /// `aarch64` build emitted truncated branches as executable code.
    #[inline]
    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    /// Record a branch-offset range overflow: trips a hard `debug_assert!`
    /// (loud failure in debug builds / tests) and sets the sticky
    /// [`overflowed`](Self::overflowed) flag so release builds bail to the
    /// interpreter instead of executing a wrong-target branch.
    #[inline]
    #[cfg_attr(not(debug_assertions), allow(unused_variables))]
    fn mark_branch_overflow(&mut self, kind: &str, delta: i64) {
        debug_assert!(
            false,
            "aarch64 {kind} branch offset {delta} out of range — would truncate to a wrong target"
        );
        self.overflow = true;
    }

    /// Flag a signed 9-bit offset (`-256..=255`) that the unscaled and
    /// pre/post-index forms cannot hold. Masking it would encode a different
    /// address; the sticky flag makes the caller discard the buffer instead.
    #[inline]
    fn check_simm9(&mut self, simm9: i16) {
        if !(-256..=255).contains(&simm9) {
            self.overflow = true;
        }
    }

    /// Flag an `ADD`/`SUB`/`CMP`/`CMN` immediate above 4095 (same reason).
    #[inline]
    fn check_imm12(&mut self, imm12: u16) {
        if imm12 > 0xFFF {
            self.overflow = true;
        }
    }

    /// Current offset (byte position) in the code buffer.
    pub fn offset(&self) -> usize {
        self.code.len()
    }

    /// Append a 32-bit little-endian instruction word.
    pub fn emit_u32(&mut self, inst: u32) {
        self.code.extend_from_slice(&inst.to_le_bytes());
    }

    // -----------------------------------------------------------------------
    // Arithmetic (register forms) — 64-bit (X) and 32-bit (W)
    // -----------------------------------------------------------------------

    // Data-processing (shifted register) format:
    //   sf(1) opc(2) 01011 shift(2) 0 Rm(5) imm6(6) Rn(5) Rd(5)

    /// ADD Xd, Xn, Xm  (64-bit)
    pub fn add(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        self.add_shifted(rd, rn, rm, ShiftType::LSL, 0, true);
    }

    /// ADD Wd, Wn, Wm  (32-bit)
    pub fn add_w(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        self.add_shifted(rd, rn, rm, ShiftType::LSL, 0, false);
    }

    /// ADD with optional shift, parameterized by sf (true = 64-bit).
    fn add_shifted(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        shift: ShiftType,
        amount: u8,
        sf: bool,
    ) {
        let inst = dp_shifted_reg(sf, 0b00, 0b01011, shift, 0, rm, amount, rn, rd);
        self.emit_u32(inst);
    }

    /// `ADD Xd, Xn, Xm, LSL #amount` (64-bit) -- the scaled-index form.
    ///
    /// Round 9 wave 13: array element addressing is `base + index * size`, and
    /// with `size` a power of two that is one instruction rather than a shift
    /// and an add. `amount` is a 6-bit field; the caller passes 0..=3 (the
    /// element widths a Java array has).
    pub fn add_lsl(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::LSL, amount, true);
    }

    /// `ADD Xd, Xn, Xm, LSR #amount` (64-bit).
    pub fn add_lsr(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::LSR, amount, true);
    }

    /// `ADD Xd, Xn, Xm, ASR #amount` (64-bit).
    pub fn add_asr(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::ASR, amount, true);
    }

    /// `ADD Wd, Wn, Wm, LSL #amount` (32-bit).
    pub fn add_lsl_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::LSL, amount, false);
    }

    /// `ADD Wd, Wn, Wm, LSR #amount` (32-bit).
    pub fn add_lsr_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::LSR, amount, false);
    }

    /// `ADD Wd, Wn, Wm, ASR #amount` (32-bit).
    pub fn add_asr_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.add_shifted(rd, rn, rm, ShiftType::ASR, amount, false);
    }

    /// ADDS Xd, Xn, Xm  (64-bit, sets flags)
    pub fn adds(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = dp_shifted_reg(true, 0b01, 0b01011, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// ADDS Wd, Wn, Wm  (32-bit, sets flags)
    pub fn adds_w(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = dp_shifted_reg(false, 0b01, 0b01011, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// SUB Xd, Xn, Xm  (64-bit)
    pub fn sub(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSL, 0, true);
    }

    /// SUB Wd, Wn, Wm  (32-bit)
    pub fn sub_w(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSL, 0, false);
    }

    /// `SUB Xd, Xn, Xm, LSL #amount` (64-bit).
    pub fn sub_lsl(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSL, amount, true);
    }

    /// `SUB Xd, Xn, Xm, LSR #amount` (64-bit).
    pub fn sub_lsr(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSR, amount, true);
    }

    /// `SUB Xd, Xn, Xm, ASR #amount` (64-bit).
    pub fn sub_asr(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::ASR, amount, true);
    }

    /// `SUB Wd, Wn, Wm, LSL #amount` (32-bit).
    pub fn sub_lsl_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSL, amount, false);
    }

    /// `SUB Wd, Wn, Wm, LSR #amount` (32-bit).
    pub fn sub_lsr_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::LSR, amount, false);
    }

    /// `SUB Wd, Wn, Wm, ASR #amount` (32-bit).
    pub fn sub_asr_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        amount: u8,
    ) {
        self.sub_shifted(rd, rn, rm, ShiftType::ASR, amount, false);
    }

    fn sub_shifted(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        shift: ShiftType,
        amount: u8,
        sf: bool,
    ) {
        let inst = dp_shifted_reg(sf, 0b10, 0b01011, shift, 0, rm, amount, rn, rd);
        self.emit_u32(inst);
    }

    /// SUBS Xd, Xn, Xm  (64-bit, sets flags)
    pub fn subs(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = dp_shifted_reg(true, 0b11, 0b01011, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// SUBS Wd, Wn, Wm  (32-bit, sets flags)
    pub fn subs_w(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = dp_shifted_reg(false, 0b11, 0b01011, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    // -- ADD/SUB immediate --
    // sf(1) op(1) S(1) 100010 sh(1) imm12(12) Rn(5) Rd(5)

    /// ADD Xd, Xn, #imm12  (64-bit immediate)
    pub fn add_imm(
        &mut self,
        rd: impl Into<RegSp>,
        rn: impl Into<RegSp>,
        imm12: u16,
        shift12: bool,
    ) {
        self.check_imm12(imm12);
        let inst = addsub_imm(true, false, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// ADD Wd, Wn, #imm12  (32-bit immediate)
    pub fn add_imm_w(&mut self, rd: Reg, rn: Reg, imm12: u16, shift12: bool) {
        self.check_imm12(imm12);
        let inst = addsub_imm(false, false, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// ADDS Xd, Xn, #imm12  (64-bit immediate, flag-setting)
    pub fn adds_imm(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm12: u16,
        shift12: bool,
    ) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(true, false, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// ADDS Wd, Wn, #imm12  (32-bit immediate, flag-setting)
    pub fn adds_imm_w(&mut self, rd: Reg, rn: Reg, imm12: u16, shift12: bool) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(false, false, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// SUB Xd, Xn, #imm12  (64-bit immediate)
    pub fn sub_imm(
        &mut self,
        rd: impl Into<RegSp>,
        rn: impl Into<RegSp>,
        imm12: u16,
        shift12: bool,
    ) {
        self.check_imm12(imm12);
        let inst = addsub_imm(true, true, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// SUB Wd, Wn, #imm12  (32-bit immediate)
    pub fn sub_imm_w(&mut self, rd: Reg, rn: Reg, imm12: u16, shift12: bool) {
        self.check_imm12(imm12);
        let inst = addsub_imm(false, true, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// SUBS Xd, Xn, #imm12  (64-bit immediate, flag-setting)
    pub fn subs_imm(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm12: u16,
        shift12: bool,
    ) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(true, true, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    /// SUBS Wd, Wn, #imm12  (32-bit immediate, flag-setting)
    pub fn subs_imm_w(&mut self, rd: Reg, rn: Reg, imm12: u16, shift12: bool) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(false, true, imm12, shift12, rn, rd);
        self.emit_u32(inst);
    }

    // -- MUL / MADD / MSUB / SMULH / UMULH / SMULL --
    // Data-processing (3 source): sf(1) 00 11011 op31(3) Rm(5) o0(1) Ra(5) Rn(5) Rd(5)

    /// SMULH Xd, Xn, Xm  (signed high 64 bits of 64x64 -> 128 product)
    pub fn smulh(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_3src(true, 0b010, rm, 0, XZR, rn, rd);
        self.emit_u32(inst);
    }

    /// UMULH Xd, Xn, Xm  (unsigned high 64 bits of 64x64 -> 128 product)
    pub fn umulh(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_3src(true, 0b110, rm, 0, XZR, rn, rd);
        self.emit_u32(inst);
    }

    /// SMADDL Xd, Wn, Wm, Xa  (Xd = Xa + sext(Wn) * sext(Wm))
    pub fn smaddl(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        ra: impl Into<RegZr>,
    ) {
        let inst = dp_3src(true, 0b001, rm, 0, ra, rn, rd);
        self.emit_u32(inst);
    }

    /// SMULL Xd, Wn, Wm  (signed 32x32 -> 64 product)
    pub fn smull(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.smaddl(rd, rn, rm, XZR);
    }

    /// MUL Xd, Xn, Xm  (alias for MADD Xd, Xn, Xm, XZR)
    pub fn mul(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.madd(rd, rn, rm, XZR);
    }

    /// MUL Wd, Wn, Wm  (32-bit)
    pub fn mul_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.madd_w(rd, rn, rm, XZR);
    }

    /// MADD Xd, Xn, Xm, Xa  (Xd = Xa + Xn*Xm)
    pub fn madd(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        ra: impl Into<RegZr>,
    ) {
        let inst = dp_3src(true, 0b000, rm, 0, ra, rn, rd);
        self.emit_u32(inst);
    }

    /// MADD Wd, Wn, Wm, Wa  (32-bit)
    pub fn madd_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        ra: impl Into<RegZr>,
    ) {
        let inst = dp_3src(false, 0b000, rm, 0, ra, rn, rd);
        self.emit_u32(inst);
    }

    /// MSUB Xd, Xn, Xm, Xa  (Xd = Xa - Xn*Xm)
    pub fn msub(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        let inst = dp_3src(true, 0b000, rm, 1, ra, rn, rd);
        self.emit_u32(inst);
    }

    /// MSUB Wd, Wn, Wm, Wa  (32-bit)
    pub fn msub_w(&mut self, rd: Reg, rn: Reg, rm: Reg, ra: Reg) {
        let inst = dp_3src(false, 0b000, rm, 1, ra, rn, rd);
        self.emit_u32(inst);
    }

    /// SDIV Xd, Xn, Xm  (64-bit)
    pub fn sdiv(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        // sf=1, op=0b00, S=0, opcode2=0b000110 (11 = SDIV)
        // 1 0 0 11010110 Rm(5) 00001 1 Rn(5) Rd(5)
        let inst = dp_2src(true, rm, 0b000011, rn, rd);
        self.emit_u32(inst);
    }

    /// SDIV Wd, Wn, Wm  (32-bit)
    pub fn sdiv_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_2src(false, rm, 0b000011, rn, rd);
        self.emit_u32(inst);
    }

    /// UDIV Xd, Xn, Xm  (64-bit)
    pub fn udiv(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_2src(true, rm, 0b000010, rn, rd);
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // Logic (shifted register)
    // -----------------------------------------------------------------------
    // sf(1) opc(2) 01010 shift(2) N(1) Rm(5) imm6(6) Rn(5) Rd(5)

    /// AND Xd, Xn, Xm
    pub fn and(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = logic_shifted(true, 0b00, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// ORR Xd, Xn, Xm
    pub fn orr(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = logic_shifted(true, 0b01, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// EOR Xd, Xn, Xm
    pub fn eor(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = logic_shifted(true, 0b10, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// ANDS Xd, Xn, Xm  (AND + set flags)
    pub fn ands(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = logic_shifted(true, 0b11, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// ANDS Wd, Wn, Wm  (32-bit AND + set flags)
    pub fn ands_w(&mut self, rd: impl Into<RegZr>, rn: impl Into<RegZr>, rm: impl Into<RegZr>) {
        let inst = logic_shifted(false, 0b11, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// TST Wn, Wm  (alias for ANDS WZR, Wn, Wm)
    pub fn tst_w(&mut self, rn: Reg, rm: Reg) {
        self.ands_w(XZR, rn, rm);
    }

    /// BIC Xd, Xn, Xm  (AND NOT)
    pub fn bic(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        // BIC = opc=00, N=1
        let inst = logic_shifted(true, 0b00, ShiftType::LSL, 1, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // Shift (register) — aliases of data-processing (2 source)
    // -----------------------------------------------------------------------

    /// LSL Xd, Xn, Xm  (logical shift left, variable)
    pub fn lsl(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        // LSLV: opcode = 0b001000
        let inst = dp_2src(true, rm, 0b001000, rn, rd);
        self.emit_u32(inst);
    }

    /// LSR Xd, Xn, Xm  (logical shift right, variable)
    pub fn lsr(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        // LSRV: opcode = 0b001001
        let inst = dp_2src(true, rm, 0b001001, rn, rd);
        self.emit_u32(inst);
    }

    /// ASR Xd, Xn, Xm  (arithmetic shift right, variable)
    pub fn asr(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        // ASRV: opcode = 0b001010
        let inst = dp_2src(true, rm, 0b001010, rn, rd);
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // Compare (aliases)
    // -----------------------------------------------------------------------

    /// CMP Xn, Xm  (alias for SUBS XZR, Xn, Xm)
    pub fn cmp(&mut self, rn: Reg, rm: Reg) {
        self.subs(XZR, rn, rm);
    }

    /// CMP Xn, #imm12
    pub fn cmp_imm(&mut self, rn: impl Into<RegSp>, imm12: u16) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(true, true, imm12, false, rn, XZR);
        self.emit_u32(inst);
    }

    /// CMN Xn, Xm  (alias for ADDS XZR, Xn, Xm)
    pub fn cmn(&mut self, rn: Reg, rm: Reg) {
        self.adds(XZR, rn, rm);
    }

    /// TST Xn, Xm  (alias for ANDS XZR, Xn, Xm)
    pub fn tst(&mut self, rn: Reg, rm: Reg) {
        self.ands(XZR, rn, rm);
    }

    // -----------------------------------------------------------------------
    // Move (register + immediate)
    // -----------------------------------------------------------------------

    /// MOV Xd, Xm  (alias for ORR Xd, XZR, Xm)
    pub fn mov(&mut self, rd: Reg, rm: Reg) {
        self.orr(rd, XZR, rm);
    }

    /// MOVZ Xd, #imm16, LSL #shift  (move wide with zero)
    /// `shift` must be 0, 16, 32, or 48.
    pub fn movz(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(true, 0b10, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// MOVZ Wd, #imm16, LSL #shift  (32-bit)
    /// `shift` must be 0 or 16.
    pub fn movz_w(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(false, 0b10, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// MOVK Xd, #imm16, LSL #shift  (move wide with keep)
    pub fn movk(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(true, 0b11, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// MOVK Wd, #imm16, LSL #shift  (32-bit)
    pub fn movk_w(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(false, 0b11, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// MOVN Xd, #imm16, LSL #shift  (move wide with NOT)
    pub fn movn(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(true, 0b00, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// MOVN Wd, #imm16, LSL #shift  (32-bit)
    pub fn movn_w(&mut self, rd: Reg, imm16: u16, shift: u8) {
        let inst = move_wide(false, 0b00, shift, imm16, rd);
        self.emit_u32(inst);
    }

    /// Move an arbitrary 64-bit immediate into Xd using MOVZ + up to 3 MOVK.
    /// Generates the shortest possible sequence (1–4 instructions).
    pub fn mov_imm64(&mut self, rd: Reg, imm: u64) {
        let chunks: [u16; 4] = [
            (imm & 0xFFFF) as u16,
            ((imm >> 16) & 0xFFFF) as u16,
            ((imm >> 32) & 0xFFFF) as u16,
            ((imm >> 48) & 0xFFFF) as u16,
        ];

        let zero_count = chunks.iter().filter(|&&c| c == 0).count();
        let ffff_count = chunks.iter().filter(|&&c| c == 0xFFFF).count();

        if ffff_count > zero_count {
            // MOVN strategy: more efficient when most halfwords are 0xFFFF.
            // MOVN Xd, #inv_chunk, LSL#(first_pos) sets the register to the
            // bitwise NOT of (inv_chunk << first_pos), i.e. all 1s except
            // the chosen halfword. Then MOVK patches remaining non-0xFFFF chunks.
            let not_imm = !imm;
            let not_chunks: [u16; 4] = [
                (not_imm & 0xFFFF) as u16,
                ((not_imm >> 16) & 0xFFFF) as u16,
                ((not_imm >> 32) & 0xFFFF) as u16,
                ((not_imm >> 48) & 0xFFFF) as u16,
            ];

            let mut did_movn = false;
            for (i, (&chunk, &nc)) in chunks.iter().zip(not_chunks.iter()).enumerate() {
                if chunk == 0xFFFF {
                    continue;
                }
                if !did_movn {
                    self.movn(rd, nc, (i as u8) * 16);
                    did_movn = true;
                } else {
                    self.movk(rd, chunk, (i as u8) * 16);
                }
            }
            if !did_movn {
                // All chunks are 0xFFFF → value is u64::MAX (-1).
                self.movn(rd, 0, 0);
            }
        } else {
            // MOVZ strategy: MOVZ the first NON-ZERO halfword, then MOVK the
            // remaining non-zero ones. The previous loop MOVZ'd halfword 0 even
            // when it was zero, so e.g. `0x1_0000` cost `MOVZ #0; MOVK #1, LSL
            // #16` instead of the single `MOVZ #1, LSL #16`. Only the all-zero
            // value needs `MOVZ #0`.
            match chunks.iter().position(|&c| c != 0) {
                None => self.movz(rd, 0, 0),
                Some(first) => {
                    // Cast: `first` is an index into a 4-element array.
                    self.movz(rd, chunks[first], (first as u8) * 16);
                    for (i, &chunk) in chunks.iter().enumerate().skip(first + 1) {
                        if chunk != 0 {
                            self.movk(rd, chunk, (i as u8) * 16);
                        }
                    }
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Load / Store
    // -----------------------------------------------------------------------

    /// LDR Xt, [Xn, Xm]  (register offset, 64-bit)
    pub fn ldr_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        // size=11, V=0, opc=01, 1 Rm option(011=LSL) S(0) 10 Rn Rt
        let inst = ldst_reg_offset(0b11, 0, 0b01, rm, 0b011, 0, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// LDR Xt, [Xn, #imm]  (unsigned offset, 64-bit)
    ///
    /// `imm` is in BYTES. Returns `false`, emitting nothing, unless it is a
    /// multiple of 8 in `0..=32760`; see [`Aarch64Emitter::scaled_imm12`] for
    /// why the encoder refuses rather than rounds.
    #[must_use]
    pub fn ldr_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 8) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b11, 0, 0b01, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDR Wt, [Xn, #imm]  (unsigned offset, 32-bit)
    ///
    /// `imm` is in BYTES and must be a multiple of 4 in `0..=16380`. See
    /// [`Aarch64Emitter::ldr_imm`].
    #[must_use]
    pub fn ldr_imm_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 4) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b10, 0, 0b01, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDRB Wt, [Xn, #imm]  (unsigned offset, ZERO-EXTENDING BYTE load).
    ///
    /// `imm` is a byte count and is NOT scaled -- the byte form's `imm12` is in
    /// units of 1, so the encodable range is `0..=4095`. The width matters: the
    /// safepoint flag this exists for is a Rust `AtomicBool`, i.e. exactly ONE
    /// byte, and the `GcBarrier` fields that follow it in memory
    /// (`gc_generation: AtomicU64`, ...) are not zero. Reading it with the
    /// 64-bit `ldr_imm` would fold those bytes into the test and make a
    /// safepoint poll fire whenever the generation counter is nonzero -- i.e.
    /// always, after the first collection.
    ///
    /// Returns `false`, emitting nothing, when `imm > 4095`.
    #[must_use]
    pub fn ldrb_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 1) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b00, 0, 0b01, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDRH Wt, [Xn|SP, #imm]  (unsigned offset, ZERO-EXTENDING halfword
    /// load; round 9 wave 10, for the backend's `MemLoad` pseudo-op).
    ///
    /// `imm` is in BYTES and must be a multiple of 2 in `0..=8190`; anything
    /// else returns `false` and emits nothing (see [`Self::scaled_imm12`]).
    #[must_use]
    pub fn ldrh_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 2) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b01, 0, 0b01, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// STRB Wt, [Xn|SP, #imm]  (unsigned offset, BYTE store; round 9 wave 10).
    ///
    /// `imm` is an unscaled byte count in `0..=4095`; anything else returns
    /// `false` and emits nothing.
    #[must_use]
    pub fn strb_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 1) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b00, 0, 0b00, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// STRH Wt, [Xn|SP, #imm]  (unsigned offset, HALFWORD store; round 9
    /// wave 10).
    ///
    /// `imm` is in BYTES and must be a multiple of 2 in `0..=8190`; anything
    /// else returns `false` and emits nothing.
    #[must_use]
    pub fn strh_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 2) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b01, 0, 0b00, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// Scale a byte offset into the unsigned-offset form's `imm12` field, or
    /// refuse.
    ///
    /// # The bits
    ///
    /// [`ldst_unsigned_imm`] lays `imm12` into bits 21:10 and masks it with
    /// `0xFFF`. The field is 12 bits wide and holds the offset in units of the
    /// ACCESS SIZE, so the encodable byte range is `0..=4095*scale` and every
    /// value must be a multiple of `scale`.
    ///
    /// # Why this refuses instead of rounding
    ///
    /// Callers pass a `u16`, which reaches 65535. The previous encoders wrote
    /// `imm >> 3` straight into the field: `65535 >> 3` is 8191, a THIRTEEN-bit
    /// value, and `& 0xFFF` silently discarded the top bit. So
    /// `str_imm(.., 32768)` encoded as an offset of **0** -- a store to the
    /// wrong address, in the same instruction family and with the same silence
    /// as the ADD/SUB-immediate truncation this backend already had to fix once
    /// (`aarch64_backend::emit_addsub_imm_safe`). A misaligned offset was
    /// equally quiet: `imm >> 3` rounds it down and the access lands short.
    ///
    /// The one production caller happened to range-check first, but that is a
    /// caller's discipline. The encoding's contract belongs to the encoder, so
    /// the refusal belongs here.
    fn scaled_imm12(imm: u16, scale: u16) -> Option<u16> {
        if imm % scale != 0 {
            return None;
        }
        let scaled = imm / scale;
        if scaled > 0xFFF {
            return None;
        }
        Some(scaled)
    }

    /// STR Xt, [Xn, Xm]  (register offset, 64-bit)
    pub fn str_reg(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        let inst = ldst_reg_offset(0b11, 0, 0b00, rm, 0b011, 0, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// STR Xt, [Xn, #imm]  (unsigned offset, 64-bit)
    ///
    /// `imm` is in BYTES and must be a multiple of 8 in `0..=32760`. See
    /// [`Aarch64Emitter::ldr_imm`].
    #[must_use]
    pub fn str_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 8) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b11, 0, 0b00, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// STR Wt, [Xn, #imm]  (unsigned offset, 32-bit)
    ///
    /// `imm` is in BYTES and must be a multiple of 4 in `0..=16380`. See
    /// [`Aarch64Emitter::ldr_imm`].
    #[must_use]
    pub fn str_imm_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 4) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b10, 0, 0b00, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDUR Xt, [Xn, #simm9]  (unscaled signed offset, 64-bit, no writeback).
    ///
    /// Bug-fix (ARM64 BUG #1): plain offset load for negative or non-8-aligned
    /// offsets that fit in the 9-bit signed range (−256..=255). Unlike `ldr_pre`
    /// this does **not** mutate the base register `Xn`, so it is safe for
    /// frame-slot reloads addressed off FP/SP. `simm9` is in bytes (unscaled);
    /// the caller must ensure −256 <= simm9 <= 255.
    pub fn ldur(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=11, V=0, opc=01 (LDUR, 64-bit)
        let inst = ldst_unscaled_imm(0b11, 0, 0b01, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STUR Xt, [Xn, #simm9]  (unscaled signed offset, 64-bit, no writeback).
    ///
    /// Bug-fix (ARM64 BUG #1): plain offset store counterpart to [`ldur`].
    pub fn stur(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=11, V=0, opc=00 (STUR, 64-bit)
        let inst = ldst_unscaled_imm(0b11, 0, 0b00, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDUR Wt, [Xn|SP, #simm9]  (unscaled signed offset, 32-bit zero-extending)
    pub fn ldur_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b10, 0, 0b01, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STUR Wt, [Xn|SP, #simm9]  (unscaled signed offset, 32-bit)
    pub fn stur_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b10, 0, 0b00, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDURSW Xt, [Xn|SP, #simm9]  (unscaled signed offset, 32-bit sign-extending to 64-bit)
    pub fn ldursw(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b10, 0, 0b10, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDURB Wt, [Xn|SP, #simm9]  (unscaled signed offset, zero-extending byte)
    pub fn ldurb(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b00, 0, 0b01, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STURB Wt, [Xn|SP, #simm9]  (unscaled signed offset, byte)
    pub fn sturb(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b00, 0, 0b00, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDURH Wt, [Xn|SP, #simm9]  (unscaled signed offset, zero-extending halfword)
    pub fn ldurh(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b01, 0, 0b01, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STURH Wt, [Xn|SP, #simm9]  (unscaled signed offset, halfword)
    pub fn sturh(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b01, 0, 0b00, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDURSB Xt, [Xn|SP, #simm9]  (unscaled signed offset, sign-extending byte to 64-bit)
    pub fn ldursb_x(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b00, 0, 0b10, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDURSH Xt, [Xn|SP, #simm9]  (unscaled signed offset, sign-extending halfword to 64-bit)
    pub fn ldursh_x(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b01, 0, 0b10, simm9, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDP Dt1, Dt2, [Xn|SP, #imm]  (64-bit FP pair load, multiple of 8 in -512..=504)
    #[must_use]
    pub fn ldp_d(&mut self, vt1: FpReg, vt2: FpReg, rn: impl Into<RegSp>, imm: i16) -> bool {
        if imm % 8 != 0 {
            return false;
        }
        let scaled = imm / 8;
        if !(-64..=63).contains(&scaled) {
            return false;
        }
        let imm7 = (scaled as u32) & 0x7F;
        let inst = 0x6D40_0000
            | (imm7 << 15)
            | (vt2.enc() << 10)
            | (rn.into().enc() << 5)
            | vt1.enc();
        self.emit_u32(inst);
        true
    }

    /// STP Dt1, Dt2, [Xn|SP, #imm]  (64-bit FP pair store, multiple of 8 in -512..=504)
    #[must_use]
    pub fn stp_d(&mut self, vt1: FpReg, vt2: FpReg, rn: impl Into<RegSp>, imm: i16) -> bool {
        if imm % 8 != 0 {
            return false;
        }
        let scaled = imm / 8;
        if !(-64..=63).contains(&scaled) {
            return false;
        }
        let imm7 = (scaled as u32) & 0x7F;
        let inst = 0x6D00_0000
            | (imm7 << 15)
            | (vt2.enc() << 10)
            | (rn.into().enc() << 5)
            | vt1.enc();
        self.emit_u32(inst);
        true
    }

    /// LDR Xt, [Xn, #simm]!  (pre-index, 64-bit)
    pub fn ldr_pre(&mut self, rt: Reg, rn: Reg, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_pre_post(0b11, 0, 0b01, simm9, true, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// LDR Xt, [Xn], #simm  (post-index, 64-bit)
    pub fn ldr_post(&mut self, rt: Reg, rn: Reg, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_pre_post(0b11, 0, 0b01, simm9, false, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// STR Xt, [Xn, #simm]!  (pre-index, 64-bit)
    pub fn str_pre(&mut self, rt: Reg, rn: Reg, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_pre_post(0b11, 0, 0b00, simm9, true, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// STR Xt, [Xn], #simm  (post-index, 64-bit)
    pub fn str_post(&mut self, rt: impl Into<RegZr>, rn: Reg, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_pre_post(0b11, 0, 0b00, simm9, false, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDP Xt1, Xt2, [Xn, #imm]  (signed offset, 64-bit pair)
    ///
    /// `imm` must be a multiple of 8 in `-512..=504`. Returns `false`,
    /// emitting nothing, otherwise -- see [`ldst_pair`] for the field widths
    /// and for what the old silent wrap encoded instead.
    #[must_use]
    pub fn ldp(
        &mut self,
        rt1: impl Into<RegZr>,
        rt2: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm: i16,
    ) -> bool {
        self.emit_pair(ldst_pair(0b10, 0, 1, 0b10, imm, rt2, rn, rt1))
    }

    /// STP Xt1, Xt2, [Xn, #imm]  (signed offset, 64-bit pair). See
    /// [`Aarch64Emitter::ldp`].
    #[must_use]
    pub fn stp(
        &mut self,
        rt1: impl Into<RegZr>,
        rt2: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm: i16,
    ) -> bool {
        self.emit_pair(ldst_pair(0b10, 0, 0, 0b10, imm, rt2, rn, rt1))
    }

    /// STP Xt1, Xt2, [Xn, #imm]!  (pre-index, 64-bit pair). See
    /// [`Aarch64Emitter::ldp`].
    #[must_use]
    pub fn stp_pre(
        &mut self,
        rt1: impl Into<RegZr>,
        rt2: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm: i16,
    ) -> bool {
        self.emit_pair(ldst_pair(0b10, 0, 0, 0b11, imm, rt2, rn, rt1))
    }

    /// LDP Xt1, Xt2, [Xn], #imm  (post-index, 64-bit pair). See
    /// [`Aarch64Emitter::ldp`].
    #[must_use]
    pub fn ldp_post(
        &mut self,
        rt1: impl Into<RegZr>,
        rt2: impl Into<RegZr>,
        rn: impl Into<RegSp>,
        imm: i16,
    ) -> bool {
        self.emit_pair(ldst_pair(0b10, 0, 1, 0b01, imm, rt2, rn, rt1))
    }

    /// Emit an encoded pair op, or report the refusal `ldst_pair` returned.
    fn emit_pair(&mut self, encoded: Option<u32>) -> bool {
        match encoded {
            Some(inst) => {
                self.emit_u32(inst);
                true
            }
            None => false,
        }
    }

    // -----------------------------------------------------------------------
    // Branches
    // -----------------------------------------------------------------------

    /// B <offset>  (unconditional branch, PC-relative)
    /// `offset` is in bytes from the current instruction, must be 4-byte aligned.
    /// Returns the offset of this instruction for later patching.
    pub fn b(&mut self, offset: i32) -> usize {
        let pos = self.offset();
        if !imm26_fits(offset as i64) {
            self.mark_branch_overflow("B", offset as i64);
        }
        let imm26 = ((offset >> 2) as u32) & 0x03FF_FFFF;
        let inst = 0b000101_00_0000_0000_0000_0000_0000_0000u32 | imm26;
        self.emit_u32(inst);
        pos
    }

    /// BL <offset>  (branch with link)
    pub fn bl(&mut self, offset: i32) -> usize {
        let pos = self.offset();
        if !imm26_fits(offset as i64) {
            self.mark_branch_overflow("BL", offset as i64);
        }
        let imm26 = ((offset >> 2) as u32) & 0x03FF_FFFF;
        let inst = 0b100101_00_0000_0000_0000_0000_0000_0000u32 | imm26;
        self.emit_u32(inst);
        pos
    }

    /// BR Xn  (branch to register)
    pub fn br(&mut self, rn: impl Into<RegZr>) {
        // 1101011 0000 11111 000000 Rn 00000
        let inst = 0xD61F_0000 | (rn.into().enc() << 5);
        self.emit_u32(inst);
    }

    /// BLR Xn  (branch with link to register)
    pub fn blr(&mut self, rn: impl Into<RegZr>) {
        // 1101011 0001 11111 000000 Rn 00000
        let inst = 0xD63F_0000 | (rn.into().enc() << 5);
        self.emit_u32(inst);
    }

    /// RET {Xn}  (return, defaults to X30/LR)
    pub fn ret(&mut self, rn: Reg) {
        // 1101011 0010 11111 000000 Rn 00000
        let inst = 0xD65F_0000 | (rn.enc() << 5);
        self.emit_u32(inst);
    }

    /// RET (to LR)
    pub fn ret_lr(&mut self) {
        self.ret(LR);
    }

    /// B.cond <offset>  (conditional branch)
    /// `offset` is in bytes, must be 4-aligned, range +/- 1MB.
    pub fn b_cond(&mut self, cond: Cond, offset: i32) -> usize {
        let pos = self.offset();
        if !imm19_fits(offset as i64) {
            self.mark_branch_overflow("B.cond", offset as i64);
        }
        let imm19 = ((offset >> 2) as u32) & 0x7FFFF;
        // 0101010 0 imm19(19) 0 cond(4)
        let inst = 0x5400_0000 | (imm19 << 5) | cond.enc();
        self.emit_u32(inst);
        pos
    }

    /// CBZ Xt, <offset>  (compare and branch if zero, 64-bit)
    pub fn cbz(&mut self, rt: impl Into<RegZr>, offset: i32) -> usize {
        let pos = self.offset();
        if !imm19_fits(offset as i64) {
            self.mark_branch_overflow("CBZ", offset as i64);
        }
        let imm19 = ((offset >> 2) as u32) & 0x7FFFF;
        // sf=1, 011010 0 imm19 Rt
        let inst = 0xB400_0000 | (imm19 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// CBZ Wt, <offset>  (32-bit)
    pub fn cbz_w(&mut self, rt: impl Into<RegZr>, offset: i32) -> usize {
        let pos = self.offset();
        if !imm19_fits(offset as i64) {
            self.mark_branch_overflow("CBZ (W)", offset as i64);
        }
        let imm19 = ((offset >> 2) as u32) & 0x7FFFF;
        let inst = 0x3400_0000 | (imm19 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// CBNZ Xt, <offset>  (compare and branch if not zero, 64-bit)
    pub fn cbnz(&mut self, rt: impl Into<RegZr>, offset: i32) -> usize {
        let pos = self.offset();
        if !imm19_fits(offset as i64) {
            self.mark_branch_overflow("CBNZ", offset as i64);
        }
        let imm19 = ((offset >> 2) as u32) & 0x7FFFF;
        let inst = 0xB500_0000 | (imm19 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// CBNZ Wt, <offset>  (32-bit)
    pub fn cbnz_w(&mut self, rt: impl Into<RegZr>, offset: i32) -> usize {
        let pos = self.offset();
        if !imm19_fits(offset as i64) {
            self.mark_branch_overflow("CBNZ (W)", offset as i64);
        }
        let imm19 = ((offset >> 2) as u32) & 0x7FFFF;
        let inst = 0x3500_0000 | (imm19 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// TBZ Xt, #bit, <offset>  (test bit and branch if zero)
    /// `bit` is 0..63, `offset` in bytes (4-aligned), range +/- 32KB.
    pub fn tbz(&mut self, rt: impl Into<RegZr>, bit: u8, offset: i32) -> usize {
        let pos = self.offset();
        if !imm14_fits(offset as i64) {
            self.mark_branch_overflow("TBZ", offset as i64);
        }
        let imm14 = ((offset >> 2) as u32) & 0x3FFF;
        let b5 = ((bit as u32) >> 5) & 1;
        let b40 = (bit as u32) & 0x1F;
        // b5(1) 011011 0 b40(5) imm14(14) Rt(5)
        let inst = (b5 << 31) | 0x3600_0000 | (b40 << 19) | (imm14 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// TBNZ Xt, #bit, <offset>  (test bit and branch if not zero)
    pub fn tbnz(&mut self, rt: impl Into<RegZr>, bit: u8, offset: i32) -> usize {
        let pos = self.offset();
        if !imm14_fits(offset as i64) {
            self.mark_branch_overflow("TBNZ", offset as i64);
        }
        let imm14 = ((offset >> 2) as u32) & 0x3FFF;
        let b5 = ((bit as u32) >> 5) & 1;
        let b40 = (bit as u32) & 0x1F;
        let inst = (b5 << 31) | 0x3700_0000 | (b40 << 19) | (imm14 << 5) | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    // -----------------------------------------------------------------------
    // Address generation
    // -----------------------------------------------------------------------

    /// ADR Xd, <offset>  (PC-relative, +/- 1MB)
    pub fn adr(&mut self, rd: Reg, offset: i32) -> usize {
        let pos = self.offset();
        if !imm21_fits(offset as i64) {
            self.mark_branch_overflow("ADR", offset as i64);
        }
        let imm = offset as u32;
        let immlo = imm & 0x3;
        let immhi = (imm >> 2) & 0x7FFFF;
        let inst = (immlo << 29) | 0x1000_0000 | (immhi << 5) | rd.enc();
        self.emit_u32(inst);
        pos
    }

    // There is deliberately no `adrp`. The one that lived here took a BYTE
    // offset and packed it into imm21 as if it were a PAGE count, so any
    // non-zero argument addressed a page 4096 times further away than asked.
    // It had no caller. A correct one needs the absolute PC of the instruction
    // (ADRP is relative to its PAGE, not to itself), which an emitter writing
    // into a relocatable `Vec<u8>` does not know; add it together with that
    // plumbing, not before.

    /// Emit an ADR with a zero offset as a placeholder. Returns the byte offset
    /// of the instruction for later patching with `patch_adr`.
    pub fn load_label(&mut self, rd: Reg) -> usize {
        self.adr(rd, 0)
    }

    /// Emit a LDR Xt, <literal> instruction with a zero offset placeholder.
    /// Returns the byte offset for later patching with `patch_ldr_literal`.
    ///
    /// Encoding: `01 011 000 imm19 Rt` — loads a 64-bit value from PC + imm19*4.
    pub fn ldr_literal_x(&mut self, rt: impl Into<RegZr>) -> usize {
        let pos = self.offset();
        // opc=01, V=0, imm19=0, Rt
        let inst: u32 = 0x5800_0000 | rt.into().enc();
        self.emit_u32(inst);
        pos
    }

    /// Append a raw 64-bit constant to the code buffer (for literal pool entries).
    /// Returns the byte offset of the constant.
    pub fn emit_u64_data(&mut self, value: u64) -> usize {
        let pos = self.offset();
        self.code.extend_from_slice(&value.to_le_bytes());
        pos
    }

    // -----------------------------------------------------------------------
    // Patch helpers
    // -----------------------------------------------------------------------

    /// Patch a B or BL instruction at `offset` to branch to `target`.
    /// Both `offset` and `target` are byte positions in the code buffer.
    pub fn patch_branch(&mut self, offset: usize, target: usize) {
        let delta64 = target as i64 - offset as i64;
        if !imm26_fits(delta64) {
            self.mark_branch_overflow("B/BL patch", delta64);
        }
        let delta = delta64 as i32;
        let imm26 = ((delta >> 2) as u32) & 0x03FF_FFFF;
        // Read existing opcode to preserve B vs BL distinction.
        let existing = u32::from_le_bytes([
            self.code[offset],
            self.code[offset + 1],
            self.code[offset + 2],
            self.code[offset + 3],
        ]);
        let top6 = existing & 0xFC00_0000;
        let patched = top6 | imm26;
        let bytes = patched.to_le_bytes();
        self.code[offset..offset + 4].copy_from_slice(&bytes);
    }

    /// Patch a conditional branch at `offset` to target `target`: B.cond, CBZ,
    /// CBNZ (imm19), or TBZ/TBNZ (imm14).
    ///
    /// The field is chosen from the OPCODE of the word being patched. The
    /// previous version cleared bits 23:5 unconditionally, which is right for
    /// the imm19 family and wrong for TBZ/TBNZ: their bits 23:19 hold the low
    /// five bits of the TESTED BIT NUMBER, so patching one silently changed
    /// which bit it tested. A word that is none of these is refused (the
    /// overflow flag is set and the buffer must be discarded) rather than
    /// having a field written into an instruction that has no such field.
    pub fn patch_bcond(&mut self, offset: usize, target: usize) {
        let delta64 = target as i64 - offset as i64;
        let existing = u32::from_le_bytes([
            self.code[offset],
            self.code[offset + 1],
            self.code[offset + 2],
            self.code[offset + 3],
        ]);
        // Cast: a range-checked (or overflow-flagged) branch displacement.
        let delta = delta64 as i32;
        let patched = if existing & 0x7E00_0000 == 0x3600_0000 {
            // TBZ/TBNZ: b5(31) 011011 op(24) b40(23:19) imm14(18:5) Rt.
            if !imm14_fits(delta64) {
                self.mark_branch_overflow("TBZ/TBNZ patch", delta64);
            }
            let imm14 = ((delta >> 2) as u32) & 0x3FFF;
            (existing & !0x0007_FFE0) | (imm14 << 5)
        } else if existing & 0xFF00_0010 == 0x5400_0000 || existing & 0x7E00_0000 == 0x3400_0000 {
            // B.cond: 01010100 imm19(23:5) 0 cond.  CBZ/CBNZ: sf 011010 op imm19 Rt.
            if !imm19_fits(delta64) {
                self.mark_branch_overflow("B.cond/CBZ patch", delta64);
            }
            let imm19 = ((delta >> 2) as u32) & 0x7FFFF;
            (existing & !0x00FF_FFE0) | (imm19 << 5)
        } else {
            debug_assert!(
                false,
                "patch_bcond on {existing:#010x}, which is not B.cond/CBZ/CBNZ/TBZ/TBNZ"
            );
            self.overflow = true;
            return;
        };
        let bytes = patched.to_le_bytes();
        self.code[offset..offset + 4].copy_from_slice(&bytes);
    }

    /// Patch an ADR instruction at `offset` with the given target.
    pub fn patch_adr(&mut self, offset: usize, target: usize) {
        let delta64 = target as i64 - offset as i64;
        if !imm21_fits(delta64) {
            self.mark_branch_overflow("ADR patch", delta64);
        }
        let delta = delta64 as i32;
        let imm = delta as u32;
        let immlo = imm & 0x3;
        let immhi = (imm >> 2) & 0x7FFFF;
        let existing = u32::from_le_bytes([
            self.code[offset],
            self.code[offset + 1],
            self.code[offset + 2],
            self.code[offset + 3],
        ]);
        // Clear immhi (bits 23:5) and immlo (bits 30:29)
        let patched = (existing & 0x9F00_001F) | (immlo << 29) | (immhi << 5);
        let bytes = patched.to_le_bytes();
        self.code[offset..offset + 4].copy_from_slice(&bytes);
    }

    /// Patch a LDR (literal) instruction at `offset` so that it loads from `target`.
    /// The delta must be a multiple of 4 (both are instruction-aligned offsets).
    pub fn patch_ldr_literal(&mut self, offset: usize, target: usize) {
        let delta64 = target as i64 - offset as i64;
        if !imm19_fits(delta64) {
            self.mark_branch_overflow("LDR-literal patch", delta64);
        }
        let delta = delta64 as i32;
        let imm19 = ((delta >> 2) as u32) & 0x7FFFF;
        let existing = u32::from_le_bytes([
            self.code[offset],
            self.code[offset + 1],
            self.code[offset + 2],
            self.code[offset + 3],
        ]);
        // Clear imm19 field (bits 23:5), preserve opc/V/Rt.
        let patched = (existing & !0x00FF_FFE0) | (imm19 << 5);
        let bytes = patched.to_le_bytes();
        self.code[offset..offset + 4].copy_from_slice(&bytes);
    }

    // -----------------------------------------------------------------------
    // Floating-point instructions
    // -----------------------------------------------------------------------

    /// FMOV Dd, Dn  (double-precision register move)
    pub fn fmov_d(&mut self, rd: FpReg, rn: FpReg) {
        // 000 11110 01 1 0000 00 10000 Rn Rd
        let inst = 0x1E60_4000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FMOV Sd, Sn  (single-precision register move)
    pub fn fmov_s(&mut self, rd: FpReg, rn: FpReg) {
        // 000 11110 00 1 0000 00 10000 Rn Rd
        let inst = 0x1E20_4000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FMOV Dd, Xn  (general to FP, 64-bit)
    pub fn fmov_d_from_gp(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        // 1 00 11110 01 1 00 111 000000 Rn Rd
        let inst = 0x9E67_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FMOV Xd, Dn  (FP to general, 64-bit)
    pub fn fmov_gp_from_d(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        // 1 00 11110 01 1 00 110 000000 Rn Rd
        let inst = 0x9E66_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    // FP data-processing (2 source)
    // M(1) 0 S(1) 11110 ftype(2) 1 Rm(5) opcode(4) 10 Rn(5) Rd(5)

    fn fp_dp2(&mut self, double: bool, opcode: u32, rd: FpReg, rn: FpReg, rm: FpReg) {
        let ftype: u32 = if double { 0b01 } else { 0b00 };
        let inst = (0b00011110u32 << 24)
            | (ftype << 22)
            | (1 << 21)
            | (rm.enc() << 16)
            | (opcode << 12)
            | (0b10 << 10)
            | (rn.enc() << 5)
            | rd.enc();
        self.emit_u32(inst);
    }

    /// FADD Dd, Dn, Dm  (double)
    pub fn fadd_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(true, 0b0010, rd, rn, rm);
    }

    /// FADD Sd, Sn, Sm  (single)
    pub fn fadd_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(false, 0b0010, rd, rn, rm);
    }

    /// FSUB Dd, Dn, Dm  (double)
    pub fn fsub_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(true, 0b0011, rd, rn, rm);
    }

    /// FSUB Sd, Sn, Sm  (single)
    pub fn fsub_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(false, 0b0011, rd, rn, rm);
    }

    /// FMUL Dd, Dn, Dm  (double)
    pub fn fmul_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(true, 0b0000, rd, rn, rm);
    }

    /// FMUL Sd, Sn, Sm  (single)
    pub fn fmul_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(false, 0b0000, rd, rn, rm);
    }

    /// FDIV Dd, Dn, Dm  (double)
    pub fn fdiv_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(true, 0b0001, rd, rn, rm);
    }

    /// FDIV Sd, Sn, Sm  (single)
    pub fn fdiv_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.fp_dp2(false, 0b0001, rd, rn, rm);
    }

    /// FCMP Dn, Dm  (double)
    pub fn fcmp_d(&mut self, rn: FpReg, rm: FpReg) {
        // M=0 S=0 11110 01 1 Rm 00 1000 Rn 00 000
        let inst = 0x1E60_2000 | (rm.enc() << 16) | (rn.enc() << 5);
        self.emit_u32(inst);
    }

    /// FCMP Sn, Sm  (single)
    pub fn fcmp_s(&mut self, rn: FpReg, rm: FpReg) {
        let inst = 0x1E20_2000 | (rm.enc() << 16) | (rn.enc() << 5);
        self.emit_u32(inst);
    }

    /// SCVTF Dd, Xn  (signed int64 to double)
    pub fn scvtf_d_x(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        // sf=1, 00 11110 01 1 00 010 000000 Rn Rd
        let inst = 0x9E62_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SCVTF Sd, Wn  (signed int32 to single)
    pub fn scvtf_s_w(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        // sf=0, 00 11110 00 1 00 010 000000 Rn Rd
        let inst = 0x1E22_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SCVTF Dd, Wn  (signed int32 to double)
    pub fn scvtf_d_w(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x1E62_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FCVTZS Xd, Dn  (double to signed int64, round toward zero)
    pub fn fcvtzs_x_d(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        // sf=1, 00 11110 01 1 11 000 000000 Rn Rd
        let inst = 0x9E78_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    /// FCVTZS Wd, Sn  (single to signed int32, round toward zero)
    pub fn fcvtzs_w_s(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        // sf=0, 00 11110 00 1 11 000 000000 Rn Rd
        let inst = 0x1E38_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    /// FMOV Sd, Wn  (32-bit general to single, bit-pattern move)
    pub fn fmov_s_from_w(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        // 0 00 11110 00 1 00 111 000000 Rn Rd
        let inst = 0x1E27_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FMOV Wd, Sn  (single to 32-bit general, bit-pattern move; zero-extends
    /// into Xd)
    pub fn fmov_w_from_s(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        // 0 00 11110 00 1 00 110 000000 Rn Rd
        let inst = 0x1E26_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    /// SCVTF Sd, Xn  (signed int64 to single)
    pub fn scvtf_s_x(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x9E22_0000 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FCVTZS Wd, Dn  (double to signed int32, round toward zero, SATURATING at
    /// the 32-bit bounds -- which is `d2i`'s JVMS semantics; the 64-bit form
    /// saturates at the 64-bit bounds instead)
    pub fn fcvtzs_w_d(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        let inst = 0x1E78_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    /// FCVTZS Xd, Sn  (single to signed int64, round toward zero)
    pub fn fcvtzs_x_s(&mut self, rd: impl Into<RegZr>, rn: FpReg) {
        let inst = 0x9E38_0000 | (rn.enc() << 5) | rd.into().enc();
        self.emit_u32(inst);
    }

    /// FNEG Dd, Dn  (double negate)
    pub fn fneg_d(&mut self, rd: FpReg, rn: FpReg) {
        // 0 00 11110 01 1 0000 10 10000 Rn Rd
        let inst = 0x1E61_4000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FNEG Sd, Sn  (single negate)
    pub fn fneg_s(&mut self, rd: FpReg, rn: FpReg) {
        // 0 00 11110 00 1 0000 10 10000 Rn Rd
        let inst = 0x1E21_4000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FCVT Dd, Sn  (single to double)
    pub fn fcvt_d_s(&mut self, rd: FpReg, rn: FpReg) {
        // 0 00 11110 00 1 00 01 01 10000 Rn Rd
        let inst = 0x1E22_C000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FCVT Sd, Dn  (double to single)
    pub fn fcvt_s_d(&mut self, rd: FpReg, rn: FpReg) {
        // 0 00 11110 01 1 00 00 01 10000 Rn Rd
        let inst = 0x1E62_4000 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // FP load/store
    // -----------------------------------------------------------------------

    /// LDR Dt, [Xn, #imm]  (FP, 64-bit, unsigned offset)
    ///
    /// `imm` is in BYTES and must be a multiple of 8 in `0..=32760`; returns
    /// `false`, emitting nothing, otherwise. Same field and the same reason as
    /// [`Aarch64Emitter::ldr_imm`] -- the V bit changes which register file is
    /// addressed, not how the offset is encoded.
    #[must_use]
    pub fn ldr_fp_d(&mut self, rt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        // size=11, V=1, opc=01
        let Some(imm12) = Self::scaled_imm12(imm, 8) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b11, 1, 0b01, imm12, rn, rt.enc());
        self.emit_u32(inst);
        true
    }

    /// STR Dt, [Xn, #imm]  (FP, 64-bit, unsigned offset). See
    /// [`Aarch64Emitter::ldr_fp_d`].
    #[must_use]
    pub fn str_fp_d(&mut self, rt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 8) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b11, 1, 0b00, imm12, rn, rt.enc());
        self.emit_u32(inst);
        true
    }

    /// LDR St, [Xn, #imm]  (FP, 32-bit, unsigned offset). Multiple of 4 in
    /// `0..=16380`; see [`Aarch64Emitter::ldr_fp_d`].
    #[must_use]
    pub fn ldr_fp_s(&mut self, rt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 4) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b10, 1, 0b01, imm12, rn, rt.enc());
        self.emit_u32(inst);
        true
    }

    /// STR St, [Xn, #imm]  (FP, 32-bit, unsigned offset). See
    /// [`Aarch64Emitter::ldr_fp_s`].
    #[must_use]
    pub fn str_fp_s(&mut self, rt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 4) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b10, 1, 0b00, imm12, rn, rt.enc());
        self.emit_u32(inst);
        true
    }

    // -- Unscaled FP load/store (LDUR/STUR, FP variants) --------------------
    //
    // Bug-fix (aarch64 parity audit 2026-08-01): the scaled unsigned-offset
    // forms above (`ldr_fp_d` … `str_fp_s`) take a `u16` byte offset and cannot
    // express a NEGATIVE displacement. Every frame slot on this backend is at a
    // negative offset from FP, so the FP spill/reload path was handing them
    // `offset as u16`, which reinterprets e.g. −24 as 65512 and then scales it
    // — a load/store 64 KiB *above* FP, deep inside the caller's frame.
    //
    // This is the FP twin of "ARM64 BUG #1", which was fixed for the GPR
    // `Ldr`/`Str` lowering (see `ldur`/`stur` above) and left unfixed here.
    // These four emitters are the unscaled, non-writeback (`imm9`, −256..=255)
    // forms the fix routes negative offsets through.

    /// LDUR Dt, [Xn, #simm9]  (FP 64-bit, unscaled signed offset, no writeback).
    pub fn ldur_fp_d(&mut self, rt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=11, V=1, opc=01
        let inst = ldst_unscaled_imm(0b11, 1, 0b01, simm9, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// STUR Dt, [Xn, #simm9]  (FP 64-bit, unscaled signed offset, no writeback).
    pub fn stur_fp_d(&mut self, rt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=11, V=1, opc=00
        let inst = ldst_unscaled_imm(0b11, 1, 0b00, simm9, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// LDUR St, [Xn, #simm9]  (FP 32-bit, unscaled signed offset, no writeback).
    pub fn ldur_fp_s(&mut self, rt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=10, V=1, opc=01
        let inst = ldst_unscaled_imm(0b10, 1, 0b01, simm9, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// STUR St, [Xn, #simm9]  (FP 32-bit, unscaled signed offset, no writeback).
    pub fn stur_fp_s(&mut self, rt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        // size=10, V=1, opc=00
        let inst = ldst_unscaled_imm(0b10, 1, 0b00, simm9, rn, rt.enc());
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // NEON basics (i32x4)
    // -----------------------------------------------------------------------

    /// LD1 {Vt.4S}, [Xn]  (load single structure, no offset)
    pub fn ld1_4s(&mut self, vt: FpReg, rn: impl Into<RegSp>) {
        // 0 Q(1) 001100 0 1 0 00000 opcode(4) size(2) Rn(5) Rt(5)
        // Q=1 (128-bit), L=1, opcode=0111 (LD1 single struct, 1 reg), size=10 (32-bit)
        // 0 1 0011000 1 0 00000 0111 10 Rn Rt
        let inst = 0x4C40_7800 | (rn.into().enc() << 5) | vt.enc();
        self.emit_u32(inst);
    }

    /// ST1 {Vt.4S}, [Xn]  (store single structure, no offset)
    pub fn st1_4s(&mut self, vt: FpReg, rn: impl Into<RegSp>) {
        // Same format with L=0
        // 0 1 0011000 0 0 00000 0111 10 Rn Rt
        let inst = 0x4C00_7800 | (rn.into().enc() << 5) | vt.enc();
        self.emit_u32(inst);
    }

    /// ADD Vd.4S, Vn.4S, Vm.4S  (NEON integer vector add)
    pub fn add_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        // 0 Q(1) 0 01110 size(2) 1 Rm(5) opcode(5) 1 Rn(5) Rd(5)
        // Q=1, U=0, size=10 (32-bit), opcode=10000 (ADD)
        let inst = 0x4EA0_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// MUL Vd.4S, Vn.4S, Vm.4S  (NEON integer vector multiply)
    pub fn mul_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        // 0 Q(1) 0 01110 size(2) 1 Rm(5) opcode(5) 1 Rn(5) Rd(5)
        // Q=1, U=0, size=10 (32-bit), opcode=10011 (MUL)
        let inst = 0x4EA0_9C00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// MLA Vd.4S, Vn.4S, Vm.4S  (NEON integer vector multiply-accumulate: Vd += Vn * Vm)
    pub fn mla_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        // Q=1, U=0, size=10 (32-bit), opcode=10010 (MLA)
        let inst = 0x4EA0_9400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// EOR Vd.16B, Vn.16B, Vm.16B  (128-bit vector XOR / zero-register clear)
    pub fn eor_v16b(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x6E20_1C00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// DUP Vd.4S, Wn  (broadcast 32-bit GPR across all 4 lanes)
    pub fn dup_v4s_gp(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x4E04_0C00 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// DUP Vd.16B, Wn  (broadcast low byte of GPR across all 16 lanes)
    pub fn dup_v16b_gp(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x4E01_0C00 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// DUP Vd.8H, Wn  (broadcast low halfword of GPR across all 8 lanes)
    pub fn dup_v8h_gp(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x4E02_0C00 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// DUP Vd.2D, Xn  (broadcast 64-bit GPR across both 64-bit lanes)
    pub fn dup_v2d_gp(&mut self, rd: FpReg, rn: impl Into<RegZr>) {
        let inst = 0x4E08_0C00 | (rn.into().enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// ADD Vd.2D, Vn.2D, Vm.2D  (NEON 2x64-bit integer add)
    pub fn add_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x4EE0_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SUB Vd.4S, Vn.4S, Vm.4S  (NEON 4x32-bit integer subtract)
    pub fn sub_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x6EA0_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SUB Vd.2D, Vn.2D, Vm.2D  (NEON 2x64-bit integer subtract)
    pub fn sub_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x6EE0_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// ADD Vd.16B, Vn.16B, Vm.16B  (NEON 16x8-bit integer add)
    pub fn add_v16b(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x4E20_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// ADD Vd.8H, Vn.8H, Vm.8H  (NEON 8x16-bit integer add)
    pub fn add_v8h(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x4E60_8400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SMAX Vd.4S, Vn.4S, Vm.4S  (NEON 4x32-bit signed max)
    pub fn smax_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x4EA0_6400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SMIN Vd.4S, Vn.4S, Vm.4S  (NEON 4x32-bit signed min)
    pub fn smin_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        let inst = 0x4EA0_6C00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FADD Vd.4S, Vn.4S, Vm.4S / FADD Vd.2D, Vn.2D, Vm.2D
    pub fn fadd_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4E20_D400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fadd_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4E60_D400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// FSUB Vd.4S, Vn.4S, Vm.4S / FSUB Vd.2D, Vn.2D, Vm.2D
    pub fn fsub_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4EA0_D400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fsub_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4EE0_D400 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// FMUL Vd.4S, Vn.4S, Vm.4S / FMUL Vd.2D, Vn.2D, Vm.2D
    pub fn fmul_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x6E20_DC00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fmul_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x6E60_DC00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// FMLA Vd.4S, Vn.4S, Vm.4S / FMLA Vd.2D, Vn.2D, Vm.2D  (Vd += Vn * Vm)
    pub fn fmla_v4s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4E20_CC00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fmla_v2d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4E60_CC00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// UMOV Xd, Vn.D[lane]  (`lane` in 0..=1).
    pub fn umov_x_v2d(&mut self, rd: Reg, rn: FpReg, lane: u8) {
        let imm5 = (((lane as u32) & 1) << 4) | 0b01000;
        self.emit_u32(0x4E00_3C00 | (imm5 << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// UMOV Wd, Vn.S[lane]  (`lane` in 0..=3).
    pub fn umov_w_v4s(&mut self, rd: Reg, rn: FpReg, lane: u8) {
        let imm5 = (((lane as u32) & 3) << 3) | 0b00100;
        self.emit_u32(0x0E00_3C00 | (imm5 << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// ADDV Sd, Vn.4S  (horizontal sum of 4x i32 lanes into Sd)
    pub fn addv_s_v4s(&mut self, rd: FpReg, rn: FpReg) {
        let inst = 0x4EB1_B800 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// CMEQ Vd.16B, Vn.16B, #0  (0xFF in each byte lane equal to 0, else 0x00)
    pub fn cmeq_zero_v16b(&mut self, rd: FpReg, rn: FpReg) {
        let inst = 0x4E20_9800 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// SHRN Vd.8B, Vn.8H, #4  (pack 16 byte comparison results into 64-bit 4-bit-per-byte mask)
    pub fn shrn_v8b_v8h_4(&mut self, rd: FpReg, rn: FpReg) {
        // 0 Q=0 U=0 011110 immh:immb(0001_100 = 16-4 = 12) 100001 Rn Rd
        let inst = 0x0F0C_8400 | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// LDR Qt, [Xn|SP, #imm]  (128-bit SIMD unsigned offset, multiple of 16 in 0..=65520)
    #[must_use]
    pub fn ldr_q_imm(&mut self, vt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 16) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b00, 1, 0b11, imm12, rn, vt.enc());
        self.emit_u32(inst);
        true
    }

    /// STR Qt, [Xn|SP, #imm]  (128-bit SIMD unsigned offset, multiple of 16 in 0..=65520)
    #[must_use]
    pub fn str_q_imm(&mut self, vt: FpReg, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 16) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b00, 1, 0b10, imm12, rn, vt.enc());
        self.emit_u32(inst);
        true
    }

    /// LDUR Qt, [Xn|SP, #simm9]  (128-bit SIMD unscaled signed offset -256..=255)
    pub fn ldur_q(&mut self, vt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b00, 1, 0b11, simm9, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// STUR Qt, [Xn|SP, #simm9]  (128-bit SIMD unscaled signed offset -256..=255)
    pub fn stur_q(&mut self, vt: FpReg, rn: impl Into<RegSp>, simm9: i16) {
        self.check_simm9(simm9);
        let inst = ldst_unscaled_imm(0b00, 1, 0b10, simm9, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// LDP Qt1, Qt2, [Xn|SP, #imm]  (128-bit SIMD pair load, signed offset multiple of 16 in -1024..=1008)
    #[must_use]
    pub fn ldp_q(&mut self, vt1: FpReg, vt2: FpReg, rn: impl Into<RegSp>, imm: i16) -> bool {
        if imm % 16 != 0 {
            return false;
        }
        let scaled = imm / 16;
        if !(-64..=63).contains(&scaled) {
            return false;
        }
        let imm7 = (scaled as u32) & 0x7F;
        let inst = 0xAD40_0000
            | (imm7 << 15)
            | (vt2.enc() << 10)
            | (rn.into().enc() << 5)
            | vt1.enc();
        self.emit_u32(inst);
        true
    }

    /// STP Qt1, Qt2, [Xn|SP, #imm]  (128-bit SIMD pair store, signed offset multiple of 16 in -1024..=1008)
    #[must_use]
    pub fn stp_q(&mut self, vt1: FpReg, vt2: FpReg, rn: impl Into<RegSp>, imm: i16) -> bool {
        if imm % 16 != 0 {
            return false;
        }
        let scaled = imm / 16;
        if !(-64..=63).contains(&scaled) {
            return false;
        }
        let imm7 = (scaled as u32) & 0x7F;
        let inst = 0xAD00_0000
            | (imm7 << 15)
            | (vt2.enc() << 10)
            | (rn.into().enc() << 5)
            | vt1.enc();
        self.emit_u32(inst);
        true
    }

    /// FSQRT Dd, Dn / FSQRT Sd, Sn
    pub fn fsqrt_d(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E61_C000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn fsqrt_s(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E21_C000 | (rn.enc() << 5) | rd.enc());
    }

    /// FABS Dd, Dn / FABS Sd, Sn
    pub fn fabs_d(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E60_C000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn fabs_s(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E20_C000 | (rn.enc() << 5) | rd.enc());
    }

    /// FMADD Dd, Dn, Dm, Da / FMADD Sd, Sn, Sm, Sa  (Dd = Da + Dn * Dm)
    pub fn fmadd_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, ra: FpReg) {
        let inst = 0x1F40_0000 | (rm.enc() << 16) | (ra.enc() << 10) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }
    pub fn fmadd_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, ra: FpReg) {
        let inst = 0x1F00_0000 | (rm.enc() << 16) | (ra.enc() << 10) | (rn.enc() << 5) | rd.enc();
        self.emit_u32(inst);
    }

    /// FMAX / FMIN Sd, Sn, Sm and Dd, Dn, Dm (IEEE-754: propagates NaN, `-0.0 < +0.0`).
    pub fn fmax_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x1E20_4800 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fmax_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x1E60_4800 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fmin_s(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x1E20_5800 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn fmin_d(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x1E60_5800 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// FRINTN / FRINTP / FRINTM Dd, Dn (`Math.rint`, `Math.ceil`, `Math.floor`).
    pub fn frintn_d(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E64_4000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn frintp_d(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E64_C000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn frintm_d(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x1E65_4000 | (rn.enc() << 5) | rd.enc());
    }

    // -----------------------------------------------------------------------
    // Parameterized AdvSIMD (`NeonArr`) vector operations
    // -----------------------------------------------------------------------

    /// DUP Vd.<arr>, Rn
    pub fn neon_dup_gpr(&mut self, rd: FpReg, rn: impl Into<RegZr>, arr: NeonArr) {
        let rn = rn.into();
        match arr {
            NeonArr::B8 => self.emit_u32(0x0E01_0C00 | (rn.enc() << 5) | rd.enc()),
            NeonArr::B16 => self.dup_v16b_gp(rd, rn),
            NeonArr::H8 => self.dup_v8h_gp(rd, rn),
            NeonArr::S4 => self.dup_v4s_gp(rd, rn),
            NeonArr::D2 => self.dup_v2d_gp(rd, rn),
        }
    }

    /// UMOV Xd, Vn.D[lane]
    pub fn neon_umov_x(&mut self, rd: Reg, rn: FpReg, lane: u8) {
        self.umov_x_v2d(rd, rn, lane);
    }

    /// Bitwise `AND` / `ORR` / `EOR` / `NOT` (`MVN`) on 128-bit `16B` vectors.
    pub fn neon_and(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4E20_1C00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_orr(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.emit_u32(0x4EA0_1C00 | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_eor(&mut self, rd: FpReg, rn: FpReg, rm: FpReg) {
        self.eor_v16b(rd, rn, rm);
    }
    pub fn neon_mvn(&mut self, rd: FpReg, rn: FpReg) {
        self.emit_u32(0x6E20_5800 | (rn.enc() << 5) | rd.enc());
    }

    /// Integer vector `ADD` / `SUB` / `MUL` / `MLA` across `arr`.
    pub fn neon_add(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_8400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_sub(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x2E20_8400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_mul(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_9C00 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_mla(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_9400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// Floating-point vector `FADD` / `FSUB` / `FMUL` / `FDIV` (`S4` or `D2`).
    pub fn neon_fadd(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        if arr == NeonArr::D2 {
            self.fadd_v2d(rd, rn, rm);
        } else {
            self.fadd_v4s(rd, rn, rm);
        }
    }
    pub fn neon_fsub(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        if arr == NeonArr::D2 {
            self.fsub_v2d(rd, rn, rm);
        } else {
            self.fsub_v4s(rd, rn, rm);
        }
    }
    pub fn neon_fmul(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        if arr == NeonArr::D2 {
            self.fmul_v2d(rd, rn, rm);
        } else {
            self.fmul_v4s(rd, rn, rm);
        }
    }
    pub fn neon_fdiv(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let base = if arr == NeonArr::D2 { 0x6E60_FC00 } else { 0x6E20_FC00 };
        self.emit_u32(base | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// Immediate vector shifts `SHL` / `SSHR` / `USHR` across `arr`.
    pub fn neon_shl_imm(&mut self, rd: FpReg, rn: FpReg, shift: u8, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        let esize = 8u8 << sz;
        let s = shift.min(esize - 1);
        let imm7 = ((1u32 << sz) << 3) | u32::from(s);
        self.emit_u32((q << 30) | 0x0F00_5400 | (imm7 << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_sshr_imm(&mut self, rd: FpReg, rn: FpReg, shift: u8, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        let esize = 8u8 << sz;
        let s = shift.clamp(1, esize);
        let imm7 = (((2u32 << sz) << 3) - u32::from(s)) & 0x7F;
        self.emit_u32((q << 30) | 0x0F00_0400 | (imm7 << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_ushr_imm(&mut self, rd: FpReg, rn: FpReg, shift: u8, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        let esize = 8u8 << sz;
        let s = shift.clamp(1, esize);
        let imm7 = (((2u32 << sz) << 3) - u32::from(s)) & 0x7F;
        self.emit_u32((q << 30) | 0x2F00_0400 | (imm7 << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// Signed vector `SMAX` / `SMIN` (`B8`, `B16`, `H8`, `S4`).
    pub fn neon_smax(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_6400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_smin(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_6C00 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    /// Horizontal across-lane reductions `ADDV`, `SMAXV`, `SMINV`, and byte `CNT`.
    pub fn neon_addv(&mut self, rd: FpReg, rn: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E31_B800 | (sz << 22) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_smaxv(&mut self, rd: FpReg, rn: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E30_A800 | (sz << 22) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_sminv(&mut self, rd: FpReg, rn: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E31_A800 | (sz << 22) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_cnt(&mut self, rd: FpReg, rn: FpReg, arr: NeonArr) {
        let (q, _) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_5800 | (rn.enc() << 5) | rd.enc());
    }

    /// Lane-wise comparisons `CMEQ`, `CMGT` (signed `>`), `CMHI` (unsigned `>`).
    pub fn neon_cmeq(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x2E20_8C00 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_cmgt(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x0E20_3400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }
    pub fn neon_cmhi(&mut self, rd: FpReg, rn: FpReg, rm: FpReg, arr: NeonArr) {
        let (q, sz) = arr.q_size();
        self.emit_u32((q << 30) | 0x2E20_3400 | (sz << 22) | (rm.enc() << 16) | (rn.enc() << 5) | rd.enc());
    }

    // -----------------------------------------------------------------------
    // 32-bit (W) data processing
    // -----------------------------------------------------------------------
    //
    // The backend lowers JVM `int` arithmetic with these. A W-form result is
    // the true 32-bit wrapped value and the upper half of the X register is
    // zero; the backend then re-establishes its sign-extended canonical form
    // with `sxtw`. The variable shifts are the other reason: `LSLV`/`LSRV`/
    // `ASRV` on a W register take the amount MOD 32, which is exactly the
    // `& 0x1f` that `ishl`/`ishr`/`iushr` require, and the X forms take it MOD
    // 64, which is `lshl`'s `& 0x3f`.

    /// NEG Xd, Xn  (alias for SUB Xd, XZR, Xn)
    pub fn neg(&mut self, rd: Reg, rn: Reg) {
        self.sub(rd, XZR, rn);
    }

    /// NEG Wd, Wn  (alias for SUB Wd, WZR, Wn)
    pub fn neg_w(&mut self, rd: Reg, rn: Reg) {
        self.sub_w(rd, XZR, rn);
    }

    /// ROR Xd, Xn, Xm / ROR Wd, Wn, Wm  (`RORV`)
    pub fn ror(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit_u32(dp_2src(true, rm, 0b001011, rn, rd));
    }
    pub fn ror_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        self.emit_u32(dp_2src(false, rm, 0b001011, rn, rd));
    }

    /// AND Wd, Wn, Wm
    pub fn and_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = logic_shifted(false, 0b00, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// ORR Wd, Wn, Wm
    pub fn orr_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = logic_shifted(false, 0b01, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// EOR Wd, Wn, Wm
    pub fn eor_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = logic_shifted(false, 0b10, ShiftType::LSL, 0, rm, 0, rn, rd);
        self.emit_u32(inst);
    }

    /// LSL Wd, Wn, Wm  (shift amount is Wm MOD 32)
    pub fn lsl_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_2src(false, rm, 0b001000, rn, rd);
        self.emit_u32(inst);
    }

    /// LSR Wd, Wn, Wm  (shift amount is Wm MOD 32)
    pub fn lsr_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_2src(false, rm, 0b001001, rn, rd);
        self.emit_u32(inst);
    }

    /// ASR Wd, Wn, Wm  (shift amount is Wm MOD 32)
    pub fn asr_w(&mut self, rd: Reg, rn: Reg, rm: Reg) {
        let inst = dp_2src(false, rm, 0b001010, rn, rd);
        self.emit_u32(inst);
    }

    /// CMP Wn, Wm  (alias for SUBS WZR, Wn, Wm)
    pub fn cmp_w(&mut self, rn: Reg, rm: Reg) {
        let inst = dp_shifted_reg(false, 0b11, 0b01011, ShiftType::LSL, 0, rm, 0, rn, XZR);
        self.emit_u32(inst);
    }

    /// CMP Wn, #imm12
    pub fn cmp_imm_w(&mut self, rn: Reg, imm12: u16) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(false, true, imm12, false, rn, XZR);
        self.emit_u32(inst);
    }

    /// CMN Xn, #imm12  (sets flags for Xn + imm, i.e. compares with -imm)
    pub fn cmn_imm(&mut self, rn: Reg, imm12: u16) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(true, false, imm12, false, rn, XZR);
        self.emit_u32(inst);
    }

    /// CMN Wn, #imm12
    pub fn cmn_imm_w(&mut self, rn: Reg, imm12: u16) {
        self.check_imm12(imm12);
        let inst = addsubs_imm(false, false, imm12, false, rn, XZR);
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // Bitfield: sign / zero extension
    // -----------------------------------------------------------------------

    /// SXTW Xd, Wn  (SBFM Xd, Xn, #0, #31)
    pub fn sxtw(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(bitfield(true, 0b00, 0, 31, rn, rd));
    }

    /// SXTH Xd, Wn  (SBFM Xd, Xn, #0, #15)
    pub fn sxth(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(bitfield(true, 0b00, 0, 15, rn, rd));
    }

    /// SXTB Xd, Wn  (SBFM Xd, Xn, #0, #7)
    pub fn sxtb(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(bitfield(true, 0b00, 0, 7, rn, rd));
    }

    /// UXTW: `MOV Wd, Wn` (ORR Wd, WZR, Wn), which clears the upper half of Xd.
    pub fn uxtw(&mut self, rd: Reg, rn: Reg) {
        let inst = logic_shifted(false, 0b01, ShiftType::LSL, 0, rn, 0, XZR, rd);
        self.emit_u32(inst);
    }

    // -----------------------------------------------------------------------
    // Immediate bitfield shifts & 1-source bit ops
    // -----------------------------------------------------------------------

    /// LSL Xd, Xn, #shift  (`shift` masked to 0..63).
    pub fn lsl_imm(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 63);
        if s == 0 {
            self.mov(rd, rn);
        } else {
            self.emit_u32(bitfield(true, 0b10, 64 - s, 63 - s, rn, rd));
        }
    }

    /// LSL Wd, Wn, #shift  (`shift` masked to 0..31).
    pub fn lsl_imm_w(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 31);
        if s == 0 {
            self.uxtw(rd, rn);
        } else {
            self.emit_u32(bitfield(false, 0b10, 32 - s, 31 - s, rn, rd));
        }
    }

    /// LSR Xd, Xn, #shift  (`shift` masked to 0..63).
    pub fn lsr_imm(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 63);
        self.emit_u32(bitfield(true, 0b10, s, 63, rn, rd));
    }

    /// LSR Wd, Wn, #shift  (`shift` masked to 0..31).
    pub fn lsr_imm_w(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 31);
        self.emit_u32(bitfield(false, 0b10, s, 31, rn, rd));
    }

    /// ASR Xd, Xn, #shift  (`shift` masked to 0..63).
    pub fn asr_imm(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 63);
        self.emit_u32(bitfield(true, 0b00, s, 63, rn, rd));
    }

    /// ASR Wd, Wn, #shift  (`shift` masked to 0..31).
    pub fn asr_imm_w(&mut self, rd: Reg, rn: Reg, shift: u8) {
        let s = u32::from(shift & 31);
        self.emit_u32(bitfield(false, 0b00, s, 31, rn, rd));
    }

    /// RBIT Xd, Xn / RBIT Wd, Wn
    pub fn rbit(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0xDAC0_0000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn rbit_w(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0x5AC0_0000 | (rn.enc() << 5) | rd.enc());
    }

    /// CLZ Xd, Xn / CLZ Wd, Wn
    pub fn clz(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0xDAC0_1000 | (rn.enc() << 5) | rd.enc());
    }
    pub fn clz_w(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0x5AC0_1000 | (rn.enc() << 5) | rd.enc());
    }

    /// REV Xd, Xn / REV Wd, Wn / REV16 Xd, Xn / REV16 Wd, Wn
    pub fn rev(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0xDAC0_0C00 | (rn.enc() << 5) | rd.enc());
    }
    pub fn rev_w(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0x5AC0_0800 | (rn.enc() << 5) | rd.enc());
    }
    pub fn rev16(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0xDAC0_0400 | (rn.enc() << 5) | rd.enc());
    }
    pub fn rev16_w(&mut self, rd: Reg, rn: Reg) {
        self.emit_u32(0x5AC0_0400 | (rn.enc() << 5) | rd.enc());
    }

    // -----------------------------------------------------------------------
    // Sign-extending & scaled-register loads / stores
    // -----------------------------------------------------------------------

    /// LDRSW Xt, [Xn|SP, #imm]  (sign-extending 32-bit load, multiple of 4 in 0..=16380).
    #[must_use]
    pub fn ldrsw_imm(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 4) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b10, 0, 0b10, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDRSB Xt, [Xn|SP, #imm]  (sign-extending byte load to 64-bit, 0..=4095).
    #[must_use]
    pub fn ldrsb_imm_x(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 1) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b00, 0, 0b10, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDRSH Xt, [Xn|SP, #imm]  (sign-extending halfword load to 64-bit, multiple of 2 in 0..=8190).
    #[must_use]
    pub fn ldrsh_imm_x(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, imm: u16) -> bool {
        let Some(imm12) = Self::scaled_imm12(imm, 2) else {
            return false;
        };
        let inst = ldst_unsigned_imm(0b01, 0, 0b10, imm12, rn, rt.into().enc());
        self.emit_u32(inst);
        true
    }

    /// LDRB Wt, [Xn|SP, Xm]
    pub fn ldrb_reg(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b00, 0, 0b01, rm, 0b011, 0, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STRB Wt, [Xn|SP, Xm]
    pub fn strb_reg(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b00, 0, 0b00, rm, 0b011, 0, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDR Wt, [Xn|SP, Xm, LSL #2]
    pub fn ldr_w_reg_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b10, 0, 0b01, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDRSW Xt, [Xn|SP, Xm, LSL #2]
    pub fn ldrsw_reg_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b10, 0, 0b10, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STR Wt, [Xn|SP, Xm, LSL #2]
    pub fn str_w_reg_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b10, 0, 0b00, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDR Xt, [Xn|SP, Xm, LSL #3]
    pub fn ldr_x_reg_lsl3(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b11, 0, 0b01, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STR Xt, [Xn|SP, Xm, LSL #3]
    pub fn str_x_reg_lsl3(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b11, 0, 0b00, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// PRFM PLDL1KEEP, [Xn|SP, #imm_bytes] (`imm_bytes` multiple of 8 in `0..=32760`)
    pub fn prfm_pldl1keep_imm(&mut self, rn: impl Into<RegSp>, imm_bytes: u32) {
        let imm12 = (imm_bytes >> 3) & 0xFFF;
        let inst = 0xF980_0000 | (imm12 << 10) | (rn.into().enc() << 5);
        self.emit_u32(inst);
    }

    /// PRFM PLDL1KEEP, [Xn|SP, Xm, LSL #3]
    pub fn prfm_pldl1keep_lsl3(&mut self, rn: impl Into<RegSp>, rm: Reg) {
        let inst = 0xF8A0_7800 | (rm.enc() << 16) | (rn.into().enc() << 5);
        self.emit_u32(inst);
    }

    /// PRFM PSTL1KEEP, [Xn|SP, #imm_bytes] (`imm_bytes` multiple of 8 in `0..=32760`)
    pub fn prfm_pstl1keep_imm(&mut self, rn: impl Into<RegSp>, imm_bytes: u32) {
        let imm12 = (imm_bytes >> 3) & 0xFFF;
        let inst = 0xF980_0010 | (imm12 << 10) | (rn.into().enc() << 5);
        self.emit_u32(inst);
    }

    /// DC ZVA, Xt (unprivileged ARMv8-A Data Cache Zero by Virtual Address)
    pub fn dc_zva(&mut self, rt: Reg) {
        let inst = 0xD50B_7420 | rt.enc();
        self.emit_u32(inst);
    }

    /// LDRSB Xt, [Xn|SP, Xm]
    pub fn ldrsb_x_reg(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b00, 0, 0b10, rm, 0b011, 0, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDRH Wt, [Xn|SP, Xm, LSL #1]
    pub fn ldrh_reg_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b01, 0, 0b01, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDRSH Xt, [Xn|SP, Xm, LSL #1]
    pub fn ldrsh_x_reg_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b01, 0, 0b10, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// STRH Wt, [Xn|SP, Xm, LSL #1]
    pub fn strh_reg_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b01, 0, 0b00, rm, 0b011, 1, rn, rt.into().enc());
        self.emit_u32(inst);
    }

    /// LDR St, [Xn|SP, Xm, LSL #2]
    pub fn ldr_s_reg_lsl2(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b10, 1, 0b01, rm, 0b011, 1, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// STR St, [Xn|SP, Xm, LSL #2]
    pub fn str_s_reg_lsl2(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b10, 1, 0b00, rm, 0b011, 1, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// LDR Dt, [Xn|SP, Xm, LSL #3]
    pub fn ldr_d_reg_lsl3(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b11, 1, 0b01, rm, 0b011, 1, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// STR Dt, [Xn|SP, Xm, LSL #3]
    pub fn str_d_reg_lsl3(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        let inst = ldst_reg_offset(0b11, 1, 0b00, rm, 0b011, 1, rn, vt.enc());
        self.emit_u32(inst);
    }

    /// Sign-extended 32-bit index (`[Xn|SP, Wm, SXTW #scale]`) array loads & stores.
    pub fn ldrb_reg_sxtw(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b00, 0, 0b01, rm, 0b110, 0, rn, rt.into().enc()));
    }
    pub fn strb_reg_sxtw(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b00, 0, 0b00, rm, 0b110, 0, rn, rt.into().enc()));
    }
    pub fn ldrsb_x_reg_sxtw(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b00, 0, 0b10, rm, 0b110, 0, rn, rt.into().enc()));
    }
    pub fn ldrh_reg_sxtw_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b01, 0, 0b01, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn ldrsh_x_reg_sxtw_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b01, 0, 0b10, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn strh_reg_sxtw_lsl1(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b01, 0, 0b00, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn ldr_w_reg_sxtw_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b10, 0, 0b01, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn ldrsw_reg_sxtw_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b10, 0, 0b10, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn str_w_reg_sxtw_lsl2(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b10, 0, 0b00, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn ldr_x_reg_sxtw_lsl3(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b11, 0, 0b01, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn str_x_reg_sxtw_lsl3(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b11, 0, 0b00, rm, 0b110, 1, rn, rt.into().enc()));
    }
    pub fn ldr_s_reg_sxtw_lsl2(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b10, 1, 0b01, rm, 0b110, 1, rn, vt.enc()));
    }
    pub fn str_s_reg_sxtw_lsl2(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b10, 1, 0b00, rm, 0b110, 1, rn, vt.enc()));
    }
    pub fn ldr_d_reg_sxtw_lsl3(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b11, 1, 0b01, rm, 0b110, 1, rn, vt.enc()));
    }
    pub fn str_d_reg_sxtw_lsl3(&mut self, vt: FpReg, rn: impl Into<RegSp>, rm: Reg) {
        self.emit_u32(ldst_reg_offset(0b11, 1, 0b00, rm, 0b110, 1, rn, vt.enc()));
    }

    // -----------------------------------------------------------------------
    // Logical immediate (bitmask) forms
    // -----------------------------------------------------------------------

    /// AND Xd, Xn, #imm. Returns `false`, emitting nothing, when `imm` is not a
    /// valid bitmask immediate (see [`encode_logical_imm`]); the caller must
    /// then materialize the constant and use the register form.
    #[must_use]
    pub fn and_imm(&mut self, rd: Reg, rn: Reg, imm: u64) -> bool {
        self.logic_imm(true, 0b00, rd, rn, imm)
    }

    /// AND Wd, Wn, #imm (32-bit bitmask immediate). See [`Self::and_imm`].
    #[must_use]
    pub fn and_imm_w(&mut self, rd: Reg, rn: Reg, imm: u32) -> bool {
        self.logic_imm(false, 0b00, rd, rn, u64::from(imm))
    }

    /// ORR Xd, Xn, #imm (`Xn` may be `XZR`, encoding `MOV Xd, #bitmask_imm`).
    #[must_use]
    pub fn orr_imm(&mut self, rd: Reg, rn: impl Into<RegZr>, imm: u64) -> bool {
        self.logic_imm(true, 0b01, rd, rn, imm)
    }

    /// ORR Wd, Wn, #imm (32-bit bitmask immediate; `Wn` may be `WZR`).
    #[must_use]
    pub fn orr_imm_w(&mut self, rd: Reg, rn: impl Into<RegZr>, imm: u32) -> bool {
        self.logic_imm(false, 0b01, rd, rn, u64::from(imm))
    }

    /// EOR Xd, Xn, #imm. See [`Self::and_imm`].
    #[must_use]
    pub fn eor_imm(&mut self, rd: Reg, rn: Reg, imm: u64) -> bool {
        self.logic_imm(true, 0b10, rd, rn, imm)
    }

    /// EOR Wd, Wn, #imm (32-bit bitmask immediate).
    #[must_use]
    pub fn eor_imm_w(&mut self, rd: Reg, rn: Reg, imm: u32) -> bool {
        self.logic_imm(false, 0b10, rd, rn, u64::from(imm))
    }

    /// ANDS Xd, Xn, #imm (64-bit bitmask immediate, sets NZCV).
    #[must_use]
    pub fn ands_imm(&mut self, rd: impl Into<RegZr>, rn: Reg, imm: u64) -> bool {
        self.logic_imm(true, 0b11, rd, rn, imm)
    }

    /// ANDS Wd, Wn, #imm (32-bit bitmask immediate, sets NZCV).
    #[must_use]
    pub fn ands_imm_w(&mut self, rd: impl Into<RegZr>, rn: Reg, imm: u32) -> bool {
        self.logic_imm(false, 0b11, rd, rn, u64::from(imm))
    }

    /// TST Xn, #imm  (alias for ANDS XZR, Xn, #imm).
    #[must_use]
    pub fn tst_imm(&mut self, rn: Reg, imm: u64) -> bool {
        self.ands_imm(XZR, rn, imm)
    }

    /// TST Wn, #imm  (alias for ANDS WZR, Wn, #imm).
    #[must_use]
    pub fn tst_imm_w(&mut self, rn: Reg, imm: u32) -> bool {
        self.ands_imm_w(XZR, rn, imm)
    }

    fn logic_imm(
        &mut self,
        sf: bool,
        opc: u32,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        imm: u64,
    ) -> bool {
        let Some((n, immr, imms)) = encode_logical_imm(imm, if sf { 64 } else { 32 }) else {
            return false;
        };
        let inst = ((sf as u32) << 31)
            | ((opc & 0x3) << 29)
            | (0b100100u32 << 23)
            | (n << 22)
            | (immr << 16)
            | (imms << 10)
            | (rn.into().enc() << 5)
            | rd.into().enc();
        self.emit_u32(inst);
        true
    }

    // -----------------------------------------------------------------------
    // Conditional select
    // -----------------------------------------------------------------------

    /// CSEL Xd, Xn, Xm, cond  (Xd = cond ? Xn : Xm)
    pub fn csel(
        &mut self,
        rd: Reg,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(true, 0, 0, rm, cond, rn, rd));
    }

    /// CSEL Wd, Wn, Wm, cond  (32-bit)
    pub fn csel_w(
        &mut self,
        rd: Reg,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(false, 0, 0, rm, cond, rn, rd));
    }

    /// CSINV Wd, Wn, Wm, cond  (32-bit)
    pub fn csinv_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(false, 1, 0, rm, cond, rn, rd));
    }

    /// CSNEG Wd, Wn, Wm, cond  (32-bit)
    pub fn csneg_w(
        &mut self,
        rd: Reg,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(false, 1, 1, rm, cond, rn, rd));
    }

    /// CSINC Wd, Wn, Wm, cond  (32-bit)
    pub fn csinc_w(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(false, 0, 1, rm, cond, rn, rd));
    }

    /// CSET Wd, cond  (32-bit)
    pub fn cset_w(&mut self, rd: Reg, cond: Cond) {
        self.csinc_w(rd, XZR, XZR, cond.invert());
    }

    /// CSINC Xd, Xn, Xm, cond  (Xd = cond ? Xn : Xm + 1)
    pub fn csinc(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(true, 0, 1, rm, cond, rn, rd));
    }

    /// CSINV Xd, Xn, Xm, cond  (Xd = cond ? Xn : !Xm)
    pub fn csinv(
        &mut self,
        rd: impl Into<RegZr>,
        rn: impl Into<RegZr>,
        rm: impl Into<RegZr>,
        cond: Cond,
    ) {
        self.emit_u32(cond_select(true, 1, 0, rm, cond, rn, rd));
    }

    /// CSNEG Xd, Xn, Xm, cond  (Xd = cond ? Xn : -Xm)
    pub fn csneg(&mut self, rd: Reg, rn: Reg, rm: Reg, cond: Cond) {
        self.emit_u32(cond_select(true, 1, 1, rm, cond, rn, rd));
    }

    /// CSET Xd, cond  (Xd = cond ? 1 : 0) = CSINC Xd, XZR, XZR, invert(cond)
    pub fn cset(&mut self, rd: Reg, cond: Cond) {
        self.csinc(rd, XZR, XZR, cond.invert());
    }

    /// CSETM Xd, cond  (Xd = cond ? -1 : 0) = CSINV Xd, XZR, XZR, invert(cond)
    pub fn csetm(&mut self, rd: Reg, cond: Cond) {
        self.csinv(rd, XZR, XZR, cond.invert());
    }

    /// CNEG Xd, Xn, cond  (Xd = cond ? -Xn : Xn) = CSNEG Xd, Xn, Xn, invert(cond)
    pub fn cneg(&mut self, rd: Reg, rn: Reg, cond: Cond) {
        self.csneg(rd, rn, rn, cond.invert());
    }

    // -----------------------------------------------------------------------
    // ADD/SUB extended register
    // -----------------------------------------------------------------------

    /// ADD Xd|SP, Xn|SP, Rm, <extend> #amount
    ///
    /// The one ADD form in which register 31 means SP in BOTH `rd` and `rn`.
    /// The shifted-register form reads 31 as XZR, so `ADD X16, SP, X16` written
    /// that way silently computes `0 + X16`. `amount` must be 0..=4.
    pub fn add_ext(
        &mut self,
        rd: impl Into<RegSp>,
        rn: impl Into<RegSp>,
        rm: impl Into<RegZr>,
        extend: Extend,
        amount: u8,
    ) {
        self.emit_u32(addsub_ext(true, false, rm, extend, amount, rn, rd));
    }

    /// SUB Xd|SP, Xn|SP, Rm, <extend> #amount. See [`Self::add_ext`].
    pub fn sub_ext(
        &mut self,
        rd: impl Into<RegSp>,
        rn: impl Into<RegSp>,
        rm: impl Into<RegZr>,
        extend: Extend,
        amount: u8,
    ) {
        self.emit_u32(addsub_ext(true, true, rm, extend, amount, rn, rd));
    }

    /// LDRSW Xt, [Xn, Wm, UXTW #2]  (load a sign-extended 32-bit word from
    /// `Xn + (zero-extended Wm) * 4`; the jump-table read)
    pub fn ldrsw_reg_uxtw_scaled(&mut self, rt: Reg, rn: Reg, rm: Reg) {
        // size=10, V=0, opc=10 (LDRSW), option=010 (UXTW), S=1 (scale by 4)
        let inst = ldst_reg_offset(0b10, 0, 0b10, rm, 0b010, 1, rn, rt.enc());
        self.emit_u32(inst);
    }

    /// Append a raw 32-bit data word (a jump-table entry).
    pub fn emit_u32_data(&mut self, value: u32) -> usize {
        let pos = self.offset();
        self.emit_u32(value);
        pos
    }

    /// Overwrite the 32-bit little-endian word at `offset`.
    pub fn patch_u32(&mut self, offset: usize, value: u32) {
        self.code[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    // -----------------------------------------------------------------------
    // System instructions
    // -----------------------------------------------------------------------

    /// NOP
    pub fn nop(&mut self) {
        self.emit_u32(0xD503_201F);
    }

    /// YIELD (`HINT #1`)
    pub fn yield_hint(&mut self) {
        self.emit_u32(0xD503_203F);
    }

    /// BRK #imm16  (breakpoint)
    pub fn brk(&mut self, imm16: u16) {
        let inst = 0xD420_0000 | ((imm16 as u32) << 5);
        self.emit_u32(inst);
    }

    /// SVC #imm16  (supervisor call)
    pub fn svc(&mut self, imm16: u16) {
        let inst = 0xD400_0001 | ((imm16 as u32) << 5);
        self.emit_u32(inst);
    }

    /// DSB (data synchronization barrier)
    /// `option`: 0b1111 = SY (full system), 0b1011 = ISH, etc.
    pub fn dsb(&mut self, option: u8) {
        // 1101010100 0 00 011 0011 CRm(4) 1 00 11111
        let inst = 0xD503_309F | ((option as u32 & 0xF) << 8);
        self.emit_u32(inst);
    }

    /// ISB (instruction synchronization barrier)
    pub fn isb(&mut self) {
        // ISB SY = 0xD5033FDF
        self.emit_u32(0xD503_3FDF);
    }

    /// DMB (data memory barrier)
    pub fn dmb(&mut self, option: u8) {
        let inst = 0xD503_30BF | ((option as u32 & 0xF) << 8);
        self.emit_u32(inst);
    }

    /// DMB ISHST (`0b1010`) — StoreStore fence within inner-shareable domain.
    pub fn dmb_ishst(&mut self) {
        self.dmb(0b1010);
    }

    /// DMB ISHLD (`0b1001`) — LoadLoad / LoadStore fence within inner-shareable domain.
    pub fn dmb_ishld(&mut self) {
        self.dmb(0b1001);
    }

    /// DMB ISH (`0b1011`) — full memory barrier within inner-shareable domain.
    pub fn dmb_ish(&mut self) {
        self.dmb(0b1011);
    }

    /// MRS Xt, TPIDR_EL0 (`0xD53B_D040 | Rt`) — read user-mode thread pointer register.
    pub fn mrs_tpidr_el0(&mut self, rt: impl Into<RegZr>) {
        let rt: RegZr = rt.into();
        self.emit_u32(0xD53B_D040 | rt.enc());
    }

    // -----------------------------------------------------------------------
    // Acquire / release and exclusive access (JMM, round 9 wave 9)
    // -----------------------------------------------------------------------
    //
    // The encoders the Java Memory Model needs on a weakly-ordered machine:
    // `LDAR` for a `volatile` read, `STLR` for a `volatile` write, and the
    // `LDAXR`/`STLXR` pair (or the ARMv8.1 LSE `CASAL`) for a lock-word CAS.
    // All are "load/store exclusive / ordered" words,
    //   size(2) 001000 o2 L o1 Rs(5) o0 Rt2(5)=11111 Rn(5) Rt(5)
    // with no offset: the address is exactly `[Xn|SP]`. Each is pinned against
    // the ARM ARM by `test_acquire_release_and_exclusive_encodings`.
    //
    // Production callers (round 9 wave 10): the acquire/release forms are
    // reached from `aarch64_backend`'s `MemLoad { acquire: true }` /
    // `MemStore { release: true }` encoding arms (a `volatile` `getstatic`
    // lowers to `LDAR`). The exclusive-access forms still have NONE, and that
    // is what keeps `aarch64_backend::ARM64_CAN_ORDER_MEMORY` false: its guard
    // test demands both these encoders AND backend call sites for BOTH halves
    // before the whole shared-memory gate may open.

    /// The shared "load/store ordered/exclusive" word.
    #[allow(clippy::too_many_arguments)]
    fn ldst_ordered(
        size: u32,
        o2: u32,
        l: u32,
        o1: u32,
        rs: u32,
        o0: u32,
        rn: RegSp,
        rt: RegZr,
    ) -> u32 {
        ((size & 0x3) << 30)
            | (0b001000u32 << 24)
            | ((o2 & 1) << 23)
            | ((l & 1) << 22)
            | ((o1 & 1) << 21)
            | ((rs & 0x1F) << 16)
            | ((o0 & 1) << 15)
            | (0b11111u32 << 10)
            | (rn.enc() << 5)
            | rt.enc()
    }

    /// LDAR Xt, [Xn|SP]  (load-acquire, 64-bit) -- a `volatile` long/ref read.
    pub fn ldar(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b11,
            1,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDAR Wt, [Xn|SP]  (load-acquire, 32-bit; zero-extends into Xt).
    pub fn ldar_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b10,
            1,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDARH Wt, [Xn|SP]  (load-acquire halfword, zero-extended).
    pub fn ldarh(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b01,
            1,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDARB Wt, [Xn|SP]  (load-acquire byte, zero-extended).
    pub fn ldarb(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b00,
            1,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// STLR Xt, [Xn|SP]  (store-release, 64-bit) -- a `volatile` long/ref write.
    /// The StoreLoad edge a `volatile` store also owes is a separate `DMB ISH`
    /// (or an `LDAR` on the next volatile read, which ARMv8 orders after a
    /// prior `STLR` -- the RCsc property).
    pub fn stlr(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b11,
            1,
            0,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// STLR Wt, [Xn|SP]  (store-release, 32-bit).
    pub fn stlr_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b10,
            1,
            0,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// STLRH Wt, [Xn|SP]  (store-release halfword).
    pub fn stlrh(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b01,
            1,
            0,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// STLRB Wt, [Xn|SP]  (store-release byte).
    pub fn stlrb(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b00,
            1,
            0,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDAXR Xt, [Xn|SP]  (load-acquire exclusive, 64-bit).
    pub fn ldaxr(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b11,
            0,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDAXR Wt, [Xn|SP]  (load-acquire exclusive, 32-bit).
    pub fn ldaxr_w(&mut self, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        self.emit_u32(Self::ldst_ordered(
            0b10,
            0,
            1,
            0,
            31,
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// STLXR Ws, Xt, [Xn|SP]  (store-release exclusive, 64-bit; Ws = 0 on
    /// success, 1 on failure).
    ///
    /// Returns `false`, emitting nothing, when `status` is also `rt` or `rn`:
    /// the ARM ARM makes that CONSTRAINED UNPREDICTABLE, and a CAS loop built
    /// on it may never observe its own success.
    #[must_use]
    pub fn stlxr(&mut self, status: Reg, rt: impl Into<RegZr>, rn: impl Into<RegSp>) -> bool {
        self.stlxr_sized(0b11, status, rt.into(), rn.into())
    }

    /// STLXR Ws, Wt, [Xn|SP]  (store-release exclusive, 32-bit). See
    /// [`Self::stlxr`] for the refusal.
    #[must_use]
    pub fn stlxr_w(&mut self, status: Reg, rt: impl Into<RegZr>, rn: impl Into<RegSp>) -> bool {
        self.stlxr_sized(0b10, status, rt.into(), rn.into())
    }

    fn stlxr_sized(&mut self, size: u32, status: Reg, rt: RegZr, rn: RegSp) -> bool {
        let s = status.enc();
        if s == rt.enc() || rn == RegSp::X(status) {
            return false;
        }
        self.emit_u32(Self::ldst_ordered(size, 0, 0, 0, s, 1, rn, rt));
        true
    }

    /// CASAL Xs, Xt, [Xn|SP]  (ARMv8.1 LSE compare-and-swap, acquire+release,
    /// 64-bit): if `[Xn] == Xs` then `[Xn] = Xt`; Xs receives the old value
    /// either way. Only for a target known to implement FEAT_LSE.
    pub fn casal(&mut self, rs: impl Into<RegZr>, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        let rs: RegZr = rs.into();
        self.emit_u32(Self::ldst_ordered(
            0b11,
            1,
            1,
            1,
            rs.enc(),
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// CASAL Ws, Wt, [Xn|SP]  (32-bit). See [`Self::casal`].
    pub fn casal_w(&mut self, rs: impl Into<RegZr>, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        let rs: RegZr = rs.into();
        self.emit_u32(Self::ldst_ordered(
            0b10,
            1,
            1,
            1,
            rs.enc(),
            1,
            rn.into(),
            rt.into(),
        ));
    }

    /// LDADDAL Xs, Xt, [Xn|SP]  (ARMv8.1 LSE atomic fetch-add, acquire+release,
    /// 64-bit): atomically adds `Xs` to `[Xn]` and writes the pre-add value to `Xt`.
    pub fn ldaddal(&mut self, rs: impl Into<RegZr>, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        let (rs, rt, rn) = (rs.into(), rt.into(), rn.into());
        self.emit_u32(0xF8E0_0000 | (rs.enc() << 16) | (rn.enc() << 5) | rt.enc());
    }

    /// LDADDAL Ws, Wt, [Xn|SP]  (32-bit). See [`Self::ldaddal`].
    pub fn ldaddal_w(&mut self, rs: impl Into<RegZr>, rt: impl Into<RegZr>, rn: impl Into<RegSp>) {
        let (rs, rt, rn) = (rs.into(), rt.into(), rn.into());
        self.emit_u32(0xB8E0_0000 | (rs.enc() << 16) | (rn.enc() << 5) | rt.enc());
    }
}

// ---------------------------------------------------------------------------
// Shift type encoding (for shifted register forms)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
enum ShiftType {
    LSL = 0b00,
    LSR = 0b01,
    ASR = 0b10,
    ROR = 0b11, // only for logic ops
}

/// The `option` field of the extended-register ADD/SUB and load/store forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
#[allow(dead_code)]
pub enum Extend {
    UXTB = 0b000,
    UXTH = 0b001,
    UXTW = 0b010,
    /// Zero-extend 64 bits, i.e. no extension: the form used to add a plain X
    /// register to SP.
    UXTX = 0b011,
    SXTB = 0b100,
    SXTH = 0b101,
    SXTW = 0b110,
    SXTX = 0b111,
}

// ---------------------------------------------------------------------------
// Branch-offset range checks
// ---------------------------------------------------------------------------
//
// AArch64 PC-relative branch immediates are masked into a fixed-width field,
// so an offset that does not fit silently wraps to a wrong target. These
// helpers report whether a *byte* offset is encodable, so the encoders/patchers
// can flag overflow (see `Aarch64Emitter::mark_branch_overflow`) instead of
// emitting a truncated branch.

/// `B`/`BL` imm26: byte offset must be 4-aligned and within ±128 MB.
/// The field stores `offset >> 2`, a 26-bit signed value, so the byte range is
/// −2^27 ..= 2^27 − 4.
#[inline]
fn imm26_fits(delta: i64) -> bool {
    (delta & 0b11) == 0 && (-(1 << 27)..(1 << 27)).contains(&delta)
}

/// `B.cond`/`CBZ`/`CBNZ`/`LDR(literal)` imm19: 4-aligned, within ±1 MB.
#[inline]
fn imm19_fits(delta: i64) -> bool {
    (delta & 0b11) == 0 && (-(1 << 20)..(1 << 20)).contains(&delta)
}

/// `TBZ`/`TBNZ` imm14: 4-aligned, within ±32 KB.
#[inline]
fn imm14_fits(delta: i64) -> bool {
    (delta & 0b11) == 0 && (-(1 << 15)..(1 << 15)).contains(&delta)
}

/// `ADR` imm21: a 21-bit signed, unscaled byte offset. Range −2^20 ..= 2^20 − 1.
#[inline]
fn imm21_fits(delta: i64) -> bool {
    (-(1 << 20)..(1 << 20)).contains(&delta)
}

// ---------------------------------------------------------------------------
// Encoding helpers (free functions, not exported)
// ---------------------------------------------------------------------------

/// Data-processing (shifted register).
/// sf(1) opc(2) fixed(5) shift(2) N(1) Rm(5) imm6(6) Rn(5) Rd(5)
fn dp_shifted_reg(
    sf: bool,
    opc: u32,
    fixed: u32,
    shift: ShiftType,
    n: u32,
    rm: impl Into<RegZr>,
    imm6: u8,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rm, rn, rd) = (rm.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | (opc << 29)
        | (fixed << 24)
        | ((shift as u32) << 22)
        | ((n & 1) << 21)
        | (rm.enc() << 16)
        | ((imm6 as u32 & 0x3F) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Data-processing (2 source).
/// sf(1) 0 S(1) 11010110 Rm(5) opcode(6) Rn(5) Rd(5)
fn dp_2src(
    sf: bool,
    rm: impl Into<RegZr>,
    opcode: u32,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rm, rn, rd) = (rm.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | (0b0_11010110u32 << 21)
        | (rm.enc() << 16)
        | ((opcode & 0x3F) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Data-processing (3 source).
/// sf(1) op54(2) 11011 op31(3) Rm(5) o0(1) Ra(5) Rn(5) Rd(5)
fn dp_3src(
    sf: bool,
    op31: u32,
    rm: impl Into<RegZr>,
    o0: u32,
    ra: impl Into<RegZr>,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rm, ra, rn, rd) = (rm.into(), ra.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | (0b00_11011u32 << 24)
        | ((op31 & 0x7) << 21)
        | (rm.enc() << 16)
        | ((o0 & 1) << 15)
        | (ra.enc() << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Logic (shifted register).
/// sf(1) opc(2) 01010 shift(2) N(1) Rm(5) imm6(6) Rn(5) Rd(5)
fn logic_shifted(
    sf: bool,
    opc: u32,
    shift: ShiftType,
    n: u32,
    rm: impl Into<RegZr>,
    imm6: u8,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rm, rn, rd) = (rm.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | ((opc & 0x3) << 29)
        | (0b01010u32 << 24)
        | ((shift as u32) << 22)
        | ((n & 1) << 21)
        | (rm.enc() << 16)
        | ((imm6 as u32 & 0x3F) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Bitfield (SBFM/UBFM).
/// sf(1) opc(2) 100110 N(1) immr(6) imms(6) Rn(5) Rd(5), with N == sf.
fn bitfield(
    sf: bool,
    opc: u32,
    immr: u32,
    imms: u32,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rn, rd) = (rn.into(), rd.into());
    ((sf as u32) << 31)
        | ((opc & 0x3) << 29)
        | (0b100110u32 << 23)
        | ((sf as u32) << 22)
        | ((immr & 0x3F) << 16)
        | ((imms & 0x3F) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Conditional select (CSEL/CSINC/CSINV/CSNEG).
/// sf(1) op(1) S=0 11010100 Rm(5) cond(4) 0 o2(1) Rn(5) Rd(5)
fn cond_select(
    sf: bool,
    op: u32,
    o2: u32,
    rm: impl Into<RegZr>,
    cond: Cond,
    rn: impl Into<RegZr>,
    rd: impl Into<RegZr>,
) -> u32 {
    let (rm, rn, rd) = (rm.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | ((op & 1) << 30)
        | (0b11010100u32 << 21)
        | (rm.enc() << 16)
        | (cond.enc() << 12)
        | ((o2 & 1) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// Add/subtract (extended register).
/// sf(1) op(1) S=0 01011 00 1 Rm(5) option(3) imm3(3) Rn(5) Rd(5)
fn addsub_ext(
    sf: bool,
    sub: bool,
    rm: impl Into<RegZr>,
    extend: Extend,
    amount: u8,
    rn: impl Into<RegSp>,
    rd: impl Into<RegSp>,
) -> u32 {
    let (rm, rn, rd) = (rm.into(), rn.into(), rd.into());
    ((sf as u32) << 31)
        | ((sub as u32) << 30)
        | (0b01011u32 << 24)
        | (1u32 << 21)
        | (rm.enc() << 16)
        | ((extend as u32) << 13)
        | ((amount as u32 & 0x7) << 10)
        | (rn.enc() << 5)
        | rd.enc()
}

/// `value` is a non-empty contiguous run of ones starting at bit 0.
fn is_mask_64(value: u64) -> bool {
    value != 0 && (value.wrapping_add(1) & value) == 0
}

/// `value` is a non-empty contiguous run of ones anywhere.
fn is_shifted_mask_64(value: u64) -> bool {
    value != 0 && is_mask_64((value - 1) | value)
}

/// Encode `imm` as an AArch64 logical (bitmask) immediate for a `reg_size`-bit
/// register, returning `(N, immr, imms)`, or `None` when it has no encoding.
///
/// A bitmask immediate is a 2-, 4-, 8-, 16-, 32- or 64-bit element, consisting
/// of a rotated run of ones, repeated to fill the register. All-zeros and
/// all-ones are not encodable. This is the algorithm of LLVM's
/// `processLogicalImmediate`, which is the reference the tests check against.
pub fn encode_logical_imm(imm: u64, reg_size: u32) -> Option<(u32, u32, u32)> {
    if reg_size != 32 && reg_size != 64 {
        return None;
    }
    if imm == 0
        || imm == u64::MAX
        || (reg_size == 32 && (imm >> 32 != 0 || imm == u64::from(u32::MAX)))
    {
        return None;
    }
    // The smallest element size whose repetition produces `imm`.
    let mut size = reg_size;
    loop {
        size /= 2;
        let mask = (1u64 << size) - 1;
        if (imm & mask) != ((imm >> size) & mask) {
            size *= 2;
            break;
        }
        if size <= 2 {
            break;
        }
    }
    // The rotation that turns the element into 0^m 1^n.
    let mask = u64::MAX >> (64 - size);
    let mut elem = imm & mask;
    let (rotation, ones) = if is_shifted_mask_64(elem) {
        let i = elem.trailing_zeros();
        (i, (elem >> i).trailing_ones())
    } else {
        elem |= !mask;
        if !is_shifted_mask_64(!elem) {
            return None;
        }
        let clo = elem.leading_ones();
        (64 - clo, clo + elem.trailing_ones() - (64 - size))
    };
    let immr = (size - rotation) & (size - 1);
    // Ones above the element-size bit, then the run length minus one below it.
    let nimms = ((!(u64::from(size) - 1)) << 1) | u64::from(ones - 1);
    // Cast: single bits and a 6-bit field extracted from a u64.
    let n = (((nimms >> 6) & 1) ^ 1) as u32;
    let imms = (nimms & 0x3F) as u32;
    Some((n, immr, imms))
}

/// The add/sub-immediate word, over already-resolved field values.
/// sf(1) op(1) S(1) 100010 sh(1) imm12(12) Rn(5) Rd(5)
fn addsub_imm_word(
    sf: bool,
    sub: bool,
    set_flags: bool,
    imm12: u16,
    shift12: bool,
    rn: u32,
    rd: u32,
) -> u32 {
    ((sf as u32) << 31)
        | ((sub as u32) << 30)
        | ((set_flags as u32) << 29)
        | (0b100010u32 << 23)
        | ((shift12 as u32) << 22)
        | ((imm12 as u32 & 0xFFF) << 10)
        | (rn << 5)
        | rd
}

/// `ADD`/`SUB` immediate -- NOT flag-setting. `Rn` and `Rd` both read 31 as
/// SP, which is what makes `ADD SP, SP, #n` and `MOV Xd, SP` expressible.
fn addsub_imm(
    sf: bool,
    sub: bool,
    imm12: u16,
    shift12: bool,
    rn: impl Into<RegSp>,
    rd: impl Into<RegSp>,
) -> u32 {
    addsub_imm_word(
        sf,
        sub,
        false,
        imm12,
        shift12,
        rn.into().enc(),
        rd.into().enc(),
    )
}

/// `ADDS`/`SUBS` immediate -- flag-setting. `Rn` still reads 31 as SP, but
/// `Rd` reads it as XZR: this is `CMP`/`CMN`, which discard the result.
///
/// A separate function and not a `set_flags` argument, because the argument
/// changed what one of the two register FIELDS means. A single signature had to
/// type `Rd` as one or the other, and either choice is wrong for half the
/// callers.
fn addsubs_imm(
    sf: bool,
    sub: bool,
    imm12: u16,
    shift12: bool,
    rn: impl Into<RegSp>,
    rd: impl Into<RegZr>,
) -> u32 {
    addsub_imm_word(
        sf,
        sub,
        true,
        imm12,
        shift12,
        rn.into().enc(),
        rd.into().enc(),
    )
}

/// Move wide (MOVZ/MOVK/MOVN).
/// sf(1) opc(2) 100101 hw(2) imm16(16) Rd(5)
fn move_wide(sf: bool, opc: u32, shift: u8, imm16: u16, rd: impl Into<RegZr>) -> u32 {
    let rd = rd.into();
    let hw = (shift / 16) as u32;
    ((sf as u32) << 31)
        | ((opc & 0x3) << 29)
        | (0b100101u32 << 23)
        | ((hw & 0x3) << 21)
        | ((imm16 as u32) << 5)
        | rd.enc()
}

/// Load/store register (unsigned offset).
/// size(2) 1 1 1 V(1) 01 opc(2) imm12(12) Rn(5) Rt(5)
fn ldst_unsigned_imm(
    size: u32,
    v: u32,
    opc: u32,
    imm12: u16,
    rn: impl Into<RegSp>,
    rt: u32,
) -> u32 {
    let rn = rn.into();
    ((size & 0x3) << 30)
        | (0b111u32 << 27)
        | ((v & 1) << 26)
        | (0b01u32 << 24)
        | ((opc & 0x3) << 22)
        | ((imm12 as u32 & 0xFFF) << 10)
        | (rn.enc() << 5)
        | (rt & 0x1F)
}

/// Load/store register (register offset).
/// size(2) 1 1 1 V(1) 00 opc(2) 1 Rm(5) option(3) S(1) 10 Rn(5) Rt(5)
fn ldst_reg_offset(
    size: u32,
    v: u32,
    opc: u32,
    rm: impl Into<RegZr>,
    option: u32,
    s: u32,
    rn: impl Into<RegSp>,
    rt: u32,
) -> u32 {
    let (rm, rn) = (rm.into(), rn.into());
    ((size & 0x3) << 30)
        | (0b111u32 << 27)
        | ((v & 1) << 26)
        | (0b00u32 << 24)
        | ((opc & 0x3) << 22)
        | (1u32 << 21)
        | (rm.enc() << 16)
        | ((option & 0x7) << 13)
        | ((s & 1) << 12)
        | (0b10u32 << 10)
        | (rn.enc() << 5)
        | (rt & 0x1F)
}

/// Load/store register (unscaled signed immediate — LDUR/STUR).
/// size(2) 111 V(1) 00 opc(2) 0 imm9(9) 00 Rn(5) Rt(5)
///
/// Bug-fix (ARM64 BUG #1, frame-slot corruption): this is the *unscaled*,
/// *non-writeback* addressing form. Unlike `ldst_pre_post`, the two bits at
/// positions 11:10 are `00` (not `idx,1`), so the base register `Rn` is **not**
/// mutated — the access is a plain `[Rn + #simm9]` with no side effect. The
/// 9-bit signed immediate covers −256..=255 in single-byte units, with **no**
/// 8-byte alignment requirement (unlike the scaled `ldst_unsigned_imm` form).
/// This is what frame-slot spills/reloads at negative FP offsets must use.
fn ldst_unscaled_imm(
    size: u32,
    v: u32,
    opc: u32,
    simm9: i16,
    rn: impl Into<RegSp>,
    rt: u32,
) -> u32 {
    let rn = rn.into();
    let imm9 = (simm9 as u32) & 0x1FF;
    ((size & 0x3) << 30)
        | (0b111u32 << 27)
        | ((v & 1) << 26)
        | (0b00u32 << 24)
        | ((opc & 0x3) << 22)
        | (0u32 << 21)
        | (imm9 << 12)
        // bits 11:10 = 00 → unscaled, no index/writeback (distinguishes from
        // the pre/post-index form which sets bit 10).
        | (rn.enc() << 5)
        | (rt & 0x1F)
}

/// Load/store register (pre/post-index).
/// size(2) 111 V(1) 00 opc(2) 0 imm9(9) idx(1) 1 Rn(5) Rt(5)
/// idx: 1 = pre-index, 0 = post-index
fn ldst_pre_post(
    size: u32,
    v: u32,
    opc: u32,
    simm9: i16,
    pre: bool,
    rn: impl Into<RegSp>,
    rt: u32,
) -> u32 {
    let rn = rn.into();
    let imm9 = (simm9 as u32) & 0x1FF;
    ((size & 0x3) << 30)
        | (0b111u32 << 27)
        | ((v & 1) << 26)
        | (0b00u32 << 24)
        | ((opc & 0x3) << 22)
        | (0u32 << 21)
        | (imm9 << 12)
        | ((pre as u32) << 11)
        | (1u32 << 10)
        | (rn.enc() << 5)
        | (rt & 0x1F)
}

/// Load/store pair.
/// opc(2) V(1) 0 encoding(2) L(1) imm7(7) Rt2(5) Rn(5) Rt(5)
///
/// encoding: 00=non-temporal, 01=post-index, 10=signed-offset, 11=pre-index
/// For 64-bit (opc=10), imm7 is signed and scaled by 8.
///
/// Returns `None` -- encoding nothing -- when `imm` is not representable.
///
/// # The bits, and why this has to refuse
///
/// `imm7` is bits 21:15 and it is **signed**. Seven signed bits scaled by 8
/// give a byte range of `-512..=504`, and the old code was
/// `((imm / 8) as u32) & 0x7F`, which just threw the rest away:
///
/// * `+512` scales to `+64`, whose low 7 bits are `0b1000000` -- read back as
///   `-64`, i.e. an offset of **-512**. Off by a kilobyte, in the wrong
///   direction, with no diagnostic.
/// * `+1024` scales to `+128` and encodes as **0**.
/// * a non-8-aligned value truncates toward zero, so `-12` becomes `-8`: the
///   pair lands 4 bytes into the wrong slot.
///
/// Unreachable today only because `Arm64FrameLayout::compute` sizes the
/// callee-save band from the ten `ARM64_LOCAL_GPRS` (80 bytes) and the
/// writeback pair ops use +/-16. It becomes reachable the moment the saved
/// register set grows -- e.g. when the FP save area the parity doc calls for is
/// added -- and the failure would be a prologue that saves registers on top of
/// the caller's frame.
fn ldst_pair(
    opc: u32,
    v: u32,
    l: u32,
    encoding: u32,
    imm: i16,
    rt2: impl Into<RegZr>,
    rn: impl Into<RegSp>,
    rt1: impl Into<RegZr>,
) -> Option<u32> {
    let (rt2, rn, rt1) = (rt2.into(), rn.into(), rt1.into());
    // Scale: for opc=10 (64-bit), the field counts 8-byte units.
    if imm % 8 != 0 {
        return None;
    }
    let scaled = imm / 8;
    if !(-64..=63).contains(&scaled) {
        return None;
    }
    // Cast: `scaled` is in -64..=63, so the low 7 bits of its two's-complement
    // form ARE the signed field, with nothing discarded.
    let imm7 = (scaled as u32) & 0x7F;
    Some(
        ((opc & 0x3) << 30)
            | ((v & 1) << 26)
            | (0b101u32 << 27)
            | ((encoding & 0x3) << 23)
            | ((l & 1) << 22)
            | (imm7 << 15)
            | (rt2.enc() << 10)
            | (rn.enc() << 5)
            | rt1.enc(),
    )
}

// ---------------------------------------------------------------------------
// OS-verified AArch64 CPU feature detection (`aarch64-jit-architecture.md` §9.5)
// ---------------------------------------------------------------------------

/// Hardware capabilities detected via the OS auxiliary vector (`AT_HWCAP`) on
/// Linux/Android AArch64, or fixed architectural guarantees on macOS AArch64.
/// Never reads `ID_AA64ISAR0_EL1` directly without OS kernel trap support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Aarch64CpuFeatures {
    pub has_lse: bool,
    pub has_asimd: bool,
    pub has_crc32: bool,
    pub dczva_64: bool,
}

/// Detect the running AArch64 CPU features once per process.
pub fn host_cpu_features() -> Aarch64CpuFeatures {
    static CACHED: std::sync::OnceLock<Aarch64CpuFeatures> = std::sync::OnceLock::new();
    *CACHED.get_or_init(detect_cpu_features)
}

#[cfg(target_arch = "aarch64")]
fn probe_dczva_64() -> bool {
    let dczid: u64;
    // SAFETY: `DCZID_EL0` is an architectural unprivileged `EL0` read-only register
    // on all ARMv8-A systems (`DZP` = bit 4, `BS` = bits [3:0] where `4 << BS == 64` -> `BS == 4`).
    unsafe {
        std::arch::asm!("mrs {}, dczid_el0", out(reg) dczid, options(nomem, nostack, preserves_flags));
    }
    (dczid & 0x1F) == 4
}

fn detect_cpu_features() -> Aarch64CpuFeatures {
    #[cfg(all(target_arch = "aarch64", any(target_os = "linux", target_os = "android")))]
    {
        extern "C" {
            fn getauxval(type_: usize) -> usize;
        }
        const AT_HWCAP: usize = 16;
        const HWCAP_ASIMD: usize = 1 << 1;
        const HWCAP_CRC32: usize = 1 << 7;
        const HWCAP_ATOMICS: usize = 1 << 8;
        // SAFETY: `getauxval` is a standard thread-safe libc / musl query of
        // the kernel-populated auxiliary vector (`AT_HWCAP` returns 0 if absent).
        let hwcap = unsafe { getauxval(AT_HWCAP) };
        return Aarch64CpuFeatures {
            has_lse: (hwcap & HWCAP_ATOMICS) != 0,
            has_asimd: (hwcap & HWCAP_ASIMD) != 0,
            has_crc32: (hwcap & HWCAP_CRC32) != 0,
            dczva_64: probe_dczva_64(),
        };
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        return Aarch64CpuFeatures {
            has_lse: true,
            has_asimd: true,
            has_crc32: true,
            dczva_64: probe_dczva_64(),
        };
    }
    #[cfg(not(all(
        target_arch = "aarch64",
        any(target_os = "linux", target_os = "android", target_os = "macos")
    )))]
    {
        Aarch64CpuFeatures {
            has_lse: false,
            has_asimd: true,
            has_crc32: false,
            dczva_64: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
