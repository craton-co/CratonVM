// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Streamlined ZGC split TLAB allocation fast paths (`Op::New` and `Op::NewArray`):
//! - Sinks `Op::NewArray` safepoint maps and slow stubs onto `DeferredZgcAllocKind::Array`
//!   so hot allocation loops keep `Ref` GP residency and avoid shadow-stack publishes.
//! - Uses `short_blocked == 0 => words != 0` to drop redundant null-table-words checks.
//! - Shares cold slow-path map/spill/frame-block helpers across `New` and `NewArray`.

use super::*;
use crate::runtime_lowering::{
    alloc_prefetchw_supported, emit_alloc_prefetch, emit_new_array_stub,
    emit_newarray_announce_helper_arm, emit_post_call_frame_republish,
    ir_newarray_const_length_enabled, zgc_alloc_prefetch_plan, InlineTlabArrayPlan,
    InlineTlabPlan, ZgcAllocSplit, IR_INLINE_ARRAY_TLAB_MAX_ALLOC,
};

const ZGC_TLAB_OWNED_EPOCH_OFFSET: i32 = 24;
const ZGC_TLAB_ANNOUNCE_OFFSET: i32 = 32;
const ZGC_TLAB_OWNED_WORDS_OFFSET: i32 = 40;
const ZGC_ANNOUNCE_WORDS: i32 = 0;
const ZGC_ANNOUNCE_BASE: i32 = 8;
const ZGC_ANNOUNCE_EPOCH: i32 = 32;
const ZGC_ANNOUNCE_SHORT_BLOCKED: i32 = 48;

const fn zgc_lean_split_switches_active() -> bool {
    true
}

fn emit_jcc_rel32(buf: &mut ExecutableBuffer, cc: u8) -> usize {
    buf.emit(&[0x0F, cc]);
    let pos = buf.pos();
    buf.emit(&[0; 4]);
    pos
}

fn emit_jmp_rel32(buf: &mut ExecutableBuffer) -> usize {
    buf.emit_byte(0xE9);
    let pos = buf.pos();
    buf.emit(&[0; 4]);
    pos
}

fn emit_load_tlab_thread_r10(
    buf: &mut ExecutableBuffer,
    tls_disp: u32,
    frame_off: i32,
    slow: &mut Vec<usize>,
) {
    if tls_disp != 0 {
        buf.emit_byte(crate::x64::inline_rbp_tls_segment_prefix());
        buf.emit(&[0x4C, 0x8B, 0x14, 0x25]); // MOV R10, <seg>:[disp32]
        buf.emit(&tls_disp.to_le_bytes());
    } else {
        buf.emit(&[0x4C, 0x8B, 0x95]); // MOV R10, [RBP + disp32]
        buf.emit(&(-frame_off).to_le_bytes());
    }
    buf.emit(&[0x4D, 0x85, 0xD2]); // TEST R10, R10
    slow.push(emit_jcc_rel32(buf, 0x84)); // JE .slow
}

fn emit_zgc_prefetch(buf: &mut ExecutableBuffer, inst: bool, size: Option<i32>) {
    if !inst {
        if size.map_or(true, |b| b > 64) {
            emit_alloc_prefetch(buf, crate::runtime_lowering::IR_ALLOC_PREFETCH_ARRAY_LINES);
        }
    } else if size.is_some_and(|b| b > 64) {
        emit_alloc_prefetch(
            buf,
            crate::runtime_lowering::IR_ALLOC_PREFETCH_INSTANCE_LINES,
        );
    }
    if matches!(size, Some(b) if b <= 32 || (inst && b <= 64)) {
        return;
    }
    let (arr, dist) = zgc_alloc_prefetch_plan();
    let lines = if inst { arr.min(1) } else { arr };
    let lines = size.filter(|&b| b <= 64).map_or(lines, |_| lines.min(1));
    for i in 0..i32::from(lines) {
        buf.emit(&[0x0F, 0x0D, 0x88]); // PREFETCHW [RAX + disp32]
        buf.emit(&(dist + 64 * i).to_le_bytes());
    }
}

/// The result register a ZGC split may write directly. Not R9/R10: the split
/// leaves them holding announce/thread for the block's next allocation
/// (`block_cse_mark_zgc_announce_valid`), and the cold tail re-zeroes R9
/// after `MOV dst, RAX` (`emit_reload_zgc_announce_or_zero`), the Gen rule.
fn zgc_split_direct_dst(dst: Option<u8>) -> Option<u8> {
    dst.filter(|&r| !matches!(r, R9 | R10))
}

/// Streamlined fall-through ZGC inline start-bit announce + commit (`RAX` =
/// new cursor, `R10` = thread, `R11` = allocated object; exits with `out = R11`).
///
/// Omits the redundant `words == 0` branch because `short_blocked == 0`
/// already guarantees a published, non-zero `words` pointer.
fn emit_opcost_zgc_inline_announce(
    buf: &mut ExecutableBuffer,
    cursor_off: i32,
    direct_dst: Option<u8>,
    announce_valid: bool,
) -> Vec<usize> {
    let mut to_helper = Vec::with_capacity(5);
    if announce_valid {
        // R10 (thread) and R9 (announce with matching epoch & short_blocked==0)
        // are still live from an earlier ZGC split allocation in this block,
        // or set to valid / zeroed by a cold helper/slow resume before returning.
        // TEST R9, R9; JE helper.
        buf.emit(&[0x4D, 0x85, 0xC9]);
        to_helper.push(emit_jcc_rel32(buf, 0x84));
    } else {
        // MOV R9, [R10 + cursor_off + announce]; TEST R9, R9; JE helper.
        buf.emit(&[0x4D, 0x8B, 0x8A]);
        buf.emit(&(cursor_off + ZGC_TLAB_ANNOUNCE_OFFSET).to_le_bytes());
        buf.emit(&[0x4D, 0x85, 0xC9]);
        to_helper.push(emit_jcc_rel32(buf, 0x84));
        // MOV RDX, [R9 + epoch]; CMP RDX, [R10 + cursor_off + owned_epoch]; JNE helper.
        buf.emit(&[0x49, 0x8B, 0x91]);
        buf.emit(&ZGC_ANNOUNCE_EPOCH.to_le_bytes());
        buf.emit(&[0x49, 0x3B, 0x92]);
        buf.emit(&(cursor_off + ZGC_TLAB_OWNED_EPOCH_OFFSET).to_le_bytes());
        to_helper.push(emit_jcc_rel32(buf, 0x85));
        // CMP QWORD [R9 + short_blocked], 0; JNE helper.
        buf.emit(&[0x49, 0x83, 0xB9]);
        buf.emit(&ZGC_ANNOUNCE_SHORT_BLOCKED.to_le_bytes());
        buf.emit_byte(0);
        to_helper.push(emit_jcc_rel32(buf, 0x85));
    }
    // MOV RDX, [R9 + words] (`short_blocked == 0 => words != 0`).
    if ZGC_ANNOUNCE_WORDS == 0 {
        buf.emit(&[0x49, 0x8B, 0x11]); // MOV RDX, [R9]
    } else {
        buf.emit(&[0x49, 0x8B, 0x91]);
        buf.emit(&ZGC_ANNOUNCE_WORDS.to_le_bytes());
    }
    // MOV RCX, R11; SUB RCX, [R9 + base]; SHR RCX, 3.
    buf.emit(&[0x4C, 0x89, 0xD9]);
    buf.emit(&[0x49, 0x2B, 0x89]);
    buf.emit(&ZGC_ANNOUNCE_BASE.to_le_bytes());
    buf.emit(&[0x48, 0xC1, 0xE9, 0x03]);
    // MOV R8, RCX; SHR R8, 6; bounds check against [first, past_last).
    buf.emit(&[0x49, 0x89, 0xC8]);
    buf.emit(&[0x49, 0xC1, 0xE8, 0x06]);
    if !announce_valid {
        buf.emit(&[0x45, 0x3B, 0x82]);
        buf.emit(&(cursor_off + ZGC_TLAB_OWNED_WORDS_OFFSET).to_le_bytes());
        to_helper.push(emit_jcc_rel32(buf, 0x82));
    }
    buf.emit(&[0x45, 0x3B, 0x82]);
    buf.emit(&(cursor_off + ZGC_TLAB_OWNED_WORDS_OFFSET + 4).to_le_bytes());
    to_helper.push(emit_jcc_rel32(buf, 0x83));
    // BTS QWORD [RDX], RCX; MOV [R10 + cursor_off], RAX; MOV out, R11.
    buf.emit(&[0x48, 0x0F, 0xAB, 0x0A]);
    buf.emit(&[0x49, 0x89, 0x82]);
    buf.emit(&cursor_off.to_le_bytes());
    let out = direct_dst.unwrap_or(RAX);
    let rex = 0x4Cu8 | u8::from(out >= 8);
    buf.emit(&[rex, 0x89, 0xD8 | (out & 7)]);
    to_helper
}

fn zgc_split_lean_flags_ok() -> bool {
    zgc_lean_split_switches_active()
        && crate::x64::ir_zgc_inline_announce_enabled()
        && crate::x64::zgc_start_bit_before_commit_enabled()
        && crate::x64::zgc_lean_start_bit_enabled()
        && crate::runtime_lowering::zgc_tlab_align_test_enabled()
        && crate::runtime_lowering::zgc_newarray_size_off_chain_enabled()
}

fn emit_zgc_slow_pre_stub(
    buf: &mut ExecutableBuffer,
    lazy_spills: &[(u8, i32)],
    slow_map_bytes: &[u8],
    ensure_frame_block: bool,
    shared: bool,
    savebase: i32,
    stub_at: Option<usize>,
    patches: &mut Vec<usize>,
    out_of_range: &mut bool,
) {
    for &(reg, slot) in lazy_spills {
        let mut acc = FrameAccess::new();
        enc_frame_store(reg, slot, &mut acc);
        buf.emit(acc.as_slice());
    }
    if !slow_map_bytes.is_empty() {
        buf.emit(slow_map_bytes);
    }
    if ensure_frame_block && shared {
        // CMP qword [rbp - savebase], 0
        buf.emit(&[0x48, 0x83, 0xBD]);
        buf.emit(&savebase.to_le_bytes());
        buf.emit_byte(0);
        // JNE +5 (over the CALL) ; CALL publish
        buf.emit(&[0x75, 0x05]);
        buf.emit_byte(0xE8);
        let rel_at = buf.pos();
        match stub_at {
            Some(stub) => {
                let rel = i32::try_from(stub as i64 - (rel_at as i64 + 4));
                if rel.is_err() {
                    *out_of_range = true;
                }
                buf.emit(&rel.unwrap_or(0).to_le_bytes());
            }
            None => {
                patches.push(rel_at);
                buf.emit(&[0, 0, 0, 0]);
            }
        }
    }
}

impl<'a> Lowerer<'a> {
    /// Emit the streamlined ZGC split fast path for compact `Op::New`, falling
    /// back to `emit_inline_tlab_new_ir_split_opts` for legacy or non-lean plans.
    pub(in crate::ir_lower) fn emit_opcost_zgc_new_split(
        &mut self,
        plan: &InlineTlabPlan,
        stub_target: usize,
        skip_layout_guard: bool,
        direct_dst: Option<u8>,
    ) -> Option<(ZgcAllocSplit, bool)> {
        let direct_dst = zgc_split_direct_dst(direct_dst);
        let compact = cratonvm_types::compact_tlab_total_size(plan.class_id, plan.num_fields);
        if !zgc_split_lean_flags_ok()
            || plan.announce == 0
            || plan.skip_post_init
            || (plan.thread_tls_disp == 0 && plan.thread_slot_off <= 0)
            || plan.cursor_off == plan.end_off
            || stub_target == 0
            || cratonvm_types::MARK_WORD_OFFSET > 127
            || compact.is_none()
        {
            return crate::runtime_lowering::emit_inline_tlab_new_ir_split_opts(
                &mut self.buf,
                plan,
                stub_target,
                skip_layout_guard,
            )
            .map(|split| (split, false));
        }
        let total = compact?;
        let Ok(total_i32) = i32::try_from(total) else {
            return None;
        };
        if total % 8 != 0 {
            return None;
        }
        let announce_valid =
            self.block_cse_zgc_announce_valid() && !matches!(direct_dst, Some(R9 | R10));
        let (guard_addr, expected) = cratonvm_types::layout_replace_guard(plan.class_id);
        let mut slow = Vec::new();
        if !skip_layout_guard {
            let here = self.buf.as_ptr() as usize + self.buf.pos();
            if let Ok(disp) = i32::try_from((guard_addr as i128) - (here as i128 + 10)) {
                self.buf.emit(&[0x81, 0x3D]); // CMP DWORD [RIP + disp32], imm32
                self.buf.emit(&disp.to_le_bytes());
            } else {
                self.emit_mov_reg_imm64(R11, guard_addr as u64);
                self.buf.emit(&[0x41, 0x81, 0x3B]); // CMP DWORD [R11], imm32
            }
            self.buf.emit(&expected.to_le_bytes());
            slow.push(emit_jcc_rel32(&mut self.buf, 0x85)); // JNE .slow
        }
        if !announce_valid {
            emit_load_tlab_thread_r10(
                &mut self.buf,
                plan.thread_tls_disp,
                plan.thread_slot_off,
                &mut slow,
            );
        }
        // MOV R11, [R10 + cursor_off]; gate TEST R11B, 7; JNE .slow on align-test switch.
        self.buf.emit(&[0x4D, 0x8B, 0x9A]);
        self.buf.emit(&plan.cursor_off.to_le_bytes());
        if !crate::runtime_lowering::zgc_tlab_align_test_enabled() {
            self.buf.emit(&[0x41, 0xF6, 0xC3, 0x07]);
            slow.push(emit_jcc_rel32(&mut self.buf, 0x85));
        }
        // LEA RAX, [R11 + total_i32]; CMP RAX, [R10 + end_off]; JA .slow.
        self.buf.emit(&[0x49, 0x8D, 0x83]);
        self.buf.emit(&total_i32.to_le_bytes());
        self.buf.emit(&[0x49, 0x3B, 0x82]);
        self.buf.emit(&plan.end_off.to_le_bytes());
        slow.push(emit_jcc_rel32(&mut self.buf, 0x87));
        let _ = alloc_prefetchw_supported;
        emit_zgc_prefetch(&mut self.buf, true, Some(total_i32));
        // Compact header: class_id at [R11+0], compact+header mark flags at [R11+4].
        self.buf.emit(&[0x41, 0xC7, 0x03]);
        self.buf.emit(&plan.class_id.to_le_bytes());
        let flags = u32::from(cratonvm_types::GC_FLAG_COMPACT | cratonvm_types::GC_FLAG_HEADER) << 24;
        self.buf.emit(&[0x41, 0xC7, 0x43, cratonvm_types::MARK_WORD_OFFSET as u8]);
        self.buf.emit(&flags.to_le_bytes());
        let to_helper =
            emit_opcost_zgc_inline_announce(&mut self.buf, plan.cursor_off, direct_dst, announce_valid);
        self.block_cse_mark_zgc_announce_valid();
        Some((
            ZgcAllocSplit {
                to_helper,
                slow,
                commit: crate::x64::ZgcAnnounceCommit::Size(total_i32),
                helper_first: crate::x64::zgc_helper_before_commit_enabled(),
                total: total_i32,
            },
            direct_dst.is_some(),
        ))
    }

    /// Lower ZGC `Op::NewArray` on the split fall-through path, sinking its
    /// safepoint map and helper/stub cold paths past the loop body while
    /// keeping `Ref` GP residency intact.
    pub(in crate::ir_lower) fn try_lower_zgc_newarray_split(
        &mut self,
        id: NodeId,
        len: NodeId,
        element_type: u8,
        component_class_id: u32,
    ) -> bool {
        self.try_lower_zgc_newarray_split_with_reg(
            id,
            len,
            element_type,
            component_class_id,
            cratonvm_types::jit_tlab_registration_required(),
        )
    }

    pub(in crate::ir_lower) fn try_lower_zgc_newarray_split_with_reg(
        &mut self,
        id: NodeId,
        len: NodeId,
        element_type: u8,
        component_class_id: u32,
        registration_required: bool,
    ) -> bool {
        if !registration_required
            || !ir_inline_tlab_enabled()
            || !crate::x64::zgc_inline_array_announce_enabled()
            || !crate::x64::zgc_inline_arm_fast_join_enabled()
            || self.zgc_note_tlab_object == 0
            || !self.zgc_alloc_tail_admitted()
            || !self.zgc_inline_arm_fast_join_admitted(self.zgc_note_tlab_object)
            || (self.peek_tlab_thread_tls_disp() == 0 && self.shadow_thread_slot_off <= 0)
            || self.tlab_cursor_off == self.tlab_end_off
        {
            return false;
        }
        if element_type == 0 && !crate::x64::inline_tlab_anewarray_enabled() {
            return false;
        }
        let Some(elem) = cratonvm_types::array_element_type_from_tag(element_type) else {
            return false;
        };
        let target = if element_type != 0 {
            self.newarray
        } else {
            self.anewarray_object
        };
        if target == 0 {
            return false;
        }
        let is_const_len_node = matches!(
            self.graph.nodes.get(len as usize).map(|n| &n.op),
            Some(Op::Const(_))
        );
        let const_length = match self.graph.nodes.get(len as usize).map(|n| &n.op) {
            Some(Op::Const(v)) => i32::try_from(*v).ok().and_then(|v| u32::try_from(v).ok()),
            _ => None,
        };
        let const_bakes = zgc_split_lean_flags_ok()
            && crate::runtime_lowering::ir_newarray_const_length_bakes(
                element_type,
                self.zgc_note_tlab_object,
                const_length,
            );
        // A constant length that cannot fit the inline TLAB bump (negative or
        // `> max_len`) would always jump to `.slow`; let the stub-only arm emit
        // the direct helper call without dead TLAB bump instructions.
        if is_const_len_node && !const_bakes && ir_newarray_const_length_enabled() {
            return false;
        }
        let len_home_dropped = self
            .home_dropped
            .get(len as usize)
            .copied()
            .unwrap_or(false)
            || self.is_cold_spill_only(len);
        let mut slow_const_len_spill = None;
        let length_slot = if len_home_dropped {
            if const_bakes {
                slow_const_len_spill = const_length;
            } else {
                self.gp_load_value(RAX, len);
                self.store_rax(self.phi_copy_scratch_slot_off);
            }
            self.phi_copy_scratch_slot_off
        } else {
            self.slot_of(len)
        };
        let array_plan = InlineTlabArrayPlan {
            thread_slot_off: self.shadow_thread_slot_off,
            thread_tls_disp: self.ir_tlab_thread_tls_disp(),
            cursor_off: self.tlab_cursor_off,
            end_off: self.tlab_end_off,
            context_off: self.context_slot_off,
            atype: element_type,
            length_off: length_slot,
            announce: self.zgc_note_tlab_object,
            component_class_id: (element_type == 0).then_some(component_class_id),
            const_length,
        };
        let sink_map = !self.frame_block.is_empty() && self.frame_block_shared;
        let mut slow_map_bytes = Vec::new();
        let mut ensure_frame_block = false;
        let map = if sink_map {
            let map_start = self.buf.mark();
            let maps_before = self.oop_maps.len();
            self.emit_pending_call_clears();
            let sp_live_hi = self.spill_high_water;
            self.defer_frame_block_ensure = true;
            let map = self.emit_safepoint_map(sp_live_hi);
            self.defer_frame_block_ensure = false;
            let map_end = self.buf.pos();
            slow_map_bytes = self.buf.as_slice()[map_start.len..map_end].to_vec();
            self.buf.rewind_to_mark(map_start);
            ensure_frame_block = self
                .oop_maps
                .get(maps_before)
                .is_some_and(|m| !m.frame_slot_offsets.is_empty());
            map
        } else {
            self.disarm_alloc_site(id);
            if let Some(v) = slow_const_len_spill {
                self.emit_mov_reg_imm64(RAX, u64::from(v));
                self.store_rax(self.phi_copy_scratch_slot_off);
            }
            slow_const_len_spill = None;
            let sp_live_hi = self.spill_high_water;
            self.emit_safepoint_map(sp_live_hi)
        };
        let slot = self.alloc_slot(id);
        let direct_dst = self.reference_result_gpr(slot);
        let Some((split, dst_handled)) =
            self.emit_opcost_zgc_newarray_split(&array_plan, elem, target, direct_dst)
        else {
            // Unreachable under checked preconditions; emit stub synchronously if ever declined.
            let mut slow = Vec::new();
            let jump = emit_jmp_rel32(&mut self.buf);
            slow.push(jump);
            let split = ZgcAllocSplit {
                to_helper: Vec::new(),
                slow,
                commit: crate::x64::ZgcAnnounceCommit::AlreadyCommitted,
                helper_first: false,
                total: 0,
            };
            self.defer_zgc_alloc_tail(
                id,
                slot,
                DeferredZgcAllocKind::Array {
                    plan: array_plan,
                    stub_target: target,
                    slow_map_bytes,
                    ensure_frame_block,
                    slow_const_len_spill,
                    direct_dst: None,
                },
                split,
                map,
            );
            return true;
        };
        let handled_dst = direct_dst.filter(|_| dst_handled);
        self.defer_zgc_alloc_tail_direct(
            id,
            slot,
            DeferredZgcAllocKind::Array {
                plan: array_plan,
                stub_target: target,
                slow_map_bytes,
                ensure_frame_block,
                slow_const_len_spill,
                direct_dst: handled_dst,
            },
            split,
            map,
            handled_dst.is_some(),
        );
        true
    }

    pub(in crate::ir_lower) fn emit_opcost_zgc_newarray_split(
        &mut self,
        plan: &InlineTlabArrayPlan,
        elem: cratonvm_types::ArrayElementType,
        target: usize,
        direct_dst: Option<u8>,
    ) -> Option<(ZgcAllocSplit, bool)> {
        let direct_dst = zgc_split_direct_dst(direct_dst);
        if !zgc_split_lean_flags_ok()
            || (plan.thread_tls_disp == 0 && plan.thread_slot_off <= 0)
            || plan.cursor_off == plan.end_off
        {
            return crate::runtime_lowering::emit_inline_tlab_newarray_ir_split(
                &mut self.buf,
                plan,
                target,
            )
            .map(|split| (split, false));
        }
        let log2_elem: u8 = match cratonvm_types::element_byte_size(elem) {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            _ => return None,
        };
        let elem_size = 1usize << log2_elem;
        let disp8 = |off: usize| u8::try_from(off).ok().filter(|d| *d <= 127);
        let (Some(len_disp), Some(mark_disp), Some(hash_disp), Some(data_disp)) = (
            disp8(cratonvm_types::ARRAY_LENGTH_OFFSET),
            disp8(cratonvm_types::MARK_WORD_OFFSET),
            disp8(cratonvm_types::IDENTITY_HASH_OFFSET),
            disp8(cratonvm_types::ARRAY_DATA_OFFSET),
        ) else {
            return None;
        };
        let Ok(max_len) =
            i32::try_from((IR_INLINE_ARRAY_TLAB_MAX_ALLOC - cratonvm_types::ARRAY_DATA_OFFSET) / elem_size)
        else {
            return None;
        };
        let class_word = if plan.atype == 0 {
            plan.component_class_id?
        } else {
            0
        };
        let mark = cratonvm_types::ObjectHeader::new(
            cratonvm_types::ClassId::new(0),
            cratonvm_types::ObjectKind::Array,
            elem,
            0,
            0,
        )
        .mark_word
        .load(std::sync::atomic::Ordering::Relaxed);
        let const_size: Option<(u32, i32)> = plan
            .const_length
            .filter(|_| ir_newarray_const_length_enabled())
            .filter(|&n| i32::try_from(n).is_ok_and(|n| n <= max_len))
            .and_then(|n| {
                let data = (usize::try_from(n).ok()? << log2_elem).checked_add(7)? & !7usize;
                let total = cratonvm_types::ARRAY_DATA_OFFSET.checked_add(data)?;
                Some((n, i32::try_from(total).ok()?))
            });
        let announce_valid =
            self.block_cse_zgc_announce_valid() && !matches!(direct_dst, Some(R9 | R10));
        let mut slow = Vec::new();
        if !announce_valid {
            emit_load_tlab_thread_r10(
                &mut self.buf,
                plan.thread_tls_disp,
                plan.thread_slot_off,
                &mut slow,
            );
        }
        if const_size.is_none() {
            self.buf.emit(&[0x8B, 0x8D]); // MOV ECX, [RBP + disp32] (zero-extends)
            self.buf.emit(&(-plan.length_off).to_le_bytes());
            self.buf.emit(&[0x81, 0xF9]); // CMP ECX, max_len
            self.buf.emit(&max_len.to_le_bytes());
            slow.push(emit_jcc_rel32(&mut self.buf, 0x87)); // JA .slow
        }
        // MOV R11, [R10 + cursor_off]; gate TEST R11B, 7; JNE .slow on align-test switch.
        self.buf.emit(&[0x4D, 0x8B, 0x9A]);
        self.buf.emit(&plan.cursor_off.to_le_bytes());
        if !crate::runtime_lowering::zgc_tlab_align_test_enabled() {
            self.buf.emit(&[0x41, 0xF6, 0xC3, 0x07]);
            slow.push(emit_jcc_rel32(&mut self.buf, 0x85));
        }
        if let Some((_, total)) = const_size {
            self.buf.emit(&[0x49, 0x8D, 0x83]); // LEA RAX, [R11 + total]
            self.buf.emit(&total.to_le_bytes());
        } else {
            let round = log2_elem < 3;
            let disp = i32::from(data_disp) + if round { 7 } else { 0 };
            self.buf
                .emit(&[0x48, 0x8D, 0x14, ((log2_elem & 3) << 6) | 0x0D]);
            self.buf.emit(&disp.to_le_bytes());
            if round {
                self.buf.emit(&[0x48, 0x83, 0xE2, 0xF8]); // AND RDX, -8
            }
            self.buf.emit(&[0x49, 0x8D, 0x04, 0x13]); // LEA RAX, [R11 + RDX]
        }
        self.buf.emit(&[0x49, 0x3B, 0x82]); // CMP RAX, [R10 + end_off]
        self.buf.emit(&plan.end_off.to_le_bytes());
        slow.push(emit_jcc_rel32(&mut self.buf, 0x87)); // JA .slow
        emit_zgc_prefetch(&mut self.buf, false, const_size.map(|(_, t)| t));
        // Four-dword array header before commit (coalesce len+hash when const non-negative i32).
        self.buf.emit(&[0x41, 0xC7, 0x43, 0x00]);
        self.buf.emit(&class_word.to_le_bytes());
        let mut mark_done_with_len = false;
        let _ = &mut mark_done_with_len;
        if let Some((n, _)) = const_size {
            if i32::try_from(n).is_ok() && hash_disp == len_disp.wrapping_add(4) {
                self.buf.emit(&[0x49, 0xC7, 0x43, len_disp]);
                self.buf.emit(&n.to_le_bytes());
                self.buf.emit(&[0x41, 0xC7, 0x43, mark_disp]);
                self.buf.emit(&mark.to_le_bytes());
                mark_done_with_len = true;
            } else {
                self.buf.emit(&[0x41, 0xC7, 0x43, len_disp]);
                self.buf.emit(&n.to_le_bytes());
            }
        } else {
            self.buf.emit(&[0x41, 0x89, 0x4B, len_disp]); // MOV DWORD [R11 + len], ECX
        }
        if !mark_done_with_len {
            self.buf.emit(&[0x41, 0xC7, 0x43, mark_disp]);
            self.buf.emit(&mark.to_le_bytes());
            self.buf.emit(&[0x41, 0xC7, 0x43, hash_disp]);
            self.buf.emit(&0u32.to_le_bytes());
        }

        let commit = match const_size {
            Some((_, total)) => crate::x64::ZgcAnnounceCommit::Size(total),
            None => crate::x64::ZgcAnnounceCommit::ArrayFromHeader { log2_elem },
        };
        let to_helper =
            emit_opcost_zgc_inline_announce(&mut self.buf, plan.cursor_off, direct_dst, announce_valid);
        self.block_cse_mark_zgc_announce_valid();
        Some((
            ZgcAllocSplit {
                to_helper,
                slow,
                commit,
                helper_first: crate::x64::zgc_helper_before_commit_enabled(),
                total: 0,
            },
            direct_dst.is_some(),
        ))
    }

    /// Cold resume helper for deferred ZGC allocation / aastore tails: reloads
    /// `R10` (thread) and zeroes `R9` (`announce`) because cold TLAB refills can
    /// land below `owned_words.first`, forcing the next allocation through the helper.
    pub(in crate::ir_lower) fn emit_reload_zgc_announce_or_zero(
        &mut self,
        tls_disp: u32,
        thread_slot_off: i32,
        _cursor_off: i32,
    ) {
        if tls_disp != 0 {
            self.buf
                .emit_byte(crate::x64::inline_rbp_tls_segment_prefix());
            self.buf.emit(&[0x4C, 0x8B, 0x14, 0x25]); // MOV R10, <seg>:[disp32]
            self.buf.emit(&tls_disp.to_le_bytes());
        } else {
            self.buf.emit(&[0x4C, 0x8B, 0x95]); // MOV R10, [RBP + disp32]
            self.buf.emit(&(-thread_slot_off).to_le_bytes());
        }
        self.buf.emit(&[0x45, 0x31, 0xC9]); // XOR R9D, R9D
    }

    /// Emit the cold helper/stub tail for `DeferredZgcAllocKind::Array`,
    /// including sunk safepoint map bytes, lazy spills, and shared frame-block
    /// publication.
    pub(in crate::ir_lower) fn emit_opcost_zgc_newarray_cold_half(
        &mut self,
        plan: &InlineTlabArrayPlan,
        stub_target: usize,
        slow_map_bytes: &[u8],
        ensure_frame_block: bool,
        slow_const_len_spill: Option<u32>,
        lazy_spills: &[(u8, i32)],
        split: &mut ZgcAllocSplit,
    ) -> usize {
        for p in split.to_helper.drain(..) {
            self.patch_rel32_to_here(p);
        }
        emit_newarray_announce_helper_arm(&mut self.buf, plan, split.commit, split.helper_first);
        emit_post_call_frame_republish(&mut self.buf, self.frame_record);
        let done = emit_jmp_rel32(&mut self.buf);
        for p in split.slow.drain(..) {
            self.patch_rel32_to_here(p);
        }
        let savebase = -self.shadow_savebase_slot_off;
        let shared = self.frame_block_shared && !self.frame_block.is_empty();
        let stub_at = self.frame_block_stub_at;
        let mut out_of_range = false;
        if let Some(v) = slow_const_len_spill {
            self.emit_mov_reg_imm64(RAX, u64::from(v));
            self.store_rax(plan.length_off);
        }
        emit_zgc_slow_pre_stub(
            &mut self.buf,
            lazy_spills,
            slow_map_bytes,
            ensure_frame_block,
            shared,
            savebase,
            stub_at,
            &mut self.frame_block_call_patches,
            &mut out_of_range,
        );
        if out_of_range {
            self.latch_bailout(Bailout::new(BailoutReason::Internal(
                "ir_lower: a frame-block publication call is out of rel32 range",
            )));
        }
        let is_ref = cratonvm_types::array_element_type_from_tag(plan.atype)
            == Some(cratonvm_types::ArrayElementType::Reference);
        let immediate = if is_ref {
            plan.component_class_id.unwrap_or(0)
        } else {
            u32::from(plan.atype)
        };
        let slow_return = emit_new_array_stub(
            &mut self.buf,
            plan.context_off,
            stub_target,
            immediate,
            plan.length_off,
            self.frame_record,
        );
        self.patch_rel32_to_here(done);
        slow_return
    }
}

/// G1 Eden-fresh initializing `Op::Store(MemKind::Ref)` sites that can elide
/// both SATB pre-gate and G1 post-write screen: receiver is an `Op::New` in the
/// same block with static size <= `max_inline_bytes` (so non-humongous, born in
/// `Eden`), and no intervening `Op::New`/`NewArray`/`Op::Call`/safepoint/escape
/// occurred between allocation and the store (so it cannot have evacuated).
pub(crate) fn g1_eden_fresh_receiver_stores(
    graph: &Graph,
    schedule: &Schedule,
    max_inline_bytes: usize,
    is_virtual: impl Fn(NodeId) -> bool,
) -> std::collections::HashSet<NodeId> {
    use std::collections::HashSet;
    let mut eden_fresh: HashSet<NodeId> = HashSet::new();
    for block in &schedule.blocks {
        let mut open: HashMap<NodeId, HashSet<i64>> = HashMap::new();
        for &id in &block.nodes {
            let Some(n) = graph.nodes.get(id as usize) else {
                open.clear();
                continue;
            };
            match &n.op {
                Op::New {
                    class_id,
                    num_fields,
                } if n.ty == IrType::Ref && !is_virtual(id) => {
                    // An allocation slow path can run a GC and promote prior age-0 objects.
                    open.clear();
                    let size = cratonvm_types::compact_tlab_total_size(*class_id, *num_fields)
                        .unwrap_or_else(|| {
                            cratonvm_types::HEADER_SIZE
                                .saturating_add(num_fields.saturating_mul(cratonvm_types::SLOT_SIZE))
                        });
                    if size <= max_inline_bytes {
                        open.insert(id, HashSet::new());
                    }
                }
                Op::Store(kind) if n.inputs.len() >= 5 && !n.is_volatile_access() => {
                    let (base, key_node, value) = (n.inputs[2], n.inputs[3], n.inputs[4]);
                    open.remove(&value);
                    let valid_key = matches!(
                        graph.nodes.get(key_node as usize).map(|m| &m.op),
                        Some(Op::Const(_))
                    );
                    if !open.contains_key(&base) || is_virtual(value) || !valid_key {
                        open.clear();
                        continue;
                    }
                    let Some(Op::Const(slot_key)) =
                        graph.nodes.get(key_node as usize).map(|m| &m.op)
                    else {
                        open.clear();
                        continue;
                    };
                    if let Some(written) = open.get_mut(&base) {
                        if matches!(kind, MemKind::Ref) && !written.contains(slot_key) {
                            eden_fresh.insert(id);
                        }
                        written.insert(*slot_key);
                    }
                }
                op if super::promoted_pending_mark::ir_pure_for_fresh_scan(op) => {}
                Op::Proj(_) | Op::Load(_) | Op::ArrayLoad(_) if !n.is_volatile_access() => {
                    for inp in &n.inputs {
                        open.remove(inp);
                    }
                }
                _ => {
                    open.clear();
                }
            }
        }
    }
    eden_fresh
}

#[cfg(all(test, target_arch = "x86_64"))]
#[path = "opcost_alloc_fast_tests.rs"]
mod tests;
