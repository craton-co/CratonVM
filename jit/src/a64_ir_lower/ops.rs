// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! IR instruction selection & lowering for `a64_ir_lower` via [`A64Masm`].
//!
//! Covers the complete [`crate::ir::Op`] vocabulary with:
//! - Canonical `SXTW` 64-bit representation for all `IrType::Int` values (§6.2).
//! - Immediate folding for 12-bit arithmetic (`ADD`/`SUB`/`CMP`), logical
//!   bitmask immediates (`AND`/`ORR`/`EOR`), shifts, and Hacker's Delight magic-
//!   multiplier signed division/modulo strength-reduction (`SMULH`).
//! - Fused comparison + conditional branch (`CBZ`/`CBNZ`, `TBZ`/`TBNZ`, `CMP`+`B.cond`,
//!   `FCMP`+`B.cond`).
//! - Guarded inline compact & legacy field access (`LDAR`/`STLR` for `volatile`, §7),
//!   G1/Generational inline write-barrier fast gates, inline TLAB bump allocation
//!   with `DMB ISHST` store-store fence before cursor commit/escape (§7),
//!   direct `BL` self-recursion, `direct_calls`, and `LDAR` data-cell MIC/PIC (§4.1).

use cratonvm_jit_aarch64::{encode_logical_imm, Cond, Extend, FpReg, NeonArr, Reg, SP, XZR};
use cratonvm_types::{
    narrow_oops_enabled, ARRAY_DATA_OFFSET, ARRAY_LENGTH_OFFSET, FIELD_CELL_PAYLOAD32_OFFSET,
    FIELD_CELL_PAYLOAD64_OFFSET, FIELD_CELL_TAG_OBJECT, FIELD_CELL_TAG_OFFSET,
    GC_FLAGS_BYTE_OFFSET, GC_FLAG_COMPACT, GC_FLAG_HEADER, HEADER_SIZE, IDENTITY_HASH_OFFSET,
    MARK_WORD_OFFSET, NUM_SLOTS_OFFSET, SLOT_SIZE,
};

use crate::a64_masm::{
    CopyLoc, CopySrc, FpMemWidth, GpMemWidth, MasmLabel, OrderedWidth, ParallelMove, TargetRegs,
};
use crate::deopt::{DeoptAction, DeoptReason, ResumeSemantics};
use crate::ir::{CmpOp, IrType, MemKind, NodeId, Op, ScalarOp, UnboxOp, NO_NODE};
use crate::JitInvokeInfo;

use super::regalloc::{
    FP_SCRATCH0, FP_SCRATCH1, PhysLoc, SCRATCH0, SCRATCH1, SCRATCH2, THREAD_REG,
};
use super::A64Lowerer;

/// Maximum inline array TLAB allocation bytes (matches x86-64 IR tier: 32 KiB).
const INLINE_ARRAY_TLAB_MAX_BYTES: usize = 32 * 1024;

/// Hacker's Delight Ch. 10 signed 64-bit magic multiplier `(M, s)` for exact
/// signed division `q = n / d` (`|d| >= 2`, not a power of two).
pub(super) fn magic_sdiv64(d: i64) -> Option<(i64, u8)> {
    if d == 0 || d == 1 || d == -1 || d == i64::MIN {
        return None;
    }
    let ad = d.unsigned_abs() as u128;
    if ad.is_power_of_two() {
        return None;
    }
    let two63: u128 = 1u128 << 63;
    let t: u128 = two63 + ((d as u64) >> 63) as u128;
    let anc: u128 = t - 1 - (t % ad);
    let mut p: u32 = 63;
    let mut q1: u128 = two63 / anc;
    let mut r1: u128 = two63 - q1 * anc;
    let mut q2: u128 = two63 / ad;
    let mut r2: u128 = two63 - q2 * ad;
    loop {
        p += 1;
        q1 *= 2;
        r1 *= 2;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 *= 2;
        r2 *= 2;
        if r2 >= ad {
            q2 += 1;
            r2 -= ad;
        }
        let delta = ad - r2;
        if q1 > delta || (q1 == delta && r1 != 0) {
            break;
        }
        if p >= 127 {
            return None;
        }
    }
    let mut mag = (q2 + 1) as i64;
    if d < 0 {
        mag = mag.wrapping_neg();
    }
    let shift = (p - 64) as u8;
    Some((mag, shift))
}

/// Hacker's Delight Ch. 10 signed 32-bit magic multiplier `(M, s)` for exact
/// signed division `q = (n * M) >> (32 + s)` (`|d| >= 2`, not a power of two).
pub(super) fn magic_sdiv32(d: i32) -> Option<(i32, u8)> {
    if d == 0 || d == 1 || d == -1 || d == i32::MIN {
        return None;
    }
    let ad = d.unsigned_abs() as u64;
    if ad.is_power_of_two() {
        return None;
    }
    let two31: u64 = 1u64 << 31;
    let t: u64 = two31 + ((d as u32) >> 31) as u64;
    let anc: u64 = t - 1 - (t % ad);
    let mut p: u32 = 31;
    let mut q1: u64 = two31 / anc;
    let mut r1: u64 = two31 - q1 * anc;
    let mut q2: u64 = two31 / ad;
    let mut r2: u64 = two31 - q2 * ad;
    loop {
        p += 1;
        q1 *= 2;
        r1 *= 2;
        if r1 >= anc {
            q1 += 1;
            r1 -= anc;
        }
        q2 *= 2;
        r2 *= 2;
        if r2 >= ad {
            q2 += 1;
            r2 -= ad;
        }
        let delta = ad - r2;
        if q1 > delta || (q1 == delta && r1 != 0) {
            break;
        }
        if p >= 63 {
            return None;
        }
    }
    let mut mag = (q2 + 1) as i32;
    if d < 0 {
        mag = mag.wrapping_neg();
    }
    let shift = (p - 32) as u8;
    Some((mag, shift))
}

#[inline]
pub(super) fn cmp_op_to_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Eq => Cond::EQ,
        CmpOp::Ne => Cond::NE,
        CmpOp::Lt => Cond::LT,
        CmpOp::Le => Cond::LE,
        CmpOp::Gt => Cond::GT,
        CmpOp::Ge => Cond::GE,
    }
}

impl<'a> A64Lowerer<'a> {
    /// Set the flags so `EQ` means `arr` is exactly the one-dimensional
    /// primitive array `desc` (`"[Z"`, `"[B"`, ...).
    ///
    /// Compares the header's kind/element tag byte (`KIND_TAGS_BYTE_OFFSET`),
    /// the byte the baseline backend's `bastore` mask reads. The element type
    /// lives in bits 18..21 of the mark word, so the low 16 bits (lock state
    /// and hash) say nothing about it: comparing those made every unlocked,
    /// unhashed `byte[]` look like a `boolean[]` and masked its stores `& 1`.
    pub(super) fn cmp_prim_array_tag(&mut self, arr: Reg, desc: &str, tmp_a: Reg, tmp_b: Reg) {
        // Every primitive descriptor has a tag byte; 0 would only ever compare unequal.
        let tag = cratonvm_types::primitive_array_kind_tags_byte(desc).unwrap_or(0);
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            tmp_a,
            arr,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.mov_imm32(tmp_b, i32::from(tag));
        self.masm.cmp_rr(tmp_a, tmp_b, true);
    }

    /// Branch to `miss` unless `obj` (non-null) is a plain object, not an
    /// array: x64's `TEST byte [obj+KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK`.
    /// Its header class word is only a class id when the kind tag is zero.
    pub(super) fn branch_unless_plain_object(&mut self, obj: Reg, tmp: Reg, miss: MasmLabel) {
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            tmp,
            obj,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.tst_imm_w(tmp, u32::from(cratonvm_types::KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, miss);
    }

    #[inline]
    pub(super) fn const_i64(&self, nid: NodeId) -> Option<i64> {
        match self.graph.nodes.get(nid as usize)?.op {
            Op::Const(v) => Some(v),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn load_value_into_gpr(&mut self, nid: NodeId, dst: Reg) {
        let idx = nid as usize;
        let Some(node) = self.graph.nodes.get(idx) else {
            self.failed = true;
            return;
        };
        match node.op {
            Op::Const(imm) => {
                if node.ty == IrType::Int {
                    self.masm.mov_imm32(dst, imm as i32);
                } else {
                    self.masm.mov_imm64(dst, imm as u64);
                }
                return;
            }
            Op::ConstF(bits) => {
                if node.ty == IrType::Float {
                    self.masm.mov_imm64(dst, u64::from(bits as u32));
                } else {
                    self.masm.mov_imm64(dst, bits);
                }
                return;
            }
            _ => {}
        }
        match self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Gpr(r) => {
                if r != dst {
                    self.masm.mov_rr(dst, r);
                }
            }
            PhysLoc::Spill(off) => {
                let w = if node.ty == IrType::Int {
                    GpMemWidth::W32S
                } else {
                    GpMemWidth::X64
                };
                self.masm.ldr_gp(w, dst, TargetRegs::FP, -off);
            }
            PhysLoc::Fpr(vr) => {
                if node.ty == IrType::Float {
                    self.masm.emit_raw(|e| e.fmov_w_from_s(dst, vr));
                } else {
                    self.masm.emit_raw(|e| e.fmov_gp_from_d(dst, vr));
                }
            }
            PhysLoc::None => {
                self.failed = true;
            }
        }
    }

    #[inline]
    pub(super) fn gpr_for_read(&mut self, nid: NodeId, scratch: Reg) -> Reg {
        let idx = nid as usize;
        if let Some(PhysLoc::Gpr(r)) = self.alloc.loc_of.get(idx).copied() {
            return r;
        }
        self.load_value_into_gpr(nid, scratch);
        scratch
    }

    #[inline]
    pub(super) fn gpr_for_write(&self, nid: NodeId, scratch: Reg) -> (Reg, bool) {
        match self.alloc.loc_of.get(nid as usize).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Gpr(r) => (r, false),
            PhysLoc::Spill(_) => (scratch, true),
            _ => (scratch, false),
        }
    }

    #[inline]
    pub(super) fn finish_gpr_write(&mut self, nid: NodeId, reg: Reg) {
        let idx = nid as usize;
        if let Some(node) = self.graph.nodes.get(idx) {
            if node.ty == IrType::Int {
                self.masm.sxtw(reg, reg);
            }
        }
        match self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Gpr(r) => {
                if r != reg {
                    self.masm.mov_rr(r, reg);
                }
            }
            PhysLoc::Spill(off) => {
                self.masm.str_gp(GpMemWidth::X64, reg, TargetRegs::FP, -off);
            }
            PhysLoc::None => {}
            PhysLoc::Fpr(_) => {
                self.failed = true;
            }
        }
    }

    #[inline]
    pub(super) fn store_gpr_into_value(&mut self, src: Reg, nid: NodeId) {
        self.finish_gpr_write(nid, src);
    }

    #[inline]
    pub(super) fn load_value_into_fpr(&mut self, nid: NodeId, dst: FpReg) {
        let idx = nid as usize;
        let Some(node) = self.graph.nodes.get(idx) else {
            self.failed = true;
            return;
        };
        if let Op::ConstF(bits) = node.op {
            if node.ty == IrType::Float {
                self.masm.mov_f32_bits(dst, bits as u32);
            } else {
                self.masm.mov_f64_bits(dst, bits);
            }
            return;
        }
        match self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Fpr(vr) => {
                if vr != dst {
                    if node.ty == IrType::Float {
                        self.masm.emit_raw(|e| e.fmov_s(dst, vr));
                    } else {
                        self.masm.emit_raw(|e| e.fmov_d(dst, vr));
                    }
                }
            }
            PhysLoc::Spill(off) => {
                let w = if node.ty == IrType::Float {
                    FpMemWidth::S32
                } else {
                    FpMemWidth::D64
                };
                self.masm.ldr_fp(w, dst, TargetRegs::FP, -off);
            }
            PhysLoc::Gpr(r) => {
                if node.ty == IrType::Float {
                    self.masm.emit_raw(|e| e.fmov_s_from_w(dst, r));
                } else {
                    self.masm.emit_raw(|e| e.fmov_d_from_gp(dst, r));
                }
            }
            PhysLoc::None => {
                self.failed = true;
            }
        }
    }

    #[inline]
    pub(super) fn fpr_for_read(&mut self, nid: NodeId, scratch: FpReg) -> FpReg {
        if let Some(PhysLoc::Fpr(vr)) = self.alloc.loc_of.get(nid as usize).copied() {
            return vr;
        }
        self.load_value_into_fpr(nid, scratch);
        scratch
    }

    #[inline]
    pub(super) fn fpr_for_write(&self, nid: NodeId, scratch: FpReg) -> FpReg {
        match self.alloc.loc_of.get(nid as usize).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Fpr(vr) => vr,
            _ => scratch,
        }
    }

    #[inline]
    pub(super) fn finish_fpr_write(&mut self, nid: NodeId, vr: FpReg) {
        let idx = nid as usize;
        let is_f32 = self
            .graph
            .nodes
            .get(idx)
            .is_some_and(|n| n.ty == IrType::Float);
        match self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Fpr(dst) => {
                if dst != vr {
                    if is_f32 {
                        self.masm.emit_raw(|e| e.fmov_s(dst, vr));
                    } else {
                        self.masm.emit_raw(|e| e.fmov_d(dst, vr));
                    }
                }
            }
            PhysLoc::Spill(off) => {
                if is_f32 {
                    self.masm.str_fp(FpMemWidth::S32, vr, TargetRegs::FP, -off);
                } else {
                    self.masm.str_fp(FpMemWidth::D64, vr, TargetRegs::FP, -off);
                }
            }
            PhysLoc::None => {}
            PhysLoc::Gpr(_) => {
                self.failed = true;
            }
        }
    }

    /// Lower a single scheduled non-terminator IR node `nid`.
    pub(super) fn lower_node(&mut self, nid: NodeId) {
        if self.failed {
            return;
        }
        let idx = nid as usize;
        let Some(node) = self.graph.nodes.get(idx) else {
            self.failed = true;
            return;
        };
        let ty = node.ty;
        let op = node.op.clone();
        let inputs = node.inputs.clone();
        let node_pc = node.bytecode_pc;
        let is_volatile = node.is_volatile_access();

        // Elided fused comparisons produce no standalone value.
        if self.fused_cmps.contains(&nid) {
            return;
        }

        match op {
            Op::Dead
            | Op::Start
            | Op::Merge
            | Op::Region
            | Op::Proj(_)
            | Op::Phi
            | Op::Param(_)
            | Op::Const(_)
            | Op::ConstF(_)
            | Op::KeepAlive
            | Op::OsrMemory => {}

            Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. } | Op::CallThrew { .. } => {
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm32(dst, 0);
                self.finish_gpr_write(nid, dst);
            }

            Op::OsrLocal(local_idx) => {
                if self.alloc.osr_scratch_slot_off <= 0 {
                    self.failed = true;
                    return;
                }
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH2,
                    TargetRegs::FP,
                    -self.alloc.osr_scratch_slot_off,
                );
                let byte_off = i32::from(local_idx) * 8;
                match ty {
                    IrType::Float => {
                        let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                        self.masm.ldr_fp(FpMemWidth::S32, vd, SCRATCH2, byte_off);
                        self.finish_fpr_write(nid, vd);
                    }
                    IrType::Double => {
                        let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                        self.masm.ldr_fp(FpMemWidth::D64, vd, SCRATCH2, byte_off);
                        self.finish_fpr_write(nid, vd);
                    }
                    IrType::Int => {
                        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                        self.masm.ldr_gp(GpMemWidth::W32S, dst, SCRATCH2, byte_off);
                        self.finish_gpr_write(nid, dst);
                    }
                    _ => {
                        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                        self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH2, byte_off);
                        self.finish_gpr_write(nid, dst);
                    }
                }
            }

            Op::CaughtException => {
                // Armed catch-entry arms were refused up front in `lower_aarch64_with_cpu`;
                // any remaining `CaughtException` sits on an unarmed `CallThrew`/`ImplicitThrow`
                // dead arm (`0`).
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm32(dst, 0);
                self.finish_gpr_write(nid, dst);
            }

            // ── Arithmetic ────────────────────────────────────────────────
            Op::Add | Op::Sub => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                if matches!(ty, IrType::Float | IrType::Double) {
                    let va = self.fpr_for_read(a, FP_SCRATCH0);
                    let vb = self.fpr_for_read(b, FP_SCRATCH1);
                    let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                    let is_add = matches!(op, Op::Add);
                    let is_f32 = ty == IrType::Float;
                    self.masm.emit_raw(|e| match (is_add, is_f32) {
                        (true, true) => e.fadd_s(vd, va, vb),
                        (true, false) => e.fadd_d(vd, va, vb),
                        (false, true) => e.fsub_s(vd, va, vb),
                        (false, false) => e.fsub_d(vd, va, vb),
                    });
                    self.finish_fpr_write(nid, vd);
                } else {
                    let is_32 = ty == IrType::Int;
                    let is_add = matches!(op, Op::Add);
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                    // Try immediate RHS (or LHS for commutative Add).
                    if let Some(imm) = self.const_i64(b) {
                        let ra = self.gpr_for_read(a, SCRATCH0);
                        if is_32 {
                            let c = imm as i32 as i64;
                            if is_add {
                                self.masm.add_imm32_sxt(dst, ra, c as i32);
                            } else {
                                self.masm.add_imm32_sxt(dst, ra, (c as i32).wrapping_neg());
                            }
                        } else if is_add {
                            self.masm.add_imm64(dst, ra, imm);
                        } else {
                            self.masm.sub_imm64(dst, ra, imm);
                        }
                    } else if is_add && self.const_i64(a).is_some() {
                        let imm = self.const_i64(a).unwrap_or(0);
                        let rb = self.gpr_for_read(b, SCRATCH0);
                        if is_32 {
                            self.masm.add_imm32_sxt(dst, rb, imm as i32);
                        } else {
                            self.masm.add_imm64(dst, rb, imm);
                        }
                    } else {
                        let ra = self.gpr_for_read(a, SCRATCH0);
                        let rb = self.gpr_for_read(b, SCRATCH1);
                        self.masm.emit_raw(|e| match (is_add, is_32) {
                            (true, true) => e.add_w(dst, ra, rb),
                            (true, false) => e.add(dst, ra, rb),
                            (false, true) => e.sub_w(dst, ra, rb),
                            (false, false) => e.sub(dst, ra, rb),
                        });
                    }
                    self.finish_gpr_write(nid, dst);
                }
            }

            Op::Mul => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                if matches!(ty, IrType::Float | IrType::Double) {
                    let va = self.fpr_for_read(a, FP_SCRATCH0);
                    let vb = self.fpr_for_read(b, FP_SCRATCH1);
                    let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                    if ty == IrType::Float {
                        self.masm.emit_raw(|e| e.fmul_s(vd, va, vb));
                    } else {
                        self.masm.emit_raw(|e| e.fmul_d(vd, va, vb));
                    }
                    self.finish_fpr_write(nid, vd);
                } else {
                    let is_32 = ty == IrType::Int;
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                    // Strength-reduce multiply by power-of-2 or 3/5/9 (`ADD Rd, Rn, Rn, LSL #k`)!
                    let const_pair = self
                        .const_i64(b)
                        .map(|c| (a, c))
                        .or_else(|| self.const_i64(a).map(|c| (b, c)));
                    if let Some((var_id, c)) = const_pair {
                        let c_val = if is_32 { i64::from(c as i32) } else { c };
                        if c_val == 0 {
                            self.masm.mov_imm32(dst, 0);
                            self.finish_gpr_write(nid, dst);
                            return;
                        } else if c_val == 1 {
                            let rv = self.gpr_for_read(var_id, SCRATCH0);
                            self.masm.mov_rr(dst, rv);
                            self.finish_gpr_write(nid, dst);
                            return;
                        } else if c_val > 1 && (c_val as u64).is_power_of_two() {
                            let sh = (c_val as u64).trailing_zeros() as u8;
                            if sh < if is_32 { 32 } else { 64 } {
                                let rv = self.gpr_for_read(var_id, SCRATCH0);
                                self.masm.emit_raw(|e| {
                                    if is_32 {
                                        e.lsl_imm_w(dst, rv, sh);
                                    } else {
                                        e.lsl_imm(dst, rv, sh);
                                    }
                                });
                                self.finish_gpr_write(nid, dst);
                                return;
                            }
                        } else if matches!(c_val, 3 | 5 | 9) {
                            let sh: u8 = match c_val {
                                3 => 1,
                                5 => 2,
                                _ => 3,
                            };
                            let rv = self.gpr_for_read(var_id, SCRATCH0);
                            self.masm.emit_raw(|e| {
                                if is_32 {
                                    e.add_lsl_w(dst, rv, rv, sh);
                                } else {
                                    e.add_lsl(dst, rv, rv, sh);
                                }
                            });
                            self.finish_gpr_write(nid, dst);
                            return;
                        }
                    }
                    let ra = self.gpr_for_read(a, SCRATCH0);
                    let rb = self.gpr_for_read(b, SCRATCH1);
                    self.masm.emit_raw(|e| {
                        if is_32 {
                            e.mul_w(dst, ra, rb);
                        } else {
                            e.mul(dst, ra, rb);
                        }
                    });
                    self.finish_gpr_write(nid, dst);
                }
            }

            Op::Div | Op::Rem => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_rem = matches!(op, Op::Rem);
                if matches!(ty, IrType::Float | IrType::Double) {
                    if !is_rem {
                        let va = self.fpr_for_read(a, FP_SCRATCH0);
                        let vb = self.fpr_for_read(b, FP_SCRATCH1);
                        let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                        if ty == IrType::Float {
                            self.masm.emit_raw(|e| e.fdiv_s(vd, va, vb));
                        } else {
                            self.masm.emit_raw(|e| e.fdiv_d(vd, va, vb));
                        }
                        self.finish_fpr_write(nid, vd);
                    } else {
                        // `frem` / `drem` calls `helpers.jit_frem` / `helpers.jit_drem`
                        // (`extern "C" fn(f32, f32) -> f32` in D0, D1 -> D0).
                        let fn_addr = if ty == IrType::Float {
                            self.helpers.jit_frem
                        } else {
                            self.helpers.jit_drem
                        };
                        if fn_addr == 0 {
                            self.failed = true;
                            return;
                        }
                        let is_f32 = ty == IrType::Float;
                        let moves = [
                            ParallelMove {
                                dst: if is_f32 {
                                    CopyLoc::Fpr32(FpReg::D0)
                                } else {
                                    CopyLoc::Fpr64(FpReg::D0)
                                },
                                src: self.value_copy_src(a),
                            },
                            ParallelMove {
                                dst: if is_f32 {
                                    CopyLoc::Fpr32(FpReg::D1)
                                } else {
                                    CopyLoc::Fpr64(FpReg::D1)
                                },
                                src: self.value_copy_src(b),
                            },
                        ];
                        self.masm.emit_parallel_moves(&moves);
                        self.emit_unconditional_call_with_oop_map(nid, fn_addr, false);
                        self.finish_fpr_write(nid, FpReg::D0);
                    }
                    return;
                }

                // Integer / Long Div & Rem!
                let is_32 = ty == IrType::Int;
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);

                // Constant non-zero divisor fast paths (power-of-2 & Hacker's Delight magic multiply)!
                if let Some(raw_d) = self.const_i64(b) {
                    let d = if is_32 { i64::from(raw_d as i32) } else { raw_d };
                    if d != 0 && self.try_emit_const_int_div_rem(nid, a, d, is_32, is_rem, dst) {
                        self.finish_gpr_write(nid, dst);
                        return;
                    }
                }

                // General runtime divisor: guard `b == 0` ONLY when no live `Op::Guard`
                // anchors `node_pc` (`self.guard_bcis`), no guard token edge (`inputs[2]`)
                // is present, and `!int_division_cannot_trap` (mirrors x86-64 `ir_lower`:
                // `IrBuilder` emits a control-anchored `Op::Guard { bci }` and a floating
                // `Op::Div`, which `ir_schedule` may place above the branch testing the
                // divisor; ARM64 `SDIV` natively evaluates `x / 0 == 0` without trapping!).
                let has_guard_edge = self.graph.nodes.get(nid as usize).is_some_and(|n| {
                    super::div_rem_anchored_or_non_trapping(self.graph, n, &self.guard_bcis)
                        || !super::regalloc::int_div_rem_needs_cold_deopt(
                            self.graph,
                            n,
                            &self.alloc.guard_bcis,
                            &self.alloc.safepoint_bcis,
                        )
                });
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                if !has_guard_edge {
                    let bci = node_pc.unwrap_or(0);
                    let pad = self.push_cold_deopt(
                        bci,
                        DeoptReason::DivByZero,
                        DeoptAction::Reinterpret,
                    );
                    if is_32 {
                        self.masm.cbz_w(rb, pad);
                    } else {
                        self.masm.cbz(rb, pad);
                    }
                }
                // Note: ARM64 `SDIV` defines `MIN_VALUE / -1 == MIN_VALUE` (wrapped) and
                // `x / 0 == 0` in hardware with zero traps — matching JVMS `idiv`/`ldiv`!
                if !is_rem {
                    self.masm.emit_raw(|e| {
                        if is_32 {
                            e.sdiv_w(dst, ra, rb);
                        } else {
                            e.sdiv(dst, ra, rb);
                        }
                    });
                } else {
                    self.masm.emit_raw(|e| {
                        if is_32 {
                            e.sdiv_w(SCRATCH2, ra, rb);
                            e.msub_w(dst, SCRATCH2, rb, ra);
                        } else {
                            e.sdiv(SCRATCH2, ra, rb);
                            e.msub(dst, SCRATCH2, rb, ra);
                        }
                    });
                }
                self.finish_gpr_write(nid, dst);
            }

            Op::Neg => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                if matches!(ty, IrType::Float | IrType::Double) {
                    let va = self.fpr_for_read(a, FP_SCRATCH0);
                    let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                    if ty == IrType::Float {
                        self.masm.emit_raw(|e| e.fneg_s(vd, va));
                    } else {
                        self.masm.emit_raw(|e| e.fneg_d(vd, va));
                    }
                    self.finish_fpr_write(nid, vd);
                } else {
                    let ra = self.gpr_for_read(a, SCRATCH0);
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                    let is_32 = ty == IrType::Int;
                    self.masm.emit_raw(|e| {
                        if is_32 {
                            e.neg_w(dst, ra);
                        } else {
                            e.neg(dst, ra);
                        }
                    });
                    self.finish_gpr_write(nid, dst);
                }
            }

            // ── Bitwise & Shifts ──────────────────────────────────────────
            Op::And | Op::Or | Op::Xor => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = ty == IrType::Int;
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                let const_pair = self
                    .const_i64(b)
                    .map(|c| (a, c))
                    .or_else(|| self.const_i64(a).map(|c| (b, c)));
                if let Some((var_id, imm)) = const_pair {
                    let mask = if is_32 {
                        u64::from(imm as u32)
                    } else {
                        imm as u64
                    };
                    let width = if is_32 { 32 } else { 64 };
                    if encode_logical_imm(mask, width).is_some() {
                        let rv = self.gpr_for_read(var_id, SCRATCH0);
                        self.masm.emit_raw(|e| match (op, is_32) {
                            (Op::And, true) => {
                                let _ = e.and_imm_w(dst, rv, mask as u32);
                            }
                            (Op::And, false) => {
                                let _ = e.and_imm(dst, rv, mask);
                            }
                            (Op::Or, true) => {
                                let _ = e.orr_imm_w(dst, rv, mask as u32);
                            }
                            (Op::Or, false) => {
                                let _ = e.orr_imm(dst, rv, mask);
                            }
                            (Op::Xor, true) => {
                                let _ = e.eor_imm_w(dst, rv, mask as u32);
                            }
                            (Op::Xor, false) => {
                                let _ = e.eor_imm(dst, rv, mask);
                            }
                            _ => {}
                        });
                        self.finish_gpr_write(nid, dst);
                        return;
                    }
                }
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                self.masm.emit_raw(|e| match (op, is_32) {
                    (Op::And, true) => e.and_w(dst, ra, rb),
                    (Op::And, false) => e.and(dst, ra, rb),
                    (Op::Or, true) => e.orr_w(dst, ra, rb),
                    (Op::Or, false) => e.orr(dst, ra, rb),
                    (Op::Xor, true) => e.eor_w(dst, ra, rb),
                    (Op::Xor, false) => e.eor(dst, ra, rb),
                    _ => {}
                });
                self.finish_gpr_write(nid, dst);
            }

            Op::Shl | Op::Shr | Op::UShr => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = ty == IrType::Int;
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                let ra = self.gpr_for_read(a, SCRATCH0);
                if let Some(imm) = self.const_i64(b) {
                    let sh = (imm as u8) & if is_32 { 31 } else { 63 };
                    if sh == 0 {
                        self.masm.mov_rr(dst, ra);
                    } else {
                        self.masm.emit_raw(|e| match (op, is_32) {
                            (Op::Shl, true) => e.lsl_imm_w(dst, ra, sh),
                            (Op::Shl, false) => e.lsl_imm(dst, ra, sh),
                            (Op::Shr, true) => e.asr_imm_w(dst, ra, sh),
                            (Op::Shr, false) => e.asr_imm(dst, ra, sh),
                            (Op::UShr, true) => e.lsr_imm_w(dst, ra, sh),
                            (Op::UShr, false) => e.lsr_imm(dst, ra, sh),
                            _ => {}
                        });
                    }
                } else {
                    // AArch64 `LSLV`/`ASRV`/`LSRV` natively masks the shift count
                    // modulo 32 (W-form) or 64 (X-form) — identical to JVMS §6.5!
                    let rb = self.gpr_for_read(b, SCRATCH1);
                    self.masm.emit_raw(|e| match (op, is_32) {
                        (Op::Shl, true) => e.lsl_w(dst, ra, rb),
                        (Op::Shl, false) => e.lsl(dst, ra, rb),
                        (Op::Shr, true) => e.asr_w(dst, ra, rb),
                        (Op::Shr, false) => e.asr(dst, ra, rb),
                        (Op::UShr, true) => e.lsr_w(dst, ra, rb),
                        (Op::UShr, false) => e.lsr(dst, ra, rb),
                        _ => {}
                    });
                }
                self.finish_gpr_write(nid, dst);
            }

            // ── Standalone Comparisons (when not fused into `If`) ─────────
            Op::Cmp(cmp_op) => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                let cond = self.emit_cmp_flags(cmp_op, a, b);
                self.masm.emit_raw(|e| e.cset(dst, cond));
                self.finish_gpr_write(nid, dst);
            }

            Op::LCmp => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                // `CMP ra, rb; CSET tmp, GT; CSINV dst, tmp, XZR, GE` -> +1 if GT, 0 if EQ, -1 if LT!
                self.masm.cmp_rr(ra, rb, false);
                self.masm.emit_raw(|e| {
                    e.cset(SCRATCH2, Cond::GT);
                    e.csinv_w(dst, SCRATCH2, XZR, Cond::GE);
                });
                self.finish_gpr_write(nid, dst);
            }

            Op::FCmp { double, nan_greater } => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vb = self.fpr_for_read(b, FP_SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                // IEEE 754 AArch64 `FCMP` NZCV flags:
                //   a == b:   Z=1, N=0, C=1, V=0  (EQ=true, GT=false, MI=false, VS=false, HI=false)
                //   a <  b:   Z=0, N=1, C=0, V=0  (MI=true, LT=true, GT=false, HI=false)
                //   a >  b:   Z=0, N=0, C=1, V=0  (GT=true, HI=true, MI=false, GE=true)
                //   unordered:Z=0, N=0, C=1, V=1  (VS=true, HI=true, GT=false, LT=true, MI=false, GE=false!)
                // Look how clean that is on AArch64:
                // - If `nan_greater` (`fcmpg`/`dcmpg`, unordered -> +1):
                //     `HI` (`C==1 && Z==0`) is true for BOTH `a > b` AND unordered!
                //     `MI` (`N==1`) is true ONLY for `a < b`!
                //     So `CSET tmp, HI; CSINV dst, tmp, WZR, PL` (`PL` = `N==0`) yields:
                //       a > b or NaN -> HI=1, PL=1 -> +1
                //       a == b       -> HI=0, PL=1 ->  0
                //       a < b        -> HI=0, PL=0 -> ~WZR = -1!
                // - If `!nan_greater` (`fcmpl`/`dcmpl`, unordered -> -1):
                //     `GT` (`Z==0 && N==V`) is true ONLY for ordered `a > b`!
                //     `GE` (`N==V`) is true ONLY for ordered `a >= b` (false for `a < b` AND false for unordered)!
                //     So `CSET tmp, GT; CSINV dst, tmp, WZR, GE` yields:
                //       a > b        -> GT=1, GE=1 -> +1
                //       a == b       -> GT=0, GE=1 ->  0
                //       a < b or NaN -> GT=0, GE=0 -> ~WZR = -1!
                // TWO instructions, ZERO branches!
                self.masm.emit_raw(|e| {
                    if double {
                        e.fcmp_d(va, vb);
                    } else {
                        e.fcmp_s(va, vb);
                    }
                    if nan_greater {
                        e.cset(SCRATCH2, Cond::HI);
                        e.csinv_w(dst, SCRATCH2, XZR, Cond::PL);
                    } else {
                        e.cset(SCRATCH2, Cond::GT);
                        e.csinv_w(dst, SCRATCH2, XZR, Cond::GE);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }

            // ── Type Conversions ──────────────────────────────────────────
            Op::I2L | Op::L2I => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                // Canonical `Int` is already `SXTW`; `SXTW` handles both `I2L` and `L2I`!
                self.masm.sxtw(dst, ra);
                self.finish_gpr_write(nid, dst);
            }
            Op::I2B => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| e.sxtb(dst, ra));
                self.finish_gpr_write(nid, dst);
            }
            Op::I2S => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| e.sxth(dst, ra));
                self.finish_gpr_write(nid, dst);
            }
            Op::I2C => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(dst, ra, 0xFFFF);
                });
                self.finish_gpr_write(nid, dst);
            }
            Op::I2F | Op::I2D | Op::L2F | Op::L2D => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| match op {
                    Op::I2F => e.scvtf_s_w(vd, ra),
                    Op::I2D => e.scvtf_d_w(vd, ra),
                    Op::L2F => e.scvtf_s_x(vd, ra),
                    Op::L2D => e.scvtf_d_x(vd, ra),
                    _ => {}
                });
                self.finish_fpr_write(nid, vd);
            }
            Op::F2I | Op::F2L | Op::D2I | Op::D2L => {
                // Note: ARMv8 `FCVTZS` natively implements JVMS §6.5 saturating
                // float-to-int/long conversion AND maps NaN -> 0 in a SINGLE instruction!
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| match op {
                    Op::F2I => e.fcvtzs_w_s(dst, va),
                    Op::F2L => e.fcvtzs_x_s(dst, va),
                    Op::D2I => e.fcvtzs_w_d(dst, va),
                    Op::D2L => e.fcvtzs_x_d(dst, va),
                    _ => {}
                });
                self.finish_gpr_write(nid, dst);
            }
            Op::F2D | Op::D2F => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| match op {
                    Op::F2D => e.fcvt_d_s(vd, va),
                    Op::D2F => e.fcvt_s_d(vd, va),
                    _ => {}
                });
                self.finish_fpr_write(nid, vd);
            }

            // ── Speculative Guard ─────────────────────────────────────────
            Op::Guard { bci } => {
                if self.check_elim.guard_elided(nid)
                    || self.graph.nodes.get(nid as usize).is_some_and(|n| {
                        crate::ir_lower::guard_const_true_cannot_trap(self.graph, n)
                    })
                {
                    return;
                }
                let Some(&cond_id) = inputs.get(1) else {
                    self.failed = true;
                    return;
                };
                let pad = self.push_cold_deopt_for_guard(
                    bci,
                    DeoptReason::UncommonTrap,
                    DeoptAction::Reinterpret,
                    Some(nid),
                );
                // Fuse `Guard(Cmp(..))` into a single conditional branch to `pad` on `!cond`
                // ONLY when `cond_id` is in `self.fused_cmps` (otherwise `ca`/`cb`'s live
                // ranges were not extended to this `Guard` and `cond_id`'s own boolean GPR holds the result!).
                if self.fused_cmps.contains(&cond_id) {
                    if let Some(cmp_node) = self.graph.nodes.get(cond_id as usize) {
                        if let Op::Cmp(cmp_op) = cmp_node.op {
                            if let (Some(&ca), Some(&cb)) =
                                (cmp_node.inputs.first(), cmp_node.inputs.get(1))
                            {
                                self.emit_branch_on_cmp(cmp_op.negate(), ca, cb, pad);
                                return;
                            }
                        }
                    }
                }
                let rc = self.gpr_for_read(cond_id, SCRATCH0);
                self.masm.cbz_w(rc, pad);
            }

            // ──Scalar Intrinsics ──────────────────────────────────────────
            Op::ScalarIntrinsic(sop) => {
                self.lower_scalar_intrinsic(nid, sop, &inputs);
            }

            // ── ExactClassIs / ClassWordOf / ClassInitTest / Thread ───────
            Op::ExactClassIs { class_id } => {
                let Some(&obj_id) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let robj = self.gpr_for_read(obj_id, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                let false_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.masm.cbz(robj, false_lbl);
                self.branch_unless_plain_object(robj, SCRATCH1, false_lbl);
                self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, robj, 0);
                self.masm.cmp_imm64(SCRATCH1, i64::from(class_id));
                self.masm.emit_raw(|e| e.cset(dst, Cond::EQ));
                self.masm.b(done_lbl);
                self.masm.bind(false_lbl);
                self.masm.mov_imm32(dst, 0);
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
            }

            Op::ClassWordOf => {
                let Some(&obj_id) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let robj = self.gpr_for_read(obj_id, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                let zero_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.masm.cbz(robj, zero_lbl);
                self.branch_unless_plain_object(robj, SCRATCH1, zero_lbl);
                self.masm.ldr_gp(GpMemWidth::W32S, dst, robj, 0);
                self.masm.b(done_lbl);
                self.masm.bind(zero_lbl);
                self.masm.mov_imm32(dst, 0);
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
            }

            Op::ClassInitTest {
                state_addr,
                initialized,
            } => {
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm64(SCRATCH1, state_addr as u64);
                self.masm.ldr_gp(GpMemWidth::B8U, SCRATCH1, SCRATCH1, 0);
                self.masm.cmp_imm64(SCRATCH1, i64::from(initialized));
                self.masm.emit_raw(|e| e.cset(dst, Cond::EQ));
                self.finish_gpr_write(nid, dst);
            }

            Op::CurrentThreadMirror { offset } => {
                if !self.alloc.uses_thread_reg {
                    self.failed = true;
                    return;
                }
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                let null_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.masm.cbz(THREAD_REG, null_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::X64, dst, THREAD_REG, offset as i32);
                self.masm.b(done_lbl);
                self.masm.bind(null_lbl);
                self.masm.mov_imm64(dst, 0);
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
            }

            Op::VthreadBoundaryTest { offset, mask } => {
                if !self.alloc.uses_thread_reg {
                    self.failed = true;
                    return;
                }
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                let ok_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.masm.cbz(THREAD_REG, ok_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, offset as i32);
                self.masm.cbz(SCRATCH1, ok_lbl);
                // Read high 32-bit word of continuation state / mask test:
                self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, THREAD_REG, (offset + 4) as i32);
                self.masm.mov_imm32(SCRATCH2, mask as i32);
                self.masm.emit_raw(|e| e.tst_w(SCRATCH1, SCRATCH2));
                self.masm.emit_raw(|e| e.cset(dst, Cond::EQ));
                self.masm.b(done_lbl);
                self.masm.bind(ok_lbl);
                self.masm.mov_imm32(dst, 1);
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
            }

            Op::IndyRootRef { slot_addr } => {
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm64(SCRATCH1, slot_addr as u64);
                self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH1, 0);
                self.finish_gpr_write(nid, dst);
            }

            // ── Array Ops & StrCharDecode & ByteArrayCopy ─────────────────
            Op::ArrayLength => {
                let arr_id = if inputs.len() >= 3 {
                    inputs[2]
                } else if let Some(&a) = inputs.first() {
                    a
                } else {
                    self.failed = true;
                    return;
                };
                let r_arr = self.gpr_for_read(arr_id, SCRATCH0);
                let has_guard = inputs.get(3).is_some_and(|&g| g != NO_NODE);
                if !has_guard && !self.is_proven_non_null_base(nid, arr_id) {
                    let pad = self.push_cold_deopt(
                        node_pc.unwrap_or(0),
                        DeoptReason::NullCheck,
                        DeoptAction::Reinterpret,
                    );
                    self.masm.cbz(r_arr, pad);
                }
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm
                    .ldr_gp(GpMemWidth::W32S, dst, r_arr, ARRAY_LENGTH_OFFSET as i32);
                self.finish_gpr_write(nid, dst);
            }

            Op::StrCharDecode => {
                let (Some(&val_id), Some(&idx_id), Some(&coder_id)) =
                    (inputs.get(2), inputs.get(3), inputs.get(4))
                else {
                    self.failed = true;
                    return;
                };
                let r_val = self.gpr_for_read(val_id, SCRATCH0);
                let r_idx = self.gpr_for_read(idx_id, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                if let Some(c) = self.const_i64(coder_id) {
                    self.masm
                        .add_imm64(SCRATCH2, r_val, ARRAY_DATA_OFFSET as i64);
                    if (c as i32) == 0 {
                        self.masm.emit_raw(|e| {
                            e.ldrb_reg_sxtw(dst, SCRATCH2, r_idx);
                        });
                    } else {
                        self.masm.emit_raw(|e| {
                            e.ldrh_reg_sxtw_lsl1(dst, SCRATCH2, r_idx);
                        });
                    }
                } else {
                    let r_coder = self.gpr_for_read(coder_id, SCRATCH2);
                    let utf16_lbl = self.masm.new_label();
                    let done_lbl = self.masm.new_label();
                    self.masm.cbnz_w(r_coder, utf16_lbl);
                    self.masm
                        .add_imm64(SCRATCH2, r_val, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.ldrb_reg_sxtw(dst, SCRATCH2, r_idx);
                    });
                    self.masm.b(done_lbl);
                    self.masm.bind(utf16_lbl);
                    self.masm
                        .add_imm64(SCRATCH2, r_val, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.ldrh_reg_sxtw_lsl1(dst, SCRATCH2, r_idx);
                    });
                    self.masm.bind(done_lbl);
                }
                self.finish_gpr_write(nid, dst);
            }

            Op::ByteArrayCopy => {
                // Inputs: `[ctrl, mem, src, src_pos, dst, dst_pos, len]`.
                if inputs.len() < 7 {
                    self.failed = true;
                    return;
                }
                let (src_id, spos_id, dst_id, dpos_id, len_id) =
                    (inputs[2], inputs[3], inputs[4], inputs[5], inputs[6]);
                self.load_value_into_gpr(src_id, SCRATCH0);
                self.load_value_into_gpr(spos_id, TargetRegs::IP0);
                self.masm.add_imm64(SCRATCH0, SCRATCH0, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.add_ext(SCRATCH0, SCRATCH0, TargetRegs::IP0, Extend::SXTW, 0);
                });
                self.load_value_into_gpr(dst_id, SCRATCH1);
                self.load_value_into_gpr(dpos_id, TargetRegs::IP0);
                self.masm.add_imm64(SCRATCH1, SCRATCH1, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.add_ext(SCRATCH1, SCRATCH1, TargetRegs::IP0, Extend::SXTW, 0);
                });
                self.load_value_into_gpr(len_id, SCRATCH2);
                self.masm.sxtw(SCRATCH2, SCRATCH2);

                let done = self.masm.new_label();
                let tail16 = self.masm.new_label();
                let loop32 = self.masm.new_label();
                let tail1 = self.masm.new_label();
                let loop1 = self.masm.new_label();

                self.masm.cmp_imm64(SCRATCH2, 0);
                self.masm.b_cond(Cond::LE, done);
                if self.masm.cpu().has_asimd {
                    self.masm.cmp_imm64(SCRATCH2, 32);
                    self.masm.b_cond(Cond::LT, tail16);
                    self.masm.bind(loop32);
                    self.masm.ldp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH0, 0);
                    self.masm.stp_q(FP_SCRATCH0, FP_SCRATCH1, SCRATCH1, 0);
                    self.masm.add_imm64(SCRATCH0, SCRATCH0, 32);
                    self.masm.add_imm64(SCRATCH1, SCRATCH1, 32);
                    self.masm.sub_imm64(SCRATCH2, SCRATCH2, 32);
                    self.masm.cmp_imm64(SCRATCH2, 32);
                    self.masm.b_cond(Cond::GE, loop32);

                    self.masm.bind(tail16);
                    self.masm.cmp_imm64(SCRATCH2, 16);
                    self.masm.b_cond(Cond::LT, tail1);
                    self.masm.ldr_q(FP_SCRATCH0, SCRATCH0, 0);
                    self.masm.str_q(FP_SCRATCH0, SCRATCH1, 0);
                    self.masm.add_imm64(SCRATCH0, SCRATCH0, 16);
                    self.masm.add_imm64(SCRATCH1, SCRATCH1, 16);
                    self.masm.sub_imm64(SCRATCH2, SCRATCH2, 16);
                } else {
                    self.masm.bind(tail16);
                }
                self.masm.bind(tail1);
                self.masm.cbz(SCRATCH2, done);
                self.masm.bind(loop1);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH0, 0);
                self.masm
                    .str_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH1, 0);
                self.masm.add_imm64(SCRATCH0, SCRATCH0, 1);
                self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
                self.masm.sub_imm64(SCRATCH2, SCRATCH2, 1);
                self.masm.cbnz(SCRATCH2, loop1);
                self.masm.bind(done);
            }

            Op::ArrayLoad(kind) => {
                self.lower_array_load(nid, kind, &inputs, node_pc);
            }

            Op::ArrayStore(kind) => {
                self.lower_array_store(nid, kind, &inputs, node_pc);
            }

            // ── Instance & Static Fields + Unbox ──────────────────────────
            Op::Load(kind) => {
                self.lower_field_load(nid, kind, &inputs, node_pc, is_volatile);
            }

            Op::Store(kind) => {
                self.lower_field_store(nid, kind, &inputs, node_pc, is_volatile);
            }

            Op::LoadStatic {
                class_id,
                field_index,
                type_tag,
                is_volatile,
            } => {
                self.lower_load_static(nid, class_id, field_index, type_tag, is_volatile);
            }

            Op::StoreStatic {
                class_id,
                field_index,
                type_tag,
                is_volatile,
            } => {
                self.lower_store_static(nid, class_id, field_index, type_tag, is_volatile, &inputs);
            }

            Op::Unbox { op, class_id } => {
                self.lower_unbox(nid, op, class_id, &inputs, node_pc);
            }

            // ── Constants (String / Class), Typechecks, Monitors ──────────
            Op::ConstString {
                holder_class_id,
                cp_idx,
                slot_addr,
            } => {
                self.lower_const_pool_ref(nid, holder_class_id, cp_idx, slot_addr, false);
            }

            Op::ConstClass {
                holder_class_id,
                cp_idx,
                slot_addr,
            } => {
                self.lower_const_pool_ref(nid, holder_class_id, cp_idx, slot_addr, true);
            }

            Op::InstanceOf {
                name_ptr,
                name_len,
                seen_cell,
                header_only,
            } => {
                self.lower_instanceof(nid, name_ptr, name_len, seen_cell, header_only, &inputs);
            }

            Op::CheckCast { name_ptr, name_len } => {
                self.lower_checkcast(nid, name_ptr, name_len, &inputs);
            }

            Op::MonitorEnter | Op::MonitorExit => {
                let is_enter = matches!(op, Op::MonitorEnter);
                self.lower_monitor_op(nid, is_enter, &inputs, node_pc);
            }

            // ── Allocation (`New`, `NewArray`, `NewCp`, `MultiNewArray`) ──
            Op::New {
                class_id,
                num_fields,
            } => {
                self.lower_new_object(nid, class_id, num_fields, node_pc);
            }

            Op::NewArray {
                element_type,
                component_class_id,
            } => {
                let Some(&len_id) = inputs.get(2) else {
                    self.failed = true;
                    return;
                };
                self.lower_new_array(nid, len_id, element_type, component_class_id, node_pc);
            }

            Op::NewCp {
                holder_class_id,
                cp_idx,
            } => {
                if self.helpers.new_object_cp == 0 {
                    self.failed = true;
                    return;
                }
                let moves = [
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X0),
                        src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    },
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X1),
                        src: CopySrc::Const64(i64::from(holder_class_id)),
                    },
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X2),
                        src: CopySrc::Const64(i64::from(cp_idx)),
                    },
                ];
                self.masm.emit_parallel_moves(&moves);
                self.emit_unconditional_call_with_oop_map(nid, self.helpers.new_object_cp, false);
                self.emit_check_null_ref_exception(Reg::X0, node_pc);
                self.finish_gpr_write(nid, Reg::X0);
            }

            Op::MultiNewArray { site } => {
                if self.helpers.multianewarray_n == 0 {
                    self.failed = true;
                    return;
                }
                let ndims = inputs.len().saturating_sub(2);
                for i in 0..ndims {
                    self.load_value_into_gpr(inputs[2 + i], SCRATCH0);
                    let slot_off = self.alloc.call_args_base_off - (i as i32) * 8;
                    self.masm
                        .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot_off);
                }
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.context_slot_off,
                );
                self.masm.mov_imm64(Reg::X1, site as u64);
                self.masm.mov_imm64(Reg::X2, ndims as u64);
                self.masm.sub_imm64(
                    Reg::X3,
                    TargetRegs::FP,
                    i64::from(self.alloc.call_args_base_off),
                );
                self.emit_unconditional_call_with_oop_map(
                    nid,
                    self.helpers.multianewarray_n,
                    false,
                );
                self.emit_check_null_ref_exception(Reg::X0, node_pc);
                self.finish_gpr_write(nid, Reg::X0);
            }

            // ── Calls (`Call`, `IndyBridge`, `LambdaIntToDouble`) ─────────
            Op::Call { info_ptr } => {
                self.lower_call(nid, info_ptr, ty, &inputs, node_pc);
            }

            Op::IndyBridge { site } => {
                if self.direct_helpers.indy_bridge == 0 {
                    self.failed = true;
                    return;
                }
                let num_args = inputs.len().saturating_sub(2);
                self.stage_call_args_to_frame(&inputs[2..]);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.context_slot_off,
                );
                self.masm.mov_imm64(Reg::X1, site as u64);
                if num_args > 0 {
                    self.masm.sub_imm64(
                        Reg::X2,
                        TargetRegs::FP,
                        i64::from(self.alloc.call_args_base_off),
                    );
                } else {
                    self.masm.mov_imm64(Reg::X2, 0);
                }
                self.masm.mov_imm64(Reg::X3, num_args as u64);
                self.emit_unconditional_call_with_oop_map(
                    nid,
                    self.direct_helpers.indy_bridge,
                    true,
                );
                self.clear_staged_ref_call_args();
                self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
                self.store_call_return(nid, ty);
            }

            Op::LambdaIntToDouble => {
                if self.helpers.lambda_int_to_double == 0 || inputs.len() < 4 {
                    self.failed = true;
                    return;
                }
                let moves = [
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X0),
                        src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    },
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X1),
                        src: self.value_copy_src(inputs[2]),
                    },
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X2),
                        src: self.value_copy_src(inputs[3]),
                    },
                ];
                self.masm.emit_parallel_moves(&moves);
                self.emit_unconditional_call_with_oop_map(
                    nid,
                    self.helpers.lambda_int_to_double,
                    true,
                );
                self.emit_check_sentinel_exception(Reg::X0, IrType::Double, node_pc);
                self.store_call_return(nid, IrType::Double);
            }

            Op::Return | Op::If | Op::Switch { .. } | Op::Throw => {
                // Lowered by `lower_terminator`.
            }
        }
    }

    /// Strength-reduce signed 32-bit or 64-bit integer `Div` / `Rem` by a known
    /// non-zero constant `d` into shift / Hacker's Delight `SMULH` sequences.
    fn try_emit_const_int_div_rem(
        &mut self,
        _nid: NodeId,
        a: NodeId,
        d: i64,
        is_32: bool,
        is_rem: bool,
        dst: Reg,
    ) -> bool {
        if d == 1 {
            if is_rem {
                self.masm.mov_imm32(dst, 0);
            } else {
                let ra = self.gpr_for_read(a, SCRATCH0);
                self.masm.mov_rr(dst, ra);
            }
            return true;
        }
        if d == -1 {
            if is_rem {
                self.masm.mov_imm32(dst, 0);
            } else {
                let ra = self.gpr_for_read(a, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.neg_w(dst, ra);
                    } else {
                        e.neg(dst, ra);
                    }
                });
            }
            return true;
        }
        let abs_d = d.unsigned_abs();
        let max_bits: u32 = if is_32 { 31 } else { 63 };
        if abs_d.is_power_of_two() && abs_d.trailing_zeros() < max_bits {
            let k = abs_d.trailing_zeros() as u8;
            let ra = self.gpr_for_read(a, SCRATCH0);
            let q_reg = if is_rem { SCRATCH2 } else { dst };
            // Signed `q = (a + ((a >> (W-1)) >>> (W-k))) >> k` (negated if `d < 0`).
            if k == 1 {
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.add_lsr_w(SCRATCH1, ra, ra, 31);
                        e.asr_imm_w(q_reg, SCRATCH1, 1);
                    } else {
                        e.add_lsr(SCRATCH1, ra, ra, 63);
                        e.asr_imm(q_reg, SCRATCH1, 1);
                    }
                });
            } else {
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.asr_imm_w(SCRATCH1, ra, 31);
                        e.add_lsr_w(SCRATCH1, ra, SCRATCH1, 32 - k);
                        e.asr_imm_w(q_reg, SCRATCH1, k);
                    } else {
                        e.asr_imm(SCRATCH1, ra, 63);
                        e.add_lsr(SCRATCH1, ra, SCRATCH1, 64 - k);
                        e.asr_imm(q_reg, SCRATCH1, k);
                    }
                });
            }
            if !is_rem {
                if d < 0 {
                    self.masm.emit_raw(|e| {
                        if is_32 {
                            e.neg_w(dst, dst);
                        } else {
                            e.neg(dst, dst);
                        }
                    });
                }
            } else {
                // `rem = a - (q_unsigned * |d|)` (`q_unsigned << k`), unaffected by sign of `d`!
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.sub_lsl_w(dst, ra, q_reg, k);
                    } else {
                        e.sub_lsl(dst, ra, q_reg, k);
                    }
                });
            }
            return true;
        }

        // General non-power-of-two constant signed division via Hacker's Delight!
        if is_32 {
            let d32 = d as i32;
            let Some((mag, shift)) = magic_sdiv32(d32) else {
                return false;
            };
            let ra = self.gpr_for_read(a, SCRATCH0);
            let q_reg = if is_rem { SCRATCH2 } else { dst };
            self.masm.sxtw(SCRATCH0, ra);
            self.masm.mov_imm32(SCRATCH1, mag); // sign-extended to 64 bits
            self.masm.emit_raw(|e| {
                e.mul(SCRATCH1, SCRATCH0, SCRATCH1);
                e.asr_imm(SCRATCH1, SCRATCH1, 32);
            });
            if d32 > 0 && mag < 0 {
                self.masm
                    .emit_raw(|e| e.add_w(SCRATCH1, SCRATCH1, ra));
            } else if d32 < 0 && mag > 0 {
                self.masm
                    .emit_raw(|e| e.sub_w(SCRATCH1, SCRATCH1, ra));
            }
            if shift > 0 {
                self.masm.emit_raw(|e| {
                    e.asr_imm_w(SCRATCH1, SCRATCH1, shift);
                });
            }
            // Add `q >>> 31` (1 if `q < 0`) so negative dividends truncate toward zero.
            self.masm.emit_raw(|e| {
                e.add_lsr_w(q_reg, SCRATCH1, SCRATCH1, 31);
            });
            if is_rem {
                self.masm.mov_imm32(SCRATCH1, d32);
                self.masm
                    .emit_raw(|e| e.msub_w(dst, q_reg, SCRATCH1, ra));
            }
            true
        } else {
            let Some((mag, shift)) = magic_sdiv64(d) else {
                return false;
            };
            let ra = self.gpr_for_read(a, SCRATCH0);
            let q_reg = if is_rem { SCRATCH2 } else { dst };
            self.masm.mov_imm64(SCRATCH1, mag as u64);
            self.masm.emit_raw(|e| e.smulh(SCRATCH1, ra, SCRATCH1));
            if d > 0 && mag < 0 {
                self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, ra));
            } else if d < 0 && mag > 0 {
                self.masm.emit_raw(|e| e.sub(SCRATCH1, SCRATCH1, ra));
            }
            if shift > 0 {
                self.masm.emit_raw(|e| {
                    e.asr_imm(SCRATCH1, SCRATCH1, shift);
                });
            }
            self.masm.emit_raw(|e| {
                e.add_lsr(q_reg, SCRATCH1, SCRATCH1, 63);
            });
            if is_rem {
                self.masm.mov_imm64(SCRATCH1, d as u64);
                self.masm.emit_raw(|e| e.msub(dst, q_reg, SCRATCH1, ra));
            }
            true
        }
    }

    /// Emit NZCV flags for `Cmp(cmp_op, a, b)` and return the `Cond` that holds
    /// when the comparison is TRUE.
    pub(super) fn emit_cmp_flags(&mut self, cmp_op: CmpOp, a: NodeId, b: NodeId) -> Cond {
        let a_ty = self
            .graph
            .nodes
            .get(a as usize)
            .map(|n| n.ty)
            .unwrap_or(IrType::Long);
        let is_32 = a_ty == IrType::Int;
        if let Some(imm) = self.const_i64(b) {
            let ra = self.gpr_for_read(a, SCRATCH0);
            if is_32 {
                self.masm.cmp_imm32(ra, imm as i32);
            } else {
                self.masm.cmp_imm64(ra, imm);
            }
            cmp_op_to_cond(cmp_op)
        } else {
            let ra = self.gpr_for_read(a, SCRATCH0);
            let rb = self.gpr_for_read(b, SCRATCH1);
            self.masm.cmp_rr(ra, rb, is_32);
            cmp_op_to_cond(cmp_op)
        }
    }

    /// Emit a conditional branch to `target` when `Cmp(cmp_op, a, b)` is TRUE,
    /// using `CBZ`/`CBNZ`/`TBZ`/`TBNZ` single-instruction forms whenever `b == 0`!
    pub(super) fn emit_branch_on_cmp(
        &mut self,
        cmp_op: CmpOp,
        a: NodeId,
        b: NodeId,
        target: MasmLabel,
    ) {
        // Fuse `Cmp(op, LCmp(x, y) | FCmp(x, y), Const(0))` directly!
        if self.const_i64(b) == Some(0) {
            if let Some(a_node) = self.graph.nodes.get(a as usize) {
                match a_node.op {
                    Op::LCmp if self.fused_cmps.contains(&a) => {
                        if let (Some(&lx), Some(&ly)) =
                            (a_node.inputs.first(), a_node.inputs.get(1))
                        {
                            let rx = self.gpr_for_read(lx, SCRATCH0);
                            let ry = self.gpr_for_read(ly, SCRATCH1);
                            self.masm.cmp_rr(rx, ry, false);
                            self.masm.b_cond(cmp_op_to_cond(cmp_op), target);
                            return;
                        }
                    }
                    Op::FCmp {
                        double,
                        nan_greater,
                    } if self.fused_cmps.contains(&a) => {
                        if let (Some(&fx), Some(&fy)) =
                            (a_node.inputs.first(), a_node.inputs.get(1))
                        {
                            let vx = self.fpr_for_read(fx, FP_SCRATCH0);
                            let vy = self.fpr_for_read(fy, FP_SCRATCH1);
                            self.masm.emit_raw(|e| {
                                if double {
                                    e.fcmp_d(vx, vy);
                                } else {
                                    e.fcmp_s(vx, vy);
                                }
                            });
                            let fcond = match (cmp_op, nan_greater) {
                                (CmpOp::Eq, _) => Cond::EQ,
                                (CmpOp::Ne, _) => Cond::NE,
                                // `nan_greater = true` (`fcmpg`/`dcmpg`, NaN -> +1):
                                (CmpOp::Gt, true) => Cond::HI, // > or NaN
                                (CmpOp::Ge, true) => Cond::PL, // >= or NaN (`!MI`)
                                (CmpOp::Lt, true) => Cond::MI, // ordered <
                                (CmpOp::Le, true) => Cond::LS, // ordered <= (`!HI`)
                                // `nan_greater = false` (`fcmpl`/`dcmpl`, NaN -> -1):
                                (CmpOp::Gt, false) => Cond::GT, // ordered >
                                (CmpOp::Ge, false) => Cond::GE, // ordered >=
                                (CmpOp::Lt, false) => Cond::LT, // < or NaN (`N != V`)
                                (CmpOp::Le, false) => Cond::LE, // <= or NaN (`!GT`)
                            };
                            self.masm.b_cond(fcond, target);
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }

        let a_ty = self
            .graph
            .nodes
            .get(a as usize)
            .map(|n| n.ty)
            .unwrap_or(IrType::Long);
        let is_32 = a_ty == IrType::Int;
        if self.const_i64(b) == Some(0) {
            let ra = self.gpr_for_read(a, SCRATCH0);
            match cmp_op {
                CmpOp::Eq => {
                    if is_32 {
                        self.masm.cbz_w(ra, target);
                    } else {
                        self.masm.cbz(ra, target);
                    }
                    return;
                }
                CmpOp::Ne => {
                    if is_32 {
                        self.masm.cbnz_w(ra, target);
                    } else {
                        self.masm.cbnz(ra, target);
                    }
                    return;
                }
                CmpOp::Lt => {
                    self.masm.tbnz(ra, if is_32 { 31 } else { 63 }, target);
                    return;
                }
                CmpOp::Ge => {
                    self.masm.tbz(ra, if is_32 { 31 } else { 63 }, target);
                    return;
                }
                _ => {}
            }
        }
        let cond = self.emit_cmp_flags(cmp_op, a, b);
        self.masm.b_cond(cond, target);
    }

    fn lower_scalar_intrinsic(&mut self, nid: NodeId, sop: ScalarOp, inputs: &[NodeId]) {
        match sop {
            ScalarOp::MinI | ScalarOp::MaxI | ScalarOp::MinL | ScalarOp::MaxL => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::MinI | ScalarOp::MaxI);
                let is_max = matches!(sop, ScalarOp::MaxI | ScalarOp::MaxL);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.cmp_rr(ra, rb, is_32);
                let cond = if is_max { Cond::GT } else { Cond::LT };
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.csel_w(dst, ra, rb, cond);
                    } else {
                        e.csel(dst, ra, rb, cond);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::AbsI | ScalarOp::AbsL => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::AbsI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.cmp_imm64(ra, 0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.csneg_w(dst, ra, ra, Cond::GE);
                    } else {
                        e.csneg(dst, ra, ra, Cond::GE);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::CompareI | ScalarOp::CompareL => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::CompareI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                self.masm.cmp_rr(ra, rb, is_32);
                self.masm.emit_raw(|e| {
                    e.cset(SCRATCH2, Cond::GT);
                    e.csinv_w(dst, SCRATCH2, XZR, Cond::GE);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::NlzI | ScalarOp::NlzL => {
                // ARM64 `CLZ` natively returns 32 (W-form) / 64 (X-form) for input 0!
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::NlzI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.clz_w(dst, ra);
                    } else {
                        e.clz(dst, ra);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::NtzI | ScalarOp::NtzL => {
                // `RBIT` + `CLZ` returns 32 (W-form) / 64 (X-form) for input 0!
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::NtzI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.rbit_w(SCRATCH1, ra);
                        e.clz_w(dst, SCRATCH1);
                    } else {
                        e.rbit(SCRATCH1, ra);
                        e.clz(dst, SCRATCH1);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::ReverseBytesI | ScalarOp::ReverseBytesL => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::ReverseBytesI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.rev_w(dst, ra);
                    } else {
                        e.rev(dst, ra);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::LowestOneBitI | ScalarOp::LowestOneBitL => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::LowestOneBitI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.neg_w(SCRATCH1, ra);
                        e.and_w(dst, ra, SCRATCH1);
                    } else {
                        e.neg(SCRATCH1, ra);
                        e.and(dst, ra, SCRATCH1);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::HighestOneBitI | ScalarOp::HighestOneBitL => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::HighestOneBitI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.clz_w(SCRATCH1, ra);
                        e.movz(SCRATCH2, 0x8000, 16);
                        e.lsr_w(SCRATCH2, SCRATCH2, SCRATCH1);
                        e.cmp_imm_w(ra, 0);
                        e.csel_w(dst, XZR, SCRATCH2, Cond::EQ);
                    } else {
                        e.clz(SCRATCH1, ra);
                        e.movz(SCRATCH2, 0x8000, 48);
                        e.lsr(SCRATCH2, SCRATCH2, SCRATCH1);
                        e.cmp_imm(ra, 0);
                        e.csel(dst, XZR, SCRATCH2, Cond::EQ);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::RotateRightI | ScalarOp::RotateRightL => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::RotateRightI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if is_32 {
                        e.ror_w(dst, ra, rb);
                    } else {
                        e.ror(dst, ra, rb);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::RotateLeftI | ScalarOp::RotateLeftL => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let is_32 = matches!(sop, ScalarOp::RotateLeftI);
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                // `rotateLeft(a, b) == rotateRight(a, -b)` because `RORV` masks mod 32/64!
                self.masm.emit_raw(|e| {
                    e.neg_w(SCRATCH2, rb);
                    if is_32 {
                        e.ror_w(dst, ra, SCRATCH2);
                    } else {
                        e.ror(dst, ra, SCRATCH2);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::AbsF | ScalarOp::AbsD => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                if matches!(sop, ScalarOp::AbsF) {
                    self.masm.emit_raw(|e| e.fabs_s(vd, va));
                } else {
                    self.masm.emit_raw(|e| e.fabs_d(vd, va));
                }
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::SqrtD => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| e.fsqrt_d(vd, va));
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::MinF | ScalarOp::MaxF | ScalarOp::MinD | ScalarOp::MaxD => {
                // ARMv8 IEEE-754 `FMIN`/`FMAX` natively propagate NaN AND order
                // `-0.0 < +0.0` — exact Java `Math.min`/`Math.max` in ONE instruction!
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vb = self.fpr_for_read(b, FP_SCRATCH1);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| match sop {
                    ScalarOp::MinF => e.fmin_s(vd, va, vb),
                    ScalarOp::MaxF => e.fmax_s(vd, va, vb),
                    ScalarOp::MinD => e.fmin_d(vd, va, vb),
                    ScalarOp::MaxD => e.fmax_d(vd, va, vb),
                    _ => {}
                });
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::FloorD | ScalarOp::CeilD | ScalarOp::RintD => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| match sop {
                    ScalarOp::FloorD => e.frintm_d(vd, va),
                    ScalarOp::CeilD => e.frintp_d(vd, va),
                    ScalarOp::RintD => e.frintn_d(vd, va),
                    _ => {}
                });
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::FmaD | ScalarOp::FmaF => {
                // Note: ARM64 `FMADD Vd, Vn, Vm, Va` computes `Va + Vn * Vm`!
                // `Math.fma(a, b, c)` computes `a * b + c`, so `Vn = a, Vm = b, Va = c`!
                if inputs.len() < 3 {
                    self.failed = true;
                    return;
                }
                let va = self.fpr_for_read(inputs[0], FP_SCRATCH0);
                let vb = self.fpr_for_read(inputs[1], FP_SCRATCH1);
                // Load `c` into `TargetRegs::FP_SCRATCH` (`D31`), keeping `FP_SCRATCH0` if needed:
                // wait: `FP_SCRATCH1` IS `D31`, so if `vb` used `FP_SCRATCH1`, read `c` carefully!
                let vc_node = inputs[2];
                let vc = match self.alloc.loc_of.get(vc_node as usize).copied() {
                    Some(PhysLoc::Fpr(r)) => r,
                    _ => {
                        // Move `va` to GPR `SCRATCH0` temporarily if `va == FP_SCRATCH0`, or use `SCRATCH0`!
                        self.load_value_into_gpr(vc_node, SCRATCH0);
                        // Wait: if `vc_node` is ConstF or Spill, load via GPR -> `vd` if `vd != va && vd != vb`!
                        let vd_cand = self.fpr_for_write(nid, FP_SCRATCH0);
                        if vd_cand != va && vd_cand != vb {
                            self.load_value_into_fpr(vc_node, vd_cand);
                            vd_cand
                        } else {
                            self.failed = true;
                            return;
                        }
                    }
                };
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                if matches!(sop, ScalarOp::FmaF) {
                    self.masm.emit_raw(|e| e.fmadd_s(vd, va, vb, vc));
                } else {
                    self.masm.emit_raw(|e| e.fmadd_d(vd, va, vb, vc));
                }
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::MultiplyHighL | ScalarOp::UnsignedMultiplyHighL => {
                let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let rb = self.gpr_for_read(b, SCRATCH1);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    if matches!(sop, ScalarOp::MultiplyHighL) {
                        e.smulh(dst, ra, rb);
                    } else {
                        e.umulh(dst, ra, rb);
                    }
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::BitCountI | ScalarOp::BitCountL => {
                if !self.masm.cpu().has_asimd {
                    self.failed = true;
                    return;
                }
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                if matches!(sop, ScalarOp::BitCountI) {
                    self.masm.emit_raw(|e| {
                        e.fmov_s_from_w(FP_SCRATCH0, ra);
                        e.neon_cnt(FP_SCRATCH0, FP_SCRATCH0, NeonArr::B8);
                        e.neon_addv(FP_SCRATCH0, FP_SCRATCH0, NeonArr::B8);
                        e.fmov_w_from_s(dst, FP_SCRATCH0);
                    });
                } else {
                    self.masm.emit_raw(|e| {
                        e.fmov_d_from_gp(FP_SCRATCH0, ra);
                        e.neon_cnt(FP_SCRATCH0, FP_SCRATCH0, NeonArr::B8);
                        e.neon_addv(FP_SCRATCH0, FP_SCRATCH0, NeonArr::B8);
                        e.fmov_w_from_s(dst, FP_SCRATCH0);
                    });
                }
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::DoubleToRawLongBits | ScalarOp::FloatToRawIntBits => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                if matches!(sop, ScalarOp::FloatToRawIntBits) {
                    self.masm.emit_raw(|e| e.fmov_w_from_s(dst, va));
                } else {
                    self.masm.emit_raw(|e| e.fmov_gp_from_d(dst, va));
                }
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::LongBitsToDouble | ScalarOp::IntBitsToFloat => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                if matches!(sop, ScalarOp::IntBitsToFloat) {
                    self.masm.emit_raw(|e| e.fmov_s_from_w(vd, ra));
                } else {
                    self.masm.emit_raw(|e| e.fmov_d_from_gp(vd, ra));
                }
                self.finish_fpr_write(nid, vd);
            }
            ScalarOp::IsHighSurrogate | ScalarOp::IsLowSurrogate => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let base_min: i32 = if matches!(sop, ScalarOp::IsHighSurrogate) {
                    0xD800
                } else {
                    0xDC00
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm32(SCRATCH1, base_min);
                self.masm.emit_raw(|e| {
                    e.sub_w(SCRATCH1, ra, SCRATCH1);
                    e.cmp_imm_w(SCRATCH1, 0x400);
                    e.cset(dst, Cond::LO);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::CharCount => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.mov_imm32(SCRATCH1, 0x10000);
                self.masm.cmp_rr(ra, SCRATCH1, true);
                self.masm.emit_raw(|e| {
                    e.movz_w(SCRATCH1, 1, 0);
                    e.csinc_w(dst, SCRATCH1, SCRATCH1, Cond::LT);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::IsBmpCodePoint => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    e.lsr_imm_w(SCRATCH1, ra, 16);
                    e.cmp_imm_w(SCRATCH1, 0);
                    e.cset(dst, Cond::EQ);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::IsValidCodePoint => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                self.masm.emit_raw(|e| {
                    e.lsr_imm_w(SCRATCH1, ra, 16);
                    e.cmp_imm_w(SCRATCH1, 0x11);
                    e.cset(dst, Cond::LO);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::IsIsoControl => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let ra = self.gpr_for_read(a, SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                self.masm.emit_raw(|e| {
                    e.cmp_imm_w(ra, 0x1F);
                    e.cset(SCRATCH1, Cond::LS);
                    e.sub_imm_w(SCRATCH2, ra, 0x7F, false);
                    e.cmp_imm_w(SCRATCH2, 0x20);
                    e.cset(SCRATCH2, Cond::LS);
                    e.orr_w(dst, SCRATCH1, SCRATCH2);
                });
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::MathCall(mcall) => {
                let fn_addr = mcall.fn_ptr();
                if mcall.arity() == 1 {
                    let Some(&a) = inputs.first() else {
                        self.failed = true;
                        return;
                    };
                    let moves = [ParallelMove {
                        dst: CopyLoc::Fpr64(FpReg::D0),
                        src: self.value_copy_src(a),
                    }];
                    self.masm.emit_parallel_moves(&moves);
                } else {
                    let (Some(&a), Some(&b)) = (inputs.first(), inputs.get(1)) else {
                        self.failed = true;
                        return;
                    };
                    let moves = [
                        ParallelMove {
                            dst: CopyLoc::Fpr64(FpReg::D0),
                            src: self.value_copy_src(a),
                        },
                        ParallelMove {
                            dst: CopyLoc::Fpr64(FpReg::D1),
                            src: self.value_copy_src(b),
                        },
                    ];
                    self.masm.emit_parallel_moves(&moves);
                }
                self.emit_unconditional_call_with_oop_map(nid, fn_addr, false);
                self.finish_fpr_write(nid, FpReg::D0);
            }
            ScalarOp::RoundD | ScalarOp::RoundF => {
                let Some(&a) = inputs.first() else {
                    self.failed = true;
                    return;
                };
                let dbl = matches!(sop, ScalarOp::RoundD);
                let va = self.fpr_for_read(a, FP_SCRATCH0);
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                let slow_lbl = self.masm.new_label();
                let pos_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();

                // OpenJDK 25 `Math.round(float|double)` bit algorithm:
                // extract biased exponent, compute `shift = (bias_top - exp)`; if
                // `(shift as u32) > (31 | 63)` (`NaN`, `±Inf`, `|a| >= 2^{23|52}`, `±0`,
                // subnormals), fall back to `FCVTZS` (`(int)a` / `(long)a`), which on
                // AArch64 produces `0` for `NaN` and saturates to `MIN`/`MAX` on overflow.
                if dbl {
                    self.masm.emit_raw(|e| {
                        e.fmov_gp_from_d(SCRATCH0, va);
                        e.lsr_imm(SCRATCH1, SCRATCH0, 52);
                        let _ = e.and_imm_w(SCRATCH1, SCRATCH1, 0x7FF);
                    });
                    self.masm.mov_imm32(TargetRegs::IP0, 1074);
                    self.masm
                        .emit_raw(|e| e.sub_w(TargetRegs::IP0, TargetRegs::IP0, SCRATCH1));
                    self.masm.cmp_imm64(TargetRegs::IP0, 63);
                    self.masm.b_cond(Cond::HI, slow_lbl);

                    self.masm.emit_raw(|e| {
                        let _ = e.and_imm(SCRATCH1, SCRATCH0, 0x000F_FFFF_FFFF_FFFF);
                        let _ = e.orr_imm(SCRATCH1, SCRATCH1, 0x0010_0000_0000_0000);
                    });
                    self.masm.tbz(SCRATCH0, 63, pos_lbl);
                    self.masm.emit_raw(|e| e.neg(SCRATCH1, SCRATCH1));
                    self.masm.bind(pos_lbl);
                    self.masm.emit_raw(|e| {
                        e.asr(SCRATCH1, SCRATCH1, TargetRegs::IP0);
                        e.add_imm(SCRATCH1, SCRATCH1, 1, false);
                        e.asr_imm(dst, SCRATCH1, 1);
                    });
                } else {
                    self.masm.emit_raw(|e| {
                        e.fmov_w_from_s(SCRATCH0, va);
                        e.lsr_imm_w(SCRATCH1, SCRATCH0, 23);
                        let _ = e.and_imm_w(SCRATCH1, SCRATCH1, 0xFF);
                    });
                    self.masm.mov_imm32(TargetRegs::IP0, 149);
                    self.masm
                        .emit_raw(|e| e.sub_w(TargetRegs::IP0, TargetRegs::IP0, SCRATCH1));
                    self.masm.cmp_imm64(TargetRegs::IP0, 31);
                    self.masm.b_cond(Cond::HI, slow_lbl);

                    self.masm.emit_raw(|e| {
                        let _ = e.and_imm_w(SCRATCH1, SCRATCH0, 0x007F_FFFF);
                        let _ = e.orr_imm_w(SCRATCH1, SCRATCH1, 0x0080_0000);
                    });
                    self.masm.tbz(SCRATCH0, 31, pos_lbl);
                    self.masm.emit_raw(|e| e.neg_w(SCRATCH1, SCRATCH1));
                    self.masm.bind(pos_lbl);
                    self.masm.emit_raw(|e| {
                        e.asr_w(SCRATCH1, SCRATCH1, TargetRegs::IP0);
                        e.add_imm_w(SCRATCH1, SCRATCH1, 1, false);
                        e.asr_imm_w(dst, SCRATCH1, 1);
                    });
                }
                self.masm.b(done_lbl);

                self.masm.bind(slow_lbl);
                self.masm.emit_raw(|e| {
                    if dbl {
                        e.fcvtzs_x_d(dst, va);
                    } else {
                        e.fcvtzs_w_s(dst, va);
                    }
                });
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
            }
            ScalarOp::CompressI | ScalarOp::CompressL | ScalarOp::ExpandI | ScalarOp::ExpandL => {
                // Rare opt-in scalar ops: decline cleanly to single-pass if encountered.
                self.failed = true;
            }
        }
    }

    fn lower_array_load(
        &mut self,
        nid: NodeId,
        kind: MemKind,
        inputs: &[NodeId],
        node_pc: Option<usize>,
    ) {
        let (Some(&arr_id), Some(&idx_id)) = (inputs.get(2), inputs.get(3)) else {
            self.failed = true;
            return;
        };
        let bci = node_pc.unwrap_or(0);
        let r_arr = self.gpr_for_read(arr_id, SCRATCH0);
        let r_idx = self.gpr_for_read(idx_id, SCRATCH1);
        let proven_load = self.graph.nodes.get(nid as usize).is_some_and(|n| {
            crate::ir_lower::const_array_load_cannot_deopt(self.graph, n)
                || crate::ir_lower::masked_array_load_cannot_deopt(self.graph, n)
        });

        if !proven_load && !self.is_proven_non_null_base(nid, arr_id) {
            let pad = self.push_cold_deopt(bci, DeoptReason::NullCheck, DeoptAction::Reinterpret);
            self.masm.cbz(r_arr, pad);
        }
        if !proven_load && !self.check_elim.bounds_elided(nid) {
            let pad =
                self.push_cold_deopt(bci, DeoptReason::BoundsCheck, DeoptAction::Reinterpret);
            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH2, r_arr, ARRAY_LENGTH_OFFSET as i32);
            self.masm.cmp_rr(r_idx, SCRATCH2, true);
            self.masm.b_cond(Cond::HS, pad);
        }

        match kind {
            MemKind::Float | MemKind::Double => {
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm
                    .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                let is_f32 = kind == MemKind::Float;
                self.masm.emit_raw(|e| {
                    if is_f32 {
                        e.ldr_s_reg_sxtw_lsl2(vd, SCRATCH2, r_idx);
                    } else {
                        e.ldr_d_reg_sxtw_lsl3(vd, SCRATCH2, r_idx);
                    }
                });
                self.finish_fpr_write(nid, vd);
            }
            MemKind::Ref => {
                if narrow_oops_enabled() {
                    if self.helpers.aaload == 0 {
                        self.failed = true;
                        return;
                    }
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                    self.emit_cold_or_inline_aaload_call(nid, r_arr, r_idx, dst, node_pc);
                    self.finish_gpr_write(nid, dst);
                    return;
                }
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                let zgc_armed = self.direct_helpers.zgc_read_barrier_armed_addr;
                if zgc_armed == 0 && !cratonvm_types::jit_tlab_registration_required() {
                    self.masm
                        .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.ldr_x_reg_sxtw_lsl3(dst, SCRATCH2, r_idx);
                    });
                } else if zgc_armed != 0 && self.helpers.aaload != 0 {
                    let slow = self.masm.new_label();
                    let done = self.masm.new_label();
                    self.masm.mov_imm64(TargetRegs::IP0, zgc_armed as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cbnz_w(TargetRegs::IP1, slow);
                    self.masm
                        .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.ldr_x_reg_sxtw_lsl3(dst, SCRATCH2, r_idx);
                    });
                    self.masm.b(done);
                    self.masm.bind(slow);
                    self.emit_cold_or_inline_aaload_call(nid, r_arr, r_idx, dst, node_pc);
                    self.masm.bind(done);
                } else if self.helpers.aaload != 0 {
                    self.emit_cold_or_inline_aaload_call(nid, r_arr, r_idx, dst, node_pc);
                } else {
                    self.failed = true;
                    return;
                }
                self.finish_gpr_write(nid, dst);
            }
            _ => {
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                self.masm
                    .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| match kind {
                    MemKind::Byte => e.ldrsb_x_reg_sxtw(dst, SCRATCH2, r_idx),
                    MemKind::Short => e.ldrsh_x_reg_sxtw_lsl1(dst, SCRATCH2, r_idx),
                    MemKind::Char => e.ldrh_reg_sxtw_lsl1(dst, SCRATCH2, r_idx),
                    MemKind::Int => e.ldrsw_reg_sxtw_lsl2(dst, SCRATCH2, r_idx),
                    MemKind::Long => e.ldr_x_reg_sxtw_lsl3(dst, SCRATCH2, r_idx),
                    _ => {}
                });
                self.finish_gpr_write(nid, dst);
            }
        }
    }

    fn emit_cold_or_inline_aaload_call(
        &mut self,
        nid: NodeId,
        r_arr: Reg,
        r_idx: Reg,
        dst: Reg,
        node_pc: Option<usize>,
    ) {
        // Save live caller-saved + Ref registers around `helpers.aaload(vm, arr, idx)`!
        let moves = [
            ParallelMove {
                dst: CopyLoc::Gpr(SCRATCH0),
                src: CopySrc::Loc(CopyLoc::Gpr(r_arr)),
            },
            ParallelMove {
                dst: CopyLoc::Gpr(SCRATCH1),
                src: CopySrc::Loc(CopyLoc::Gpr(r_idx)),
            },
        ];
        self.masm.emit_parallel_moves(&moves);
        self.emit_guarded_helper_call(
            nid,
            self.helpers.aaload,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                CopySrc::Loc(CopyLoc::Gpr(SCRATCH0)),
                CopySrc::Loc(CopyLoc::Gpr(SCRATCH1)),
            ],
            Some(dst),
            node_pc,
            IrType::Ref,
            true,
        );
    }

    fn lower_array_store(
        &mut self,
        nid: NodeId,
        kind: MemKind,
        inputs: &[NodeId],
        node_pc: Option<usize>,
    ) {
        if inputs.len() < 5 {
            self.failed = true;
            return;
        }
        let (arr_id, idx_id, val_id) = (inputs[2], inputs[3], inputs[4]);
        let bci = node_pc.unwrap_or(0);
        let r_arr = self.gpr_for_read(arr_id, SCRATCH0);
        let r_idx = self.gpr_for_read(idx_id, SCRATCH1);
        let proven_store = self.graph.nodes.get(nid as usize).is_some_and(|n| {
            kind != MemKind::Ref
                && (crate::ir_lower::const_array_bounds_proven(self.graph, n)
                    || (crate::ir_optimize::mask_guard_elide_enabled()
                        && crate::ir_optimize::mask_guard_proves_access(self.graph, n)))
        });

        if !proven_store && !self.is_proven_non_null_base(nid, arr_id) {
            let pad = self.push_cold_deopt(bci, DeoptReason::NullCheck, DeoptAction::Reinterpret);
            self.masm.cbz(r_arr, pad);
        }
        if !proven_store && !self.check_elim.bounds_elided(nid) {
            let pad =
                self.push_cold_deopt(bci, DeoptReason::BoundsCheck, DeoptAction::Reinterpret);
            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH2, r_arr, ARRAY_LENGTH_OFFSET as i32);
            self.masm.cmp_rr(r_idx, SCRATCH2, true);
            self.masm.b_cond(Cond::HS, pad);
        }

        match kind {
            MemKind::Float | MemKind::Double => {
                let vv = self.fpr_for_read(val_id, FP_SCRATCH0);
                self.masm
                    .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                let is_f32 = kind == MemKind::Float;
                self.masm.emit_raw(|e| {
                    if is_f32 {
                        e.str_s_reg_sxtw_lsl2(vv, SCRATCH2, r_idx);
                    } else {
                        e.str_d_reg_sxtw_lsl3(vv, SCRATCH2, r_idx);
                    }
                });
            }
            MemKind::Byte => {
                // Fast path: when storing constant `0` or `1` (where `val & 1 == val` identically
                // for both `byte[]` and `boolean[]`), or when `nid` is proven to be a `byte[]`
                // access (`byte_array_nodes`), skip the 6-instruction `mark_word` boolean check!
                let cval = self.const_i64(val_id);
                if cval == Some(0) {
                    self.masm
                        .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.strb_reg_sxtw(XZR, TargetRegs::IP0, r_idx);
                    });
                } else if cval == Some(1) || self.graph.byte_array_nodes.contains(&nid) {
                    let rv = self.gpr_for_read(val_id, SCRATCH2);
                    self.masm
                        .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.strb_reg_sxtw(rv, TargetRegs::IP0, r_idx);
                    });
                } else {
                    // Note: `bastore` serves BOTH `byte[]` and `boolean[]` (JVMS §6.5
                    // masks `value & 1` for `boolean[]`!); only mask a real `boolean[]`.
                    self.load_value_into_gpr(val_id, SCRATCH2);
                    self.cmp_prim_array_tag(r_arr, "[Z", TargetRegs::IP0, TargetRegs::IP1);
                    let store_lbl = self.masm.new_label();
                    self.masm.b_cond(Cond::NE, store_lbl);
                    self.masm.emit_raw(|e| {
                        let _ = e.and_imm_w(SCRATCH2, SCRATCH2, 1);
                    });
                    self.masm.bind(store_lbl);
                    self.masm
                        .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                    self.masm.emit_raw(|e| {
                        e.strb_reg_sxtw(SCRATCH2, TargetRegs::IP0, r_idx);
                    });
                }
            }
            MemKind::Short | MemKind::Char => {
                let rv = self.gpr_for_read(val_id, SCRATCH2);
                self.masm
                    .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.strh_reg_sxtw_lsl1(rv, TargetRegs::IP0, r_idx);
                });
            }
            MemKind::Int => {
                let rv = self.gpr_for_read(val_id, SCRATCH2);
                self.masm
                    .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.str_w_reg_sxtw_lsl2(rv, TargetRegs::IP0, r_idx);
                });
            }
            MemKind::Long => {
                let rv = self.gpr_for_read(val_id, SCRATCH2);
                self.masm
                    .add_imm64(TargetRegs::IP0, r_arr, ARRAY_DATA_OFFSET as i64);
                self.masm.emit_raw(|e| {
                    e.str_x_reg_sxtw_lsl3(rv, TargetRegs::IP0, r_idx);
                });
            }
            MemKind::Ref => {
                if self.helpers.aastore == 0 {
                    self.failed = true;
                    return;
                }
                if !narrow_oops_enabled() && !cratonvm_types::jit_tlab_registration_required() {
                    if let Some(g) =
                        crate::ir_g1_edge_filter::g1_edge_filter_geom(self.direct_helpers)
                    {
                        if self.helpers.ref_store_pre_gate != 0
                            && self.helpers.g1_post_write_barrier != 0
                        {
                            let slow_lbl = self.masm.new_label();
                            let store_ok_lbl = self.masm.new_label();
                            let done_lbl = self.masm.new_label();

                            // SATB concurrent-marking pre-gate (`0` = inactive -> fast path!).
                            self.masm.mov_imm64(
                                TargetRegs::IP0,
                                self.helpers.ref_store_pre_gate as u64,
                            );
                            self.masm.ldr_gp(
                                GpMemWidth::B8U,
                                TargetRegs::IP1,
                                TargetRegs::IP0,
                                0,
                            );
                            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

                            if self.const_i64(val_id) == Some(0) {
                                self.masm.add_imm64(
                                    TargetRegs::IP0,
                                    r_arr,
                                    ARRAY_DATA_OFFSET as i64,
                                );
                                self.masm.emit_raw(|e| {
                                    e.str_x_reg_sxtw_lsl3(XZR, TargetRegs::IP0, r_idx);
                                });
                                self.masm.b(done_lbl);
                            } else {
                                let r_val = self.gpr_for_read(val_id, SCRATCH2);
                                let cov_proven = crate::ir_lower::aastore_covariance_known_safe(
                                    self.graph, arr_id, val_id,
                                );
                                if !cov_proven {
                                    // `null` is assignable to every reference array.
                                    self.masm.cbz(r_val, store_ok_lbl);
                                    // Verify `r_arr` is a 1D reference array (`mark_word & 0x00FF_FFFF`).
                                    let ref_1d_mark = cratonvm_types::ObjectHeader::new(
                                        cratonvm_types::ClassId::new(0),
                                        cratonvm_types::ObjectKind::Array,
                                        cratonvm_types::ArrayElementType::Reference,
                                        0,
                                        1,
                                    )
                                    .mark_word
                                    .load(std::sync::atomic::Ordering::Relaxed);
                                    self.masm.ldr_gp(
                                        GpMemWidth::W32U,
                                        TargetRegs::IP0,
                                        r_arr,
                                        MARK_WORD_OFFSET as i32,
                                    );
                                    self.masm.emit_raw(|e| {
                                        let _ = e.and_imm_w(
                                            TargetRegs::IP0,
                                            TargetRegs::IP0,
                                            0x00FF_FFFF,
                                        );
                                    });
                                    self.masm.mov_imm32(
                                        TargetRegs::IP1,
                                        (ref_1d_mark & 0x00FF_FFFF) as i32,
                                    );
                                    self.masm
                                        .cmp_rr(TargetRegs::IP0, TargetRegs::IP1, true);
                                    self.masm.b_cond(Cond::NE, slow_lbl);

                                    // Load reference array's component `ClassId` `[r_arr + 0]`.
                                    self.masm
                                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, r_arr, 0);
                                    let col_opt = crate::ir_collection_layouts_current();
                                    if let Some(obj_cid) = col_opt
                                        .and_then(|l| l.object_class_id)
                                        .filter(|&id| id != 0)
                                    {
                                        self.masm
                                            .cmp_imm_w_any(TargetRegs::IP0, obj_cid as i32);
                                        self.masm.b_cond(Cond::EQ, store_ok_lbl);
                                    }
                                    if let Some(obj_arr_cid) =
                                        col_opt.map(|l| l.object_array_class_id).filter(|&id| id != 0)
                                    {
                                        self.masm
                                            .cmp_imm_w_any(TargetRegs::IP0, obj_arr_cid as i32);
                                        self.masm.b_cond(Cond::EQ, store_ok_lbl);
                                    }
                                    // `comp_cid == 0` on a 1D reference array (`ref_1d_mark`) is
                                    // `Object[]` (inline TLAB `new Object[n]`; see
                                    // `reference_array_component_is_object` in `typecheck.rs`).
                                    self.masm.cbz_w(TargetRegs::IP0, store_ok_lbl);
                                    self.masm.cmp_imm_w_any(
                                        TargetRegs::IP0,
                                        cratonvm_types::AUTOBOX_CLASS_ID.as_u32() as i32,
                                    );
                                    self.masm.b_cond(Cond::EQ, slow_lbl);
                                    self.masm.ldr_gp(
                                        GpMemWidth::B8U,
                                        TargetRegs::IP1,
                                        r_val,
                                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as i32,
                                    );
                                    self.masm.emit_raw(|e| {
                                        let _ = e.and_imm_w(
                                            TargetRegs::IP1,
                                            TargetRegs::IP1,
                                            u32::from(cratonvm_types::KIND_TAG_BYTE_MASK),
                                        );
                                    });
                                    self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                                    self.masm
                                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, r_val, 0);
                                    self.masm
                                        .cmp_rr(TargetRegs::IP1, TargetRegs::IP0, true);
                                    self.masm.b_cond(Cond::EQ, store_ok_lbl);
                                    if let Some(disp_cell) =
                                        crate::ir_lower::typecheck_display_cell(self.direct_helpers)
                                    {
                                        self.masm.tbnz(TargetRegs::IP0, 31, slow_lbl);
                                        self.masm.cbz_w(TargetRegs::IP1, slow_lbl);
                                        self.masm.tbnz(TargetRegs::IP1, 31, slow_lbl);
                                        self.masm.mov_imm64(SCRATCH1, disp_cell as u64);
                                        self.masm
                                            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, 0);
                                        self.masm.cbz(SCRATCH1, slow_lbl);
                                        self.masm
                                            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
                                        self.masm
                                            .cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
                                        self.masm.b_cond(Cond::HS, slow_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl(SCRATCH1, SCRATCH1, TargetRegs::IP1, 3);
                                        });
                                        self.masm
                                            .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, 8);
                                        self.masm.cbz(SCRATCH1, slow_lbl);
                                        self.masm
                                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, r_arr, 0);
                                        self.masm
                                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl(
                                                TargetRegs::IP0,
                                                TargetRegs::IP1,
                                                TargetRegs::IP0,
                                                32,
                                            );
                                        });
                                        let super_loop_lbl = self.masm.new_label();
                                        let super_done_lbl = self.masm.new_label();
                                        let iface_loop_lbl = self.masm.new_label();
                                        self.masm.bind(super_loop_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl_w(
                                                TargetRegs::IP1,
                                                XZR,
                                                TargetRegs::IP0,
                                                0,
                                            );
                                        });
                                        self.masm.cbz_w(TargetRegs::IP1, super_done_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.ldr_w_reg_lsl2(
                                                TargetRegs::IP1,
                                                SCRATCH1,
                                                TargetRegs::IP1,
                                            );
                                            e.sub_lsr(
                                                TargetRegs::IP1,
                                                TargetRegs::IP1,
                                                TargetRegs::IP0,
                                                32,
                                            );
                                        });
                                        self.masm.cbz(TargetRegs::IP1, store_ok_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.sub_imm(
                                                TargetRegs::IP0,
                                                TargetRegs::IP0,
                                                1,
                                                false,
                                            );
                                        });
                                        self.masm.b(super_loop_lbl);

                                        self.masm.bind(super_done_lbl);
                                        self.masm
                                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl(SCRATCH1, SCRATCH1, TargetRegs::IP1, 2);
                                        });
                                        self.masm.add_imm64(SCRATCH1, SCRATCH1, 4);
                                        self.masm
                                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, SCRATCH1, 0);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl(
                                                TargetRegs::IP0,
                                                TargetRegs::IP1,
                                                TargetRegs::IP0,
                                                0,
                                            );
                                        });
                                        self.masm.bind(iface_loop_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.add_lsl_w(
                                                TargetRegs::IP1,
                                                XZR,
                                                TargetRegs::IP0,
                                                0,
                                            );
                                        });
                                        self.masm.cbz_w(TargetRegs::IP1, slow_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.ldr_w_reg_lsl2(
                                                TargetRegs::IP1,
                                                SCRATCH1,
                                                TargetRegs::IP1,
                                            );
                                            e.sub_lsr(
                                                TargetRegs::IP1,
                                                TargetRegs::IP1,
                                                TargetRegs::IP0,
                                                32,
                                            );
                                        });
                                        self.masm.cbz(TargetRegs::IP1, store_ok_lbl);
                                        self.masm.emit_raw(|e| {
                                            e.sub_imm(
                                                TargetRegs::IP0,
                                                TargetRegs::IP0,
                                                1,
                                                false,
                                            );
                                        });
                                        self.masm.b(iface_loop_lbl);
                                    }
                                    self.masm.b(slow_lbl);
                                }

                                self.masm.bind(store_ok_lbl);
                                let r_idx = self.gpr_for_read(idx_id, SCRATCH1);
                                self.masm.add_imm64(
                                    TargetRegs::IP0,
                                    r_arr,
                                    ARRAY_DATA_OFFSET as i64,
                                );
                                self.masm.emit_raw(|e| {
                                    e.str_x_reg_sxtw_lsl3(r_val, TargetRegs::IP0, r_idx);
                                });
                                // `r_idx` (`SCRATCH1`) is dead after the store; move `r_val` off
                                // `SCRATCH2` so `emit_g1_post_barrier_screen` (`SCRATCH2 = h_off`)
                                // never aliases `r_val` when `val_id` was spilled!
                                let r_bar_val = if r_val == SCRATCH2 && r_arr != SCRATCH1 {
                                    self.masm.mov_rr(SCRATCH1, SCRATCH2);
                                    SCRATCH1
                                } else {
                                    r_val
                                };
                                self.emit_g1_post_barrier_filtered(
                                    nid, arr_id, val_id, r_arr, r_bar_val, &g, node_pc, done_lbl,
                                );
                            }

                            self.masm.bind(slow_lbl);
                            self.emit_aastore_helper_call(nid, arr_id, idx_id, val_id, node_pc);
                            self.masm.bind(done_lbl);
                            return;
                        }
                    }
                }
                self.emit_aastore_helper_call(nid, arr_id, idx_id, val_id, node_pc);
            }
        }
    }

    fn emit_aastore_helper_call(
        &mut self,
        nid: NodeId,
        arr_id: NodeId,
        idx_id: NodeId,
        val_id: NodeId,
        node_pc: Option<usize>,
    ) {
        self.emit_guarded_helper_call(
            nid,
            self.helpers.aastore,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                self.value_copy_src(arr_id),
                self.value_copy_src(idx_id),
                self.value_copy_src(val_id),
            ],
            None,
            node_pc,
            IrType::Void,
            false,
        );
        // Note: `jit_aastore` sets pending exception (`ArrayStoreException`) on
        // failure; check via `dispatch_threw` if wired!
        if self.helpers.dispatch_threw != 0 {
            self.emit_guarded_helper_call(
                nid,
                self.helpers.dispatch_threw,
                &[],
                Some(SCRATCH0),
                node_pc,
                IrType::Int,
                false,
            );
            let ok = self.masm.new_label();
            self.masm.cbz_w(SCRATCH0, ok);
            self.emit_raise_call_exc_exit(node_pc);
            self.masm.bind(ok);
        }
    }

    /// Shared AArch64 G1 post-write barrier fast screen:
    /// 1. `r_val == 0` -> skip (`done_lbl`).
    /// 2. Same G1 region (`((r_holder - base) ^ (r_val - base)) >> shift == 0`) -> skip.
    /// 3. Active TLAB Eden region match -> skip.
    /// 4. Arena bounds check (`(h_off | v_off) < regions_len`) -> outside jumps to `barrier_lbl`.
    /// 5. Baked `G1OwnedYoung` young-holder check (1 L1 byte load) -> young holder skips!
    /// 6. Inline `G1JitEdgeFilter` hit check (`cards_base[card] == card_dirty`,
    ///    `starts_base[card] <= block_off`, and `entries[dst] == (epoch << 32) | (src + 1)`) ->
    ///    already-recorded Old/Humongous -> Young edge skips the C helper call!
    /// Preserves `r_holder` and `r_val` on every path, and preserves `SCRATCH2` via `FP_SCRATCH0`
    /// (`D30`) when `preserve_scratch2` is `true`!
    fn emit_g1_post_barrier_screen(
        &mut self,
        r_holder: Reg,
        r_val: Reg,
        g: &crate::ir_g1_edge_filter::G1EdgeFilterGeom,
        preserve_scratch2: bool,
        done_lbl: MasmLabel,
        barrier_lbl: MasmLabel,
    ) {
        self.masm.cbz(r_val, done_lbl);

        let hit_lbl = if preserve_scratch2 {
            self.masm
                .emit_raw(|e| e.fmov_d_from_gp(FP_SCRATCH0, SCRATCH2));
            self.masm.new_label()
        } else {
            done_lbl
        };
        let miss_lbl = if preserve_scratch2 {
            self.masm.new_label()
        } else {
            barrier_lbl
        };

        // Subtract `g.arena_base` from both pointers (`IP1 = v_off` first, then `SCRATCH2 = h_off`).
        self.masm.mov_imm64(TargetRegs::IP0, g.arena_base as u64);
        self.masm.emit_raw(|e| {
            e.sub(TargetRegs::IP1, r_val, TargetRegs::IP0);
            e.sub(SCRATCH2, r_holder, TargetRegs::IP0);
            e.eor(TargetRegs::IP0, SCRATCH2, TargetRegs::IP1);
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, g.region_shift);
        });
        self.masm.cbz(TargetRegs::IP0, hit_lbl);

        // Fast TLAB-region young-holder skip using only `IP0` (keeps `SCRATCH2 = h_off`, `IP1 = v_off`!).
        if self.alloc.uses_thread_reg
            && self.helpers.tlab_cursor_offset_in_thread != self.helpers.tlab_end_offset_in_thread
        {
            let no_tlab_lbl = self.masm.new_label();
            let end_off = self.helpers.tlab_end_offset_in_thread as i32;
            self.masm.cbz(THREAD_REG, no_tlab_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
            self.masm.cbz(TargetRegs::IP0, no_tlab_lbl);
            self.masm.emit_raw(|e| {
                e.sub_imm(TargetRegs::IP0, TargetRegs::IP0, 8, false);
                e.eor(TargetRegs::IP0, TargetRegs::IP0, r_holder);
                e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, g.region_shift);
            });
            self.masm.cbz(TargetRegs::IP0, hit_lbl);
            self.masm.bind(no_tlab_lbl);
        }

        // Verify both `h_off` and `v_off` lie inside `[0, g.regions_len)`.
        if g.regions_len.is_power_of_two() {
            let log2 = u8::try_from(g.regions_len.trailing_zeros()).unwrap_or(63);
            self.masm.emit_raw(|e| {
                e.orr(TargetRegs::IP0, SCRATCH2, TargetRegs::IP1);
                e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, log2);
            });
            self.masm.cbnz(TargetRegs::IP0, miss_lbl);
        } else {
            self.masm
                .mov_imm64(TargetRegs::IP0, g.regions_len as u64);
            self.masm
                .emit_raw(|e| e.cmp(SCRATCH2, TargetRegs::IP0));
            self.masm.b_cond(Cond::HS, miss_lbl);
            self.masm
                .emit_raw(|e| e.cmp(TargetRegs::IP1, TargetRegs::IP0));
            self.masm.b_cond(Cond::HS, miss_lbl);
        }

        // Baked `G1OwnedYoung` young-holder skip (single L1 byte load; `src_region < count` already proven!).
        let owned_young = {
            let t = &cratonvm_types::jit_g1_young::JIT_G1_YOUNG.words;
            let shift_idx = cratonvm_types::jit_g1_young::W_SHIFT;
            let mut w = [0usize; 8];
            w[shift_idx] = t[shift_idx].load(std::sync::atomic::Ordering::Acquire);
            for (i, word) in w.iter_mut().enumerate().filter(|&(i, _)| i != shift_idx) {
                *word = t[i].load(std::sync::atomic::Ordering::Acquire);
            }
            crate::ir_g1_edge_filter::G1OwnedYoung::from_table(g, &w)
        };
        if let Some(y) = owned_young.filter(|y| y.type_offset >= 0 && y.type_offset <= 4095) {
            self.masm
                .emit_raw(|e| e.lsr_imm(TargetRegs::IP0, SCRATCH2, g.region_shift));
            if y.stride == 1 {
                // `IP0 = src_region`
            } else if (y.stride as u32).is_power_of_two() {
                let sh = y.stride.trailing_zeros() as u8;
                self.masm
                    .emit_raw(|e| e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, sh));
            } else {
                self.masm.mov_imm64(TargetRegs::IP1, y.stride as u64);
                self.masm
                    .emit_raw(|e| e.mul(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1));
            }
            self.masm.mov_imm64(TargetRegs::IP1, y.regions as u64);
            self.masm
                .emit_raw(|e| e.add(TargetRegs::IP0, TargetRegs::IP1, TargetRegs::IP0));
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP0,
                TargetRegs::IP0,
                y.type_offset,
            );
            self.masm
                .emit_raw(|e| e.cmp_imm_w(TargetRegs::IP0, u16::from(y.young_max)));
            self.masm.b_cond(Cond::LS, hit_lbl);
        }

        // Inline `G1JitEdgeFilter` hit check for Old/Humongous -> Young edges (`SCRATCH2 = h_off`):
        // 1) `cards_base[card] == g.card_dirty`
        // 2) `starts_base[card] <= ((h_off & ((1 << card_shift) - 1)) >> block_grain_shift)`
        // 3) `entries[dst_region] == (epoch_mirror << 32) | (src_region + 1)`
        self.masm.mov_imm64(TargetRegs::IP1, g.cards_base as u64);
        self.masm.emit_raw(|e| {
            e.lsr_imm(TargetRegs::IP0, SCRATCH2, g.card_shift);
            e.add(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0);
        });
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP1, 0);
        self.masm
            .emit_raw(|e| e.cmp_imm_w(TargetRegs::IP1, u16::from(g.card_dirty)));
        self.masm.b_cond(Cond::NE, miss_lbl);

        self.masm.mov_imm64(TargetRegs::IP1, g.starts_base as u64);
        self.masm
            .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP1, 0);
        let card_mask = (1u64 << g.card_shift) - 1;
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP0, SCRATCH2, card_mask);
            e.lsr_imm(TargetRegs::IP0, TargetRegs::IP0, g.block_grain_shift);
            e.cmp_w(TargetRegs::IP1, TargetRegs::IP0);
        });
        self.masm.b_cond(Cond::HI, miss_lbl);

        self.masm.emit_raw(|e| {
            e.sub(TargetRegs::IP1, r_val, r_holder);
            e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2);
            e.lsr_imm(TargetRegs::IP1, TargetRegs::IP1, g.region_shift);
            e.lsr_imm(SCRATCH2, SCRATCH2, g.region_shift);
            e.add_imm(SCRATCH2, SCRATCH2, 1, false);
        });
        self.masm.mov_imm64(TargetRegs::IP0, g.filter as u64);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 0);
        self.masm.emit_raw(|e| {
            e.lsl_imm(TargetRegs::IP0, TargetRegs::IP0, 32);
            e.orr(SCRATCH2, SCRATCH2, TargetRegs::IP0);
        });
        self.masm.mov_imm64(TargetRegs::IP0, g.entries as u64);
        self.masm
            .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1));
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::EQ, hit_lbl);

        if preserve_scratch2 {
            self.masm.bind(miss_lbl);
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(SCRATCH2, FP_SCRATCH0));
            self.masm.b(barrier_lbl);

            self.masm.bind(hit_lbl);
            self.masm
                .emit_raw(|e| e.fmov_gp_from_d(SCRATCH2, FP_SCRATCH0));
            self.masm.b(done_lbl);
        }
    }

    /// Emit G1 post-write barrier screen (`null` skip + `arena_base`-adjusted
    /// same-region skip + `G1OwnedYoung` young-holder skip + `G1JitEdgeFilter`
    /// remembered-set hit skip), calling `helpers.g1_post_write_barrier` only on
    /// unrecorded Old/Humongous -> Young stores!
    #[allow(clippy::too_many_arguments)]
    fn emit_g1_post_barrier_filtered(
        &mut self,
        nid: NodeId,
        holder_id: NodeId,
        val_id: NodeId,
        r_holder: Reg,
        r_val: Reg,
        g: &crate::ir_g1_edge_filter::G1EdgeFilterGeom,
        node_pc: Option<usize>,
        done_lbl: MasmLabel,
    ) {
        let barrier_lbl = self.masm.new_label();
        self.emit_g1_post_barrier_screen(r_holder, r_val, g, false, done_lbl, barrier_lbl);

        self.masm.bind(barrier_lbl);
        self.emit_guarded_helper_call(
            nid,
            self.helpers.g1_post_write_barrier,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                self.value_copy_src(holder_id),
                self.value_copy_src(val_id),
            ],
            None,
            node_pc,
            IrType::Void,
            false,
        );
        self.masm.b(done_lbl);
    }

    /// Inline G1 post-write barrier taking raw scratch registers `(r_holder, r_val)`
    /// (for collection call prefixes where `holder` / `val` are internal heap nodes
    /// such as `map.table` or a freshly TLAB-allocated `HashMap$Node`).
    /// `jit_g1_post_write_barrier` never allocates or safepoints (`access.rs`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_g1_post_barrier_regs(
        &mut self,
        nid: NodeId,
        r_holder: Reg,
        r_val: Reg,
        g: &crate::ir_g1_edge_filter::G1EdgeFilterGeom,
        preserve_reg: Option<Reg>,
        node_pc: Option<usize>,
        done_lbl: MasmLabel,
    ) {
        let barrier_lbl = self.masm.new_label();
        self.emit_g1_post_barrier_screen(
            r_holder,
            r_val,
            g,
            preserve_reg == Some(SCRATCH2),
            done_lbl,
            barrier_lbl,
        );

        self.masm.bind(barrier_lbl);
        let save_off = if preserve_reg.is_some() && self.alloc.call_args_base_off > 0 {
            self.alloc.call_args_base_off
        } else {
            0
        };
        if let Some(pr) = preserve_reg {
            if save_off > 0 {
                self.masm
                    .str_gp(GpMemWidth::X64, pr, TargetRegs::FP, -save_off);
                if let Ok(off16) = i16::try_from(save_off) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
        }
        self.emit_guarded_helper_call(
            nid,
            self.helpers.g1_post_write_barrier,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                CopySrc::Loc(CopyLoc::Gpr(r_holder)),
                CopySrc::Loc(CopyLoc::Gpr(r_val)),
            ],
            None,
            node_pc,
            IrType::Void,
            false,
        );
        self.staged_ref_call_arg_offs.clear();
        if let Some(pr) = preserve_reg {
            if save_off > 0 {
                self.masm
                    .ldr_gp(GpMemWidth::X64, pr, TargetRegs::FP, -save_off);
                self.masm
                    .str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, -save_off);
            }
        }
        self.masm.b(done_lbl);
    }

    pub(super) fn emit_layout_epoch_guard(&mut self, slow_lbl: MasmLabel) {
        if self.layout_epoch_checked_in_block {
            return;
        }
        let (addr, expected) = cratonvm_types::layout_replace_epoch_guard();
        if !addr.is_null() {
            let expected = crate::compile_baked_layout_epoch(expected);
            self.masm.mov_imm64(TargetRegs::IP0, addr as usize as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm32(TargetRegs::IP1, expected as i32);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.layout_epoch_checked_in_block = true;
        }
    }

    pub(super) fn resolve_compact_row(
        &self,
        nid: NodeId,
        idx_id: NodeId,
        pc: Option<usize>,
        is_ref: bool,
    ) -> Option<(u32, bool, u8)> {
        if is_ref && pc.is_some_and(|p| self.graph.referent_load_pcs.contains(&p)) {
            let valid_load = self.graph.nodes.get(nid as usize).is_some_and(|n| {
                matches!(n.op, Op::Load(_)) && n.bytecode_pc == pc
            });
            if !valid_load {
                return None;
            }
            if let Some(row) = self
                .graph
                .field_rows
                .get(&nid)
                .copied()
                .filter(|&(_, c_ref, tag)| c_ref && tag == b'L')
            {
                return Some(row);
            }
            let tbl_row = crate::ir::spliced_referent_row_from_table(self.direct_helpers);
            return (tbl_row > 0).then(|| (tbl_row - 1, true, b'L'));
        }
        if let Some(&row) = self.graph.field_rows.get(&nid) {
            if row.1 == is_ref {
                return Some(row);
            }
        }
        if let Some(pc) = pc {
            let from_map = if self.graph.synthetic_field_access_pcs.contains(&pc) {
                self.graph
                    .field_row_pcs
                    .get(&nid)
                    .filter(|src| !self.graph.synthetic_field_access_pcs.contains(src))
                    .and_then(|&src| self.compact_fields.get(&(src, is_ref)).copied())
            } else {
                self.compact_fields.get(&(pc, is_ref)).copied()
            };
            if from_map.is_some() {
                return from_map;
            }
        }
        // Fallback for spliced / hoisted field accesses: resolve directly from
        // `Graph::field_decl_class` + constant `field_idx` against the registered
        // compact layout!
        if !cratonvm_types::compact_ref_fields_enabled() && is_ref {
            return None;
        }
        let &decl_cid = self.graph.field_decl_class.get(&nid)?;
        let fidx = self.const_i64(idx_id).filter(|&i| i >= 0 && i < 4096)? as usize;
        let (disp, storage) = cratonvm_types::compact_field_disp_storage(decl_cid, fidx)?;
        if storage.is_reference() != is_ref {
            return None;
        }
        if is_ref && storage.size_runtime() != 8 {
            return None;
        }
        let tag = match storage {
            cratonvm_types::FieldStorageKind::Reference => b'L',
            cratonvm_types::FieldStorageKind::Boolean => b'Z',
            cratonvm_types::FieldStorageKind::Byte => b'B',
            cratonvm_types::FieldStorageKind::Char => b'C',
            cratonvm_types::FieldStorageKind::Short => b'S',
            cratonvm_types::FieldStorageKind::Int => b'I',
            cratonvm_types::FieldStorageKind::Float => b'F',
            cratonvm_types::FieldStorageKind::Long => b'J',
            cratonvm_types::FieldStorageKind::Double => b'D',
        };
        u32::try_from(disp).ok().map(|off| (off, is_ref, tag))
    }

    fn lower_field_load(
        &mut self,
        nid: NodeId,
        kind: MemKind,
        inputs: &[NodeId],
        node_pc: Option<usize>,
        is_volatile: bool,
    ) {
        if inputs.len() < 4 || self.helpers.getfield == 0 {
            self.failed = true;
            return;
        }
        let (base_id, idx_id) = (inputs[2], inputs[3]);
        let ty = self.graph.nodes[nid as usize].ty;
        let is_ref = ty == IrType::Ref;
        let bci = node_pc.unwrap_or(0);

        let r_base = self.gpr_for_read(base_id, SCRATCH0);
        let proven_store = self
            .graph
            .nodes
            .get(nid as usize)
            .is_some_and(|n| crate::ir_lower::store_cannot_deopt(self.graph, n));
        let null_elided = proven_store || self.is_proven_non_null_base(nid, base_id);
        if null_elided {
            crate::ir_evidence::note(crate::ir_evidence::Transform::GuardElided);
        } else if self.helpers.getfield == 0 {
            let pad = self.push_cold_deopt(bci, DeoptReason::NullCheck, DeoptAction::Reinterpret);
            self.masm.cbz(r_base, pad);
        }

        let is_referent =
            is_ref && node_pc.is_some_and(|pc| self.graph.referent_load_pcs.contains(&pc));
        let compare_only = is_ref && self.graph.no_keepalive_referent_loads.contains(&nid);
        let zgc_ref_gate_addr = if is_referent || compare_only {
            self.direct_helpers.zgc_referent_gate_state_addr
        } else {
            0
        };
        let gate_may_arm = (is_referent || compare_only)
            && zgc_ref_gate_addr == 0
            && self.direct_helpers.referent_gate_may_arm();
        let referent_admitted = (!is_referent || self.helpers.ref_store_pre_gate != 0)
            && !crate::ir_lower::referent_read_owes_the_checked_helper(
                gate_may_arm,
                is_referent,
                compare_only,
                false,
            );
        let field_idx_const = self.const_i64(idx_id);
        let can_inline = referent_admitted
            && !(is_ref && narrow_oops_enabled())
            && field_idx_const.is_some_and(|fi| fi >= 0 && fi < 4096)
            && !(is_ref
                && cratonvm_types::jit_tlab_registration_required()
                && self.direct_helpers.zgc_read_barrier_armed_addr == 0);

        if can_inline {
            let field_idx = field_idx_const.unwrap_or(0) as usize;
            let row = self.resolve_compact_row(nid, idx_id, node_pc, is_ref);
            let slow_lbl = self.masm.new_label();
            let legacy_lbl = self.masm.new_label();
            let done_lbl = self.masm.new_label();

            if !null_elided && self.helpers.getfield != 0 {
                self.masm.cbz(r_base, slow_lbl);
            }

            // ZGC read-barrier gate for reference loads.
            if is_ref && self.direct_helpers.zgc_read_barrier_armed_addr != 0 {
                self.masm.mov_imm64(
                    TargetRegs::IP0,
                    self.direct_helpers.zgc_read_barrier_armed_addr as u64,
                );
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            }
            if zgc_ref_gate_addr != 0 {
                self.masm
                    .mov_imm64(TargetRegs::IP0, zgc_ref_gate_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
            }

            // Check `GC_FLAG_COMPACT` in `[r_base + GC_FLAGS_BYTE_OFFSET]`.
            self.masm
                .ldr_gp(GpMemWidth::B8U, SCRATCH1, r_base, GC_FLAGS_BYTE_OFFSET as i32);
            let compact_bit = GC_FLAG_COMPACT.trailing_zeros() as u8;
            let width_align = |tag: u8, t: IrType| -> usize {
                if matches!(t, IrType::Double | IrType::Long | IrType::Ref) {
                    8
                } else if matches!(t, IrType::Float) {
                    4
                } else {
                    match tag {
                        b'Z' | b'B' => 1,
                        b'C' | b'S' => 2,
                        b'J' | b'L' | b'[' => 8,
                        _ => 4,
                    }
                }
            };
            if let Some((c_off, _, type_tag)) = row.filter(|&(off, _, tag)| {
                off > 0 && (!is_volatile || (off as usize) % width_align(tag, ty) == 0)
            }) {
                self.masm.tbz(SCRATCH1, compact_bit, legacy_lbl);
                self.emit_layout_epoch_guard(slow_lbl);
                if is_referent {
                    // Load into `SCRATCH2` first so `r_base` remains intact if `dst == r_base`
                    // and the post-read SATB keep-alive gate takes `slow_lbl`!
                    self.masm.add_imm64(SCRATCH2, r_base, i64::from(c_off));
                    self.masm
                        .load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH2);
                    let gate_ok = self.masm.new_label();
                    self.masm.cbz(SCRATCH2, gate_ok);
                    self.masm
                        .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                    self.masm.bind(gate_ok);
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                    if dst != SCRATCH2 {
                        self.masm.mov_rr(dst, SCRATCH2);
                    }
                    self.finish_gpr_write(nid, dst);
                } else {
                    self.emit_compact_field_load_body(
                        nid, r_base, c_off as i32, type_tag, ty, is_volatile,
                    );
                }
                self.masm.b(done_lbl);
            } else {
                // No naturally-aligned compact row for this site; compact receiver takes `slow_lbl`, legacy reads inline!
                self.masm.tbnz(SCRATCH1, compact_bit, slow_lbl);
            }

            // Legacy 16-byte `Value` cell read at `HEADER_SIZE + field_idx * SLOT_SIZE`!
            self.masm.bind(legacy_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH1, r_base, NUM_SLOTS_OFFSET as i32);
            self.masm.cmp_imm64(SCRATCH1, field_idx as i64);
            self.masm.b_cond(Cond::LS, slow_lbl);
            let cell_off = (HEADER_SIZE + field_idx * SLOT_SIZE) as i32;
            if is_ref {
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    SCRATCH1,
                    r_base,
                    cell_off + FIELD_CELL_TAG_OFFSET as i32,
                );
                self.masm
                    .cmp_imm64(SCRATCH1, i64::from(FIELD_CELL_TAG_OBJECT));
                self.masm.b_cond(Cond::NE, slow_lbl);
                if is_referent {
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        SCRATCH2,
                        r_base,
                        cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    );
                    self.masm.full_fence();
                    let gate_ok = self.masm.new_label();
                    self.masm.cbz(SCRATCH2, gate_ok);
                    self.masm
                        .mov_imm64(TargetRegs::IP0, self.helpers.ref_store_pre_gate as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                    self.masm.bind(gate_ok);
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                    if dst != SCRATCH2 {
                        self.masm.mov_rr(dst, SCRATCH2);
                    }
                    self.finish_gpr_write(nid, dst);
                } else {
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        dst,
                        r_base,
                        cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    );
                    if is_volatile {
                        self.masm.full_fence();
                    }
                    self.finish_gpr_write(nid, dst);
                }
            } else if matches!(ty, IrType::Float | IrType::Double) {
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                if ty == IrType::Float {
                    self.masm.ldr_fp(
                        FpMemWidth::S32,
                        vd,
                        r_base,
                        cell_off + FIELD_CELL_PAYLOAD32_OFFSET as i32,
                    );
                } else {
                    self.masm.ldr_fp(
                        FpMemWidth::D64,
                        vd,
                        r_base,
                        cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    );
                }
                if is_volatile {
                    self.masm.full_fence();
                }
                self.finish_fpr_write(nid, vd);
            } else {
                let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                let (w, poff) = if ty == IrType::Long {
                    (GpMemWidth::X64, FIELD_CELL_PAYLOAD64_OFFSET as i32)
                } else {
                    (GpMemWidth::W32S, FIELD_CELL_PAYLOAD32_OFFSET as i32)
                };
                self.masm.ldr_gp(w, dst, r_base, cell_off + poff);
                if is_volatile {
                    self.masm.full_fence();
                }
                self.finish_gpr_write(nid, dst);
            }
            self.masm.b(done_lbl);

            // Cold helper fallback (`helpers.getfield(vm, base, field_idx)`).
            self.masm.bind(slow_lbl);
            self.emit_getfield_helper_call(nid, base_id, idx_id, ty, node_pc);
            self.masm.bind(done_lbl);
            let _ = kind;
            return;
        }

        self.emit_getfield_helper_call(nid, base_id, idx_id, ty, node_pc);
    }

    fn emit_compact_field_load_body(
        &mut self,
        nid: NodeId,
        r_base: Reg,
        c_off: i32,
        type_tag: u8,
        ty: IrType,
        is_volatile: bool,
    ) {
        if matches!(ty, IrType::Float | IrType::Double) {
            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
            if is_volatile {
                self.masm.add_imm64(SCRATCH2, r_base, i64::from(c_off));
                if ty == IrType::Float {
                    self.masm
                        .load_acquire(GpMemWidth::W32U, SCRATCH1, SCRATCH2);
                    self.masm.emit_raw(|e| e.fmov_s_from_w(vd, SCRATCH1));
                } else {
                    self.masm.load_acquire(GpMemWidth::X64, SCRATCH1, SCRATCH2);
                    self.masm.emit_raw(|e| e.fmov_d_from_gp(vd, SCRATCH1));
                }
            } else if ty == IrType::Float {
                self.masm.ldr_fp(FpMemWidth::S32, vd, r_base, c_off);
            } else {
                self.masm.ldr_fp(FpMemWidth::D64, vd, r_base, c_off);
            }
            self.finish_fpr_write(nid, vd);
        } else {
            let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
            let w = match type_tag {
                b'Z' => GpMemWidth::B8U,
                b'B' => GpMemWidth::B8S,
                b'C' => GpMemWidth::H16U,
                b'S' => GpMemWidth::H16S,
                b'J' | b'L' | b'[' => GpMemWidth::X64,
                _ => GpMemWidth::W32S,
            };
            if is_volatile {
                self.masm.add_imm64(SCRATCH2, r_base, i64::from(c_off));
                self.masm.load_acquire(w, dst, SCRATCH2);
            } else {
                self.masm.ldr_gp(w, dst, r_base, c_off);
            }
            self.finish_gpr_write(nid, dst);
        }
    }

    fn emit_getfield_helper_call(
        &mut self,
        nid: NodeId,
        base_id: NodeId,
        idx_id: NodeId,
        ty: IrType,
        node_pc: Option<usize>,
    ) {
        let no_keepalive = if self.graph.no_keepalive_referent_loads.contains(&nid) {
            cratonvm_jit_api::GETFIELD_NO_KEEPALIVE
        } else {
            0
        };
        let proven_oop = self
            .graph
            .nodes
            .get(base_id as usize)
            .is_some_and(|n| n.ty == IrType::Ref);
        let idx_src = match self.const_i64(idx_id).and_then(|fi| u32::try_from(fi).ok()) {
            Some(slot) => CopySrc::Const64(
                (cratonvm_jit_api::getfield_index_arg(slot, ty == IrType::Ref, proven_oop, 0)
                    | no_keepalive) as i64,
            ),
            None => self.value_copy_src(idx_id),
        };
        self.emit_guarded_helper_call(
            nid,
            self.helpers.getfield,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                self.value_copy_src(base_id),
                idx_src,
            ],
            Some(SCRATCH0),
            node_pc,
            ty,
            true,
        );
        if matches!(ty, IrType::Float) {
            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
            self.masm.emit_raw(|e| e.fmov_s_from_w(vd, SCRATCH0));
            self.finish_fpr_write(nid, vd);
        } else if matches!(ty, IrType::Double) {
            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
            self.masm.emit_raw(|e| e.fmov_d_from_gp(vd, SCRATCH0));
            self.finish_fpr_write(nid, vd);
        } else {
            self.finish_gpr_write(nid, SCRATCH0);
        }
    }

    fn lower_field_store(
        &mut self,
        nid: NodeId,
        kind: MemKind,
        inputs: &[NodeId],
        node_pc: Option<usize>,
        is_volatile: bool,
    ) {
        if inputs.len() < 5 {
            self.failed = true;
            return;
        }
        let (base_id, idx_id, val_id) = (inputs[2], inputs[3], inputs[4]);
        let bci = node_pc.unwrap_or(0);
        let is_ref = kind == MemKind::Ref;

        // Elide redundant zero/null stores into a freshly allocated `Op::New` in the
        // same basic block when no call or store to `base_id` has intervened (`Op::New`
        // zeroes all payload bytes before `DMB ISHST`, and `helpers.new_object` returns
        // zeroed memory per JVMS §2.3).
        if !is_volatile && self.const_i64(val_id) == Some(0) {
            if matches!(
                self.graph.nodes.get(base_id as usize).map(|n| &n.op),
                Some(Op::New { .. })
            ) {
                if let (Some(&b_new), Some(&b_st)) = (
                    self.schedule.node_to_block.get(base_id as usize),
                    self.schedule.node_to_block.get(nid as usize),
                ) {
                    if b_new == b_st && b_st < self.schedule.blocks.len() {
                        let blk_nodes = &self.schedule.blocks[b_st].nodes;
                        if let (Some(p_new), Some(p_st)) = (
                            blk_nodes.iter().position(|&x| x == base_id),
                            blk_nodes.iter().position(|&x| x == nid),
                        ) {
                            if p_new < p_st {
                                let clean = blk_nodes[p_new + 1..p_st].iter().all(|&mid| {
                                    let Some(mn) = self.graph.nodes.get(mid as usize) else {
                                        return false;
                                    };
                                    match mn.op {
                                        Op::Call { .. }
                                        | Op::IndyBridge { .. }
                                        | Op::MonitorEnter
                                        | Op::MonitorExit => {
                                            false
                                        }
                                        Op::Store(_) => {
                                            mn.inputs.get(2) != Some(&base_id)
                                                || mn.inputs.get(3) != Some(&idx_id)
                                        }
                                        _ => true,
                                    }
                                });
                                if clean {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }

        let r_base = self.gpr_for_read(base_id, SCRATCH0);
        let proven_store = self
            .graph
            .nodes
            .get(nid as usize)
            .is_some_and(|n| crate::ir_lower::store_cannot_deopt(self.graph, n));
        if !proven_store && !self.is_proven_non_null_base(nid, base_id) {
            let pad = self.push_cold_deopt(bci, DeoptReason::NullCheck, DeoptAction::Reinterpret);
            self.masm.cbz(r_base, pad);
        }

        // Fast inline compact primitive `putfield`!
        let field_idx_const = self.const_i64(idx_id);
        if !is_ref && field_idx_const.is_some_and(|fi| fi >= 0 && fi < 4096) {
            let store_align = |tag: u8| -> usize {
                if kind == MemKind::Double || tag == b'J' {
                    8
                } else if kind == MemKind::Float {
                    4
                } else {
                    match tag {
                        b'Z' | b'B' => 1,
                        b'C' | b'S' => 2,
                        _ => 4,
                    }
                }
            };
            if let Some((c_off, false, type_tag)) = self
                .resolve_compact_row(nid, idx_id, node_pc, false)
                .filter(|&(off, _, tag)| off > 0 && (!is_volatile || (off as usize) % store_align(tag) == 0))
            {
                let slow_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.emit_layout_epoch_guard(slow_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, SCRATCH1, r_base, GC_FLAGS_BYTE_OFFSET as i32);
                self.masm
                    .tbz(SCRATCH1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);

                if matches!(kind, MemKind::Float | MemKind::Double) {
                    let vv = self.fpr_for_read(val_id, FP_SCRATCH0);
                    if is_volatile {
                        self.masm.add_imm64(SCRATCH2, r_base, i64::from(c_off));
                        if kind == MemKind::Float {
                            self.masm.emit_raw(|e| e.fmov_w_from_s(SCRATCH1, vv));
                            self.masm
                                .store_release(GpMemWidth::W32U, SCRATCH1, SCRATCH2);
                        } else {
                            self.masm.emit_raw(|e| e.fmov_gp_from_d(SCRATCH1, vv));
                            self.masm.store_release(GpMemWidth::X64, SCRATCH1, SCRATCH2);
                        }
                    } else if kind == MemKind::Float {
                        self.masm
                            .str_fp(FpMemWidth::S32, vv, r_base, c_off as i32);
                    } else {
                        self.masm
                            .str_fp(FpMemWidth::D64, vv, r_base, c_off as i32);
                    }
                } else {
                    let rv = self.gpr_for_read(val_id, SCRATCH1);
                    let w = match type_tag {
                        b'Z' | b'B' => GpMemWidth::B8U,
                        b'C' | b'S' => GpMemWidth::H16U,
                        b'J' => GpMemWidth::X64,
                        _ => GpMemWidth::W32U,
                    };
                    if is_volatile {
                        self.masm.add_imm64(SCRATCH2, r_base, i64::from(c_off));
                        self.masm.store_release(w, rv, SCRATCH2);
                    } else {
                        self.masm.str_gp(w, rv, r_base, c_off as i32);
                    }
                }
                self.masm.b(done_lbl);
                self.masm.bind(slow_lbl);
                self.emit_putfield_prim_helper(nid, kind, base_id, idx_id, val_id, node_pc);
                self.masm.bind(done_lbl);
                return;
            }
        }

        // Fast inline G1 / Generational reference `putfield` on compact receiver!
        if is_ref
            && !narrow_oops_enabled()
            && !cratonvm_types::jit_tlab_registration_required()
        {
            let g1_geom = crate::ir_g1_edge_filter::g1_edge_filter_geom(&self.direct_helpers);
            if let (Some(g), Some((c_off, true, tag))) = (
                g1_geom,
                self.resolve_compact_row(nid, idx_id, node_pc, true).filter(|&(off, _, t)| {
                    off > 0 && matches!(t, b'L' | b'[') && (!is_volatile || (off as usize) % 8 == 0)
                }),
            ) {
                if self.helpers.ref_store_pre_gate != 0
                    && self.helpers.g1_post_write_barrier != 0
                    && self.helpers.putfield_object != 0
                {
                    let _ = tag;
                    let slow_lbl = self.masm.new_label();
                    let done_lbl = self.masm.new_label();

                    let _ = base_id;
                    let fresh_new_eden = self.g1_eden_fresh_stores.contains(&nid);
                    if !fresh_new_eden {
                        self.emit_layout_epoch_guard(slow_lbl);
                    }
                    self.masm.ldr_gp(
                        GpMemWidth::B8U,
                        SCRATCH1,
                        r_base,
                        GC_FLAGS_BYTE_OFFSET as i32,
                    );
                    self.masm
                        .tbz(SCRATCH1, GC_FLAG_COMPACT.trailing_zeros() as u8, slow_lbl);

                    // Check SATB active gate (`0` = concurrent mark inactive -> fast path!).
                    if !fresh_new_eden {
                        self.masm.mov_imm64(
                            TargetRegs::IP0,
                            self.helpers.ref_store_pre_gate as u64,
                        );
                        self.masm
                            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                        self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);
                    }

                    // Store `val` into `[r_base + c_off]` (release + StoreLoad fence when volatile).
                    if self.const_i64(val_id) == Some(0) {
                        if is_volatile {
                            self.masm.add_imm64(SCRATCH2, r_base, c_off as i64);
                            self.masm.store_release(GpMemWidth::X64, XZR, SCRATCH2);
                            self.masm.full_fence();
                        } else {
                            self.masm
                                .str_gp(GpMemWidth::X64, XZR, r_base, c_off as i32);
                        }
                        self.masm.b(done_lbl);
                    } else {
                        let r_val = self.gpr_for_read(val_id, SCRATCH1);
                        if is_volatile {
                            self.masm.add_imm64(SCRATCH2, r_base, c_off as i64);
                            self.masm.store_release(GpMemWidth::X64, r_val, SCRATCH2);
                            self.masm.full_fence();
                        } else {
                            self.masm
                                .str_gp(GpMemWidth::X64, r_val, r_base, c_off as i32);
                        }
                        if fresh_new_eden {
                            self.masm.b(done_lbl);
                        } else {
                            self.emit_g1_post_barrier_filtered(
                                nid, base_id, val_id, r_base, r_val, &g, node_pc, done_lbl,
                            );
                        }
                    }

                    self.masm.bind(slow_lbl);
                    self.emit_putfield_ref_helper(nid, base_id, idx_id, val_id, node_pc);
                    self.masm.bind(done_lbl);
                    return;
                }
            }
        }

        if is_ref {
            self.emit_putfield_ref_helper(nid, base_id, idx_id, val_id, node_pc);
        } else {
            self.emit_putfield_prim_helper(nid, kind, base_id, idx_id, val_id, node_pc);
        }
    }

    fn emit_putfield_ref_helper(
        &mut self,
        nid: NodeId,
        base_id: NodeId,
        idx_id: NodeId,
        val_id: NodeId,
        node_pc: Option<usize>,
    ) {
        if self.helpers.putfield_object == 0 {
            self.failed = true;
            return;
        }
        self.emit_guarded_helper_call(
            nid,
            self.helpers.putfield_object,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                self.value_copy_src(base_id),
                self.value_copy_src(idx_id),
                self.value_copy_src(val_id),
            ],
            None,
            node_pc,
            IrType::Void,
            false,
        );
    }

    fn emit_putfield_prim_helper(
        &mut self,
        nid: NodeId,
        kind: MemKind,
        base_id: NodeId,
        idx_id: NodeId,
        val_id: NodeId,
        node_pc: Option<usize>,
    ) {
        // Note from `jit-api/src/helpers_abi.rs`:
        // `putfield_int/long`: `(obj, field_idx, val)` in X0, X1, X2.
        // `putfield_float/double`: `putfield_float` / `putfield_double` take `(i64, i64, i64)` raw bits in X0, X1, X2!
        let helper = match kind {
            MemKind::Long => self.helpers.putfield_long,
            MemKind::Float => self.helpers.putfield_float,
            MemKind::Double => self.helpers.putfield_double,
            _ => self.helpers.putfield_int,
        };
        if helper == 0 {
            self.failed = true;
            return;
        }
        self.load_value_into_gpr(val_id, SCRATCH2);
        self.emit_guarded_helper_call(
            nid,
            helper,
            &[
                self.value_copy_src(base_id),
                self.value_copy_src(idx_id),
                CopySrc::Loc(CopyLoc::Gpr(SCRATCH2)),
            ],
            None,
            node_pc,
            IrType::Void,
            false,
        );
    }

    fn lower_load_static(
        &mut self,
        nid: NodeId,
        class_id: u32,
        field_index: u32,
        type_tag: u8,
        is_volatile: bool,
    ) {
        let ty = self.graph.nodes[nid as usize].ty;
        let is_ref = ty == IrType::Ref;
        // Fast inline static cell load when class is already initialized at compile time
        // and no ZGC read barrier is needed!
        let can_inline_static = !(is_ref && narrow_oops_enabled())
            && !(is_ref && cratonvm_types::jit_tlab_registration_required());
        if can_inline_static {
            if let Some(base_cell_addr) = self
                .direct_helpers
                .resolve_static_base(class_id, field_index as usize)
            {
                let slow_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                self.masm.mov_imm64(SCRATCH0, base_cell_addr as u64);
                self.masm.ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, 0);
                self.masm.cbz(SCRATCH0, slow_lbl);
                let cell_off = (field_index as usize * SLOT_SIZE) as i32;
                if is_ref {
                    self.masm.ldr_gp(
                        GpMemWidth::W32U,
                        SCRATCH1,
                        SCRATCH0,
                        cell_off + FIELD_CELL_TAG_OFFSET as i32,
                    );
                    self.masm
                        .cmp_imm64(SCRATCH1, i64::from(FIELD_CELL_TAG_OBJECT));
                    self.masm.b_cond(Cond::NE, slow_lbl);
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                    self.masm.ldr_gp(
                        GpMemWidth::X64,
                        dst,
                        SCRATCH0,
                        cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
                    );
                    if is_volatile {
                        self.masm.full_fence();
                    }
                    self.finish_gpr_write(nid, dst);
                } else if matches!(ty, IrType::Float | IrType::Double) {
                    let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                    let poff = if ty == IrType::Float {
                        FIELD_CELL_PAYLOAD32_OFFSET as i32
                    } else {
                        FIELD_CELL_PAYLOAD64_OFFSET as i32
                    };
                    if ty == IrType::Float {
                        self.masm.ldr_fp(FpMemWidth::S32, vd, SCRATCH0, cell_off + poff);
                    } else {
                        self.masm.ldr_fp(FpMemWidth::D64, vd, SCRATCH0, cell_off + poff);
                    }
                    if is_volatile {
                        self.masm.full_fence();
                    }
                    self.finish_fpr_write(nid, vd);
                } else {
                    let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
                    let (w, poff) = match type_tag {
                        b'J' => (GpMemWidth::X64, FIELD_CELL_PAYLOAD64_OFFSET as i32),
                        _ => (GpMemWidth::W32S, FIELD_CELL_PAYLOAD32_OFFSET as i32),
                    };
                    self.masm.ldr_gp(w, dst, SCRATCH0, cell_off + poff);
                    if is_volatile {
                        self.masm.full_fence();
                    }
                    self.finish_gpr_write(nid, dst);
                }
                self.masm.b(done_lbl);
                self.masm.bind(slow_lbl);
                self.emit_getstatic_helper(nid, class_id, field_index, ty);
                self.masm.bind(done_lbl);
                return;
            }
        }
        self.emit_getstatic_helper(nid, class_id, field_index, ty);
    }

    fn emit_getstatic_helper(
        &mut self,
        nid: NodeId,
        class_id: u32,
        field_index: u32,
        ty: IrType,
    ) {
        if self.helpers.getstatic == 0 {
            self.failed = true;
            return;
        }
        let node_pc = self.graph.nodes[nid as usize].bytecode_pc;
        self.static_init_classes.push(class_id);
        self.emit_guarded_helper_call(
            nid,
            self.helpers.getstatic,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                CopySrc::Const64(i64::from(class_id)),
                CopySrc::Const64(i64::from(field_index)),
            ],
            Some(SCRATCH0),
            node_pc,
            ty,
            true,
        );
        if ty == IrType::Float {
            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
            self.masm.emit_raw(|e| e.fmov_s_from_w(vd, SCRATCH0));
            self.finish_fpr_write(nid, vd);
        } else if ty == IrType::Double {
            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
            self.masm.emit_raw(|e| e.fmov_d_from_gp(vd, SCRATCH0));
            self.finish_fpr_write(nid, vd);
        } else {
            self.finish_gpr_write(nid, SCRATCH0);
        }
    }

    fn lower_store_static(
        &mut self,
        nid: NodeId,
        class_id: u32,
        field_index: u32,
        type_tag: u8,
        is_volatile: bool,
        inputs: &[NodeId],
    ) {
        let Some(&val_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let helper = match type_tag {
            b'L' | b'[' => self.helpers.putstatic_object,
            b'J' => self.helpers.putstatic_long,
            b'F' => self.helpers.putstatic_float,
            b'D' => self.helpers.putstatic_double,
            _ => self.helpers.putstatic_int,
        };
        if helper == 0 {
            self.failed = true;
            return;
        }
        let node_pc = self.graph.nodes[nid as usize].bytecode_pc;
        self.static_init_classes.push(class_id);
        self.load_value_into_gpr(val_id, SCRATCH2);
        let moves = [
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X0),
                src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
            },
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X1),
                src: CopySrc::Const64(i64::from(class_id)),
            },
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X2),
                src: CopySrc::Const64(i64::from(field_index)),
            },
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X3),
                src: CopySrc::Loc(CopyLoc::Gpr(SCRATCH2)),
            },
        ];
        self.masm.emit_parallel_moves(&moves);
        self.emit_unconditional_call_with_oop_map(nid, helper, false);
        self.emit_check_sentinel_exception(Reg::X0, IrType::Int, node_pc);
        if is_volatile {
            self.masm.full_fence();
        }
    }

    fn lower_unbox(
        &mut self,
        nid: NodeId,
        op: UnboxOp,
        class_id: u32,
        inputs: &[NodeId],
        node_pc: Option<usize>,
    ) {
        let bci = node_pc.unwrap_or(0);
        match op {
            UnboxOp::SessionPrecheck => {
                self.lower_session_precheck_a64(nid, inputs);
                return;
            }
            UnboxOp::ArenaCacheEntry => {
                self.lower_arena_cache_entry_a64(nid, inputs);
                return;
            }
            UnboxOp::ArenaCacheBase => {
                self.lower_arena_cache_base_a64(nid, inputs);
                return;
            }
            UnboxOp::ScopedGet { .. } | UnboxOp::ScopedPut { .. } => {
                self.lower_scoped_raw_a64(nid, op, inputs, bci);
                return;
            }
            UnboxOp::AtomicIntGetAndIncrement
            | UnboxOp::AtomicIntIncrementAndGet
            | UnboxOp::AtomicIntDecrementAndGet
            | UnboxOp::AtomicLongGetAndAdd => {
                self.lower_atomic_rmw_unbox_a64(nid, op, class_id, inputs, bci);
                return;
            }
            _ => {}
        }

        // Guarded slot-0 / field unbox for `Integer.intValue`, `Long.longValue`,
        // `AtomicInteger.get`, `AtomicLong.get`, `FieldInt`, `FieldLong`, `FieldBool`, `FieldRef`.
        let Some(&obj_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let (slot_idx, is_wide, is_bool, is_ref, is_volatile_load) = match op {
            UnboxOp::IntValue => (0usize, false, false, false, false),
            UnboxOp::LongValue => (0usize, true, false, false, false),
            UnboxOp::AtomicIntGet => (0usize, false, false, false, true),
            UnboxOp::AtomicLongGet => (0usize, true, false, false, true),
            UnboxOp::FieldInt(s) => (usize::from(s), false, false, false, true),
            UnboxOp::FieldLong(s) => (usize::from(s), true, false, false, true),
            UnboxOp::FieldBool(s) => (usize::from(s), false, true, false, true),
            UnboxOp::FieldRef(s) => {
                if narrow_oops_enabled() || cratonvm_types::jit_tlab_registration_required() {
                    self.failed = true;
                    return;
                }
                (usize::from(s), true, false, true, true)
            }
            _ => {
                self.failed = true;
                return;
            }
        };

        let compact_off: Option<i32> =
            cratonvm_types::field_layout::with_current_class_layout(class_id, |l| {
                l.field_disps
                    .get(slot_idx)
                    .copied()
                    .and_then(|d| i32::try_from(d).ok())
            })
            .flatten();

        let r_obj = self.gpr_for_read(obj_id, SCRATCH0);
        let deopt_pad = self.push_cold_deopt(bci, DeoptReason::ClassCheck, DeoptAction::Reinterpret);
        self.masm.cbz(r_obj, deopt_pad);
        // Check if `obj_id` is an `Op::CheckCast` that ALREADY verified the exact wrapper `class_id`!
        let checkcast_proved_exact = match self.graph.nodes.get(obj_id as usize).map(|n| &n.op) {
            Some(&Op::CheckCast { name_ptr, name_len })
                if name_ptr != 0 && name_len > 0 && name_len <= 256 =>
            {
                // SAFETY: `(name_ptr, name_len)` is a UTF-8 slice owned by the compile request.
                let bytes = unsafe { std::slice::from_raw_parts(name_ptr as *const u8, name_len) };
                match (op, std::str::from_utf8(bytes).ok()) {
                    (UnboxOp::IntValue, Some("java/lang/Integer")) => self
                        .direct_helpers
                        .integer_class_id()
                        .or_else(|| {
                            crate::ir_collection_layouts_current()
                                .and_then(|l| l.hash_map)
                                .map(|hm| hm.integer_class_id)
                                .filter(|&c| c != 0)
                        })
                        .is_some_and(|cid| cid == class_id),
                    (UnboxOp::LongValue, Some("java/lang/Long")) => self
                        .direct_helpers
                        .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_LONG)
                        .is_some_and(|cid| cid == class_id),
                    _ => false,
                }
            }
            _ => false,
        };
        // Single 64-bit header load `[r_obj + 0]` covers both `class_id` (bits [31:0])
        // and `GC_FLAG_COMPACT` (bits [63:56]).
        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
        self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
        if !checkcast_proved_exact {
            self.masm.cmp_imm_w_any(SCRATCH1, class_id as i32);
            self.masm.b_cond(Cond::NE, deopt_pad);
            self.emit_layout_epoch_guard(deopt_pad);
        }

        let legacy_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);

        let unbox_align = if is_bool {
            1usize
        } else if is_wide {
            8usize
        } else {
            4usize
        };
        if let Some(c_off) =
            compact_off.filter(|&off| !is_volatile_load || (off as usize) % unbox_align == 0)
        {
            self.masm.tbz(SCRATCH1, compact_hdr_bit, legacy_lbl);
            let w = if is_bool {
                GpMemWidth::B8U
            } else if is_wide {
                GpMemWidth::X64
            } else {
                GpMemWidth::W32S
            };
            if is_volatile_load {
                self.masm.add_imm64(SCRATCH2, r_obj, i64::from(c_off));
                self.masm.load_acquire(w, dst, SCRATCH2);
            } else {
                self.masm.ldr_gp(w, dst, r_obj, c_off);
            }
            self.masm.b(done_lbl);
        } else {
            self.masm.tbnz(SCRATCH1, compact_hdr_bit, deopt_pad);
        }

        self.masm.bind(legacy_lbl);
        let cell_off = (HEADER_SIZE + slot_idx * SLOT_SIZE) as i32;
        if is_ref {
            self.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH1,
                r_obj,
                cell_off + FIELD_CELL_TAG_OFFSET as i32,
            );
            self.masm
                .cmp_imm64(SCRATCH1, i64::from(FIELD_CELL_TAG_OBJECT));
            self.masm.b_cond(Cond::NE, deopt_pad);
            self.masm.ldr_gp(
                GpMemWidth::X64,
                dst,
                r_obj,
                cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
            );
        } else if is_wide {
            self.masm.ldr_gp(
                GpMemWidth::X64,
                dst,
                r_obj,
                cell_off + FIELD_CELL_PAYLOAD64_OFFSET as i32,
            );
        } else {
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                dst,
                r_obj,
                cell_off + FIELD_CELL_PAYLOAD32_OFFSET as i32,
            );
        }
        if is_volatile_load {
            self.masm.full_fence();
        }
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    pub(super) fn emit_layout_epoch_branch_only(&mut self, miss_lbl: MasmLabel) {
        if self.layout_epoch_checked_in_block {
            return;
        }
        let (addr, expected) = cratonvm_types::layout_replace_epoch_guard();
        if !addr.is_null() {
            let expected = crate::compile_baked_layout_epoch(expected);
            self.masm.mov_imm64(TargetRegs::IP0, addr as usize as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm32(TargetRegs::IP1, expected as i32);
            self.masm.b_cond(Cond::NE, miss_lbl);
        }
    }

    fn lower_atomic_rmw_unbox_a64(
        &mut self,
        nid: NodeId,
        op: UnboxOp,
        class_id: u32,
        inputs: &[NodeId],
        bci: usize,
    ) {
        let Some(&obj_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let is_wide = matches!(op, UnboxOp::AtomicLongGetAndAdd);
        let post_fixup: i32 = match op {
            UnboxOp::AtomicIntIncrementAndGet => 1,
            UnboxOp::AtomicIntDecrementAndGet => -1,
            _ => 0,
        };
        let align = if is_wide { 8usize } else { 4usize };
        let compact_off: Option<i32> =
            cratonvm_types::field_layout::with_current_class_layout(class_id, |l| {
                l.field_disps
                    .first()
                    .copied()
                    .and_then(|d| i32::try_from(d).ok())
            })
            .flatten()
            .filter(|&off| off >= 8 && (off as usize) % align == 0);
        let legacy_off = (HEADER_SIZE
            + if is_wide {
                FIELD_CELL_PAYLOAD64_OFFSET
            } else {
                FIELD_CELL_PAYLOAD32_OFFSET
            }) as i32;

        let r_obj = self.gpr_for_read(obj_id, SCRATCH0);
        let deopt_pad =
            self.push_cold_deopt(bci, DeoptReason::ClassCheck, DeoptAction::Reinterpret);
        self.masm.cbz(r_obj, deopt_pad);

        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
        self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
        self.masm.cmp_imm_w_any(SCRATCH1, class_id as i32);
        self.masm.b_cond(Cond::NE, deopt_pad);
        self.emit_layout_epoch_guard(deopt_pad);

        // Resolve field address into `SCRATCH2` (compact or legacy cell).
        if let Some(c_off) = compact_off {
            let legacy_lbl = self.masm.new_label();
            let have_addr = self.masm.new_label();
            self.masm.tbz(SCRATCH1, compact_hdr_bit, legacy_lbl);
            self.masm.add_imm64(SCRATCH2, r_obj, i64::from(c_off));
            self.masm.b(have_addr);
            self.masm.bind(legacy_lbl);
            self.masm.add_imm64(SCRATCH2, r_obj, i64::from(legacy_off));
            self.masm.bind(have_addr);
        } else {
            self.masm.tbnz(SCRATCH1, compact_hdr_bit, deopt_pad);
            self.masm.add_imm64(SCRATCH2, r_obj, i64::from(legacy_off));
        }

        // Load delta into `SCRATCH1` (preserving `SCRATCH2 = addr`).
        match op {
            UnboxOp::AtomicLongGetAndAdd => {
                let Some(&delta_id) = inputs.get(3) else {
                    self.failed = true;
                    return;
                };
                self.load_value_into_gpr(delta_id, SCRATCH1);
            }
            UnboxOp::AtomicIntDecrementAndGet => {
                self.masm.mov_imm32(SCRATCH1, -1);
            }
            _ => {
                self.masm.mov_imm32(SCRATCH1, 1);
            }
        }

        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
        let tmp_dst = if dst == SCRATCH2 || dst == SCRATCH1 {
            SCRATCH0
        } else {
            dst
        };
        if is_wide {
            self.masm.fetch_add64_seqcst(tmp_dst, SCRATCH2, SCRATCH1);
            if dst != tmp_dst {
                self.masm.mov_rr(dst, tmp_dst);
            }
        } else {
            self.masm.fetch_add32_seqcst(tmp_dst, SCRATCH2, SCRATCH1);
            if post_fixup != 0 {
                self.masm.add_imm32_sxt(dst, tmp_dst, post_fixup);
            } else if dst != tmp_dst {
                self.masm.mov_rr(dst, tmp_dst);
            }
        }
        self.finish_gpr_write(nid, dst);
    }

    fn emit_confined_row_branch_a64(
        &mut self,
        r_sess: Reg,
        row: crate::ir_lower::ScopedConfinedRow,
        thread_off: i32,
        pass_lbl: MasmLabel,
        miss_lbl: MasmLabel,
    ) {
        self.emit_layout_epoch_branch_only(miss_lbl);
        let legacy_lbl = self.masm.new_label();
        let have_lbl = self.masm.new_label();
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, r_sess, GC_FLAGS_BYTE_OFFSET as i32);
        self.masm
            .tbz(TargetRegs::IP0, GC_FLAG_COMPACT.trailing_zeros() as u8, legacy_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32S, SCRATCH1, r_sess, row.state_compact);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, r_sess, row.owner_compact);
        self.masm.b(have_lbl);

        self.masm.bind(legacy_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, r_sess, row.owner_legacy_tag);
        self.masm
            .cmp_imm64(TargetRegs::IP0, i64::from(FIELD_CELL_TAG_OBJECT));
        self.masm.b_cond(Cond::NE, miss_lbl);
        self.masm
            .ldr_gp(GpMemWidth::W32S, SCRATCH1, r_sess, row.state_legacy);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, r_sess, row.owner_legacy);

        self.masm.bind(have_lbl);
        if row.open == crate::ir_lower::ScopedSessionOpen::EqualsOne
            && crate::ir_lower::ir_scoped_noncloseable_model_fold_enabled()
        {
            let not_nc = self.masm.new_label();
            self.masm.cmp_imm32(
                SCRATCH1,
                i32::from(crate::ir_lower::SCOPED_MODEL_STATE_NONCLOSEABLE),
            );
            self.masm.b_cond(Cond::NE, not_nc);
            self.masm.cbz(SCRATCH2, pass_lbl);
            self.masm.bind(not_nc);
        }
        match row.open {
            crate::ir_lower::ScopedSessionOpen::EqualsOne => {
                self.masm.cmp_imm32(SCRATCH1, 1);
                self.masm.b_cond(Cond::NE, miss_lbl);
            }
            crate::ir_lower::ScopedSessionOpen::NonNegative => {
                self.masm.tbnz(SCRATCH1, 31, miss_lbl);
            }
        }
        if !self.alloc.uses_thread_reg {
            self.masm.b(miss_lbl);
            return;
        }
        self.masm.cbz(THREAD_REG, miss_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, thread_off);
        self.masm.cbz(TargetRegs::IP0, miss_lbl);
        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
        self.masm.b_cond(Cond::EQ, pass_lbl);
        self.masm.b(miss_lbl);
    }

    fn lower_session_precheck_a64(&mut self, nid: NodeId, inputs: &[NodeId]) {
        let Some(&sess_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        self.load_value_into_gpr(sess_id, SCRATCH0);
        let pass_lbl = self.masm.new_label();
        let keep_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        self.masm.cbz(SCRATCH0, keep_lbl);
        let admitted = crate::ir_lower::scoped_session_never_closing_class_ids(self.direct_helpers);
        let (confined, thread_off) = crate::ir_lower::scoped_session_confined_rows_for_thread(
            self.direct_helpers,
            self.alloc.uses_thread_reg,
        );
        if !admitted.is_empty() || !confined.is_empty() {
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
            for &cid in &admitted {
                self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                self.masm.b_cond(Cond::EQ, pass_lbl);
            }
            for row in confined.iter().copied().filter(|r| !r.shared_only) {
                let next_lbl = self.masm.new_label();
                self.masm.cmp_imm_w_any(SCRATCH1, row.class_id as i32);
                self.masm.b_cond(Cond::NE, next_lbl);
                self.emit_confined_row_branch_a64(SCRATCH0, row, thread_off, pass_lbl, keep_lbl);
                self.masm.bind(next_lbl);
                self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
            }
        }

        self.masm.bind(keep_lbl);
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        if dst != SCRATCH0 {
            self.masm.mov_rr(dst, SCRATCH0);
        }
        self.masm.b(done_lbl);

        self.masm.bind(pass_lbl);
        self.masm.mov_imm64(dst, 0);
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    fn lower_arena_cache_entry_a64(&mut self, nid: NodeId, inputs: &[NodeId]) {
        let (Some(&min_id), Some(&span_id), Some(&sess_id)) =
            (inputs.get(2), inputs.get(3), inputs.get(4))
        else {
            self.failed = true;
            return;
        };
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        let Some(table) = crate::ir_lower::scoped_arena_jit_table(self.direct_helpers) else {
            self.masm.mov_imm64(dst, 0);
            self.finish_gpr_write(nid, dst);
            return;
        };

        let miss_lbl = self.masm.new_label();
        let raw_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();
        let real = crate::ir_lower::scoped_arena_real_pointers();

        let r_sess = self.gpr_for_read(sess_id, SCRATCH0);
        self.masm.cbnz(r_sess, miss_lbl);
        self.load_value_into_gpr(min_id, SCRATCH0);
        self.masm.cmp_imm64(SCRATCH0, 0);
        self.masm.b_cond(Cond::LE, miss_lbl);
        self.masm
            .tbz(SCRATCH0, 62, if real { raw_lbl } else { miss_lbl });

        let index_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_INDEX_BITS) - 1;
        let offset_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT) - 1;
        // `SCRATCH1 = table + (((min >> 30) & index_mask) << 5)`.
        self.masm.emit_raw(|e| {
            e.lsr_imm(SCRATCH1, SCRATCH0, crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT as u8);
            let _ = e.and_imm(SCRATCH1, SCRATCH1, index_mask);
            e.lsl_imm(SCRATCH1, SCRATCH1, crate::ir_lower::SCOPED_ARENA_ENTRY_SHIFT as u8);
        });
        self.masm.mov_imm64(TargetRegs::IP0, table);
        self.masm
            .emit_raw(|e| e.add(SCRATCH1, SCRATCH1, TargetRegs::IP0));

        // Key check 1 (`LDAR`): `(min & !offset_mask) == [SCRATCH1 + 0]`.
        const _: () = assert!(crate::ir_lower::SCOPED_ARENA_KEY_OFFSET == 0);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP0, SCRATCH0, !offset_mask);
        });
        self.masm
            .acquire_load(OrderedWidth::X64, TargetRegs::IP1, SCRATCH1);
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::NE, miss_lbl);

        // Bounds check: `(min & offset_mask) + span <= [SCRATCH1 + 8]`.
        let r_span = self.gpr_for_read(span_id, SCRATCH2);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP0, SCRATCH0, offset_mask);
            e.add(TargetRegs::IP0, TargetRegs::IP0, r_span);
        });
        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP1,
            SCRATCH1,
            crate::ir_lower::SCOPED_ARENA_LEN_OFFSET as i32,
        );
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::HI, miss_lbl);

        // Key check 2 (ordered after `len` read via `DMB ISHLD`): `(min & !offset_mask) == [SCRATCH1 + 0]`.
        self.masm.load_load_fence();
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP0, SCRATCH0, !offset_mask);
        });
        self.masm.ldr_gp(
            GpMemWidth::X64,
            TargetRegs::IP1,
            SCRATCH1,
            crate::ir_lower::SCOPED_ARENA_KEY_OFFSET as i32,
        );
        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
        self.masm.b_cond(Cond::NE, miss_lbl);

        self.masm.mov_rr(dst, SCRATCH1);
        self.masm.b(done_lbl);

        if real {
            self.masm.bind(raw_lbl);
            self.masm
                .mov_imm32(dst, crate::ir_lower::ARENA_CACHE_RAW_HIT);
            self.masm.b(done_lbl);
        }

        self.masm.bind(miss_lbl);
        self.masm.mov_imm64(dst, 0);
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    fn lower_arena_cache_base_a64(&mut self, nid: NodeId, inputs: &[NodeId]) {
        let (Some(&entry_id), Some(&min_id)) = (inputs.get(2), inputs.get(3)) else {
            self.failed = true;
            return;
        };
        self.load_value_into_gpr(entry_id, SCRATCH0);
        self.load_value_into_gpr(min_id, SCRATCH1);
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        let zero_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        self.masm.cbz(SCRATCH0, zero_lbl);
        if crate::ir_lower::scoped_arena_real_pointers() {
            let slotted_lbl = self.masm.new_label();
            self.masm.cmp_imm64(
                SCRATCH0,
                i64::from(crate::ir_lower::ARENA_CACHE_RAW_HIT),
            );
            self.masm.b_cond(Cond::NE, slotted_lbl);
            self.masm.mov_rr(dst, SCRATCH1);
            self.masm.b(done_lbl);
            self.masm.bind(slotted_lbl);
        }

        let offset_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT) - 1;
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH2,
            SCRATCH0,
            crate::ir_lower::SCOPED_ARENA_PTR_OFFSET as i32,
        );
        // Order `ptr` load before per-iteration `[entry + KEY]` re-checks in the loop body!
        self.masm.load_load_fence();
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(TargetRegs::IP0, SCRATCH1, offset_mask);
            e.add(dst, SCRATCH2, TargetRegs::IP0);
        });
        self.masm.b(done_lbl);

        self.masm.bind(zero_lbl);
        self.masm.mov_imm64(dst, 0);
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    fn emit_scoped_byte_swap_a64(
        &mut self,
        width: u8,
        reg: Reg,
        order_input: Option<NodeId>,
        order_const: Option<bool>,
    ) {
        if order_const == Some(false) || !matches!(width, 2 | 4 | 8) {
            return;
        }
        let Some(order_id) = order_input else {
            return;
        };
        let skip_lbl = if order_const.is_none() {
            let lbl = self.masm.new_label();
            let r_ord = self.gpr_for_read(order_id, TargetRegs::IP1);
            self.masm.cbz_w(r_ord, lbl);
            Some(lbl)
        } else {
            None
        };
        match width {
            2 => self.masm.bswap16_w(reg, reg),
            4 => self.masm.bswap32_w(reg, reg),
            _ => self.masm.bswap64(reg, reg),
        }
        if let Some(lbl) = skip_lbl {
            self.masm.bind(lbl);
        }
    }

    fn emit_scoped_access_at_scratch0(
        &mut self,
        nid: NodeId,
        width: u8,
        signed: bool,
        put_value: Option<NodeId>,
        order_input: Option<NodeId>,
        order_const: Option<bool>,
    ) {
        if let Some(val_id) = put_value {
            self.load_value_into_gpr(val_id, SCRATCH1);
            self.emit_scoped_byte_swap_a64(width, SCRATCH1, order_input, order_const);
            let w = match width {
                1 => GpMemWidth::B8U,
                2 => GpMemWidth::H16U,
                4 => GpMemWidth::W32U,
                _ => GpMemWidth::X64,
            };
            self.masm.str_gp(w, SCRATCH1, SCRATCH0, 0);
            return;
        }

        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);
        // Load runtime `bigEndian` flag (if non-const) BEFORE overwriting `dst` (in case
        // `dst` were ever read, though SSA prevents it, and so `SCRATCH0` is dead after `ldr_gp`).
        let runtime_ord = if order_const.is_none() && matches!(width, 2 | 4 | 8) {
            order_input.map(|oid| {
                self.load_value_into_gpr(oid, SCRATCH2);
                SCRATCH2
            })
        } else {
            None
        };
        let work = if runtime_ord == Some(dst) {
            SCRATCH1
        } else {
            dst
        };
        match width {
            1 => {
                let w = if signed {
                    GpMemWidth::B8S
                } else {
                    GpMemWidth::B8U
                };
                self.masm.ldr_gp(w, work, SCRATCH0, 0);
            }
            2 => {
                self.masm.ldr_gp(GpMemWidth::H16U, work, SCRATCH0, 0);
            }
            4 => {
                self.masm.ldr_gp(GpMemWidth::W32S, work, SCRATCH0, 0);
            }
            _ => {
                self.masm.ldr_gp(GpMemWidth::X64, work, SCRATCH0, 0);
            }
        }
        if order_const == Some(true) && matches!(width, 2 | 4 | 8) {
            match width {
                2 => self.masm.bswap16_w(work, work),
                4 => self.masm.bswap32_w(work, work),
                _ => self.masm.bswap64(work, work),
            }
        } else if let Some(r_ord) = runtime_ord {
            let skip = self.masm.new_label();
            self.masm.cbz_w(r_ord, skip);
            match width {
                2 => self.masm.bswap16_w(work, work),
                4 => self.masm.bswap32_w(work, work),
                _ => self.masm.bswap64(work, work),
            }
            self.masm.bind(skip);
        }
        if width == 2 && signed {
            self.masm.emit_raw(|e| e.sxth(work, work));
        }
        if dst != work {
            self.masm.mov_rr(dst, work);
        }
        self.finish_gpr_write(nid, dst);
    }

    fn lower_scoped_raw_a64(
        &mut self,
        nid: NodeId,
        uop: UnboxOp,
        inputs: &[NodeId],
        bci: usize,
    ) {
        let (width, signed, ordered, is_put) = match uop {
            UnboxOp::ScopedGet {
                width,
                signed,
                ordered,
            } => (width, signed, ordered, false),
            UnboxOp::ScopedPut { width, ordered } => (width, false, ordered, true),
            _ => {
                self.failed = true;
                return;
            }
        };
        if inputs.len() < 6 {
            self.failed = true;
            return;
        }
        let sma_id = inputs[2];
        let sess_id = inputs[3];
        let base_id = inputs[4];
        let off_id = inputs[5];
        let put_value = if is_put {
            let Some(&v) = inputs.get(6) else {
                self.failed = true;
                return;
            };
            Some(v)
        } else {
            None
        };
        let order_input = if ordered {
            let Some(&o) = inputs.get(if is_put { 7 } else { 6 }) else {
                self.failed = true;
                return;
            };
            Some(o)
        } else {
            None
        };
        let order_const = order_input.and_then(|o| self.const_i64(o).map(|v| (v as i32) != 0));
        let proven = self.graph.ffm_proven_heap_accesses.contains(&nid);

        let done_lbl = self.masm.new_label();

        // Optional loop-entry arena cache fast hit (`Graph::ffm_arena_cached`).
        if let Some([c_entry, c_key, c_base, c_delta]) =
            crate::ir_optimize::ffm_arena_cache::cache_inputs(self.graph, nid)
        {
            let full_lbl = self.masm.new_label();
            let hit_lbl = self.masm.new_label();
            self.load_value_into_gpr(c_entry, SCRATCH0);
            self.masm.cbz(SCRATCH0, full_lbl);
            if crate::ir_lower::scoped_arena_real_pointers() {
                self.masm.cmp_imm64(
                    SCRATCH0,
                    i64::from(crate::ir_lower::ARENA_CACHE_RAW_HIT),
                );
                self.masm.b_cond(Cond::EQ, hit_lbl);
            }
            let r_key = self.gpr_for_read(c_key, SCRATCH1);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
            self.masm.cmp_rr(r_key, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, full_lbl);

            self.masm.bind(hit_lbl);
            self.load_value_into_gpr(c_base, SCRATCH0);
            let r_delta = self.gpr_for_read(c_delta, SCRATCH1);
            self.masm.emit_raw(|e| e.add(SCRATCH0, SCRATCH0, r_delta));
            self.emit_scoped_access_at_scratch0(
                nid,
                width,
                signed,
                put_value,
                order_input,
                order_const,
            );
            self.masm.b(done_lbl);
            self.masm.bind(full_lbl);
        }

        // 1. Receiver (`sma`) null check.
        let sma_known_nn = proven
            || self.check_elim.null_elided(sma_id)
            || matches!(
                self.graph.nodes.get(sma_id as usize).map(|n| &n.op),
                Some(
                    Op::New { .. }
                        | Op::NewArray { .. }
                        | Op::ConstString { .. }
                        | Op::ConstClass { .. }
                )
            );
        if !sma_known_nn {
            let r_sma = self.gpr_for_read(sma_id, SCRATCH0);
            let npe_pad =
                self.push_cold_deopt(bci, DeoptReason::NullCheck, DeoptAction::Reinterpret);
            self.masm.cbz(r_sma, npe_pad);
        }

        let recv_pad = self.push_cold_deopt(
            bci,
            DeoptReason::ReceiverTypeChanged,
            DeoptAction::Reinterpret,
        );

        // 2. Session liveness check (`null`, never-closing class, or confined open session).
        let sess_is_null = self
            .graph
            .nodes
            .get(sess_id as usize)
            .is_some_and(crate::ir::is_null_const)
            || self.graph.ffm_never_closing_scopes.contains(&sess_id);
        if !sess_is_null {
            let sess_ok = self.masm.new_label();
            self.load_value_into_gpr(sess_id, SCRATCH0);
            self.masm.cbz(SCRATCH0, sess_ok);
            let admitted =
                crate::ir_lower::scoped_session_never_closing_class_ids(self.direct_helpers);
            let (confined, thread_off) =
                crate::ir_lower::scoped_session_confined_rows_for_thread(
                    self.direct_helpers,
                    self.alloc.uses_thread_reg,
                );
            if !admitted.is_empty() || !confined.is_empty() {
                self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
                for &cid in &admitted {
                    self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                    self.masm.b_cond(Cond::EQ, sess_ok);
                }
                for row in confined.iter().copied().filter(|r| !r.shared_only) {
                    let next_row = self.masm.new_label();
                    self.masm.cmp_imm_w_any(SCRATCH1, row.class_id as i32);
                    self.masm.b_cond(Cond::NE, next_row);
                    self.emit_confined_row_branch_a64(
                        SCRATCH0, row, thread_off, sess_ok, recv_pad,
                    );
                    self.masm.bind(next_row);
                    self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, SCRATCH0, 0);
                }
            }
            self.masm.b(recv_pad);
            self.masm.bind(sess_ok);
        }

        // 3. Base / offset address resolution into `SCRATCH0`.
        const _: () = assert!(ARRAY_DATA_OFFSET == 16);
        let base_is_null = self
            .graph
            .nodes
            .get(base_id as usize)
            .is_some_and(crate::ir::is_null_const);
        self.load_value_into_gpr(off_id, SCRATCH1);

        let access_lbl = self.masm.new_label();
        let direct_lbl = self.masm.new_label();

        if proven && !base_is_null {
            let r_base = self.gpr_for_read(base_id, SCRATCH2);
            self.masm.emit_raw(|e| e.add(SCRATCH0, r_base, SCRATCH1));
            self.masm.b(access_lbl);
        } else if !base_is_null {
            let r_base = self.gpr_for_read(base_id, SCRATCH2);
            self.masm.cbz(r_base, direct_lbl);

            let is_known_byte_arr = crate::ir::ir_scoped_byte_array_base_enabled()
                && self.graph.byte_array_nodes.contains(&base_id);
            if is_known_byte_arr {
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    r_base,
                    ARRAY_LENGTH_OFFSET as i32,
                );
            } else {
                // Verify 1D primitive array (`((tag - 0x11) & 0xE3) == 0`) and scale length!
                const PRIM_TAG_LO: i32 = (cratonvm_types::ObjectKind::Array as i32)
                    | ((cratonvm_types::ArrayElementType::Boolean as i32) << 2);
                self.masm.ldr_gp(
                    GpMemWidth::B8U,
                    TargetRegs::IP0,
                    r_base,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as i32,
                );
                self.masm.add_imm32_sxt(TargetRegs::IP0, TargetRegs::IP0, -PRIM_TAG_LO);
                self.masm.emit_raw(|e| {
                    let _ = e.ands_imm_w(XZR, TargetRegs::IP0, 0xFFFF_FFE3);
                });
                self.masm.b_cond(Cond::NE, recv_pad);
                self.masm.emit_raw(|e| {
                    e.lsr_imm_w(TargetRegs::IP1, TargetRegs::IP0, 2);
                    let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, 3);
                });
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    r_base,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm
                    .emit_raw(|e| e.lsl(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1));
            }

            // `[offset - 16, offset - 16 + width) <= payload_bytes`.
            self.masm
                .sub_imm64(TargetRegs::IP1, TargetRegs::IP0, i64::from(width));
            self.masm.tbnz(TargetRegs::IP1, 63, recv_pad);
            self.masm.sub_imm64(TargetRegs::IP0, SCRATCH1, 16);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::HI, recv_pad);
            self.masm.emit_raw(|e| e.add(SCRATCH0, r_base, SCRATCH1));
            self.masm.b(access_lbl);
        }

        // Off-heap (`base == null`) arm: positive untagged pointer or slotted arena handle!
        self.masm.bind(direct_lbl);
        self.masm.cmp_imm64(SCRATCH1, 0);
        self.masm.b_cond(Cond::LE, recv_pad);
        let untagged_lbl = self.masm.new_label();
        self.masm.tbz(SCRATCH1, 62, untagged_lbl);
        if let Some(table) = crate::ir_lower::scoped_arena_jit_table(self.direct_helpers) {
            let index_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_INDEX_BITS) - 1;
            let offset_mask: u64 = (1u64 << crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT) - 1;
            self.masm.emit_raw(|e| {
                e.lsr_imm(
                    SCRATCH2,
                    SCRATCH1,
                    crate::ir_lower::SCOPED_ARENA_SLOT_SHIFT as u8,
                );
                let _ = e.and_imm(SCRATCH2, SCRATCH2, index_mask);
                e.lsl_imm(
                    SCRATCH2,
                    SCRATCH2,
                    crate::ir_lower::SCOPED_ARENA_ENTRY_SHIFT as u8,
                );
            });
            self.masm.mov_imm64(TargetRegs::IP0, table);
            self.masm
                .emit_raw(|e| e.add(SCRATCH2, SCRATCH2, TargetRegs::IP0));

            // Key check 1 (`LDAR`)
            const _: () = assert!(crate::ir_lower::SCOPED_ARENA_KEY_OFFSET == 0);
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP0, SCRATCH1, !offset_mask);
            });
            self.masm
                .acquire_load(OrderedWidth::X64, TargetRegs::IP1, SCRATCH2);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, recv_pad);

            // `(off & offset_mask) + width <= [SCRATCH2 + 8]`
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(SCRATCH0, SCRATCH1, offset_mask);
            });
            self.masm
                .add_imm64(TargetRegs::IP0, SCRATCH0, i64::from(width));
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                SCRATCH2,
                crate::ir_lower::SCOPED_ARENA_LEN_OFFSET as i32,
            );
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::HI, recv_pad);

            // `SCRATCH0 = [SCRATCH2 + 16] + (off & offset_mask)`
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                SCRATCH2,
                crate::ir_lower::SCOPED_ARENA_PTR_OFFSET as i32,
            );
            self.masm
                .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, TargetRegs::IP1));

            // Key check 2 (`DMB ISHLD` orders `len` and `ptr` loads before `key2`!)
            self.masm.load_load_fence();
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP0, SCRATCH1, !offset_mask);
            });
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                SCRATCH2,
                crate::ir_lower::SCOPED_ARENA_KEY_OFFSET as i32,
            );
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, recv_pad);
            self.masm.b(access_lbl);
        } else {
            self.masm.b(recv_pad);
        }

        self.masm.bind(untagged_lbl);
        self.masm.mov_rr(SCRATCH0, SCRATCH1);

        self.masm.bind(access_lbl);
        self.emit_scoped_access_at_scratch0(
            nid,
            width,
            signed,
            put_value,
            order_input,
            order_const,
        );
        self.masm.bind(done_lbl);
    }

    fn lower_const_pool_ref(
        &mut self,
        nid: NodeId,
        holder_class_id: u32,
        cp_idx: u16,
        slot_addr: usize,
        is_class: bool,
    ) {
        if is_class && cp_idx == crate::ir::SELF_LOCK_MIRROR_CP_IDX && slot_addr != 0 {
            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
            self.masm.mov_imm64(SCRATCH1, slot_addr as u64);
            self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH1, 0);
            self.finish_gpr_write(nid, dst);
            return;
        }
        let helper = if is_class {
            self.helpers.ldc_class_cp
        } else {
            self.helpers.ldc_string_cp
        };
        if helper == 0 {
            self.failed = true;
            return;
        }
        let node_pc = self.graph.nodes[nid as usize].bytecode_pc;
        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
        if slot_addr != 0 {
            let slow = self.masm.new_label();
            let done = self.masm.new_label();
            self.masm.mov_imm64(SCRATCH1, slot_addr as u64);
            self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH1, 0);
            self.masm.cbz(dst, slow);
            self.masm.b(done);
            self.masm.bind(slow);
            self.emit_guarded_helper_call(
                nid,
                helper,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    CopySrc::Const64(i64::from(holder_class_id)),
                    CopySrc::Const64(i64::from(cp_idx)),
                ],
                Some(dst),
                node_pc,
                IrType::Ref,
                false,
            );
            self.emit_check_null_ref_exception(dst, node_pc);
            self.masm.bind(done);
        } else {
            let moves = [
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X0),
                    src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                },
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X1),
                    src: CopySrc::Const64(i64::from(holder_class_id)),
                },
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X2),
                    src: CopySrc::Const64(i64::from(cp_idx)),
                },
            ];
            self.masm.emit_parallel_moves(&moves);
            self.emit_unconditional_call_with_oop_map(nid, helper, false);
            self.emit_check_null_ref_exception(Reg::X0, node_pc);
            if dst != Reg::X0 {
                self.masm.mov_rr(dst, Reg::X0);
            }
        }
        self.finish_gpr_write(nid, dst);
    }

    fn lower_instanceof(
        &mut self,
        nid: NodeId,
        name_ptr: usize,
        name_len: usize,
        seen_cell: usize,
        header_only: bool,
        inputs: &[NodeId],
    ) {
        use cratonvm_types::{KIND_TAGS_BYTE_OFFSET, KIND_TAG_BYTE_MASK};

        let Some(&obj_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let helper = self.helpers.instanceof_check;
        if helper == 0 {
            self.failed = true;
            return;
        }
        let target_name: Option<&str> = if name_ptr != 0 && name_len > 0 && name_len <= 4096 {
            // SAFETY: `(name_ptr, name_len)` is a UTF-8 class/descriptor slice owned by the
            // compile request / constant pool for the lifetime of the compilation.
            let bytes = unsafe { std::slice::from_raw_parts(name_ptr as *const u8, name_len) };
            std::str::from_utf8(bytes).ok()
        } else {
            None
        };

        let r_obj = self.gpr_for_read(obj_id, SCRATCH0);
        let (dst, _) = self.gpr_for_write(nid, SCRATCH2);

        // `x instanceof java/lang/Object` is `x != null` (`1` for every non-null reference, including arrays!).
        if target_name == Some("java/lang/Object") {
            self.masm.cmp_imm64(r_obj, 0);
            self.masm.emit_raw(|e| e.cset(dst, Cond::NE));
            self.finish_gpr_write(nid, dst);
            return;
        }

        // Exact array kind-tag test (`[Ljava/lang/Object;` or 1-D primitive array `[Z`..`[D`):
        // every reference array satisfies `instanceof Object[]`, and primitive array tags are exact!
        let ref_array_tag = (cratonvm_types::ObjectKind::Array as u8)
            | ((cratonvm_types::ArrayElementType::Reference as u8) << 2);
        let exact_array_tag: Option<u8> = if target_name == Some("[Ljava/lang/Object;") {
            Some(ref_array_tag)
        } else {
            target_name.and_then(cratonvm_types::primitive_array_kind_tags_byte)
        };
        if let Some(tag) = exact_array_tag {
            let zero_lbl = self.masm.new_label();
            let done_lbl = self.masm.new_label();
            self.masm.cbz(r_obj, zero_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                r_obj,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            // Compare the full `KIND_TAGS_BYTE_OFFSET` byte (`kind | element_type | rsvd=0`),
            // never just `KIND_TAG_BYTE_MASK` (`0x03`), so `[I` (`0x29`) and `[Ljava/lang/Object;` (`0x01`) stay distinct!
            self.masm.cmp_imm_w_any(TargetRegs::IP1, i32::from(tag));
            self.masm.emit_raw(|e| e.cset(dst, Cond::EQ));
            self.masm.b(done_lbl);
            self.masm.bind(zero_lbl);
            self.masm.mov_imm64(dst, 0);
            self.masm.bind(done_lbl);
            self.finish_gpr_write(nid, dst);
            return;
        }

        let node_pc = self.graph.nodes[nid as usize].bytecode_pc;
        let zero_lbl = self.masm.new_label();
        let hit_lbl = self.masm.new_label();
        let slow_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        // Null is never an instance of anything (`0`, zero calls!).
        self.masm.cbz(r_obj, zero_lbl);

        // Split `INSTANCEOF_PROXY_CELL_TAG` (`| 1`) from `MHIFACE19-1`'s `seen_cell`.
        let (proxy_cell, seen_cell) =
            if seen_cell & crate::ir_lower::INSTANCEOF_PROXY_CELL_TAG != 0 {
                (seen_cell & !crate::ir_lower::INSTANCEOF_PROXY_CELL_TAG, 0)
            } else {
                (0, seen_cell)
            };

        let is_array_target = target_name.is_some_and(|s| s.starts_with('['));
        let known_cid: Option<u32> = if !is_array_target && name_ptr != 0 {
            crate::typecheck_target_for_site(name_ptr as *const u8).filter(|&id| id != 0)
        } else {
            None
        };
        let array_comp_cid: Option<u32> = if is_array_target && name_ptr != 0 {
            crate::typecheck_target_for_site(name_ptr as *const u8)
                .filter(|&id| id != 0)
                .and_then(|aid| crate::ir_lower::vh_const_array_component(self.direct_helpers, aid))
        } else {
            None
        };

        if let Some(comp_cid) = array_comp_cid {
            self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP1, SCRATCH1, (KIND_TAGS_BYTE_OFFSET * 8) as u8);
                let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, 0xFF);
            });
            self.masm
                .cmp_imm_w_any(TargetRegs::IP1, i32::from(ref_array_tag));
            self.masm.b_cond(Cond::NE, zero_lbl);
            self.masm.cmp_imm_w_any(SCRATCH1, comp_cid as i32);
            self.masm.b_cond(Cond::EQ, hit_lbl);
            if target_name.is_some_and(|s| s.starts_with("[L") && s.ends_with(';')) {
                if let Some(disp) = crate::ir_lower::vh_const_display(self.direct_helpers, comp_cid)
                {
                    self.masm
                        .emit_raw(|e| e.add_imm_w(SCRATCH1, SCRATCH1, 0, false));
                    self.masm.cbz_w(SCRATCH1, slow_lbl);
                    self.masm.tbnz(SCRATCH1, 31, slow_lbl);
                    self.emit_vh_subtype_check(SCRATCH1, comp_cid, disp, SCRATCH2, slow_lbl);
                    self.masm.b(hit_lbl);
                }
            }
        } else if !is_array_target && (known_cid.is_some() || seen_cell != 0 || proxy_cell != 0) {
            self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP1, SCRATCH1, (KIND_TAGS_BYTE_OFFSET * 8) as u8);
                let _ =
                    e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
            });
            // Arrays (`KIND_TAGS != 0`, including `Object[]` where `class_id == 0`!) MUST go to `slow_lbl`!
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

            // Zero-extend 32-bit `class_id` in `SCRATCH1` before any 64-bit table indexing!
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH1, SCRATCH1, 0, false));

            if let Some(cid) = known_cid {
                self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                self.masm.b_cond(Cond::EQ, hit_lbl);

                if let Some(disp) = crate::ir_lower::vh_const_display(self.direct_helpers, cid) {
                    let after_disp_lbl = self.masm.new_label();
                    let miss_ok = crate::ir_lower::typecheck_display_miss_admits_target(target_name);
                    let latch = if miss_ok
                        && !crate::ir_lower::typecheck_site_is_boot_package(target_name)
                    {
                        cratonvm_types::duplicate_class_name_seen_for_addr(target_name)
                    } else {
                        0
                    };
                    self.masm.cbz_w(SCRATCH1, after_disp_lbl);
                    self.masm.tbnz(SCRATCH1, 31, after_disp_lbl);
                    self.masm.mov_imm64(TargetRegs::IP0, disp.cell as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cbz(TargetRegs::IP1, after_disp_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP1, 0);
                    self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
                    self.masm.b_cond(Cond::HS, after_disp_lbl);
                    self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 8);
                    self.masm
                        .emit_raw(|e| e.ldr_x_reg_lsl3(TargetRegs::IP1, TargetRegs::IP1, SCRATCH1));
                    self.masm.cbz(TargetRegs::IP1, after_disp_lbl);

                    let verdict_lbl = self.masm.new_label();
                    if disp.interface {
                        let loop_lbl = self.masm.new_label();
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, SCRATCH2, TargetRegs::IP1, 0);
                        self.masm
                            .emit_raw(|e| e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2, 2));
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 4);
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, SCRATCH2, TargetRegs::IP1, 0);
                        self.masm.bind(loop_lbl);
                        self.masm.cbz_w(
                            SCRATCH2,
                            if miss_ok { verdict_lbl } else { after_disp_lbl },
                        );
                        self.masm.emit_raw(|e| {
                            e.ldr_w_reg_lsl2(TargetRegs::IP0, TargetRegs::IP1, SCRATCH2)
                        });
                        self.masm.cmp_imm_w_any(TargetRegs::IP0, cid as i32);
                        self.masm.b_cond(Cond::EQ, hit_lbl);
                        self.masm
                            .emit_raw(|e| e.sub_imm_w(SCRATCH2, SCRATCH2, 1, false));
                        self.masm.b(loop_lbl);
                    } else {
                        let miss_prep_lbl = self.masm.new_label();
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, SCRATCH2, TargetRegs::IP1, 0);
                        self.masm.cmp_imm_w_any(SCRATCH2, disp.depth as i32);
                        self.masm.b_cond(
                            Cond::LS,
                            if miss_ok { miss_prep_lbl } else { after_disp_lbl },
                        );
                        let off = (4 + 4 * disp.depth) as i32;
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::IP1, off);
                        self.masm.cmp_imm_w_any(TargetRegs::IP0, cid as i32);
                        self.masm.b_cond(Cond::EQ, hit_lbl);
                        if !miss_ok {
                            self.masm.b(after_disp_lbl);
                        }
                        self.masm.bind(miss_prep_lbl);
                        if miss_ok {
                            self.masm.emit_raw(|e| {
                                e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2, 2)
                            });
                            self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 4);
                        }
                    }

                    if miss_ok {
                        self.masm.bind(verdict_lbl);
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, SCRATCH2, TargetRegs::IP1, 0);
                        self.masm
                            .emit_raw(|e| e.add_lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2, 2));
                        self.masm
                            .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, TargetRegs::IP1, 4);
                        self.masm.cmp_imm_w_any(TargetRegs::IP0, 1);
                        self.masm.b_cond(Cond::NE, after_disp_lbl);
                        if latch != 0 {
                            self.masm.mov_imm64(TargetRegs::IP0, latch as u64);
                            self.masm
                                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                            self.masm.cbnz_w(TargetRegs::IP1, after_disp_lbl);
                        }
                        self.masm.b(zero_lbl);
                    }
                    self.masm.bind(after_disp_lbl);
                }
            }
            if seen_cell != 0 {
                // `class_id == 0` (`java/lang/Object`) or synthetic `>= 0x8000_0000` -> `slow_lbl`, NEVER `zero_lbl`!
                self.masm.cbz_w(SCRATCH1, slow_lbl);
                self.masm.tbnz(SCRATCH1, 31, slow_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, seen_cell as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, hit_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 4);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, hit_lbl);
            }
            if proxy_cell != 0 {
                // Lambda-proxy IDs sit at `>= 0x8000_0000` (bit 31 == 1); hierarchy IDs skip to `slow_lbl`.
                self.masm.tbz(SCRATCH1, 31, slow_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, proxy_cell as u64);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    i32::from(crate::ir_lower::PROXY_WAY_HIT_DISP),
                );
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, hit_lbl);
                self.masm.ldr_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    i32::from(crate::ir_lower::PROXY_WAY_HIT2_DISP),
                );
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, hit_lbl);
            }
        }

        self.masm.bind(slow_lbl);
        if header_only {
            self.emit_guarded_helper_call(
                nid,
                helper,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    self.value_copy_src(obj_id),
                    CopySrc::Const64(name_ptr as i64),
                    CopySrc::Const64(name_len as i64),
                ],
                Some(dst),
                node_pc,
                IrType::Int,
                false,
            );
        } else {
            let moves = [
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X0),
                    src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                },
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X1),
                    src: self.value_copy_src(obj_id),
                },
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X2),
                    src: CopySrc::Const64(name_ptr as i64),
                },
                ParallelMove {
                    dst: CopyLoc::Gpr(Reg::X3),
                    src: CopySrc::Const64(name_len as i64),
                },
            ];
            self.masm.emit_parallel_moves(&moves);
            self.emit_unconditional_call_with_oop_map(nid, helper, false);
            if dst != Reg::X0 {
                self.masm.mov_rr(dst, Reg::X0);
            }
        }
        if proxy_cell != 0 && !is_array_target && known_cid.is_some() {
            let skip_proxy_seed = self.masm.new_label();
            self.masm.cbz_w(dst, skip_proxy_seed);
            let r_reloaded = self.gpr_for_read(obj_id, SCRATCH0);
            self.masm.cbz(r_reloaded, skip_proxy_seed);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                r_reloaded,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm.emit_raw(|e| {
                let _ =
                    e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
            });
            self.masm.cbnz_w(TargetRegs::IP1, skip_proxy_seed);
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, r_reloaded, 0);
            self.masm.tbz(SCRATCH1, 31, skip_proxy_seed);
            self.masm.mov_imm64(TargetRegs::IP0, proxy_cell as u64);
            self.masm.emit_raw(|e| e.stlr_w(SCRATCH1, TargetRegs::IP0));
            self.masm.bind(skip_proxy_seed);
        }
        self.masm.b(done_lbl);

        self.masm.bind(hit_lbl);
        self.masm.mov_imm32(dst, 1);
        self.masm.b(done_lbl);

        self.masm.bind(zero_lbl);
        self.masm.mov_imm32(dst, 0);
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    fn lower_checkcast(
        &mut self,
        nid: NodeId,
        name_ptr: usize,
        name_len: usize,
        inputs: &[NodeId],
    ) {
        use cratonvm_types::{KIND_TAGS_BYTE_OFFSET, KIND_TAG_BYTE_MASK};

        let Some(&obj_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let helper = self.helpers.checkcast;
        if helper == 0 {
            self.failed = true;
            return;
        }
        let target_name: Option<&str> = if name_ptr != 0 && name_len > 0 && name_len <= 4096 {
            // SAFETY: `(name_ptr, name_len)` is a UTF-8 class/descriptor slice owned by the
            // compile request / constant pool for the lifetime of the compilation.
            let bytes = unsafe { std::slice::from_raw_parts(name_ptr as *const u8, name_len) };
            std::str::from_utf8(bytes).ok()
        } else {
            None
        };

        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);

        // `checkcast java/lang/Object` succeeds for every reference (including `null` and arrays)!
        if target_name == Some("java/lang/Object") {
            self.load_value_into_gpr(obj_id, dst);
            self.finish_gpr_write(nid, dst);
            return;
        }

        let node_pc = self.graph.nodes[nid as usize].bytecode_pc;
        let r_obj = self.gpr_for_read(obj_id, SCRATCH0);
        let null_lbl = self.masm.new_label();
        let pass_lbl = self.masm.new_label();
        let slow_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        // Null passes `checkcast` immediately with 0 calls!
        self.masm.cbz(r_obj, null_lbl);

        // Resolve compile-time exact `ClassId` for well-known classes (`Integer`, `Long`,
        // `String`, `Character`, `Boolean`, `Class`, `HashMap`, `HashMap$Node`, `ArrayList`).
        let known_cid: Option<(u32, bool)> = match target_name {
            Some("java/lang/Integer") => self
                .direct_helpers
                .integer_class_id()
                .or_else(|| {
                    crate::ir_collection_layouts_current()
                        .and_then(|l| l.hash_map)
                        .map(|hm| hm.integer_class_id)
                        .filter(|&c| c != 0)
                })
                .map(|c| (c, true)),
            Some("java/lang/Long") => self
                .direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_LONG)
                .map(|c| (c, true)),
            Some("java/lang/String") => self
                .direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_STRING)
                .map(|c| (c, true)),
            Some("java/lang/Character") => self
                .direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_CHARACTER)
                .map(|c| (c, true)),
            Some("java/lang/Boolean") => self
                .direct_helpers
                .well_known_class_id_for(crate::direct_helpers::WELL_KNOWN_CLASS_BOOLEAN)
                .map(|c| (c, true)),
            Some("java/lang/Class") => self
                .direct_helpers
                .well_known_class_id_for(crate::ir_lower::WELL_KNOWN_CLASS_CLASS)
                .map(|c| (c, true)),
            Some("java/util/HashMap") => crate::ir_collection_layouts_current()
                .and_then(|l| l.hash_map)
                .map(|hm| (hm.hashmap_class_id, false)),
            Some("java/util/HashMap$Node") => crate::ir_collection_layouts_current()
                .and_then(|l| l.hash_map)
                .map(|hm| (hm.node_class_id, false)),
            Some("java/util/ArrayList") => crate::ir_collection_layouts_current()
                .and_then(|l| l.array_list)
                .map(|al| (al.class_id, false)),
            _ => None,
        }
        .or_else(|| {
            if !target_name.is_some_and(|s| s.starts_with('[')) && name_ptr != 0 {
                crate::typecheck_target_for_site(name_ptr as *const u8)
                    .filter(|&id| id != 0)
                    .map(|c| (c, false))
            } else {
                None
            }
        });

        let is_array_target = target_name.is_some_and(|s| s.starts_with('['));
        let ref_array_tag = (cratonvm_types::ObjectKind::Array as u8)
            | ((cratonvm_types::ArrayElementType::Reference as u8) << 2);
        let exact_array_tag: Option<u8> = if target_name == Some("[Ljava/lang/Object;") {
            Some(ref_array_tag)
        } else {
            target_name.and_then(cratonvm_types::primitive_array_kind_tags_byte)
        };
        let is_1d_ref_array =
            target_name.is_some_and(|s| s.starts_with("[L") && s.ends_with(';'))
                && exact_array_tag.is_none();
        let array_comp_cid: Option<u32> =
            if is_array_target && exact_array_tag.is_none() && name_ptr != 0 {
                crate::typecheck_target_for_site(name_ptr as *const u8)
                    .filter(|&id| id != 0)
                    .and_then(|aid| {
                        crate::ir_lower::vh_const_array_component(self.direct_helpers, aid)
                    })
            } else {
                None
            };
        let array_comp_disp = array_comp_cid
            .filter(|_| is_1d_ref_array)
            .and_then(|c| crate::ir_lower::vh_const_display(self.direct_helpers, c));

        let seen_cell_addr: usize = if (!is_array_target
            && !known_cid.is_some_and(|(_, is_final)| is_final)
            && target_name.is_some())
            || (is_1d_ref_array && array_comp_disp.is_none())
        {
            let cell: Box<crate::TypecheckSeenCell> = Box::default();
            let addr = (&*cell) as *const crate::TypecheckSeenCell as usize;
            self.typecheck_seen_cells.push(cell);
            addr
        } else {
            0
        };

        if let Some(tag) = exact_array_tag {
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                r_obj,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            self.masm.cmp_imm_w_any(TargetRegs::IP1, i32::from(tag));
            self.masm.b_cond(Cond::EQ, pass_lbl);
        } else if array_comp_cid.is_some() || (is_1d_ref_array && seen_cell_addr != 0) {
            self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP1, SCRATCH1, (KIND_TAGS_BYTE_OFFSET * 8) as u8);
                let _ = e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, 0xFF);
            });
            self.masm
                .cmp_imm_w_any(TargetRegs::IP1, i32::from(ref_array_tag));
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH1, SCRATCH1, 0, false));
            if let Some(comp_cid) = array_comp_cid {
                self.masm.cmp_imm_w_any(SCRATCH1, comp_cid as i32);
                self.masm.b_cond(Cond::EQ, pass_lbl);
                if let Some(disp) = array_comp_disp {
                    self.masm.cbz_w(SCRATCH1, slow_lbl);
                    self.masm.tbnz(SCRATCH1, 31, slow_lbl);
                    self.emit_vh_subtype_check(SCRATCH1, comp_cid, disp, SCRATCH2, slow_lbl);
                    self.masm.b(pass_lbl);
                }
            }
            if seen_cell_addr != 0 {
                self.masm.cbz_w(SCRATCH1, slow_lbl);
                self.masm.tbnz(SCRATCH1, 31, slow_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, seen_cell_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, pass_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 4);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, pass_lbl);
            }
        } else if !is_array_target && (known_cid.is_some() || seen_cell_addr != 0) {
            // Single 64-bit header load `[r_obj + 0]` covers `class_id` (bits [31:0]),
            // `KIND_TAGS_BYTE_OFFSET`, and `GC_FLAG_COMPACT` (only plain `ObjectKind::Object`
            // instances ever carry `GC_FLAG_COMPACT`, never arrays!).
            const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
            const _: () = assert!(KIND_TAGS_BYTE_OFFSET < 8);
            let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;
            self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, r_obj, 0);
            if let Some((cid, is_final)) = known_cid {
                let non_compact_lbl = self.masm.new_label();
                self.masm.tbz(SCRATCH1, compact_hdr_bit, non_compact_lbl);
                self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                self.masm.b_cond(Cond::EQ, pass_lbl);
                if is_final {
                    self.masm.b(slow_lbl);
                }
                self.masm.bind(non_compact_lbl);
            }
            self.masm.emit_raw(|e| {
                e.lsr_imm(TargetRegs::IP1, SCRATCH1, (KIND_TAGS_BYTE_OFFSET * 8) as u8);
                let _ =
                    e.and_imm_w(TargetRegs::IP1, TargetRegs::IP1, u32::from(KIND_TAG_BYTE_MASK));
            });
            self.masm.cbnz_w(TargetRegs::IP1, slow_lbl);

            // Zero-extend 32-bit `class_id` in `SCRATCH1` before any 64-bit table indexing!
            self.masm
                .emit_raw(|e| e.add_imm_w(SCRATCH1, SCRATCH1, 0, false));

            if let Some((cid, is_final)) = known_cid {
                self.masm.cmp_imm_w_any(SCRATCH1, cid as i32);
                self.masm.b_cond(Cond::EQ, pass_lbl);
                if !is_final {
                    if let Some(disp) = crate::ir_lower::vh_const_display(self.direct_helpers, cid)
                    {
                        let disp_miss_lbl = self.masm.new_label();
                        self.masm.cbz_w(SCRATCH1, disp_miss_lbl);
                        self.masm.tbnz(SCRATCH1, 31, disp_miss_lbl);
                        self.emit_vh_subtype_check(
                            SCRATCH1,
                            cid,
                            disp,
                            SCRATCH2,
                            disp_miss_lbl,
                        );
                        self.masm.b(pass_lbl);
                        self.masm.bind(disp_miss_lbl);
                    }
                }
            }
            if seen_cell_addr != 0 {
                self.masm.cbz_w(SCRATCH1, slow_lbl);
                self.masm.tbnz(SCRATCH1, 31, slow_lbl);
                self.masm.mov_imm64(TargetRegs::IP0, seen_cell_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, pass_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 4);
                self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, true);
                self.masm.b_cond(Cond::EQ, pass_lbl);
            }
        }

        // Cold slow path: preserves all live caller-saved GPRs/FPRs + Ref oop slots!
        self.masm.bind(slow_lbl);
        self.emit_guarded_helper_call(
            nid,
            helper,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                self.value_copy_src(obj_id),
                CopySrc::Const64(name_ptr as i64),
                CopySrc::Const64(name_len as i64),
            ],
            Some(dst),
            node_pc,
            IrType::Ref,
            true,
        );
        if seen_cell_addr != 0 {
            let skip_seed_lbl = self.masm.new_label();
            let try_way1_lbl = self.masm.new_label();
            self.masm.cbz(dst, skip_seed_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                dst,
                KIND_TAGS_BYTE_OFFSET as i32,
            );
            if is_1d_ref_array {
                self.masm
                    .cmp_imm_w_any(TargetRegs::IP1, i32::from(ref_array_tag));
                self.masm.b_cond(Cond::NE, skip_seed_lbl);
            } else {
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm_w(
                        TargetRegs::IP1,
                        TargetRegs::IP1,
                        u32::from(KIND_TAG_BYTE_MASK),
                    );
                });
                self.masm.cbnz_w(TargetRegs::IP1, skip_seed_lbl);
            }
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH1, dst, 0);
            self.masm.cbz_w(SCRATCH1, skip_seed_lbl);
            self.masm.tbnz(SCRATCH1, 31, skip_seed_lbl);
            if !is_1d_ref_array {
                if let Some(verdict_cell) =
                    crate::ir_lower::typecheck_display_cell(self.direct_helpers)
                {
                    // Only hierarchy-only classes (`verdict == 1` in the supers display) may be
                    // cached in `seen_cell`: instance-admitted classes (`verdict == 0`, e.g.
                    // `Unmodifiable*` stamps or `synthetic_implements`) vary per instance!
                    self.masm.mov_imm64(TargetRegs::IP0, verdict_cell as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 0);
                    self.masm.cbz(TargetRegs::IP0, skip_seed_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cmp_rr(SCRATCH1, TargetRegs::IP1, false);
                    self.masm.b_cond(Cond::HS, skip_seed_lbl);
                    self.masm.emit_raw(|e| {
                        e.add_lsl(TargetRegs::IP0, TargetRegs::IP0, SCRATCH1, 3);
                    });
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 8);
                    self.masm.cbz(TargetRegs::IP0, skip_seed_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.emit_raw(|e| {
                        e.add_lsl(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1, 2);
                    });
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 4);
                    self.masm.emit_raw(|e| {
                        e.add_lsl(TargetRegs::IP0, TargetRegs::IP0, TargetRegs::IP1, 2);
                    });
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 8);
                    self.masm.cmp_imm64(TargetRegs::IP1, 1);
                    self.masm.b_cond(Cond::NE, skip_seed_lbl);
                }
            }
            self.masm.mov_imm64(TargetRegs::IP0, seen_cell_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, try_way1_lbl);
            self.masm.emit_raw(|e| e.stlr_w(SCRATCH1, TargetRegs::IP0));
            self.masm.b(skip_seed_lbl);
            self.masm.bind(try_way1_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 4);
            self.masm.cbnz_w(TargetRegs::IP1, skip_seed_lbl);
            self.masm.add_imm64(TargetRegs::IP0, TargetRegs::IP0, 4);
            self.masm.emit_raw(|e| e.stlr_w(SCRATCH1, TargetRegs::IP0));
            self.masm.bind(skip_seed_lbl);
        }
        self.masm.b(done_lbl);

        self.masm.bind(pass_lbl);
        if dst != r_obj {
            self.load_value_into_gpr(obj_id, dst);
        }
        self.masm.b(done_lbl);

        self.masm.bind(null_lbl);
        self.masm.mov_imm64(dst, 0);
        self.masm.bind(done_lbl);
        self.finish_gpr_write(nid, dst);
    }

    fn lower_new_object(
        &mut self,
        nid: NodeId,
        class_id: u32,
        num_fields: usize,
        node_pc: Option<usize>,
    ) {
        if self.helpers.new_object == 0 {
            self.failed = true;
            return;
        }
        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);

        let in_splice = node_pc.is_some_and(|pc| {
            self.spliced_ranges
                .iter()
                .any(|&(lo, hi, _)| pc >= lo && pc < hi)
        });
        let lambda_proxy = self.graph.lambda_proxy_alloc_classes.contains(&class_id);
        let proven_init = lambda_proxy
            || self.tlab_announce_classes.contains(&class_id)
            || self.direct_helpers.class_is_initialized(class_id);
        // CRITICAL: `spliced_new_post_init_is_noop` is ONLY sound for `in_splice` sites
        // (where the splice resolver has already refused finalizable and `Reference`/`Cleaner`
        // classes via `ir-splice-new-site-finalizable`). At an own `Op::New` site, ONLY
        // `tlab_announce_classes` (or `lambda_proxy_alloc_classes`) proves the class owes no
        // finalizer or `Reference`/`Cleaner` allocation registration!
        let post_init_noop = lambda_proxy
            || self.tlab_announce_classes.contains(&class_id)
            || (in_splice && crate::ir_lower::spliced_new_post_init_is_noop(class_id, num_fields));
        let zgc = cratonvm_types::jit_tlab_registration_required();
        let can_inline_tlab = self.alloc.uses_thread_reg
            && proven_init
            && post_init_noop
            && (!zgc || self.helpers.zgc_note_tlab_object != 0);

        if can_inline_tlab {
            let compact = cratonvm_types::compact_tlab_total_size(class_id, num_fields)
                .map(|total| (total, cratonvm_types::layout_replace_guard(class_id)));
            let total_opt = match compact {
                Some((t, _)) => Some(t),
                None => num_fields
                    .checked_mul(SLOT_SIZE)
                    .and_then(|b| b.checked_add(HEADER_SIZE)),
            };
            if let Some(total) = total_opt.filter(|&t| t % 8 == 0 && t <= (1 << 20)) {
                let slow_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
                let end_off = self.helpers.tlab_end_offset_in_thread as i32;

                // Layout-replace guard for compact allocation.
                if let Some((_, (guard_addr, expected))) = compact {
                    self.masm.mov_imm64(TargetRegs::IP0, guard_addr as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cmp_imm64(TargetRegs::IP1, i64::from(expected));
                    self.masm.b_cond(Cond::NE, slow_lbl);
                }

                self.masm.cbz(THREAD_REG, slow_lbl);
                // Align TLAB cursor up to 8 bytes: `SCRATCH1 = ([X28 + cursor_off] + 7) & !7`.
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, cursor_off);
                self.masm.add_imm64(SCRATCH1, SCRATCH1, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH1, SCRATCH1, !7u64);
                });
                // `SCRATCH2 = new_top = SCRATCH1 + total`; check `new_top <= [X28 + end_off]` (unsigned!).
                self.masm.add_imm64(SCRATCH2, SCRATCH1, total as i64);
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
                self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::HI, slow_lbl);

                // Write 64-bit object header word (`[SCRATCH1 + 0..8] = class_id | ((flags << 24) << 32)`).
                const _: () = assert!(MARK_WORD_OFFSET == 4);
                let flags = if compact.is_some() {
                    GC_FLAG_COMPACT | GC_FLAG_HEADER
                } else {
                    GC_FLAG_HEADER
                };
                let hdr64 = u64::from(class_id) | (u64::from(flags) << 56);
                self.masm.mov_imm64(TargetRegs::IP0, hdr64);
                self.masm
                    .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, 0);
                let payload_start = if compact.is_some() {
                    8usize
                } else {
                    self.masm.mov_imm32(TargetRegs::IP0, num_fields as i32);
                    self.masm.str_gp(
                        GpMemWidth::W32U,
                        TargetRegs::IP0,
                        SCRATCH1,
                        NUM_SLOTS_OFFSET as i32,
                    );
                    self.masm
                        .str_gp(GpMemWidth::W32U, XZR, SCRATCH1, IDENTITY_HASH_OFFSET as i32);
                    HEADER_SIZE
                };
                // Zero all object payload bytes `[SCRATCH1 + payload_start .. total]` BEFORE
                // `DMB ISHST` (`aarch64-jit-architecture.md` §7) so GC / Java never observe
                // stale words in recycled TLAB memory!
                if total > payload_start {
                    if total - payload_start <= 128 {
                        let mut zoff = payload_start;
                        while zoff + 16 <= total {
                            self.masm.stp_gp(XZR, XZR, SCRATCH1, zoff as i32);
                            zoff += 16;
                        }
                        if zoff + 8 <= total {
                            self.masm.str_gp(GpMemWidth::X64, XZR, SCRATCH1, zoff as i32);
                        }
                    } else {
                        let zloop = self.masm.new_label();
                        self.masm
                            .add_imm64(TargetRegs::IP0, SCRATCH1, payload_start as i64);
                        self.masm.bind(zloop);
                        self.masm.str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, 0);
                        self.masm.add_imm64(TargetRegs::IP0, TargetRegs::IP0, 8);
                        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
                        self.masm.b_cond(Cond::LO, zloop);
                    }
                }

                // Mandatory AArch64 JMM / GC walker fence (`DMB ISHST`, §7):
                // orders all header and zeroing writes BEFORE the TLAB cursor commit AND
                // before the new reference can escape to any shared field!
                self.masm.store_store_fence();
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);

                if zgc {
                    // Announce to ZGC object-start table (`zgc_note_tlab_object(vm, obj, size)`).
                    self.emit_guarded_helper_call(
                        nid,
                        self.helpers.zgc_note_tlab_object,
                        &[
                            CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                            CopySrc::Loc(CopyLoc::Gpr(SCRATCH1)),
                            CopySrc::Const64(total as i64),
                        ],
                        Some(dst),
                        node_pc,
                        IrType::Ref,
                        false,
                    );
                    self.emit_check_null_ref_exception(dst, node_pc);
                } else if dst != SCRATCH1 {
                    self.masm.mov_rr(dst, SCRATCH1);
                }
                self.masm.b(done_lbl);

                self.masm.bind(slow_lbl);
                self.emit_new_object_helper(nid, class_id, num_fields, dst, node_pc);
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
                return;
            }
        }

        self.emit_new_object_helper(nid, class_id, num_fields, dst, node_pc);
        self.finish_gpr_write(nid, dst);
    }

    fn emit_new_object_helper(
        &mut self,
        nid: NodeId,
        class_id: u32,
        num_fields: usize,
        dst: Reg,
        node_pc: Option<usize>,
    ) {
        self.emit_guarded_helper_call(
            nid,
            self.helpers.new_object,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                CopySrc::Const64(i64::from(class_id)),
                CopySrc::Const64(num_fields as i64),
            ],
            Some(dst),
            node_pc,
            IrType::Ref,
            true,
        );
    }

    fn lower_new_array(
        &mut self,
        nid: NodeId,
        len_id: NodeId,
        element_type: u8,
        component_class_id: u32,
        node_pc: Option<usize>,
    ) {
        let is_ref = element_type == 0;
        let stub_helper = if is_ref {
            self.helpers.anewarray_object
        } else {
            self.helpers.newarray
        };
        if stub_helper == 0 {
            self.failed = true;
            return;
        }
        let type_arg: i64 = if is_ref {
            i64::from(component_class_id)
        } else {
            i64::from(element_type)
        };
        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);

        let elem_opt = cratonvm_types::array_element_type_from_tag(element_type);
        let zgc = cratonvm_types::jit_tlab_registration_required();
        // Note: `Op::NewArray { element_type: 0, component_class_id }` only exists when
        // `anewarray_info` resolved the component class (`0` is `java/lang/Object`, not unresolved!).
        let can_inline = self.alloc.uses_thread_reg
            && elem_opt.is_some()
            && (!zgc || self.helpers.zgc_note_tlab_object != 0);

        if let (true, Some(elem)) = (can_inline, elem_opt) {
            let elem_bytes = cratonvm_types::element_byte_size(elem);
            let log2_opt: Option<u8> = match elem_bytes {
                1 => Some(0),
                2 => Some(1),
                4 => Some(2),
                8 => Some(3),
                _ => None,
            };
            if let Some(log2) = log2_opt {
                let max_len = (INLINE_ARRAY_TLAB_MAX_BYTES - ARRAY_DATA_OFFSET) / elem_bytes;
                let slow_lbl = self.masm.new_label();
                let done_lbl = self.masm.new_label();
                let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
                let end_off = self.helpers.tlab_end_offset_in_thread as i32;

                self.masm.cbz(THREAD_REG, slow_lbl);
                let r_len = self.gpr_for_read(len_id, SCRATCH0);
                // Unsigned `W_len <= max_len` rejects both negative lengths (which take `slow_lbl`
                // -> `NegativeArraySizeException`) and > 32 KiB arrays!
                self.masm.cmp_imm32(r_len, max_len as i32);
                self.masm.b_cond(Cond::HI, slow_lbl);
                // Preserve `W_len` in `SCRATCH0` (zero-extended 32->64).
                self.masm.emit_raw(|e| e.uxtw(SCRATCH0, r_len));

                // Align TLAB cursor into `SCRATCH1`.
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, cursor_off);
                self.masm.add_imm64(SCRATCH1, SCRATCH1, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH1, SCRATCH1, !7u64);
                });

                // Compute `total = ((len << log2) + 7 & !7) + ARRAY_DATA_OFFSET` into `TargetRegs::IP1`,
                // and `new_top = SCRATCH1 + total` into `SCRATCH2`.
                if log2 == 0 {
                    self.masm.mov_rr(TargetRegs::IP1, SCRATCH0);
                } else {
                    self.masm.emit_raw(|e| {
                        e.lsl_imm(TargetRegs::IP1, SCRATCH0, log2);
                    });
                }
                self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(TargetRegs::IP1, TargetRegs::IP1, !7u64);
                });
                self.masm
                    .add_imm64(TargetRegs::IP1, TargetRegs::IP1, ARRAY_DATA_OFFSET as i64);
                self.masm
                    .emit_raw(|e| e.add(SCRATCH2, SCRATCH1, TargetRegs::IP1));

                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, THREAD_REG, end_off);
                self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::HI, slow_lbl);

                // Write 16-byte array header: `class_word` (+0), `mark_word` (+MARK), `length` (+LEN), `hash=0` (+HASH).
                let class_word: u32 = if is_ref { component_class_id } else { 0 };
                if class_word == 0 {
                    self.masm.str_gp(GpMemWidth::W32U, XZR, SCRATCH1, 0);
                } else {
                    self.masm.mov_imm32(TargetRegs::IP0, class_word as i32);
                    self.masm
                        .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH1, 0);
                }
                let mark = cratonvm_types::ObjectHeader::new(
                    cratonvm_types::ClassId::new(0),
                    cratonvm_types::ObjectKind::Array,
                    elem,
                    0,
                    0,
                )
                .mark_word
                .load(std::sync::atomic::Ordering::Relaxed);
                self.masm.mov_imm32(TargetRegs::IP0, mark as i32);
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    TargetRegs::IP0,
                    SCRATCH1,
                    MARK_WORD_OFFSET as i32,
                );
                self.masm.str_gp(
                    GpMemWidth::W32U,
                    SCRATCH0,
                    SCRATCH1,
                    ARRAY_LENGTH_OFFSET as i32,
                );
                self.masm
                    .str_gp(GpMemWidth::W32U, XZR, SCRATCH1, IDENTITY_HASH_OFFSET as i32);

                // Zero all array payload bytes `[SCRATCH1 + ARRAY_DATA_OFFSET .. SCRATCH2)`
                // BEFORE `DMB ISHST` (`aarch64-jit-architecture.md` §7 / JVMS §6.5) so Java and
                // GC never observe stale pointers or non-zero words in recycled TLAB memory!
                let const_small_payload: Option<usize> = match self.graph.nodes[len_id as usize].op
                {
                    Op::Const(k) if k >= 0 && (k as usize) <= max_len => {
                        let bytes = ((k as usize) * elem_bytes + 7) & !7;
                        (bytes <= 128).then_some(bytes)
                    }
                    _ => None,
                };
                if let Some(payload_bytes) = const_small_payload {
                    let mut zoff = ARRAY_DATA_OFFSET;
                    let end_off = ARRAY_DATA_OFFSET + payload_bytes;
                    while zoff + 16 <= end_off {
                        self.masm.stp_gp(XZR, XZR, SCRATCH1, zoff as i32);
                        zoff += 16;
                    }
                    if zoff + 8 <= end_off {
                        self.masm.str_gp(GpMemWidth::X64, XZR, SCRATCH1, zoff as i32);
                    }
                } else {
                    let zloop_lbl = self.masm.new_label();
                    let ztail_lbl = self.masm.new_label();
                    let zdone_lbl = self.masm.new_label();
                    self.masm
                        .add_imm64(TargetRegs::IP0, SCRATCH1, ARRAY_DATA_OFFSET as i64);
                    self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP0, 16);
                    self.masm.cmp_rr(TargetRegs::IP1, SCRATCH2, false);
                    self.masm.b_cond(Cond::HI, ztail_lbl);
                    self.masm.bind(zloop_lbl);
                    self.masm.stp_gp(XZR, XZR, TargetRegs::IP0, 0);
                    self.masm.mov_rr(TargetRegs::IP0, TargetRegs::IP1);
                    self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP0, 16);
                    self.masm.cmp_rr(TargetRegs::IP1, SCRATCH2, false);
                    self.masm.b_cond(Cond::LS, zloop_lbl);
                    self.masm.bind(ztail_lbl);
                    self.masm.cmp_rr(TargetRegs::IP0, SCRATCH2, false);
                    self.masm.b_cond(Cond::HS, zdone_lbl);
                    self.masm.str_gp(GpMemWidth::X64, XZR, TargetRegs::IP0, 0);
                    self.masm.bind(zdone_lbl);
                }

                // Mandatory `DMB ISHST` before cursor commit & reference escape (§7)!
                self.masm.store_store_fence();
                self.masm
                    .str_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, cursor_off);

                if zgc {
                    // Recompute `total = SCRATCH2 - SCRATCH1` into `SCRATCH0`.
                    self.masm
                        .emit_raw(|e| e.sub(SCRATCH0, SCRATCH2, SCRATCH1));
                    self.emit_guarded_helper_call(
                        nid,
                        self.helpers.zgc_note_tlab_object,
                        &[
                            CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                            CopySrc::Loc(CopyLoc::Gpr(SCRATCH1)),
                            CopySrc::Loc(CopyLoc::Gpr(SCRATCH0)),
                        ],
                        Some(dst),
                        node_pc,
                        IrType::Ref,
                        false,
                    );
                    self.emit_check_null_ref_exception(dst, node_pc);
                } else if dst != SCRATCH1 {
                    self.masm.mov_rr(dst, SCRATCH1);
                }
                self.masm.b(done_lbl);

                self.masm.bind(slow_lbl);
                self.emit_guarded_helper_call(
                    nid,
                    stub_helper,
                    &[
                        CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                        CopySrc::Const64(type_arg),
                        self.value_copy_src(len_id),
                    ],
                    Some(dst),
                    node_pc,
                    IrType::Ref,
                    true,
                );
                self.masm.bind(done_lbl);
                self.finish_gpr_write(nid, dst);
                return;
            }
        }

        self.emit_guarded_helper_call(
            nid,
            stub_helper,
            &[
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                CopySrc::Const64(type_arg),
                self.value_copy_src(len_id),
            ],
            Some(dst),
            node_pc,
            IrType::Ref,
            true,
        );
        self.finish_gpr_write(nid, dst);
    }

    #[inline]
    pub(super) fn is_proven_non_null_base(&self, nid: NodeId, base_id: NodeId) -> bool {
        super::regalloc::is_proven_non_null_base_in_graph(
            self.graph,
            &self.check_elim,
            nid,
            base_id,
        )
    }

    fn lower_monitor_op(
        &mut self,
        nid: NodeId,
        is_enter: bool,
        inputs: &[NodeId],
        node_pc: Option<usize>,
    ) {
        if let Err(why) = self.sync_splice_window_refusal(nid) {
            if let Some(pc) = node_pc {
                crate::ir_lower::note_sync_window_refused_pc(pc);
            }
            crate::bailout::record_bailout(&crate::bailout::Bailout::with_context(
                crate::bailout::BailoutReason::UnsupportedShape("synchronized splice window"),
                why,
            ));
            self.failed = true;
            return;
        }
        let Some(&obj_id) = inputs.get(2) else {
            self.failed = true;
            return;
        };
        let helper = if is_enter {
            self.helpers.monitor_enter
        } else {
            self.helpers.monitor_exit
        };
        if helper == 0 {
            self.failed = true;
            return;
        }
        let is_self_lock_monitor = self.alloc.self_lock_obj_off > 0
            && self
                .graph
                .method_self_lock
                .as_ref()
                .is_some_and(|l| l.monitor == obj_id);

        if self.alloc.uses_thread_reg
            && self.helpers.get_current_thread != 0
            && self.helpers.monitor_block_offset_in_thread > 0
        {
            let slow_lbl = self.masm.new_label();
            let done_lbl = self.masm.new_label();
            if is_self_lock_monitor {
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    TargetRegs::FP,
                    -self.alloc.self_lock_obj_off,
                );
            } else {
                self.load_value_into_gpr(obj_id, SCRATCH0);
            }
            let obj_non_null = is_self_lock_monitor
                || crate::ir_lower::store_receiver_cannot_be_null(self.graph, obj_id);
            self.emit_inline_thin_lock_fast_path(is_enter, obj_non_null, slow_lbl, done_lbl);

            self.masm.bind(slow_lbl);
            let obj_src = if is_self_lock_monitor {
                CopySrc::Loc(CopyLoc::Slot64(-self.alloc.self_lock_obj_off))
            } else {
                self.value_copy_src(obj_id)
            };
            self.emit_guarded_helper_call(
                nid,
                helper,
                &[
                    CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
                    obj_src,
                ],
                Some(SCRATCH0),
                node_pc,
                IrType::Int,
                true,
            );
            if is_enter && is_self_lock_monitor {
                self.masm.str_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    TargetRegs::FP,
                    -self.alloc.self_lock_obj_off,
                );
            }
            self.masm.bind(done_lbl);
            return;
        }

        let obj_src = if is_self_lock_monitor {
            CopySrc::Loc(CopyLoc::Slot64(-self.alloc.self_lock_obj_off))
        } else {
            self.value_copy_src(obj_id)
        };
        let moves = [
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X0),
                src: CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
            },
            ParallelMove {
                dst: CopyLoc::Gpr(Reg::X1),
                src: obj_src,
            },
        ];
        self.masm.emit_parallel_moves(&moves);
        self.emit_unconditional_call_with_oop_map(nid, helper, false);
        self.emit_check_sentinel_exception(Reg::X0, IrType::Int, node_pc);
        if is_enter && is_self_lock_monitor {
            self.masm.str_gp(
                GpMemWidth::X64,
                Reg::X0,
                TargetRegs::FP,
                -self.alloc.self_lock_obj_off,
            );
        }
    }

    fn emit_inline_thin_lock_fast_path(
        &mut self,
        is_enter: bool,
        obj_non_null: bool,
        slow_lbl: MasmLabel,
        done_lbl: MasmLabel,
    ) {
        use crate::runtime_lowering::{
            inflated_exit_precheck_enabled, inflated_sticky_count_enabled,
            inline_inflated_two_way_enabled, monitor_heir_enabled,
            INFLATED_MONITOR_ENTRY_COUNT_OFFSET, INFLATED_MONITOR_ENTRY_WAITERS_OFFSET,
            INFLATED_MONITOR_HEIR_OFFSET, INFLATED_MONITOR_JFR_OFFSET,
            INFLATED_MONITOR_OWNER_OFFSET, INFLATED_MONITOR_SPINNERS_OFFSET,
            INFLATED_MONITOR_SUCC_PENDING_OFFSET, INFLATED_MONITOR_THIN_SEED_OFFSET,
            LEASE_BLOCK_EPOCH_ADDR_OFFSET, LEASE_BLOCK_EPOCH_OFFSET, LEASE_BLOCK_KEY2_OFFSET,
            LEASE_BLOCK_KEY_OFFSET, LEASE_BLOCK_MONITOR2_OFFSET, LEASE_BLOCK_MONITOR_OFFSET,
            LEASE_BLOCK_OWNER_WORD_OFFSET,
        };
        use cratonvm_jit_api::{
            JIT_LOCK_STACK_SEQ_OFFSET, JIT_LOCK_STACK_SLOTS, JIT_LOCK_STACK_SLOTS_OFFSET,
            JIT_LOCK_STACK_SPILLED_OFFSET, JIT_LOCK_STACK_TOP_OFFSET,
            JIT_MONITOR_BLOCK_HELD_OFFSET, JIT_MONITOR_BLOCK_LOCK_STACK_OFFSET,
            JIT_MONITOR_BLOCK_THIN_OWNER_OFFSET,
        };
        use cratonvm_types::{
            MAX_THIN_LOCK_RECURSION, THIN_LOCK_RECURSION_MASK, THIN_LOCK_RECURSION_SHIFT,
        };

        const MARK_KIND_BITS: u32 = (cratonvm_types::KIND_TAG_BYTE_MASK as u32)
            << ((cratonvm_types::KIND_TAGS_BYTE_OFFSET - cratonvm_types::MARK_WORD_OFFSET) * 8);
        const MARK_COMPACT_BIT: u32 = (cratonvm_types::GC_FLAG_COMPACT as u32)
            << ((cratonvm_types::GC_FLAGS_BYTE_OFFSET - cratonvm_types::MARK_WORD_OFFSET) * 8);
        const MARK_LOCK_BITS: u32 =
            cratonvm_types::MARK_STATE_MASK | cratonvm_types::MARK_PAYLOAD_MASK;
        const STATE_OWNER: u32 = MARK_LOCK_BITS & !THIN_LOCK_RECURSION_MASK;
        const ONE_REC: u32 = 1 << THIN_LOCK_RECURSION_SHIFT;
        const MAX_REC: u32 = MAX_THIN_LOCK_RECURSION << THIN_LOCK_RECURSION_SHIFT;
        const _: () = assert!(INFLATED_MONITOR_OWNER_OFFSET == 0);
        const _: () =
            assert!(cratonvm_types::MARK_INFLATED == 0b10 && cratonvm_types::MARK_STATE_MASK == 0b11);

        let block_off = self.helpers.monitor_block_offset_in_thread as i32;
        let owner_disp = block_off + JIT_MONITOR_BLOCK_THIN_OWNER_OFFSET as i32;
        let ls_disp = block_off + JIT_MONITOR_BLOCK_LOCK_STACK_OFFSET as i32;
        let held_disp = block_off + JIT_MONITOR_BLOCK_HELD_OFFSET as i32;
        let seq_off = JIT_LOCK_STACK_SEQ_OFFSET as i32;
        let top_off = JIT_LOCK_STACK_TOP_OFFSET as i32;
        let spilled_off = JIT_LOCK_STACK_SPILLED_OFFSET as i32;
        let slots_off = JIT_LOCK_STACK_SLOTS_OFFSET as i32;

        let lb_owner = LEASE_BLOCK_OWNER_WORD_OFFSET as i32;
        let lb_key = LEASE_BLOCK_KEY_OFFSET as i32;
        let lb_monitor = LEASE_BLOCK_MONITOR_OFFSET as i32;
        let lb_epoch = LEASE_BLOCK_EPOCH_OFFSET as i32;
        let lb_epoch_addr = LEASE_BLOCK_EPOCH_ADDR_OFFSET as i32;
        let lb_key2 = LEASE_BLOCK_KEY2_OFFSET as i32;
        let lb_monitor2 = LEASE_BLOCK_MONITOR2_OFFSET as i32;

        let m_seed = INFLATED_MONITOR_THIN_SEED_OFFSET as i32;
        let m_count = INFLATED_MONITOR_ENTRY_COUNT_OFFSET as i32;
        let m_jfr = INFLATED_MONITOR_JFR_OFFSET as i32;
        let m_waiters = INFLATED_MONITOR_ENTRY_WAITERS_OFFSET as i32;
        let m_spinners = INFLATED_MONITOR_SPINNERS_OFFSET as i32;
        let m_succ = INFLATED_MONITOR_SUCC_PENDING_OFFSET as i32;
        let m_heir = INFLATED_MONITOR_HEIR_OFFSET as i32;

        let sticky_count = inflated_sticky_count_enabled();
        let heir = monitor_heir_enabled();
        let two_way = inline_inflated_two_way_enabled();

        if !obj_non_null {
            self.masm.cbz(SCRATCH0, slow_lbl);
        }
        self.masm.cbz(THREAD_REG, slow_lbl);
        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, owner_disp);
        self.masm.cmp_imm64(SCRATCH1, -1);
        self.masm.b_cond(Cond::EQ, slow_lbl);

        self.masm
            .ldr_gp(GpMemWidth::X64, SCRATCH2, THREAD_REG, ls_disp);
        self.masm.cbz(SCRATCH2, slow_lbl);

        if is_enter {
            let not_neutral_lbl = self.masm.new_label();
            let inflated_lbl = self.masm.new_label();
            let join_lock_stack_lbl = self.masm.new_label();

            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH2, spilled_off);
            self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, top_off);
            self.masm
                .cmp_imm64(TargetRegs::IP0, JIT_LOCK_STACK_SLOTS as i64);
            self.masm.b_cond(Cond::HS, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, MARK_WORD_OFFSET as i32);
            self.masm.mov_imm32(TargetRegs::IP0, MARK_LOCK_BITS as i32);
            self.masm
                .emit_raw(|e| e.tst_w(SCRATCH2, TargetRegs::IP0));
            self.masm.b_cond(Cond::NE, not_neutral_lbl);

            let lockable_lbl = self.masm.new_label();
            self.masm.mov_imm32(
                TargetRegs::IP0,
                cratonvm_types::MARK_SHORT_HASH_HI_MASK as i32,
            );
            self.masm
                .emit_raw(|e| e.tst_w(SCRATCH2, TargetRegs::IP0));
            self.masm.b_cond(Cond::EQ, lockable_lbl);
            self.masm
                .mov_imm32(TargetRegs::IP0, (MARK_KIND_BITS | MARK_COMPACT_BIT) as i32);
            self.masm
                .emit_raw(|e| e.and_w(TargetRegs::IP0, SCRATCH2, TargetRegs::IP0));
            self.masm
                .cmp_imm_w_any(TargetRegs::IP0, MARK_COMPACT_BIT as i32);
            self.masm.b_cond(Cond::EQ, slow_lbl);
            self.masm.bind(lockable_lbl);

            self.masm
                .emit_raw(|e| e.orr_w(SCRATCH1, SCRATCH2, SCRATCH1));
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm
                .cas32_seqcst(SCRATCH1, SCRATCH0, SCRATCH2, SCRATCH1);
            self.masm
                .sub_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm.cbz_w(SCRATCH1, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, held_disp);
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH1, 0);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm.str_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH1, 0);

            self.masm.bind(join_lock_stack_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, ls_disp);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, seq_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, seq_off);
            self.masm.store_store_fence();
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, top_off);
            self.masm.emit_raw(|e| {
                e.lsl_imm(TargetRegs::IP1, TargetRegs::IP0, 3);
                e.add(TargetRegs::IP1, SCRATCH1, TargetRegs::IP1);
            });
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::IP1, slots_off);
            self.masm.add_imm64(TargetRegs::IP0, TargetRegs::IP0, 1);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, top_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm
                .add_imm64(TargetRegs::IP1, SCRATCH1, seq_off as i64);
            self.masm.emit_raw(|e| e.stlr(SCRATCH2, TargetRegs::IP1));
            self.masm.b(done_lbl);

            self.masm.bind(not_neutral_lbl);
            self.masm.mov_imm32(TargetRegs::IP0, STATE_OWNER as i32);
            self.masm
                .emit_raw(|e| e.and_w(TargetRegs::IP0, SCRATCH2, TargetRegs::IP0));
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, true);
            self.masm.b_cond(Cond::NE, inflated_lbl);

            self.masm
                .mov_imm32(TargetRegs::IP0, THIN_LOCK_RECURSION_MASK as i32);
            self.masm
                .emit_raw(|e| e.and_w(TargetRegs::IP0, SCRATCH2, TargetRegs::IP0));
            self.masm.cmp_imm_w_any(TargetRegs::IP0, MAX_REC as i32);
            self.masm.b_cond(Cond::HS, slow_lbl);

            self.masm.mov_imm32(TargetRegs::IP0, ONE_REC as i32);
            self.masm
                .emit_raw(|e| e.add_w(SCRATCH1, SCRATCH2, TargetRegs::IP0));
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm
                .cas32_seqcst(SCRATCH1, SCRATCH0, SCRATCH2, SCRATCH1);
            self.masm
                .sub_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm.cbz_w(SCRATCH1, slow_lbl);
            self.masm.b(done_lbl);

            self.masm.bind(inflated_lbl);
            self.masm.tbnz(SCRATCH2, 0, slow_lbl);
            self.masm.tbz(SCRATCH2, 1, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, held_disp);
            self.masm.cbz(SCRATCH1, slow_lbl);
            let lease_found_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, lb_monitor);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_key);
            self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
            if two_way {
                self.masm.b_cond(Cond::EQ, lease_found_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, lb_monitor2);
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_key2);
                self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.bind(lease_found_lbl);
            } else {
                self.masm.b_cond(Cond::NE, slow_lbl);
            }
            self.masm.cbz(SCRATCH2, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_epoch_addr);
            self.masm.cbz(TargetRegs::IP0, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 0);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, lb_epoch);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, lb_owner);
            self.masm.cbz(SCRATCH1, slow_lbl);

            let owned_lbl = self.masm.new_label();
            let spin_lbl = self.masm.new_label();
            let spin_loop_lbl = self.masm.new_label();
            let try_spin_cas_lbl = self.masm.new_label();
            let acquired_lbl = self.masm.new_label();

            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            self.masm.cbnz(TargetRegs::IP0, owned_lbl);
            if heir {
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, m_heir);
                self.masm.cbnz(TargetRegs::IP0, slow_lbl);
            }
            self.emit_cas_owner_zero_to_me(SCRATCH2, SCRATCH1, spin_lbl);
            self.masm.b(acquired_lbl);

            self.masm.bind(owned_lbl);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, false);
            self.masm.b_cond(Cond::NE, spin_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.add_imm64(TargetRegs::IP0, TargetRegs::IP0, 1);
            self.masm
                .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.b(done_lbl);

            self.masm.bind(spin_lbl);
            self.masm.mov_imm32(TargetRegs::IP1, 16);
            self.masm.bind(spin_loop_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_waiters);
            self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
            self.masm.emit_raw(|e| e.yield_hint());
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            self.masm.cbz(TargetRegs::IP0, try_spin_cas_lbl);
            self.masm.sub_imm64(TargetRegs::IP1, TargetRegs::IP1, 1);
            self.masm.cbnz_w(TargetRegs::IP1, spin_loop_lbl);
            self.masm.b(slow_lbl);

            self.masm.bind(try_spin_cas_lbl);
            if heir {
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, m_heir);
                self.masm.cbnz(TargetRegs::IP0, slow_lbl);
            }
            self.emit_cas_owner_zero_to_me(SCRATCH2, SCRATCH1, slow_lbl);

            self.masm.bind(acquired_lbl);
            if sticky_count {
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
                self.masm.cmp_imm_w_any(TargetRegs::IP0, 1);
                self.masm.b_cond(Cond::EQ, join_lock_stack_lbl);
            }
            self.masm.mov_imm32(TargetRegs::IP0, 1);
            self.masm
                .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.b(join_lock_stack_lbl);
        } else {
            let exit_not_thin0_lbl = self.masm.new_label();
            let exit_inflated_lbl = self.masm.new_label();
            let exit_join_lock_stack_lbl = self.masm.new_label();

            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, top_off);
            self.masm.cbz(TargetRegs::IP0, slow_lbl);
            self.masm
                .cmp_imm64(TargetRegs::IP0, JIT_LOCK_STACK_SLOTS as i64);
            self.masm.b_cond(Cond::HI, slow_lbl);
            self.masm.emit_raw(|e| {
                e.lsl_imm(TargetRegs::IP1, TargetRegs::IP0, 3);
                e.add(TargetRegs::IP1, SCRATCH2, TargetRegs::IP1);
            });
            self.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::IP1,
                slots_off - 8,
            );
            self.masm.cmp_rr(SCRATCH0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH0, MARK_WORD_OFFSET as i32);
            self.masm
                .emit_raw(|e| e.eor_w(SCRATCH1, SCRATCH2, SCRATCH1));
            self.masm.mov_imm32(TargetRegs::IP0, MARK_LOCK_BITS as i32);
            self.masm
                .emit_raw(|e| e.tst_w(SCRATCH1, TargetRegs::IP0));
            self.masm.b_cond(Cond::NE, exit_not_thin0_lbl);

            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm
                .cas32_seqcst(SCRATCH1, SCRATCH0, SCRATCH2, SCRATCH1);
            self.masm
                .sub_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm.cbz_w(SCRATCH1, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, held_disp);
            self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH1, 0);
            self.masm.sub_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm.str_gp(GpMemWidth::W32U, SCRATCH2, SCRATCH1, 0);

            self.masm.bind(exit_join_lock_stack_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, ls_disp);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, seq_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, seq_off);
            self.masm.store_store_fence();
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, top_off);
            self.masm.sub_imm64(TargetRegs::IP0, TargetRegs::IP0, 1);
            self.masm.emit_raw(|e| {
                e.lsl_imm(TargetRegs::IP1, TargetRegs::IP0, 3);
                e.add(TargetRegs::IP1, SCRATCH1, TargetRegs::IP1);
            });
            self.masm
                .str_gp(GpMemWidth::X64, XZR, TargetRegs::IP1, slots_off);
            self.masm
                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, top_off);
            self.masm.add_imm64(SCRATCH2, SCRATCH2, 1);
            self.masm
                .add_imm64(TargetRegs::IP1, SCRATCH1, seq_off as i64);
            self.masm.emit_raw(|e| e.stlr(SCRATCH2, TargetRegs::IP1));
            self.masm.b(done_lbl);

            self.masm.bind(exit_not_thin0_lbl);
            self.masm.mov_imm32(TargetRegs::IP0, STATE_OWNER as i32);
            self.masm
                .emit_raw(|e| e.tst_w(SCRATCH1, TargetRegs::IP0));
            self.masm.b_cond(Cond::NE, exit_inflated_lbl);

            self.masm.mov_imm32(TargetRegs::IP0, ONE_REC as i32);
            self.masm
                .emit_raw(|e| e.sub_w(SCRATCH1, SCRATCH2, TargetRegs::IP0));
            self.masm
                .add_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm
                .cas32_seqcst(SCRATCH1, SCRATCH0, SCRATCH2, SCRATCH1);
            self.masm
                .sub_imm64(SCRATCH0, SCRATCH0, MARK_WORD_OFFSET as i64);
            self.masm.cbz_w(SCRATCH1, slow_lbl);
            self.masm.b(done_lbl);

            self.masm.bind(exit_inflated_lbl);
            self.masm.tbnz(SCRATCH2, 0, slow_lbl);
            self.masm.tbz(SCRATCH2, 1, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, THREAD_REG, held_disp);
            self.masm.cbz(SCRATCH1, slow_lbl);
            let lease_found_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, lb_monitor);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_key);
            self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
            if two_way {
                self.masm.b_cond(Cond::EQ, lease_found_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, lb_monitor2);
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_key2);
                self.masm.cmp_rr(SCRATCH0, TargetRegs::IP0, false);
                self.masm.b_cond(Cond::NE, slow_lbl);
                self.masm.bind(lease_found_lbl);
            } else {
                self.masm.b_cond(Cond::NE, slow_lbl);
            }
            self.masm.cbz(SCRATCH2, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, lb_epoch_addr);
            self.masm.cbz(TargetRegs::IP0, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP0, 0);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH1, lb_epoch);
            self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
            self.masm.b_cond(Cond::NE, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH1, lb_owner);
            self.masm.cbz(SCRATCH1, slow_lbl);

            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, 0);
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, false);
            self.masm.b_cond(Cond::NE, slow_lbl);

            let final_inflated_exit_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.cmp_imm_w_any(TargetRegs::IP0, 1);
            self.masm.b_cond(Cond::LO, slow_lbl);
            self.masm.b_cond(Cond::EQ, final_inflated_exit_lbl);
            self.masm.sub_imm64(TargetRegs::IP0, TargetRegs::IP0, 1);
            self.masm
                .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.b(done_lbl);

            self.masm.bind(final_inflated_exit_lbl);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH2, m_jfr);
            self.masm.cbnz_w(TargetRegs::IP0, slow_lbl);
            self.masm
                .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, m_seed);
            self.masm.cbnz(TargetRegs::IP0, slow_lbl);

            if inflated_exit_precheck_enabled() {
                let do_release_lbl = self.masm.new_label();
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_waiters);
                self.masm.cbz_w(TargetRegs::IP0, do_release_lbl);
                if heir {
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, m_heir);
                    self.masm.cbnz(TargetRegs::IP0, slow_lbl);
                }
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH2, m_succ);
                self.masm.cbnz_w(TargetRegs::IP0, do_release_lbl);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_spinners);
                self.masm.cbz_w(TargetRegs::IP0, slow_lbl);
                self.masm.bind(do_release_lbl);
            }

            if !sticky_count {
                self.masm
                    .str_gp(GpMemWidth::W32U, XZR, SCRATCH2, m_count);
            }
            self.masm.emit_raw(|e| {
                e.stlr(XZR, SCRATCH2);
                e.dmb_ish();
            });

            let wake_owed_lbl = self.masm.new_label();
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_waiters);
            self.masm.cbz_w(TargetRegs::IP0, exit_join_lock_stack_lbl);
            if heir {
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH2, m_heir);
                self.masm.cbnz(TargetRegs::IP0, wake_owed_lbl);
            }
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP0, SCRATCH2, m_succ);
            self.masm.cbnz_w(TargetRegs::IP0, exit_join_lock_stack_lbl);
            self.masm
                .ldr_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_spinners);
            self.masm.cbnz_w(TargetRegs::IP0, exit_join_lock_stack_lbl);

            self.masm.bind(wake_owed_lbl);
            self.emit_cas_owner_zero_to_me(SCRATCH2, SCRATCH1, exit_join_lock_stack_lbl);
            self.masm.mov_imm32(TargetRegs::IP0, 1);
            self.masm
                .str_gp(GpMemWidth::W32U, TargetRegs::IP0, SCRATCH2, m_count);
            self.masm.b(slow_lbl);
        }
    }

    fn emit_cas_owner_zero_to_me(&mut self, mon_reg: Reg, me_reg: Reg, fail_lbl: MasmLabel) {
        debug_assert!(
            mon_reg != TargetRegs::IP0
                && mon_reg != TargetRegs::IP1
                && me_reg != TargetRegs::IP0
                && me_reg != TargetRegs::IP1
        );
        if self.masm.cpu().has_lse {
            self.masm.mov_imm64(TargetRegs::IP0, 0);
            self.masm
                .emit_raw(|e| e.casal(TargetRegs::IP0, me_reg, mon_reg));
            self.masm.cbnz(TargetRegs::IP0, fail_lbl);
        } else {
            let retry_lbl = self.masm.new_label();
            let lost_lbl = self.masm.new_label();
            self.masm.bind(retry_lbl);
            self.masm
                .emit_raw(|e| e.ldaxr(TargetRegs::IP0, mon_reg));
            self.masm.cbnz(TargetRegs::IP0, lost_lbl);
            self.masm.emit_raw(|e| {
                let ok = e.stlxr(TargetRegs::IP1, me_reg, mon_reg);
                if !ok {
                    e.b(1 << 26);
                }
            });
            self.masm.cbnz_w(TargetRegs::IP1, retry_lbl);
            self.masm.full_fence();
            let ok_lbl = self.masm.new_label();
            self.masm.b(ok_lbl);
            self.masm.bind(lost_lbl);
            self.masm.full_fence();
            self.masm.b(fail_lbl);
            self.masm.bind(ok_lbl);
        }
    }

    pub(super) fn emit_self_lock_release_before_exc_return(&mut self) {
        let Some(lock) = self.graph.method_self_lock.as_ref() else {
            return;
        };
        if self.cur_site_node.is_some_and(|nid| lock.names_op(nid)) {
            return;
        }
        if self.alloc.context_slot_off <= 0 || self.helpers.monitor_exit == 0 {
            self.failed = true;
            return;
        }
        let mirror_slot = super::self_lock_mirror_slot_of(self.graph);
        if mirror_slot.is_none() && self.alloc.self_lock_obj_off <= 0 {
            self.failed = true;
            return;
        }
        let done_lbl = self.masm.new_label();
        if self.alloc.uses_thread_reg
            && self.helpers.get_current_thread != 0
            && self.helpers.monitor_block_offset_in_thread > 0
        {
            let slow_lbl = self.masm.new_label();
            if let Some(slot_addr) = mirror_slot {
                self.masm.mov_imm64(SCRATCH0, slot_addr as u64);
                self.masm.ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, 0);
            } else {
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH0,
                    TargetRegs::FP,
                    -self.alloc.self_lock_obj_off,
                );
            }
            self.emit_inline_thin_lock_fast_path(false, true, slow_lbl, done_lbl);
            self.masm.bind(slow_lbl);
        }
        self.masm.ldr_gp(
            GpMemWidth::X64,
            Reg::X0,
            TargetRegs::FP,
            -self.alloc.context_slot_off,
        );
        if let Some(slot_addr) = mirror_slot {
            self.masm.mov_imm64(Reg::X1, slot_addr as u64);
            self.masm.ldr_gp(GpMemWidth::X64, Reg::X1, Reg::X1, 0);
        } else {
            self.masm.ldr_gp(
                GpMemWidth::X64,
                Reg::X1,
                TargetRegs::FP,
                -self.alloc.self_lock_obj_off,
            );
        }
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.monitor_exit as u64);
        self.masm.call_reg(TargetRegs::IP0);
        self.masm.bind(done_lbl);
    }

}
