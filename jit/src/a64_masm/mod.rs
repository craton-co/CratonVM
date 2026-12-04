// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Shared AArch64 machine layer (`A64Masm` + `TargetRegs` + machine verifier).
//!
//! Implements the binding contract in `docs/feature-designs/aarch64-jit-architecture.md`:
//! - `TargetRegs` (§3): single source of truth for AArch64 register roles; `X18` is
//!   unconditionally forbidden on every OS; `X16`/`X17` (`IP0`/`IP1`) are
//!   macro-instruction scratch only; `X28` is reserved for `JvmThread*`, `X27` for
//!   heap/narrow-oop base, `X29` for `FP`, `X30` for `LR`.
//! - `A64Masm` (§4): total or fallible macro-assembler with automatic addressing
//!   selection (unsigned scaled `imm12`, signed `imm9` `LDUR`/`STUR`, or `IP0`/`IP1`
//!   materialization), fixed-point short-branch relaxation (`TBZ`/`TBNZ` ±32 KiB,
//!   `B.cond`/`CBZ`/`CBNZ` ±1 MiB widened over unconditional `B` ±128 MiB),
//!   deduplicated literal pools, parallel-copy cycle resolution, and intent-named
//!   JMM barriers (§7).
//! - Post-assembly machine verifier (§4.3): rejects misaligned streams, `BRK`/`UDF`
//!   trap encodings, any `X18` register reference in instruction words, unaligned
//!   frame sizes, or out-of-frame safepoint oop-map slots.

use crate::aarch64::{
    Aarch64CpuFeatures, Aarch64Emitter, Cond, Extend, FpReg, Reg, RegSp, RegZr, SP, XZR,
};

/// Single source of truth for AArch64 register roles (§3).
pub struct TargetRegs;

impl TargetRegs {
    /// Intra-procedure-call scratch registers (`IP0`, `IP1`). Valid only inside a
    /// single macro-instruction; never allocatable and never live across `BL`/`BLR`.
    pub const IP0: Reg = Reg::X16;
    pub const IP1: Reg = Reg::X17;

    /// Platform-reserved register (`X18`). Never read or written on any OS.
    pub const FORBIDDEN_PLATFORM_ENC: u32 = 18;

    /// Heap / narrow-oop base register (`X27`), callee-saved under AAPCS64.
    pub const HEAP_BASE: Reg = Reg::X27;

    /// Per-thread `JvmThread*` register (`X28`), callee-saved under AAPCS64.
    pub const THREAD: Reg = Reg::X28;

    /// Frame pointer (`X29`) and link register (`X30`).
    pub const FP: Reg = Reg::X29;
    pub const LR: Reg = Reg::X30;

    /// AAPCS64 / C entry integer argument registers (`X0`–`X7`).
    pub const INT_ARG_REGS: [Reg; 8] = [
        Reg::X0,
        Reg::X1,
        Reg::X2,
        Reg::X3,
        Reg::X4,
        Reg::X5,
        Reg::X6,
        Reg::X7,
    ];

    /// AAPCS64 floating-point argument registers (`D0`–`D7`).
    pub const FP_ARG_REGS: [FpReg; 8] = [
        FpReg::D0,
        FpReg::D1,
        FpReg::D2,
        FpReg::D3,
        FpReg::D4,
        FpReg::D5,
        FpReg::D6,
        FpReg::D7,
    ];

    /// Callee-saved allocatable GPRs (`X19`–`X26`). Survive leaf helper calls;
    /// spilled to frame slots across safepoint-capable calls (Decision 5).
    pub const CALLEE_SAVED_GPRS: [Reg; 8] = [
        Reg::X19,
        Reg::X20,
        Reg::X21,
        Reg::X22,
        Reg::X23,
        Reg::X24,
        Reg::X25,
        Reg::X26,
    ];

    /// Caller-saved allocatable GPRs (`X9`–`X15`, `X8`, `X0`–`X7`), ordered so
    /// non-argument temporaries are picked first, avoiding unnecessary moves around
    /// argument marshalling.
    pub const CALLER_SAVED_GPRS: [Reg; 16] = [
        Reg::X9,
        Reg::X10,
        Reg::X11,
        Reg::X12,
        Reg::X13,
        Reg::X14,
        Reg::X15,
        Reg::X8,
        Reg::X1,
        Reg::X2,
        Reg::X3,
        Reg::X4,
        Reg::X5,
        Reg::X6,
        Reg::X7,
        Reg::X0,
    ];

    /// Callee-saved scalar FP registers (`D8`–`D15`; low 64 bits preserved by AAPCS64).
    pub const CALLEE_SAVED_FPRS: [FpReg; 8] = [
        FpReg::D8,
        FpReg::D9,
        FpReg::D10,
        FpReg::D11,
        FpReg::D12,
        FpReg::D13,
        FpReg::D14,
        FpReg::D15,
    ];

    /// Caller-saved scalar/vector FP registers (`V16`–`V30`, `V0`–`V7`; `V31` kept as
    /// parallel-copy / macro FP scratch).
    pub const CALLER_SAVED_FPRS: [FpReg; 23] = [
        FpReg::D16,
        FpReg::D17,
        FpReg::D18,
        FpReg::D19,
        FpReg::D20,
        FpReg::D21,
        FpReg::D22,
        FpReg::D23,
        FpReg::D24,
        FpReg::D25,
        FpReg::D26,
        FpReg::D27,
        FpReg::D28,
        FpReg::D29,
        FpReg::D30,
        FpReg::D1,
        FpReg::D2,
        FpReg::D3,
        FpReg::D4,
        FpReg::D5,
        FpReg::D6,
        FpReg::D7,
        FpReg::D0,
    ];

    /// Dedicated FP scratch register for FPR parallel-copy cycle breaking and FP
    /// constant materialization (`V31`, caller-saved).
    pub const FP_SCRATCH: FpReg = FpReg::D31;

    /// True iff `reg` is an allocatable GPR (never `X16`, `X17`, `X18`, `X27`–`X30`).
    #[inline]
    #[must_use]
    pub const fn is_allocatable_gpr(reg: Reg) -> bool {
        let e = reg.enc();
        e <= 15 || (e >= 19 && e <= 26)
    }

    /// True iff `reg` is callee-saved under AAPCS64 (`X19`–`X28`).
    #[inline]
    #[must_use]
    pub const fn is_callee_saved_gpr(reg: Reg) -> bool {
        let e = reg.enc();
        e >= 19 && e <= 28
    }

    /// True iff `reg` is a callee-saved low-64-bit FP register (`D8`–`D15`).
    #[inline]
    #[must_use]
    pub const fn is_callee_saved_fpr(reg: FpReg) -> bool {
        let e = reg.enc();
        e >= 8 && e <= 15
    }
}

/// Label handle inside an [`A64Masm`] buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MasmLabel(pub u32);

/// PC-marker identifier resolved to a byte offset in [`A64AssembledCode`].
pub type PcMarker = u32;

///Safepoint / call clobber classification (§5.4, Decision 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafepointClass {
    /// Leaf Rust helper: cannot safepoint, allocate on the Java heap, or run Java.
    /// Preserves AAPCS64 callee-saved registers (`X19`–`X28`, `D8`–`D15`).
    Leaf,
    /// GC-capable Rust helper: may safepoint and relocate objects. All live
    /// references must reside in frame slots named in the return-PC `OopMapEntry`.
    GcCapable,
    /// Direct or inline-cache Java call: clobbers all allocatable registers and may
    /// safepoint/relocate objects or return the `i64::MIN` exception/deopt sentinel.
    JavaCall,
}

/// Width and signness of scalar general-purpose memory operations (§4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpMemWidth {
    /// Unsigned byte (`LDRB` / `STRB` / `LDURB` / `STURB`).
    B8U,
    /// Signed byte to 64-bit (`LDRSB X` / `LDURSB X`).
    B8S,
    /// Unsigned halfword (`LDRH` / `STRH` / `LDURH` / `STURH`).
    H16U,
    /// Signed halfword to 64-bit (`LDRSH X` / `LDURSH X`).
    H16S,
    /// Zero-extended 32-bit word (`LDR W` / `STR W` / `LDUR W` / `STUR W`).
    W32U,
    /// Sign-extended 32-bit word (`LDRSW` / `LDURSW` — canonical Java `int` load!).
    W32S,
    /// Full 64-bit doubleword (`LDR X` / `STR X` / `LDUR X` / `STUR X`).
    X64,
}

impl GpMemWidth {
    #[inline]
    const fn scale_bytes(self) -> i32 {
        match self {
            Self::B8U | Self::B8S => 1,
            Self::H16U | Self::H16S => 2,
            Self::W32U | Self::W32S => 4,
            Self::X64 => 8,
        }
    }
}

/// Width of scalar/vector SIMD/FP memory operations (§4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpMemWidth {
    /// 32-bit IEEE `float` (`S` register).
    S32,
    /// 64-bit IEEE `double` (`D` register).
    D64,
    /// 128-bit NEON vector (`Q` register).
    Q128,
}

impl FpMemWidth {
    #[inline]
    const fn scale_bytes(self) -> i32 {
        match self {
            Self::S32 => 4,
            Self::D64 => 8,
            Self::Q128 => 16,
        }
    }
}

/// Width of ordered JMM acquire/release accesses (§7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderedWidth {
    B8,
    H16,
    W32,
    X64,
}

/// Source or destination of a parallel copy (§3, §5.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyLoc {
    Gpr(Reg),
    Fpr32(FpReg),
    Fpr64(FpReg),
    /// Frame slot at `[FP + offset]` (negative `offset` below `FP`).
    Slot64(i32),
    Slot32(i32),
}

/// Source value for a parallel copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopySrc {
    Loc(CopyLoc),
    Const64(i64),
    ConstF32(u32),
    ConstF64(u64),
}

/// One `(dst, src)` assignment in a parallel copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParallelMove {
    pub dst: CopyLoc,
    pub src: CopySrc,
}

/// Branch kind subject to automatic short-to-long relaxation (§4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelaxBranchKind {
    UncondB,
    UncondBl,
    Cond(Cond),
    CbzX(RegZr),
    CbnzX(RegZr),
    CbzW(RegZr),
    CbnzW(RegZr),
    Tbz { rt: RegZr, bit: u8 },
    Tbnz { rt: RegZr, bit: u8 },
}

impl RelaxBranchKind {
    /// True when displacement `delta` (in bytes, `target - branch_pc`) fits the
    /// single-instruction form.
    #[inline]
    fn fits_short(self, delta: i64) -> bool {
        if delta & 3 != 0 {
            return false;
        }
        let words = delta >> 2;
        match self {
            Self::UncondB | Self::UncondBl => (-(1 << 25)..(1 << 25)).contains(&words),
            Self::Cond(_)
            | Self::CbzX(_)
            | Self::CbnzX(_)
            | Self::CbzW(_)
            | Self::CbnzW(_) => (-(1 << 18)..(1 << 18)).contains(&words),
            Self::Tbz { .. } | Self::Tbnz { .. } => (-(1 << 13)..(1 << 13)).contains(&words),
        }
    }

    #[inline]
    fn can_widen(self) -> bool {
        !matches!(self, Self::UncondB | Self::UncondBl)
    }
}

/// Internal item in [`A64Masm`]'s pre-relaxation stream.
#[derive(Clone, Debug)]
enum MasmItem {
    /// Contiguous sequence of fixed 4-byte AArch64 instructions.
    CodeWords(Vec<u32>),
    /// Bound label marker.
    BindLabel(MasmLabel),
    /// Relaxable branch to `target`.
    Branch {
        kind: RelaxBranchKind,
        target: MasmLabel,
    },
    /// `LDR Xt, literal_pool[pool_idx]` (8-byte deduplicated constant).
    LoadLit64 {
        rd: Reg,
        pool_idx: usize,
    },
    /// `ADR Xd, target` (used for dense jump tables).
    AdrLabel {
        rd: Reg,
        target: MasmLabel,
    },
    /// Relative 32-bit jump-table entry: `(target_offset - base_label_offset) as i32`.
    JumpTableEntry {
        base: MasmLabel,
        target: MasmLabel,
    },
    /// Safepoint / PC-marker anchor: records the exact byte offset at this point.
    PcMarker(u32),
}

/// Assembled, branch-relaxed, verified AArch64 machine code output.
#[derive(Debug, Clone)]
pub struct A64AssembledCode {
    /// Final machine code bytes (including any trailing jump tables and literal pool).
    pub bytes: Vec<u8>,
    /// Resolved byte offset of each bound `MasmLabel` (`u32::MAX` if never bound).
    pub label_offsets: Vec<u32>,
    /// Resolved byte offset of each `PcMarker(id)` (`u32::MAX` if never bound).
    pub marker_offsets: Vec<u32>,
    /// Non-instruction data ranges `(start_byte, end_byte)` (jump tables + literal pool),
    /// excluded from instruction-word verification.
    pub data_ranges: Vec<(usize, usize)>,
}

impl A64AssembledCode {
    /// Resolve `marker` to its finalized byte offset in [`Self::bytes`].
    #[inline]
    #[must_use]
    pub fn marker_offset(&self, marker: PcMarker) -> Option<u32> {
        self.marker_offsets
            .get(marker as usize)
            .copied()
            .filter(|&v| v != u32::MAX)
    }
}

/// Shared AArch64 macro-assembler (§4).
pub struct A64Masm {
    items: Vec<MasmItem>,
    cur_words: Vec<u32>,
    next_label: u32,
    next_marker: u32,
    literals: Vec<u64>,
    cpu: Aarch64CpuFeatures,
    failed: bool,
}

impl A64Masm {
    /// Create a new macro-assembler configured for `cpu`.
    #[must_use]
    pub fn new(cpu: Aarch64CpuFeatures) -> Self {
        Self::with_capacity(cpu, 1024)
    }

    /// Create a new macro-assembler configured for `cpu` with pre-sized buffers.
    #[must_use]
    pub fn with_capacity(cpu: Aarch64CpuFeatures, byte_cap: usize) -> Self {
        Self {
            items: Vec::with_capacity((byte_cap / 16).max(64)),
            cur_words: Vec::with_capacity((byte_cap / 4).max(128)),
            next_label: 0,
            next_marker: 0,
            literals: Vec::new(),
            cpu,
            failed: false,
        }
    }

    /// Create a macro-assembler using the current host's detected CPU features.
    #[must_use]
    pub fn with_host_features() -> Self {
        Self::new(crate::aarch64::host_cpu_features())
    }

    /// CPU feature set frozen for this compilation.
    #[inline]
    #[must_use]
    pub const fn cpu_features(&self) -> Aarch64CpuFeatures {
        self.cpu
    }

    /// Alias for [`Self::cpu_features`].
    #[inline]
    #[must_use]
    pub const fn cpu(&self) -> Aarch64CpuFeatures {
        self.cpu
    }

    /// Mark assembly as failed (method will be cleanly discarded on `finish`).
    #[inline]
    pub fn fail(&mut self) {
        self.failed = true;
    }

    /// Has any fallible operation failed so far?
    #[inline]
    #[must_use]
    pub const fn has_failed(&self) -> bool {
        self.failed
    }

    fn check_gpr(&mut self, reg: Reg) -> bool {
        if reg.enc() == TargetRegs::FORBIDDEN_PLATFORM_ENC {
            self.failed = true;
            return false;
        }
        true
    }

    fn check_reg_sp(&mut self, reg: RegSp) -> bool {
        if reg.enc() == TargetRegs::FORBIDDEN_PLATFORM_ENC {
            self.failed = true;
            return false;
        }
        true
    }

    fn check_reg_zr(&mut self, reg: RegZr) -> bool {
        if reg.enc() == TargetRegs::FORBIDDEN_PLATFORM_ENC {
            self.failed = true;
            return false;
        }
        true
    }

    fn flush_words(&mut self) {
        if !self.cur_words.is_empty() {
            let words = std::mem::take(&mut self.cur_words);
            self.items.push(MasmItem::CodeWords(words));
        }
    }

    /// Emit fixed instruction(s) through `Aarch64Emitter` into the current code run.
    pub fn emit_raw<F>(&mut self, f: F)
    where
        F: FnOnce(&mut Aarch64Emitter),
    {
        if self.failed {
            return;
        }
        let mut em = Aarch64Emitter::new();
        f(&mut em);
        self.emit_encoded(&em);
    }

    /// Append the fixed-width instructions an `Aarch64Emitter` already holds
    /// (tier 1 encodes one pseudo-op at a time, then hands the words here).
    /// Fails the method when the emitter's sticky overflow flag is set or its
    /// output is not a whole number of words.
    pub fn emit_encoded(&mut self, em: &Aarch64Emitter) {
        if self.failed {
            return;
        }
        if em.overflowed() {
            self.failed = true;
            return;
        }
        let bytes = em.code();
        if bytes.len() & 3 != 0 {
            self.failed = true;
            return;
        }
        let mut i = 0;
        while i + 4 <= bytes.len() {
            let w = u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
            self.cur_words.push(w);
            i += 4;
        }
    }

    // ── Labels, markers & branches (§4.2) ─────────────────────────────────

    /// Allocate a fresh unbound label.
    pub fn new_label(&mut self) -> MasmLabel {
        let id = self.next_label;
        self.next_label = self.next_label.saturating_add(1);
        MasmLabel(id)
    }

    /// Bind `label` at the current emission position.
    pub fn bind(&mut self, label: MasmLabel) {
        self.flush_words();
        self.items.push(MasmItem::BindLabel(label));
    }

    /// Record a PC marker (for safepoint oop maps, OSR entries, IC return PCs) and
    /// return its marker ID, resolved to a byte offset in [`A64AssembledCode`].
    pub fn mark_pc(&mut self) -> PcMarker {
        self.flush_words();
        let id = self.next_marker;
        self.next_marker = self.next_marker.saturating_add(1);
        self.items.push(MasmItem::PcMarker(id));
        id
    }

    /// Alias for [`Self::mark_pc`].
    #[inline]
    pub fn new_pc_marker(&mut self) -> PcMarker {
        self.mark_pc()
    }

    /// Unconditional branch `B target`.
    pub fn b(&mut self, target: MasmLabel) {
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::UncondB,
            target,
        });
    }

    /// Direct call `BL target` within the same compiled body (e.g. self-recursion).
    pub fn bl_label(&mut self, target: MasmLabel) {
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::UncondBl,
            target,
        });
    }

    /// Conditional branch `B.<cond> target` (auto-relaxes beyond ±1 MiB).
    pub fn b_cond(&mut self, cond: Cond, target: MasmLabel) {
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::Cond(cond),
            target,
        });
    }

    /// 64-bit compare-and-branch-if-zero `CBZ Xt, target` (auto-relaxes beyond ±1 MiB).
    pub fn cbz(&mut self, rt: impl Into<RegZr>, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) {
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::CbzX(rt),
            target,
        });
    }

    /// 64-bit compare-and-branch-if-nonzero `CBNZ Xt, target` (auto-relaxes beyond ±1 MiB).
    pub fn cbnz(&mut self, rt: impl Into<RegZr>, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) {
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::CbnzX(rt),
            target,
        });
    }

    /// 32-bit compare-and-branch-if-zero `CBZ Wt, target` (auto-relaxes beyond ±1 MiB).
    pub fn cbz_w(&mut self, rt: impl Into<RegZr>, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) {
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::CbzW(rt),
            target,
        });
    }

    /// 32-bit compare-and-branch-if-nonzero `CBNZ Wt, target` (auto-relaxes beyond ±1 MiB).
    pub fn cbnz_w(&mut self, rt: impl Into<RegZr>, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) {
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::CbnzW(rt),
            target,
        });
    }

    /// Test bit `bit` (`0..=63`) and branch if zero `TBZ Xt, #bit, target`
    /// (auto-relaxes beyond ±32 KiB).
    pub fn tbz(&mut self, rt: impl Into<RegZr>, bit: u8, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) || bit >= 64 {
            self.failed = true;
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::Tbz { rt, bit },
            target,
        });
    }

    /// Test bit `bit` (`0..=63`) and branch if non-zero `TBNZ Xt, #bit, target`
    /// (auto-relaxes beyond ±32 KiB).
    pub fn tbnz(&mut self, rt: impl Into<RegZr>, bit: u8, target: MasmLabel) {
        let rt = rt.into();
        if !self.check_reg_zr(rt) || bit >= 64 {
            self.failed = true;
            return;
        }
        self.flush_words();
        self.items.push(MasmItem::Branch {
            kind: RelaxBranchKind::Tbnz { rt, bit },
            target,
        });
    }

    /// Indirect branch `BR Xn`.
    pub fn br(&mut self, rn: Reg) {
        if !self.check_gpr(rn) {
            return;
        }
        self.emit_raw(|e| e.br(rn));
    }

    /// Indirect call `BLR Xn`.
    pub fn blr(&mut self, rn: Reg) {
        if !self.check_gpr(rn) {
            return;
        }
        self.emit_raw(|e| e.blr(rn));
    }

    /// Alias for [`Self::blr`].
    #[inline]
    pub fn call_reg(&mut self, rn: Reg) {
        self.blr(rn);
    }

    /// Return `RET` (via `X30`).
    pub fn ret(&mut self) {
        self.emit_raw(|e| e.ret_lr());
    }

    /// Emit a dense `tableswitch` dispatch for `key` over `[low, high]` (`targets.len() == high - low + 1`).
    pub fn emit_jump_table(
        &mut self,
        key: Reg,
        low: i32,
        default: MasmLabel,
        targets: &[MasmLabel],
    ) {
        if !self.check_gpr(key) || targets.is_empty() || key == TargetRegs::IP0 || key == TargetRegs::IP1 {
            self.failed = true;
            return;
        }
        let Some(max_idx) = targets.len().checked_sub(1).and_then(|n| u32::try_from(n).ok()) else {
            self.failed = true;
            return;
        };
        // W17 = W(key) - low
        self.sub_imm_w_any(TargetRegs::IP1, key, low);
        self.cmp_imm_w_any(TargetRegs::IP1, max_idx as i32);
        self.b_cond(Cond::HI, default);

        let table_base = self.new_label();
        self.flush_words();
        self.items.push(MasmItem::AdrLabel {
            rd: TargetRegs::IP0,
            target: table_base,
        });
        self.emit_raw(|e| {
            e.ldrsw_reg_uxtw_scaled(TargetRegs::IP1, TargetRegs::IP0, TargetRegs::IP1);
            e.add(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1);
            e.br(TargetRegs::IP0);
        });
        self.bind(table_base);
        for &t in targets {
            self.items.push(MasmItem::JumpTableEntry {
                base: table_base,
                target: t,
            });
        }
    }

    // ── Constants & Immediates (§4.2) ─────────────────────────────────────

    /// Materialize any 64-bit constant into `rd` using the shortest sequence:
    /// 1-instruction `MOVZ`/`MOVN`, 1-instruction `ORR` bitmask immediate,
    /// 2-instruction `MOVZ`/`MOVN` + `MOVK`, or a deduplicated 8-byte literal-pool
    /// `LDR Xt, label` when that saves instructions over 3–4 `MOVK`s!
    pub fn mov_imm64(&mut self, rd: Reg, value: u64) {
        if !self.check_gpr(rd) {
            return;
        }
        if value == 0 {
            self.emit_raw(|e| e.movz(rd, 0, 0));
            return;
        }
        // Count non-zero and non-0xFFFF halfwords to see how many MOVZ/MOVN+MOVK words it takes.
        let chunks = [
            (value & 0xFFFF) as u16,
            ((value >> 16) & 0xFFFF) as u16,
            ((value >> 32) & 0xFFFF) as u16,
            ((value >> 48) & 0xFFFF) as u16,
        ];
        let non_zero = chunks.iter().filter(|&&c| c != 0).count();
        let non_ones = chunks.iter().filter(|&&c| c != 0xFFFF).count();
        let mov_words = non_zero.min(non_ones).max(1);
        if mov_words == 1 {
            self.emit_raw(|e| e.mov_imm64(rd, value));
            return;
        }
        // Try 1-instruction logical immediate `ORR Xd, XZR, #imm`!
        if crate::aarch64::encode_logical_imm(value, 64).is_some() {
            self.emit_raw(|e| {
                let _ = e.orr_imm(rd, XZR, value);
            });
            return;
        }
        if mov_words == 2 {
            self.emit_raw(|e| e.mov_imm64(rd, value));
            return;
        }
        // 3 or 4 halfwords: use deduplicated per-method literal pool (`LDR Xt, label`),
        // falling back to `mov_imm64` only if the pool is already huge.
        if self.literals.len() < 4096 {
            let idx = match self.literals.iter().position(|&v| v == value) {
                Some(i) => i,
                None => {
                    let i = self.literals.len();
                    self.literals.push(value);
                    i
                }
            };
            self.flush_words();
            self.items.push(MasmItem::LoadLit64 { rd, pool_idx: idx });
        } else {
            self.emit_raw(|e| e.mov_imm64(rd, value));
        }
    }

    /// `LDR Xd, =value`: always the deduplicated literal pool (never a `MOVZ`/`MOVK`
    /// run), for callers that name a pooled constant explicitly.
    pub fn load_literal64(&mut self, rd: Reg, value: u64) {
        if !self.check_gpr(rd) {
            return;
        }
        let idx = match self.literals.iter().position(|&v| v == value) {
            Some(i) => i,
            None => {
                self.literals.push(value);
                self.literals.len() - 1
            }
        };
        self.flush_words();
        self.items.push(MasmItem::LoadLit64 { rd, pool_idx: idx });
    }

    /// `LDR Xd, =value` backed by a dedicated (non-deduplicated) 8-byte literal-pool
    /// cell so direct-call target rebinding (`DirectCallPatchSite`) updates this call
    /// site's aligned data word atomically without aliasing any other literal or site.
    pub fn load_unique_literal64(&mut self, rd: Reg, value: u64) {
        if !self.check_gpr(rd) {
            return;
        }
        self.literals.push(value);
        let idx = self.literals.len() - 1;
        self.flush_words();
        self.items.push(MasmItem::LoadLit64 { rd, pool_idx: idx });
    }

    /// Materialize a canonical sign-extended 32-bit `int` constant into `rd` (§3).
    #[inline]
    pub fn mov_imm32_sext(&mut self, rd: Reg, value: i32) {
        self.mov_imm64(rd, (value as i64) as u64);
    }

    /// Alias for [`Self::mov_imm32_sext`].
    #[inline]
    pub fn mov_imm32(&mut self, rd: Reg, value: i32) {
        self.mov_imm32_sext(rd, value);
    }

    /// Materialize a 32-bit IEEE `float` bit pattern into `vd`.
    pub fn mov_f32_bits(&mut self, vd: FpReg, bits: u32) {
        if bits == 0 {
            self.emit_raw(|e| e.fmov_s_from_w(vd, XZR));
        } else {
            self.mov_imm64(TargetRegs::IP0, u64::from(bits));
            self.emit_raw(|e| e.fmov_s_from_w(vd, TargetRegs::IP0));
        }
    }

    /// Materialize a 64-bit IEEE `double` bit pattern into `vd`.
    pub fn mov_f64_bits(&mut self, vd: FpReg, bits: u64) {
        if bits == 0 {
            self.emit_raw(|e| e.fmov_d_from_gp(vd, XZR));
        } else {
            self.mov_imm64(TargetRegs::IP0, bits);
            self.emit_raw(|e| e.fmov_d_from_gp(vd, TargetRegs::IP0));
        }
    }

    // ── Arithmetic & Logical Macro-Ops (§4.2) ─────────────────────────────

    /// `MOV Xd, Xm` (no-op when `rd == rm`).
    pub fn mov_rr(&mut self, rd: Reg, rm: Reg) {
        if !self.check_gpr(rd) || !self.check_gpr(rm) {
            return;
        }
        if rd != rm {
            self.emit_raw(|e| e.mov(rd, rm));
        }
    }

    /// `SXTW Xd, Wn` — canonical sign-extension of a 32-bit `int` producer (§3).
    pub fn sxtw(&mut self, rd: Reg, rn: Reg) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        self.emit_raw(|e| e.sxtw(rd, rn));
    }

    /// `SXTB Xd, Wn` — sign-extend low byte to canonical 64-bit `int`.
    pub fn sxtb_w(&mut self, rd: Reg, rn: Reg) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        self.emit_raw(|e| e.sxtb(rd, rn));
    }

    /// `SXTH Xd, Wn` — sign-extend low halfword to canonical 64-bit `int`.
    pub fn sxth_w(&mut self, rd: Reg, rn: Reg) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        self.emit_raw(|e| e.sxth(rd, rn));
    }

    /// Copy `SP` into `rd` (`ADD Xd, SP, #0`).
    pub fn mov_from_sp(&mut self, rd: Reg) {
        if !self.check_gpr(rd) {
            return;
        }
        self.emit_raw(|e| e.add_imm(rd, SP, 0, false));
    }

    /// Compare `rn` and `rm` (`CMP Wn, Wm` when `is_32`, else `CMP Xn, Xm`).
    pub fn cmp_rr(&mut self, rn: Reg, rm: Reg, is_32: bool) {
        if !self.check_gpr(rn) || !self.check_gpr(rm) {
            return;
        }
        self.emit_raw(|e| {
            if is_32 {
                e.cmp_w(rn, rm);
            } else {
                e.cmp(rn, rm);
            }
        });
    }

    /// Alias for [`Self::add_imm_w_ext`] with `sign_extend = true`.
    #[inline]
    pub fn add_imm32_sxt(&mut self, rd: Reg, rn: Reg, imm: i32) {
        self.add_imm_w_ext(rd, rn, imm, true);
    }

    /// Alias for [`Self::cmp_imm_w_any`].
    #[inline]
    pub fn cmp_imm32(&mut self, rn: Reg, imm: i32) {
        self.cmp_imm_w_any(rn, imm);
    }

    /// Alias for [`Self::cmp_imm64_any`].
    #[inline]
    pub fn cmp_imm64(&mut self, rn: Reg, imm: i64) {
        self.cmp_imm64_any(rn, imm);
    }

    /// Total 64-bit `rd = rn + signed_imm` (`SP`-safe on both `rd` and `rn`).
    pub fn add_imm64(&mut self, rd: impl Into<RegSp>, rn: impl Into<RegSp>, imm: i64) {
        let (rd, rn) = (rd.into(), rn.into());
        if !self.check_reg_sp(rd) || !self.check_reg_sp(rn) {
            return;
        }
        if imm == 0 && rd == rn {
            return;
        }
        let neg = imm < 0;
        let mag = imm.unsigned_abs();
        if mag <= 0xFFF {
            let m = mag as u16;
            self.emit_raw(|e| {
                if neg {
                    e.sub_imm(rd, rn, m, false);
                } else {
                    e.add_imm(rd, rn, m, false);
                }
            });
        } else if (mag & 0xFFF) == 0 && (mag >> 12) <= 0xFFF {
            let hi = (mag >> 12) as u16;
            self.emit_raw(|e| {
                if neg {
                    e.sub_imm(rd, rn, hi, true);
                } else {
                    e.add_imm(rd, rn, hi, true);
                }
            });
        } else if mag <= 0xFF_FFFF {
            // Exact two-step immediate (`hi` then `lo`; works even when `rd == IP0`).
            let hi = ((mag >> 12) & 0xFFF) as u16;
            let lo = (mag & 0xFFF) as u16;
            self.emit_raw(|e| {
                if neg {
                    e.sub_imm(rd, rn, hi, true);
                    e.sub_imm(rd, rd, lo, false);
                } else {
                    e.add_imm(rd, rn, hi, true);
                    e.add_imm(rd, rd, lo, false);
                }
            });
        } else {
            let scratch = if rn.enc() == TargetRegs::IP0.enc() {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            if rn.enc() == scratch.enc() {
                self.failed = true;
                return;
            }
            self.mov_imm64(scratch, mag);
            self.emit_raw(|e| {
                if neg {
                    e.sub_ext(rd, rn, scratch, Extend::UXTX, 0);
                } else {
                    e.add_ext(rd, rn, scratch, Extend::UXTX, 0);
                }
            });
        }
    }

    /// Total 64-bit `rd = rn - imm`.
    #[inline]
    pub fn sub_imm64(&mut self, rd: impl Into<RegSp>, rn: impl Into<RegSp>, imm: i64) {
        if let Some(neg) = imm.checked_neg() {
            self.add_imm64(rd, rn, neg);
        } else {
            // `imm == i64::MIN`: `-i64::MIN` mod 2^64 is `0x8000_0000_0000_0000`.
            let (rd, rn) = (rd.into(), rn.into());
            if !self.check_reg_sp(rd) || !self.check_reg_sp(rn) {
                return;
            }
            let scratch = if rn.enc() == TargetRegs::IP0.enc() {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, i64::MIN as u64);
            self.emit_raw(|e| e.sub_ext(rd, rn, scratch, Extend::UXTX, 0));
        }
    }

    /// Total 32-bit `Wd = Wn + imm` followed by `SXTW Xd, Wd` when `sign_extend` is true.
    pub fn add_imm_w_ext(&mut self, rd: Reg, rn: Reg, imm: i32, sign_extend: bool) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        let signed = i64::from(imm);
        let neg = signed < 0;
        let mag = signed.unsigned_abs();
        if mag <= 0xFFF {
            let m = mag as u16;
            self.emit_raw(|e| {
                if neg {
                    e.sub_imm_w(rd, rn, m, false);
                } else {
                    e.add_imm_w(rd, rn, m, false);
                }
                if sign_extend {
                    e.sxtw(rd, rd);
                }
            });
        } else if (mag & 0xFFF) == 0 && (mag >> 12) <= 0xFFF {
            let hi = (mag >> 12) as u16;
            self.emit_raw(|e| {
                if neg {
                    e.sub_imm_w(rd, rn, hi, true);
                } else {
                    e.add_imm_w(rd, rn, hi, true);
                }
                if sign_extend {
                    e.sxtw(rd, rd);
                }
            });
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, u64::from(imm as u32));
            self.emit_raw(|e| {
                e.add_w(rd, rn, scratch);
                if sign_extend {
                    e.sxtw(rd, rd);
                }
            });
        }
    }

    /// Total 32-bit `Wd = Wn - imm` (without `SXTW`, e.g. jump-table key rebasing).
    pub fn sub_imm_w_any(&mut self, rd: Reg, rn: Reg, imm: i32) {
        if let Some(neg) = imm.checked_neg() {
            self.add_imm_w_ext(rd, rn, neg, false);
        } else {
            if !self.check_gpr(rd) || !self.check_gpr(rn) {
                return;
            }
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, u64::from(imm as u32));
            self.emit_raw(|e| e.sub_w(rd, rn, scratch));
        }
    }

    /// Total 32-bit compare `CMP Wn, #imm` (`CMN` for small negatives, scratch for wide).
    pub fn cmp_imm_w_any(&mut self, rn: Reg, imm: i32) {
        if !self.check_gpr(rn) {
            return;
        }
        let v = i64::from(imm);
        if (0..=0xFFF).contains(&v) {
            self.emit_raw(|e| e.cmp_imm_w(rn, v as u16));
        } else if (-0xFFF..0).contains(&v) {
            self.emit_raw(|e| e.cmn_imm_w(rn, (-v) as u16));
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, u64::from(imm as u32));
            self.emit_raw(|e| e.cmp_w(rn, scratch));
        }
    }

    /// Total 64-bit compare `CMP Xn, #imm` (`CMN` for small negatives, scratch for wide).
    pub fn cmp_imm64_any(&mut self, rn: Reg, imm: i64) {
        if !self.check_gpr(rn) {
            return;
        }
        if (0..=0xFFF).contains(&imm) {
            self.emit_raw(|e| e.cmp_imm(rn, imm as u16));
        } else if (-0xFFF..0).contains(&imm) {
            self.emit_raw(|e| e.cmn_imm(rn, (-imm) as u16));
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, imm as u64);
            self.emit_raw(|e| e.cmp(rn, scratch));
        }
    }

    /// Total 64-bit `AND Xd, Xn, #mask` (bitmask immediate when encodable, else scratch).
    pub fn and_imm64_any(&mut self, rd: Reg, rn: Reg, mask: u64) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        if crate::aarch64::encode_logical_imm(mask, 64).is_some() {
            self.emit_raw(|e| {
                let _ = e.and_imm(rd, rn, mask);
            });
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, mask);
            self.emit_raw(|e| e.and(rd, rn, scratch));
        }
    }

    /// Total 64-bit `ORR Xd, Xn, #mask`.
    pub fn orr_imm64_any(&mut self, rd: Reg, rn: Reg, mask: u64) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        if crate::aarch64::encode_logical_imm(mask, 64).is_some() {
            self.emit_raw(|e| {
                let _ = e.orr_imm(rd, rn, mask);
            });
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, mask);
            self.emit_raw(|e| e.orr(rd, rn, scratch));
        }
    }

    /// Total 64-bit `EOR Xd, Xn, #mask`.
    pub fn eor_imm64_any(&mut self, rd: Reg, rn: Reg, mask: u64) {
        if !self.check_gpr(rd) || !self.check_gpr(rn) {
            return;
        }
        if crate::aarch64::encode_logical_imm(mask, 64).is_some() {
            self.emit_raw(|e| {
                let _ = e.eor_imm(rd, rn, mask);
            });
        } else {
            let scratch = if rn == TargetRegs::IP0 {
                TargetRegs::IP1
            } else {
                TargetRegs::IP0
            };
            self.mov_imm64(scratch, mask);
            self.emit_raw(|e| e.eor(rd, rn, scratch));
        }
    }

    // ── Addressing Selector (§4.2) ────────────────────────────────────────

    /// Materialize `addr_scratch = base + offset` safely without clobbering `base`
    /// or `avoid`.
    fn materialize_addr(&mut self, base: RegSp, offset: i32, avoid: Option<RegZr>) -> Option<Reg> {
        let avoid_enc = avoid.map(|r| r.enc());
        let scratch = if base.enc() != TargetRegs::IP0.enc() && avoid_enc != Some(TargetRegs::IP0.enc()) {
            TargetRegs::IP0
        } else if base.enc() != TargetRegs::IP1.enc() && avoid_enc != Some(TargetRegs::IP1.enc()) {
            TargetRegs::IP1
        } else {
            self.failed = true;
            return None;
        };
        self.add_imm64(scratch, base, i64::from(offset));
        Some(scratch)
    }

    /// Load `[base + offset]` into `dst` at `width`, automatically picking scaled
    /// unsigned `imm12`, unscaled signed `imm9` (`LDUR*`), or scratch materialization.
    /// Note: `GpMemWidth::W32S` (`LDRSW` / `LDURSW`) directly produces a canonical
    /// sign-extended 64-bit Java `int` in one instruction!
    pub fn ldr_gp(&mut self, width: GpMemWidth, dst: Reg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_gpr(dst) || !self.check_reg_sp(base) {
            return;
        }
        let scale = width.scale_bytes();
        let max_scaled = scale * 4095;
        if offset >= 0 && offset % scale == 0 && offset <= max_scaled {
            let uoff = offset as u16;
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    GpMemWidth::B8U => e.ldrb_imm(dst, base, uoff),
                    GpMemWidth::B8S => e.ldrsb_imm_x(dst, base, uoff),
                    GpMemWidth::H16U => e.ldrh_imm(dst, base, uoff),
                    GpMemWidth::H16S => e.ldrsh_imm_x(dst, base, uoff),
                    GpMemWidth::W32U => e.ldr_imm_w(dst, base, uoff),
                    GpMemWidth::W32S => e.ldrsw_imm(dst, base, uoff),
                    GpMemWidth::X64 => e.ldr_imm(dst, base, uoff),
                };
            });
            if !ok {
                self.failed = true;
            }
        } else if (-256..=255).contains(&offset) {
            let ioff = offset as i16;
            self.emit_raw(|e| match width {
                GpMemWidth::B8U => e.ldurb(dst, base, ioff),
                GpMemWidth::B8S => e.ldursb_x(dst, base, ioff),
                GpMemWidth::H16U => e.ldurh(dst, base, ioff),
                GpMemWidth::H16S => e.ldursh_x(dst, base, ioff),
                GpMemWidth::W32U => e.ldur_w(dst, base, ioff),
                GpMemWidth::W32S => e.ldursw(dst, base, ioff),
                GpMemWidth::X64 => e.ldur(dst, base, ioff),
            });
        } else if let Some(addr) = self.materialize_addr(base, offset, None) {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    GpMemWidth::B8U => e.ldrb_imm(dst, addr, 0),
                    GpMemWidth::B8S => e.ldrsb_imm_x(dst, addr, 0),
                    GpMemWidth::H16U => e.ldrh_imm(dst, addr, 0),
                    GpMemWidth::H16S => e.ldrsh_imm_x(dst, addr, 0),
                    GpMemWidth::W32U => e.ldr_imm_w(dst, addr, 0),
                    GpMemWidth::W32S => e.ldrsw_imm(dst, addr, 0),
                    GpMemWidth::X64 => e.ldr_imm(dst, addr, 0),
                };
            });
            if !ok {
                self.failed = true;
            }
        }
    }

    /// Store `src` (which may be `XZR`) to `[base + offset]` at `width`.
    pub fn str_gp(
        &mut self,
        width: GpMemWidth,
        src: impl Into<RegZr>,
        base: impl Into<RegSp>,
        offset: i32,
    ) {
        let (src, base) = (src.into(), base.into());
        if !self.check_reg_zr(src) || !self.check_reg_sp(base) {
            return;
        }
        let scale = width.scale_bytes();
        let max_scaled = scale * 4095;
        if offset >= 0 && offset % scale == 0 && offset <= max_scaled {
            let uoff = offset as u16;
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    GpMemWidth::B8U | GpMemWidth::B8S => e.strb_imm(src, base, uoff),
                    GpMemWidth::H16U | GpMemWidth::H16S => e.strh_imm(src, base, uoff),
                    GpMemWidth::W32U | GpMemWidth::W32S => e.str_imm_w(src, base, uoff),
                    GpMemWidth::X64 => e.str_imm(src, base, uoff),
                };
            });
            if !ok {
                self.failed = true;
            }
        } else if (-256..=255).contains(&offset) {
            let ioff = offset as i16;
            self.emit_raw(|e| match width {
                GpMemWidth::B8U | GpMemWidth::B8S => e.sturb(src, base, ioff),
                GpMemWidth::H16U | GpMemWidth::H16S => e.sturh(src, base, ioff),
                GpMemWidth::W32U | GpMemWidth::W32S => e.stur_w(src, base, ioff),
                GpMemWidth::X64 => e.stur(src, base, ioff),
            });
        } else if let Some(addr) = self.materialize_addr(base, offset, Some(src)) {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    GpMemWidth::B8U | GpMemWidth::B8S => e.strb_imm(src, addr, 0),
                    GpMemWidth::H16U | GpMemWidth::H16S => e.strh_imm(src, addr, 0),
                    GpMemWidth::W32U | GpMemWidth::W32S => e.str_imm_w(src, addr, 0),
                    GpMemWidth::X64 => e.str_imm(src, addr, 0),
                };
            });
            if !ok {
                self.failed = true;
            }
        }
    }

    /// Load SIMD/FP `[base + offset]` into `dst` at `width` (`S32`, `D64`, `Q128`).
    pub fn ldr_fp(&mut self, width: FpMemWidth, dst: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) {
            return;
        }
        let scale = width.scale_bytes();
        let max_scaled = scale * 4095;
        if offset >= 0 && offset % scale == 0 && offset <= max_scaled {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    FpMemWidth::S32 => e.ldr_fp_s(dst, base, offset as u16),
                    FpMemWidth::D64 => e.ldr_fp_d(dst, base, offset as u16),
                    FpMemWidth::Q128 => e.ldr_q_imm(dst, base, offset as u16),
                };
            });
            if !ok {
                self.failed = true;
            }
        } else if (-256..=255).contains(&offset) {
            let ioff = offset as i16;
            self.emit_raw(|e| match width {
                FpMemWidth::S32 => e.ldur_fp_s(dst, base, ioff),
                FpMemWidth::D64 => e.ldur_fp_d(dst, base, ioff),
                FpMemWidth::Q128 => e.ldur_q(dst, base, ioff),
            });
        } else if let Some(addr) = self.materialize_addr(base, offset, None) {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    FpMemWidth::S32 => e.ldr_fp_s(dst, addr, 0),
                    FpMemWidth::D64 => e.ldr_fp_d(dst, addr, 0),
                    FpMemWidth::Q128 => e.ldr_q_imm(dst, addr, 0),
                };
            });
            if !ok {
                self.failed = true;
            }
        }
    }

    /// Store SIMD/FP `src` to `[base + offset]` at `width` (`S32`, `D64`, `Q128`).
    pub fn str_fp(&mut self, width: FpMemWidth, src: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) {
            return;
        }
        let scale = width.scale_bytes();
        let max_scaled = scale * 4095;
        if offset >= 0 && offset % scale == 0 && offset <= max_scaled {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    FpMemWidth::S32 => e.str_fp_s(src, base, offset as u16),
                    FpMemWidth::D64 => e.str_fp_d(src, base, offset as u16),
                    FpMemWidth::Q128 => e.str_q_imm(src, base, offset as u16),
                };
            });
            if !ok {
                self.failed = true;
            }
        } else if (-256..=255).contains(&offset) {
            let ioff = offset as i16;
            self.emit_raw(|e| match width {
                FpMemWidth::S32 => e.stur_fp_s(src, base, ioff),
                FpMemWidth::D64 => e.stur_fp_d(src, base, ioff),
                FpMemWidth::Q128 => e.stur_q(src, base, ioff),
            });
        } else if let Some(addr) = self.materialize_addr(base, offset, None) {
            let mut ok = true;
            self.emit_raw(|e| {
                ok = match width {
                    FpMemWidth::S32 => e.str_fp_s(src, addr, 0),
                    FpMemWidth::D64 => e.str_fp_d(src, addr, 0),
                    FpMemWidth::Q128 => e.str_q_imm(src, addr, 0),
                };
            });
            if !ok {
                self.failed = true;
            }
        }
    }

    /// Store 64-bit GPR pair `rt1, rt2` at `[base + offset]`, falling back to two
    /// `str_gp`s when `offset` is outside `STP`'s signed `imm7 * 8` (`-512..=504`).
    pub fn stp_gp(
        &mut self,
        rt1: impl Into<RegZr>,
        rt2: impl Into<RegZr>,
        base: impl Into<RegSp>,
        offset: i32,
    ) {
        let (rt1, rt2, base) = (rt1.into(), rt2.into(), base.into());
        if !self.check_reg_zr(rt1) || !self.check_reg_zr(rt2) || !self.check_reg_sp(base) {
            return;
        }
        if offset % 8 == 0 && (-512..=504).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.stp(rt1, rt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(8) {
            self.str_gp(GpMemWidth::X64, rt1, base, offset);
            self.str_gp(GpMemWidth::X64, rt2, base, off2);
        } else {
            self.failed = true;
        }
    }

    /// Load 64-bit GPR pair `rt1, rt2` from `[base + offset]`, falling back to two
    /// `ldr_gp`s when `offset` is outside `LDP`'s signed `imm7 * 8` (`-512..=504`)
    /// (avoiding clobbering `base` when `rt1 == base`).
    pub fn ldp_gp(&mut self, rt1: Reg, rt2: Reg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_gpr(rt1) || !self.check_gpr(rt2) || !self.check_reg_sp(base) || rt1 == rt2 {
            self.failed = true;
            return;
        }
        if offset % 8 == 0 && (-512..=504).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.ldp(rt1, rt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(8) {
            if RegSp::X(rt1) == base {
                self.ldr_gp(GpMemWidth::X64, rt2, base, off2);
                self.ldr_gp(GpMemWidth::X64, rt1, base, offset);
            } else {
                self.ldr_gp(GpMemWidth::X64, rt1, base, offset);
                self.ldr_gp(GpMemWidth::X64, rt2, base, off2);
            }
        } else {
            self.failed = true;
        }
    }

    /// Store 64-bit FP pair `vt1, vt2` (`D` regs) at `[base + offset]`.
    pub fn stp_d(&mut self, vt1: FpReg, vt2: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) {
            return;
        }
        if offset % 8 == 0 && (-512..=504).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.stp_d(vt1, vt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(8) {
            self.str_fp(FpMemWidth::D64, vt1, base, offset);
            self.str_fp(FpMemWidth::D64, vt2, base, off2);
        } else {
            self.failed = true;
        }
    }

    /// Load 64-bit FP pair `vt1, vt2` (`D` regs) from `[base + offset]`.
    pub fn ldp_d(&mut self, vt1: FpReg, vt2: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) || vt1 == vt2 {
            self.failed = true;
            return;
        }
        if offset % 8 == 0 && (-512..=504).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.ldp_d(vt1, vt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(8) {
            self.ldr_fp(FpMemWidth::D64, vt1, base, offset);
            self.ldr_fp(FpMemWidth::D64, vt2, base, off2);
        } else {
            self.failed = true;
        }
    }

    /// Load 128-bit NEON vector `dst` (`Q` reg) from `[base + offset]`.
    #[inline]
    pub fn ldr_q(&mut self, dst: FpReg, base: impl Into<RegSp>, offset: i32) {
        self.ldr_fp(FpMemWidth::Q128, dst, base, offset);
    }

    /// Store 128-bit NEON vector `src` (`Q` reg) to `[base + offset]`.
    #[inline]
    pub fn str_q(&mut self, src: FpReg, base: impl Into<RegSp>, offset: i32) {
        self.str_fp(FpMemWidth::Q128, src, base, offset);
    }

    /// Load 128-bit NEON pair `vt1, vt2` (`Q` regs) from `[base + offset]`.
    pub fn ldp_q(&mut self, vt1: FpReg, vt2: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) || vt1 == vt2 {
            self.failed = true;
            return;
        }
        if offset % 16 == 0 && (-1024..=1008).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.ldp_q(vt1, vt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(16) {
            self.ldr_q(vt1, base, offset);
            self.ldr_q(vt2, base, off2);
        } else {
            self.failed = true;
        }
    }

    /// Store 128-bit NEON pair `vt1, vt2` (`Q` regs) to `[base + offset]`.
    pub fn stp_q(&mut self, vt1: FpReg, vt2: FpReg, base: impl Into<RegSp>, offset: i32) {
        let base = base.into();
        if !self.check_reg_sp(base) {
            return;
        }
        if offset % 16 == 0 && (-1024..=1008).contains(&offset) {
            let mut ok = true;
            self.emit_raw(|e| ok = e.stp_q(vt1, vt2, base, offset as i16));
            if !ok {
                self.failed = true;
            }
        } else if let Some(off2) = offset.checked_add(16) {
            self.str_q(vt1, base, offset);
            self.str_q(vt2, base, off2);
        } else {
            self.failed = true;
        }
    }

    // ── Intent-Named JMM Barriers & Atomics (§4.2, §7) ────────────────────

    /// Volatile / acquire load (`LDARB` / `LDARH` / `LDAR W` / `LDAR X`) from `[addr]`.
    /// Note: for `W32` Java `int` volatile reads, call `sxtw(dst, dst)` afterwards to
    /// establish the canonical sign-extended `int` representation (§3).
    pub fn acquire_load(&mut self, width: OrderedWidth, dst: Reg, addr: impl Into<RegSp>) {
        let addr = addr.into();
        if !self.check_gpr(dst) || !self.check_reg_sp(addr) {
            return;
        }
        self.emit_raw(|e| match width {
            OrderedWidth::B8 => e.ldarb(dst, addr),
            OrderedWidth::H16 => e.ldarh(dst, addr),
            OrderedWidth::W32 => e.ldar_w(dst, addr),
            OrderedWidth::X64 => e.ldar(dst, addr),
        });
    }

    /// Volatile / release store (`STLRB` / `STLRH` / `STLR W` / `STLR X`) of `src` to `[addr]`.
    pub fn release_store(
        &mut self,
        width: OrderedWidth,
        src: impl Into<RegZr>,
        addr: impl Into<RegSp>,
    ) {
        let (src, addr) = (src.into(), addr.into());
        if !self.check_reg_zr(src) || !self.check_reg_sp(addr) {
            return;
        }
        self.emit_raw(|e| match width {
            OrderedWidth::B8 => e.stlrb(src, addr),
            OrderedWidth::H16 => e.stlrh(src, addr),
            OrderedWidth::W32 => e.stlr_w(src, addr),
            OrderedWidth::X64 => e.stlr(src, addr),
        });
    }

    /// Typed acquire load (`LDAR*`) with automatic sign-extension for `B8S`/`H16S`/`W32S`.
    pub fn load_acquire(&mut self, width: GpMemWidth, dst: Reg, addr: impl Into<RegSp>) {
        let ord = match width {
            GpMemWidth::B8U | GpMemWidth::B8S => OrderedWidth::B8,
            GpMemWidth::H16U | GpMemWidth::H16S => OrderedWidth::H16,
            GpMemWidth::W32U | GpMemWidth::W32S => OrderedWidth::W32,
            GpMemWidth::X64 => OrderedWidth::X64,
        };
        self.acquire_load(ord, dst, addr);
        match width {
            GpMemWidth::B8S => self.sxtb_w(dst, dst),
            GpMemWidth::H16S => self.sxth_w(dst, dst),
            GpMemWidth::W32S => self.sxtw(dst, dst),
            _ => {}
        }
    }

    /// Typed release store (`STLR*`) for `GpMemWidth`.
    pub fn store_release(
        &mut self,
        width: GpMemWidth,
        src: impl Into<RegZr>,
        addr: impl Into<RegSp>,
    ) {
        let ord = match width {
            GpMemWidth::B8U | GpMemWidth::B8S => OrderedWidth::B8,
            GpMemWidth::H16U | GpMemWidth::H16S => OrderedWidth::H16,
            GpMemWidth::W32U | GpMemWidth::W32S => OrderedWidth::W32,
            GpMemWidth::X64 => OrderedWidth::X64,
        };
        self.release_store(ord, src, addr);
    }

    /// JMM `storeStoreFence` / TLAB object publication & final-field freeze (`DMB ISHST`, §7).
    pub fn store_store_fence(&mut self) {
        self.emit_raw(|e| e.dmb_ishst());
    }

    /// JMM `acquireFence` (`DMB ISHLD`, §7).
    pub fn load_load_fence(&mut self) {
        self.emit_raw(|e| e.dmb_ishld());
    }

    /// JMM `releaseFence` (`DMB ISH`, §7).
    pub fn release_fence(&mut self) {
        self.emit_raw(|e| e.dmb_ish());
    }

    /// JMM `fullFence` / StoreLoad barrier (`DMB ISH`, §7).
    pub fn full_fence(&mut self) {
        self.emit_raw(|e| e.dmb_ish());
    }

    /// `Thread.onSpinWait()` (`ISB`, §2.2 & §7).
    pub fn on_spin_wait(&mut self) {
        self.emit_raw(|e| e.isb());
    }

    /// Read a concurrently published 32-bit data-cell guard word (inline cache
    /// `class_id`, resolution state) with acquire ordering (`LDAR W`, Decision 4 & §7).
    #[inline]
    pub fn read_ic_guard_acquire(&mut self, dst: Reg, cell_addr: impl Into<RegSp>) {
        self.acquire_load(OrderedWidth::W32, dst, cell_addr);
    }

    /// Volatile 64-bit compare-and-set (`expected` compared against `[addr]`, storing
    /// `new_val` on match and setting `dst` to `1` on success / `0` on failure).
    /// Emits ARMv8.1 LSE `CASAL` when `cpu.has_lse`, else `LDAXR`/`STLXR` + `DMB ISH` (§7).
    pub fn cas64_seqcst(
        &mut self,
        dst: Reg,
        addr: Reg,
        expected: Reg,
        new_val: Reg,
    ) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(expected)
            || !self.check_gpr(new_val)
            || addr == TargetRegs::IP0
            || expected == TargetRegs::IP0
            || new_val == TargetRegs::IP0
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            // Copy `expected` into `IP0` because `CASAL Xs, Xt, [Xn]` overwrites `Xs`
            // with the old memory value!
            self.mov_rr(TargetRegs::IP0, expected);
            self.emit_raw(|e| {
                e.casal(TargetRegs::IP0, new_val, addr);
                e.cmp(TargetRegs::IP0, expected);
                e.cset(dst, Cond::EQ);
            });
        } else {
            let retry = self.new_label();
            let fail = self.new_label();
            let done = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr(TargetRegs::IP0, addr);
                e.cmp(TargetRegs::IP0, expected);
            });
            self.b_cond(Cond::NE, fail);
            if addr == TargetRegs::IP1 || new_val == TargetRegs::IP1 || expected == TargetRegs::IP1 {
                self.failed = true;
                return;
            }
            self.emit_raw(|e| {
                let ok = e.stlxr(TargetRegs::IP1, new_val, addr);
                if !ok {
                    e.b(1 << 26); // triggers overflow -> fail closed
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.full_fence();
            self.emit_raw(|e| e.movz(dst, 1, 0));
            self.b(done);
            self.bind(fail);
            // Clear exclusive monitor and still provide sequential consistency on failure.
            self.full_fence();
            self.emit_raw(|e| e.movz(dst, 0, 0));
            self.bind(done);
        }
    }

    /// Volatile 32-bit compare-and-set (`CASAL W` when `cpu.has_lse`, else
    /// `LDAXR W`/`STLXR W` + `DMB ISH`, §7).
    pub fn cas32_seqcst(
        &mut self,
        dst: Reg,
        addr: Reg,
        expected: Reg,
        new_val: Reg,
    ) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(expected)
            || !self.check_gpr(new_val)
            || addr == TargetRegs::IP0
            || expected == TargetRegs::IP0
            || new_val == TargetRegs::IP0
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            self.mov_rr(TargetRegs::IP0, expected);
            self.emit_raw(|e| {
                e.casal_w(TargetRegs::IP0, new_val, addr);
                e.cmp_w(TargetRegs::IP0, expected);
                e.cset(dst, Cond::EQ);
            });
        } else {
            let retry = self.new_label();
            let fail = self.new_label();
            let done = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr_w(TargetRegs::IP0, addr);
                e.cmp_w(TargetRegs::IP0, expected);
            });
            self.b_cond(Cond::NE, fail);
            if addr == TargetRegs::IP1 || new_val == TargetRegs::IP1 || expected == TargetRegs::IP1 {
                self.failed = true;
                return;
            }
            self.emit_raw(|e| {
                let ok = e.stlxr_w(TargetRegs::IP1, new_val, addr);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.full_fence();
            self.emit_raw(|e| e.movz(dst, 1, 0));
            self.b(done);
            self.bind(fail);
            self.full_fence();
            self.emit_raw(|e| e.movz(dst, 0, 0));
            self.bind(done);
        }
    }

    /// Byte-swap the low 16 bits of `src` into `dst` (`REV16 Wd, Wn`).
    pub fn bswap16_w(&mut self, dst: Reg, src: Reg) {
        if self.check_gpr(dst) && self.check_gpr(src) {
            self.emit_raw(|e| e.rev16_w(dst, src));
        }
    }

    /// Byte-swap 32-bit `src` into canonical sign-extended `dst` (`REV Wd, Wn; SXTW Xd, Wd`).
    pub fn bswap32_w(&mut self, dst: Reg, src: Reg) {
        if self.check_gpr(dst) && self.check_gpr(src) {
            self.emit_raw(|e| {
                e.rev_w(dst, src);
                e.sxtw(dst, dst);
            });
        }
    }

    /// Byte-swap 64-bit `src` into `dst` (`REV Xd, Xn`).
    pub fn bswap64(&mut self, dst: Reg, src: Reg) {
        if self.check_gpr(dst) && self.check_gpr(src) {
            self.emit_raw(|e| e.rev(dst, src));
        }
    }

    /// Sequentially consistent 64-bit atomic fetch-and-add (`§7`):
    /// atomically adds `delta` to `[addr]` and writes the pre-add value into `dst`
    /// (`dst` must not alias `addr`, `delta`, `IP0`, or `IP1`).
    pub fn fetch_add64_seqcst(&mut self, dst: Reg, addr: Reg, delta: Reg) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(delta)
            || dst == addr
            || dst == delta
            || addr == TargetRegs::IP0
            || addr == TargetRegs::IP1
            || delta == TargetRegs::IP0
            || delta == TargetRegs::IP1
            || dst == TargetRegs::IP0
            || dst == TargetRegs::IP1
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            self.emit_raw(|e| e.ldaddal(delta, dst, addr));
        } else {
            let retry = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr(dst, addr);
                e.add(TargetRegs::IP0, dst, delta);
                let ok = e.stlxr(TargetRegs::IP1, TargetRegs::IP0, addr);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.full_fence();
        }
    }

    /// Sequentially consistent 32-bit atomic fetch-and-add (`§7`):
    /// atomically adds `W(delta)` to `[addr]` and writes the sign-extended pre-add
    /// 32-bit value into `dst` (`dst` must not alias `addr`, `delta`, `IP0`, or `IP1`).
    pub fn fetch_add32_seqcst(&mut self, dst: Reg, addr: Reg, delta: Reg) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(delta)
            || dst == addr
            || dst == delta
            || addr == TargetRegs::IP0
            || addr == TargetRegs::IP1
            || delta == TargetRegs::IP0
            || delta == TargetRegs::IP1
            || dst == TargetRegs::IP0
            || dst == TargetRegs::IP1
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            self.emit_raw(|e| {
                e.ldaddal_w(delta, dst, addr);
                e.sxtw(dst, dst);
            });
        } else {
            let retry = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr_w(dst, addr);
                e.add_w(TargetRegs::IP0, dst, delta);
                let ok = e.stlxr_w(TargetRegs::IP1, TargetRegs::IP0, addr);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.full_fence();
            self.sxtw(dst, dst);
        }
    }

    /// Sequentially consistent 64-bit compare-and-exchange returning the witness (`old` value) in `dst`.
    pub fn cas64_exchange_seqcst(
        &mut self,
        dst: Reg,
        addr: Reg,
        expected: Reg,
        new_val: Reg,
    ) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(expected)
            || !self.check_gpr(new_val)
            || addr == TargetRegs::IP0
            || expected == TargetRegs::IP0
            || new_val == TargetRegs::IP0
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            self.mov_rr(TargetRegs::IP0, expected);
            self.emit_raw(|e| {
                e.casal(TargetRegs::IP0, new_val, addr);
            });
            self.mov_rr(dst, TargetRegs::IP0);
        } else {
            let retry = self.new_label();
            let done = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr(TargetRegs::IP0, addr);
                e.cmp(TargetRegs::IP0, expected);
            });
            self.b_cond(Cond::NE, done);
            if addr == TargetRegs::IP1 || new_val == TargetRegs::IP1 || expected == TargetRegs::IP1 {
                self.failed = true;
                return;
            }
            self.emit_raw(|e| {
                let ok = e.stlxr(TargetRegs::IP1, new_val, addr);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.bind(done);
            self.full_fence();
            self.mov_rr(dst, TargetRegs::IP0);
        }
    }

    /// Sequentially consistent 32-bit compare-and-exchange returning sign-extended witness in `dst`.
    pub fn cas32_exchange_seqcst(
        &mut self,
        dst: Reg,
        addr: Reg,
        expected: Reg,
        new_val: Reg,
    ) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(expected)
            || !self.check_gpr(new_val)
            || addr == TargetRegs::IP0
            || expected == TargetRegs::IP0
            || new_val == TargetRegs::IP0
        {
            self.failed = true;
            return;
        }
        if self.cpu.has_lse {
            self.mov_rr(TargetRegs::IP0, expected);
            self.emit_raw(|e| {
                e.casal_w(TargetRegs::IP0, new_val, addr);
                e.sxtw(dst, TargetRegs::IP0);
            });
        } else {
            let retry = self.new_label();
            let done = self.new_label();
            self.bind(retry);
            self.emit_raw(|e| {
                e.ldaxr_w(TargetRegs::IP0, addr);
                e.cmp_w(TargetRegs::IP0, expected);
            });
            self.b_cond(Cond::NE, done);
            if addr == TargetRegs::IP1 || new_val == TargetRegs::IP1 || expected == TargetRegs::IP1 {
                self.failed = true;
                return;
            }
            self.emit_raw(|e| {
                let ok = e.stlxr_w(TargetRegs::IP1, new_val, addr);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.cbnz_w(TargetRegs::IP1, retry);
            self.bind(done);
            self.full_fence();
            self.sxtw(dst, TargetRegs::IP0);
        }
    }

    /// Sequentially consistent 64-bit atomic swap (`getAndSetLong`), returning old value in `dst`.
    pub fn swap64_seqcst(&mut self, dst: Reg, addr: Reg, new_val: Reg) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(new_val)
            || dst == addr
            || dst == new_val
            || addr == TargetRegs::IP1
            || new_val == TargetRegs::IP1
            || dst == TargetRegs::IP1
        {
            self.failed = true;
            return;
        }
        let retry = self.new_label();
        self.bind(retry);
        self.emit_raw(|e| {
            e.ldaxr(dst, addr);
            let ok = e.stlxr(TargetRegs::IP1, new_val, addr);
            if !ok {
                e.b(1 << 26);
            }
        });
        self.cbnz_w(TargetRegs::IP1, retry);
        self.full_fence();
    }

    /// Sequentially consistent 32-bit atomic swap (`getAndSetInt`), returning sign-extended old value in `dst`.
    pub fn swap32_seqcst(&mut self, dst: Reg, addr: Reg, new_val: Reg) {
        if !self.check_gpr(dst)
            || !self.check_gpr(addr)
            || !self.check_gpr(new_val)
            || dst == addr
            || dst == new_val
            || addr == TargetRegs::IP1
            || new_val == TargetRegs::IP1
            || dst == TargetRegs::IP1
        {
            self.failed = true;
            return;
        }
        let retry = self.new_label();
        self.bind(retry);
        self.emit_raw(|e| {
            e.ldaxr_w(dst, addr);
            let ok = e.stlxr_w(TargetRegs::IP1, new_val, addr);
            if !ok {
                e.b(1 << 26);
            }
        });
        self.cbnz_w(TargetRegs::IP1, retry);
        self.full_fence();
        self.sxtw(dst, dst);
    }

    // ── Frame Prologue / Epilogue (§6.1) ──────────────────────────────────

    /// Emit standard AAPCS64 frame prologue:
    /// 1. `STP X29, X30, [SP, #-16]!`; `ADD X29, SP, #0`
    /// 2. Stack-bang every 4 KiB page crossed before adjusting `SP`
    /// 3. `SUB SP, SP, #frame_below_fp` (must be 16-byte aligned!)
    /// 4. Save `saved_gprs` starting at `[FP + gpr_save_off]` and `saved_fprs` (`D8`–`D15`)
    ///    starting at `[FP + fpr_save_off]`.
    pub fn emit_prologue(
        &mut self,
        frame_below_fp: i32,
        saved_gprs: &[Reg],
        gpr_save_off: i32,
        saved_fprs: &[FpReg],
        fpr_save_off: i32,
    ) {
        if frame_below_fp < 0 || frame_below_fp & 15 != 0 {
            self.failed = true;
            return;
        }
        let Some(probes) = stack_bang_probe_offsets(frame_below_fp) else {
            self.failed = true;
            return;
        };
        self.emit_raw(|e| {
            let _ = e.stp_pre(TargetRegs::FP, TargetRegs::LR, SP, -16);
            e.add_imm(TargetRegs::FP, SP, 0, false);
        });
        for probe_off in probes {
            self.sub_imm64(TargetRegs::IP0, SP, i64::from(probe_off));
            self.str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, 0);
        }
        if frame_below_fp > 0 {
            self.sub_imm64(SP, SP, i64::from(frame_below_fp));
        }
        let mut i = 0;
        while i + 1 < saved_gprs.len() {
            let off = gpr_save_off + (i as i32) * 8;
            self.stp_gp(saved_gprs[i], saved_gprs[i + 1], TargetRegs::FP, off);
            i += 2;
        }
        if i < saved_gprs.len() {
            let off = gpr_save_off + (i as i32) * 8;
            self.str_gp(GpMemWidth::X64, saved_gprs[i], TargetRegs::FP, off);
        }
        let mut j = 0;
        while j + 1 < saved_fprs.len() {
            let off = fpr_save_off + (j as i32) * 8;
            self.stp_d(saved_fprs[j], saved_fprs[j + 1], TargetRegs::FP, off);
            j += 2;
        }
        if j < saved_fprs.len() {
            let off = fpr_save_off + (j as i32) * 8;
            self.str_fp(FpMemWidth::D64, saved_fprs[j], TargetRegs::FP, off);
        }
    }

    /// Emit standard AAPCS64 frame epilogue matching [`Self::emit_prologue`].
    pub fn emit_epilogue(
        &mut self,
        saved_gprs: &[Reg],
        gpr_save_off: i32,
        saved_fprs: &[FpReg],
        fpr_save_off: i32,
    ) {
        let mut j = 0;
        while j + 1 < saved_fprs.len() {
            let off = fpr_save_off + (j as i32) * 8;
            self.ldp_d(saved_fprs[j], saved_fprs[j + 1], TargetRegs::FP, off);
            j += 2;
        }
        if j < saved_fprs.len() {
            let off = fpr_save_off + (j as i32) * 8;
            self.ldr_fp(FpMemWidth::D64, saved_fprs[j], TargetRegs::FP, off);
        }
        let mut i = 0;
        while i + 1 < saved_gprs.len() {
            let off = gpr_save_off + (i as i32) * 8;
            self.ldp_gp(saved_gprs[i], saved_gprs[i + 1], TargetRegs::FP, off);
            i += 2;
        }
        if i < saved_gprs.len() {
            let off = gpr_save_off + (i as i32) * 8;
            self.ldr_gp(GpMemWidth::X64, saved_gprs[i], TargetRegs::FP, off);
        }
        self.emit_raw(|e| {
            e.add_imm(SP, TargetRegs::FP, 0, false);
            let _ = e.ldp_post(TargetRegs::FP, TargetRegs::LR, SP, 16);
            e.ret_lr();
        });
    }

    // ── Parallel-Copy Cycle Resolver (§3, §5.4) ───────────────────────────

    fn copy_locs_alias(a: CopyLoc, b: CopyLoc) -> bool {
        match (a, b) {
            (CopyLoc::Gpr(r1), CopyLoc::Gpr(r2)) => r1 == r2,
            (CopyLoc::Fpr32(v1) | CopyLoc::Fpr64(v1), CopyLoc::Fpr32(v2) | CopyLoc::Fpr64(v2)) => {
                v1 == v2
            }
            (
                CopyLoc::Slot64(o1) | CopyLoc::Slot32(o1),
                CopyLoc::Slot64(o2) | CopyLoc::Slot32(o2),
            ) => {
                let s1 = if matches!(a, CopyLoc::Slot64(_)) { 8 } else { 4 };
                let s2 = if matches!(b, CopyLoc::Slot64(_)) { 8 } else { 4 };
                let (o1, o2) = (i64::from(o1), i64::from(o2));
                o1 < o2 + s2 && o2 < o1 + s1
            }
            _ => false,
        }
    }

    /// Emit an arbitrary set of simultaneous `dst <- src` moves (`Phi` edge transfers
    /// or call argument marshalling), breaking any permutation cycles with
    /// `TargetRegs::IP1` (GPR / stack) and `TargetRegs::FP_SCRATCH` (`V31`, FPR) so
    /// `IP0` remains free for large frame-offset addressing!
    pub fn emit_parallel_moves(&mut self, moves: &[ParallelMove]) {
        if moves.is_empty() || self.failed {
            return;
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum State {
            Todo,
            InProgress,
            Done,
        }

        // Drop exact self-moves upfront.
        let mut list: Vec<ParallelMove> = moves
            .iter()
            .copied()
            .filter(|m| m.src != CopySrc::Loc(m.dst))
            .collect();
        if list.is_empty() {
            return;
        }

        let n = list.len();
        let mut state = vec![State::Todo; n];

        for start in 0..n {
            if state[start] != State::Todo {
                continue;
            }
            // Iterative dependency walk so we never recurse deeply.
            let mut stack: Vec<usize> = vec![start];
            state[start] = State::InProgress;
            let mut ip1_until: Option<usize> = None;
            let mut fp_scratch_until: Option<usize> = None;
            while let Some(&cur) = stack.last() {
                let ip1_live = ip1_until.is_some();
                let fp_scratch_live = fp_scratch_until.is_some();
                // Drain every `State::Todo` reader BEFORE breaking a `State::InProgress`
                // cycle so non-cycle readers never hold `IP1`/`FP_SCRATCH` across components!
                let blocker = (0..n)
                    .find(|&other| {
                        other != cur
                            && state[other] == State::Todo
                            && matches!(list[other].src, CopySrc::Loc(s) if Self::copy_locs_alias(s, list[cur].dst))
                    })
                    .or_else(|| {
                        (0..n).find(|&other| {
                            other != cur
                                && state[other] == State::InProgress
                                && matches!(list[other].src, CopySrc::Loc(s) if Self::copy_locs_alias(s, list[cur].dst))
                        })
                    });
                match blocker {
                    Some(b) if state[b] == State::Todo => {
                        state[b] = State::InProgress;
                        stack.push(b);
                    }
                    Some(b) => {
                        // Cycle detected! `list[b]` on `stack` still needs the old value of
                        // `list[cur].dst`. Save `list[cur].dst` into scratch (`IP1` or
                        // `FP_SCRATCH`) and rewrite active `InProgress` readers on the cycle.
                        let b_pos = stack.iter().rposition(|&x| x == b).unwrap_or(0);
                        let old_loc = list[cur].dst;
                        let is_fpr_save = matches!(old_loc, CopyLoc::Fpr32(_) | CopyLoc::Fpr64(_));
                        if is_fpr_save {
                            if fp_scratch_live {
                                self.failed = true;
                                return;
                            }
                            self.emit_single_move(
                                CopyLoc::Fpr64(TargetRegs::FP_SCRATCH),
                                match old_loc {
                                    CopyLoc::Fpr32(v) => CopySrc::Loc(CopyLoc::Fpr32(v)),
                                    _ => CopySrc::Loc(old_loc),
                                },
                                ip1_live,
                                false,
                            );
                            fp_scratch_until = Some(b_pos);
                        } else {
                            if ip1_live {
                                self.failed = true;
                                return;
                            }
                            self.emit_single_move(
                                CopyLoc::Gpr(TargetRegs::IP1),
                                CopySrc::Loc(old_loc),
                                false,
                                fp_scratch_live,
                            );
                            ip1_until = Some(b_pos);
                        }
                        for (idx, item) in list.iter_mut().enumerate() {
                            if state[idx] != State::InProgress {
                                continue;
                            }
                            if let CopySrc::Loc(s) = item.src {
                                if Self::copy_locs_alias(s, old_loc) {
                                    item.src = if is_fpr_save {
                                        match s {
                                            CopyLoc::Fpr32(_) => {
                                                CopySrc::Loc(CopyLoc::Fpr32(TargetRegs::FP_SCRATCH))
                                            }
                                            _ => {
                                                CopySrc::Loc(CopyLoc::Fpr64(TargetRegs::FP_SCRATCH))
                                            }
                                        }
                                    } else {
                                        CopySrc::Loc(CopyLoc::Gpr(TargetRegs::IP1))
                                    };
                                }
                            }
                        }
                    }
                    None => {
                        // Nobody still needs `list[cur].dst` — safe to overwrite now!
                        self.emit_single_move(list[cur].dst, list[cur].src, ip1_live, fp_scratch_live);
                        state[cur] = State::Done;
                        stack.pop();
                        if ip1_until.is_some_and(|d| stack.len() <= d) {
                            ip1_until = None;
                        }
                        if fp_scratch_until.is_some_and(|d| stack.len() <= d) {
                            fp_scratch_until = None;
                        }
                    }
                }
            }
        }
    }

    fn slot_offset_needs_addr_scratch(off: i32, scale: i32) -> bool {
        let scaled_ok = off >= 0 && off % scale == 0 && off <= scale * 4095;
        !scaled_ok && !(-256..=255).contains(&off)
    }

    fn emit_store_ip0_to_slot(
        &mut self,
        is_64: bool,
        off: i32,
        ip1_live: bool,
        fp_scratch_live: bool,
    ) {
        let scale = if is_64 { 8 } else { 4 };
        let w_gp = if is_64 { GpMemWidth::X64 } else { GpMemWidth::W32U };
        if !Self::slot_offset_needs_addr_scratch(off, scale) || !ip1_live {
            self.str_gp(w_gp, TargetRegs::IP0, TargetRegs::FP, off);
        } else if !fp_scratch_live {
            if is_64 {
                self.emit_raw(|e| e.fmov_d_from_gp(TargetRegs::FP_SCRATCH, TargetRegs::IP0));
                self.str_fp(FpMemWidth::D64, TargetRegs::FP_SCRATCH, TargetRegs::FP, off);
            } else {
                self.emit_raw(|e| e.fmov_s_from_w(TargetRegs::FP_SCRATCH, TargetRegs::IP0));
                self.str_fp(FpMemWidth::S32, TargetRegs::FP_SCRATCH, TargetRegs::FP, off);
            }
        } else {
            self.failed = true;
        }
    }

    fn emit_single_move(
        &mut self,
        dst: CopyLoc,
        src: CopySrc,
        ip1_live: bool,
        fp_scratch_live: bool,
    ) {
        match (dst, src) {
            (d, CopySrc::Loc(s)) if d == s => {}
            (CopyLoc::Gpr(rd), CopySrc::Loc(CopyLoc::Gpr(rm))) => self.mov_rr(rd, rm),
            (CopyLoc::Gpr(rd), CopySrc::Loc(CopyLoc::Slot64(off))) => {
                self.ldr_gp(GpMemWidth::X64, rd, TargetRegs::FP, off);
            }
            (CopyLoc::Gpr(rd), CopySrc::Loc(CopyLoc::Slot32(off))) => {
                self.ldr_gp(GpMemWidth::W32S, rd, TargetRegs::FP, off);
            }
            (CopyLoc::Gpr(rd), CopySrc::Loc(CopyLoc::Fpr32(vn))) => {
                if self.check_gpr(rd) {
                    self.emit_raw(|e| e.fmov_w_from_s(rd, vn));
                }
            }
            (CopyLoc::Gpr(rd), CopySrc::Loc(CopyLoc::Fpr64(vn))) => {
                if self.check_gpr(rd) {
                    self.emit_raw(|e| e.fmov_gp_from_d(rd, vn));
                }
            }
            (CopyLoc::Gpr(rd), CopySrc::Const64(imm)) => self.mov_imm64(rd, imm as u64),
            (CopyLoc::Gpr(rd), CopySrc::ConstF32(bits)) => self.mov_imm64(rd, u64::from(bits)),
            (CopyLoc::Gpr(rd), CopySrc::ConstF64(bits)) => self.mov_imm64(rd, bits),

            (CopyLoc::Fpr32(vd), CopySrc::Loc(CopyLoc::Fpr32(vn) | CopyLoc::Fpr64(vn))) => {
                if vd != vn {
                    self.emit_raw(|e| e.fmov_s(vd, vn));
                }
            }
            (CopyLoc::Fpr32(vd), CopySrc::Loc(CopyLoc::Gpr(rn))) => {
                if self.check_gpr(rn) {
                    self.emit_raw(|e| e.fmov_s_from_w(vd, rn));
                }
            }
            (CopyLoc::Fpr32(vd), CopySrc::Loc(CopyLoc::Slot32(off) | CopyLoc::Slot64(off))) => {
                self.ldr_fp(FpMemWidth::S32, vd, TargetRegs::FP, off);
            }
            (CopyLoc::Fpr32(vd), CopySrc::ConstF32(bits)) => self.mov_f32_bits(vd, bits),
            (CopyLoc::Fpr32(vd), CopySrc::Const64(imm)) => self.mov_f32_bits(vd, imm as u32),
            (CopyLoc::Fpr32(vd), CopySrc::ConstF64(bits)) => self.mov_f32_bits(vd, bits as u32),

            (CopyLoc::Fpr64(vd), CopySrc::Loc(CopyLoc::Fpr64(vn) | CopyLoc::Fpr32(vn))) => {
                if vd != vn {
                    self.emit_raw(|e| e.fmov_d(vd, vn));
                }
            }
            (CopyLoc::Fpr64(vd), CopySrc::Loc(CopyLoc::Gpr(rn))) => {
                if self.check_gpr(rn) {
                    self.emit_raw(|e| e.fmov_d_from_gp(vd, rn));
                }
            }
            (CopyLoc::Fpr64(vd), CopySrc::Loc(CopyLoc::Slot64(off))) => {
                self.ldr_fp(FpMemWidth::D64, vd, TargetRegs::FP, off);
            }
            (CopyLoc::Fpr64(vd), CopySrc::Loc(CopyLoc::Slot32(off))) => {
                self.ldr_fp(FpMemWidth::S32, vd, TargetRegs::FP, off);
            }
            (CopyLoc::Fpr64(vd), CopySrc::ConstF64(bits)) => self.mov_f64_bits(vd, bits),
            (CopyLoc::Fpr64(vd), CopySrc::ConstF32(bits)) => {
                self.mov_f64_bits(vd, u64::from(bits));
            }
            (CopyLoc::Fpr64(vd), CopySrc::Const64(imm)) => self.mov_f64_bits(vd, imm as u64),

            (CopyLoc::Slot64(off), CopySrc::Loc(CopyLoc::Gpr(rn))) => {
                self.str_gp(GpMemWidth::X64, rn, TargetRegs::FP, off);
            }
            (CopyLoc::Slot32(off), CopySrc::Loc(CopyLoc::Gpr(rn))) => {
                self.str_gp(GpMemWidth::W32U, rn, TargetRegs::FP, off);
            }
            (CopyLoc::Slot64(off) | CopyLoc::Slot32(off), CopySrc::Loc(CopyLoc::Fpr32(vn))) => {
                self.str_fp(FpMemWidth::S32, vn, TargetRegs::FP, off);
            }
            (CopyLoc::Slot64(off), CopySrc::Loc(CopyLoc::Fpr64(vn))) => {
                self.str_fp(FpMemWidth::D64, vn, TargetRegs::FP, off);
            }
            (CopyLoc::Slot32(off), CopySrc::Loc(CopyLoc::Fpr64(vn))) => {
                self.str_fp(FpMemWidth::S32, vn, TargetRegs::FP, off);
            }
            (CopyLoc::Slot64(off), CopySrc::Loc(CopyLoc::Slot64(src_off))) => {
                self.ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::FP, src_off);
                self.emit_store_ip0_to_slot(true, off, ip1_live, fp_scratch_live);
            }
            (CopyLoc::Slot64(off), CopySrc::Loc(CopyLoc::Slot32(src_off))) => {
                self.ldr_gp(GpMemWidth::W32S, TargetRegs::IP0, TargetRegs::FP, src_off);
                self.emit_store_ip0_to_slot(true, off, ip1_live, fp_scratch_live);
            }
            (CopyLoc::Slot32(off), CopySrc::Loc(CopyLoc::Slot64(src_off))) => {
                self.ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::FP, src_off);
                self.emit_store_ip0_to_slot(false, off, ip1_live, fp_scratch_live);
            }
            (CopyLoc::Slot32(off), CopySrc::Loc(CopyLoc::Slot32(src_off))) => {
                self.ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::FP, src_off);
                self.emit_store_ip0_to_slot(false, off, ip1_live, fp_scratch_live);
            }
            (CopyLoc::Slot64(off), CopySrc::Const64(imm)) => {
                if imm == 0 {
                    self.str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, imm as u64);
                    self.emit_store_ip0_to_slot(true, off, ip1_live, fp_scratch_live);
                }
            }
            (CopyLoc::Slot32(off), CopySrc::Const64(imm)) => {
                if (imm as i32) == 0 {
                    self.str_gp(GpMemWidth::W32U, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, u64::from(imm as u32));
                    self.emit_store_ip0_to_slot(false, off, ip1_live, fp_scratch_live);
                }
            }
            (CopyLoc::Slot64(off), CopySrc::ConstF32(bits)) => {
                if bits == 0 {
                    self.str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, u64::from(bits));
                    self.emit_store_ip0_to_slot(true, off, ip1_live, fp_scratch_live);
                }
            }
            (CopyLoc::Slot32(off), CopySrc::ConstF32(bits)) => {
                if bits == 0 {
                    self.str_gp(GpMemWidth::W32U, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, u64::from(bits));
                    self.emit_store_ip0_to_slot(false, off, ip1_live, fp_scratch_live);
                }
            }
            (CopyLoc::Slot64(off), CopySrc::ConstF64(bits)) => {
                if bits == 0 {
                    self.str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, bits);
                    self.emit_store_ip0_to_slot(true, off, ip1_live, fp_scratch_live);
                }
            }
            (CopyLoc::Slot32(off), CopySrc::ConstF64(bits)) => {
                let b32 = bits as u32;
                if b32 == 0 {
                    self.str_gp(GpMemWidth::W32U, XZR, TargetRegs::FP, off);
                } else {
                    self.mov_imm64(TargetRegs::IP0, u64::from(b32));
                    self.emit_store_ip0_to_slot(false, off, ip1_live, fp_scratch_live);
                }
            }
        }
    }

    // ── Fixed-Point Branch Relaxation, Literal Pool & Verifier (§4.2, §4.3) ──

    /// Finalize the instruction stream:
    /// 1. Run fixed-point short-branch relaxation (`TBZ`/`TBNZ`/`CBZ`/`CBNZ`/`B.cond`
    ///    widening to inverted short branch over `B` whenever out of range);
    /// 2. Place deduplicated 8-byte literal pool at the end (8-byte aligned), or
    ///    expand `LoadLit64` inline to `mov_imm64` if the body exceeds `LDR (literal)`'s
    ///    ±1 MiB reach;
    /// 3. Encode all items and run [`verify_assembled_code`].
    #[must_use]
    pub fn finish(
        mut self,
        frame_below_fp: i32,
        oop_maps: &[crate::OopMapEntry],
    ) -> Option<A64AssembledCode> {
        if self.failed {
            if crate::x64::dbg_jitc_enabled() {
                eprintln!("[a64-masm-bail] masm.failed was set prior to finish()");
            }
            return None;
        }
        self.flush_words();

        let num_items = self.items.len();
        let num_labels = self.next_label as usize;
        let num_markers = self.next_marker as usize;

        // Track which Branch items are widened (2 words instead of 1) and whether
        // LoadLit64 items must expand inline (4 words instead of 1 + pool).
        let mut widened = vec![false; num_items];
        let mut inline_lits = false;

        let mut item_offsets = vec![0usize; num_items + 1];
        let mut label_offsets = vec![u32::MAX; num_labels];
        let mut marker_offsets = vec![u32::MAX; num_markers];

        // Fixed-point relaxation loop (monotonically widens; bounded by num_items + 4).
        let max_iters = num_items.saturating_add(4);
        let mut converged = false;
        for _ in 0..max_iters {
            label_offsets.fill(u32::MAX);
            marker_offsets.fill(u32::MAX);
            let mut off = 0usize;
            for (idx, item) in self.items.iter().enumerate() {
                item_offsets[idx] = off;
                match *item {
                    MasmItem::CodeWords(ref w) => {
                        off = off.checked_add(w.len().checked_mul(4)?)?;
                    }
                    MasmItem::BindLabel(MasmLabel(l)) => {
                        let li = l as usize;
                        if li >= num_labels || label_offsets[li] != u32::MAX {
                            // Duplicate or out-of-range label bind.
                            return None;
                        }
                        label_offsets[li] = u32::try_from(off).ok()?;
                    }
                    MasmItem::PcMarker(m) => {
                        let mi = m as usize;
                        if mi >= num_markers {
                            return None;
                        }
                        marker_offsets[mi] = u32::try_from(off).ok()?;
                    }
                    MasmItem::Branch { .. } => {
                        off = off.checked_add(if widened[idx] { 8 } else { 4 })?;
                    }
                    MasmItem::LoadLit64 { .. } => {
                        off = off.checked_add(if inline_lits { 16 } else { 4 })?;
                    }
                    MasmItem::AdrLabel { .. } | MasmItem::JumpTableEntry { .. } => {
                        off = off.checked_add(4)?;
                    }
                }
            }
            item_offsets[num_items] = off;

            let pool_base = if !inline_lits && !self.literals.is_empty() {
                (off + 7) & !7
            } else {
                off
            };

            let mut changed = false;
            for (idx, item) in self.items.iter().enumerate() {
                let pc = item_offsets[idx] as i64;
                match *item {
                    MasmItem::Branch { kind, target } => {
                        let t_off = *label_offsets.get(target.0 as usize)?;
                        if t_off == u32::MAX {
                            return None;
                        }
                        let delta = i64::from(t_off) - pc;
                        if !widened[idx] && !kind.fits_short(delta) {
                            if !kind.can_widen() {
                                // > ±128 MiB single method — refuse cleanly.
                                return None;
                            }
                            widened[idx] = true;
                            changed = true;
                        }
                    }
                    MasmItem::LoadLit64 { pool_idx, .. } if !inline_lits => {
                        let lit_off = pool_base.checked_add(pool_idx.checked_mul(8)?)? as i64;
                        let delta_words = (lit_off - pc) >> 2;
                        if !(-(1 << 18)..(1 << 18)).contains(&delta_words) {
                            inline_lits = true;
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return None;
        }

        let code_end = item_offsets[num_items];
        let pool_base = if !inline_lits && !self.literals.is_empty() {
            (code_end + 7) & !7
        } else {
            code_end
        };
        let total_cap = pool_base.checked_add(if inline_lits {
            0
        } else {
            self.literals.len().checked_mul(8)?
        })?;

        let mut em = Aarch64Emitter::with_capacity(total_cap);
        let mut data_ranges: Vec<(usize, usize)> = Vec::new();

        for (idx, item) in self.items.iter().enumerate() {
            let cur_off = em.offset();
            if cur_off != item_offsets[idx] {
                return None;
            }
            match *item {
                MasmItem::CodeWords(ref words) => {
                    for &w in words {
                        let _ = em.emit_u32_data(w);
                    }
                }
                MasmItem::BindLabel(_) | MasmItem::PcMarker(_) => {}
                MasmItem::Branch { kind, target } => {
                    let t_off = *label_offsets.get(target.0 as usize)? as usize;
                    if !widened[idx] {
                        let pos = match kind {
                            RelaxBranchKind::UncondB => em.b(0),
                            RelaxBranchKind::UncondBl => em.bl(0),
                            RelaxBranchKind::Cond(c) => em.b_cond(c, 0),
                            RelaxBranchKind::CbzX(rt) => em.cbz(rt, 0),
                            RelaxBranchKind::CbnzX(rt) => em.cbnz(rt, 0),
                            RelaxBranchKind::CbzW(rt) => em.cbz_w(rt, 0),
                            RelaxBranchKind::CbnzW(rt) => em.cbnz_w(rt, 0),
                            RelaxBranchKind::Tbz { rt, bit } => em.tbz(rt, bit, 0),
                            RelaxBranchKind::Tbnz { rt, bit } => em.tbnz(rt, bit, 0),
                        };
                        match kind {
                            RelaxBranchKind::UncondB | RelaxBranchKind::UncondBl => {
                                em.patch_branch(pos, t_off);
                            }
                            _ => em.patch_bcond(pos, t_off),
                        }
                    } else {
                        // Relaxed two-instruction form:
                        //   +0: <inverted short branch> +8
                        //   +4: B target
                        let skip_off = cur_off + 8;
                        let pos0 = match kind {
                            RelaxBranchKind::Cond(c) => em.b_cond(c.invert(), 0),
                            RelaxBranchKind::CbzX(rt) => em.cbnz(rt, 0),
                            RelaxBranchKind::CbnzX(rt) => em.cbz(rt, 0),
                            RelaxBranchKind::CbzW(rt) => em.cbnz_w(rt, 0),
                            RelaxBranchKind::CbnzW(rt) => em.cbz_w(rt, 0),
                            RelaxBranchKind::Tbz { rt, bit } => em.tbnz(rt, bit, 0),
                            RelaxBranchKind::Tbnz { rt, bit } => em.tbz(rt, bit, 0),
                            RelaxBranchKind::UncondB | RelaxBranchKind::UncondBl => return None,
                        };
                        em.patch_bcond(pos0, skip_off);
                        let pos1 = em.b(0);
                        em.patch_branch(pos1, t_off);
                    }
                }
                MasmItem::LoadLit64 { rd, pool_idx } => {
                    if inline_lits {
                        let val = *self.literals.get(pool_idx)?;
                        let before = em.offset();
                        em.mov_imm64(rd, val);
                        while em.offset() - before < 16 {
                            em.nop();
                        }
                    } else {
                        let lit_off = pool_base + pool_idx * 8;
                        let pos = em.ldr_literal_x(rd);
                        em.patch_ldr_literal(pos, lit_off);
                    }
                }
                MasmItem::AdrLabel { rd, target } => {
                    let t_off = *label_offsets.get(target.0 as usize)? as usize;
                    let pos = em.adr(rd, 0);
                    em.patch_adr(pos, t_off);
                }
                MasmItem::JumpTableEntry { base, target } => {
                    let b_off = *label_offsets.get(base.0 as usize)? as i64;
                    let t_off = *label_offsets.get(target.0 as usize)? as i64;
                    let delta = i32::try_from(t_off - b_off).ok()?;
                    let start = em.offset();
                    let _ = em.emit_u32_data(delta as u32);
                    let end = em.offset();
                    if let Some(last) = data_ranges.last_mut().filter(|r| r.1 == start) {
                        last.1 = end;
                    } else {
                        data_ranges.push((start, end));
                    }
                }
            }
        }

        if !inline_lits && !self.literals.is_empty() {
            if em.offset() < pool_base {
                // 4-byte alignment pad between last `RET`/stub and 8-byte literal pool.
                em.nop();
            }
            if em.offset() != pool_base {
                return None;
            }
            let start = em.offset();
            for &val in &self.literals {
                let _ = em.emit_u64_data(val);
            }
            data_ranges.push((start, em.offset()));
        }

        if em.overflowed() {
            return None;
        }

        let assembled = A64AssembledCode {
            bytes: em.into_code(),
            label_offsets,
            marker_offsets,
            data_ranges,
        };

        if !verify_assembled_code(&assembled, frame_below_fp, oop_maps) {
            return None;
        }
        Some(assembled)
    }
}

// ── Post-Emit Machine Verifier (§4.3) ─────────────────────────────────────────

/// Page size the stack bang probes at (4 KiB across Linux, macOS, and Windows ARM64).
pub const STACK_BANG_PAGE_BYTES: i32 = 4096;

/// Maximum stack-bang probes per compiled method (2 MiB frame ceiling).
pub const MAX_STACK_BANG_PROBES: usize = 512;

/// Compute the SP-relative probe offsets before moving `SP` down by `frame_below` bytes,
/// shared by both Tier 1 (`aarch64_backend`) and Tier 2 (`a64_ir_lower`) (§6.1).
#[must_use]
pub fn stack_bang_probe_offsets(frame_below: i32) -> Option<Vec<i32>> {
    if frame_below < 0 {
        return None;
    }
    let mut offsets = Vec::new();
    let mut off = STACK_BANG_PAGE_BYTES;
    while off <= frame_below {
        if offsets.len() >= MAX_STACK_BANG_PROBES {
            return None;
        }
        offsets.push(off);
        off = off.checked_add(STACK_BANG_PAGE_BYTES)?;
    }
    if frame_below >= STACK_BANG_PAGE_BYTES && frame_below % STACK_BANG_PAGE_BYTES != 0 {
        if offsets.len() >= MAX_STACK_BANG_PROBES {
            return None;
        }
        offsets.push(frame_below);
    }
    Some(offsets)
}

/// Check whether `offset` lies inside a non-instruction data range (jump table or
/// literal pool).
#[inline]
fn is_in_data_range(offset: usize, ranges: &[(usize, usize)]) -> bool {
    ranges.iter().any(|&(lo, hi)| offset >= lo && offset < hi)
}

/// Inspect a single 32-bit AArch64 instruction word for forbidden encodings (§4.3):
/// - `BRK` (`0xD420_0000..=0xD43F_FFFF`) and `UDF` (`0x0000_0000..=0x0000_FFFF`) are
///   forbidden in published code (§4.2).
/// - `X18` (`18`) is forbidden in every GP register field (`Rd`, `Rn`, `Rm`, `Ra`, `Rs`).
#[must_use]
pub fn instruction_word_violates_invariants(word: u32) -> bool {
    // 1. Forbidden trap instructions: UDF (#imm16) or BRK (#imm16).
    if (word & 0xFFFF_0000) == 0x0000_0000 || (word & 0xFFE0_001F) == 0xD420_0000 {
        return true;
    }

    // 2. Unconditional / conditional / literal immediate branches have 19-bit or
    //    26-bit displacements spanning bits [23:5] or [25:0] (no GP register fields,
    //    or only Rt in bits [4:0] for CBZ/CBNZ/TBZ/TBNZ/LDR-literal).
    let op_hi6 = word >> 26;
    if op_hi6 == 0b000101 || op_hi6 == 0b100101 {
        // B / BL imm26: no register fields at all.
        return false;
    }
    if (word & 0xFF00_0010) == 0x5400_0000 {
        // B.cond: bits [4:0] are condition code (0..15, never 18 anyway), [23:5] imm19.
        return false;
    }
    if (word & 0x7E00_0000) == 0x3400_0000 || (word & 0x7E00_0000) == 0x3600_0000 {
        // CBZ / CBNZ / TBZ / TBNZ: only Rt in [4:0] is a GP register!
        return (word & 0x1F) == 18;
    }
    if (word & 0x3B00_0000) == 0x1800_0000 {
        // LDR (literal): Rt in [4:0] (GP when bit 26 == 0, SIMD when bit 26 == 1).
        let is_simd = ((word >> 26) & 1) != 0;
        return !is_simd && (word & 0x1F) == 18;
    }
    if (word & 0x1F00_0000) == 0x1000_0000 {
        // ADR / ADRP: Rd in [4:0] is GP; [23:5] is immhi.
        return (word & 0x1F) == 18;
    }
    if (word & 0x7F80_0000) == 0x5280_0000 || (word & 0x7F80_0000) == 0x7280_0000 {
        // MOVZ / MOVN / MOVK: Rd in [4:0], imm16 in [20:5].
        return (word & 0x1F) == 18;
    }
    if (word & 0xFFF0_0000) == 0xD530_0000 || (word & 0xFFF0_0000) == 0xD510_0000 {
        // MRS / MSR (register): Rt in [4:0] is GP.
        return (word & 0x1F) == 18;
    }
    if (word & 0xFFC0_0000) == 0xD500_0000 {
        // System instructions (NOP, DMB, DSB, ISB): no GP registers.
        return false;
    }
    if (word & 0xFE00_0000) == 0xD600_0000 {
        // Unconditional branch (register) BR / BLR / RET: Rn in [9:5].
        return ((word >> 5) & 0x1F) == 18;
    }

    // Check SIMD / FP encodings so `V18` / `D18` / `Q18` is NOT confused with GP `X18`!
    // Data Processing — SIMD & FP has op0 in [28:25] matching `x111` (`(word >> 25) & 0x7 == 0x7`).
    if ((word >> 25) & 0x7) == 0x7 {
        // Only FP <-> GP conversion/move (`SCVTF`, `FCVTZS`, `FMOV` GP<->FP, `DUP`/`INS`/`UMOV`)
        // have a GP register in Rd [4:0] or Rn [9:5].
        if (word & 0x5F20_0000) == 0x1E20_0000 {
            let opcode = (word >> 16) & 0x1F;
            // Scalar FP <-> GP transfers have top bits of opcode `00xxx` or `01xxx` with bit 21=0
            // and bits [15:10] == 0b000000! Pure FP-to-FP ops have bits [15:10] != 0!
            if ((word >> 10) & 0x3F) == 0 {
                let rd_is_gp = matches!(opcode, 0b00000 | 0b00110 | 0b11000);
                let rn_is_gp = matches!(opcode, 0b00010 | 0b00111);
                if rd_is_gp && (word & 0x1F) == 18 {
                    return true;
                }
                if rn_is_gp && ((word >> 5) & 0x1F) == 18 {
                    return true;
                }
            }
            return false;
        }
        // AdvSIMD `DUP Vd.<T>, Rn` (`0x0E00_0C00` mask) has GP `Rn` in [9:5];
        // AdvSIMD `UMOV Rd, Vn.<T>[idx]` (`0x0E00_3C00` mask) has GP `Rd` in [4:0].
        if (word & 0xBF00_FC00) == 0x0E00_0C00 {
            return ((word >> 5) & 0x1F) == 18;
        }
        if (word & 0xBF00_FC00) == 0x0E00_3C00 {
            return (word & 0x1F) == 18;
        }
        return false;
    }

    // Loads and stores (`op0` bit 27 == 1, bit 25 == 0):
    if ((word >> 25) & 0b101) == 0b100 {
        let is_simd = ((word >> 26) & 1) != 0;
        let rn = (word >> 5) & 0x1F;
        if rn == 18 {
            return true;
        }
        let rt = word & 0x1F;
        if !is_simd && rt == 18 {
            return true;
        }
        // Load/store pair (`op0` bits [29:27] == `101`): Rt2 in [14:10].
        if ((word >> 27) & 0b111) == 0b101 && !is_simd && ((word >> 10) & 0x1F) == 18 {
            return true;
        }
        // Load/store exclusive / CAS (`0b001000` in [29:24]): Rs in [20:16].
        if ((word >> 24) & 0x3F) == 0b001000 {
            if ((word >> 16) & 0x1F) == 18 {
                return true;
            }
        }
        // LSE atomic memory ops (`0b111000` in [29:24], bit 21 == 1, [11:10] == 00): Rs in [20:16].
        if ((word >> 24) & 0x3F) == 0b111000
            && ((word >> 21) & 1) == 1
            && ((word >> 10) & 0b11) == 0b00
            && ((word >> 16) & 0x1F) == 18
        {
            return true;
        }
        // Register-offset load/store (`[29:27]=111, [24]=0, [21]=1, [11:10]=10`): Rm in [20:16].
        if ((word >> 27) & 0b111) == 0b111
            && ((word >> 24) & 1) == 0
            && ((word >> 21) & 1) == 1
            && ((word >> 10) & 0b11) == 0b10
            && ((word >> 16) & 0x1F) == 18
        {
            return true;
        }
        return false;
    }

    // Data processing — immediate (`[28:26] == 100`): Rd in [4:0], Rn in [9:5].
    if ((word >> 26) & 0b111) == 0b100 {
        return (word & 0x1F) == 18 || ((word >> 5) & 0x1F) == 18;
    }

    // Data processing — register (`[27:25] == 101`): Rd in [4:0], Rn in [9:5], Rm in [20:16],
    // plus Ra in [14:10] for 3-source (`[28:24] == 11011`).
    if ((word >> 25) & 0b111) == 0b101 {
        if (word & 0x1F) == 18 || ((word >> 5) & 0x1F) == 18 || ((word >> 16) & 0x1F) == 18 {
            return true;
        }
        if ((word >> 24) & 0x1F) == 0b11011 && ((word >> 10) & 0x1F) == 18 {
            return true;
        }
    }

    false
}

/// Verify assembled code and safepoint metadata invariants (§4.3).
#[must_use]
pub fn verify_assembled_code(
    assembled: &A64AssembledCode,
    frame_below_fp: i32,
    oop_maps: &[crate::OopMapEntry],
) -> bool {
    let bytes = &assembled.bytes;
    if bytes.is_empty() || bytes.len() & 3 != 0 {
        return false;
    }
    if frame_below_fp < 0 || frame_below_fp & 15 != 0 {
        return false;
    }

    // Verify every instruction word outside literal/jump-table data ranges.
    let mut off = 0usize;
    while off + 4 <= bytes.len() {
        if !is_in_data_range(off, &assembled.data_ranges) {
            let word = u32::from_le_bytes([
                bytes[off],
                bytes[off + 1],
                bytes[off + 2],
                bytes[off + 3],
            ]);
            if instruction_word_violates_invariants(word) {
                return false;
            }
        }
        off += 4;
    }

    // Verify every safepoint oop-map entry has an aligned PC inside code bounds and
    // positive 8-byte-aligned frame offsets inside `[8..=frame_below_fp]`.
    for map in oop_maps {
        let pc = map.native_pc_offset as usize;
        if pc > bytes.len() || pc & 3 != 0 {
            return false;
        }
        for &slot_off in &map.frame_slot_offsets {
            let so = i32::from(slot_off);
            if so <= 0 || so & 7 != 0 || so > frame_below_fp {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests;
