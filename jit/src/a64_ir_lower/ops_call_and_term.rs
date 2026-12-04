// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use cratonvm_jit_aarch64::{encode_logical_imm, Cond, Extend, FpReg, NeonArr, Reg, SP, XZR};
use cratonvm_types::{
    narrow_oops_enabled, ARRAY_DATA_OFFSET, ARRAY_LENGTH_OFFSET, FIELD_CELL_PAYLOAD32_OFFSET,
    FIELD_CELL_PAYLOAD64_OFFSET, FIELD_CELL_TAG_OBJECT, FIELD_CELL_TAG_OFFSET,
    GC_FLAGS_BYTE_OFFSET, GC_FLAG_COMPACT, GC_FLAG_HEADER, HEADER_SIZE, IDENTITY_HASH_OFFSET,
    KIND_TAGS_BYTE_OFFSET, KIND_TAG_BYTE_MASK, MARK_WORD_OFFSET, NUM_SLOTS_OFFSET, SLOT_SIZE,
};

use crate::a64_masm::{CopyLoc, CopySrc, FpMemWidth, GpMemWidth, MasmLabel, ParallelMove, TargetRegs};
use crate::deopt::{DeoptAction, DeoptReason, ResumeSemantics};
use crate::ir::{CmpOp, IrType, MemKind, NodeId, Op, ScalarOp, UnboxOp, NO_NODE};
use crate::JitInvokeInfo;

use super::regalloc::{
    FP_SCRATCH0, FP_SCRATCH1, PhysLoc, SCRATCH0, SCRATCH1, SCRATCH2, THREAD_REG,
};
use super::A64Lowerer;

impl<'a> A64Lowerer<'a> {
    pub(super) fn lower_call(
        &mut self,
        nid: NodeId,
        info_ptr: usize,
        ty: IrType,
        inputs: &[NodeId],
        node_pc: Option<usize>,
    ) {
        if info_ptr == 0 || self.helpers.invoke_dispatch == 0 {
            self.failed = true;
            return;
        }
        // SAFETY: `info_ptr` is non-zero and addresses a `JitInvokeInfo` owned by the
        // compilation request / artifact for its lifetime (same contract as `ir_lower`).
        let info = unsafe { &*(info_ptr as *const JitInvokeInfo) };
        let num_args = inputs.len().saturating_sub(2);
        let arg_nodes = &inputs[2..];

        // 1. Direct `BL` self-recursion (static or receiver-carrying instance `invoke_kind == 4`):
        //    stack-floor check already runs once per entry in `emit_entry_self_call_stack_check`!
        if info.invoke_kind == 4 {
            if self.is_synchronized_body
                || num_args + usize::from(self.alloc.needs_context) > 8
            {
                self.failed = true;
                return;
            }
            let has_recv = crate::self_call_info_has_receiver(info);
            let service_info_ptr = if has_recv {
                let Some(&(_, vm_row)) = self
                    .graph
                    .self_call_service_infos
                    .iter()
                    .find(|&&(ir_row, _)| ir_row == info_ptr)
                else {
                    self.failed = true;
                    return;
                };
                vm_row
            } else {
                info_ptr
            };
            if has_recv {
                let Some(&recv_id) = arg_nodes.first() else {
                    self.failed = true;
                    return;
                };
                if !self.is_proven_non_null_base(nid, recv_id) {
                    let null_pad = self.push_cold_deopt(
                        node_pc.unwrap_or(0),
                        DeoptReason::NullCheck,
                        DeoptAction::Reinterpret,
                    );
                    let r_recv = self.gpr_for_read(recv_id, SCRATCH0);
                    self.masm.cbz(r_recv, null_pad);
                }
            }
            if self.helpers.service_callee_deopt != 0 && !arg_nodes.is_empty() {
                self.stage_call_args_to_frame(arg_nodes);
            }
            self.marshal_java_entry_args(arg_nodes, self.alloc.needs_context);
            let republish_fp = self.alloc.has_safepoints
                && (!self.alloc.body_has_no_refs || !self.staged_ref_call_arg_offs.is_empty());
            self.emit_self_bl_with_oop_map(nid, republish_fp);
            if self.helpers.service_callee_deopt != 0 {
                let done_lbl = self.masm.new_label();
                self.emit_check_callee_sentinel(
                    nid,
                    service_info_ptr,
                    arg_nodes,
                    ty,
                    node_pc,
                    done_lbl,
                );
                self.masm.bind(done_lbl);
                self.clear_staged_ref_call_args();
            } else {
                self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
            }
            self.store_call_return(nid, ty);
            return;
        }

        // 2. Inline fast-path call prefixes (`Integer.valueOf`, `HashMap.get`, `String` /
        //    `CharSequence` / `StringBuilder` / `Long.parseLong`, etc.)!
        if self.try_emit_call_prefix(nid, ty, info_ptr, info, arg_nodes, node_pc) {
            return;
        }

        self.emit_standard_java_call(nid, ty, info_ptr, info, arg_nodes, node_pc);
    }

    pub(super) fn emit_standard_java_call(
        &mut self,
        nid: NodeId,
        ty: IrType,
        info_ptr: usize,
        info: &JitInvokeInfo,
        arg_nodes: &[NodeId],
        node_pc: Option<usize>,
    ) {
        let num_args = arg_nodes.len();

        // Statically-bound `direct_calls` (compiled callees + thin DirectHelperTable entries)!
        if let Some(pc) = node_pc {
            if let Some(&(callee_entry, callee_needs_ctx)) = self.direct_calls.get(&pc) {
                let native_ctx = self.graph.native_call_contexts.get(&info_ptr).copied();
                let total_words = num_args + usize::from(callee_needs_ctx);
                if callee_entry != 0 && total_words <= 8 {
                    // For virtual/special calls (`invoke_kind != 3`), null-check receiver first!
                    let slow_disp = self.masm.new_label();
                    let call_done = self.masm.new_label();
                    if info.invoke_kind != 3 && !arg_nodes.is_empty() {
                        let r_recv = self.gpr_for_read(arg_nodes[0], SCRATCH0);
                        self.masm.cbz(r_recv, slow_disp);
                    }
                    let fast_staged = if native_ctx.is_some() {
                        self.marshal_java_entry_args_with_ctx(
                            arg_nodes,
                            callee_needs_ctx,
                            native_ctx,
                        );
                        self.emit_unconditional_call_with_oop_map(nid, callee_entry, true);
                        self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
                        self.masm.b(call_done);
                        Vec::new()
                    } else {
                        // Stage `arg_nodes` before `BLR` clobbers caller-saved registers so
                        // `service_callee_deopt` on `i64::MIN` sees un-clobbered arguments!
                        if self.helpers.service_callee_deopt != 0 && !arg_nodes.is_empty() {
                            self.stage_call_args_to_frame(arg_nodes);
                        }
                        self.marshal_java_entry_args(arg_nodes, callee_needs_ctx);
                        self.emit_patchable_direct_call_with_oop_map(nid, callee_entry, true);
                        self.emit_check_callee_sentinel(
                            nid,
                            info_ptr,
                            arg_nodes,
                            ty,
                            node_pc,
                            call_done,
                        );
                        std::mem::take(&mut self.staged_ref_call_arg_offs)
                    };
                    self.masm.bind(slow_disp);
                    if info.invoke_kind != 3 && !arg_nodes.is_empty() {
                        self.emit_generic_invoke_dispatch(nid, info_ptr, arg_nodes, ty, node_pc);
                    }
                    self.masm.bind(call_done);
                    self.staged_ref_call_arg_offs = fast_staged;
                    self.clear_staged_ref_call_args();
                    self.store_call_return(nid, ty);
                    return;
                }
            }
        }

        // Late-bound `invokestatic` / mutual-recursion `JitCycleEdgeCell` (`LDAR` acquire guard, §7)!
        if let Some(pc) = node_pc {
            if info.invoke_kind == 3 {
                if let Some(&cell_addr) = self.cycle_cells.get(&pc) {
                    if cell_addr != 0
                        && num_args + 1 <= 8
                        && self.helpers.self_call_stack_guard != 0
                    {
                        self.emit_cycle_cell_call(nid, info_ptr, arg_nodes, cell_addr, ty, node_pc);
                        self.store_call_return(nid, ty);
                        return;
                    }
                }
            }
        }

        // Data-cell MIC + 4-way PIC inline cache (`LDAR` acquire guard, Decision 4)!
        if let Some(pc) = node_pc {
            if let Some(&(mic_addr, pic_addr)) = self.ic_slots.get(&pc) {
                if mic_addr != 0
                    && !arg_nodes.is_empty()
                    && num_args + 1 <= 8
                    && self.helpers.invoke_virtual_mic != 0
                {
                    self.emit_ic_call(nid, info_ptr, arg_nodes, mic_addr, pic_addr, ty, node_pc);
                    self.store_call_return(nid, ty);
                    return;
                }
            }
        }

        // Generic `helpers.invoke_dispatch(vm, info, args_ptr, num_args)`.
        if info_ptr != 0 {
            // SAFETY: `info_ptr` addresses a `JitInvokeInfo` box owned by the compile artifact.
            let kind = unsafe { (*(info_ptr as *const crate::JitInvokeInfo)).invoke_kind };
            if matches!(kind, 1 | 3) {
                self.unbound_static_calls = self.unbound_static_calls.saturating_add(1);
            }
        }
        self.emit_generic_invoke_dispatch(nid, info_ptr, arg_nodes, ty, node_pc);
        self.store_call_return(nid, ty);
    }

    fn marshal_java_entry_args(&mut self, arg_nodes: &[NodeId], with_ctx: bool) {
        self.marshal_java_entry_args_with_ctx(arg_nodes, with_ctx, None);
    }

    fn marshal_java_entry_args_with_ctx(
        &mut self,
        arg_nodes: &[NodeId],
        with_ctx: bool,
        native_ctx: Option<usize>,
    ) {
        let mut moves = Vec::with_capacity(arg_nodes.len() + usize::from(with_ctx));
        let mut reg_idx = 0usize;
        if with_ctx {
            let ctx_src = match native_ctx {
                Some(word) => CopySrc::Const64(word as i64),
                None => CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off)),
            };
            moves.push(ParallelMove {
                dst: CopyLoc::Gpr(Reg::X0),
                src: ctx_src,
            });
            reg_idx = 1;
        }
        for &arg_id in arg_nodes {
            if let Some(r) = Reg::from_u8_gp(reg_idx as u8) {
                moves.push(ParallelMove {
                    dst: CopyLoc::Gpr(r),
                    src: self.value_copy_src_as_gpr_bits(arg_id),
                });
            }
            reg_idx += 1;
        }
        self.masm.emit_parallel_moves(&moves);
    }

    /// Probe `JitMICSlot` (`mic_addr`), 4-way inline `JitPICSlot` (`pic_addr`),
    /// 2-way hashed `JitPICSlot`, and 4-way shared `MegaDispatchTable` for `r_recv`,
    /// branching to `hit_entry_lbl` with the non-zero tagged `entry_word` in `SCRATCH2`,
    /// or falling through / branching to `miss_lbl` on null, array receiver, or cache miss.
    pub(super) fn emit_ic_probe_to_hit(
        &mut self,
        r_recv: Reg,
        mic_addr: usize,
        pic_addr: usize,
        hit_entry_lbl: MasmLabel,
        miss_lbl: MasmLabel,
    ) {
        use crate::inline_cache_pic::JitPICSlot;

        let pic_lbl = self.masm.new_label();

        self.masm.cbz(r_recv, miss_lbl);
        // Screen out array receivers (`KIND_TAGS & KIND_TAG_BYTE_MASK != 0`) because
        // reference arrays store their component `ClassId` at `+0` (`JVMS §4.4.1`).
        self.masm.ldr_gp(
            GpMemWidth::B8U,
            SCRATCH1,
            r_recv,
            KIND_TAGS_BYTE_OFFSET as i32,
        );
        self.masm.emit_raw(|e| {
            let _ = e.ands_imm(XZR, SCRATCH1, u64::from(KIND_TAG_BYTE_MASK));
        });
        self.masm.b_cond(Cond::NE, miss_lbl);
        self.masm.ldr_gp(GpMemWidth::W32U, SCRATCH0, r_recv, 0);

        // 1. Monomorphic IC (`JitMICSlot`: `cached_class_id` @ +0, `cached_entry_word` @ +8)
        self.masm.mov_imm64(SCRATCH1, mic_addr as u64);
        self.masm.read_ic_guard_acquire(SCRATCH2, SCRATCH1);
        self.masm.cmp_rr(SCRATCH0, SCRATCH2, true);
        self.masm
            .b_cond(Cond::NE, if pic_addr != 0 { pic_lbl } else { miss_lbl });
        self.masm.ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, 8);
        self.masm.cbnz(SCRATCH2, hit_entry_lbl);
        if pic_addr == 0 {
            self.masm.b(miss_lbl);
            return;
        }

        // 2. 4-way inline `JitPICSlot` (`class_ids` @ +0..+12, `entry_words` @ +16..+40)
        let hashed_lbl = self.masm.new_label();
        let mega_tbl_lbl = self.masm.new_label();
        self.masm.bind(pic_lbl);
        self.masm.mov_imm64(SCRATCH1, pic_addr as u64);
        for way in 0..4usize {
            let next_way = if way < 3 {
                self.masm.new_label()
            } else {
                hashed_lbl
            };
            if way == 0 {
                self.masm.read_ic_guard_acquire(SCRATCH2, SCRATCH1);
            } else {
                self.masm
                    .add_imm64(TargetRegs::IP0, SCRATCH1, (way * 4) as i64);
                self.masm.read_ic_guard_acquire(SCRATCH2, TargetRegs::IP0);
            }
            self.masm.cmp_rr(SCRATCH0, SCRATCH2, true);
            self.masm.b_cond(Cond::NE, next_way);
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, SCRATCH1, (16 + way * 8) as i32);
            self.masm.cbnz(SCRATCH2, hit_entry_lbl);
            if way < 3 {
                self.masm.bind(next_way);
            }
        }

        // 3. 2-way per-site hashed `JitPICSlot` (`mega_class_ids` @ +96, `mega_entry_words` @ +160)
        self.masm.bind(hashed_lbl);
        self.masm
            .mov_imm32(TargetRegs::IP0, JitPICSlot::MEGA_HASH_MULTIPLIER as i32);
        self.masm.emit_raw(|e| {
            e.mul_w(TargetRegs::IP0, SCRATCH0, TargetRegs::IP0);
            e.lsr_imm_w(TargetRegs::IP0, TargetRegs::IP0, JitPICSlot::MEGA_SET_SHIFT);
            e.lsl_imm_w(TargetRegs::IP0, TargetRegs::IP0, 1);
        });
        for hway in 0..2usize {
            let next_hway = if hway == 0 {
                self.masm.new_label()
            } else {
                mega_tbl_lbl
            };
            self.masm.add_imm64(
                TargetRegs::IP1,
                SCRATCH1,
                (JitPICSlot::MEGA_CLASS_IDS_OFFSET + hway * 4) as i64,
            );
            self.masm.emit_raw(|e| {
                e.lsl_imm(SCRATCH2, TargetRegs::IP0, 2);
                e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2);
            });
            self.masm.read_ic_guard_acquire(SCRATCH2, TargetRegs::IP1);
            self.masm.cmp_rr(SCRATCH0, SCRATCH2, true);
            self.masm.b_cond(Cond::NE, next_hway);
            self.masm.add_imm64(
                TargetRegs::IP1,
                SCRATCH1,
                (JitPICSlot::MEGA_ENTRY_PTRS_OFFSET + hway * 8) as i64,
            );
            self.masm.emit_raw(|e| {
                e.lsl_imm(SCRATCH2, TargetRegs::IP0, 3);
                e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2);
            });
            self.masm
                .ldr_gp(GpMemWidth::X64, SCRATCH2, TargetRegs::IP1, 0);
            self.masm.cbnz(SCRATCH2, hit_entry_lbl);
            if hway == 0 {
                self.masm.bind(next_hway);
            }
        }

        // 4. 4-way shared `MegaDispatchTable` (`mega_selector` & `mega_dispatch_table` on `JitPICSlot`)
        self.masm.bind(mega_tbl_lbl);
        self.masm.add_imm64(
            TargetRegs::IP0,
            SCRATCH1,
            JitPICSlot::MEGA_DISPATCH_SELECTOR_OFFSET as i64,
        );
        self.masm
            .read_ic_guard_acquire(TargetRegs::IP1, TargetRegs::IP0);
        self.masm.cbz_w(TargetRegs::IP1, miss_lbl);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            SCRATCH1,
            SCRATCH1,
            JitPICSlot::MEGA_DISPATCH_TABLE_OFFSET as i32,
        );
        self.masm.cbz(SCRATCH1, miss_lbl);

        self.masm.emit_raw(|e| {
            e.movz(TargetRegs::IP0, 16, 0);
            e.ror_w(SCRATCH2, TargetRegs::IP1, TargetRegs::IP0);
            e.eor_w(SCRATCH2, SCRATCH2, SCRATCH0);
        });
        self.masm
            .mov_imm32(TargetRegs::IP0, JitPICSlot::MEGA_HASH_MULTIPLIER as i32);
        self.masm.emit_raw(|e| {
            e.mul_w(SCRATCH2, SCRATCH2, TargetRegs::IP0);
            e.lsr_imm_w(
                SCRATCH2,
                SCRATCH2,
                (32 - crate::MEGA_DISPATCH_SET_BITS) as u8,
            );
            e.lsl_imm(SCRATCH2, SCRATCH2, 6);
            e.add(SCRATCH1, SCRATCH1, SCRATCH2);
            e.lsl_imm(TargetRegs::IP1, TargetRegs::IP1, 32);
            e.orr(SCRATCH0, SCRATCH0, TargetRegs::IP1);
        });
        for mway in 0..crate::MEGA_DISPATCH_WAYS {
            let next_mway = if mway + 1 < crate::MEGA_DISPATCH_WAYS {
                self.masm.new_label()
            } else {
                miss_lbl
            };
            if mway == 0 {
                self.masm
                    .load_acquire(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1);
            } else {
                self.masm
                    .add_imm64(TargetRegs::IP1, SCRATCH1, (mway * 16) as i64);
                self.masm
                    .load_acquire(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::IP1);
            }
            self.masm.cmp_rr(TargetRegs::IP0, SCRATCH0, false);
            self.masm.b_cond(Cond::NE, next_mway);
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH2,
                SCRATCH1,
                (mway * 16 + 8) as i32,
            );
            self.masm.cbnz(SCRATCH2, hit_entry_lbl);
            if mway + 1 < crate::MEGA_DISPATCH_WAYS {
                self.masm.bind(next_mway);
            }
        }
        self.masm.b(miss_lbl);
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_ic_call(
        &mut self,
        nid: NodeId,
        info_ptr: usize,
        arg_nodes: &[NodeId],
        mic_addr: usize,
        pic_addr: usize,
        ty: IrType,
        node_pc: Option<usize>,
    ) {
        let slow_lbl = self.masm.new_label();
        let hit_entry_lbl = self.masm.new_label();
        let no_ctx_lbl = self.masm.new_label();
        let do_blr_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        let r_recv = self.gpr_for_read(arg_nodes[0], SCRATCH0);
        self.emit_ic_probe_to_hit(r_recv, mic_addr, pic_addr, hit_entry_lbl, slow_lbl);

        // ── Shared IC Hit Dispatch (`SCRATCH2` holds tagged `entry_word`) ──
        self.masm.bind(hit_entry_lbl);
        // Stage `arg_nodes` before `BLR` clobbers caller-saved registers so
        // `service_callee_deopt` on `i64::MIN` sees un-clobbered arguments!
        // Note: `stage_call_args_to_frame` uses `SCRATCH0`, preserving `SCRATCH2` (`X15`)!
        if self.helpers.service_callee_deopt != 0 && !arg_nodes.is_empty() {
            self.stage_call_args_to_frame(arg_nodes);
        }
        // Bit 0 is `JIT_IC_NEEDS_CONTEXT_TAG` (`1`). Test bit 0, strip bit 0 into `SCRATCH2`!
        // Note: `marshal_java_entry_args` uses `ParallelMove` (which may clobber `IP0`/`IP1`),
        // NOT `SCRATCH2` (`X15`)! So `SCRATCH2` survives `marshal_java_entry_args` cleanly!
        self.masm.tbz(SCRATCH2, 0, no_ctx_lbl);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH2, SCRATCH2, !1u64);
        });
        self.marshal_java_entry_args(arg_nodes, true);
        self.masm.b(do_blr_lbl);

        self.masm.bind(no_ctx_lbl);
        self.marshal_java_entry_args(arg_nodes, false);

        self.masm.bind(do_blr_lbl);
        self.emit_indirect_call_reg_with_oop_map(nid, SCRATCH2, true);
        self.emit_check_callee_sentinel(nid, info_ptr, arg_nodes, ty, node_pc, done_lbl);

        // ── Cold MIC/PIC Miss (`helpers.invoke_virtual_mic`) ──
        self.masm.bind(slow_lbl);
        self.stage_call_args_to_frame(arg_nodes);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            Reg::X0,
            TargetRegs::FP,
            -self.alloc.context_slot_off,
        );
        self.masm.mov_imm64(Reg::X1, info_ptr as u64);
        self.masm.sub_imm64(
            Reg::X2,
            TargetRegs::FP,
            i64::from(self.alloc.call_args_base_off),
        );
        self.masm.mov_imm64(Reg::X3, arg_nodes.len() as u64);
        self.masm.mov_imm64(Reg::X4, mic_addr as u64);
        self.masm.mov_imm64(Reg::X5, pic_addr as u64);
        self.emit_unconditional_call_with_oop_map(nid, self.helpers.invoke_virtual_mic, true);
        self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);

        self.masm.bind(done_lbl);
        self.clear_staged_ref_call_args();
    }

    fn emit_cycle_cell_call(
        &mut self,
        nid: NodeId,
        info_ptr: usize,
        arg_nodes: &[NodeId],
        cell_addr: usize,
        ty: IrType,
        node_pc: Option<usize>,
    ) {
        let slow_lbl = self.masm.new_label();
        let guard_slow_lbl = self.masm.new_label();
        let reload_entry_lbl = self.masm.new_label();
        let guard_ok_lbl = self.masm.new_label();
        let no_ctx_lbl = self.masm.new_label();
        let do_blr_lbl = self.masm.new_label();
        let done_lbl = self.masm.new_label();

        // 1. Load `JitCycleEdgeCell::entry_word` with `LDAR` acquire ordering (§7);
        //    if `0` (callee not yet compiled), dispatch via `slow_lbl`!
        let entry_addr =
            (cell_addr as isize).wrapping_add(crate::JIT_CYCLE_EDGE_CELL_ENTRY_OFFSET as isize)
                as u64;
        self.masm.mov_imm64(SCRATCH1, entry_addr);
        self.masm
            .load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH1);
        self.masm.cbz(SCRATCH2, slow_lbl);

        // 2. Stack-floor guard for late/cycle direct edges (`X28` fast path, helper fallback).
        if self.alloc.uses_thread_reg && self.helpers.jit_stack_floor_offset_in_thread != 0 {
            self.masm.cbz(THREAD_REG, guard_slow_lbl);
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH0,
                THREAD_REG,
                self.helpers.jit_stack_floor_offset_in_thread as i32,
            );
            self.masm.cbz(SCRATCH0, guard_slow_lbl);
            self.masm.mov_from_sp(SCRATCH1);
            self.masm.cmp_rr(SCRATCH1, SCRATCH0, false);
            self.masm.b_cond(Cond::HI, guard_ok_lbl);
        }

        self.masm.bind(guard_slow_lbl);
        let ctx_src = if self.alloc.needs_context && self.alloc.context_slot_off > 0 {
            CopySrc::Loc(CopyLoc::Slot64(-self.alloc.context_slot_off))
        } else {
            CopySrc::Const64(0)
        };
        self.emit_guarded_helper_call(
            nid,
            self.helpers.self_call_stack_guard,
            &[ctx_src, CopySrc::Const64(0)],
            Some(SCRATCH0),
            node_pc,
            IrType::Int,
            false,
        );
        self.masm.cbz(SCRATCH0, reload_entry_lbl);
        self.emit_raise_call_exc_exit(node_pc);

        self.masm.bind(reload_entry_lbl);
        self.masm.mov_imm64(SCRATCH1, entry_addr);
        self.masm
            .load_acquire(GpMemWidth::X64, SCRATCH2, SCRATCH1);
        self.masm.cbz(SCRATCH2, slow_lbl);

        self.masm.bind(guard_ok_lbl);
        if self.helpers.service_callee_deopt != 0 && !arg_nodes.is_empty() {
            self.stage_call_args_to_frame(arg_nodes);
        }
        self.masm.tbz(SCRATCH2, 0, no_ctx_lbl);
        self.masm.emit_raw(|e| {
            let _ = e.and_imm(SCRATCH2, SCRATCH2, !1u64);
        });
        self.marshal_java_entry_args(arg_nodes, true);
        self.masm.b(do_blr_lbl);

        self.masm.bind(no_ctx_lbl);
        self.marshal_java_entry_args(arg_nodes, false);

        self.masm.bind(do_blr_lbl);
        self.emit_indirect_call_reg_with_oop_map(nid, SCRATCH2, true);
        self.emit_check_callee_sentinel(nid, info_ptr, arg_nodes, ty, node_pc, done_lbl);
        let fast_staged = std::mem::take(&mut self.staged_ref_call_arg_offs);

        self.masm.bind(slow_lbl);
        self.emit_generic_invoke_dispatch(nid, info_ptr, arg_nodes, ty, node_pc);

        self.masm.bind(done_lbl);
        self.staged_ref_call_arg_offs = fast_staged;
        self.clear_staged_ref_call_args();
    }

    fn emit_generic_invoke_dispatch(
        &mut self,
        nid: NodeId,
        info_ptr: usize,
        arg_nodes: &[NodeId],
        ty: IrType,
        node_pc: Option<usize>,
    ) {
        self.stage_call_args_to_frame(arg_nodes);
        self.masm.ldr_gp(
            GpMemWidth::X64,
            Reg::X0,
            TargetRegs::FP,
            -self.alloc.context_slot_off,
        );
        self.masm.mov_imm64(Reg::X1, info_ptr as u64);
        if !arg_nodes.is_empty() {
            self.masm.sub_imm64(
                Reg::X2,
                TargetRegs::FP,
                i64::from(self.alloc.call_args_base_off),
            );
        } else {
            self.masm.mov_imm64(Reg::X2, 0);
        }
        self.masm.mov_imm64(Reg::X3, arg_nodes.len() as u64);
        self.emit_unconditional_call_with_oop_map(nid, self.helpers.invoke_dispatch, true);
        self.clear_staged_ref_call_args();
        self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
    }

    fn emit_check_callee_sentinel(
        &mut self,
        nid: NodeId,
        info_ptr: usize,
        arg_nodes: &[NodeId],
        ty: IrType,
        node_pc: Option<usize>,
        done_lbl: MasmLabel,
    ) {
        self.masm.mov_imm64(TargetRegs::IP0, i64::MIN as u64);
        self.masm.cmp_rr(Reg::X0, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::NE, done_lbl);

        // Callee returned `i64::MIN`: could be a genuine `Long.MIN_VALUE` / `-0.0`,
        // a callee deoptimization (serviced via `service_callee_deopt`), or a pending
        // exception! `service_callee_deopt` handles both deopt replay AND propagates
        // `i64::MIN` when an exception is pending!
        if self.helpers.service_callee_deopt != 0 {
            // Note: `arg_nodes` were already staged to `[FP - call_args_base_off]`
            // BEFORE `BLR callee` clobbered caller-saved registers!
            self.masm.ldr_gp(
                GpMemWidth::X64,
                Reg::X0,
                TargetRegs::FP,
                -self.alloc.context_slot_off,
            );
            self.masm.mov_imm64(Reg::X1, info_ptr as u64);
            if !arg_nodes.is_empty() {
                self.masm.sub_imm64(
                    Reg::X2,
                    TargetRegs::FP,
                    i64::from(self.alloc.call_args_base_off),
                );
            } else {
                self.masm.mov_imm64(Reg::X2, 0);
            }
            self.masm.mov_imm64(Reg::X3, arg_nodes.len() as u64);
            self.emit_unconditional_call_with_oop_map(
                nid,
                self.helpers.service_callee_deopt,
                true,
            );
        }
        self.emit_check_sentinel_exception(Reg::X0, ty, node_pc);
        self.masm.b(done_lbl);
    }

    pub(super) fn stage_call_args_to_frame(&mut self, arg_nodes: &[NodeId]) {
        self.staged_ref_call_arg_offs.clear();
        for (i, &arg_id) in arg_nodes.iter().enumerate() {
            let slot_off = self.alloc.call_args_base_off - (i as i32) * 8;
            self.load_value_into_gpr(arg_id, SCRATCH0);
            self.masm
                .str_gp(GpMemWidth::X64, SCRATCH0, TargetRegs::FP, -slot_off);
            if self
                .graph
                .nodes
                .get(arg_id as usize)
                .is_some_and(|n| n.ty == IrType::Ref)
            {
                if let Ok(off16) = i16::try_from(slot_off) {
                    self.staged_ref_call_arg_offs.push(off16);
                }
            }
        }
    }

    pub(super) fn clear_staged_ref_call_args(&mut self) {
        let offs = std::mem::take(&mut self.staged_ref_call_arg_offs);
        for off in offs {
            self.masm
                .str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, -i32::from(off));
        }
    }

    pub(super) fn store_call_return(&mut self, nid: NodeId, ty: IrType) {
        match ty {
            IrType::Void => {}
            IrType::Float => {
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| e.fmov_s_from_w(vd, Reg::X0));
                self.finish_fpr_write(nid, vd);
            }
            IrType::Double => {
                let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                self.masm.emit_raw(|e| e.fmov_d_from_gp(vd, Reg::X0));
                self.finish_fpr_write(nid, vd);
            }
            _ => {
                self.finish_gpr_write(nid, Reg::X0);
            }
        }
    }

    /// Check `res_reg == i64::MIN` (disambiguated via `helpers.dispatch_threw()` for
    /// `Long` / `Double` returns where `i64::MIN` is a valid value!), stamping
    /// `set_throw_bci` when needed and exiting via `epilogue_label` with `X0 = i64::MIN`.
    pub(super) fn emit_check_sentinel_exception(
        &mut self,
        res_reg: Reg,
        ret_ty: IrType,
        node_pc: Option<usize>,
    ) {
        let ok_lbl = self.masm.new_label();
        self.masm.mov_imm64(TargetRegs::IP0, i64::MIN as u64);
        self.masm.cmp_rr(res_reg, TargetRegs::IP0, false);
        self.masm.b_cond(Cond::NE, ok_lbl);

        if matches!(ret_ty, IrType::Long | IrType::Double) && self.helpers.dispatch_threw != 0 {
            // Preserve `i64::MIN` across `dispatch_threw()`.
            self.masm.mov_imm64(TargetRegs::IP0, self.helpers.dispatch_threw as u64);
            self.masm.call_reg(TargetRegs::IP0);
            let threw_lbl = self.masm.new_label();
            self.masm.cbnz_w(Reg::X0, threw_lbl);
            // Legitimate `i64::MIN` return value! Restore `res_reg = i64::MIN` and continue.
            self.masm.mov_imm64(res_reg, i64::MIN as u64);
            self.masm.b(ok_lbl);
            self.masm.bind(threw_lbl);
        }

        self.emit_raise_call_exc_exit(node_pc);
        self.masm.bind(ok_lbl);
    }

    pub(super) fn emit_raise_call_exc_exit(&mut self, node_pc: Option<usize>) {
        let root_bci = self.root_bci_of(node_pc.unwrap_or(0));
        if self.bci_is_protected(root_bci) {
            let pad = self.push_cold_deopt(
                root_bci,
                crate::deopt::DeoptReason::PendingException,
                crate::deopt::DeoptAction::Reinterpret,
            );
            self.masm.b(pad);
            return;
        }
        self.emit_stamp_call_exc_bci(node_pc);
        self.note_call_exc_exit(node_pc);
        self.emit_self_lock_release_before_exc_return();
        self.masm.mov_imm64(Reg::X0, i64::MIN as u64);
        self.masm.b(self.epilogue_label);
    }

    /// Stamp this method's own throw-site bci over whatever the callee left
    /// (`jit_set_throw_bci`), on EVERY call-exception exit, not only inside a
    /// precise-frame method's protected ranges: a caller's callee service reads
    /// an unstamped sentinel as "the throwable already left this method" and
    /// skips its `catch` (`run_jit_callee_handler`, `JITC-UNSTAMPED-ESCAPE`).
    /// The x64 twin is `emit_call_exc_stub`, which stamps unconditionally; see
    /// `docs/feature-designs/aarch64-jit-architecture.md`.
    fn emit_stamp_call_exc_bci(&mut self, node_pc: Option<usize>) {
        let (Some(bci), true) = (node_pc, self.helpers.set_throw_bci != 0) else {
            return;
        };
        let root = self.root_bci_of(bci);
        let stamped = self.throw_stamp_word(root as u64);
        self.masm.mov_imm64(Reg::X0, stamped);
        self.masm.mov_imm64(TargetRegs::IP0, self.helpers.set_throw_bci as u64);
        self.masm.call_reg(TargetRegs::IP0);
    }

    pub(super) fn emit_check_null_ref_exception(&mut self, res_reg: Reg, node_pc: Option<usize>) {
        let ok_lbl = self.masm.new_label();
        self.masm.cbnz(res_reg, ok_lbl);
        self.emit_raise_call_exc_exit(node_pc);
        self.masm.bind(ok_lbl);
    }

    /// Lower a scheduled block terminator (`Return`, `If`, `Switch`, `Throw`)
    /// or fallthrough edge (`None`).
    pub(super) fn lower_terminator(&mut self, block_idx: usize, next_block: Option<usize>) {
        if self.failed {
            return;
        }
        let _ = SP;
        let _ = ResumeSemantics::REEXECUTE;
        let blk = &self.schedule.blocks[block_idx];
        let blk_ctrl = blk.ctrl;
        let Some(term_id) = blk.terminator else {
            if let Some(&succ) = blk.successors.first() {
                self.emit_edge_to(block_idx, Some(blk_ctrl), succ, next_block);
            }
            return;
        };
        let Some(term_node) = self.graph.nodes.get(term_id as usize) else {
            self.failed = true;
            return;
        };
        let term_op = term_node.op.clone();
        let inputs = term_node.inputs.clone();
        let term_pc = term_node.bytecode_pc;

        match term_op {
            Op::Return => {
                if let Some(&val_id) = inputs.get(1) {
                    if val_id != NO_NODE {
                        let vty = self.graph.nodes[val_id as usize].ty;
                        match vty {
                            IrType::Float => {
                                let vf = self.fpr_for_read(val_id, FP_SCRATCH0);
                                self.masm.emit_raw(|e| e.fmov_w_from_s(Reg::X0, vf));
                            }
                            IrType::Double => {
                                let vd = self.fpr_for_read(val_id, FP_SCRATCH0);
                                self.masm.emit_raw(|e| e.fmov_gp_from_d(Reg::X0, vd));
                            }
                            IrType::Int => {
                                self.load_value_into_gpr(val_id, Reg::X0);
                                // Narrow sub-int return types if needed? `IrBuilder` already inserts
                                // `I2B`/`I2C`/`I2S`/masking on sub-int returns; canonical `SXTW` in X0!
                                self.masm.sxtw(Reg::X0, Reg::X0);
                            }
                            _ => {
                                self.load_value_into_gpr(val_id, Reg::X0);
                            }
                        }
                    } else {
                        self.masm.mov_imm32(Reg::X0, 0);
                    }
                } else {
                    self.masm.mov_imm32(Reg::X0, 0);
                }
                self.masm.b(self.epilogue_label);
            }

            Op::Throw => {
                if self.helpers.throw_exception == 0 || inputs.len() < 3 {
                    self.failed = true;
                    return;
                }
                let exc_id = inputs[2];
                let root_bci = self.root_bci_of(term_pc.unwrap_or(0));
                let stamped_bci = self.throw_stamp_word(root_bci as u64) as i64;
                let moves = [
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X0),
                        src: self.value_copy_src(exc_id),
                    },
                    ParallelMove {
                        dst: CopyLoc::Gpr(Reg::X1),
                        src: CopySrc::Const64(stamped_bci),
                    },
                ];
                self.masm.emit_parallel_moves(&moves);
                self.emit_unconditional_call_with_oop_map(
                    term_id,
                    self.helpers.throw_exception,
                    false,
                );
                if self.bci_is_protected(root_bci) {
                    self.emit_raise_call_exc_exit(term_pc);
                } else {
                    self.note_call_exc_exit(term_pc);
                    self.emit_self_lock_release_before_exc_return();
                    self.masm.mov_imm64(Reg::X0, i64::MIN as u64);
                    self.masm.b(self.epilogue_label);
                }
            }

            Op::If => {
                let Some(&cond_id) = inputs.get(1) else {
                    self.failed = true;
                    return;
                };
                // Resolve `Proj(0)` (true target) and `Proj(1)` (false target).
                let Some(((true_proj, true_succ), (false_proj, false_succ))) =
                    self.resolve_if_targets(term_id, block_idx)
                else {
                    self.failed = true;
                    return;
                };

                // Opaque / CallThrew flags always take `false_succ` directly!
                if let Some(cnode) = self.graph.nodes.get(cond_id as usize) {
                    if let Op::CallThrew { site, .. } = cnode.op {
                        if self
                            .graph
                            .call_throw_sites
                            .get(site as usize)
                            .is_some_and(|s| s.spliced)
                        {
                            // Spliced callee handlers require in-frame `jit_local_handler_lookup`;
                            // fail closed rather than escaping past the callee's catch!
                            self.failed = true;
                            return;
                        }
                    }
                    if matches!(
                        cnode.op,
                        Op::OsrEntryFlag { .. } | Op::CatchEntryFlag { .. } | Op::CallThrew { .. }
                    ) {
                        self.emit_edge_to(block_idx, Some(false_proj), false_succ, next_block);
                        return;
                    }
                }

                let true_needs_moves = self.edge_needs_work(block_idx, true_succ);
                let false_needs_moves = self.edge_needs_work(block_idx, false_succ);

                // Pick branch polarity so fallthrough (`next_block`) pays zero extra jumps when possible!
                if next_block == Some(false_succ) && !true_needs_moves {
                    let t_lbl = self.block_labels[true_succ];
                    self.emit_if_cond_branch(cond_id, false, t_lbl);
                    self.emit_edge_to(block_idx, Some(false_proj), false_succ, next_block);
                } else if next_block == Some(true_succ) && !false_needs_moves {
                    let f_lbl = self.block_labels[false_succ];
                    self.emit_if_cond_branch(cond_id, true, f_lbl);
                    self.emit_edge_to(block_idx, Some(true_proj), true_succ, next_block);
                } else {
                    let true_edge_lbl = self.masm.new_label();
                    self.emit_if_cond_branch(cond_id, false, true_edge_lbl);
                    self.emit_edge_to(block_idx, Some(false_proj), false_succ, None);
                    self.masm.bind(true_edge_lbl);
                    self.emit_edge_to(block_idx, Some(true_proj), true_succ, next_block);
                }
            }

            Op::Switch { low, high } => {
                let Some(&key_id) = inputs.get(1) else {
                    self.failed = true;
                    return;
                };
                let Some((arm_succs, (default_proj, default_succ))) =
                    self.resolve_switch_targets(term_id, low, high)
                else {
                    self.failed = true;
                    return;
                };
                let r_key = self.gpr_for_read(key_id, SCRATCH0);

                let default_edge_lbl = self.masm.new_label();
                let mut arm_edge_lbls = Vec::with_capacity(arm_succs.len());
                for &(_proj, succ) in &arm_succs {
                    if succ == default_succ {
                        arm_edge_lbls.push(default_edge_lbl);
                    } else if !self.edge_needs_work(block_idx, succ) {
                        arm_edge_lbls.push(self.block_labels[succ]);
                    } else {
                        arm_edge_lbls.push(self.masm.new_label());
                    }
                }

                let span = (i64::from(high) - i64::from(low)) as u64;
                if arm_succs.len() >= 4 && span < 4096 {
                    // O(1) PC-relative jump table via `A64Masm::emit_jump_table`!
                    self.masm
                        .emit_jump_table(r_key, low, default_edge_lbl, &arm_edge_lbls);
                } else {
                    self.masm.sxtw(SCRATCH1, r_key);
                    self.masm.sub_imm64(SCRATCH1, SCRATCH1, i64::from(low));
                    for (i, &lbl) in arm_edge_lbls.iter().enumerate() {
                        if lbl != default_edge_lbl {
                            self.masm.cmp_imm64(SCRATCH1, i as i64);
                            self.masm.b_cond(Cond::EQ, lbl);
                        }
                    }
                    self.masm.b(default_edge_lbl);
                }

                for (i, &(arm_proj, succ)) in arm_succs.iter().enumerate() {
                    let lbl = arm_edge_lbls[i];
                    if succ != default_succ && lbl != self.block_labels[succ] {
                        self.masm.bind(lbl);
                        self.emit_edge_to(block_idx, Some(arm_proj), succ, None);
                    }
                }
                self.masm.bind(default_edge_lbl);
                self.emit_edge_to(block_idx, Some(default_proj), default_succ, next_block);
            }

            _ => {
                self.failed = true;
            }
        }
    }

    fn emit_if_cond_branch(&mut self, cond_id: NodeId, invert: bool, target: MasmLabel) {
        if self.fused_cmps.contains(&cond_id) {
            if let Some(cnode) = self.graph.nodes.get(cond_id as usize) {
                if let Op::Cmp(cmp_op) = cnode.op {
                    if let (Some(&ca), Some(&cb)) = (cnode.inputs.first(), cnode.inputs.get(1)) {
                        let effective = if invert { cmp_op.negate() } else { cmp_op };
                        self.emit_branch_on_cmp(effective, ca, cb, target);
                        return;
                    }
                }
            }
        }
        let rc = self.gpr_for_read(cond_id, SCRATCH0);
        if invert {
            self.masm.cbz_w(rc, target);
        } else {
            self.masm.cbnz_w(rc, target);
        }
    }
}
