// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Lowering optimizations for polymorphic dispatch and type-test hot loops
//! (`OpCostRows.virt2`, `OpCostRows.typeCheck`):
//!
//! 1. **Outlined ZGC colored-flip `ArrayLoad(Ref)`** with constant-displacement
//!    addressing `[base + HEADER_SIZE + c * 8]` and `reference_result_gpr`
//!    direct-register publication (moving `.slow` `jit_aaload` out-of-line after
//!    `RET`, eliminating the taken `JMP .done` on colored words).
//! 2. **Register-direct `Op::ClassWordOf`** using `integer_result_gpr`, skipping
//!    the null check when `receiver_already_non_null(obj)` holds, and avoiding
//!    `RAX` round-trips.
//! 3. **Invariant `Ref` residency preservation** across forward diamond merges,
//!    loop headers whose GC sites reload kept `Ref`s (`InstanceOf`, `Call`,
//!    `Load`, loop polls), and `Op::InstanceOf` / `Op::Call` slow-path reloads.

use crate::ir::{IrType, MemKind, Node, NodeId, Op};
use super::{class_word_of_bytes, Lowerer, CALL_ARG_REGS, R11, RAX, RSP};

const RBX: u8 = 3;
const RBP: u8 = 5;
const RSI: u8 = 6;
const RDI: u8 = 7;
const R12: u8 = 12;
const R13: u8 = 13;
const R14: u8 = 14;
const R15: u8 = 15;
use cratonvm_types::{
    narrow_oops_enabled, KIND_TAGS_BYTE_OFFSET, KIND_TAG_BYTE_MASK,
};

#[derive(Clone, Debug)]
pub(in crate::ir_lower) struct DeferredAaloadTail {
    pub bad_jnz_patch: usize,
    pub done_pos: usize,
    pub arr_slot: i32,
    pub const_idx: Option<i32>,
    pub idx_slot: Option<i32>,
    pub lazy_spills: Vec<(u8, i32)>,
    pub cold_ref_reloads: Vec<(u8, i32)>,
    pub node_pc: Option<usize>,
    pub site_bci: usize,
    pub site_frame: Option<u32>,
}

#[cfg(not(windows))]
fn is_abi_callee_saved(reg: u8) -> bool {
    matches!(reg, RBX | R12 | R13 | R14 | R15)
}

#[cfg(windows)]
fn is_abi_callee_saved(reg: u8) -> bool {
    matches!(reg, RBX | R12 | R13 | R14 | R15 | RSI | RDI)
}

impl<'a> Lowerer<'a> {
    /// Emit all out-of-line ZGC `jit_aaload` fallback tails after method `RET`.
    pub(in crate::ir_lower) fn emit_deferred_aaload_tails(&mut self) {
        let tails = std::mem::take(&mut self.deferred_aaload_tails);
        if tails.is_empty() {
            return;
        }
        let saved_pc = self.cur_node_pc;
        let saved_bci = self.cur_bci;
        let saved_frame = self.cur_node_frame;
        let saved_call_throw = self.cur_call_throw.take();
        let saved_catch_arm = self.cur_catch_arm.take();
        for tail in tails {
            self.patch_rel32_to_here(tail.bad_jnz_patch);
            self.cur_node_pc = tail.node_pc;
            self.cur_bci = tail.site_bci;
            self.cur_node_frame = tail.site_frame;
            self.cur_call_throw = None;
            self.cur_catch_arm = None;
            self.emit_lazy_ref_spill_stores(&tail.lazy_spills);
            if let Some(c) = tail.const_idx {
                self.emit_mov_reg_imm32_zx(CALL_ARG_REGS[2], c as u32);
            } else if let Some(idx_slot) = tail.idx_slot {
                self.load_reg_from_frame(CALL_ARG_REGS[2], idx_slot);
                self.emit_mov_reg_reg32_zx(CALL_ARG_REGS[2], CALL_ARG_REGS[2]);
            }
            self.load_reg_from_frame(CALL_ARG_REGS[1], tail.arr_slot);
            self.load_context(CALL_ARG_REGS[0]);
            self.emit_mov_reg_imm64(RAX, self.aaload as u64);
            self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
            self.emit_helper_sentinel_check(IrType::Ref);
            self.emit_lazy_ref_reloads(&tail.lazy_spills);
            self.emit_lazy_ref_reloads(&tail.cold_ref_reloads);
            let jmp = self.emit_jmp_rel32();
            self.patch_rel32_to_target(jmp, tail.done_pos);
        }
        self.cur_node_pc = saved_pc;
        self.cur_bci = saved_bci;
        self.cur_node_frame = saved_frame;
        self.cur_call_throw = saved_call_throw;
        self.cur_catch_arm = saved_catch_arm;
    }

    fn emit_mov_reg_imm32_zx(&mut self, reg: u8, imm: u32) {
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        self.buf.emit_byte(0xB8 + (reg & 7));
        self.buf.emit(&imm.to_le_bytes());
    }

    fn emit_mov_reg_reg32_zx(&mut self, dst: u8, src: u8) {
        let mut rex = 0x40u8;
        if src >= 8 {
            rex |= 0x04;
        }
        if dst >= 8 {
            rex |= 0x01;
        }
        if rex != 0x40 {
            self.buf.emit_byte(rex);
        }
        self.buf.emit(&[0x89, 0xC0 | ((src & 7) << 3) | (dst & 7)]);
    }

    /// Emit the hot inline colored-pointer check and bit-decode for `ArrayLoad(Ref)`:
    /// plain/null falls through `JNS .done`, good colored words decode inline and
    /// fall straight through to `.done`, and bad colored words branch via `JNZ rel32`
    /// to an out-of-line `jit_aaload` tail. Returns the `JNZ rel32` patch offset.
    pub(in crate::ir_lower) fn emit_zgc_colored_flip_head_outlined(
        &mut self,
        cell: u64,
        heap_base: u64,
    ) -> usize {
        let mask = cratonvm_types::narrow_oop::COLORED_SLOT_OFFSET_MASK.to_le_bytes();
        let c = cell.to_le_bytes();
        let b = heap_base.to_le_bytes();
        self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
        self.buf.emit(&[0x79, 0x2D]); // JNS +45 -> .done
        self.buf.emit(&[0x49, 0xBB]);
        self.buf.emit(&c); // MOV R11, cell (10)
        self.buf.emit(&[0x49, 0x85, 0x03]); // TEST [R11], RAX (3)
        self.buf.emit(&[0x0F, 0x85]); // JNZ rel32 (6)
        let bad_patch = self.buf.pos();
        self.buf.emit(&[0, 0, 0, 0]);
        self.buf.emit(&[0x49, 0xBB]);
        self.buf.emit(&mask); // MOV R11, mask (10)
        self.buf.emit(&[0x4C, 0x21, 0xD8]); // AND RAX, R11 (3)
        self.buf.emit(&[0x49, 0xBB]);
        self.buf.emit(&b); // MOV R11, heap_base (10)
        self.buf.emit(&[0x4C, 0x01, 0xD8]); // ADD RAX, R11 (3)
        bad_patch
    }

    /// Constant byte displacement `[base + disp]` for an `ArrayLoad` whose null
    /// and bounds checks are proven elided and whose constant index fits `i32`.
    pub(in crate::ir_lower) fn const_array_load_disp(
        &self,
        id: NodeId,
        node: &Node,
        elem_size: i64,
    ) -> Option<i32> {
        if node.inputs.len() < 4 || self.implicit_throw_plans.contains_key(&id) {
            return None;
        }
        let Op::Const(c) = self.graph.nodes.get(node.inputs[3] as usize)?.op else {
            return None;
        };
        if !(0..=i64::from(i32::MAX)).contains(&c) {
            return None;
        }
        let mask_guarded = self.mask_guard_proven(node);
        let guard_bounds = self.guard_proven_array_bounds.contains(&id);
        let elide_null = self.check_elision.null_elided(id) || mask_guarded || guard_bounds;
        let elide_bounds = self.check_elision.bounds_elided(id) || mask_guarded || guard_bounds;
        if !elide_null || !elide_bounds {
            return None;
        }
        let disp = i64::from(cratonvm_types::HEADER_SIZE as i32) + c.checked_mul(elem_size)?;
        i32::try_from(disp).ok()
    }

    fn resident_array_base_reg(&mut self, array: NodeId) -> u8 {
        if self.reg_alloc_on && !self.carry_names(array) {
            if let Some(reg) = self.resident_gpr(array) {
                self.gp_reg_reads += 1;
                return reg;
            }
        }
        self.gp_load_value(RAX, array);
        RAX
    }

    pub(in crate::ir_lower) fn emit_mem_base_disp_load64(&mut self, dst: u8, base: u8, disp: i32) {
        use crate::x64::isel::{Mem, Op as MachineOp, Operand, Req, Ty};
        self.emit_field_instruction(Req::new(
            MachineOp::Mov,
            Ty::I64,
            Operand::Gpr(dst),
            Operand::Mem(Mem::base_disp(base, i64::from(disp))),
        ));
    }

    /// Lower ZGC colored-flip `ArrayLoad(Ref)` with constant-displacement fast
    /// path, outlined `.slow` `jit_aaload`, and `reference_result_gpr` residency.
    pub(in crate::ir_lower) fn lower_ref_array_load_colored_flip_opt(
        &mut self,
        id: NodeId,
        node: &Node,
        slot: i32,
        bci: usize,
        heap_base: u64,
        cell: u64,
    ) {
        let arr_slot = self.slot_of_checked(node.inputs[2]).ok();
        let const_idx = match self.graph.nodes[node.inputs[3] as usize].op {
            Op::Const(c) if (0..=i64::from(i32::MAX)).contains(&c) => Some(c as i32),
            _ => None,
        };
        let idx_slot = if const_idx.is_none() {
            self.slot_of_checked(node.inputs[3]).ok()
        } else {
            None
        };
        if arr_slot.is_none()
            || (const_idx.is_none() && idx_slot.is_none())
            || self.deferred_aaload_tails.len() >= 1024
            || !self.call_throw_plans.is_empty()
            || self.cur_catch_arm.is_some()
            || self.tail_sink.cur
            || self.dead_ref_clear_site.is_some()
        {
            self.lower_ref_array_load_colored_flip_inline(id, node, slot, bci, heap_base, cell);
            return;
        }
        let direct_result = if self.ref_residency_on && !narrow_oops_enabled() {
            self.reference_result_gpr(slot)
                .filter(|&d| d != RAX && d != R11)
        } else {
            None
        };

        if let Some(disp) = self.const_array_load_disp(id, node, 8) {
            crate::ir_check_elim::note_check(0, true);
            crate::ir_check_elim::note_check(1, true);
            if self.check_elision.bounds_range_proved(id) {
                crate::ir_check_elim::note_range_proved();
            }
            let base = self.resident_array_base_reg(node.inputs[2]);
            self.emit_mem_base_disp_load64(RAX, base, disp);
        } else {
            let (array_base, index) = self.bind_checked_array_load_address(id, node, bci);
            self.emit_ref_array_elem_load_at(array_base, index, true);
        }

        let bad_jnz_patch = self.emit_zgc_colored_flip_head_outlined(cell, heap_base);
        let done_pos = self.buf.pos();
        let lazy_spills = self.lazy_ref_pairs_here();
        let (cold_ref_reloads, kept_mask) =
            self.cold_ref_reloads_here(direct_result, &lazy_spills);
        self.pending_getfield_kept_ref_regs = Some(kept_mask);
        self.deferred_aaload_tails.push(DeferredAaloadTail {
            bad_jnz_patch,
            done_pos,
            arr_slot: arr_slot.unwrap_or(0),
            const_idx,
            idx_slot,
            lazy_spills,
            cold_ref_reloads,
            node_pc: self.cur_node_pc,
            site_bci: bci,
            site_frame: self.cur_node_frame,
        });

        if let Some(dst) = direct_result {
            self.emit_mov_reg_reg64(dst, RAX);
            self.publish_integer_result(dst, slot);
            self.ref_def_home_stores += 1;
        } else {
            self.store_rax(slot);
        }
    }

    /// Lower plain (non-colored-flip, non-narrow) `ArrayLoad(Ref)` using a
    /// constant displacement `[base + disp]` when null and bounds are proven elided.
    pub(in crate::ir_lower) fn try_lower_const_plain_ref_array_load(
        &mut self,
        id: NodeId,
        node: &Node,
        slot: i32,
    ) -> bool {
        if narrow_oops_enabled() || crate::x64::zgc_read_barrier_blocks_inline_fields() {
            return false;
        }
        let Some(disp) = self.const_array_load_disp(id, node, 8) else {
            return false;
        };
        crate::ir_check_elim::note_check(0, true);
        crate::ir_check_elim::note_check(1, true);
        if self.check_elision.bounds_range_proved(id) {
            crate::ir_check_elim::note_range_proved();
        }
        let direct_result = if self.ref_residency_on {
            self.reference_result_gpr(slot)
                .filter(|&d| d != RAX && d != R11)
        } else {
            None
        };
        let base = self.resident_array_base_reg(node.inputs[2]);
        let dst = direct_result.unwrap_or(RAX);
        self.emit_mem_base_disp_load64(dst, base, disp);
        if let Some(d) = direct_result {
            self.publish_integer_result(d, slot);
            if !self.cur_def_home_dropped()
                && !self.cur_def.is_some_and(|id| self.is_cold_spill_only(id))
            {
                self.ref_def_home_stores += 1;
            }
        } else {
            self.store_rax(slot);
        }
        true
    }

    /// Lower `Op::ClassWordOf` directly into `integer_result_gpr` when available,
    /// skipping the null test if the receiver is already proven non-null.
    pub(in crate::ir_lower) fn lower_class_word_of_direct(&mut self, id: NodeId, node: &Node) {
        let slot = self.alloc_slot(id);
        let obj = node.inputs[0];
        let non_null = self.receiver_already_non_null(obj);
        let direct_result = self
            .integer_result_gpr(node.ty, slot)
            .filter(|&d| d != R11 && d != RSP && d != RBP);

        let resident_src = if self.reg_alloc_on && !self.carry_names(obj) {
            self.resident_gpr(obj)
        } else {
            None
        };

        let dst = direct_result.unwrap_or(RAX);
        let src = if let Some(reg) = resident_src.filter(|&r| r != dst) {
            self.gp_reg_reads += 1;
            reg
        } else {
            let scratch = R11;
            self.gp_load_value(scratch, obj);
            scratch
        };
        self.emit_class_word_of_gpr(dst, src, non_null);
        if direct_result.is_some() {
            self.publish_integer_result(dst, slot);
        } else {
            self.store_rax(slot);
        }
    }

    fn emit_class_word_of_gpr(&mut self, dst: u8, src: u8, non_null: bool) {
        debug_assert_ne!(dst, src);
        // Zero dst up front so null/array branches jump straight past MOVSXD without a tail JMP.
        if dst >= 8 {
            self.buf.emit_byte(0x45);
        }
        self.buf
            .emit(&[0x31, 0xC0 | ((dst & 7) << 3) | (dst & 7)]);

        let mut done_jumps: Vec<usize> = Vec::with_capacity(2);
        if !non_null {
            // TEST src, src
            let mut rex = 0x48u8;
            if src >= 8 {
                rex |= 0x05;
            }
            self.buf
                .emit(&[rex, 0x85, 0xC0 | ((src & 7) << 3) | (src & 7)]);
            self.buf.emit_byte(0x74); // JZ done
            done_jumps.push(self.buf.pos());
            self.buf.emit_byte(0);
        }
        // TEST BYTE [src + KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK
        if src >= 8 {
            self.buf.emit_byte(0x41);
        }
        self.buf.emit_byte(0xF6);
        if (src & 7) == 4 {
            self.buf.emit(&[0x44, 0x24, KIND_TAGS_BYTE_OFFSET as u8]);
        } else {
            self.buf
                .emit(&[0x40 | (src & 7), KIND_TAGS_BYTE_OFFSET as u8]);
        }
        self.buf.emit_byte(KIND_TAG_BYTE_MASK);
        self.buf.emit_byte(0x75); // JNE done
        done_jumps.push(self.buf.pos());
        self.buf.emit_byte(0);

        // MOVSXD dst, DWORD [src]
        let mut rex = 0x48u8;
        if dst >= 8 {
            rex |= 0x04;
        }
        if src >= 8 {
            rex |= 0x01;
        }
        self.buf.emit(&[rex, 0x63]);
        if (src & 7) == 5 {
            self.buf
                .emit(&[0x40 | ((dst & 7) << 3) | (src & 7), 0x00]);
        } else if (src & 7) == 4 {
            self.buf.emit(&[((dst & 7) << 3) | 4, 0x24]);
        } else {
            self.buf.emit_byte(((dst & 7) << 3) | (src & 7));
        }

        let done_pos = self.buf.pos();
        for p in done_jumps {
            let rel = (done_pos as isize - (p as isize + 1)) as i8;
            let _ = self.buf.try_patch_byte(p, rel as u8);
        }
    }

    /// Reload live non-home-dropped `Ref` GP registers after a call or slow-path
    /// `InstanceOf` safepoint so invariant array/receiver registers stay valid.
    pub(in crate::ir_lower) fn reload_invariant_refs_after_safepoint(&mut self) {
        let (reloads, kept_mask) = self.cold_ref_reloads_here(None, &[]);
        for (reg, home) in reloads {
            self.load_reg_from_frame(reg, home);
        }
        self.pending_getfield_kept_ref_regs = Some(kept_mask);
    }

    /// Restore `Ref` register residency on entry to a multi-predecessor block:
    /// - Forward diamond merge: intersect `block_exit_ref_owners[p]` across all `preds`.
    /// - Loop header: keep loop-invariant `Ref`s defined strictly before `block_idx`
    ///   when every potential GC site inside the loop reloads kept `Ref`s.
    pub(in crate::ir_lower) fn restore_block_ref_residency_on_entry(&mut self, block_idx: usize) {
        let preds = &self.schedule.blocks[block_idx].predecessors;
        if preds.len() >= 2
            && preds.iter().all(|&p| p < block_idx)
            && !self.call_throw_entry_blocks.contains(&block_idx)
        {
            let mut snaps = Vec::with_capacity(preds.len());
            for &p in preds {
                let Some(Some(snap)) = self.block_exit_ref_owners.get(p).copied() else {
                    self.invalidate_ref_residency(None);
                    return;
                };
                snaps.push(snap);
            }
            self.invalidate_ref_residency(None);
            for slot in 0..self.gp_reg_owner.len() {
                let first = snaps[0][slot];
                let Some(owner) = first else {
                    continue;
                };
                if !snaps[1..].iter().all(|s| s[slot] == Some(owner)) {
                    continue;
                }
                if self.gp_reg_owner[slot].is_some() {
                    continue;
                }
                self.gp_reg_owner[slot] = Some(owner);
                if let Some(cell) = self.gp_reg_live.get_mut(owner as usize) {
                    *cell = true;
                }
            }
            return;
        }

        if !self.is_call_free_gc_free_loop_header(block_idx) {
            if self.loop_header_gc_sites_reload_kept_refs(block_idx) {
                let kept_mask = self.loop_invariant_kept_ref_mask(block_idx);
                self.invalidate_ref_residency_except_regs(None, kept_mask);
            } else {
                self.invalidate_ref_residency(None);
            }
        }
    }

    fn loop_invariant_kept_ref_mask(&self, block_idx: usize) -> u16 {
        let nb = self.schedule.blocks.len();
        let aaload_calls = crate::x64::zgc_ref_element_load_calls_helper();
        let mut mask = 0u16;
        for (slot, owner_opt) in self.gp_reg_owner.iter().enumerate() {
            let Some(owner) = *owner_opt else {
                continue;
            };
            let reg = slot as u8;
            if aaload_calls && !is_abi_callee_saved(reg) {
                continue;
            }
            if self.graph.nodes.get(owner as usize).map(|n| n.ty) != Some(IrType::Ref)
                || !self.gp_reg_live.get(owner as usize).copied().unwrap_or(false)
                || !self.defined_nodes.get(owner as usize).copied().unwrap_or(false)
                || self.home_dropped.get(owner as usize).copied().unwrap_or(false)
                || self.ls_managed.get(owner as usize).copied().unwrap_or(false)
                || self.slot_of_checked(owner).is_err()
            {
                continue;
            }
            let def_b = self
                .schedule
                .node_to_block
                .get(owner as usize)
                .copied()
                .unwrap_or(nb);
            if def_b < block_idx
                && self.schedule.dom.is_reachable(def_b)
                && self.schedule.dom.dominates(def_b, block_idx)
            {
                mask |= 1u16 << slot;
            }
        }
        mask
    }

    fn loop_header_gc_sites_reload_kept_refs(&self, block_idx: usize) -> bool {
        let nb = self.schedule.blocks.len();
        if block_idx == 0
            || block_idx >= nb
            || !self.schedule.dom.is_reachable(block_idx)
            || self.call_throw_entry_blocks.contains(&block_idx)
            || self.field_proof_entry_blocks().contains(&block_idx)
            || !self.graph.catch_arm_sites.is_empty()
            || !self.reloc_emit_on
            || !Self::ir_gc_point_maps_enabled()
            || self.tail_sink.cur
        {
            return false;
        }
        let hdr = &self.schedule.blocks[block_idx];
        let has_valid_entry = hdr.predecessors.iter().any(|&p| p == block_idx - 1)
            && hdr.predecessors.iter().all(|&p| {
                p == block_idx - 1 || (p >= block_idx && self.schedule.dom.dominates(block_idx, p))
            });
        if !has_valid_entry {
            return false;
        }
        let mut in_loop = vec![false; nb];
        let mut work = Vec::new();
        for &p in &hdr.predecessors {
            if p >= block_idx && p < nb && self.schedule.dom.dominates(block_idx, p) && !in_loop[p]
            {
                in_loop[p] = true;
                work.push(p);
            }
        }
        if work.is_empty() {
            return false;
        }
        in_loop[block_idx] = true;
        while let Some(b) = work.pop() {
            if b == block_idx {
                continue;
            }
            for &p in &self.schedule.blocks[b].predecessors {
                if p < nb && self.schedule.dom.dominates(block_idx, p) && !in_loop[p] {
                    in_loop[p] = true;
                    work.push(p);
                }
            }
        }
        for (b, &member) in in_loop.iter().enumerate() {
            if !member {
                continue;
            }
            let blk = &self.schedule.blocks[b];
            for &nid in &blk.nodes {
                if !self.node_preserves_kept_ref_residency(nid) {
                    return false;
                }
            }
            if let Some(tid) = blk.terminator {
                if let Some(tn) = self.graph.nodes.get(tid as usize) {
                    if !matches!(
                        tn.op,
                        Op::If
                            | Op::Merge
                            | Op::Region
                            | Op::Proj(_)
                            | Op::Return
                            | Op::Switch { .. }
                    ) {
                        return false;
                    }
                }
            }
        }
        true
    }
}
