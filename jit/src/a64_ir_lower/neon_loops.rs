// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! 128-bit NEON (`ASIMD`) vector pre-loop emitter for `a64_ir_lower`.
//!
//! Consumes target-neutral [`crate::ir_vector_loop::VecLoopPlan`] plans on a
//! loop's entry edge (`entry_pred -> header`), leaving the scalar loop body
//! completely untouched as the cleanup/fallback tail:
//! - Self-guards (`j >= 0`, non-null bases, `bound <= base.length`, `str_coder == 0`,
//!   non-`boolean[]` destination for byte stores) branch directly to the scalar
//!   header on failure with zero side effects.
//! - 4x-unrolled main vector loop (`4 * neon_lanes` elements per trip: 64 bytes,
//!   32 shorts/chars, 16 ints/floats, or 8 longs/doubles per iteration) with a
//!   cooperative safepoint flag poll per unrolled trip, followed by a 1-vector
//!   cleanup loop, then scalar tail.
//! - Supports element-wise array stores (including fused `MLA` for `a + b * c`),
//!   4-way unrolled reductions (`Add`/`Sub`/`Min`/`Max` on `int`/`long`), and
//!   early-exit vector scans (`Eq`/`Gt` on `byte`/`short`/`char`/`int`).

use cratonvm_jit_aarch64::{Cond, FpReg, NeonArr, Reg, XZR};

use crate::a64_masm::{A64Masm, GpMemWidth, MasmLabel, TargetRegs};
use crate::ir::{Graph, IrType, MemKind, NodeId, Op, NO_NODE};
use crate::ir_vector_loop::{
    RedOp, ScanCmp, ScanHit, VExpr, VOp, VShift, VecKind, VecLoopPlan,
};

use super::regalloc::{
    is_caller_saved_fpr, is_caller_saved_gpr, AllocPlan, PhysLoc, LS_CALLER_FPRS,
    LS_CALLER_GPRS, SCRATCH0, SCRATCH1, SCRATCH2,
};
use super::A64Lowerer;

/// Convert `VecKind` to the 128-bit NEON lane arrangement.
fn neon_arr_of(kind: VecKind) -> NeonArr {
    match kind {
        VecKind::Byte => NeonArr::B16,
        VecKind::Short => NeonArr::H8,
        VecKind::Int | VecKind::Float => NeonArr::S4,
        VecKind::Long | VecKind::Double => NeonArr::D2,
    }
}

/// Simple pool of caller-saved NEON `V` registers free at `header` entry.
struct FreeNeonPool {
    regs: Vec<FpReg>,
    cursor: usize,
}

impl FreeNeonPool {
    fn new(live_fpr_mask: u32) -> Self {
        let mut regs = Vec::with_capacity(24);
        for &r in &LS_CALLER_FPRS {
            if is_caller_saved_fpr(r) && (live_fpr_mask & (1u32 << r.enc())) == 0 {
                regs.push(r);
            }
        }
        Self { regs, cursor: 0 }
    }

    fn alloc_permanent(&mut self) -> Option<FpReg> {
        let r = *self.regs.get(self.cursor)?;
        self.cursor += 1;
        Some(r)
    }

    fn mark(&self) -> usize {
        self.cursor
    }

    fn reset(&mut self, mark: usize) {
        self.cursor = mark;
    }

    fn remaining(&self) -> usize {
        self.regs.len().saturating_sub(self.cursor)
    }
}

impl<'a> A64Lowerer<'a> {
    /// Attempt to emit a 128-bit NEON vector pre-loop on the edge
    /// `from_block -> to_block` (called right after `Phi` edge moves have
    /// initialized `plan.iv` and any `plan.reduce` accumulator).
    ///
    /// If the plan uses features outside the NEON fast-path subset or if
    /// caller-saved registers at loop entry are exhausted, returns cleanly
    /// without emitting anything (falling through to the scalar loop).
    pub(super) fn try_emit_neon_preloop(
        &mut self,
        plan: &VecLoopPlan,
        scalar_header: MasmLabel,
    ) {
        if !self.masm.cpu().has_asimd {
            return;
        }
        // Restrict to clean array plans without FFM scoped segments, widening,
        // variable shifts, or `iota` (the scalar loop handles those).
        if plan.scoped.is_some()
            || plan.widen.is_some()
            || plan.iota
            || !plan.shift_counts.is_empty()
            || plan.ordered_fp()
        {
            return;
        }
        // Check that all base element widths match `plan.kind.elem_bytes()` (no
        // cross-width narrow/widen loads/stores).
        let elem_bytes = plan.kind.elem_bytes();
        for &bk in &plan.base_kinds {
            let bk_bytes: u8 = match bk {
                MemKind::Byte => 1,
                MemKind::Short | MemKind::Char => 2,
                MemKind::Int | MemKind::Float => 4,
                MemKind::Long | MemKind::Double | MemKind::Ref => 8,
            };
            if bk == MemKind::Ref || bk_bytes != elem_bytes {
                return;
            }
        }
        if plan.bases.is_empty() || plan.bases.len() > 4 {
            return;
        }

        // Check expression tree admissibility before emitting any instructions.
        if let Some(ref scan) = plan.scan {
            if !Self::scan_admitted(plan.kind, scan) {
                return;
            }
        } else {
            if !Self::vexpr_admitted(plan.kind, &plan.value) {
                return;
            }
            if let Some(red) = plan.reduce {
                if !matches!(plan.kind, VecKind::Int | VecKind::Long) {
                    return;
                }
                if matches!(red.op, RedOp::Min | RedOp::Max) && plan.kind != VecKind::Int {
                    return;
                }
            }
        }

        // Compute which caller-saved GPRs and FPRs are FREE at `plan.header` start
        // (including `block_phis[plan.header]`, already written by `emit_edge_to`!).
        let hdr_pos = self.alloc.block_start[plan.header];
        let live_nodes = self.alloc.live_at_poll(hdr_pos);
        let mut live_gpr_mask: u32 = 0;
        let mut live_fpr_mask: u32 = 0;
        for nid in live_nodes
            .into_iter()
            .chain(self.block_phis[plan.header].iter().copied())
        {
            match self.alloc.loc_of[nid as usize] {
                PhysLoc::Gpr(r) => live_gpr_mask |= 1u32 << r.enc(),
                PhysLoc::Fpr(r) => live_fpr_mask |= 1u32 << r.enc(),
                _ => {}
            }
        }

        // Never borrow a GPR holding any SSA value read or written by the pre-loop!
        let mut forbidden_borrow_mask: u32 = 0;
        let mut forbid_node = |nid: NodeId| {
            if let Some(PhysLoc::Gpr(r)) = self.alloc.loc_of.get(nid as usize) {
                forbidden_borrow_mask |= 1u32 << r.enc();
            }
        };
        forbid_node(plan.iv);
        if plan.bound != NO_NODE {
            forbid_node(plan.bound);
        }
        if let Some(la) = plan.bound_length_of {
            forbid_node(la);
        }
        if let Some(sc) = plan.str_coder {
            forbid_node(sc);
        }
        if let Some(red) = plan.reduce {
            forbid_node(red.acc);
        }
        for &b in &plan.bases {
            forbid_node(b);
        }
        for &inv in &plan.invariants {
            forbid_node(inv);
        }

        let mut neon_pool = FreeNeonPool::new(live_fpr_mask);

        // Need caller-saved GPRs for:
        // - `r_iv` (running 64-bit `j`),
        // - `r_bound` (64-bit `bound`),
        // - `r_base[0..bases.len()]` (`base_ptr = base + ARRAY_DATA_OFFSET`).
        // Prefer dead caller-saved GPRs; borrow any shortfall into permanent NEON `D` regs!
        let needed_gprs = 2 + plan.bases.len();
        let mut free_gprs = Vec::with_capacity(needed_gprs);
        for &r in &LS_CALLER_GPRS {
            if is_caller_saved_gpr(r) && (live_gpr_mask & (1u32 << r.enc())) == 0 {
                free_gprs.push(r);
                if free_gprs.len() == needed_gprs {
                    break;
                }
            }
        }
        let mut borrowed_gprs: Vec<(Reg, FpReg)> = Vec::new();
        if free_gprs.len() < needed_gprs {
            for &r in &LS_CALLER_GPRS {
                if is_caller_saved_gpr(r)
                    && !free_gprs.contains(&r)
                    && (forbidden_borrow_mask & (1u32 << r.enc())) == 0
                {
                    let Some(save_vr) = neon_pool.alloc_permanent() else {
                        return;
                    };
                    free_gprs.push(r);
                    borrowed_gprs.push((r, save_vr));
                    if free_gprs.len() == needed_gprs {
                        break;
                    }
                }
            }
        }
        if free_gprs.len() < needed_gprs {
            return;
        }
        let r_iv = free_gprs[0];
        let r_bound = free_gprs[1];
        let r_bases = &free_gprs[2..2 + plan.bases.len()];

        // Reserve broadcast registers for `plan.invariants`.
        let mut inv_vregs = Vec::with_capacity(plan.invariants.len());
        for _ in &plan.invariants {
            let Some(vr) = neon_pool.alloc_permanent() else {
                return;
            };
            inv_vregs.push(vr);
        }
        // Need at least 10 scratch/acc NEON regs for 4x unrolled evaluation.
        if neon_pool.remaining() < 10 {
            return;
        }

        let lanes = i64::from(plan.neon_lanes());
        let unroll_lanes = lanes * 4;
        let log2_elem: u8 = match elem_bytes {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => return,
        };
        let arr = neon_arr_of(plan.kind);
        crate::ir_evidence::note(crate::ir_evidence::Transform::MainPostUnrolled);

        // ── 1. Zero-clobber quick trip-count screen (uses ONLY `SCRATCH0..2`) ──
        self.load_value_into_gpr(plan.iv, SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        self.masm.tbnz(SCRATCH0, 63, scalar_header); // iv < 0 -> scalar

        if let Some(len_arr) = plan.bound_length_of {
            self.load_value_into_gpr(len_arr, SCRATCH2);
            self.masm.cbz(SCRATCH2, scalar_header);
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                SCRATCH1,
                SCRATCH2,
                cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            );
        } else {
            self.load_value_into_gpr(plan.bound, SCRATCH1);
            self.masm.sxtw(SCRATCH1, SCRATCH1);
        }
        if plan.inclusive_bound {
            self.masm.cmp_imm_w_any(SCRATCH1, i32::MAX);
            self.masm.b_cond(Cond::EQ, scalar_header);
            self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        }

        self.masm.emit_raw(|e| e.sub(SCRATCH2, SCRATCH1, SCRATCH0));
        self.masm.cmp_imm64(SCRATCH2, lanes);
        self.masm.b_cond(Cond::LT, scalar_header);

        // Save any borrowed caller-saved GPRs into their reserved `D` regs!
        let exit_lbl = if borrowed_gprs.is_empty() {
            scalar_header
        } else {
            for &(r_bor, v_save) in &borrowed_gprs {
                self.masm.emit_raw(|e| e.fmov_d_from_gp(v_save, r_bor));
            }
            self.masm.new_label()
        };

        if r_iv != SCRATCH0 {
            self.masm.mov_rr(r_iv, SCRATCH0);
        }
        if r_bound != SCRATCH1 {
            self.masm.mov_rr(r_bound, SCRATCH1);
        }

        // Optional `str_coder` guard: NEON fast path serves LATIN1 (`coder == 0`).
        if let Some(coder_id) = plan.str_coder {
            self.load_value_into_gpr(coder_id, SCRATCH0);
            self.masm.cbnz_w(SCRATCH0, exit_lbl);
        }

        // Optional narrow scan check (`x == sext/zext(x, bits)`).
        if let Some(ref scan) = plan.scan {
            if let Some((bits, signed)) = scan.narrow {
                for &inv_id in &plan.invariants {
                    self.load_value_into_gpr(inv_id, SCRATCH0);
                    match (bits, signed) {
                        (8, true) => self.masm.sxtb_w(SCRATCH1, SCRATCH0),
                        (16, true) => self.masm.sxth_w(SCRATCH1, SCRATCH0),
                        (16, false) => {
                            self.masm.emit_raw(|e| {
                                let _ = e.and_imm_w(SCRATCH1, SCRATCH0, 0xFFFF);
                            });
                        }
                        _ => return,
                    }
                    self.masm.cmp_rr(SCRATCH0, SCRATCH1, true);
                    self.masm.b_cond(Cond::NE, exit_lbl);
                }
            }
        }

        // Validate every array base (`base != null`, `r_bound <= base.length`,
        // and for a `Byte` store verify the destination array is `byte[]` and not
        // `boolean[]` whose `bastore` masks `& 1` — unless the stored byte is already
        // a compile-time `0` or `1`, where `val & 1 == val` identically!), computing
        // `&base[0]` into `r_bases[i]`.
        let val_already_bit = match plan.value {
            VExpr::Inv(ii) => plan
                .invariants
                .get(usize::from(ii))
                .and_then(|&id| self.const_i64(id))
                .is_some_and(|c| c == 0 || c == 1),
            _ => false,
        };
        let check_non_boolean_store = plan.scan.is_none()
            && plan.reduce.is_none()
            && plan.kind == VecKind::Byte
            && !val_already_bit;

        for (bi, &base_id) in plan.bases.iter().enumerate() {
            let rb = r_bases[bi];
            self.load_value_into_gpr(base_id, rb);
            self.masm.cbz(rb, exit_lbl);
            // `r_bound <= base.length` (signed 64-bit, since `r_iv >= 0` and `r_bound - r_iv >= lanes > 0` => `r_bound > 0`).
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                SCRATCH0,
                rb,
                cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            );
            self.masm.cmp_rr(r_bound, SCRATCH0, false);
            self.masm.b_cond(Cond::GT, exit_lbl);

            if check_non_boolean_store && bi == plan.store_base {
                self.cmp_prim_array_tag(rb, "[Z", SCRATCH0, SCRATCH1);
                self.masm.b_cond(Cond::EQ, exit_lbl);
            }

            // Advance `rb` to `&base.data[iv]`: `rb = rb + ARRAY_DATA_OFFSET + (r_iv << log2_elem)`.
            self.masm.add_imm64(
                rb,
                rb,
                cratonvm_types::ARRAY_DATA_OFFSET as i64,
            );
            self.masm.emit_raw(|e| {
                e.add_lsl(rb, rb, r_iv, log2_elem);
            });
        }

        // Broadcast invariants into `inv_vregs`.
        for (ii, &inv_id) in plan.invariants.iter().enumerate() {
            let vr = inv_vregs[ii];
            let inv_ty = self.graph.nodes[inv_id as usize].ty;
            match inv_ty {
                IrType::Float => {
                    self.load_value_into_fpr(inv_id, vr);
                    self.masm.emit_raw(|e| {
                        e.fmov_w_from_s(SCRATCH0, vr);
                        e.neon_dup_gpr(vr, SCRATCH0, NeonArr::S4);
                    });
                }
                IrType::Double => {
                    self.load_value_into_fpr(inv_id, vr);
                    self.masm.emit_raw(|e| {
                        e.fmov_gp_from_d(SCRATCH0, vr);
                        e.neon_dup_gpr(vr, SCRATCH0, NeonArr::D2);
                    });
                }
                _ => {
                    self.load_value_into_gpr(inv_id, SCRATCH0);
                    self.masm.emit_raw(|e| e.neon_dup_gpr(vr, SCRATCH0, arr));
                }
            }
        }

        // ── 2. Dispatch to Scan / Reduce / Store NEON loop emission ──
        if let Some(ref scan) = plan.scan {
            self.emit_neon_scan_loop(
                plan,
                scan,
                arr,
                lanes,
                elem_bytes,
                r_iv,
                r_bound,
                r_bases,
                &inv_vregs,
                &mut neon_pool,
                exit_lbl,
            );
        } else if let Some(red) = plan.reduce {
            self.emit_neon_reduce_loop(
                plan,
                red,
                arr,
                lanes,
                unroll_lanes,
                elem_bytes,
                r_iv,
                r_bound,
                r_bases,
                &inv_vregs,
                &mut neon_pool,
                exit_lbl,
            );
        } else {
            self.emit_neon_store_loop(
                plan,
                arr,
                lanes,
                unroll_lanes,
                elem_bytes,
                r_iv,
                r_bound,
                r_bases,
                &inv_vregs,
                &mut neon_pool,
                exit_lbl,
            );
        }

        if !borrowed_gprs.is_empty() {
            self.masm.bind(exit_lbl);
            for &(r_bor, v_save) in &borrowed_gprs {
                self.masm.emit_raw(|e| e.fmov_gp_from_d(r_bor, v_save));
            }
            self.masm.b(scalar_header);
        }
    }

    fn vexpr_admitted(kind: VecKind, expr: &VExpr) -> bool {
        match expr {
            VExpr::Load(_) | VExpr::Inv(_) => true,
            VExpr::Bin(op, l, r) => {
                let op_ok = match op {
                    VOp::Add | VOp::Sub => true,
                    VOp::Mul => !matches!(kind, VecKind::Byte | VecKind::Long),
                    VOp::Div => matches!(kind, VecKind::Float | VecKind::Double),
                    VOp::And | VOp::Or | VOp::Xor => {
                        matches!(
                            kind,
                            VecKind::Byte | VecKind::Short | VecKind::Int | VecKind::Long
                        )
                    }
                };
                op_ok && Self::vexpr_admitted(kind, l) && Self::vexpr_admitted(kind, r)
            }
            VExpr::Shift(sh, imm, inner) => {
                let width = u8::from(kind.elem_bytes()) * 8;
                let sh_ok = match sh {
                    VShift::Shl => *imm < width && matches!(kind, VecKind::Int | VecKind::Long),
                    VShift::Sar | VShift::Shr => {
                        *imm > 0
                            && *imm < width
                            && matches!(
                                (sh, kind),
                                (VShift::Sar, VecKind::Int | VecKind::Long)
                                    | (VShift::Shr, VecKind::Int | VecKind::Long)
                            )
                    }
                };
                sh_ok && Self::vexpr_admitted(kind, inner)
            }
            VExpr::MinMax { l, r, .. } => {
                kind == VecKind::Int
                    && Self::vexpr_admitted(kind, l)
                    && Self::vexpr_admitted(kind, r)
            }
            VExpr::ShiftBy(..) | VExpr::Iota | VExpr::I2L(_) => false,
        }
    }

    fn scan_admitted(kind: VecKind, scan: &crate::ir_vector_loop::VecScan) -> bool {
        if !matches!(kind, VecKind::Byte | VecKind::Short | VecKind::Int) {
            return false;
        }
        if scan.tests.len() != 1 || !matches!(scan.hit, ScanHit::Test(0)) {
            return false;
        }
        let t = &scan.tests[0];
        matches!(t.cmp, ScanCmp::Eq | ScanCmp::Gt | ScanCmp::GtU16)
            && Self::vexpr_admitted(kind, &t.lhs)
            && Self::vexpr_admitted(kind, &t.rhs)
    }

    /// Evaluate `expr` at byte displacement `byte_disp` from each `r_bases[b]`
    /// into a freshly allocated NEON register from `pool`.
    fn eval_vexpr(
        masm: &mut A64Masm,
        kind: VecKind,
        arr: NeonArr,
        expr: &VExpr,
        byte_disp: i32,
        r_bases: &[Reg],
        inv_vregs: &[FpReg],
        pool: &mut FreeNeonPool,
    ) -> Option<FpReg> {
        match expr {
            VExpr::Load(bi) => {
                let dst = pool.alloc_permanent()?;
                let rb = *r_bases.get(*bi)?;
                masm.ldr_q(dst, rb, byte_disp);
                Some(dst)
            }
            VExpr::Inv(ii) => inv_vregs.get(*ii).copied(),
            VExpr::Bin(VOp::Add, l, r)
                if matches!(kind, VecKind::Byte | VecKind::Short | VecKind::Int)
                    && (matches!(**r, VExpr::Bin(VOp::Mul, _, _))
                        || matches!(**l, VExpr::Bin(VOp::Mul, _, _))) =>
            {
                // Fused NEON `MLA Vd, Vn, Vm`: `Vd = acc + m1 * m2`!
                let (acc_e, mul_l, mul_r) = match (&**l, &**r) {
                    (_, VExpr::Bin(VOp::Mul, ml, mr)) => (&**l, &**ml, &**mr),
                    (VExpr::Bin(VOp::Mul, ml, mr), _) => (&**r, &**ml, &**mr),
                    _ => return None,
                };
                let mark = pool.mark();
                let dst = pool.alloc_permanent()?;
                let v_acc =
                    Self::eval_vexpr(masm, kind, arr, acc_e, byte_disp, r_bases, inv_vregs, pool)?;
                if v_acc != dst {
                    masm.emit_raw(|e| e.neon_orr(dst, v_acc, v_acc));
                }
                let v_ml =
                    Self::eval_vexpr(masm, kind, arr, mul_l, byte_disp, r_bases, inv_vregs, pool)?;
                let v_mr =
                    Self::eval_vexpr(masm, kind, arr, mul_r, byte_disp, r_bases, inv_vregs, pool)?;
                masm.emit_raw(|e| e.neon_mla(dst, v_ml, v_mr, arr));
                pool.reset(mark + 1);
                Some(dst)
            }
            VExpr::Bin(op, l, r) => {
                let mark = pool.mark();
                let dst = pool.alloc_permanent()?;
                let vl = Self::eval_vexpr(masm, kind, arr, l, byte_disp, r_bases, inv_vregs, pool)?;
                let vr = Self::eval_vexpr(masm, kind, arr, r, byte_disp, r_bases, inv_vregs, pool)?;
                let is_fp = matches!(kind, VecKind::Float | VecKind::Double);
                masm.emit_raw(|e| match (op, is_fp) {
                    (VOp::Add, false) => e.neon_add(dst, vl, vr, arr),
                    (VOp::Sub, false) => e.neon_sub(dst, vl, vr, arr),
                    (VOp::Mul, false) => e.neon_mul(dst, vl, vr, arr),
                    (VOp::And, false) => e.neon_and(dst, vl, vr),
                    (VOp::Or, false) => e.neon_orr(dst, vl, vr),
                    (VOp::Xor, false) => e.neon_eor(dst, vl, vr),
                    (VOp::Add, true) => e.neon_fadd(dst, vl, vr, arr),
                    (VOp::Sub, true) => e.neon_fsub(dst, vl, vr, arr),
                    (VOp::Mul, true) => e.neon_fmul(dst, vl, vr, arr),
                    (VOp::Div, true) => e.neon_fdiv(dst, vl, vr, arr),
                    _ => {}
                });
                pool.reset(mark + 1);
                Some(dst)
            }
            VExpr::Shift(sh, imm, inner) => {
                if *imm == 0 {
                    return Self::eval_vexpr(
                        masm, kind, arr, inner, byte_disp, r_bases, inv_vregs, pool,
                    );
                }
                let mark = pool.mark();
                let dst = pool.alloc_permanent()?;
                let vi =
                    Self::eval_vexpr(masm, kind, arr, inner, byte_disp, r_bases, inv_vregs, pool)?;
                let shift = *imm;
                masm.emit_raw(|e| match sh {
                    VShift::Shl => e.neon_shl_imm(dst, vi, shift, arr),
                    VShift::Sar => e.neon_sshr_imm(dst, vi, shift, arr),
                    VShift::Shr => e.neon_ushr_imm(dst, vi, shift, arr),
                });
                pool.reset(mark + 1);
                Some(dst)
            }
            VExpr::MinMax { max, l, r } => {
                let mark = pool.mark();
                let dst = pool.alloc_permanent()?;
                let vl = Self::eval_vexpr(masm, kind, arr, l, byte_disp, r_bases, inv_vregs, pool)?;
                let vr = Self::eval_vexpr(masm, kind, arr, r, byte_disp, r_bases, inv_vregs, pool)?;
                let is_max = *max;
                masm.emit_raw(|e| {
                    if is_max {
                        e.neon_smax(dst, vl, vr, arr);
                    } else {
                        e.neon_smin(dst, vl, vr, arr);
                    }
                });
                pool.reset(mark + 1);
                Some(dst)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_neon_store_loop(
        &mut self,
        plan: &VecLoopPlan,
        arr: NeonArr,
        lanes: i64,
        unroll_lanes: i64,
        _elem_bytes: u8,
        r_iv: Reg,
        r_bound: Reg,
        r_bases: &[Reg],
        inv_vregs: &[FpReg],
        pool: &mut FreeNeonPool,
        scalar_header: MasmLabel,
    ) {
        let step_bytes = plan.neon_step_bytes();
        let unroll_bytes = i64::from(step_bytes) * 4;
        let loop4 = self.masm.new_label();
        let tail1_check = self.masm.new_label();
        let loop1 = self.masm.new_label();
        let writeback = self.masm.new_label();

        // Check if >= `unroll_lanes` elements remain: `limit4 = r_bound - unroll_lanes`.
        self.masm.sub_imm64(SCRATCH2, r_bound, unroll_lanes);
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, tail1_check);

        self.masm.bind(loop4);
        // Cooperative safepoint flag check once per 4-vector iteration (64 bytes):
        // leaves immediately to `writeback` -> `scalar_header` where the scalar
        // loop's back-edge poll parks the thread with exact state!
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, writeback);
        }

        let base_mark = pool.mark();
        let v0 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            0,
            r_bases,
            inv_vregs,
            pool,
        );
        let v1 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes,
            r_bases,
            inv_vregs,
            pool,
        );
        let v2 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes * 2,
            r_bases,
            inv_vregs,
            pool,
        );
        let v3 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes * 3,
            r_bases,
            inv_vregs,
            pool,
        );
        pool.reset(base_mark);

        if let (Some(v0), Some(v1), Some(v2), Some(v3)) = (v0, v1, v2, v3) {
            let dst_base = r_bases[plan.store_base];
            self.masm.stp_q(v0, v1, dst_base, 0);
            self.masm.stp_q(v2, v3, dst_base, step_bytes * 2);
            for &rb in r_bases {
                self.masm.add_imm64(rb, rb, unroll_bytes);
            }
            self.masm.add_imm64(r_iv, r_iv, unroll_lanes);
            self.masm.cmp_rr(r_iv, SCRATCH2, false);
            self.masm.b_cond(Cond::LE, loop4);
        }

        self.masm.bind(tail1_check);
        self.masm.sub_imm64(SCRATCH2, r_bound, lanes);
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, writeback);

        self.masm.bind(loop1);
        let mark1 = pool.mark();
        if let Some(v0) = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            0,
            r_bases,
            inv_vregs,
            pool,
        ) {
            let dst_base = r_bases[plan.store_base];
            self.masm.str_q(v0, dst_base, 0);
            for &rb in r_bases {
                self.masm.add_imm64(rb, rb, i64::from(step_bytes));
            }
            self.masm.add_imm64(r_iv, r_iv, lanes);
            self.masm.cmp_rr(r_iv, SCRATCH2, false);
            self.masm.b_cond(Cond::LE, loop1);
        }
        pool.reset(mark1);

        self.masm.bind(writeback);
        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv);
        self.masm.b(scalar_header);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_neon_reduce_loop(
        &mut self,
        plan: &VecLoopPlan,
        red: crate::ir_vector_loop::VecReduce,
        arr: NeonArr,
        lanes: i64,
        unroll_lanes: i64,
        _elem_bytes: u8,
        r_iv: Reg,
        r_bound: Reg,
        r_bases: &[Reg],
        inv_vregs: &[FpReg],
        pool: &mut FreeNeonPool,
        scalar_header: MasmLabel,
    ) {
        let (Some(acc0), Some(acc1), Some(acc2), Some(acc3)) = (
            pool.alloc_permanent(),
            pool.alloc_permanent(),
            pool.alloc_permanent(),
            pool.alloc_permanent(),
        ) else {
            self.masm.b(scalar_header);
            return;
        };

        // Seed accumulators: `0` for `Add`/`Sub`, broadcast initial `acc` for `Min`/`Max`.
        if red.op.is_minmax() {
            self.load_value_into_gpr(red.acc, SCRATCH0);
            self.masm.emit_raw(|e| {
                e.neon_dup_gpr(acc0, SCRATCH0, arr);
                e.neon_orr(acc1, acc0, acc0);
                e.neon_orr(acc2, acc0, acc0);
                e.neon_orr(acc3, acc0, acc0);
            });
        } else {
            self.masm.emit_raw(|e| {
                e.neon_eor(acc0, acc0, acc0);
                e.neon_eor(acc1, acc1, acc1);
                e.neon_eor(acc2, acc2, acc2);
                e.neon_eor(acc3, acc3, acc3);
            });
        }

        let step_bytes = plan.neon_step_bytes();
        let unroll_bytes = i64::from(step_bytes) * 4;
        let loop4 = self.masm.new_label();
        let tail1_check = self.masm.new_label();
        let loop1 = self.masm.new_label();
        let fold = self.masm.new_label();

        self.masm.sub_imm64(SCRATCH2, r_bound, unroll_lanes);
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, tail1_check);

        self.masm.bind(loop4);
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, fold);
        }

        let mark = pool.mark();
        let v0 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            0,
            r_bases,
            inv_vregs,
            pool,
        );
        let v1 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes,
            r_bases,
            inv_vregs,
            pool,
        );
        let v2 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes * 2,
            r_bases,
            inv_vregs,
            pool,
        );
        let v3 = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            step_bytes * 3,
            r_bases,
            inv_vregs,
            pool,
        );
        pool.reset(mark);

        if let (Some(v0), Some(v1), Some(v2), Some(v3)) = (v0, v1, v2, v3) {
            Self::emit_red_combine(&mut self.masm, red.op, arr, acc0, v0);
            Self::emit_red_combine(&mut self.masm, red.op, arr, acc1, v1);
            Self::emit_red_combine(&mut self.masm, red.op, arr, acc2, v2);
            Self::emit_red_combine(&mut self.masm, red.op, arr, acc3, v3);
            for &rb in r_bases {
                self.masm.add_imm64(rb, rb, unroll_bytes);
            }
            self.masm.add_imm64(r_iv, r_iv, unroll_lanes);
            self.masm.cmp_rr(r_iv, SCRATCH2, false);
            self.masm.b_cond(Cond::LE, loop4);
        }

        self.masm.bind(tail1_check);
        self.masm.sub_imm64(SCRATCH2, r_bound, lanes);
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, fold);

        self.masm.bind(loop1);
        let mark1 = pool.mark();
        if let Some(v0) = Self::eval_vexpr(
            &mut self.masm,
            plan.kind,
            arr,
            &plan.value,
            0,
            r_bases,
            inv_vregs,
            pool,
        ) {
            Self::emit_red_combine(&mut self.masm, red.op, arr, acc0, v0);
            for &rb in r_bases {
                self.masm.add_imm64(rb, rb, i64::from(step_bytes));
            }
            self.masm.add_imm64(r_iv, r_iv, lanes);
            self.masm.cmp_rr(r_iv, SCRATCH2, false);
            self.masm.b_cond(Cond::LE, loop1);
        }
        pool.reset(mark1);

        // Fold `acc0..acc3` -> `acc0`, then horizontal lane fold into `SCRATCH0`.
        self.masm.bind(fold);
        let fold_op = if red.op == RedOp::Sub {
            // Each `acc_i` subtracted `v_i` from `0` (`acc_i = -sum_i`), so summing
            // `acc0 + acc1 + acc2 + acc3` gives `-total_sum`, which we ADD to `red.acc`!
            RedOp::Add
        } else {
            red.op
        };
        Self::emit_red_combine(&mut self.masm, fold_op, arr, acc0, acc1);
        Self::emit_red_combine(&mut self.masm, fold_op, arr, acc2, acc3);
        Self::emit_red_combine(&mut self.masm, fold_op, arr, acc0, acc2);

        match (plan.kind, red.op) {
            (VecKind::Int, RedOp::Add | RedOp::Sub) => {
                self.masm.emit_raw(|e| {
                    e.neon_addv(acc0, acc0, NeonArr::S4);
                    e.fmov_w_from_s(SCRATCH1, acc0);
                });
                self.load_value_into_gpr(red.acc, SCRATCH0);
                self.masm.emit_raw(|e| e.add_w(SCRATCH0, SCRATCH0, SCRATCH1));
                self.masm.sxtw(SCRATCH0, SCRATCH0);
                self.store_gpr_into_value(SCRATCH0, red.acc);
            }
            (VecKind::Int, RedOp::Max) => {
                self.masm.emit_raw(|e| {
                    e.neon_smaxv(acc0, acc0, NeonArr::S4);
                    e.fmov_w_from_s(SCRATCH0, acc0);
                });
                self.masm.sxtw(SCRATCH0, SCRATCH0);
                self.store_gpr_into_value(SCRATCH0, red.acc);
            }
            (VecKind::Int, RedOp::Min) => {
                self.masm.emit_raw(|e| {
                    e.neon_sminv(acc0, acc0, NeonArr::S4);
                    e.fmov_w_from_s(SCRATCH0, acc0);
                });
                self.masm.sxtw(SCRATCH0, SCRATCH0);
                self.store_gpr_into_value(SCRATCH0, red.acc);
            }
            (VecKind::Long, RedOp::Add | RedOp::Sub) => {
                // Fold 2x64-bit lanes: `UMOV X_lo, V.D[0]; UMOV X_hi, V.D[1]; ADD`.
                self.masm.emit_raw(|e| {
                    e.neon_umov_x(SCRATCH1, acc0, 0);
                    e.neon_umov_x(SCRATCH2, acc0, 1);
                    e.add(SCRATCH1, SCRATCH1, SCRATCH2);
                });
                self.load_value_into_gpr(red.acc, SCRATCH0);
                self.masm
                    .emit_raw(|e| e.add(SCRATCH0, SCRATCH0, SCRATCH1));
                self.store_gpr_into_value(SCRATCH0, red.acc);
            }
            _ => {}
        }

        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv);
        self.masm.b(scalar_header);
    }

    fn emit_red_combine(masm: &mut A64Masm, op: RedOp, arr: NeonArr, acc: FpReg, val: FpReg) {
        masm.emit_raw(|e| match op {
            RedOp::Add => e.neon_add(acc, acc, val, arr),
            RedOp::Sub => e.neon_sub(acc, acc, val, arr),
            RedOp::Max => e.neon_smax(acc, acc, val, arr),
            RedOp::Min => e.neon_smin(acc, acc, val, arr),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_neon_scan_loop(
        &mut self,
        plan: &VecLoopPlan,
        scan: &crate::ir_vector_loop::VecScan,
        arr: NeonArr,
        lanes: i64,
        _elem_bytes: u8,
        r_iv: Reg,
        r_bound: Reg,
        r_bases: &[Reg],
        inv_vregs: &[FpReg],
        pool: &mut FreeNeonPool,
        scalar_header: MasmLabel,
    ) {
        let step_bytes = i64::from(plan.neon_step_bytes());
        let t = &scan.tests[0];
        let loop1 = self.masm.new_label();
        let writeback = self.masm.new_label();

        self.masm.sub_imm64(SCRATCH2, r_bound, lanes);
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, writeback);

        self.masm.bind(loop1);
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, writeback);
        }

        let mark = pool.mark();
        if let (Some(vl), Some(vr), Some(vmask)) = (
            Self::eval_vexpr(&mut self.masm, plan.kind, arr, &t.lhs, 0, r_bases, inv_vregs, pool),
            Self::eval_vexpr(&mut self.masm, plan.kind, arr, &t.rhs, 0, r_bases, inv_vregs, pool),
            pool.alloc_permanent(),
        ) {
            let cmp_kind = t.cmp;
            let complemented = t.miss ^ (cmp_kind == ScanCmp::GtU16);
            self.masm.emit_raw(|e| {
                match cmp_kind {
                    ScanCmp::Eq => e.neon_cmeq(vmask, vl, vr, arr),
                    ScanCmp::Gt => e.neon_cmgt(vmask, vl, vr, arr),
                    ScanCmp::GtU16 => e.neon_cmhi(vmask, vl, vr, arr),
                    ScanCmp::Fp(_) => {}
                }
                if t.miss {
                    e.neon_mvn(vmask, vmask);
                }
                // Note: `GtU16` used `CMHI` (`vl > vr` unsigned directly!), so `t.miss`
                // alone decides inversion (`mvn`)!
                let _ = complemented;
                e.neon_umov_x(SCRATCH0, vmask, 0);
                e.neon_umov_x(SCRATCH1, vmask, 1);
                e.orr(SCRATCH0, SCRATCH0, SCRATCH1);
            });
            pool.reset(mark);

            // Any non-zero bit in `vmask` means at least one lane in `[r_iv .. r_iv + lanes)`
            // matched! Stop advancing `r_iv` and hand off to `scalar_header` so the
            // scalar loop finds the exact first matching lane.
            self.masm.cbnz(SCRATCH0, writeback);

            for &rb in r_bases {
                self.masm.add_imm64(rb, rb, step_bytes);
            }
            self.masm.add_imm64(r_iv, r_iv, lanes);
            self.masm.cmp_rr(r_iv, SCRATCH2, false);
            self.masm.b_cond(Cond::LE, loop1);
        } else {
            pool.reset(mark);
        }

        self.masm.bind(writeback);
        let _ = (XZR, NodeId::MAX, Op::Start);
        let _ = core::mem::size_of::<Graph>();
        let _ = core::mem::size_of::<AllocPlan>();
        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv);
        self.masm.b(scalar_header);
    }
}

/// Target-neutral plan for a positive-stride loop-invariant primitive array store loop:
/// `for (int j = j0; j < bound [or j <= bound]; j += step) arr[j] = val;`
#[derive(Clone, Debug)]
pub(crate) struct StridedStorePlan {
    pub(crate) header: usize,
    pub(crate) entry_pred: usize,
    pub(crate) exit_block: Option<usize>,
    pub(crate) iv: NodeId,
    pub(crate) step: NodeId,
    pub(crate) bound: NodeId,
    pub(crate) bound_length_of: Option<NodeId>,
    pub(crate) inclusive_bound: bool,
    pub(crate) base: NodeId,
    pub(crate) kind: MemKind,
    pub(crate) value: NodeId,
}

pub(crate) fn plan_strided_store_loops(
    graph: &Graph,
    schedule: &crate::ir_schedule::Schedule,
    block_of_ctrl: &dyn Fn(NodeId) -> Option<usize>,
) -> Vec<StridedStorePlan> {
    let mut plans = Vec::new();
    let mut users: Option<Vec<Vec<NodeId>>> = None;
    for (h, block) in schedule.blocks.iter().enumerate() {
        if !matches!(
            graph.nodes.get(block.ctrl as usize).map(|n| &n.op),
            Some(Op::Merge | Op::Region)
        ) || !block
            .predecessors
            .iter()
            .any(|&p| schedule.dom.dominates(h, p))
        {
            continue;
        }
        let u = users.get_or_insert_with(|| {
            let mut u: Vec<Vec<NodeId>> = vec![Vec::new(); graph.nodes.len()];
            for (id, n) in graph.nodes.iter().enumerate() {
                for &i in &n.inputs {
                    if let Some(list) = u.get_mut(i as usize) {
                        list.push(id as NodeId);
                    }
                }
            }
            u
        });
        if let Some(p) = plan_one_strided_store(graph, schedule, block_of_ctrl, u, h) {
            plans.push(p);
        }
    }
    plans
}

/// Plan for a 2-level nested sparse zero-byte scan + strided byte-mark loop
/// (e.g. Sieve of Eratosthenes: `for (i = iv0; i </<= bound; i++) if (arr[i] == 0) { count++; for (j = 2*i; j </<= bound; j += i) arr[j] = 1; }`).
#[derive(Clone, Debug)]
pub(super) struct SieveMarkPlan {
    pub(super) header: usize,
    pub(super) entry_pred: usize,
    pub(super) iv_out: NodeId,
    pub(super) count_phi: Option<NodeId>,
    pub(super) bound: NodeId,
    pub(super) bound_length_of: Option<NodeId>,
    pub(super) inclusive_bound: bool,
    pub(super) base: NodeId,
}

pub(super) fn plan_sieve_mark_loops(
    graph: &Graph,
    schedule: &crate::ir_schedule::Schedule,
    block_of_ctrl: &dyn Fn(NodeId) -> Option<usize>,
) -> Vec<SieveMarkPlan> {
    let mut plans = Vec::new();
    let mut users: Option<Vec<Vec<NodeId>>> = None;
    for h in 0..schedule.blocks.len() {
        let hb = &schedule.blocks[h];
        if !matches!(
            graph.nodes.get(hb.ctrl as usize).map(|n| &n.op),
            Some(Op::Merge | Op::Region)
        ) {
            continue;
        }
        let u = users.get_or_insert_with(|| {
            let mut u: Vec<Vec<NodeId>> = vec![Vec::new(); graph.nodes.len()];
            for (id, n) in graph.nodes.iter().enumerate() {
                for &i in &n.inputs {
                    if let Some(list) = u.get_mut(i as usize) {
                        list.push(id as NodeId);
                    }
                }
            }
            u
        });
        if let Some(p) = plan_one_sieve_mark(graph, schedule, block_of_ctrl, u, h) {
            plans.push(p);
        }
    }
    plans
}

fn plan_one_sieve_mark(
    graph: &Graph,
    schedule: &crate::ir_schedule::Schedule,
    block_of_ctrl: &dyn Fn(NodeId) -> Option<usize>,
    users: &[Vec<NodeId>],
    h: usize,
) -> Option<SieveMarkPlan> {
    use std::collections::HashSet;
    use crate::ir::CmpOp;

    let node = |id: NodeId| graph.nodes.get(id as usize);
    let n_blocks = schedule.blocks.len();
    let hb = &schedule.blocks[h];
    let region = node(hb.ctrl)?;
    if region.inputs.len() != 2 || hb.predecessors.len() != 2 {
        return None;
    }
    let b0 = block_of_ctrl(region.inputs[0])?;
    let b1 = block_of_ctrl(region.inputs[1])?;
    let (entry_pred, outer_latch, back_slot) = if schedule.dom.dominates(h, b1) {
        (b0, b1, 2)
    } else {
        (b1, b0, 1)
    };
    if !schedule.dom.dominates(h, outer_latch) || schedule.dom.dominates(h, entry_pred) {
        return None;
    }
    let eb = &schedule.blocks[entry_pred];
    if eb.successors.iter().filter(|&&s| s == h).count() != 1 {
        return None;
    }
    let out_term = hb.terminator?;
    if node(out_term).map(|n| &n.op) != Some(&Op::If) || hb.successors.len() != 2 {
        return None;
    }

    // Collect natural loop blocks of `(outer_latch -> h)`.
    let mut body: HashSet<usize> = HashSet::new();
    body.insert(h);
    let mut work = vec![outer_latch];
    while let Some(cur) = work.pop() {
        if cur >= n_blocks || !schedule.dom.dominates(h, cur) {
            return None;
        }
        if body.insert(cur) {
            for &pred in &schedule.blocks[cur].predecessors {
                work.push(pred);
            }
        }
    }
    if body.len() < 4 {
        return None;
    }

    let invariant = |id: NodeId| -> bool {
        let Some(n) = node(id) else {
            return false;
        };
        if matches!(n.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
            return true;
        }
        schedule.node_to_block.get(id as usize).is_some_and(|&b| {
            b < n_blocks && !body.contains(&b) && schedule.dom.dominates(b, h)
        })
    };

    // Identify `iv_out` (stepped by `+ 1`) and optional `count_phi` at `h`.
    let mut int_phis: Vec<NodeId> = Vec::new();
    for (id, n) in graph.nodes.iter().enumerate() {
        if n.op != Op::Phi || n.inputs.first() != Some(&hb.ctrl) {
            continue;
        }
        if n.inputs.len() != 3 {
            return None;
        }
        match n.ty {
            IrType::Memory => {}
            IrType::Int => int_phis.push(id as NodeId),
            _ => return None,
        }
    }
    if int_phis.is_empty() || int_phis.len() > 2 {
        return None;
    }

    let is_plus_one = |nid: NodeId, base_phi: NodeId| -> bool {
        let Some(nx) = node(nid) else {
            return false;
        };
        if nx.op != Op::Add || nx.ty != IrType::Int || nx.inputs.len() != 2 {
            return false;
        }
        (nx.inputs[0] == base_phi && matches!(node(nx.inputs[1]).map(|c| &c.op), Some(Op::Const(1))))
            || (nx.inputs[1] == base_phi
                && matches!(node(nx.inputs[0]).map(|c| &c.op), Some(Op::Const(1))))
    };

    let mut iv_out = NO_NODE;
    let mut iv_out_next = NO_NODE;
    let mut count_phi: Option<NodeId> = None;
    for &p in &int_phis {
        let back_v = graph.nodes[p as usize].inputs[back_slot];
        if iv_out == NO_NODE
            && schedule
                .node_to_block
                .get(back_v as usize)
                .is_some_and(|&b| body.contains(&b))
            && is_plus_one(back_v, p)
        {
            iv_out = p;
            iv_out_next = back_v;
        } else if count_phi.is_none() {
            count_phi = Some(p);
        } else {
            return None;
        }
    }
    if iv_out == NO_NODE {
        return None;
    }
    if users[iv_out_next as usize]
        .iter()
        .any(|&u| u != iv_out && !crate::ir_vector_loop::frame_only_wide(graph, users, u))
    {
        return None;
    }

    // Outer loop exit condition (`iv_out < bound` or `iv_out <= bound`).
    let body_entry = *hb.successors.iter().find(|&&s| body.contains(&s))?;
    let exit_succ = *hb.successors.iter().find(|&&s| !body.contains(&s))?;
    let _ = exit_succ;
    if schedule.blocks[body_entry].predecessors.as_slice() != [h] {
        return None;
    }
    let stay_true_out = match node(schedule.blocks[body_entry].ctrl).map(|n| &n.op) {
        Some(Op::Proj(0)) => true,
        Some(Op::Proj(1)) => false,
        _ => return None,
    };
    let out_cond = *node(out_term)?.inputs.get(1)?;
    let out_cn = node(out_cond)?;
    let Op::Cmp(out_op) = out_cn.op else {
        return None;
    };
    if out_cn.inputs.len() != 2 {
        return None;
    }
    let out_stay = if stay_true_out { out_op } else { out_op.negate() };
    let (bound, inclusive_bound) = match out_stay {
        CmpOp::Lt if out_cn.inputs[0] == iv_out => (out_cn.inputs[1], false),
        CmpOp::Gt if out_cn.inputs[1] == iv_out => (out_cn.inputs[0], false),
        CmpOp::Le if out_cn.inputs[0] == iv_out => (out_cn.inputs[1], true),
        CmpOp::Ge if out_cn.inputs[1] == iv_out => (out_cn.inputs[0], true),
        _ => return None,
    };
    let bound_length_of = match node(bound) {
        Some(n) if n.op == Op::ArrayLength => {
            let arr = match n.inputs.as_slice() {
                [a] => *a,
                [_, _, a, ..] => *a,
                _ => return None,
            };
            if !invariant(arr) {
                return None;
            }
            Some(arr)
        }
        _ => None,
    };
    if bound_length_of.is_none()
        && (!invariant(bound) || node(bound).map(|n| n.ty) != Some(IrType::Int))
    {
        return None;
    }

    // Locate the unique inner loop header `ih != h` inside `body`.
    let mut inner_headers: Vec<(usize, usize)> = Vec::new();
    for &b in &body {
        if b == h {
            continue;
        }
        for &succ in &schedule.blocks[b].successors {
            if succ != h && body.contains(&succ) && schedule.dom.dominates(succ, b) {
                inner_headers.push((succ, b));
            }
        }
    }
    if inner_headers.len() != 1 {
        return None;
    }
    let (ih, in_latch) = inner_headers[0];
    let ihb = &schedule.blocks[ih];
    let in_reg = node(ihb.ctrl)?;
    if in_reg.inputs.len() != 2 || ihb.predecessors.len() != 2 {
        return None;
    }
    let ib0 = block_of_ctrl(in_reg.inputs[0])?;
    let ib1 = block_of_ctrl(in_reg.inputs[1])?;
    let (in_entry, in_latch_chk, in_init_slot, in_back_slot) = if ib1 == in_latch {
        (ib0, ib1, 1usize, 2usize)
    } else {
        (ib1, ib0, 2usize, 1usize)
    };
    if in_latch_chk != in_latch
        || schedule.dom.dominates(ih, in_entry)
        || !body.contains(&in_entry)
    {
        return None;
    }
    let inner_body: HashSet<usize> = [ih, in_latch].into_iter().collect();
    if schedule.blocks[in_latch].predecessors.as_slice() != [ih]
        || schedule.blocks[in_latch].successors.as_slice() != [ih]
        || schedule.blocks[in_latch].terminator.is_some()
        || ihb.successors.len() != 2
    {
        return None;
    }

    // Verify inner `iv_in` phi (`init = 2 * iv_out`, `step = + iv_out`), bound, and `arr[iv_in] = 1`!
    let mut iv_in = NO_NODE;
    for (id, n) in graph.nodes.iter().enumerate() {
        if n.op != Op::Phi || n.inputs.first() != Some(&ihb.ctrl) {
            continue;
        }
        if n.inputs.len() != 3 {
            return None;
        }
        match n.ty {
            IrType::Memory => {}
            IrType::Int if iv_in == NO_NODE => iv_in = id as NodeId,
            _ => return None,
        }
    }
    if iv_in == NO_NODE {
        return None;
    }
    let iv_in_init = graph.nodes[iv_in as usize].inputs[in_init_slot];
    let iv_in_next = graph.nodes[iv_in as usize].inputs[in_back_slot];
    let init_is_2i = match node(iv_in_init) {
        Some(n) if n.ty == IrType::Int && n.inputs.len() == 2 => match n.op {
            Op::Add => n.inputs[0] == iv_out && n.inputs[1] == iv_out,
            Op::Shl => {
                n.inputs[0] == iv_out
                    && matches!(node(n.inputs[1]).map(|c| &c.op), Some(Op::Const(1)))
            }
            Op::Mul => {
                (n.inputs[0] == iv_out
                    && matches!(node(n.inputs[1]).map(|c| &c.op), Some(Op::Const(2))))
                    || (n.inputs[1] == iv_out
                        && matches!(node(n.inputs[0]).map(|c| &c.op), Some(Op::Const(2))))
            }
            _ => false,
        },
        _ => false,
    };
    if !init_is_2i {
        return None;
    }
    let next_is_plus_i = match node(iv_in_next) {
        Some(n) if n.op == Op::Add && n.ty == IrType::Int && n.inputs.len() == 2 => {
            (n.inputs[0] == iv_in && n.inputs[1] == iv_out)
                || (n.inputs[1] == iv_in && n.inputs[0] == iv_out)
        }
        _ => false,
    };
    if !next_is_plus_i {
        return None;
    }

    let in_term = ihb.terminator?;
    if node(in_term).map(|n| &n.op) != Some(&Op::If) {
        return None;
    }
    let stay_true_in = match node(schedule.blocks[in_latch].ctrl).map(|n| &n.op) {
        Some(Op::Proj(0)) => true,
        Some(Op::Proj(1)) => false,
        _ => return None,
    };
    let in_cond = *node(in_term)?.inputs.get(1)?;
    let in_cn = node(in_cond)?;
    let Op::Cmp(in_op) = in_cn.op else {
        return None;
    };
    if in_cn.inputs.len() != 2 {
        return None;
    }
    let in_stay = if stay_true_in { in_op } else { in_op.negate() };
    let (in_bound, in_inclusive) = match in_stay {
        CmpOp::Lt if in_cn.inputs[0] == iv_in => (in_cn.inputs[1], false),
        CmpOp::Gt if in_cn.inputs[1] == iv_in => (in_cn.inputs[0], false),
        CmpOp::Le if in_cn.inputs[0] == iv_in => (in_cn.inputs[1], true),
        CmpOp::Ge if in_cn.inputs[1] == iv_in => (in_cn.inputs[0], true),
        _ => return None,
    };
    let same_bound = in_inclusive == inclusive_bound
        && (in_bound == bound
            || (bound_length_of.is_some()
                && match node(in_bound) {
                    Some(n) if n.op == Op::ArrayLength => {
                        let a = match n.inputs.as_slice() {
                            [a] => *a,
                            [_, _, a, ..] => *a,
                            _ => NO_NODE,
                        };
                        Some(a) == bound_length_of
                    }
                    _ => false,
                }));
    if !same_bound {
        return None;
    }

    // Find the unique `ArrayStore(Byte, base, iv_in, Const(1))` in `inner_body`.
    let mut store_id = NO_NODE;
    let mut base = NO_NODE;
    for id in 0..graph.nodes.len() {
        let id = id as NodeId;
        let Some(&b) = schedule.node_to_block.get(id as usize) else {
            continue;
        };
        if !inner_body.contains(&b) {
            continue;
        }
        let n = &graph.nodes[id as usize];
        if matches!(n.op, Op::Dead) || n.op.is_control() {
            continue;
        }
        match n.op {
            Op::Phi | Op::Cmp(_) | Op::ArrayLength | Op::Const(_) | Op::Param(_) => {}
            Op::Add if id == iv_in_next => {}
            Op::I2L | Op::L2I if crate::ir_vector_loop::frame_only_wide(graph, users, id) => {}
            Op::Guard { .. } => {}
            Op::ArrayStore(MemKind::Byte) => {
                if store_id != NO_NODE
                    || n.inputs.len() < 5
                    || n.inputs[3] != iv_in
                    || !invariant(n.inputs[2])
                    || !matches!(node(n.inputs[4]).map(|v| &v.op), Some(Op::Const(1)))
                {
                    return None;
                }
                store_id = id;
                base = n.inputs[2];
            }
            _ => return None,
        }
    }
    if store_id == NO_NODE || base == NO_NODE {
        return None;
    }
    if let Some(la) = bound_length_of {
        if la != base {
            return None;
        }
    }

    // Verify `body_entry` tests `ArrayLoad(Byte, base, iv_out) == 0` -> `in_entry`
    // and `!= 0` -> `outer_latch` (possibly via an empty edge block).
    let be_term = schedule.blocks[body_entry].terminator?;
    if node(be_term).map(|n| &n.op) != Some(&Op::If) || schedule.blocks[body_entry].successors.len() != 2 {
        return None;
    }
    let mut load_id = NO_NODE;
    for &nid in &schedule.blocks[body_entry].nodes {
        let n = &graph.nodes[nid as usize];
        if let Op::ArrayLoad(MemKind::Byte) = n.op {
            if load_id != NO_NODE
                || n.inputs.len() < 4
                || n.inputs[2] != base
                || n.inputs[3] != iv_out
            {
                return None;
            }
            load_id = nid;
        }
    }
    if load_id == NO_NODE {
        return None;
    }
    let be_cond = *node(be_term)?.inputs.get(1)?;
    let zero_when_true = match node(be_cond) {
        Some(cn) => match cn.op {
            Op::Cmp(CmpOp::Eq) if cn.inputs.len() == 2 => {
                if (cn.inputs[0] == load_id
                    && matches!(node(cn.inputs[1]).map(|c| &c.op), Some(Op::Const(0))))
                    || (cn.inputs[1] == load_id
                        && matches!(node(cn.inputs[0]).map(|c| &c.op), Some(Op::Const(0))))
                {
                    true
                } else {
                    return None;
                }
            }
            Op::Cmp(CmpOp::Ne) if cn.inputs.len() == 2 => {
                if (cn.inputs[0] == load_id
                    && matches!(node(cn.inputs[1]).map(|c| &c.op), Some(Op::Const(0))))
                    || (cn.inputs[1] == load_id
                        && matches!(node(cn.inputs[0]).map(|c| &c.op), Some(Op::Const(0))))
                {
                    false
                } else {
                    return None;
                }
            }
            _ if be_cond == load_id => false,
            _ => return None,
        },
        None => return None,
    };
    let s0 = schedule.blocks[body_entry].successors[0];
    let s1 = schedule.blocks[body_entry].successors[1];
    let s0_is_true = matches!(node(schedule.blocks[s0].ctrl).map(|n| &n.op), Some(Op::Proj(0)));
    let (true_s, false_s) = if s0_is_true { (s0, s1) } else { (s1, s0) };
    let (zero_succ, nonzero_succ) = if zero_when_true {
        (true_s, false_s)
    } else {
        (false_s, true_s)
    };
    let reaches_ih_entry = zero_succ == in_entry
        || (zero_succ == ih && in_entry == body_entry);
    let reaches_latch_directly = nonzero_succ == outer_latch
        || (body.contains(&nonzero_succ)
            && !inner_body.contains(&nonzero_succ)
            && schedule.blocks[nonzero_succ].nodes.is_empty()
            && schedule.blocks[nonzero_succ].terminator.is_none()
            && schedule.blocks[nonzero_succ].successors.as_slice() == [outer_latch]);
    if !reaches_ih_entry || !reaches_latch_directly {
        return None;
    }

    // Verify `count_phi` (if present): merged at `outer_latch` as `cphi + 1` on the
    // zero arm and `cphi` on the nonzero arm!
    let mut count_inc_id = NO_NODE;
    let mut count_merge_phi = NO_NODE;
    if let Some(cphi) = count_phi {
        let c_back = graph.nodes[cphi as usize].inputs[back_slot];
        let cm = node(c_back)?;
        if cm.op != Op::Phi
            || cm.inputs.first() != Some(&schedule.blocks[outer_latch].ctrl)
            || cm.inputs.len() != 3
        {
            return None;
        }
        count_merge_phi = c_back;
        let latch_ctrl = node(schedule.blocks[outer_latch].ctrl)?;
        if latch_ctrl.inputs.len() != 2 {
            return None;
        }
        let lb0 = block_of_ctrl(latch_ctrl.inputs[0])?;
        let lb1 = block_of_ctrl(latch_ctrl.inputs[1])?;
        let (v0, v1) = (cm.inputs[1], cm.inputs[2]);
        let ih_exit_pred = *ihb.successors.iter().find(|&&s| s != in_latch)?;
        let from_ih = |b: usize| b == ih || b == ih_exit_pred;
        let from_nz = |b: usize| b == body_entry || b == nonzero_succ;
        if from_ih(lb0) && from_nz(lb1) && v1 == cphi && is_plus_one(v0, cphi) {
            count_inc_id = v0;
        } else if from_ih(lb1) && from_nz(lb0) && v0 == cphi && is_plus_one(v1, cphi) {
            count_inc_id = v1;
        } else {
            return None;
        }
    }

    // Ensure no other side-effecting or unaccounted nodes exist in `body \ inner_body`!
    for id in 0..graph.nodes.len() {
        let id = id as NodeId;
        let Some(&b) = schedule.node_to_block.get(id as usize) else {
            continue;
        };
        if !body.contains(&b) || inner_body.contains(&b) {
            continue;
        }
        let n = &graph.nodes[id as usize];
        if matches!(n.op, Op::Dead) || n.op.is_control() {
            continue;
        }
        match n.op {
            Op::Phi
                if id == iv_out
                    || Some(id) == count_phi
                    || id == count_merge_phi
                    || n.ty == IrType::Memory => {}
            Op::Cmp(_)
            | Op::ArrayLength
            | Op::Add
            | Op::Sub
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::And
            | Op::Or
            | Op::I2L
            | Op::L2I
            | Op::ExactClassIs { .. } => {}
            Op::ArrayLoad(MemKind::Byte) if id == load_id => {}
            Op::Mul if id == iv_in_init => {}
            Op::Const(_) | Op::Param(_) | Op::Guard { .. } => {}
            _ => return None,
        }
        // Any value defined inside `body` (other than `iv_out` and `count_phi` at `h`)
        // must not escape outside `body`!
        if id != iv_out && Some(id) != count_phi && n.ty != IrType::Memory {
            if users[id as usize].iter().any(|&u| {
                schedule
                    .node_to_block
                    .get(u as usize)
                    .is_some_and(|&ub| !body.contains(&ub))
            }) {
                return None;
            }
        }
    }

    Some(SieveMarkPlan {
        header: h,
        entry_pred,
        iv_out,
        count_phi,
        bound,
        bound_length_of,
        inclusive_bound,
        base,
    })
}

fn plan_one_strided_store(
    graph: &Graph,
    schedule: &crate::ir_schedule::Schedule,
    block_of_ctrl: &dyn Fn(NodeId) -> Option<usize>,
    users: &[Vec<NodeId>],
    h: usize,
) -> Option<StridedStorePlan> {
    use crate::ir::{CmpOp, NO_NODE};

    let node = |id: NodeId| graph.nodes.get(id as usize);
    let hb = &schedule.blocks[h];
    let region = node(hb.ctrl)?;
    if region.inputs.len() != 2 || hb.predecessors.len() != 2 {
        return None;
    }
    let b0 = block_of_ctrl(region.inputs[0])?;
    let b1 = block_of_ctrl(region.inputs[1])?;
    let (entry_pred, latch, back_slot) = if schedule.dom.dominates(h, b1) {
        (b0, b1, 2)
    } else {
        (b1, b0, 1)
    };
    if !schedule.dom.dominates(h, latch) || schedule.dom.dominates(h, entry_pred) {
        return None;
    }
    let term = hb.terminator?;
    if node(term).map(|n| &n.op) != Some(&Op::If) || hb.successors.len() != 2 {
        return None;
    }
    let lb = &schedule.blocks[latch];
    let eb = &schedule.blocks[entry_pred];
    if eb.successors.iter().filter(|&&s| s == h).count() != 1
        || !hb.successors.contains(&latch)
        || lb.successors.as_slice() != [h]
        || lb.predecessors.as_slice() != [h]
        || lb.terminator.is_some()
    {
        return None;
    }
    let stay_true = match node(lb.ctrl).map(|n| &n.op) {
        Some(Op::Proj(0)) => true,
        Some(Op::Proj(1)) => false,
        _ => return None,
    };
    let in_loop = |id: NodeId| {
        schedule
            .node_to_block
            .get(id as usize)
            .is_some_and(|&b| b == h || b == latch)
    };
    let invariant = |id: NodeId| {
        let Some(n) = node(id) else {
            return false;
        };
        if matches!(n.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
            return true;
        }
        schedule.node_to_block.get(id as usize).is_some_and(|&b| {
            b < schedule.blocks.len() && b != h && b != latch && schedule.dom.dominates(b, h)
        })
    };

    let mut value_phis: Vec<NodeId> = Vec::new();
    let mut mem_phis: Vec<NodeId> = Vec::new();
    for (id, n) in graph.nodes.iter().enumerate() {
        let id = id as NodeId;
        if n.op != Op::Phi || n.inputs.first() != Some(&hb.ctrl) {
            continue;
        }
        if n.inputs.len() != 3 {
            return None;
        }
        match n.ty {
            IrType::Memory => mem_phis.push(id),
            IrType::Int if value_phis.is_empty() => value_phis.push(id),
            _ => return None,
        }
    }
    let &[iv] = value_phis.as_slice() else {
        return None;
    };
    let iv_next = graph.nodes[iv as usize].inputs[back_slot];
    let nx = node(iv_next)?;
    if !in_loop(iv_next) || nx.op != Op::Add || nx.ty != IrType::Int || nx.inputs.len() != 2 {
        return None;
    }
    let step = if nx.inputs[0] == iv && invariant(nx.inputs[1]) {
        nx.inputs[1]
    } else if nx.inputs[1] == iv && invariant(nx.inputs[0]) {
        nx.inputs[0]
    } else {
        return None;
    };
    if node(step).map(|n| n.ty) != Some(IrType::Int) {
        return None;
    }
    // Decline unit-stride `step == 1` here (`VecLoopPlan` NEON handles unit-stride 64B/trip!).
    if matches!(node(step).map(|n| &n.op), Some(Op::Const(1))) {
        return None;
    }
    if users[iv_next as usize]
        .iter()
        .any(|&u| u != iv && !crate::ir_vector_loop::frame_only_wide(graph, users, u))
    {
        return None;
    }

    let cond = *node(term)?.inputs.get(1)?;
    let cn = node(cond)?;
    let Op::Cmp(op) = cn.op else {
        return None;
    };
    if cn.inputs.len() != 2 {
        return None;
    }
    let stay = if stay_true { op } else { op.negate() };
    let (bound, inclusive_bound) = match stay {
        CmpOp::Lt if cn.inputs[0] == iv => (cn.inputs[1], false),
        CmpOp::Gt if cn.inputs[1] == iv => (cn.inputs[0], false),
        CmpOp::Le if cn.inputs[0] == iv => (cn.inputs[1], true),
        CmpOp::Ge if cn.inputs[1] == iv => (cn.inputs[0], true),
        _ => return None,
    };
    let bound_length_of = match node(bound) {
        Some(n) if n.op == Op::ArrayLength && in_loop(bound) => {
            let arr = match n.inputs.as_slice() {
                [a] => *a,
                [_, _, a, ..] => *a,
                _ => return None,
            };
            if !invariant(arr)
                || users[bound as usize]
                    .iter()
                    .any(|&u| u != cond && !crate::ir_vector_loop::frame_only_wide(graph, users, u))
            {
                return None;
            }
            Some(arr)
        }
        _ => None,
    };
    if bound_length_of.is_none()
        && (!invariant(bound) || node(bound).map(|n| n.ty) != Some(IrType::Int))
    {
        return None;
    }

    let mut store = NO_NODE;
    let mut store_kind = MemKind::Byte;
    for id in 0..graph.nodes.len() {
        let id = id as NodeId;
        if !in_loop(id) {
            continue;
        }
        let n = &graph.nodes[id as usize];
        if matches!(n.op, Op::Dead) {
            continue;
        }
        if n.op.is_control() {
            if id != hb.ctrl && id != term && id != lb.ctrl {
                return None;
            }
            continue;
        }
        match n.op {
            Op::Phi if id == iv || mem_phis.contains(&id) => {}
            Op::Cmp(_) if id == cond => {}
            Op::ArrayLength if id == bound && bound_length_of.is_some() => {}
            Op::Add if id == iv_next => {}
            Op::Const(_) | Op::ConstF(_) | Op::Param(_) => {}
            Op::I2L
            | Op::L2I
            | Op::LCmp
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Shl
            | Op::Shr
            | Op::UShr
            | Op::Neg
                if crate::ir_vector_loop::frame_only_wide(graph, users, id) => {}
            Op::ArrayStore(k) => {
                let guard_ok = n.inputs.len() == 5
                    || (n.inputs.len() == 6
                        && matches!(
                            node(n.inputs[5]).map(|gn| &gn.op),
                            Some(Op::Guard { .. })
                        ));
                if store != NO_NODE
                    || !matches!(
                        k,
                        MemKind::Byte | MemKind::Short | MemKind::Char | MemKind::Int | MemKind::Long
                    )
                    || !guard_ok
                    || n.inputs[3] != iv
                    || !invariant(n.inputs[2])
                    || !invariant(n.inputs[4])
                {
                    return None;
                }
                store = id;
                store_kind = k;
            }
            _ => return None,
        }
    }
    if store == NO_NODE {
        return None;
    }
    let exit_cand = hb.successors.iter().copied().find(|&s| s != latch);
    let exit_block = exit_cand.filter(|&eb_idx| {
        eb_idx < schedule.blocks.len()
            && schedule.blocks[eb_idx].predecessors.as_slice() == [h]
            && !graph.nodes.iter().any(|pn| {
                pn.op == Op::Phi && pn.inputs.first() == Some(&schedule.blocks[eb_idx].ctrl)
            })
            && users[iv as usize].iter().all(|&u| in_loop(u))
    });
    let st = &graph.nodes[store as usize];
    Some(StridedStorePlan {
        header: h,
        entry_pred,
        exit_block,
        iv,
        step,
        bound,
        bound_length_of,
        inclusive_bound,
        base: st.inputs[2],
        kind: store_kind,
        value: st.inputs[4],
    })
}

impl<'a> A64Lowerer<'a> {
    /// Emit an 8x-unrolled pointer-strided array store pre-loop for [`StridedStorePlan`].
    ///
    /// Self-guards (`step > 0`, `iv >= 0`, `bound` non-wrapping, `r_bound + r_step <= i32::MAX`,
    /// `base != null`, `r_bound <= base.length`, and non-`boolean[]` when storing a non-bit byte)
    /// branch cleanly to `scalar_header` with zero side effects on any corner case.
    pub(super) fn try_emit_strided_store_preloop(
        &mut self,
        plan: &StridedStorePlan,
        scalar_header: MasmLabel,
    ) {
        let (mem_width, log2_elem): (GpMemWidth, u8) = match plan.kind {
            MemKind::Byte => (GpMemWidth::B8U, 0),
            MemKind::Short | MemKind::Char => (GpMemWidth::H16U, 1),
            MemKind::Int => (GpMemWidth::W32U, 2),
            MemKind::Long => (GpMemWidth::X64, 3),
            _ => return,
        };

        let hdr_pos = self.alloc.block_start[plan.header];
        let live_nodes = self.alloc.live_at_poll(hdr_pos);
        let mut live_gpr_mask: u32 = 0;
        let mut live_fpr_mask: u32 = 0;
        for nid in live_nodes
            .into_iter()
            .chain(self.block_phis[plan.header].iter().copied())
        {
            match self.alloc.loc_of[nid as usize] {
                PhysLoc::Gpr(r) => live_gpr_mask |= 1u32 << r.enc(),
                PhysLoc::Fpr(r) => live_fpr_mask |= 1u32 << r.enc(),
                _ => {}
            }
        }

        let mut forbidden_borrow_mask: u32 = 0;
        let mut forbid_node = |nid: NodeId| {
            if let Some(PhysLoc::Gpr(r)) = self.alloc.loc_of.get(nid as usize) {
                forbidden_borrow_mask |= 1u32 << r.enc();
            }
        };
        forbid_node(plan.iv);
        forbid_node(plan.step);
        if plan.bound != NO_NODE {
            forbid_node(plan.bound);
        }
        if let Some(la) = plan.bound_length_of {
            forbid_node(la);
        }
        forbid_node(plan.base);
        forbid_node(plan.value);

        let val_const = self.const_i64(plan.value);
        let val_is_zero = val_const == Some(0);
        // Caller-saved GPRs needed:
        // `r_iv`, `r_bound`, `r_step`, `r_ptr`, `r_bstep`, `r_bstep2`, plus `r_val` if `!val_is_zero`.
        let needed = 6 + usize::from(!val_is_zero);
        let mut free_gprs = Vec::with_capacity(needed);
        for &r in &LS_CALLER_GPRS {
            if is_caller_saved_gpr(r) && (live_gpr_mask & (1u32 << r.enc())) == 0 {
                free_gprs.push(r);
                if free_gprs.len() == needed {
                    break;
                }
            }
        }
        let mut neon_pool = FreeNeonPool::new(live_fpr_mask);
        let mut borrowed_gprs: Vec<(Reg, FpReg)> = Vec::new();
        if free_gprs.len() < needed {
            for &r in &LS_CALLER_GPRS {
                if is_caller_saved_gpr(r)
                    && !free_gprs.contains(&r)
                    && (forbidden_borrow_mask & (1u32 << r.enc())) == 0
                {
                    let Some(save_vr) = neon_pool.alloc_permanent() else {
                        return;
                    };
                    free_gprs.push(r);
                    borrowed_gprs.push((r, save_vr));
                    if free_gprs.len() == needed {
                        break;
                    }
                }
            }
        }
        if free_gprs.len() < needed {
            return;
        }
        let r_iv = free_gprs[0];
        let r_bound = free_gprs[1];
        let r_step = free_gprs[2];
        let r_ptr = free_gprs[3];
        let r_bstep = free_gprs[4];
        let r_bstep2 = free_gprs[5];
        let r_val_opt = if val_is_zero { None } else { Some(free_gprs[6]) };

        // 1. Zero-clobber quick trip-count screen (uses ONLY `SCRATCH0..2`/`IP0`)!
        // `step > 0`
        self.load_value_into_gpr(plan.step, SCRATCH2);
        self.masm.sxtw(SCRATCH2, SCRATCH2);
        self.masm.cmp_imm64(SCRATCH2, 0);
        self.masm.b_cond(Cond::LE, scalar_header);

        // `iv >= 0`
        self.load_value_into_gpr(plan.iv, SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        self.masm.tbnz(SCRATCH0, 63, scalar_header);

        // Load `bound` (effective exclusive bound) into `SCRATCH1`
        if let Some(len_arr) = plan.bound_length_of {
            self.load_value_into_gpr(len_arr, TargetRegs::IP0);
            self.masm.cbz(TargetRegs::IP0, scalar_header);
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                SCRATCH1,
                TargetRegs::IP0,
                cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            );
        } else {
            self.load_value_into_gpr(plan.bound, SCRATCH1);
            self.masm.sxtw(SCRATCH1, SCRATCH1);
        }
        if plan.inclusive_bound {
            self.masm.cmp_imm_w_any(SCRATCH1, i32::MAX);
            self.masm.b_cond(Cond::EQ, scalar_header);
            self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        }

        let done_exit_lbl = plan
            .exit_block
            .map(|eb| self.block_labels[eb])
            .unwrap_or(scalar_header);

        // At least 1 iteration (`iv < bound`) — skips `FMOV` save/restore AND
        // jumps straight past `scalar_header` when `exit_block` is pure!
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::GE, done_exit_lbl);

        let exit_lbl = if borrowed_gprs.is_empty() {
            scalar_header
        } else {
            for &(r_bor, v_save) in &borrowed_gprs {
                self.masm.emit_raw(|e| e.fmov_d_from_gp(v_save, r_bor));
            }
            self.masm.new_label()
        };

        if r_iv != SCRATCH0 {
            self.masm.mov_rr(r_iv, SCRATCH0);
        }
        if r_bound != SCRATCH1 {
            self.masm.mov_rr(r_bound, SCRATCH1);
        }
        if r_step != SCRATCH2 {
            self.masm.mov_rr(r_step, SCRATCH2);
        }

        // Guard against 32-bit `j + step` wrap on the final iteration: `r_bound + r_step <= i32::MAX`!
        self.masm.emit_raw(|e| e.add(SCRATCH0, r_bound, r_step));
        self.masm.mov_imm32(SCRATCH1, i32::MAX);
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::GT, exit_lbl);

        // Validate `base != null` and `r_bound <= base.length`
        self.load_value_into_gpr(plan.base, r_ptr);
        self.masm.cbz(r_ptr, exit_lbl);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            SCRATCH0,
            r_ptr,
            cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(r_bound, SCRATCH0, false);
        self.masm.b_cond(Cond::GT, exit_lbl);

        // For `MemKind::Byte`, screen out `boolean[]` unless `val` is already `0` or `1`!
        let val_already_bit = val_const.is_some_and(|c| c == 0 || c == 1);
        if plan.kind == MemKind::Byte && !val_already_bit {
            self.cmp_prim_array_tag(r_ptr, "[Z", SCRATCH0, SCRATCH1);
            self.masm.b_cond(Cond::EQ, exit_lbl);
        }

        if let Some(r_val) = r_val_opt {
            self.load_value_into_gpr(plan.value, r_val);
        }

        crate::ir_evidence::note(crate::ir_evidence::Transform::MainPostUnrolled);

        let loop8 = self.masm.new_label();
        let tail1_check = self.masm.new_label();
        let loop1 = self.masm.new_label();
        let writeback = self.masm.new_label();
        let many_trips_lbl = self.masm.new_label();
        let completed_lbl = self.masm.new_label();

        // Compute `r_ptr = &base.data[r_iv]` first; fast-path single-element trips
        // (`r_iv + r_step >= r_bound`, ~50% of inner sieve primes!) in 4 instructions!
        self.masm
            .add_imm64(r_ptr, r_ptr, cratonvm_types::ARRAY_DATA_OFFSET as i64);
        self.masm.emit_raw(|e| {
            e.add_lsl(r_ptr, r_ptr, r_iv, log2_elem);
            e.add(SCRATCH0, r_iv, r_step);
        });
        self.masm.cmp_rr(SCRATCH0, r_bound, false);
        self.masm.b_cond(Cond::LT, many_trips_lbl);

        if let Some(rv) = r_val_opt {
            self.masm.str_gp(mem_width, rv, r_ptr, 0);
        } else {
            self.masm.str_gp(mem_width, XZR, r_ptr, 0);
        }
        self.masm.mov_rr(r_iv, SCRATCH0);
        self.masm.b(completed_lbl);

        self.masm.bind(many_trips_lbl);
        self.masm.emit_raw(|e| {
            if log2_elem == 0 {
                e.mov(r_bstep, r_step);
            } else {
                e.add_lsl(r_bstep, XZR, r_step, log2_elem);
            }
            e.add_lsl(r_bstep2, XZR, r_bstep, 1);
            e.add_lsl(SCRATCH0, r_step, r_step, 1); // 3 * step
            e.add_lsl(SCRATCH0, SCRATCH0, r_step, 2); // 7 * step
        });
        self.masm.sub_imm64(SCRATCH2, r_bound, 1);
        self.masm
            .emit_raw(|e| e.sub(SCRATCH2, SCRATCH2, SCRATCH0));
        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, tail1_check);

        let emit_one_store = |masm: &mut A64Masm, addr_reg: Reg| {
            if let Some(rv) = r_val_opt {
                masm.str_gp(mem_width, rv, addr_reg, 0);
            } else {
                masm.str_gp(mem_width, XZR, addr_reg, 0);
            }
        };

        // 2. 8x-unrolled strided store main loop!
        self.masm.bind(loop8);
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, writeback);
        }

        // Store `[p + 0*s .. p + 3*s]` and advance `r_ptr` to `p + 4*s`
        emit_one_store(&mut self.masm, r_ptr);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, r_ptr, r_bstep);
            e.add(SCRATCH1, r_ptr, r_bstep2);
        });
        emit_one_store(&mut self.masm, SCRATCH0);
        emit_one_store(&mut self.masm, SCRATCH1);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, SCRATCH0, r_bstep2);
            e.add(r_ptr, SCRATCH1, r_bstep2);
        });
        emit_one_store(&mut self.masm, SCRATCH0);

        // Store `[p + 4*s .. p + 7*s]` and advance `r_ptr` to `p + 8*s`
        emit_one_store(&mut self.masm, r_ptr);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, r_ptr, r_bstep);
            e.add(SCRATCH1, r_ptr, r_bstep2);
        });
        emit_one_store(&mut self.masm, SCRATCH0);
        emit_one_store(&mut self.masm, SCRATCH1);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH0, SCRATCH0, r_bstep2);
            e.add(r_ptr, SCRATCH1, r_bstep2);
            e.add_lsl(r_iv, r_iv, r_step, 3);
        });
        emit_one_store(&mut self.masm, SCRATCH0);

        self.masm.cmp_rr(r_iv, SCRATCH2, false);
        self.masm.b_cond(Cond::LE, loop8);

        // 3. 1x cleanup loop for remaining `0..7` strided elements!
        self.masm.bind(tail1_check);
        self.masm.cmp_rr(r_iv, r_bound, false);
        self.masm.b_cond(Cond::GE, completed_lbl);

        self.masm.bind(loop1);
        emit_one_store(&mut self.masm, r_ptr);
        self.masm.emit_raw(|e| {
            e.add(r_ptr, r_ptr, r_bstep);
            e.add(r_iv, r_iv, r_step);
        });
        self.masm.cmp_rr(r_iv, r_bound, false);
        self.masm.b_cond(Cond::LT, loop1);

        self.masm.bind(completed_lbl);
        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv);
        for &(r_bor, v_save) in &borrowed_gprs {
            self.masm.emit_raw(|e| e.fmov_gp_from_d(r_bor, v_save));
        }
        self.masm.b(done_exit_lbl);

        // Safepoint-interrupted writeback enters `scalar_header` so its header poll runs!
        self.masm.bind(writeback);
        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv);
        if !borrowed_gprs.is_empty() {
            self.masm.bind(exit_lbl);
            for &(r_bor, v_save) in &borrowed_gprs {
                self.masm.emit_raw(|e| e.fmov_gp_from_d(r_bor, v_save));
            }
        }
        self.masm.b(scalar_header);
    }

    /// Emit a self-guarded 2-phase SWAR zero-byte scan + 8x-unrolled strided byte-mark
    /// pre-loop for [`SieveMarkPlan`]!
    ///
    /// - Phase A (`iv <= (excl_bound - 1) / 2`): uses Mycroft's exact 8-byte zero-byte
    ///   detector (`0x8080... & !(((w & 0x7F7F...) + 0x7F7F...) | w)`) + `RBIT`/`CLZ`
    ///   to jump directly to the next zero byte (`arr[p] == 0`), increments `count`,
    ///   and marks `arr[2*p, 3*p, ...]` with `1` via an 8x-unrolled pointer-strided loop.
    /// - Phase B (`iv > (excl_bound - 1) / 2`, where `2 * iv >= excl_bound` so the inner
    ///   loop has 0 iterations): counts all remaining zero bytes in `[iv .. excl_bound)`
    ///   at 8 bytes per turn via SWAR byte-sum multiplication `(z01 * 0x0101...) >> 56`!
    pub(super) fn try_emit_sieve_mark_preloop(
        &mut self,
        plan: &SieveMarkPlan,
        scalar_header: MasmLabel,
    ) {
        let hdr_pos = self.alloc.block_start[plan.header];
        let live_nodes = self.alloc.live_at_poll(hdr_pos);
        let mut live_gpr_mask: u32 = 0;
        let mut live_fpr_mask: u32 = 0;
        for nid in live_nodes
            .into_iter()
            .chain(self.block_phis[plan.header].iter().copied())
        {
            match self.alloc.loc_of[nid as usize] {
                PhysLoc::Gpr(r) => live_gpr_mask |= 1u32 << r.enc(),
                PhysLoc::Fpr(r) => live_fpr_mask |= 1u32 << r.enc(),
                _ => {}
            }
        }

        let mut forbidden_borrow_mask: u32 = 0;
        let mut forbid_node = |nid: NodeId| {
            if let Some(PhysLoc::Gpr(r)) = self.alloc.loc_of.get(nid as usize) {
                forbidden_borrow_mask |= 1u32 << r.enc();
            }
        };
        forbid_node(plan.iv_out);
        if let Some(cphi) = plan.count_phi {
            forbid_node(cphi);
        }
        if plan.bound != NO_NODE {
            forbid_node(plan.bound);
        }
        if let Some(la) = plan.bound_length_of {
            forbid_node(la);
        }
        forbid_node(plan.base);

        // Need 6 caller-saved GPRs: `r_iv`, `r_bound`, `r_half`, `r_base`, `r_m7f`, `r_cnt`.
        let needed = 6usize;
        let mut free_gprs = Vec::with_capacity(needed);
        for &r in &LS_CALLER_GPRS {
            if is_caller_saved_gpr(r) && (live_gpr_mask & (1u32 << r.enc())) == 0 {
                free_gprs.push(r);
                if free_gprs.len() == needed {
                    break;
                }
            }
        }
        let mut neon_pool = FreeNeonPool::new(live_fpr_mask);
        let mut borrowed_gprs: Vec<(Reg, FpReg)> = Vec::new();
        if free_gprs.len() < needed {
            for &r in &LS_CALLER_GPRS {
                if is_caller_saved_gpr(r)
                    && !free_gprs.contains(&r)
                    && (forbidden_borrow_mask & (1u32 << r.enc())) == 0
                {
                    let Some(save_vr) = neon_pool.alloc_permanent() else {
                        return;
                    };
                    free_gprs.push(r);
                    borrowed_gprs.push((r, save_vr));
                    if free_gprs.len() == needed {
                        break;
                    }
                }
            }
        }
        if free_gprs.len() < needed {
            return;
        }
        let r_iv = free_gprs[0];
        let r_bound = free_gprs[1];
        let r_half = free_gprs[2];
        let r_base = free_gprs[3];
        let r_m7f = free_gprs[4];
        let r_cnt = free_gprs[5];

        // 1. Zero-clobber self-guards (uses ONLY `SCRATCH0..2` / `IP0`)!
        // Require `iv_out >= 1` (if `iv_out == 0`, `step = 0` would infinite-loop!).
        self.load_value_into_gpr(plan.iv_out, SCRATCH0);
        self.masm.sxtw(SCRATCH0, SCRATCH0);
        self.masm.cmp_imm64(SCRATCH0, 1);
        self.masm.b_cond(Cond::LT, scalar_header);

        // Compute `excl_bound` into `SCRATCH1`.
        if let Some(len_arr) = plan.bound_length_of {
            self.load_value_into_gpr(len_arr, TargetRegs::IP0);
            self.masm.cbz(TargetRegs::IP0, scalar_header);
            self.masm.ldr_gp(
                GpMemWidth::W32S,
                SCRATCH1,
                TargetRegs::IP0,
                cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            );
        } else {
            self.load_value_into_gpr(plan.bound, SCRATCH1);
            self.masm.sxtw(SCRATCH1, SCRATCH1);
        }
        if plan.inclusive_bound {
            self.masm.cmp_imm_w_any(SCRATCH1, i32::MAX);
            self.masm.b_cond(Cond::EQ, scalar_header);
            self.masm.add_imm64(SCRATCH1, SCRATCH1, 1);
        }
        // Require `iv_out < excl_bound <= 0x3FFF_FFFF` (prevents `2 * iv` 32-bit wrap!).
        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
        self.masm.b_cond(Cond::GE, scalar_header);
        self.masm.mov_imm32(SCRATCH2, 0x3FFF_FFFF);
        self.masm.cmp_rr(SCRATCH1, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, scalar_header);

        // Require `base != null && excl_bound <= base.length`.
        self.load_value_into_gpr(plan.base, SCRATCH2);
        self.masm.cbz(SCRATCH2, scalar_header);
        self.masm.ldr_gp(
            GpMemWidth::W32S,
            TargetRegs::IP0,
            SCRATCH2,
            cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
        );
        self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::GT, scalar_header);

        // Save borrowed GPRs into reserved caller-saved `D` regs.
        for &(r_bor, v_save) in &borrowed_gprs {
            self.masm.emit_raw(|e| e.fmov_d_from_gp(v_save, r_bor));
        }

        if r_iv != SCRATCH0 {
            self.masm.mov_rr(r_iv, SCRATCH0);
        }
        if r_bound != SCRATCH1 {
            self.masm.mov_rr(r_bound, SCRATCH1);
        }
        self.masm
            .add_imm64(r_base, SCRATCH2, cratonvm_types::ARRAY_DATA_OFFSET as i64);
        if let Some(cphi) = plan.count_phi {
            self.load_value_into_gpr(cphi, r_cnt);
            self.masm.sxtw(r_cnt, r_cnt);
        } else {
            self.masm.mov_imm64(r_cnt, 0);
        }
        // `r_half = (r_bound - 1) >> 1` (largest `p` with `2 * p < r_bound`).
        self.masm.sub_imm64(r_half, r_bound, 1);
        self.masm.emit_raw(|e| e.lsr_imm(r_half, r_half, 1));
        self.masm.mov_imm64(r_m7f, 0x7F7F_7F7F_7F7F_7F7Fu64);

        crate::ir_evidence::note(crate::ir_evidence::Transform::MainPostUnrolled);

        let phase_a_loop = self.masm.new_label();
        let phase_a_skip8 = self.masm.new_label();
        let phase_a_byte = self.masm.new_label();
        let phase_a_found = self.masm.new_label();
        let phase_a_no_poll = self.masm.new_label();
        let phase_a_many = self.masm.new_label();
        let phase_a_mark8 = self.masm.new_label();
        let phase_a_tail_chk = self.masm.new_label();
        let phase_a_mark1 = self.masm.new_label();
        let phase_a_next_iv = self.masm.new_label();
        let phase_b_entry = self.masm.new_label();
        let phase_b_loop8 = self.masm.new_label();
        let phase_b_tail_chk = self.masm.new_label();
        let phase_b_loop1 = self.masm.new_label();
        let done_writeback = self.masm.new_label();

        // ── Phase A: `r_iv <= r_half` (SWAR 8-byte zero search + 8x strided mark) ──
        self.masm.bind(phase_a_loop);
        self.masm.cmp_rr(r_iv, r_half, false);
        self.masm.b_cond(Cond::GT, phase_b_entry);

        // If `r_iv + 8 <= r_bound`, inspect 8 bytes at once!
        self.masm.add_imm64(SCRATCH0, r_iv, 8);
        self.masm.cmp_rr(SCRATCH0, r_bound, false);
        self.masm.b_cond(Cond::GT, phase_a_byte);

        self.masm.emit_raw(|e| e.add(SCRATCH2, r_base, r_iv));
        self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH2, 0);
        // `SCRATCH0 = 0x8080... & !(((w & 0x7F7F...) + 0x7F7F...) | w)`
        self.masm.mov_imm64(TargetRegs::IP0, 0x8080_8080_8080_8080u64);
        self.masm.emit_raw(|e| {
            e.and(SCRATCH0, SCRATCH1, r_m7f);
            e.add(SCRATCH0, SCRATCH0, r_m7f);
            e.orr(SCRATCH0, SCRATCH0, SCRATCH1);
            e.bic(SCRATCH0, TargetRegs::IP0, SCRATCH0);
        });
        self.masm.cbz(SCRATCH0, phase_a_skip8);

        // Found at least one zero byte in `w`: advance `r_iv` directly to the first zero byte!
        self.masm.emit_raw(|e| {
            e.rbit(SCRATCH1, SCRATCH0);
            e.clz(SCRATCH1, SCRATCH1);
            e.lsr_imm(SCRATCH1, SCRATCH1, 3);
            e.add(r_iv, r_iv, SCRATCH1);
        });
        self.masm.cmp_rr(r_iv, r_half, false);
        self.masm.b_cond(Cond::GT, phase_b_entry);
        self.masm.b(phase_a_found);

        self.masm.bind(phase_a_skip8);
        self.masm.add_imm64(r_iv, r_iv, 8);
        self.masm.b(phase_a_loop);

        // Scalar byte fallback when `< 8` bytes remain near the end of a tiny array.
        self.masm.bind(phase_a_byte);
        self.masm.emit_raw(|e| e.add(SCRATCH2, r_base, r_iv));
        self.masm.ldr_gp(GpMemWidth::B8U, SCRATCH0, SCRATCH2, 0);
        self.masm.cbnz_w(SCRATCH0, phase_a_next_iv);

        // `arr[r_iv] == 0` and `r_iv <= r_half` (`2 * r_iv < r_bound` is guaranteed!).
        self.masm.bind(phase_a_found);
        // Sample safepoint flag every 64 primes BEFORE mutating `r_cnt` or `arr`!
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm.emit_raw(|e| {
                let _ = e.and_imm(TargetRegs::IP0, r_cnt, 63);
            });
            self.masm.cbnz(TargetRegs::IP0, phase_a_no_poll);
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, done_writeback);
            self.masm.bind(phase_a_no_poll);
        }

        if plan.count_phi.is_some() {
            self.masm.add_imm64(r_cnt, r_cnt, 1);
        }

        // Inner strided mark: `j = 2 * r_iv`, `step = r_iv`, `val = 1`!
        // `SCRATCH0 = j = 2 * r_iv`, `SCRATCH1 = p = r_base + j`, `IP1 = 1`.
        self.masm.mov_imm32(TargetRegs::IP1, 1);
        self.masm.emit_raw(|e| {
            e.lsl_imm(SCRATCH0, r_iv, 1);
            e.add(SCRATCH1, r_base, SCRATCH0);
            e.add(SCRATCH2, SCRATCH0, r_iv); // `3 * r_iv`
        });
        // Fast single-mark exit when `3 * r_iv >= r_bound` (`r_bound / 3 <= r_iv <= r_half`)!
        self.masm.cmp_rr(SCRATCH2, r_bound, false);
        self.masm.b_cond(Cond::LT, phase_a_many);
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.b(phase_a_next_iv);

        // Multi-trip 8x-unrolled strided byte store (`SCRATCH0 = j`, `SCRATCH1 = ptr`,
        // `SCRATCH2 = limit8 = r_bound - 1 - 7 * r_iv`, `IP0 = 2 * r_iv`, `IP1 = 1`).
        self.masm.bind(phase_a_many);
        self.masm.emit_raw(|e| {
            e.add_lsl(SCRATCH2, r_iv, r_iv, 1); // 3 * step
            e.add_lsl(SCRATCH2, SCRATCH2, r_iv, 2); // 7 * step
        });
        self.masm.sub_imm64(TargetRegs::IP0, r_bound, 1);
        self.masm
            .emit_raw(|e| e.sub(SCRATCH2, TargetRegs::IP0, SCRATCH2));
        self.masm.emit_raw(|e| e.lsl_imm(TargetRegs::IP0, r_iv, 1));
        self.masm.cmp_rr(SCRATCH0, SCRATCH2, false);
        self.masm.b_cond(Cond::GT, phase_a_tail_chk);

        self.masm.bind(phase_a_mark8);
        // Note: `str_gp` with offset `0` encodes `STRB W17, [Xn]` directly without touching `IP0`/`IP1`!
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +0*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +1*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +2*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +3*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +4*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +5*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +6*s
        self.masm.emit_raw(|e| e.add(SCRATCH1, SCRATCH1, r_iv));
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0); // +7*s
        self.masm.emit_raw(|e| {
            e.add(SCRATCH1, SCRATCH1, r_iv);
            e.add_lsl(SCRATCH0, SCRATCH0, r_iv, 3);
        });
        self.masm.cmp_rr(SCRATCH0, SCRATCH2, false);
        self.masm.b_cond(Cond::LE, phase_a_mark8);

        self.masm.bind(phase_a_tail_chk);
        self.masm.cmp_rr(SCRATCH0, r_bound, false);
        self.masm.b_cond(Cond::GE, phase_a_next_iv);

        self.masm.bind(phase_a_mark1);
        self.masm.str_gp(GpMemWidth::B8U, TargetRegs::IP1, SCRATCH1, 0);
        self.masm.emit_raw(|e| {
            e.add(SCRATCH1, SCRATCH1, r_iv);
            e.add(SCRATCH0, SCRATCH0, r_iv);
        });
        self.masm.cmp_rr(SCRATCH0, r_bound, false);
        self.masm.b_cond(Cond::LT, phase_a_mark1);

        self.masm.bind(phase_a_next_iv);
        self.masm.add_imm64(r_iv, r_iv, 1);
        self.masm.b(phase_a_loop);

        // ── Phase B: `r_iv > r_half` (pure 8-byte SWAR zero-byte popcount!) ──
        self.masm.bind(phase_b_entry);
        if plan.count_phi.is_none() {
            self.masm.mov_rr(r_iv, r_bound);
            self.masm.b(done_writeback);
        }
        if self.helpers.safepoint_flag_addr != 0 {
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cbnz_w(TargetRegs::IP1, done_writeback);
        }

        // Subtract `8` from `r_bound` into `r_half` (`limit8 = r_bound - 8`) for 8-byte SWAR count loop!
        self.masm.sub_imm64(r_half, r_bound, 8);
        self.masm.cmp_rr(r_iv, r_half, false);
        self.masm.b_cond(Cond::GT, phase_b_tail_chk);

        self.masm.bind(phase_b_loop8);
        self.masm.emit_raw(|e| e.add(SCRATCH2, r_base, r_iv));
        self.masm.ldr_gp(GpMemWidth::X64, SCRATCH1, SCRATCH2, 0);
        self.masm.mov_imm64(TargetRegs::IP0, 0x8080_8080_8080_8080u64);
        self.masm.mov_imm64(TargetRegs::IP1, 0x0101_0101_0101_0101u64);
        self.masm.emit_raw(|e| {
            e.and(SCRATCH0, SCRATCH1, r_m7f);
            e.add(SCRATCH0, SCRATCH0, r_m7f);
            e.orr(SCRATCH0, SCRATCH0, SCRATCH1);
            e.bic(SCRATCH0, TargetRegs::IP0, SCRATCH0);
            e.lsr_imm(SCRATCH0, SCRATCH0, 7);
            e.madd(SCRATCH0, SCRATCH0, TargetRegs::IP1, XZR);
            e.lsr_imm(SCRATCH0, SCRATCH0, 56);
            e.add(r_cnt, r_cnt, SCRATCH0);
            e.add_imm(r_iv, r_iv, 8, false);
        });
        self.masm.cmp_rr(r_iv, r_half, false);
        self.masm.b_cond(Cond::LE, phase_b_loop8);

        self.masm.bind(phase_b_tail_chk);
        self.masm.cmp_rr(r_iv, r_bound, false);
        self.masm.b_cond(Cond::GE, done_writeback);

        self.masm.bind(phase_b_loop1);
        self.masm.emit_raw(|e| e.add(SCRATCH2, r_base, r_iv));
        self.masm.ldr_gp(GpMemWidth::B8U, SCRATCH0, SCRATCH2, 0);
        let nz_lbl = self.masm.new_label();
        self.masm.cbnz_w(SCRATCH0, nz_lbl);
        self.masm.add_imm64(r_cnt, r_cnt, 1);
        self.masm.bind(nz_lbl);
        self.masm.add_imm64(r_iv, r_iv, 1);
        self.masm.cmp_rr(r_iv, r_bound, false);
        self.masm.b_cond(Cond::LT, phase_b_loop1);

        // Write back `(r_iv, r_cnt)` and jump to `scalar_header` (which either polls on
        // safepoint interruption or exits immediately when `r_iv == r_bound`!).
        self.masm.bind(done_writeback);
        self.masm.sxtw(r_iv, r_iv);
        self.store_gpr_into_value(r_iv, plan.iv_out);
        if let Some(cphi) = plan.count_phi {
            self.masm.sxtw(r_cnt, r_cnt);
            self.store_gpr_into_value(r_cnt, cphi);
        }
        for &(r_bor, v_save) in &borrowed_gprs {
            self.masm.emit_raw(|e| e.fmov_gp_from_d(r_bor, v_save));
        }
        self.masm.b(scalar_header);
    }
}
