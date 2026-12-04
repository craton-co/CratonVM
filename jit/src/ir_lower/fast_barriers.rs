// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Lean fast-path helpers for field barriers, whole-heap card marks,
//! final-target `instanceof`, and entry-hoisted layout-epoch guards.

#[allow(unused_imports)]
use super::*;

/// The BIASED card-table base of a baked whole-heap hull (HotSpot's
/// `byte_map_base`): `map - (hull_lo >> card_shift)`, so the card byte of a
/// mark is `[biased + (mark >> card_shift)]` -- `SHR; MOV R11, imm64; CMP
/// byte [R11 + R10]` with no `SUB` and no hull compare in front of it.
///
/// Used only where the mark is PROVEN inside the hull
/// ([`Lowerer::emit_ir_whole_heap_card_mark_sib_fast`] after its
/// `GC_FLAG_OLD_GEN` receiver test): the Generational heap sets that flag only
/// on objects of its old generation (`OldGen` allocations and promotions, see
/// `JitRefStoreGates::post_skip_mask`), whose card table covers the whole
/// reservation `[base, base + growth_max)` and never re-points it
/// (`CardTable::refresh_jit_card_view`), and `CardTable::with_hull` refuses a
/// hull that does not contain that range. The mark is the receiver or an
/// in-bounds element of it, so `hull_lo <= mark < hull_hi`.
///
/// Why the wrapping arithmetic is exact: `hull_lo` is card-aligned
/// (`with_hull` steps whole summary groups below the card-aligned base), so
/// `(mark >> s) - (hull_lo >> s) == (mark - hull_lo) >> s`, an index in
/// `[0, cards)`. `biased` may wrap (a map below `hull_lo >> s`), but the SIB
/// address `biased + (mark >> s)` is computed modulo 2^64 like the
/// `wrapping_sub` here, so it is exactly `map + index`, a byte of the map.
/// `mark >> s` is below 2^(64 - s) (2^47 for user-space marks), so the 64-bit
/// index register never carries a sign the addressing could misread.
pub(in crate::ir_lower) fn ir_biased_card_base(
    map: usize,
    hull_lo: usize,
    card_shift: u8,
) -> usize {
    map.wrapping_sub(hull_lo >> card_shift)
}

pub(in crate::ir_lower) struct SafepointTrapReach {
    pub(in crate::ir_lower) non_skippable_bcis: std::collections::HashSet<usize>,
    pub(in crate::ir_lower) has_unscoped_trap: bool,
    pub(in crate::ir_lower) traps_by_snapshot: std::collections::HashMap<usize, Vec<(usize, NodeId)>>,
    pub(in crate::ir_lower) splice_traps_by_bci:
        std::collections::HashMap<usize, Vec<(usize, NodeId)>>,
    pub(in crate::ir_lower) node_pos: Vec<Option<(usize, usize)>>,
}

impl<'a> Lowerer<'a> {
    fn epoch_proof_bypass(&self, b: usize, block: usize) -> Option<Vec<usize>> {
        if !self.graph.catch_arm_sites.is_empty() && !self.proven_catch_arms_on {
            return None;
        }
        let dom = &self.schedule.dom;
        if !(dom.is_reachable(b) && dom.is_reachable(block) && dom.dominates(b, block)) {
            return None;
        }
        let cached = self
            .field_proof_scope_cache
            .borrow()
            .get(&(b, block, true))
            .cloned();
        let bypass = match cached {
            Some(v) => v,
            None => {
                let mut bypass: Option<Vec<usize>> = Some(Vec::new());
                for &e in self.field_proof_entry_blocks() {
                    if e == b
                        || !Self::osr_entry_runs_before_entering(self.schedule, e, Some(b))
                            .get(block)
                            .copied()
                            .unwrap_or(true)
                    {
                        continue;
                    }
                    if !self.epoch_proof_entry_is_rechecked_osr_header(e) {
                        bypass = None;
                        break;
                    }
                    if let Some(list) = bypass.as_mut() {
                        list.push(e);
                    }
                }
                self.field_proof_scope_cache
                    .borrow_mut()
                    .insert((b, block, true), bypass.clone());
                bypass
            }
        };
        let bypass = bypass?;
        if !bypass.is_empty() && !self.proven_preheader_on {
            return None;
        }
        Some(bypass)
    }

    pub(in crate::ir_lower) fn epoch_proof_reaches_query(&self, b: usize, block: usize) -> bool {
        self.epoch_proof_bypass(b, block).is_some()
    }

    /// Decoupled VM-wide layout-epoch reachability: a passed deopting
    /// `layout_replace_epoch_guard` proves the VM-wide layout epoch for every
    /// dominated block regardless of receiver `NodeId`, subject to the same
    /// OSR-entry and exception-entry checks as [`Self::field_proof_reaches`].
    pub(in crate::ir_lower) fn epoch_proof_reaches(&self, b: usize, block: usize) -> bool {
        let Some(bypass) = self.epoch_proof_bypass(b, block) else {
            return false;
        };
        if bypass.is_empty() {
            return true;
        }
        let mut obligations = self.field_proof_osr_obligations.borrow_mut();
        for e in bypass {
            if !obligations.contains(&(e, NO_NODE, false)) {
                obligations.push((e, NO_NODE, false));
            }
        }
        true
    }

    /// True if any deopting layout-epoch guard dominates `block` (ignoring the
    /// guard's original receiver `NodeId`).
    pub(in crate::ir_lower) fn epoch_proof_holds(&self, block: usize) -> bool {
        if self.proven_scope_on {
            return self
                .layout_proven
                .iter()
                .any(|&(_, b)| b == block || self.epoch_proof_reaches(b, block));
        }
        let cross_block = self.layout_guard_cross_block
            && self.call_throw_entry_blocks.is_empty()
            && self.graph.catch_arm_sites.is_empty();
        self.layout_proven.iter().any(|&(_, b)| {
            b == block
                || (cross_block
                    && self.schedule.dom.is_reachable(b)
                    && self.schedule.dom.dominates(b, block))
        })
    }

    /// Build the exact method-entry interpreter [`FrameState`] at `bci = 0` from
    /// prologue-saved [`Op::Param`] homes when `ir_prune_unconsumable_snapshots`
    /// dropped the `bci = 0` snapshot because no node at entry could deopt.
    pub(in crate::ir_lower) fn synthesize_entry_frame_state_at_zero(&self) -> Option<FrameState> {
        if self.graph.osr_compile || self.field_proof_entry_blocks().contains(&0) {
            return None;
        }
        let start_ctrl = self.schedule.blocks.first()?.ctrl;
        let starts_at_entry = matches!(
            self.graph.nodes.get(start_ctrl as usize).map(|n| &n.op),
            Some(Op::Start)
        ) || matches!(
            self.graph.nodes.get(start_ctrl as usize),
            Some(n)
                if matches!(n.op, Op::Proj(0))
                    && n.inputs
                        .first()
                        .and_then(|&id| self.graph.nodes.get(id as usize))
                        .is_some_and(|s| matches!(s.op, Op::Start))
        );
        if !starts_at_entry {
            return None;
        }
        let mut locals = Vec::with_capacity(self.num_locals.max(self.num_params));
        for i in 0..self.num_params {
            let param_node = self
                .graph
                .nodes
                .iter()
                .find(|n| matches!(n.op, Op::Param(idx) if idx as usize == i))?;
            let fv = Self::typed_stack_slot(-(((i as i32) + 1) * 8), param_node.ty);
            if matches!(fv, FrameValue::Unsupported) {
                return None;
            }
            locals.push(fv);
            if matches!(param_node.ty, IrType::Long | IrType::Double) {
                locals.push(FrameValue::Undefined);
            }
        }
        if locals.len() < self.num_locals {
            locals.resize(self.num_locals, FrameValue::Undefined);
        }
        Some(FrameState {
            class_id: 0,
            method_key: String::new(),
            bci: 0,
            locals,
            stack: Vec::new(),
            monitors: Vec::new(),
            caller: None,
        })
    }

    /// Hoist one VM-wide deopting `layout_replace_epoch_guard` to entry block 0
    /// when this method has a loop containing field accesses and block 0 can
    /// safely deopt at bci 0. OSR entries that bypass block 0 automatically
    /// receive an `OsrCheckInsn::LayoutEpoch` obligation via
    /// [`Self::epoch_proof_reaches`].
    pub(in crate::ir_lower) fn emit_entry_layout_epoch_guard_if_needed(&mut self) {
        if self.leaf_entry.plan.leaf_frame
            || !self.layout_guard_deopt_on
            || !self.proven_scope_on
            || !self.proven_preheader_on
        {
            return;
        }
        let (addr, _) = cratonvm_types::layout_replace_epoch_guard();
        if addr.is_null() || self.graph.method_self_lock.is_some() {
            return;
        }
        if self.schedule.blocks.is_empty() {
            return;
        }
        let cycles = self.field_proof_cycle_blocks().to_vec();
        let is_epoch_user = |op: &Op| {
            matches!(
                op,
                Op::Load(_)
                    | Op::Store(_)
                    | Op::New { .. }
                    | Op::Unbox { .. }
                    | Op::ExactClassIs { .. }
                    | Op::CheckCast { .. }
                    | Op::InstanceOf { .. }
                    | Op::Call { .. }
            )
        };
        let is_guard_emitting_site = |n: &Node| {
            matches!(
                n.op,
                Op::Load(_)
                    | Op::Store(_)
                    | Op::Unbox { .. }
                    | Op::ExactClassIs { .. }
                    | Op::CheckCast { .. }
                    | Op::InstanceOf { .. }
            ) || matches!(
                n.op,
                Op::New {
                    class_id,
                    num_fields,
                } if cratonvm_types::compact_tlab_total_size(class_id, num_fields).is_some()
            )
        };
        let multi_site_reaches_entry = self
            .schedule
            .blocks
            .iter()
            .enumerate()
            .filter(|&(_, blk)| {
                blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .is_some_and(is_guard_emitting_site)
                })
            })
            .filter(|&(bi, _)| self.epoch_proof_reaches_query(0, bi))
            .flat_map(|(_, blk)| blk.nodes.iter().chain(blk.terminator.iter()))
            .filter(|&&nid| {
                self.graph
                    .nodes
                    .get(nid as usize)
                    .is_some_and(is_guard_emitting_site)
            })
            .take(2)
            .count()
            >= 2;
        let has_loop_field = self.schedule.blocks.iter().enumerate().any(|(bi, blk)| {
            cycles.get(bi).copied().unwrap_or(false)
                && blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .is_some_and(|n| is_epoch_user(&n.op))
                })
        });
        if !has_loop_field && !multi_site_reaches_entry {
            return;
        }
        let loop_epoch_reaches_entry = (0..self.schedule.blocks.len()).any(|bi| {
            cycles.get(bi).copied().unwrap_or(false)
                && self.schedule.blocks[bi]
                    .nodes
                    .iter()
                    .chain(self.schedule.blocks[bi].terminator.iter())
                    .any(|&nid| {
                        self.graph
                            .nodes
                            .get(nid as usize)
                            .is_some_and(|n| is_epoch_user(&n.op))
                    })
                && self.epoch_proof_reaches_query(0, bi)
        });
        let entry_bci_zero = self
            .schedule
            .blocks
            .first()
            .and_then(|b| self.graph.nodes.get(b.ctrl as usize))
            .and_then(|n| n.bytecode_pc)
            .unwrap_or(0);
        let found_entry_bci = self.find_entry_epoch_guard_bci();
        let has_entry_snapshot = self.safepoint_first_by_bci.contains_key(&entry_bci_zero);
        let defer_to_preheader_end =
            loop_epoch_reaches_entry && self.end_preheader_layout_epoch_bci(0).is_some();
        let synthesized_entry_fs = if found_entry_bci.is_none()
            && entry_bci_zero == 0
            && !has_entry_snapshot
            && !defer_to_preheader_end
            && !self.graph.safepoints.is_empty()
            && !self.pc_is_in_a_spliced_body(0)
        {
            self.synthesize_entry_frame_state_at_zero()
        } else {
            None
        };
        let entry_bci = if synthesized_entry_fs.is_some() {
            Some(0)
        } else {
            found_entry_bci
        };
        let can_emit_at_entry = entry_bci.is_some()
            && self.call_throw_entry_blocks.is_empty()
            && (self.graph.catch_arm_sites.is_empty() || self.proven_catch_arms_on)
            && (loop_epoch_reaches_entry || multi_site_reaches_entry);
        let call_new_layout_guards = synthesized_entry_fs.is_none();
        if can_emit_at_entry {
            if let Some(entry_bci) = entry_bci {
                if self.emit_layout_epoch_cmp() {
                    if let Some(frame_state) = synthesized_entry_fs {
                        let reason = DeoptReason::ClassLoading;
                        self.transfer_bcis.insert(0);
                        self.note_flat_transfer(0, "deopt_unless", false);
                        let point = Box::new(DeoptimizationPoint {
                            native_offset: self.buf.pos() as u32,
                            bci: 0,
                            reason,
                            action: DeoptAction::Reinterpret,
                            speculation_id: crate::deopt::speculation_id(0, reason),
                            frame_state,
                            semantics: ResumeSemantics::for_reason(reason),
                        });
                        let point_ptr = point.as_ref() as *const DeoptimizationPoint as u64;
                        self.deopt_boxes.push(point);
                        self.emit_deopt_jcc_to_pad(0x85, point_ptr);
                        self.emit_forced_guard_deopt(point_ptr, false, false, reason);
                    } else {
                        self.emit_deopt_unless(0x84, entry_bci, DeoptReason::ClassLoading);
                    }
                    self.layout_proven.push((NO_NODE, 0));
                }
                if call_new_layout_guards {
                    self.emit_preheader_new_layout_guards(0, entry_bci);
                }
            }
        }
        let cycles = self.field_proof_cycle_blocks().to_vec();
        let any_uncovered_loop_field = self.schedule.blocks.iter().enumerate().any(|(bi, blk)| {
            cycles.get(bi).copied().unwrap_or(false)
                && blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .is_some_and(|n| is_epoch_user(&n.op))
                })
                && !self.epoch_proof_holds(bi)
        });
        if any_uncovered_loop_field {
            self.plan_preheader_layout_epoch_guards();
        }
        // Fallback when neither the bci-0 snapshot nor `synthesize_entry_frame_state_at_zero`
        // produced an entry guard: build the bci-0 frame straight from the parameters.
        let loop_field_reaches_entry = (0..self.schedule.blocks.len()).any(|bi| {
            cycles.get(bi).copied().unwrap_or(false)
                && self.schedule.blocks[bi]
                    .nodes
                    .iter()
                    .chain(self.schedule.blocks[bi].terminator.iter())
                    .any(|&nid| {
                        self.graph
                            .nodes
                            .get(nid as usize)
                            .is_some_and(|n| is_epoch_user(&n.op))
                    })
                && self.epoch_proof_reaches_query(0, bi)
        });
        if !self.epoch_proof_holds(0)
            && !self.preheader_epoch_guards.contains_key(&0)
            && !self.preheader_tail_epoch_guards.contains_key(&0)
            && entry_bci_zero == 0
            && !self.graph.osr_compile
            && !self.pc_is_in_a_spliced_body(0)
            && !self.keep_set_chain_only_pcs.contains(&0)
            && !self.safepoint_first_by_bci.contains_key(&0)
            && self.call_throw_entry_blocks.is_empty()
            && (self.graph.catch_arm_sites.is_empty() || self.proven_catch_arms_on)
            && (loop_field_reaches_entry || multi_site_reaches_entry)
        {
            if self.emit_entry_param_layout_epoch_guard() {
                self.preheader_epoch_guards.clear();
            }
        }
    }

    /// Synthesize a bci-0 `ClassLoading` deoptimization point straight from the
    /// method parameters when entry block 0 had all safepoint snapshots pruned.
    pub(in crate::ir_lower) fn emit_entry_param_layout_epoch_guard(&mut self) -> bool {
        let mut params: Vec<Option<(NodeId, IrType)>> = vec![None; self.num_params];
        for (idx, node) in self.graph.nodes.iter().enumerate() {
            if let Op::Param(slot) = node.op {
                let s = slot as usize;
                if s >= self.num_params {
                    return false;
                }
                if params[s].is_none() {
                    params[s] = Some((idx as NodeId, node.ty));
                }
            }
        }
        let mut locals = vec![FrameValue::Undefined; self.num_locals];
        let mut jvm_slot = 0usize;
        for (s, entry) in params.into_iter().enumerate() {
            let (pid, ty) = match entry {
                Some(pair) => pair,
                None if self.graph.receiver_param == Some(s as u16)
                    && jvm_slot < self.num_locals =>
                {
                    locals[jvm_slot] = FrameValue::StackSlotRef(-(((jvm_slot as i32) + 1) * 8));
                    jvm_slot += 1;
                    continue;
                }
                None => return false,
            };
            if jvm_slot >= self.num_locals || !self.frame_value_located(pid) {
                return false;
            }
            let fv = self.frame_value_for(pid);
            if matches!(fv, FrameValue::Unsupported) {
                return false;
            }
            locals[jvm_slot] = fv;
            jvm_slot += if matches!(ty, IrType::Long | IrType::Double) {
                2
            } else {
                1
            };
        }
        if !self.emit_layout_epoch_cmp() {
            return false;
        }
        let reason = DeoptReason::ClassLoading;
        self.transfer_bcis.insert(0);
        let point = Box::new(DeoptimizationPoint {
            native_offset: self.buf.pos() as u32,
            bci: 0,
            reason,
            action: DeoptAction::Reinterpret,
            speculation_id: crate::deopt::speculation_id(0, reason),
            frame_state: FrameState {
                class_id: 0,
                method_key: String::new(),
                bci: 0,
                locals,
                stack: Vec::new(),
                monitors: Vec::new(),
                caller: None,
            },
            semantics: ResumeSemantics::for_reason(reason),
        });
        let point_ptr = point.as_ref() as *const DeoptimizationPoint as u64;
        self.deopt_boxes.push(point);
        if crate::osr_exit::guard_reason_is_exact(reason) {
            self.classified_guard_exits += 1;
        }
        self.emit_deopt_jcc_to_pad(0x85, point_ptr);
        self.emit_forced_guard_deopt(point_ptr, false, false, reason);
        self.layout_proven.push((NO_NODE, 0));
        true
    }

    pub(in crate::ir_lower) fn earliest_entry_block_layout_epoch_bci(&self) -> Option<usize> {
        let blk0 = self.schedule.blocks.first()?;
        for &nid in blk0.nodes.iter().chain(blk0.terminator.iter()) {
            let Some(node) = self.graph.nodes.get(nid as usize) else {
                continue;
            };
            if let Some(bci) = node.bytecode_pc {
                if !self.pc_is_in_a_spliced_body(bci) {
                    if let Some(&si) = self.safepoint_first_by_bci.get(&bci) {
                        if self.flat_site_frame_located(bci) {
                            if let Some(sp) = self.graph.safepoints.get(si) {
                                let entry_only_values = sp
                                    .locals
                                    .iter()
                                    .chain(sp.stack.iter())
                                    .chain(sp.monitors.iter())
                                    .all(|&v| {
                                        v == NO_NODE
                                            || self.graph.nodes.get(v as usize).is_some_and(|vn| {
                                                matches!(
                                                    vn.op,
                                                    Op::Param(_)
                                                        | Op::Const(_)
                                                        | Op::ConstF(_)
                                                        | Op::Dead
                                                )
                                            })
                                    });
                                if entry_only_values {
                                    return Some(bci);
                                }
                            }
                        }
                    }
                }
            }
            if !op_cannot_deopt(&node.op) {
                break;
            }
        }
        None
    }

    pub(in crate::ir_lower) fn find_entry_epoch_guard_bci(&self) -> Option<usize> {
        let entry_bci = self
            .schedule
            .blocks
            .first()
            .and_then(|b| self.graph.nodes.get(b.ctrl as usize))
            .and_then(|n| n.bytecode_pc)
            .unwrap_or(0);
        if entry_bci == 0
            && !self.pc_is_in_a_spliced_body(entry_bci)
            && self.safepoint_first_by_bci.contains_key(&entry_bci)
            && self.flat_site_frame_located(entry_bci)
        {
            return Some(entry_bci);
        }
        let b0 = self.schedule.blocks.first()?;
        for &nid in b0.nodes.iter().chain(b0.terminator.iter()) {
            let Some(n) = self.graph.nodes.get(nid as usize) else {
                continue;
            };
            if let Some(bci) = n.bytecode_pc {
                if !self.pc_is_in_a_spliced_body(bci)
                    && !self.keep_set_chain_only_pcs.contains(&bci)
                    && self.preheader_safepoint_ready(0, bci, nid, false)
                {
                    return Some(bci);
                }
            }
            if n.op != Op::Dead
                && !op_cannot_deopt(&n.op)
                && !guard_const_true_cannot_trap(self.graph, n)
            {
                break;
            }
        }
        None
    }

    /// True on Gen/Serial (`GenHeap`): `JIT_READ_BOUNDS` stays live until heap `Drop`
    /// and slots hold plain pointers, so per-read `emit_read_bounds_live_check` is
    /// unnecessary on proven/trusted reference loads.
    pub(in crate::ir_lower) fn gen_bounds_always_live(&self) -> bool {
        self.ref_store_post_skip_mask.is_some()
            && self.zgc_fused_gate.is_none()
            && self.read_bounds_addr != 0
    }

    /// True when ZGC plain-pointer read barriers are armed for this VM.
    pub(in crate::ir_lower) fn zgc_plain_read_barrier_active(&self) -> bool {
        self.zgc_fused_gate.is_some() && self.direct_helpers.zgc_read_barrier_armed_addr != 0
    }

    /// Compare `ZGC_READ_BARRIER_ARMED` against 0 (ZF=1 iff unarmed). Clobbers R11 & flags.
    pub(in crate::ir_lower) fn emit_zgc_unarmed_cmp(&mut self) {
        let addr = if self.direct_helpers.zgc_read_barrier_armed_addr != 0 {
            self.direct_helpers.zgc_read_barrier_armed_addr
        } else {
            cratonvm_types::zgc_read_barrier_armed_addr()
        };
        if let Ok(disp32) = i32::try_from(addr) {
            self.buf.emit(&[0x80, 0x3C, 0x25]); // CMP BYTE [disp32], 0
            self.buf.emit(&disp32.to_le_bytes());
            self.buf.emit_byte(0);
        } else {
            self.emit_mov_reg_imm64(R11, addr as u64);
            self.buf.emit(&[0x41, 0x80, 0x3B, 0x00]); // CMP BYTE [R11], 0
        }
    }

    /// Branch to `slow` if `ZGC_READ_BARRIER_ARMED` is non-zero. Clobbers R11 & flags.
    pub(in crate::ir_lower) fn emit_zgc_unarmed_check(&mut self, slow: &mut Vec<usize>) {
        if self.zgc_unarmed_proven_here() || self.block_cse_zgc_unarmed_checked() {
            return;
        }
        if self.direct_helpers.zgc_read_barrier_armed_addr != 0 {
            self.emit_zgc_unarmed_cmp();
            slow.push(self.emit_jcc_rel32(0x85)); // JNE -> slow
        }
    }

    /// Deopt at `pc` if `ZGC_READ_BARRIER_ARMED` is non-zero. Clobbers R11 & flags.
    pub(in crate::ir_lower) fn emit_zgc_unarmed_deopt(&mut self, pc: usize) {
        if self.zgc_unarmed_proven_here() || self.block_cse_zgc_unarmed_checked() {
            return;
        }
        self.emit_zgc_unarmed_cmp();
        self.emit_deopt_unless(0x84, pc, DeoptReason::ClassLoading); // JE continue
        self.block_cse_mark_zgc_unarmed_checked();
    }


    /// True when the current scheduled block has another `Op::Load(MemKind::Ref)`
    /// strictly after `self.cur_def`.
    pub(in crate::ir_lower) fn has_later_ref_load_in_block(&self) -> bool {
        let Some(cur) = self.cur_def else {
            return false;
        };
        let Some(blk) = self.schedule.blocks.get(self.cur_lower_block) else {
            return false;
        };
        let Some(pos) = blk.nodes.iter().position(|&nid| nid == cur) else {
            return false;
        };
        blk.nodes[pos + 1..].iter().any(|&nid| {
            self.graph
                .nodes
                .get(nid as usize)
                .is_some_and(|n| matches!(n.op, Op::Load(MemKind::Ref)))
        })
    }

    /// Trapping ZGC plain-pointer reference load: checks `ZGC_READ_BARRIER_ARMED == 0`
    /// once per straight-line block via deopt (never rejoins), loads `[receiver + cell_off]`
    /// without clobbering `receiver` prior to the bit-63 deopt check, and records
    /// `zgc_unarmed_checked` for subsequent loads in the block.
    pub(in crate::ir_lower) fn emit_zgc_plain_proven_ref_load(
        &mut self,
        receiver: u8,
        cell_off: i32,
        dst: u8,
        pc: usize,
    ) {
        use crate::x64::isel::{Mem, Op as MachineOp, Operand, Req, Ty};

        if self.zgc_unarmed_proven_here() {
            self.emit_field_instruction(Req::new(
                MachineOp::Mov,
                Ty::I64,
                Operand::Gpr(dst),
                Operand::Mem(Mem::base_disp32(receiver, i64::from(cell_off))),
            ));
            return;
        }
        if !self.block_cse_zgc_unarmed_checked() {
            self.emit_zgc_unarmed_cmp();
            self.emit_deopt_unless(0x84, pc, DeoptReason::ReceiverTypeChanged);
        }
        self.block_cse_mark_zgc_unarmed_checked();
        let load_reg = if dst == receiver { R11 } else { dst };
        self.emit_field_instruction(Req::new(
            MachineOp::Mov,
            Ty::I64,
            Operand::Gpr(load_reg),
            Operand::Mem(Mem::base_disp32(receiver, i64::from(cell_off))),
        ));
        let rex = 0x48 | if load_reg >= 8 { 0x05 } else { 0x00 };
        let modrm = 0xC0 | ((load_reg & 7) << 3) | (load_reg & 7);
        self.buf.emit(&[rex, 0x85, modrm]); // TEST load_reg, load_reg
        self.emit_deopt_unless(0x89, pc, DeoptReason::ReceiverTypeChanged); // JNS continue
        if dst == receiver {
            self.emit_mov_reg_reg64(dst, R11);
        }
    }

    pub(in crate::ir_lower) fn zgc_unarmed_proven_here(&self) -> bool {
        self.zgc_unarmed_safe_blocks
            .get(self.cur_lower_block)
            .copied()
            .unwrap_or(false)
    }

    /// Core ZGC plain-pointer read guard (`ZGC_READ_BARRIER_ARMED == 0` check
    /// via `emit_zgc_unarmed_cmp` unless block-CSE proven, then bit-63 tag check).
    pub(in crate::ir_lower) fn emit_zgc_plain_ref_word_guard_core(
        &mut self,
        dst: u8,
        slow: &mut Vec<usize>,
    ) {
        debug_assert_ne!(dst, R11);
        if !self.zgc_unarmed_proven_here() && !self.block_cse_zgc_unarmed_checked() {
            self.emit_zgc_unarmed_cmp();
            slow.push(self.emit_jcc_rel32(0x85)); // JNE -> slow
        }
        let rex = 0x48 | if dst >= 8 { 0x05 } else { 0x00 };
        let modrm = 0xC0 | ((dst & 7) << 3) | (dst & 7);
        self.buf.emit(&[rex, 0x85, modrm]); // TEST dst, dst
        slow.push(self.emit_jcc_rel32(0x88)); // JS -> slow (bit 63 colored tag)
    }

    /// On plain-pointer ZGC (`zgc_fused_gate.is_some()` and no colored base),
    /// check that ZGC's read barrier is still unarmed (unless already hoisted
    /// and rechecked at loop safepoints) and verify bit 63 (`TEST dst, dst; JS slow`).
    pub(in crate::ir_lower) fn emit_zgc_plain_ref_word_guard(
        &mut self,
        dst: u8,
        slow: &mut Vec<usize>,
    ) {
        if self.direct_helpers.zgc_read_barrier_armed_addr == 0 {
            return;
        }
        self.emit_zgc_plain_ref_word_guard_core(dst, slow);
    }

    /// True when ZGC plain-store reference barriers can run inline behind the
    /// fused/pre gate (`!narrow_oops_enabled()` and `zgc_fused_gate.is_some()`).
    pub(in crate::ir_lower) fn zgc_plain_inline_ref_store_ok(&self) -> bool {
        !cratonvm_types::narrow_oops_enabled() && self.zgc_fused_gate.is_some()
    }

    /// True when `value` is a `Op::InstanceOf` or `Cmp(Eq/Ne, InstanceOf, 0)` that
    /// proves `base != null` in `block`'s strictly dominated path.
    pub(in crate::ir_lower) fn dominating_instanceof_proves_non_null(
        &self,
        base: NodeId,
        block: usize,
    ) -> bool {
        let dom = &self.schedule.dom;
        if !dom.is_reachable(block) {
            return false;
        }
        let target_canon = self.field_proof_canon(base);
        let entries = self.field_proof_entry_blocks();
        let no_throw_entries =
            self.call_throw_entry_blocks.is_empty() && self.graph.catch_arm_sites.is_empty();
        for (tb, blk) in self.schedule.blocks.iter().enumerate() {
            if !dom.is_reachable(tb) || !dom.dominates(tb, block) {
                continue;
            }
            if !no_throw_entries {
                continue;
            }
            if entries.iter().any(|&e| {
                e != tb
                    && Self::osr_entry_runs_before_entering(self.schedule, e, Some(tb))
                        .get(block)
                        .copied()
                        .unwrap_or(true)
            }) {
                continue;
            }
            if blk.predecessors.len() != 1 {
                continue;
            }
            let Some(ctrl_node) = self.graph.nodes.get(blk.ctrl as usize) else {
                continue;
            };
            let proj_idx = match ctrl_node.op {
                Op::Proj(0) => 0u32,
                Op::Proj(1) => 1u32,
                _ => continue,
            };
            let Some(&if_id) = ctrl_node.inputs.first() else {
                continue;
            };
            let Some(if_node) = self.graph.nodes.get(if_id as usize) else {
                continue;
            };
            if if_node.op != Op::If || if_node.inputs.len() < 2 {
                continue;
            }
            let cond_id = if_node.inputs[1];
            let Some(cond) = self.graph.nodes.get(cond_id as usize) else {
                continue;
            };
            let inst_id = match (&cond.op, proj_idx) {
                (Op::InstanceOf { .. }, 0) => Some(cond_id),
                (Op::ExactClassIs { class_id }, 0) if *class_id != 0 => Some(cond_id),
                (Op::Cmp(CmpOp::Ne), 0) | (Op::Cmp(CmpOp::Eq), 1) if cond.inputs.len() == 2 => {
                    let is_zero = |x: NodeId| {
                        self.graph
                            .nodes
                            .get(x as usize)
                            .is_some_and(|n| matches!(n.op, Op::Const(0)))
                    };
                    if is_zero(cond.inputs[1]) {
                        Some(cond.inputs[0])
                    } else if is_zero(cond.inputs[0]) {
                        Some(cond.inputs[1])
                    } else {
                        None
                    }
                }
                _ => None,
            };
            let Some(inst_id) = inst_id else {
                continue;
            };
            let Some(inst) = self.graph.nodes.get(inst_id as usize) else {
                continue;
            };
            let proven_recv = match inst.op {
                Op::InstanceOf { .. } => inst.inputs.get(2).copied(),
                Op::ExactClassIs { class_id } if class_id != 0 => inst.inputs.first().copied(),
                _ => None,
            };
            if proven_recv.is_some_and(|v| v == base || self.field_proof_canon(v) == target_canon) {
                return true;
            }
        }
        false
    }

    /// Ultra-lean final-class `instanceof` miss arm using `typecheck_rows` status
    /// byte (`STATUS_HIERARCHY_ONLY`) directly, avoiding miss-memo stores and
    /// 4-hop display verdict traversal.
    pub(in crate::ir_lower) fn emit_instanceof_final_miss_fast(
        &mut self,
        site_name: Option<&str>,
        slow: &mut Vec<usize>,
        zero: &mut Vec<usize>,
    ) -> bool {
        let Some(rows) = self.typecheck_rows_base() else {
            return false;
        };
        self.emit_instanceof_final_miss_fast_with_rows(rows, site_name, slow, zero)
    }

    pub(in crate::ir_lower) fn emit_instanceof_final_miss_fast_with_rows(
        &mut self,
        rows: usize,
        site_name: Option<&str>,
        slow: &mut Vec<usize>,
        zero: &mut Vec<usize>,
    ) -> bool {
        if rows == 0 || rows % crate::typecheck_rows::ROW_BYTES != 0 {
            return false;
        }
        self.note_rcx_written();
        self.buf.emit(&[0x8B, 0x08]); // MOV ECX, [RAX]
        self.buf.emit(&[0x81, 0xF9]); // CMP ECX, ROWS_CAP
        self.buf
            .emit(&crate::typecheck_rows::ROWS_CAP.to_le_bytes());
        slow.push(self.emit_jcc_rel32(0x83)); // JAE slow (covers >= 0x8000_0000 proxy ids)
        self.buf
            .emit(&[0xC1, 0xE1, crate::typecheck_rows::ROW_SHIFT]); // SHL ECX, 6
        self.emit_mov_reg_imm64(R11, rows as u64);
        self.buf.emit(&[
            0x41,
            0x80,
            0x3C,
            0x0B,
            crate::typecheck_rows::STATUS_HIERARCHY_ONLY as u8,
        ]); // CMP BYTE [R11 + RCX], STATUS_HIERARCHY_ONLY
        slow.push(self.emit_jcc_rel32(0x85)); // JNE slow
        if !typecheck_site_is_boot_package(site_name) {
            let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
            self.emit_ir_satb_pre_cmp(latch, true);
            slow.push(self.emit_jcc_rel32(0x85)); // JNE slow
        }
        zero.push(self.emit_jmp_rel32());
        true
    }

    /// Full `final_miss` inline `instanceof` arm: uses [`Self::emit_instanceof_final_miss_fast`]
    /// when type-check rows are available, falling back to the legacy verdict/memo path.
    pub(in crate::ir_lower) fn emit_instanceof_final_miss_arm(
        &mut self,
        cid: u32,
        site_name: Option<&str>,
        final_miss_verdict_cell: Option<usize>,
        slow: &mut Vec<usize>,
        zero: &mut Vec<usize>,
    ) {
        if self.emit_instanceof_final_miss_fast(site_name, slow, zero) {
            return;
        }
        self.buf.emit(&[0x83, 0x78, 0x00, 0x00]); // CMP DWORD [RAX+0], 0
        slow.push(self.emit_jcc_rel32(0x8C)); // JL -> helper (proxy ids)
        let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
        self.emit_mov_reg_imm64(R11, latch as u64);
        self.buf.emit(&[0x41, 0x80, 0x3B, 0x00]); // CMP BYTE [R11], 0
        slow.push(self.emit_jcc_rel32(0x85)); // JNE -> helper
        let memo = final_miss_verdict_cell
            .filter(|_| crate::typecheck_miss_memo_enabled())
            .and_then(|_| crate::typecheck_miss_memo_cell(&self.direct_helpers, cid));
        if let Some(m) = memo {
            self.emit_typecheck_miss_memo_probe(m, zero);
        }
        if let Some(cell) = final_miss_verdict_cell {
            self.note_rcx_written();
            self.buf.emit(&[0x8B, 0x08]);
            let (bytes, edges) = typecheck_receiver_verdict_bytes(cell);
            let at = self.buf.pos();
            self.buf.emit(&bytes);
            slow.extend(edges.into_iter().map(|e| at + e));
        }
        if let Some(m) = memo {
            self.emit_typecheck_miss_memo_fill(m, cid, zero);
        }
        zero.push(self.emit_jmp_rel32());
    }

    pub(in crate::ir_lower) fn has_later_distinct_store_for_r11(&self, cur_base_canon: Option<NodeId>) -> bool {
        let Some(cur) = self.cur_def else {
            return false;
        };
        let Some(blk) = self.schedule.blocks.get(self.cur_lower_block) else {
            return false;
        };
        let Some(pos) = blk.nodes.iter().position(|&nid| nid == cur) else {
            return false;
        };
        for &nid in &blk.nodes[pos + 1..] {
            if self.assigned_gpr(nid) == Some(R11) {
                return false;
            }
            let Some(gn) = self.graph.nodes.get(nid as usize) else {
                return false;
            };
            if matches!(gn.op, Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref)) {
                if matches!(gn.op, Op::ArrayStore(MemKind::Ref)) {
                    return true;
                }
                return cur_base_canon.is_none_or(|cb| {
                    gn.inputs
                        .get(2)
                        .is_some_and(|&b| self.field_proof_canon(b) != cb)
                });
            }
            let inline_ref_load = matches!(gn.op, Op::ArrayLoad(MemKind::Ref))
                && !gn.is_volatile_access()
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !narrow_oops_enabled()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields();
            let preserves = !gn.is_volatile_access()
                && (inline_ref_load
                    || (op_cannot_deopt(&gn.op)
                        && matches!(
                            gn.op,
                            Op::Param(_)
                                | Op::Const(_)
                                | Op::ConstF(_)
                                | Op::I2L
                                | Op::L2I
                                | Op::F2I
                                | Op::F2L
                                | Op::D2I
                                | Op::D2L
                                | Op::Neg
                                | Op::Add
                                | Op::Sub
                                | Op::Mul
                                | Op::And
                                | Op::Or
                                | Op::Xor
                                | Op::Shl
                                | Op::Shr
                                | Op::UShr
                                | Op::Cmp(_)
                                | Op::LCmp
                                | Op::FCmp { .. }
                                | Op::ArrayLoad(_)
                                | Op::Load(_)
                        )));
            if !preserves {
                return false;
            }
        }
        false
    }

    /// Emit a fast whole-heap card mark using 64-bit SIB (`[R11 + R10]`) when
    /// baked hull + read-first apply, falling through when already dirty (or
    /// falling back to `emit_ir_whole_heap_card_mark` when unbaked/unconditional).
    /// Returns `true` if `emit_whole_heap_fallthrough` handled the mark; skips
    /// a redundant trailing `JMP +0` only when `fallthrough_is_done` and
    /// `miss.is_none()`.
    pub(in crate::ir_lower) fn emit_ir_whole_heap_card_mark_sib_fast(
        &mut self,
        view_addr: usize,
        card_shift: u8,
        element: Option<u8>,
        to_helper: &mut Vec<usize>,
        done: &mut Vec<usize>,
        fallthrough_is_done: bool,
    ) -> bool {
        let Some((lo, cards, map)) = crate::x64::card_view_hull_baked(view_addr) else {
            return false;
        };
        let summary = ir_card_view_has_summary(view_addr);
        let read_first = summary || crate::x64::jit_whole_heap_cond_card_mark_enabled();
        if !read_first || !crate::x64::jit_whole_heap_card_mark_sib_enabled() {
            return false;
        }
        let old_mask = self
            .ref_store_post_skip_mask
            .unwrap_or(cratonvm_types::GC_FLAG_OLD_GEN);
        let old_proven = crate::x64::jit_whole_heap_miss_young_skip_enabled()
            && old_mask == cratonvm_types::GC_FLAG_OLD_GEN;
        let base_canon = if crate::x64::jit_whole_heap_miss_young_skip_enabled() {
            self.cur_def
                .and_then(|d| self.graph.nodes.get(d as usize))
                .and_then(|n| match n.op {
                    Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref) => {
                        n.inputs.get(2).copied()
                    }
                    _ => None,
                })
                .map(|b| self.field_proof_canon(b))
        } else {
            None
        };
        let biased_opt = old_proven.then(|| ir_biased_card_base(map, lo, card_shift) as u64);
        let biased_reg = biased_opt.and_then(|b| {
            self.biased_card_reg
                .filter(|&(_, hb)| hb == b)
                .map(|(r, _)| r)
        });
        let card_reg = biased_reg.unwrap_or(R11);
        let prev_base_was_none = biased_opt
            .filter(|_| biased_reg.is_none())
            .is_some_and(|b| self.block_cse_biased_card_r11_matches(b, None).is_some());
        let reused_r11 = biased_opt
            .filter(|_| biased_reg.is_none())
            .and_then(|biased| {
                let can_reuse = !crate::x64::jit_whole_heap_miss_young_skip_enabled()
                    || base_canon.is_some()
                    || prev_base_was_none;
                can_reuse
                    .then(|| self.block_cse_biased_card_r11_matches(biased, base_canon))
                    .flatten()
            });
        let hoisted_r11 = if let Some(biased) = biased_opt {
            biased_reg.is_none()
                && reused_r11.is_none()
                && crate::x64::jit_whole_heap_miss_young_skip_enabled()
                && self.has_later_distinct_store_for_r11(base_canon)
        } else {
            false
        };
        if hoisted_r11 {
            if let Some(biased) = biased_opt {
                self.emit_mov_reg_imm64(R11, biased);
            }
        }
        if !old_proven {
            // Null value creates no cross-generation edge (`RDX == value` on entry).
            self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
            done.push(self.emit_jcc_rel32(0x84)); // JZ -> done
        }
        // Skip young-generation receivers before card-hull arithmetic (`RAX == holder`).
        if crate::x64::jit_whole_heap_miss_young_skip_enabled() {
            self.buf.emit(&[
                0xF6,
                0x40,
                cratonvm_types::GC_FLAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                old_mask,
            ]);
            done.push(self.emit_jcc_rel32(0x84)); // JZ -> done (young receiver)
        }
        match element {
            Some(d) => self.buf.emit(&[0x4C, 0x8D, 0x54, 0xC8, d]), // LEA R10, [RAX + RCX*8 + disp8]
            None => self.buf.emit(&[0x49, 0x89, 0xC2]),             // MOV R10, RAX
        }
        self.buf.emit(&[0x49, 0xC1, 0xEA, card_shift]); // SHR R10, imm8
        let miss = if let Some(biased) = biased_opt {
            if biased_reg.is_none() && !hoisted_r11 {
                // Biased card base: the mark is inside the hull (see
                // `ir_biased_card_base`), so no hull compare and one constant.
                match reused_r11 {
                    Some(tails) => {
                        for &tail_ref in tails.as_slice() {
                            match tail_ref {
                                super::block_cse::R11TailRef::Putfield(tail_idx) => {
                                    if let Some(DeferredPutfieldTail::Helper { restore_r11, .. }) =
                                        self.deferred_putfield_tails.get_mut(tail_idx)
                                    {
                                        *restore_r11 = Some(biased);
                                    }
                                }
                                super::block_cse::R11TailRef::Aastore(tail_idx) => {
                                    if let Some(tail) = self.deferred_aastore_tails.get_mut(tail_idx) {
                                        tail.restore_r11 = Some(biased);
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        self.emit_mov_reg_imm64(R11, biased);
                    }
                }
            }
            None
        } else {
            self.emit_mov_reg_imm64(R11, (lo >> card_shift) as u64);
            self.buf.emit(&[0x4D, 0x29, 0xDA]); // SUB R10, R11
            self.buf.emit(&[0x49, 0x81, 0xFA]); // CMP R10, imm32 (cards)
            self.buf.emit(&cards.to_le_bytes());
            let miss = self.emit_jcc_rel32(0x83); // JAE miss (outside hull)
            self.emit_mov_reg_imm64(R11, map as u64);
            Some(miss)
        };
        self.emit_card_byte_cmp_or_store(card_reg, true, crate::x64::CARD_DIRTY_BYTE); // CMP byte [card_reg + R10], DIRTY
        done.push(self.emit_jcc_rel32(0x84)); // JE -> done (already dirty)
        if old_proven {
            // Deferred null check on the cold clean-card edge.
            self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
            done.push(self.emit_jcc_rel32(0x84)); // JZ -> done
        }

        // Cold clean edge.
        if summary {
            let summary_map = crate::x64::card_view_hull_summary_map(view_addr);
            self.note_rcx_written();
            self.buf.emit(&[0x4C, 0x89, 0xD1]); // MOV RCX, R10
            if old_proven {
                self.emit_mov_reg_imm64(R11, (lo >> card_shift) as u64);
                self.buf.emit(&[0x4C, 0x29, 0xD9]); // SUB RCX, R11 (card_idx)
            }
            self.buf
                .emit(&[0x48, 0xC1, 0xE9, IR_CARD_SUMMARY_SHIFT]); // SHR RCX, imm8
            self.emit_mov_reg_imm64(R11, summary_map as u64);
            self.buf.emit(&[0x4C, 0x01, 0xD9]); // ADD RCX, R11 (&summary[idx])
            self.buf
                .emit(&[0xC6, 0x01, crate::x64::CARD_DIRTY_BYTE]); // MOV byte [RCX], DIRTY
            if biased_reg.is_none() {
                let card_base = biased_opt.unwrap_or(map as u64);
                self.emit_mov_reg_imm64(R11, card_base);
            }
            self.emit_card_byte_cmp_or_store(card_reg, false, crate::x64::CARD_DIRTY_BYTE); // MOV byte [card_reg + R10], DIRTY
            self.buf
                .emit(&[0xC6, 0x01, crate::x64::CARD_DIRTY_BYTE]); // MOV byte [RCX], DIRTY
        } else {
            // card_reg + R10 is the card byte under both bases (biased or exact).
            self.emit_card_byte_cmp_or_store(card_reg, false, crate::x64::CARD_DIRTY_BYTE); // MOV byte [card_reg + R10], DIRTY
        }
        if miss.is_some() || !fallthrough_is_done {
            done.push(self.emit_jmp_rel32());
        }

        if let Some(miss) = miss {
            self.patch_rel32_to_here(miss);
            self.emit_ir_card_post_clean(element, to_helper, done);
        }
        let cse_base = if hoisted_r11 || prev_base_was_none {
            None
        } else {
            base_canon
        };
        match biased_opt {
            Some(biased)
                if biased_reg.is_none()
                    && (hoisted_r11
                        || reused_r11.is_some()
                        || !crate::x64::jit_whole_heap_miss_young_skip_enabled()
                        || base_canon.is_some()) =>
            {
                self.block_cse_set_biased_card_r11(biased, cse_base, None);
            }
            _ => self.block_cse_invalidate_r11(),
        }
        true
    }

    /// Deferred sibling of [`Self::emit_ir_whole_heap_card_mark_sib_fast`] for
    /// `old_proven` heaps when `fallthrough_is_done`: emits only the
    /// young-receiver skip and dirty-card check inline (falling through on
    /// dirty cards), deferring clean-card + summary writes to
    /// `emit_deferred_card_tails`. Declines when `!fallthrough_is_done` (such
    /// as an unproven-layout `putfield` whose legacy cell tail follows
    /// immediately, or a non-deferred helper site) so dirty cards branch to
    /// `done` via `emit_ir_whole_heap_card_mark_sib_fast` instead of falling
    /// into the cold/legacy tail.
    pub(in crate::ir_lower) fn emit_ir_whole_heap_card_mark_sib_deferred(
        &mut self,
        view_addr: usize,
        card_shift: u8,
        element: Option<u8>,
        done: &mut Vec<usize>,
        fallthrough_is_done: bool,
    ) -> bool {
        if !fallthrough_is_done
            || self.mir_mode != MirMode::Off
            || crate::x64::ir_ref_store_trace_enabled()
        {
            return false;
        }
        let Some((lo, _cards, map)) = crate::x64::card_view_hull_baked(view_addr) else {
            return false;
        };
        let summary = ir_card_view_has_summary(view_addr);
        let read_first = summary || crate::x64::jit_whole_heap_cond_card_mark_enabled();
        if !read_first || !crate::x64::jit_whole_heap_card_mark_sib_enabled() {
            return false;
        }
        let old_mask = self
            .ref_store_post_skip_mask
            .unwrap_or(cratonvm_types::GC_FLAG_OLD_GEN);
        let old_proven = crate::x64::jit_whole_heap_miss_young_skip_enabled()
            && old_mask == cratonvm_types::GC_FLAG_OLD_GEN;
        if !old_proven {
            return false;
        }
        let base_canon = self
            .cur_def
            .and_then(|cur| self.graph.nodes.get(cur as usize))
            .and_then(|gn| match gn.op {
                Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref) => gn.inputs.get(2).copied(),
                _ => None,
            })
            .map(|b| self.field_proof_canon(b));
        let biased = ir_biased_card_base(map, lo, card_shift) as u64;
        let biased_reg = self
            .biased_card_reg
            .filter(|&(_, hb)| hb == biased)
            .map(|(r, _)| r);
        let card_reg = biased_reg.unwrap_or(R11);
        let prev_base_was_none = biased_reg.is_none()
            && self.block_cse_biased_card_r11_matches(biased, None).is_some();
        let reused_r11 = if biased_reg.is_none() {
            let can_reuse =
                !crate::x64::jit_whole_heap_miss_young_skip_enabled()
                    || base_canon.is_some()
                    || prev_base_was_none;
            can_reuse
                .then(|| self.block_cse_biased_card_r11_matches(biased, base_canon))
                .flatten()
        } else {
            None
        };
        let hoist_before_young = biased_reg.is_none()
            && reused_r11.is_none()
            && self.has_later_distinct_store_for_r11(base_canon);
        if hoist_before_young {
            self.emit_mov_reg_imm64(R11, biased);
            self.block_cse_set_biased_card_r11(biased, None, None);
        }
        self.buf.emit(&[
            0xF6,
            0x40,
            cratonvm_types::GC_FLAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
            old_mask,
        ]);
        done.push(self.emit_jcc_rel32(0x84)); // JZ -> done (young receiver)
        let idx_in_rax = element.is_none() && (card_reg & 7) != 5;
        if idx_in_rax {
            self.buf.emit(&[0x48, 0xC1, 0xE8, card_shift]); // SHR RAX, imm8
        } else {
            self.note_rcx_written();
            self.rcx_twin.take();
            match element {
                Some(d) => self.buf.emit(&[0x48, 0x8D, 0x4C, 0xC8, d]), // LEA RCX, [RAX + RCX*8 + disp8]
                None => self.buf.emit(&[0x48, 0x89, 0xC1]),             // MOV RCX, RAX
            }
            self.buf.emit(&[0x48, 0xC1, 0xE9, card_shift]); // SHR RCX, imm8
        }
        if biased_reg.is_none() {
            match reused_r11 {
                Some(tails) => {
                    for &tail_ref in tails.as_slice() {
                        match tail_ref {
                            super::block_cse::R11TailRef::Putfield(tail_idx) => {
                                if let Some(DeferredPutfieldTail::Helper { restore_r11, .. }) =
                                    self.deferred_putfield_tails.get_mut(tail_idx)
                                {
                                    *restore_r11 = Some(biased);
                                }
                            }
                            super::block_cse::R11TailRef::Aastore(tail_idx) => {
                                if let Some(tail) = self.deferred_aastore_tails.get_mut(tail_idx) {
                                    tail.restore_r11 = Some(biased);
                                }
                            }
                        }
                    }
                    self.block_cse_keep_biased_card_r11();
                }
                None if !hoist_before_young => {
                    self.emit_mov_reg_imm64(R11, biased);
                    self.block_cse_set_biased_card_r11(biased, base_canon, None);
                }
                None => {}
            }
        }
        if idx_in_rax {
            // SIB [card_reg + RAX]: REX.B when card_reg >= 8, ModRM = 00 000 100 (0x04), SIB = 00 000 (card_reg & 7).
            if card_reg >= 8 {
                self.buf.emit_byte(0x41);
            }
            self.buf.emit(&[
                0x80,
                0x3C,
                card_reg & 7,
                crate::x64::CARD_DIRTY_BYTE,
            ]); // CMP byte [card_reg + RAX], DIRTY
        } else {
            self.emit_card_byte_cmp_rcx(card_reg, crate::x64::CARD_DIRTY_BYTE);
        }
        let clean = self.emit_jcc_rel32(0x85); // JNE -> deferred clean edge
        self.deferred_card_tails.push(super::DeferredCardTail {
            clean,
            done: None,
            view_addr,
            card_shift,
            old_proven,
            summary,
            lo,
            card_reg,
            idx_in_rax,
            idx_in_rcx: !idx_in_rax,
            null_check_reg: RDX,
            preserve_r8: false,
            preserve_r9: false,
            restore_gen_tlab_r10: None,
            restore_gen_cursor_r9: None,
        });
        true
    }

    /// Deferred sibling of [`Self::emit_ir_whole_heap_card_mark_sib_deferred`] that
    /// reads the holder directly from `arr_reg` and returns the deferred clean
    /// tail so callers with a resident value register can handle cold null/card
    /// cleanup without staging `array`/`value` through `RAX`/`RDX`.
    pub(in crate::ir_lower) fn emit_ir_whole_heap_card_mark_sib_check_at(
        &mut self,
        view_addr: usize,
        card_shift: u8,
        element: Option<u8>,
        done: &mut Vec<usize>,
        arr_reg: u8,
    ) -> Option<super::DeferredCardTail> {
        if self.mir_mode != MirMode::Off
            || crate::x64::ir_ref_store_trace_enabled()
            || self.schedule.blocks.is_empty()
            || self.cur_def.is_none()
            || arr_reg == R10
            || arr_reg == R11
            || arr_reg == RCX
        {
            return None;
        }
        let (lo, _cards, map) = crate::x64::card_view_hull_baked(view_addr)?;
        let summary = ir_card_view_has_summary(view_addr);
        let read_first = summary || crate::x64::jit_whole_heap_cond_card_mark_enabled();
        if !read_first || !crate::x64::jit_whole_heap_card_mark_sib_enabled() {
            return None;
        }
        let old_mask = self
            .ref_store_post_skip_mask
            .unwrap_or(cratonvm_types::GC_FLAG_OLD_GEN);
        let old_proven = crate::x64::jit_whole_heap_miss_young_skip_enabled()
            && old_mask == cratonvm_types::GC_FLAG_OLD_GEN;
        if !old_proven {
            return None;
        }
        let base_canon = self
            .cur_def
            .and_then(|d| self.graph.nodes.get(d as usize))
            .and_then(|n| match n.op {
                Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref) => n.inputs.get(2).copied(),
                _ => None,
            })
            .map(|b| self.field_proof_canon(b));
        let biased = ir_biased_card_base(map, lo, card_shift) as u64;
        let biased_reg = self
            .biased_card_reg
            .filter(|&(_, hb)| hb == biased)
            .map(|(r, _)| r);
        let card_reg = biased_reg.unwrap_or(R11);
        let prev_base_was_none = biased_reg.is_none()
            && self.block_cse_biased_card_r11_matches(biased, None).is_some();
        let reused_r11 = if biased_reg.is_none() && (base_canon.is_some() || prev_base_was_none) {
            self.block_cse_biased_card_r11_matches(biased, base_canon)
        } else {
            None
        };
        let hoisted_r11 = biased_reg.is_none()
            && reused_r11.is_none()
            && self.has_later_distinct_store_for_r11(base_canon);
        if hoisted_r11 {
            self.emit_mov_reg_imm64(R11, biased);
        }
        let off = cratonvm_types::GC_FLAGS_BYTE_OFFSET as u8; // Cast: x86-64 disp8
        if arr_reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        let rm = arr_reg & 7;
        if rm == 4 {
            self.buf.emit(&[0xF6, 0x44, 0x24, off, old_mask]);
        } else {
            self.buf.emit(&[0xF6, 0x40 | rm, off, old_mask]);
        }
        done.push(self.emit_jcc_rel32(0x84)); // JZ -> done (young receiver)
        self.note_rcx_written();
        self.rcx_twin.take();
        match element {
            Some(d) => {
                let rex = 0x48 | u8::from(arr_reg >= 8);
                self.buf.emit(&[rex, 0x8D, 0x4C, 0xC8 | rm, d]); // LEA RCX, [arr_reg + RCX*8 + disp8]
            }
            None => {
                let rex = 0x48 | if arr_reg >= 8 { 0x04 } else { 0 };
                self.buf.emit(&[rex, 0x89, 0xC1 | (rm << 3)]); // MOV RCX, arr_reg
            }
        }
        self.buf.emit(&[0x48, 0xC1, 0xE9, card_shift]); // SHR RCX, imm8
        if biased_reg.is_none() && !hoisted_r11 {
            match reused_r11 {
                Some(tails) => {
                    for &tail_ref in tails.as_slice() {
                        match tail_ref {
                            super::block_cse::R11TailRef::Putfield(tail_idx) => {
                                if let Some(DeferredPutfieldTail::Helper { restore_r11, .. }) =
                                    self.deferred_putfield_tails.get_mut(tail_idx)
                                {
                                    *restore_r11 = Some(biased);
                                }
                            }
                            super::block_cse::R11TailRef::Aastore(tail_idx) => {
                                if let Some(tail) = self.deferred_aastore_tails.get_mut(tail_idx) {
                                    tail.restore_r11 = Some(biased);
                                }
                            }
                        }
                    }
                }
                None => self.emit_mov_reg_imm64(R11, biased),
            }
        }
        self.emit_card_byte_cmp_rcx(card_reg, crate::x64::CARD_DIRTY_BYTE); // CMP byte [card_reg + RCX], DIRTY
        let clean = self.emit_jcc_rel32(0x85); // JNE -> deferred clean edge
        let cse_base = if hoisted_r11 || prev_base_was_none {
            None
        } else {
            base_canon
        };
        if biased_reg.is_none() && (hoisted_r11 || reused_r11.is_some() || base_canon.is_some()) {
            self.block_cse_set_biased_card_r11(biased, cse_base, None);
        } else {
            self.block_cse_invalidate_r11();
        }
        Some(super::DeferredCardTail {
            clean,
            done: None,
            view_addr,
            card_shift,
            old_proven,
            summary,
            lo,
            card_reg,
            idx_in_rax: false,
            idx_in_rcx: true,
            null_check_reg: RDX,
            preserve_r8: false,
            preserve_r9: false,
            restore_gen_tlab_r10: None,
            restore_gen_cursor_r9: None,
        })
    }

    /// True when pre-lowering fusion/elision owns `id` directly in its opcode arm.
    pub(in crate::ir_lower) fn reg_alloc_direct_skip(&self, id: NodeId) -> bool {
        let i = id as usize;
        self.fused_test_and.get(i).copied().unwrap_or(false)
            || self.test_and_remat.get(i).copied().unwrap_or(false)
            || self.elided_byte_mask_ands.contains_key(&id)
            || self.fused_index_and.get(i).copied().flatten().is_some()
            || self.fused_index_add.get(i).copied().flatten().is_some()
            || self.fused_i2l.get(i).copied().unwrap_or(false)
    }

    pub(in crate::ir_lower) fn collect_safepoint_trap_reach(&self) -> SafepointTrapReach {
        let mut non_skippable_bcis = std::collections::HashSet::new();
        non_skippable_bcis.insert(0);
        non_skippable_bcis.extend(self.preheader_epoch_guards.values().copied());
        for s in &self.graph.call_throw_sites {
            if let Ok(bci) = usize::try_from(s.bci) {
                non_skippable_bcis.insert(bci);
            }
        }
        let mut has_unscoped_trap = false;
        let mut traps_by_snapshot: std::collections::HashMap<usize, Vec<(usize, NodeId)>> =
            std::collections::HashMap::new();
        let mut splice_traps_by_bci: std::collections::HashMap<usize, Vec<(usize, NodeId)>> =
            std::collections::HashMap::new();
        let mut node_pos = vec![None; self.graph.nodes.len()];
        for (bi, blk) in self.schedule.blocks.iter().enumerate() {
            for (pos, &nid) in blk.nodes.iter().enumerate() {
                if let Some(slot) = node_pos.get_mut(nid as usize) {
                    *slot = Some((bi, pos));
                }
            }
            if !self.schedule.dom.is_reachable(bi) {
                continue;
            }
            if blk.successors.iter().any(|&s| s <= bi) {
                for &succ in &blk.successors {
                    if succ <= bi {
                        if let Some(hdr) = self.schedule.blocks.get(succ) {
                            if let Some(pc) = self
                                .graph
                                .nodes
                                .get(hdr.ctrl as usize)
                                .and_then(|n| n.bytecode_pc)
                            {
                                non_skippable_bcis.insert(pc);
                                non_skippable_bcis.insert(self.resume_bci(pc));
                            }
                        }
                    }
                }
            }
            if bi == 0 {
                if let Some(pc) = self
                    .graph
                    .nodes
                    .get(blk.ctrl as usize)
                    .and_then(|n| n.bytecode_pc)
                {
                    non_skippable_bcis.insert(pc);
                }
            }
            let mut record_trap = |nid: NodeId, dn: &Node| {
                if self.node_id_cannot_deopt_here(nid, dn)
                    || self.self_call_reads_no_frame_state(dn)
                {
                    return;
                }
                let Some(pc) = dn.bytecode_pc else {
                    has_unscoped_trap = true;
                    return;
                };
                if let Some(si) = self.snapshot_published_by_site(dn, pc) {
                    traps_by_snapshot.entry(si).or_default().push((bi, nid));
                } else {
                    non_skippable_bcis.insert(pc);
                }
                let has_explicit_splice_snapshot = dn.frame_snapshot.is_some_and(|fs| {
                    self.graph
                        .safepoints
                        .get(fs as usize)
                        .is_some_and(|sp| sp.is_splice_state() && sp.bci == pc)
                });
                if let Some(fs) = dn.frame_snapshot {
                    traps_by_snapshot
                        .entry(fs as usize)
                        .or_default()
                        .push((bi, nid));
                }
                if self.pc_is_in_a_spliced_body(pc) && !has_explicit_splice_snapshot {
                    splice_traps_by_bci.entry(pc).or_default().push((bi, nid));
                }
                let rbci = self.resume_bci(pc);
                if rbci != pc && !has_explicit_splice_snapshot {
                    if let Some(rsi) = self.snapshot_published_by_site(dn, rbci) {
                        traps_by_snapshot.entry(rsi).or_default().push((bi, nid));
                    } else {
                        non_skippable_bcis.insert(rbci);
                    }
                }
            };
            for &nid in &blk.nodes {
                if let Some(dn) = self.graph.nodes.get(nid as usize) {
                    record_trap(nid, dn);
                }
            }
            if let Some(tid) = blk.terminator {
                if let Some(tn) = self.graph.nodes.get(tid as usize) {
                    record_trap(tid, tn);
                }
            }
        }
        SafepointTrapReach {
            non_skippable_bcis,
            has_unscoped_trap,
            traps_by_snapshot,
            splice_traps_by_bci,
            node_pos,
        }
    }

    pub(in crate::ir_lower) fn safepoint_names_node(
        sp: &crate::ir::SafepointSnapshot,
        target: NodeId,
    ) -> bool {
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .copied()
            .chain(sp.sb_virtual_nodes())
            .any(|v| v == target)
    }

    pub(in crate::ir_lower) fn any_reachable_trap_names_other_block(
        &self,
        reach: &SafepointTrapReach,
        cur_b: usize,
        target: NodeId,
        ignore_trap: impl Fn(usize, NodeId) -> bool,
    ) -> bool {
        if reach.has_unscoped_trap {
            return true;
        }
        for (si, sp) in self.graph.safepoints.iter().enumerate() {
            if !Self::safepoint_names_node(sp, target) {
                continue;
            }
            if !sp.monitors.is_empty()
                || sp.sb_virtual_nodes().next().is_some()
                || reach.non_skippable_bcis.contains(&sp.bci)
            {
                return true;
            }
            if sp.is_splice_state()
                && reach
                    .splice_traps_by_bci
                    .get(&sp.bci)
                    .is_some_and(|list| list.iter().any(|&(bi, nid)| bi != cur_b && !ignore_trap(bi, nid)))
            {
                return true;
            }
            if reach
                .traps_by_snapshot
                .get(&si)
                .is_some_and(|list| list.iter().any(|&(bi, nid)| bi != cur_b && !ignore_trap(bi, nid)))
            {
                return true;
            }
        }
        false
    }

    pub(in crate::ir_lower) fn any_reachable_trap_names(
        &self,
        reach: &SafepointTrapReach,
        target: NodeId,
        ignore_trap: impl Fn(usize, NodeId) -> bool,
    ) -> bool {
        if reach.has_unscoped_trap {
            return true;
        }
        for (si, sp) in self.graph.safepoints.iter().enumerate() {
            if !Self::safepoint_names_node(sp, target) {
                continue;
            }
            if !sp.monitors.is_empty()
                || sp.sb_virtual_nodes().next().is_some()
                || reach.non_skippable_bcis.contains(&sp.bci)
            {
                return true;
            }
            if sp.is_splice_state()
                && reach
                    .splice_traps_by_bci
                    .get(&sp.bci)
                    .is_some_and(|list| list.iter().any(|&(bi, nid)| !ignore_trap(bi, nid)))
            {
                return true;
            }
            if reach
                .traps_by_snapshot
                .get(&si)
                .is_some_and(|list| list.iter().any(|&(bi, nid)| !ignore_trap(bi, nid)))
            {
                return true;
            }
        }
        false
    }

    pub(in crate::ir_lower) fn last_reachable_trap_pos_in_block(
        &self,
        reach: &SafepointTrapReach,
        cur_b: usize,
        target: NodeId,
        ignore_trap: impl Fn(usize, NodeId) -> bool,
        block_len: usize,
    ) -> Option<usize> {
        if reach.has_unscoped_trap {
            return Some(block_len);
        }
        let mut max_pos: Option<usize> = None;
        let mut consider = |bi: usize, nid: NodeId| {
            if bi == cur_b && !ignore_trap(bi, nid) {
                let pos = reach
                    .node_pos
                    .get(nid as usize)
                    .copied()
                    .flatten()
                    .map_or(block_len, |(_, p)| p);
                max_pos = Some(max_pos.map_or(pos, |m| m.max(pos)));
            }
        };
        for (si, sp) in self.graph.safepoints.iter().enumerate() {
            if !Self::safepoint_names_node(sp, target) {
                continue;
            }
            if !sp.monitors.is_empty()
                || sp.sb_virtual_nodes().next().is_some()
                || reach.non_skippable_bcis.contains(&sp.bci)
            {
                return Some(block_len);
            }
            if sp.is_splice_state() {
                if let Some(list) = reach.splice_traps_by_bci.get(&sp.bci) {
                    for &(bi, nid) in list {
                        consider(bi, nid);
                    }
                }
            }
            if let Some(list) = reach.traps_by_snapshot.get(&si) {
                for &(bi, nid) in list {
                    consider(bi, nid);
                }
            }
        }
        max_pos
    }

    /// Precompute single-use `Op::ArrayLoad(MemKind::Byte)` -> `Op::And(raw, 0xFF)` pairs
    /// so `ArrayLoad(Byte)` emits `MOVZX` directly and `Op::And` forwards `raw`.
    pub(in crate::ir_lower) fn prepare_unsigned_byte_array_loads(&mut self) {
        let n = self.graph.nodes.len();
        self.unsigned_byte_array_loads = vec![false; n];
        self.elided_byte_mask_ands.clear();
        let mut trap_reach: Option<SafepointTrapReach> = None;
        for (id, node) in self.graph.nodes.iter().enumerate() {
            if node.op != Op::And || node.ty != IrType::Int || node.inputs.len() != 2 {
                continue;
            }
            let id_nid = id as NodeId;
            let id_rax_carry = !self.poison_int_high_on
                && !self.ls_managed.get(id).copied().unwrap_or(false)
                && !self.carry_deferred.get(id).copied().unwrap_or(false)
                && self.assigned_gpr(id_nid).is_none()
                && (self
                    .carry_of
                    .get(id)
                    .copied()
                    .flatten()
                    .is_some_and(|(r, _)| r == RAX)
                    || self.tail_carry_of.get(id).copied().flatten().is_some());
            let id_dropped = self.home_dropped.get(id).copied().unwrap_or(false);
            let id_carried = self.carry_names_producer(id_nid)
                && !self.ls_managed.get(id).copied().unwrap_or(false)
                && self.assigned_gpr(id_nid).is_none();
            let id_dropped_ok = id_carried
                || (self.reg_alloc_on
                    && self.publish_at_def_on
                    && self.mir_mode == MirMode::Off
                    && !self.ls_managed.get(id).copied().unwrap_or(false)
                    && self
                        .assigned_gpr(id_nid)
                        .is_some_and(|r| r != RAX && r != RCX));
            if self.fused_test_and.get(id).copied().unwrap_or(false)
                || self.test_and_remat.get(id).copied().unwrap_or(false)
                || (id_dropped && !id_dropped_ok)
                || (self.carry_names_producer(id_nid) && !id_carried)
            {
                continue;
            }
            let is_ff = |nid: NodeId| {
                self.graph
                    .nodes
                    .get(nid as usize)
                    .is_some_and(|kn| kn.ty == IrType::Int && matches!(kn.op, Op::Const(0xFF)))
            };
            let raw = if is_ff(node.inputs[1]) {
                node.inputs[0]
            } else if is_ff(node.inputs[0]) {
                node.inputs[1]
            } else {
                continue;
            };
            let raw_idx = raw as usize;
            let Some(rn) = self.graph.nodes.get(raw_idx) else {
                continue;
            };
            let raw_carry_ok = self
                .carry_of
                .get(raw_idx)
                .copied()
                .flatten()
                .is_none_or(|(_, cons)| cons == id_nid)
                && self
                    .tail_carry_of
                    .get(raw_idx)
                    .copied()
                    .flatten()
                    .is_none_or(|cons| cons == id_nid);
            let raw_dropped = self.home_dropped.get(raw_idx).copied().unwrap_or(false);
            let raw_deopt_named = if !self.deopt_named_reachable.is_empty() {
                self.deopt_named_reachable
                    .get(raw_idx)
                    .copied()
                    .unwrap_or(true)
            } else {
                self.deopt_named.get(raw_idx).copied().unwrap_or(true)
            };
            let raw_carried_to_id = self
                .carry_of
                .get(raw_idx)
                .copied()
                .flatten()
                .is_some_and(|(_, cons)| cons == id_nid)
                || self.tail_carry_of.get(raw_idx).copied().flatten() == Some(id_nid);
            let raw_dropped_ok = (self.reg_alloc_on && self.assigned_gpr(raw).is_some())
                || (raw_carried_to_id && raw_carry_ok);
            let raw_named_reachable = raw_deopt_named;
            let raw_unreached = self.elide_unnamed_homes_on
                && !self.elide_reach.get(raw_idx).copied().unwrap_or(true)
                && !self.elide_held.get(raw_idx).copied().unwrap_or(true)
                && !self.elide_excluded.get(raw_idx).copied().unwrap_or(true);
            if rn.op != Op::ArrayLoad(MemKind::Byte)
                || rn.ty != IrType::Int
                || self.use_count.get(raw_idx).copied().unwrap_or(0) != 1
                || !raw_carry_ok
                || (raw_dropped && !raw_dropped_ok)
                || (self.carry_names_producer(raw) && !raw_carried_to_id)
            {
                continue;
            }
            if raw_named_reachable && !raw_unreached {
                let reach = trap_reach.get_or_insert_with(|| self.collect_safepoint_trap_reach());
                let (Some((b_raw, raw_pos)), Some((b_and, and_pos))) = (
                    reach.node_pos.get(raw_idx).copied().flatten(),
                    reach.node_pos.get(id).copied().flatten(),
                ) else {
                    continue;
                };
                if b_raw != b_and || raw_pos >= and_pos {
                    continue;
                }
                let raw_no_deopt = self.node_id_cannot_deopt_here(raw, rn)
                    || (self.check_elision.null_elided(raw)
                        && self.check_elision.bounds_elided(raw));
                let between_no_deopt = self.schedule.blocks[b_raw].nodes[raw_pos + 1..and_pos]
                    .iter()
                    .all(|&mid| {
                        self.graph
                            .nodes
                            .get(mid as usize)
                            .is_some_and(|mnode| self.node_id_cannot_deopt_here(mid, mnode))
                    });
                if !raw_no_deopt
                    || !between_no_deopt
                    || self.any_reachable_trap_names(reach, raw, |_, _| false)
                {
                    continue;
                }
            }
            self.unsigned_byte_array_loads[raw_idx] = true;
            self.elided_byte_mask_ands.insert(id_nid, raw);
        }
    }

    /// Fuse adjacent `Guard(idx >= 0)` + `Guard(idx < len)` (same bci, `len >= 0`)
    /// into one unsigned `cmp idx, len; jae` guard, and mark `ArrayLoad` /
    /// `ArrayStore` bounds checks covered by dominating `(idx >= 0, idx < len)`.
    pub(in crate::ir_lower) fn prepare_guard_bounds_fusions(&mut self) {
        self.guard_unsigned_lt.clear();
        self.guard_bounds_elided.clear();
        self.guard_proven_array_bounds.clear();
        let len_is_nonneg = |len: NodeId| -> bool {
            let Some(ln) = self.graph.nodes.get(len as usize) else {
                return false;
            };
            matches!(ln.op, Op::ArrayLength)
                || matches!(ln.op, Op::Const(v) if (v as i32) >= 0)
        };
        let as_ge0_idx = |cid: NodeId| -> Option<NodeId> {
            let cn = self.graph.nodes.get(cid as usize)?;
            if cn.inputs.len() != 2 || cn.ty != IrType::Int {
                return None;
            }
            match cn.op {
                Op::Cmp(CmpOp::Ge) => {
                    let rhs = self.graph.nodes.get(cn.inputs[1] as usize)?;
                    matches!(rhs.op, Op::Const(0) if rhs.ty == IrType::Int)
                        .then_some(cn.inputs[0])
                }
                Op::Cmp(CmpOp::Le) => {
                    let lhs = self.graph.nodes.get(cn.inputs[0] as usize)?;
                    matches!(lhs.op, Op::Const(0) if lhs.ty == IrType::Int)
                        .then_some(cn.inputs[1])
                }
                _ => None,
            }
        };
        let as_lt_pair = |cid: NodeId| -> Option<(NodeId, NodeId)> {
            let cn = self.graph.nodes.get(cid as usize)?;
            if cn.inputs.len() != 2 || cn.ty != IrType::Int {
                return None;
            }
            match cn.op {
                Op::Cmp(CmpOp::Lt) => Some((cn.inputs[0], cn.inputs[1])),
                Op::Cmp(CmpOp::Gt) => Some((cn.inputs[1], cn.inputs[0])),
                _ => None,
            }
        };
        let phi_masked_lt = |idx: NodeId, limit: i64| -> bool {
            self.graph.nodes.get(idx as usize).is_some_and(|xn| {
                xn.op == Op::Phi
                    && xn.inputs.len() >= 2
                    && xn.inputs[1..].iter().any(|&inp| inp != idx)
                    && xn.inputs[1..].iter().all(|&inp| {
                        if inp == idx {
                            return true;
                        }
                        self.graph.nodes.get(inp as usize).is_some_and(|in_n| match in_n.op {
                            Op::Const(c) => (0..limit).contains(&c),
                            Op::And if in_n.inputs.len() >= 2 => in_n.inputs[..2].iter().any(|&k| {
                                self.graph.nodes.get(k as usize).is_some_and(|kn| {
                                    matches!(kn.op, Op::Const(m) if (0..limit).contains(&m))
                                })
                            }),
                            _ => false,
                        })
                    })
            })
        };
        // Track dominating `(idx >= 0)` and `(idx, array_base)` across blocks.
        let mut block_nonneg: Vec<HashMap<NodeId, (NodeId, usize, usize)>> =
            vec![HashMap::new(); self.schedule.blocks.len()];
        let mut block_lt_arr: Vec<HashMap<(NodeId, NodeId), (NodeId, usize)>> =
            vec![HashMap::new(); self.schedule.blocks.len()];
        for (b_idx, block) in self.schedule.blocks.iter().enumerate() {
            for (pos, &nid) in block.nodes.iter().enumerate() {
                let node = &self.graph.nodes[nid as usize];
                if let Op::Guard { bci } = node.op {
                    if self.check_elision.guard_elided(nid)
                        || self.implicit_throw_plans.contains_key(&nid)
                    {
                        continue;
                    }
                    let Some(cond) = node.input_opt(1) else {
                        continue;
                    };
                    if let Some(idx) = as_ge0_idx(cond) {
                        block_nonneg[b_idx].insert(idx, (nid, bci, pos));
                        if phi_masked_lt(idx, i64::from(i32::MAX) + 1) {
                            self.guard_bounds_elided.insert(nid);
                        }
                    } else if let Some((idx, len)) = as_lt_pair(cond) {
                        if let Some(base) = self
                            .graph
                            .nodes
                            .get(len as usize)
                            .and_then(|ln| (ln.op == Op::ArrayLength).then(|| ln.input_opt(2)).flatten())
                        {
                            block_lt_arr[b_idx].insert((idx, base), (nid, pos));
                        }
                        let const_limit = self.graph.nodes.get(len as usize).and_then(|ln| match ln.op {
                            Op::Const(v) if (1..=i64::from(i32::MAX)).contains(&v) => Some(v),
                            Op::ArrayLength => ln
                                .inputs
                                .get(2)
                                .and_then(|&arr| self.graph.nodes.get(arr as usize))
                                .filter(|an| matches!(an.op, Op::NewArray { .. }))
                                .and_then(|an| an.inputs.get(2))
                                .and_then(|&aln| self.graph.nodes.get(aln as usize))
                                .and_then(|aln| match aln.op {
                                    Op::Const(v) if (1..=i64::from(i32::MAX)).contains(&v) => Some(v),
                                    _ => None,
                                }),
                            _ => None,
                        });
                        if const_limit.is_some_and(|limit| phi_masked_lt(idx, limit)) {
                            self.guard_bounds_elided.insert(nid);
                            continue;
                        }
                        if len_is_nonneg(len) {
                            if let Some(&(g_ge, ge_bci, ge_pos)) = block_nonneg[b_idx].get(&idx) {
                                let clean_gap = (ge_pos + 1..pos).all(|p| {
                                    let mid = block.nodes[p];
                                    let mn = &self.graph.nodes[mid as usize];
                                    mid != idx
                                        && mid != len
                                        && !self.implicit_throw_plans.contains_key(&mid)
                                        && (crate::ir_lower::op_cannot_deopt(&mn.op)
                                            || matches!(mn.op, Op::Cmp(_)))
                                        && !matches!(
                                            mn.op,
                                            Op::Store(_) | Op::ArrayStore(_) | Op::Call { .. }
                                        )
                                });
                                if ge_bci == bci
                                    && clean_gap
                                    && self.use_count[cond as usize] == 1
                                    && !self.deopt_named[cond as usize]
                                {
                                    if let Some(ge_cond) = self.graph.nodes[g_ge as usize].input_opt(1) {
                                        if self.use_count[ge_cond as usize] == 1
                                            && !self.deopt_named[ge_cond as usize]
                                        {
                                            self.guard_bounds_elided.insert(g_ge);
                                            self.guard_unsigned_lt.insert(nid, (idx, len));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for (b_idx, block) in self.schedule.blocks.iter().enumerate() {
            for (arr_pos, &nid) in block.nodes.iter().enumerate() {
                let node = &self.graph.nodes[nid as usize];
                if !matches!(node.op, Op::ArrayLoad(_) | Op::ArrayStore(_))
                    || node.inputs.len() < 4
                {
                    continue;
                }
                let (base, idx) = (node.inputs[2], node.inputs[3]);
                let nonneg_ok = self.index_known_nonneg_i32_masked(idx)
                    || (0..self.schedule.blocks.len()).any(|pb| {
                        self.schedule.dom.dominates(pb, b_idx)
                            && block_nonneg[pb]
                                .get(&idx)
                                .is_some_and(|&(_, _, gpos)| pb != b_idx || gpos < arr_pos)
                    });
                let lt_ok = (0..self.schedule.blocks.len()).any(|pb| {
                    self.schedule.dom.dominates(pb, b_idx)
                        && block_lt_arr[pb]
                            .get(&(idx, base))
                            .is_some_and(|&(_, gpos)| pb != b_idx || gpos < arr_pos)
                });
                let phi_masked_ok = !self.implicit_throw_plans.contains_key(&nid)
                    && self
                        .graph
                        .nodes
                        .get(base as usize)
                        .is_some_and(|bn| match bn.op {
                            Op::NewArray { .. } => bn
                                .inputs
                                .get(2)
                                .and_then(|&ln| self.graph.nodes.get(ln as usize))
                                .and_then(|ln| match ln.op {
                                    Op::Const(v) if (1..=i64::from(i32::MAX)).contains(&v) => {
                                        Some(v)
                                    }
                                    _ => None,
                                })
                                .is_some_and(|len| phi_masked_lt(idx, len)),
                            _ => false,
                        });
                if (nonneg_ok && lt_ok) || phi_masked_ok {
                    self.guard_proven_array_bounds.insert(nid);
                }
            }
        }
    }

    pub(in crate::ir_lower) fn try_lower_fused_unsigned_guard(
        &mut self,
        id: NodeId,
        node: &Node,
        bci: usize,
    ) -> bool {
        if self.guard_bounds_elided.contains(&id)
            && !self.implicit_throw_plans.contains_key(&id)
        {
            return true;
        }
        if crate::ir_lower::guard_const_true_cannot_trap(self.graph, node)
            && !self.implicit_throw_plans.contains_key(&id)
        {
            return true;
        }
        let Some(&(idx, len)) = self.guard_unsigned_lt.get(&id) else {
            return false;
        };
        if let (Some(ir), Some(lr)) = (self.resident_gpr(idx), self.resident_gpr(len)) {
            self.emit_cmp_reg_reg(ir, lr, false);
        } else {
            self.gp_load_value(RAX, idx);
            if !self.emit_cmp_rax_with(len, false) {
                self.gp_load_value(RCX, len);
                self.emit_cmp_reg_reg(RAX, RCX, false);
            }
        }
        self.emit_deopt_unless(0x82, bci, DeoptReason::BoundsCheck);
        true
    }

    /// Lower an `Op::And(ArrayLoad(Byte), 0xFF)` whose mask was folded into
    /// `MOVZX` at `raw`, forwarding `raw` into `id`'s destination GPR or home.
    pub(in crate::ir_lower) fn emit_elided_byte_mask_and(
        &mut self,
        id: NodeId,
        raw: NodeId,
        ty: IrType,
    ) {
        let slot = self.alloc_slot(id);
        let raw_carried_reg = self
            .live_carry
            .filter(|&(p, c, _, _)| p == raw && c == id)
            .map(|(_, _, r, _)| r)
            .or_else(|| {
                self.deferred_rcx
                    .filter(|&(p, c, _)| p == raw && c == id)
                    .map(|_| RCX)
            });
        let raw_tail_carried = self
            .tail_carry
            .is_some_and(|(p, c, _)| p == raw && c == id);
        if !self.carry_names(id) {
            if let Some(dst) = self.integer_result_gpr(ty, slot) {
                if raw_tail_carried {
                    self.gp_load_value(RAX, raw);
                    if dst != RAX {
                        self.emit_mov_reg_reg64(dst, RAX);
                    }
                } else if let Some(reg) = raw_carried_reg {
                    self.gp_load_value(reg, raw);
                    if reg != dst {
                        self.emit_mov_reg_reg64(dst, reg);
                    }
                } else if self.carry_names(raw) || self.resident_gpr(raw) != Some(dst) {
                    self.gp_load_value(dst, raw);
                }
                self.publish_integer_result(dst, slot);
                return;
            }
        }
        if let Some(reg) = raw_carried_reg {
            self.gp_load_value(reg, raw);
            if reg != RAX {
                self.emit_mov_reg_reg64(RAX, reg);
            }
        } else {
            self.gp_load_value(RAX, raw);
        }
        self.store_rax(slot);
    }

    pub(in crate::ir_lower) fn emit_card_byte_cmp_or_store(&mut self, base: u8, cmp_zero: bool, imm: u8) {
        let rex = 0x40 | 0x02 | u8::from(base >= 8); // REX.X (R10 index), REX.B (base)
        let mod_bp = (base & 7) == 5; // R13 / RBP require disp8=0 in SIB
        let modrm = if cmp_zero {
            if mod_bp { 0x7C } else { 0x3C } // /7
        } else if mod_bp {
            0x44 // /0 disp8
        } else {
            0x04 // /0
        };
        let sib = 0x10 | (base & 7); // scale=1, index=R10, base
        if cmp_zero {
            self.buf.emit(&[rex, 0x80, modrm, sib]);
        } else {
            self.buf.emit(&[rex, 0xC6, modrm, sib]);
        }
        if mod_bp {
            self.buf.emit_byte(0x00);
        }
        self.buf.emit_byte(imm);
    }

    pub(in crate::ir_lower) fn plan_biased_card_reg(&mut self) {
        self.biased_card_reg = None;
        if self.mir_mode != MirMode::Off || self.saved_gpr_bytes <= 0 {
            return;
        }
        let Some((view_addr, _precise, _dirty, card_shift)) = self.ir_inline_card_view() else {
            return;
        };
        let old_mask = self
            .ref_store_post_skip_mask
            .unwrap_or(cratonvm_types::GC_FLAG_OLD_GEN);
        if !crate::x64::card_view_whole_heap_form(view_addr)
            || !crate::x64::jit_whole_heap_miss_young_skip_enabled()
            || !crate::x64::jit_whole_heap_cond_card_mark_enabled()
            || !crate::x64::jit_whole_heap_card_mark_sib_enabled()
            || old_mask != cratonvm_types::GC_FLAG_OLD_GEN
        {
            return;
        }
        let Some((lo, _cards, map)) = crate::x64::card_view_hull_baked(view_addr) else {
            return;
        };
        let dom = &self.schedule.dom;
        let back_loops: Vec<(usize, usize)> = self
            .schedule
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(latch, b)| {
                b.successors
                    .iter()
                    .copied()
                    .filter(move |&hdr| hdr <= latch && dom.dominates(hdr, latch))
                    .map(move |hdr| (hdr, latch))
            })
            .collect();
        let mut ref_stores = 0usize;
        let mut in_loop_ref_store = false;
        for (bi, blk) in self.schedule.blocks.iter().enumerate() {
            if !self.schedule.dom.is_reachable(bi) {
                continue;
            }
            let in_loop = back_loops
                .iter()
                .any(|&(hdr, latch)| bi >= hdr && bi <= latch && self.schedule.dom.dominates(hdr, bi));
            for &nid in &blk.nodes {
                if self.graph.nodes.get(nid as usize).is_some_and(|n| {
                    matches!(n.op, Op::Store(MemKind::Ref) | Op::ArrayStore(MemKind::Ref))
                }) {
                    ref_stores += 1;
                    if in_loop {
                        in_loop_ref_store = true;
                    }
                }
            }
        }
        if !in_loop_ref_store && ref_stores < 2 {
            return;
        }
        let reg = ir_gp_file()
            .iter()
            .copied()
            .find(|&r| {
                r != DEOPT_ARG0
                    && (r & 7) != 5
                    && !self.ls_saved_gp.get(r as usize).copied().unwrap_or(true)
            })
            .or_else(|| {
                ir_gp_file()
                    .iter()
                    .copied()
                    .find(|&r| {
                        r != DEOPT_ARG0
                            && !self.ls_saved_gp.get(r as usize).copied().unwrap_or(true)
                    })
            });
        let Some(reg) = reg else {
            return;
        };
        if let Some(cell) = self.ls_saved_gp.get_mut(reg as usize) {
            *cell = true;
        }
        self.biased_card_reg = Some((reg, ir_biased_card_base(map, lo, card_shift) as u64));
    }

    /// True when `id` (`IrType::Int`) is guaranteed to already have bits
    /// 31..63 == 0 in its home/GPR when int high poisoning is off.
    pub(in crate::ir_lower) fn index_known_nonneg_i32_masked(&self, id: NodeId) -> bool {
        if self.poison_int_high_on {
            return false;
        }
        if self
            .fused_index_and
            .get(id as usize)
            .copied()
            .flatten()
            .is_some()
        {
            return true;
        }
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        if node.ty != IrType::Int {
            return false;
        }
        if self.elided_byte_mask_ands.contains_key(&id) {
            return true;
        }
        let is_nonneg_const = |nid: NodeId| {
            self.graph
                .nodes
                .get(nid as usize)
                .is_some_and(|kn| matches!(kn.op, Op::Const(v) if (0..=i64::from(i32::MAX)).contains(&v)))
        };
        match node.op {
            Op::Const(v) => (0..=i64::from(i32::MAX)).contains(&v),
            Op::ArrayLength | Op::StrCharDecode | Op::ArrayLoad(MemKind::Char) => true,
            Op::And if node.inputs.len() == 2 => {
                is_nonneg_const(node.inputs[0]) || is_nonneg_const(node.inputs[1])
            }
            Op::UShr if node.inputs.len() == 2 => self
                .graph
                .nodes
                .get(node.inputs[1] as usize)
                .is_some_and(|kn| matches!(kn.op, Op::Const(s) if (1..=31).contains(&(s & 31)))),
            _ => false,
        }
    }

    pub(in crate::ir_lower) fn int_already_zero_extends_64(&self, id: NodeId) -> bool {
        if self.poison_int_high_on {
            return false;
        }
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        if node.ty != IrType::Int {
            return false;
        }
        if self.index_known_nonneg_i32_masked(id)
            || self.elided_byte_mask_ands.contains_key(&id)
            || self
                .unsigned_byte_array_loads
                .get(id as usize)
                .copied()
                .unwrap_or(false)
        {
            return true;
        }
        match node.op {
            Op::Const(v) => (0..=i64::from(i32::MAX)).contains(&v),
            Op::ArrayLength
            | Op::L2I
            | Op::And
            | Op::Or
            | Op::Xor
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Shl
            | Op::UShr => true,
            _ => false,
        }
    }

    /// RCX = a reference `aastore`'s index, zero-extended for `[array + RCX*8
    /// + HEADER]`. [`Self::gp_load_index_rcx`]'s 32-bit `MOV ECX, ...` already
    /// zero-extends (it marks `index_zx_at`), so the `MOV ECX, ECX` the gated
    /// and G1 stores used to append to a 64-bit load is emitted only for a
    /// carried index whose high half is unknown and is not already zero-extended.
    pub(in crate::ir_lower) fn emit_ref_aastore_index_rcx(&mut self, index: NodeId) {
        self.gp_load_index_rcx(index);
        if self.index_zx_at != Some(self.buf.pos()) && !self.int_already_zero_extends_64(index) {
            self.buf.emit(&[0x89, 0xC9]); // MOV ECX, ECX
        }
    }

    /// Fallback `jit_aastore` helper path for `Op::ArrayStore(MemKind::Ref)`,
    /// keeping `part_13.rs` under its file-size ratchet.
    pub(in crate::ir_lower) fn emit_ref_array_store_helper_fallback(
        &mut self,
        node_id: NodeId,
        array: NodeId,
        index: NodeId,
        value: NodeId,
        inline_done: Vec<usize>,
        mut map: Option<SafepointMapToken>,
        map_on_helper_path: bool,
    ) -> bool {
        let mut lazy_new_spills: Vec<(u8, i32)> = Vec::new();
        if map_on_helper_path {
            if let Some(lazy_vals) = self.lazy_new_ref_sites.get(&node_id).cloned() {
                for v in lazy_vals {
                    if let (Some(reg), Ok(off)) =
                        (self.resident_gpr(v), self.planned_slot_off(v))
                    {
                        self.store_abi_reg(reg, off);
                        lazy_new_spills.push((reg, off));
                    }
                }
            }
            map = self.emit_safepoint_map_if_enabled();
        }
        let (ref_reloads, all_refs_covered) =
            self.collect_new_ref_reloads(None, map.as_ref());
        self.emit_aastore_helper_call(array, index, value, &mut map);
        if map_on_helper_path {
            if map.is_some() {
                self.emit_shadow_reload();
                self.emit_typecheck_ref_reloads(NodeId::MAX);
            }
            self.emit_cold_gpr_reloads(&ref_reloads);
            for &(_, off) in &lazy_new_spills {
                self.emit_zero_frame_slot(off);
            }
            self.node_lowering_no_gc = true;
            for done in inline_done {
                self.patch_rel32_to_here(done);
            }
            self.bind_deferred_card_tails_to_here();
        } else {
            for done in inline_done {
                self.patch_rel32_to_here(done);
            }
            self.bind_deferred_card_tails_to_here();
            if map.is_some() {
                self.emit_shadow_reload();
            }
            self.emit_cold_gpr_reloads(&ref_reloads);
        }
        // `emit_shadow_reload` invalidated `gp_reg_live`, yet the fast path never
        // ran a collection and the helper path just reloaded `ref_reloads`.
        if map.is_some() && self.ref_residency_on {
            for &(reg, _) in &ref_reloads {
                if IR_LOWER_LS_GPRS.contains(&reg) {
                    if let Some(owner) = self.gp_reg_owner.get(reg as usize).copied().flatten() {
                        if let Some(cell) = self.gp_reg_live.get_mut(owner as usize) {
                            *cell = true;
                        }
                    }
                }
            }
        }
        self.block_cse_invalidate_r11();
        note_ir_aastore_lowered();
        all_refs_covered
    }

    /// Reload any live callee-saved `Ref` register from its frame home on a
    /// cold helper fallback path so the hot inline join preserves residency.
    pub(in crate::ir_lower) fn reload_resident_ls_refs(&mut self) {
        if !self.ref_residency_on {
            return;
        }
        let mut pairs: Vec<(u8, i32)> = Vec::new();
        for &reg in IR_LOWER_LS_GPRS {
            let Some(id) = self.gp_reg_owner.get(reg as usize).copied().flatten() else {
                continue;
            };
            if self.graph.nodes.get(id as usize).is_some_and(|n| n.ty == IrType::Ref)
                && !self.home_dropped.get(id as usize).copied().unwrap_or(false)
            {
                pairs.push((reg, self.slot_of(id)));
            }
        }
        for (reg, slot) in pairs {
            self.load_reg_from_frame(reg, slot);
        }
    }

    /// Lean `Op::CheckCast` fast path for a loaded `final` non-array class:
    /// True when `value` is proven non-null AND was checked exact against
    /// `class_id` by an earlier `Op::CheckCast` in this block.
    pub(in crate::ir_lower) fn checkcast_exact_proven(&self, value: NodeId, class_id: u32) -> bool {
        let non_null = self.receiver_already_non_null(value)
            || self.block_guard_proves_non_null(value)
            || self
                .field_proof_block()
                .is_some_and(|b| self.dominating_instanceof_proves_non_null(value, b));
        if !non_null {
            return false;
        }
        let canon = self.field_proof_canon(value);
        self.checkcast_null_or_exact_proven
            .contains(&(value, class_id))
            || (canon != value
                && self
                    .checkcast_null_or_exact_proven
                    .contains(&(canon, class_id)))
    }

    /// Inline exact-class fast check for `Op::CheckCast` onto a `final` non-array class:
    /// null passes (`JZ hit`), arrays fall through to helper (`TEST KIND_TAGS`),
    /// and an exact class-word match joins `hit`, skipping displays and rows.
    /// Also records `(id, cid)` and `(obj, cid)` in `checkcast_null_or_exact_proven`
    /// so a dominated `Op::Unbox` in the same block skips its class-word compare.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn try_emit_exact_final_checkcast(
        &mut self,
        id: NodeId,
        obj: NodeId,
        slot: i32,
        name_ptr: usize,
        name_len: usize,
        cid: u32,
        _cast_proxy_cell: Option<usize>,
        result_forwarded: bool,
        hit_to_join: bool,
        hit_patch: &mut Option<usize>,
        to_join: &mut Vec<usize>,
    ) -> bool {
        if name_ptr == 0 || name_len == 0 {
            return false;
        }
        // SAFETY: `Op::CheckCast` names are interned `&'static str`s leaked for process lifetime.
        let first = unsafe { *(name_ptr as *const u8) };
        if first == b'['
            || (!crate::typecheck_target_is_final_class(name_ptr as *const u8)
                && !self.cha_leaf_classes.contains(&cid))
        {
            return false;
        }
        crate::CHECKCAST_INLINE_SITES_IR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.gp_load_value(RAX, obj);
        let non_null = self.check_elision.null_elided(id)
            || self.receiver_already_non_null(obj)
            || self.block_guard_proves_non_null(obj);
        let null_hit = if !non_null {
            self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
            Some(self.emit_jcc_rel32(0x84)) // JZ -> hit
        } else {
            None
        };
        self.buf.emit(&[
            0xF6,
            0x40,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
            cratonvm_types::KIND_TAG_BYTE_MASK,
        ]);
        let kind_slow = self.emit_jcc_rel32(0x85); // JNE -> helper
        self.buf.emit(&[0x81, 0x78, 0x00]); // CMP DWORD [RAX+0], cid
        self.buf.emit(&cid.to_le_bytes());
        let miss_slow = self.emit_jcc_rel32(0x85); // JNE -> helper
        let hit_at = self.buf.pos();
        if !result_forwarded {
            self.store_rax(slot);
        }
        *hit_patch = Some(self.emit_jmp_rel32());
        if let Some(nh) = null_hit {
            if hit_to_join {
                to_join.push(nh);
            } else {
                self.patch_rel32_to_target(nh, hit_at);
            }
        }
        self.patch_rel32_to_here(kind_slow);
        self.patch_rel32_to_here(miss_slow);
        if !self.checkcast_null_or_exact_proven.contains(&(id, cid)) {
            self.checkcast_null_or_exact_proven.push((id, cid));
        }
        if !self.checkcast_null_or_exact_proven.contains(&(obj, cid)) {
            self.checkcast_null_or_exact_proven.push((obj, cid));
        }
        if non_null {
            self.note_receiver_non_null(id);
            self.note_receiver_non_null(obj);
            if crate::ir::ir_unbox_guard_cse_enabled() {
                if !self.unbox_class_proven.contains(&(id, cid)) {
                    self.unbox_class_proven.push((id, cid));
                }
                if !self.unbox_class_proven.contains(&(obj, cid)) {
                    self.unbox_class_proven.push((obj, cid));
                }
            }
            self.note_checkcast_compact_proven(id, obj, cid);
        }
        true
    }

    pub(in crate::ir_lower) fn plan_preheader_layout_epoch_guards(&mut self) {
        self.preheader_epoch_guards.clear();
        self.preheader_tail_epoch_guards.clear();
        if !self.layout_guard_deopt_on
            || !self.proven_scope_on
            || !self.proven_preheader_on
            || !self.call_throw_entry_blocks.is_empty()
            || (!self.graph.catch_arm_sites.is_empty() && !self.proven_catch_arms_on)
            || self.graph.method_self_lock.is_some()
            || cratonvm_types::layout_replace_epoch_guard().0.is_null()
        {
            return;
        }
        let nb = self.schedule.blocks.len();
        if nb <= 1 {
            return;
        }
        // Identify blocks belonging to a CFG cycle (each block that can reach itself in >= 1 step).
        let mut in_cycle = vec![false; nb];
        let mut cycle_field_blocks: Vec<usize> = Vec::new();
        for cb in 0..nb {
            if !self.schedule.dom.is_reachable(cb) {
                continue;
            }
            let mut seen = vec![false; nb];
            let mut stack: Vec<usize> = self.schedule.blocks[cb].successors.clone();
            while let Some(b) = stack.pop() {
                if b == cb {
                    in_cycle[cb] = true;
                    break;
                }
                if b < nb && !seen[b] {
                    seen[b] = true;
                    stack.extend(self.schedule.blocks[b].successors.iter().copied());
                }
            }
            if in_cycle[cb] {
                let blk = &self.schedule.blocks[cb];
                let has_field_or_call = blk.nodes.iter().chain(blk.terminator.iter()).any(|&nid| {
                    matches!(
                        self.graph.nodes[nid as usize].op,
                        Op::Load(_)
                            | Op::Store(_)
                            | Op::Unbox { .. }
                            | Op::ExactClassIs { .. }
                            | Op::CheckCast { .. }
                            | Op::InstanceOf { .. }
                            | Op::Call { .. }
                            | Op::New { .. }
                    )
                });
                if has_field_or_call && !self.epoch_proof_holds(cb) {
                    cycle_field_blocks.push(cb);
                }
            }
        }
        if cycle_field_blocks.is_empty() {
            return;
        }
        for pre_b in 0..nb {
            if in_cycle[pre_b]
                || !self.schedule.dom.is_reachable(pre_b)
                || self.epoch_proof_holds(pre_b)
            {
                continue;
            }
            if self
                .preheader_epoch_guards
                .keys()
                .chain(self.preheader_tail_epoch_guards.keys())
                .any(|&g| self.schedule.dom.dominates(g, pre_b))
            {
                continue;
            }
            let reaches_loop_fields = cycle_field_blocks.iter().any(|&cb| {
                self.schedule.dom.dominates(pre_b, cb) && self.epoch_proof_reaches_query(pre_b, cb)
            });
            if !reaches_loop_fields {
                continue;
            }
            if let Some(pre_bci) = self.find_preheader_guard_bci(pre_b, &in_cycle) {
                self.preheader_epoch_guards.insert(pre_b, pre_bci);
            } else if self.preheader_block_read_only(pre_b) {
                let blk = &self.schedule.blocks[pre_b];
                let tail_bci = blk
                    .terminator
                    .iter()
                    .chain(blk.nodes.iter().rev())
                    .find_map(|&nid| {
                        let bci = self.graph.nodes.get(nid as usize)?.bytecode_pc?;
                        (!self.pc_is_in_a_spliced_body(bci)
                            && !self.keep_set_chain_only_pcs.contains(&bci)
                            && self.preheader_safepoint_ready(pre_b, bci, nid, true))
                        .then_some(bci)
                    });
                if let Some(tail_bci) = tail_bci {
                    self.preheader_tail_epoch_guards.insert(pre_b, tail_bci);
                } else if let Some(end_bci) = self.end_preheader_layout_epoch_bci(pre_b) {
                    self.preheader_epoch_guards.insert(pre_b, end_bci);
                }
            } else if let Some(end_bci) = self.end_preheader_layout_epoch_bci(pre_b) {
                // Safepoint names values computed inside `pre_b`: guard at the block end
                // (`emit_preheader_end_layout_epoch_guard`), not at its top.
                self.preheader_epoch_guards.insert(pre_b, end_bci);
            }
        }
    }

    pub(in crate::ir_lower) fn end_preheader_layout_epoch_bci(&self, pre_b: usize) -> Option<usize> {
        let blk = self.schedule.blocks.get(pre_b)?;
        let chain: Vec<NodeId> = blk
            .nodes
            .iter()
            .copied()
            .chain(blk.terminator.iter().copied())
            .collect();
        for (pos, &nid) in chain.iter().enumerate().rev() {
            let Some(node) = self.graph.nodes.get(nid as usize) else {
                continue;
            };
            let Some(bci) = node.bytecode_pc else {
                continue;
            };
            if self.pc_is_in_a_spliced_body(bci) || self.keep_set_chain_only_pcs.contains(&bci) {
                continue;
            }
            let has_later_effect = chain[pos..].iter().any(|&later_id| {
                self.graph.nodes.get(later_id as usize).is_some_and(|ln| {
                    matches!(ln.op, Op::Store(_) | Op::ArrayStore(_) | Op::Call { .. })
                })
            });
            if has_later_effect {
                continue;
            }
            if self.preheader_flat_safepoint_ready(pre_b, bci, true) {
                return Some(bci);
            }
        }
        None
    }

    pub(in crate::ir_lower) fn preheader_flat_safepoint_ready(
        &self,
        pre_b: usize,
        bci: usize,
        allow_same_block: bool,
    ) -> bool {
        let Some(&si) = self.safepoint_first_by_bci.get(&bci) else {
            return false;
        };
        let Some(sp) = self.graph.safepoints.get(si) else {
            return false;
        };
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| {
                if v == NO_NODE {
                    return true;
                }
                let Some(node) = self.graph.nodes.get(v as usize) else {
                    return false;
                };
                let site_named = self.site_named.get(v as usize).copied().unwrap_or(false);
                if !self.frame_value_located(v)
                    || (site_named && self.assigned_gpr(v).is_none())
                    || self.test_and_remat.get(v as usize).copied().unwrap_or(false)
                {
                    return false;
                }
                if matches!(
                    node.op,
                    Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Dead
                ) {
                    return true;
                }
                let Some(&b_v) = self.schedule.node_to_block.get(v as usize) else {
                    return false;
                };
                if b_v >= self.schedule.blocks.len() || !self.schedule.dom.is_reachable(b_v) {
                    return false;
                }
                if matches!(node.op, Op::Phi) {
                    self.schedule.dom.dominates(b_v, pre_b)
                } else {
                    (allow_same_block || b_v != pre_b)
                        && self.schedule.dom.dominates(b_v, pre_b)
                }
            })
    }

    pub(in crate::ir_lower) fn find_preheader_guard_bci(&self, pre_b: usize, in_cycle: &[bool]) -> Option<usize> {
        let bci_ok = |bci: usize, nid: NodeId| {
            !self.pc_is_in_a_spliced_body(bci)
                && !self.keep_set_chain_only_pcs.contains(&bci)
                && self.preheader_safepoint_ready(pre_b, bci, nid, false)
        };
        let mut cur = pre_b;
        for hop in 0..5 {
            let blk = &self.schedule.blocks[cur];
            let found = if hop == 0 {
                blk.nodes
                    .iter()
                    .chain(blk.terminator.iter())
                    .enumerate()
                    .find_map(|(idx, &nid)| {
                        let bci = self.graph.nodes.get(nid as usize)?.bytecode_pc?;
                        let earlier_safe = blk.nodes[..idx.min(blk.nodes.len())].iter().all(|&e| {
                            self.graph
                                .nodes
                                .get(e as usize)
                                .is_some_and(|n| op_cannot_deopt(&n.op))
                        });
                        (earlier_safe && bci_ok(bci, nid)).then_some(bci)
                    })
            } else {
                blk.nodes
                    .iter()
                    .chain(blk.terminator.iter())
                    .find_map(|&nid| {
                        let bci = self.graph.nodes.get(nid as usize)?.bytecode_pc?;
                        bci_ok(bci, nid).then_some(bci)
                    })
            };
            if let Some(bci) = found {
                return Some(bci);
            }
            if blk.predecessors.len() != 1 {
                break;
            }
            let pred = blk.predecessors[0];
            if pred >= in_cycle.len() || in_cycle[pred] {
                break;
            }
            // Only walk across a predecessor block whose body performs no side effects
            // after `hop == 0` entry (a pure range-check / preheader chain).
            let pred_blk = &self.schedule.blocks[pred];
            let has_side_effect = hop > 0
                && pred_blk.nodes.iter().any(|&nid| {
                    self.graph.nodes.get(nid as usize).is_some_and(|n| {
                        n.op != Op::Dead
                            && !op_cannot_deopt(&n.op)
                            && !guard_const_true_cannot_trap(self.graph, n)
                    })
                });
            if has_side_effect {
                break;
            }
            cur = pred;
        }
        bci_ok(0, self.schedule.blocks[cur].ctrl).then_some(0)
    }

    pub(in crate::ir_lower) fn preheader_block_read_only(&self, pre_b: usize) -> bool {
        let Some(blk) = self.schedule.blocks.get(pre_b) else {
            return false;
        };
        blk.nodes.iter().all(|&nid| {
            self.graph.nodes.get(nid as usize).is_some_and(|n| {
                op_cannot_deopt(&n.op)
                    || matches!(
                        n.op,
                        Op::IndyRootRef { .. }
                            | Op::ConstString { .. }
                            | Op::ConstClass { .. }
                            | Op::LoadStatic {
                                is_volatile: false,
                                ..
                            }
                            | Op::Load(_)
                            | Op::ArrayLoad(_)
                            | Op::ArrayLength
                            | Op::ExactClassIs { .. }
                            | Op::InstanceOf { .. }
                            | Op::CheckCast { .. }
                            | Op::Guard { .. }
                    )
            })
        })
    }

    pub(in crate::ir_lower) fn preheader_value_plannable(&self, v: NodeId, anchor_nid: NodeId) -> bool {
        if v == NO_NODE {
            return true;
        }
        let Some(node) = self.graph.nodes.get(v as usize) else {
            return false;
        };
        let flag = |vec: &[bool]| vec.get(v as usize).copied().unwrap_or(false);
        if flag(&self.fused_lcmp)
            || flag(&self.fused_fcmp)
            || flag(&self.fused_cmp_unnamed)
            || flag(&self.fused_test_and)
            || flag(&self.fused_i2l)
            || flag(&self.site_named)
            || flag(&self.home_dropped)
        {
            return false;
        }
        if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Dead) {
            return true;
        }
        if matches!(node.ty, IrType::Void | IrType::Memory | IrType::Control) {
            return false;
        }
        if let Some(sr) = self.slot_plan.snapshot_ranged.as_deref() {
            if let Some(reads) = sr.reads.get(&v) {
                let ok = self
                    .slot_plan
                    .pos_of
                    .get(anchor_nid as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|p| reads.binary_search(&p).is_ok());
                if !ok {
                    return false;
                }
            }
        }
        true
    }

    pub(in crate::ir_lower) fn preheader_safepoint_ready(
        &self,
        pre_b: usize,
        bci: usize,
        anchor_nid: NodeId,
        tail: bool,
    ) -> bool {
        let Some(&si) = self.safepoint_first_by_bci.get(&bci) else {
            return false;
        };
        let Some(sp) = self.graph.safepoints.get(si) else {
            return false;
        };
        let pre_nodes = &self.schedule.blocks[pre_b].nodes;
        let flag = |v: &[bool], id: NodeId| v.get(id as usize).copied().unwrap_or(false);
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| {
                if v == NO_NODE {
                    return true;
                }
                if !self.preheader_value_plannable(v, anchor_nid) {
                    return false;
                }
                let Some(node) = self.graph.nodes.get(v as usize) else {
                    return false;
                };
                if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Dead) {
                    return true;
                }
                if matches!(node.op, Op::Param(_)) {
                    return !flag(&self.home_dropped, v)
                        || self.register_frame_value(v, node.ty).is_some();
                }
                if self.value_flow.is_absorbed(v) {
                    return false;
                }
                if self
                    .slot_plan
                    .snapshot_ranged
                    .as_deref()
                    .is_some_and(|sr| sr.reads.contains_key(&v))
                {
                    return false;
                }
                let located = if flag(&self.home_dropped, v) {
                    self.register_frame_value(v, node.ty).is_some()
                } else {
                    self.node_slot.get(v as usize).copied().flatten().is_some()
                        || self.planned_slot_off(v).is_ok()
                        || self.register_frame_value(v, node.ty).is_some()
                };
                if !located {
                    return false;
                }
                let Some(&b_v) = self.schedule.node_to_block.get(v as usize) else {
                    return false;
                };
                if b_v >= self.schedule.blocks.len() || !self.schedule.dom.is_reachable(b_v) {
                    return false;
                }
                if tail {
                    if b_v > pre_b
                        || !(b_v == pre_b || self.schedule.dom.dominates(b_v, pre_b))
                    {
                        return false;
                    }
                    if Some(anchor_nid) != self.schedule.blocks[pre_b].terminator {
                        let nodes = &self.schedule.blocks[pre_b].nodes;
                        let Some(ap) = nodes.iter().position(|&id| id == anchor_nid) else {
                            return false;
                        };
                        if b_v == pre_b
                            && nodes.iter().position(|&id| id == v).is_some_and(|vp| vp > ap)
                        {
                            return false;
                        }
                        if let Some(cv) =
                            self.slot_plan.node_color.get(v as usize).copied().flatten()
                        {
                            if nodes[ap + 1..].iter().any(|&later| {
                                self.slot_plan
                                    .node_color
                                    .get(later as usize)
                                    .copied()
                                    .flatten()
                                    == Some(cv)
                            }) {
                                return false;
                            }
                        }
                    }
                    true
                } else {
                    b_v < pre_b && self.schedule.dom.dominates(b_v, pre_b)
                }
            })
    }

    pub(in crate::ir_lower) fn emit_preheader_epoch_guard_at(&mut self, block_idx: usize, tail: bool) {
        if !tail {
            if let Some(&pre_bci) = self.preheader_zgc_unarmed_guards.get(&block_idx) {
                let saved_frame = self.cur_node_frame.take();
                let ready = self.flat_site_frame_located(pre_bci);
                self.cur_node_frame = saved_frame;
                if ready {
                    self.emit_zgc_unarmed_cmp();
                    self.emit_deopt_unless(0x84, pre_bci, DeoptReason::TransferToInterpreter);
                } else {
                    for b in 0..self.zgc_unarmed_safe_blocks.len() {
                        if self.schedule.dom.dominates(block_idx, b) {
                            self.zgc_unarmed_safe_blocks[b] = false;
                        }
                    }
                }
            }
            self.opcost_emit_preheader_compact_latches(block_idx);
        }
        let bci = if tail {
            self.preheader_tail_epoch_guards.get(&block_idx).copied()
        } else {
            self.preheader_epoch_guards.get(&block_idx).copied()
        };
        let Some(bci) = bci else {
            return;
        };
        if !self.call_throw_entry_blocks.is_empty() || self.epoch_proof_holds(block_idx) {
            return;
        }
        let Some(blk) = self.schedule.blocks.get(block_idx) else {
            return;
        };
        if tail
            && blk.terminator.is_some()
            && matches!(self.live_carry, Some((_, _, R11, _)))
        {
            return;
        }
        let anchor_nid = if tail {
            blk.terminator
                .iter()
                .chain(blk.nodes.iter().rev())
                .find(|&&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .and_then(|n| n.bytecode_pc)
                        == Some(bci)
                })
                .copied()
        } else {
            blk.nodes
                .iter()
                .chain(blk.terminator.iter())
                .find(|&&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .and_then(|n| n.bytecode_pc)
                        == Some(bci)
                })
                .copied()
        };
        let Some(anchor_nid) = anchor_nid else {
            return;
        };
        let saved_def = self.cur_def.replace(anchor_nid);
        let saved_frame = self.cur_node_frame.take();
        let ready = self.flat_site_frame_located(bci)
            && (tail || self.preheader_safepoint_ready(block_idx, bci, anchor_nid, false));
        let carry_from = self.buf.pos();
        if ready && self.emit_layout_epoch_cmp() {
            self.emit_deopt_unless(0x84, bci, DeoptReason::ClassLoading);
            self.layout_proven.push((NO_NODE, block_idx));
            if let Some((prod, cons, pos)) = self.tail_carry {
                if pos == carry_from {
                    self.tail_carry = Some((prod, cons, self.buf.pos()));
                }
            }
            if let Some((prod, cons, reg, pos)) = self.live_carry {
                if pos == carry_from {
                    self.live_carry = Some((prod, cons, reg, self.buf.pos()));
                }
            }
            if !tail {
                self.emit_preheader_new_layout_guards(block_idx, bci);
            }
        }
        self.cur_node_frame = saved_frame;
        self.cur_def = saved_def;
    }

    pub(in crate::ir_lower) fn emit_preheader_layout_epoch_guard(&mut self, block_idx: usize) {
        self.emit_preheader_epoch_guard_at(block_idx, false);
    }

    pub(in crate::ir_lower) fn emit_preheader_tail_layout_epoch_guard(
        &mut self,
        block_idx: usize,
    ) {
        self.emit_preheader_epoch_guard_at(block_idx, true);
    }

    pub(in crate::ir_lower) fn zgc_node_safe_for_unarmed_hoist(&self, node: &Node) -> bool {
        if op_cannot_deopt(&node.op) || guard_const_true_cannot_trap(self.graph, node) {
            return true;
        }
        if node.is_volatile_access() {
            return false;
        }
        matches!(
            node.op,
            Op::ArrayLength
                | Op::IndyRootRef { .. }
                | Op::Guard { .. }
                | Op::Div
                | Op::Rem
                | Op::InstanceOf { .. }
                | Op::CheckCast { .. }
                | Op::ExactClassIs { .. }
                | Op::Unbox { .. }
                | Op::ClassInitTest { .. }
                | Op::Load(_)
                | Op::ArrayLoad(_)
        )
    }

    /// Hoist `ZGC_READ_BARRIER_ARMED == 0` out of call-free, store-free loops
    /// into entry block 0 or a loop preheader when ZGC read barriers are unarmed.
    /// Any safepoint slow path taken inside a covered cycle rechecks the flag
    /// and transfers to the interpreter before returning to the fast loop.
    pub(in crate::ir_lower) fn emit_entry_zgc_unarmed_guard_if_needed(&mut self) {
        self.preheader_zgc_unarmed_guards.clear();
        self.zgc_unarmed_safe_blocks.clear();
        self.opcost_reset_compile_guards();
        self.opcost_hoist_compact_latches();
        self.emit_entry_zgc_unarmed_guard_inner();
        self.opcost_prepare_fast_plans();
    }

    pub(in crate::ir_lower) fn emit_entry_zgc_unarmed_guard_inner(&mut self) {
        if self.leaf_entry.plan.leaf_frame
            || self.zgc_fused_gate.is_none()
            || cratonvm_types::narrow_oops_enabled()
            || crate::x64::zgc_read_barrier_blocks_inline_fields()
            || cratonvm_types::zgc_read_barrier_armed()
            || !self.call_throw_entry_blocks.is_empty()
            || !self.graph.catch_arm_sites.is_empty()
            || self.schedule.blocks.is_empty()
        {
            return;
        }
        let nb = self.schedule.blocks.len();
        let cycles = self.field_proof_cycle_blocks().to_vec();
        let block_safe: Vec<bool> = (0..nb)
            .map(|bi| {
                let blk = &self.schedule.blocks[bi];
                blk.nodes.iter().chain(blk.terminator.iter()).all(|&nid| {
                    self.graph
                        .nodes
                        .get(nid as usize)
                        .is_some_and(|n| self.zgc_node_safe_for_unarmed_hoist(n))
                })
            })
            .collect();
        let mut ref_load_cycle_blocks = Vec::new();
        for (bi, blk) in self.schedule.blocks.iter().enumerate() {
            if !cycles.get(bi).copied().unwrap_or(false) || !block_safe[bi] {
                continue;
            }
            let has_ref_load = blk.nodes.iter().any(|&nid| {
                self.graph.nodes.get(nid as usize).is_some_and(|n| {
                    matches!(n.op, Op::Load(_) | Op::ArrayLoad(MemKind::Ref)) && n.ty == IrType::Ref
                })
            });
            if has_ref_load {
                ref_load_cycle_blocks.push(bi);
            }
        }
        if ref_load_cycle_blocks.is_empty() {
            return;
        }
        let subtree_safe = |root: usize| -> Vec<usize> {
            let mut visited = vec![false; nb];
            let mut stack = vec![root];
            let mut out = Vec::new();
            while let Some(b) = stack.pop() {
                if b >= nb || visited[b] {
                    continue;
                }
                if !block_safe[b] {
                    return Vec::new();
                }
                visited[b] = true;
                out.push(b);
                for &s in &self.schedule.blocks[b].successors {
                    if s < nb && !visited[s] {
                        stack.push(s);
                    }
                }
            }
            out
        };
        if let Some(entry_bci) = self.find_entry_epoch_guard_bci() {
            let entry_ready = {
                let saved_frame = self.cur_node_frame.take();
                let ok = self.flat_site_frame_located(entry_bci);
                self.cur_node_frame = saved_frame;
                ok
            };
            let safe = if entry_ready {
                subtree_safe(0)
            } else {
                Vec::new()
            };
            if !safe.is_empty()
                && ref_load_cycle_blocks.iter().all(|b| safe.contains(b))
                && self.all_back_edge_polls_zgc_recheckable(&safe)
            {
                self.emit_zgc_unarmed_cmp();
                self.emit_deopt_unless(0x84, entry_bci, DeoptReason::TransferToInterpreter);
                self.zgc_unarmed_safe_blocks = vec![false; nb];
                for b in safe {
                    self.zgc_unarmed_safe_blocks[b] = true;
                }
                return;
            }
        }
        let mut any_hoisted = false;
        for pre_b in 0..nb {
            if cycles.get(pre_b).copied().unwrap_or(false)
                || !self.schedule.dom.is_reachable(pre_b)
            {
                continue;
            }
            if !ref_load_cycle_blocks
                .iter()
                .any(|&cb| self.schedule.dom.dominates(pre_b, cb))
            {
                continue;
            }
            let Some(pre_bci) = self.find_preheader_guard_bci(pre_b, &cycles) else {
                continue;
            };
            let pre_ready = {
                let saved_blk = self.cur_lower_block;
                let saved_frame = self.cur_node_frame.take();
                self.cur_lower_block = pre_b;
                let ok = self.flat_site_frame_located(pre_bci);
                self.cur_node_frame = saved_frame;
                self.cur_lower_block = saved_blk;
                ok
            };
            if !pre_ready {
                continue;
            }
            let safe = {
                let whole = subtree_safe(pre_b);
                if !whole.is_empty() {
                    whole
                } else {
                    self.opcost_loop_scoped_zgc_safe_blocks(pre_b, &cycles, &block_safe)
                }
            };
            if !safe.is_empty()
                && ref_load_cycle_blocks
                    .iter()
                    .any(|&cb| self.schedule.dom.dominates(pre_b, cb) && safe.contains(&cb))
                && self.all_back_edge_polls_zgc_recheckable(&safe)
            {
                self.preheader_zgc_unarmed_guards.insert(pre_b, pre_bci);
                if self.zgc_unarmed_safe_blocks.len() != nb {
                    self.zgc_unarmed_safe_blocks = vec![false; nb];
                }
                for b in safe {
                    self.zgc_unarmed_safe_blocks[b] = true;
                }
                any_hoisted = true;
                if ref_load_cycle_blocks
                    .iter()
                    .all(|&cb| self.zgc_unarmed_safe_blocks[cb])
                {
                    return;
                }
            }
        }
        let _ = any_hoisted;
    }

    pub(in crate::ir_lower) fn all_back_edge_polls_zgc_recheckable(&mut self, safe: &[usize]) -> bool {
        safe.iter()
            .copied()
            .all(|bi| self.back_edge_poll_zgc_recheckable(bi))
    }

    pub(in crate::ir_lower) fn back_edge_poll_zgc_recheckable(&mut self, block_idx: usize) -> bool {
        let Some(blk) = self.schedule.blocks.get(block_idx) else {
            return false;
        };
        if !blk.successors.iter().any(|&s| s <= block_idx)
            || crate::ir_optimize::latch_enters_only_strip_inner(
                self.graph,
                self.schedule,
                block_idx,
            )
        {
            return true;
        }
        let term = blk.terminator;
        let header_if_uncond = if term.is_none() && blk.successors.len() == 1 {
            Some(blk.successors[0])
        } else {
            None
        };
        let saved_defined = self.defined_nodes.clone();
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            if matches!(node.op, Op::Param(_)) {
                if let Some(slot) = self.defined_nodes.get_mut(nid) {
                    *slot = true;
                }
            } else if let Some(&nb) = self.schedule.node_to_block.get(nid) {
                if nb < self.schedule.blocks.len() && self.schedule.dom.dominates(nb, block_idx) {
                    if let Some(slot) = self.defined_nodes.get_mut(nid) {
                        *slot = true;
                    }
                }
            }
        }
        let saved_blk = self.cur_lower_block;
        let saved_term = self.cur_term;
        let saved_frame = self.cur_node_frame;
        let saved_fallthrough = self.fallthrough_poll_block;
        let prev_mask = self.post_collect_ref_mask.replace(Some(0));
        self.cur_lower_block = block_idx;
        self.cur_term = term;
        self.fallthrough_poll_block = term.is_none().then_some(block_idx);

        let ok = if let Some(header) = header_if_uncond {
            self.zgc_header_exit_ready(block_idx, header)
        } else if let Some(t) = term {
            if !self.graph.promoted_cell_header_bcis.is_empty() {
                false
            } else if let Some(node) = self.graph.nodes.get(t as usize) {
                if let Some(raw_bci) = node.bytecode_pc {
                    self.cur_node_frame = node.frame_snapshot;
                    self.zgc_poll_fallback_ready_at(raw_bci, node.frame_snapshot)
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        self.post_collect_ref_mask.set(prev_mask);
        self.fallthrough_poll_block = saved_fallthrough;
        self.cur_lower_block = saved_blk;
        self.cur_term = saved_term;
        self.cur_node_frame = saved_frame;
        self.defined_nodes = saved_defined;
        ok
    }

    pub(in crate::ir_lower) fn zgc_poll_fallback_ready_at(&self, raw_bci: usize, snapshot_hint: Option<u32>) -> bool {
        if !self.graph.promoted_cell_header_bcis.is_empty() {
            return false;
        }
        let sp_opt = if self.pc_is_in_a_spliced_body(raw_bci) {
            let Some((si, _)) = self.splice_chain_snapshot_for_site(raw_bci) else {
                return false;
            };
            if !self.snapshot_defined_at_site(si) {
                return false;
            }
            let Some(sp) = self.graph.safepoints.get(si) else {
                return false;
            };
            let Some(chain) = sp.splice_scope.as_deref() else {
                return false;
            };
            if self.graph.scope_method_key.is_empty()
                || chain.scopes.len() < 2
                || chain.split(&sp.locals, &sp.stack).is_none()
            {
                return false;
            }
            Some(sp)
        } else {
            if self.keep_set_chain_only_pcs.contains(&raw_bci) {
                return false;
            }
            let bci = self.resume_bci(raw_bci);
            let Some(si) = snapshot_hint
                .map(|s| s as usize)
                .filter(|&si| {
                    self.graph
                        .safepoints
                        .get(si)
                        .is_some_and(|sp| sp.bci == bci)
                })
                .or_else(|| self.safepoint_first_by_bci.get(&bci).copied())
            else {
                return false;
            };
            self.graph.safepoints.get(si)
        };
        let Some(sp) = sp_opt else {
            return false;
        };
        if self.sr_map.is_some_and(|sr| {
            sp.locals
                .iter()
                .chain(sp.stack.iter())
                .chain(sp.monitors.iter())
                .any(|n| *n != NO_NODE && sr.objects.contains_key(n))
        }) {
            return false;
        }
        sp.locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| self.frame_value_locatable_at_poll(v) && self.frame_value_defined_at_site(v))
    }

    pub(in crate::ir_lower) fn edge_phi_sources(&self, pred_block: usize, succ_block: usize) -> Vec<(NodeId, NodeId)> {
        let merge_ctrl = self.schedule.blocks[succ_block].ctrl;
        if !matches!(
            self.graph.nodes[merge_ctrl as usize].op,
            Op::Merge | Op::Region
        ) {
            return Vec::new();
        }
        let Some(phis) = self.phis_by_merge.get(&merge_ctrl) else {
            return Vec::new();
        };
        let merge_node = &self.graph.nodes[merge_ctrl as usize];
        let from_pred: Vec<usize> = merge_node
            .inputs
            .iter()
            .enumerate()
            .filter(|&(_, &ctrl_in)| self.block_of_ctrl(ctrl_in) == Some(pred_block))
            .map(|(k, _)| k)
            .collect();
        if from_pred.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for &phi_id in phis {
            let node = &self.graph.nodes[phi_id as usize];
            for &k in &from_pred {
                if let Some(&val_id) = node.inputs.get(k + 1) {
                    if val_id != NO_NODE {
                        out.push((phi_id, val_id));
                    }
                }
            }
        }
        out
    }

    pub(in crate::ir_lower) fn resolve_zgc_poll_fallback_at(
        &self,
        raw_bci: usize,
        snapshot_hint: Option<u32>,
    ) -> Option<PollModeExit> {
        if !self.graph.promoted_cell_header_bcis.is_empty() {
            return None;
        }
        if self.pc_is_in_a_spliced_body(raw_bci) {
            let (si, _) = self.splice_chain_snapshot_for_site(raw_bci)?;
            if !self.snapshot_defined_at_site(si) {
                return None;
            }
            let frame_state = self.splice_chain_frame_state(si).ok()?;
            return Some(PollModeExit {
                frame_state,
                cell_writebacks: Vec::new(),
            });
        }
        if self.keep_set_chain_only_pcs.contains(&raw_bci) {
            return None;
        }
        let bci = self.resume_bci(raw_bci);
        let si = snapshot_hint
            .map(|s| s as usize)
            .filter(|&si| {
                self.graph
                    .safepoints
                    .get(si)
                    .is_some_and(|sp| sp.bci == bci)
            })
            .or_else(|| self.safepoint_first_by_bci.get(&bci).copied())?;
        let sp = self.graph.safepoints.get(si)?;
        let all_ok = sp
            .locals
            .iter()
            .chain(sp.stack.iter())
            .chain(sp.monitors.iter())
            .all(|&v| self.frame_value_locatable_at_poll(v) && self.frame_value_defined_at_site(v));
        if !all_ok {
            return None;
        }
        Some(PollModeExit {
            frame_state: self.resolve_frame_state(si, sp),
            cell_writebacks: Vec::new(),
        })
    }

    pub(in crate::ir_lower) fn frame_value_locatable_at_poll(&self, node_id: NodeId) -> bool {
        if self.frame_value_located(node_id) {
            return true;
        }
        let Some(node) = self.graph.nodes.get(node_id as usize) else {
            return false;
        };
        let flag = |v: &[bool]| v.get(node_id as usize).copied().unwrap_or(false);
        if flag(&self.fused_lcmp)
            || flag(&self.fused_fcmp)
            || flag(&self.fused_cmp_unnamed)
            || flag(&self.fused_test_and)
            || flag(&self.site_named)
            || flag(&self.home_dropped)
            || !self.snapshot_ranged_home_ok(node_id)
        {
            return false;
        }
        let _ = node;
        self.planned_slot_off(node_id).is_ok()
    }

    pub(in crate::ir_lower) fn zgc_header_exit_ready(&self, pred_block: usize, header_block: usize) -> bool {
        if !crate::deopt_real_enabled() {
            return false;
        }
        let header_res = back_edge_exit_shape(self.graph, self.schedule, pred_block, header_block);
        let (header_ctrl, header_bci) = match header_res {
            Ok(pair) => pair,
            Err("header-without-bci") => {
                return self.zgc_unrolled_header_exit_ready(pred_block, header_block);
            }
            Err(_) => return false,
        };
        if self.pc_is_in_a_spliced_body(header_bci)
            || !self.graph.promoted_cell_header_bcis.is_empty()
        {
            return false;
        }
        let Some(sp) = self
            .snapshot_published_by_site(&self.graph.nodes[header_ctrl as usize], header_bci)
            .and_then(|si| self.graph.safepoints.get(si))
        else {
            return false;
        };
        if sp.bci != header_bci || !sp.monitors.is_empty() {
            return false;
        }
        let mut on_edge: HashMap<NodeId, NodeId> = HashMap::new();
        for (phi, src) in self.edge_phi_sources(pred_block, header_block) {
            if on_edge.insert(phi, src).is_some_and(|prev| prev != src) {
                return false;
            }
        }
        let dom = &self.schedule.dom;
        let map_val = |v: NodeId| -> Option<NodeId> {
            if v == NO_NODE {
                return Some(NO_NODE);
            }
            if self.sr_map.is_some_and(|sr| sr.objects.contains_key(&v)) {
                return None;
            }
            let node = self.graph.nodes.get(v as usize)?;
            if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                return Some(v);
            }
            let mapped = if node.op == Op::Phi && node.inputs.first() == Some(&header_ctrl) {
                let src = *on_edge.get(&v)?;
                let src_node = self.graph.nodes.get(src as usize)?;
                if matches!(src_node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                    return Some(src);
                }
                let b = self
                    .schedule
                    .node_to_block
                    .get(src as usize)
                    .copied()
                    .filter(|&b| b != usize::MAX)?;
                if !dom.dominates(b, pred_block) {
                    return None;
                }
                src
            } else {
                let b = self
                    .schedule
                    .node_to_block
                    .get(v as usize)
                    .copied()
                    .filter(|&b| b != usize::MAX)?;
                let dom_hdr = b != header_block && dom.dominates(b, header_block);
                if (node.op == Op::Phi && !dom_hdr) || !dom_hdr {
                    return None;
                }
                v
            };
            Some(mapped)
        };
        let value_ok = |n: NodeId| -> bool {
            if n == NO_NODE {
                return true;
            }
            let Some(node) = self.graph.nodes.get(n as usize) else {
                return false;
            };
            if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                return true;
            }
            let reg_ok = if self.deopt_regs_base > 0
                && matches!(node.ty, IrType::Int | IrType::Long)
            {
                self.gp_reg_of
                    .get(n as usize)
                    .copied()
                    .flatten()
                    .is_some_and(|r| self.deopt_image_holds_gpr(r))
            } else {
                false
            };
            reg_ok || self.frame_value_locatable_at_poll(n)
        };
        let dead = |slot: usize| self.poll_exit_local_dead(header_bci, slot);
        if self.state_lost_a_value_to_the_optimizer(&sp.locals, &sp.stack, dead) {
            return false;
        }
        let was_quiet = self.quiet_dropped_home.replace(true);
        let locals_ok = sp.locals.iter().enumerate().all(|(slot, &v)| {
            map_val(v).map_or_else(|| dead(slot), value_ok)
        });
        let stack_ok = sp.stack.iter().all(|&v| map_val(v).is_some_and(value_ok));
        self.quiet_dropped_home.set(was_quiet);
        locals_ok && stack_ok
    }

    /// Locate a downstream remainder header (`Op::Region`/`Op::Merge` with a bci in
    /// `partially_unrolled_headers`) reached from an unrolled/strip-mined header
    /// `header_ctrl` (`bytecode_pc == None`), returning `(post_ctrl, post_bci, hop_slots)`
    /// where each `(ctrl_node, input_slot)` in `hop_slots` steps along the exit join path.
    pub(in crate::ir_lower) fn zgc_unrolled_post_exit_target(
        &self,
        header_ctrl: NodeId,
    ) -> Option<(NodeId, usize, Vec<(NodeId, usize)>)> {
        let mut if_id = None;
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            if node.op == Op::If && node.inputs.first().copied() == Some(header_ctrl) {
                if if_id.is_some() {
                    return None;
                }
                if_id = Some(nid as NodeId);
            }
        }
        let if_id = if_id?;
        let mut projs = Vec::new();
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            if matches!(node.op, Op::Proj(0 | 1)) && node.inputs.first().copied() == Some(if_id) {
                projs.push(nid as NodeId);
            }
        }
        let header_blk = self.schedule.node_to_block.get(header_ctrl as usize).copied()?;
        let ctrl_users_of = |ctrl: NodeId| -> Vec<(NodeId, usize)> {
            let mut out = Vec::new();
            for (nid, node) in self.graph.nodes.iter().enumerate() {
                if node.op == Op::Dead || !node.op.is_control() {
                    continue;
                }
                if matches!(node.op, Op::Merge | Op::Region) {
                    for (slot, &inp) in node.inputs.iter().enumerate() {
                        if inp == ctrl {
                            out.push((nid as NodeId, slot));
                        }
                    }
                }
            }
            out
        };
        let mut found: Option<(NodeId, usize, Vec<(NodeId, usize)>)> = None;
        for proj in projs {
            // Walk at most 4 control hops from each `If` projection, ignoring the
            // projection that leads inside the loop (or cannot reach a post header).
            let mut cur_path: Vec<(NodeId, usize)> = Vec::new();
            let mut cur = proj;
            for _ in 0..4 {
                let nexts = ctrl_users_of(cur);
                if nexts.len() != 1 {
                    break;
                }
                let (next_ctrl, slot) = nexts[0];
                if next_ctrl == header_ctrl {
                    break;
                }
                if let Some(&nb) = self.schedule.node_to_block.get(next_ctrl as usize) {
                    if nb < self.schedule.blocks.len() && self.schedule.dom.dominates(nb, header_blk) && nb != header_blk {
                        break;
                    }
                }
                cur_path.push((next_ctrl, slot));
                let next_node = &self.graph.nodes[next_ctrl as usize];
                if let Some(bci) = next_node.bytecode_pc {
                    if self.graph.partially_unrolled_headers.contains(&next_ctrl) {
                        if found.is_some() {
                            return None;
                        }
                        found = Some((next_ctrl, bci, cur_path));
                    }
                    break;
                }
                cur = next_ctrl;
            }
        }
        found
    }

    pub(in crate::ir_lower) fn resolve_zgc_header_exit(
        &self,
        pred_block: usize,
        header_block: usize,
    ) -> Option<PollModeExit> {
        if let (Ok(frame_state), Ok(cell_writebacks)) = (
            self.back_edge_mode_exit_state_inner(pred_block, header_block, false),
            self.promoted_cell_poll_writebacks(pred_block, header_block),
        ) {
            return Some(PollModeExit {
                frame_state,
                cell_writebacks,
            });
        }
        self.resolve_zgc_unrolled_header_exit(pred_block, header_block)
    }

    pub(in crate::ir_lower) fn zgc_poll_value_ready(&self, n: NodeId) -> bool {
        if n == NO_NODE {
            return true;
        }
        let Some(node) = self.graph.nodes.get(n as usize) else {
            return false;
        };
        if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
            return true;
        }
        let reg_ok = if self.deopt_regs_base > 0
            && matches!(node.ty, IrType::Int | IrType::Long)
        {
            self.gp_reg_of
                .get(n as usize)
                .copied()
                .flatten()
                .is_some_and(|r| self.deopt_image_holds_gpr(r))
        } else {
            false
        };
        reg_ok || self.frame_value_locatable_at_poll(n)
    }

    pub(in crate::ir_lower) fn zgc_unrolled_header_synth_snapshot(
        &self,
        pred_block: usize,
        header_block: usize,
    ) -> Option<(usize, SafepointSnapshot)> {
        let pred = self.schedule.blocks.get(pred_block)?;
        if pred.terminator.is_some() || pred.successors.as_slice() != [header_block] {
            return None;
        }
        let header_ctrl = self.schedule.blocks.get(header_block)?.ctrl;
        let header = self.graph.nodes.get(header_ctrl as usize)?;
        if !matches!(header.op, Op::Merge | Op::Region) || header.bytecode_pc.is_some() {
            return None;
        }
        let dom = &self.schedule.dom;
        if !dom.is_reachable(pred_block) || !dom.dominates(header_block, pred_block) {
            return None;
        }
        if !self.graph.promoted_cell_header_bcis.is_empty() {
            return None;
        }
        let (post_ctrl, header_bci, hops) = self.zgc_unrolled_post_exit_target(header_ctrl)?;
        if self.pc_is_in_a_spliced_body(header_bci) {
            return None;
        }
        let si = self
            .snapshot_published_by_site(&self.graph.nodes[post_ctrl as usize], header_bci)?;
        let sp = self.graph.safepoints.get(si)?;
        if sp.bci != header_bci || !sp.monitors.is_empty() || !sp.stack.is_empty() {
            return None;
        }
        let mut on_edge: HashMap<NodeId, NodeId> = HashMap::new();
        for (phi, src) in self.edge_phi_sources(pred_block, header_block) {
            if on_edge.insert(phi, src).is_some_and(|prev| prev != src) {
                return None;
            }
        }
        let map_val = |v: NodeId| -> Option<NodeId> {
            let mut cur = v;
            for &(hop_ctrl, hop_slot) in hops.iter().rev() {
                if cur == NO_NODE {
                    return Some(NO_NODE);
                }
                let cn = self.graph.nodes.get(cur as usize)?;
                if cn.op == Op::Phi && cn.inputs.first() == Some(&hop_ctrl) {
                    cur = *cn.inputs.get(1 + hop_slot)?;
                }
            }
            if cur == NO_NODE {
                return Some(NO_NODE);
            }
            if self.sr_map.is_some_and(|sr| sr.objects.contains_key(&cur)) {
                return None;
            }
            let node = self.graph.nodes.get(cur as usize)?;
            if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                return Some(cur);
            }
            if node.op == Op::Phi && node.inputs.first() == Some(&header_ctrl) {
                let src = *on_edge.get(&cur)?;
                let src_node = self.graph.nodes.get(src as usize)?;
                if matches!(src_node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_)) {
                    return Some(src);
                }
                let b = self
                    .schedule
                    .node_to_block
                    .get(src as usize)
                    .copied()
                    .filter(|&b| b != usize::MAX)?;
                return dom.dominates(b, pred_block).then_some(src);
            }
            let b = self
                .schedule
                .node_to_block
                .get(cur as usize)
                .copied()
                .filter(|&b| b != usize::MAX)?;
            let dom_hdr = b != header_block && dom.dominates(b, header_block);
            dom_hdr.then_some(cur)
        };
        let mut mapped_locals = Vec::with_capacity(sp.locals.len());
        let dead = |slot: usize| self.poll_exit_local_dead(header_bci, slot);
        if self.state_lost_a_value_to_the_optimizer(&sp.locals, &sp.stack, dead) {
            return None;
        }
        for (slot, &v) in sp.locals.iter().enumerate() {
            match map_val(v) {
                Some(m) => mapped_locals.push(m),
                None if dead(slot) => mapped_locals.push(NO_NODE),
                None => return None,
            }
        }
        let synth = SafepointSnapshot::new(sp.bci, mapped_locals, Vec::new(), Vec::new());
        let was_quiet = self.quiet_dropped_home.replace(true);
        let frame_ok = synth.locals.iter().all(|&n| self.zgc_poll_value_ready(n));
        self.quiet_dropped_home.set(was_quiet);
        frame_ok.then_some((si, synth))
    }

    pub(in crate::ir_lower) fn zgc_unrolled_header_exit_ready(&self, pred_block: usize, header_block: usize) -> bool {
        self.zgc_unrolled_header_synth_snapshot(pred_block, header_block)
            .is_some()
    }

    pub(in crate::ir_lower) fn resolve_zgc_unrolled_header_exit(
        &self,
        pred_block: usize,
        header_block: usize,
    ) -> Option<PollModeExit> {
        let (_si, synth) = self.zgc_unrolled_header_synth_snapshot(pred_block, header_block)?;
        Some(PollModeExit {
            frame_state: self.resolve_zgc_unrolled_frame_state(&synth),
            cell_writebacks: Vec::new(),
        })
    }

    pub(in crate::ir_lower) fn resolve_zgc_poll_fallback_exit(
        &self,
        back_edge_block: usize,
        mode_exit_to: Option<usize>,
    ) -> Option<PollModeExit> {
        if !self
            .zgc_unarmed_safe_blocks
            .get(back_edge_block)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        if let Some(header) = mode_exit_to {
            return self.resolve_zgc_header_exit(back_edge_block, header);
        }
        let term = self
            .schedule
            .blocks
            .get(back_edge_block)
            .and_then(|b| b.terminator)?;
        let node = self.graph.nodes.get(term as usize)?;
        let raw_bci = node.bytecode_pc?;
        self.resolve_zgc_poll_fallback_at(raw_bci, node.frame_snapshot)
    }

    pub(in crate::ir_lower) fn emit_zgc_poll_recheck(
        &mut self,
        back_edge_block: usize,
        mode_exit: Option<&PollModeExit>,
    ) {
        if !self
            .zgc_unarmed_safe_blocks
            .get(back_edge_block)
            .copied()
            .unwrap_or(false)
        {
            return;
        }
        let Some(exit) = mode_exit else {
            return;
        };
        let reason = DeoptReason::TransferToInterpreter;
        let bci = exit.frame_state.bci;
        let point = Box::new(DeoptimizationPoint {
            native_offset: self.buf.pos() as u32,
            bci,
            reason,
            action: DeoptAction::Reinterpret,
            speculation_id: crate::deopt::speculation_id(bci, reason),
            frame_state: exit.frame_state.clone(),
            semantics: ResumeSemantics::for_reason(reason),
        });
        let point_ptr = point.as_ref() as *const DeoptimizationPoint as u64;
        self.poll_exit_boxes.push(point);
        self.emit_zgc_unarmed_cmp();
        self.buf.emit(&[0x0F, 0x85]); // JNE <pad>
        let pad_patch = self.buf.pos();
        self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
        self.poll_exit_pads
            .push((pad_patch, point_ptr, exit.cell_writebacks.clone()));
    }

    /// Emit `Op::ClassInitTest` unless fused directly into its sole `Op::Guard`.
    pub(in crate::ir_lower) fn lower_class_init_test(
        &mut self,
        id: NodeId,
        state_addr: usize,
        initialized: u8,
    ) {
        if self.fused_cmp.get(id as usize).copied().unwrap_or(false) {
            return;
        }
        let slot = self.alloc_slot(id);
        self.buf
            .emit(&class_init_test_bytes(state_addr as u64, initialized));
        self.store_rax(slot);
    }

    /// Emit the test for an unfused or `ClassInitTest`-fused `Op::Guard` condition
    /// and return the x86 `Jcc` failure opcode (`0x85` JNE or `0x84` JZ).
    pub(in crate::ir_lower) fn emit_guard_cond_test(
        &mut self,
        cond_id: NodeId,
        cond_homeless: bool,
        cond_slot: i32,
    ) -> u8 {
        if self.fused_cmp.get(cond_id as usize).copied().unwrap_or(false) {
            if let Some(node) = self.graph.nodes.get(cond_id as usize) {
                if let Op::ClassInitTest {
                    state_addr,
                    initialized,
                } = node.op
                {
                    self.emit_cmp_byte_abs_imm8(state_addr, initialized);
                    return 0x85; // JNE -> deopt when state != initialized
                }
            }
        }
        if cond_homeless {
            self.gp_load_value(RAX, cond_id);
        } else {
            self.load_to_rax(cond_slot);
        }
        self.buf.emit(&[0x85, 0xC0]); // TEST EAX, EAX
        0x84 // JZ -> deopt when cond == 0
    }

    /// Emit a planned preheader `layout_epoch` guard at the end of `block_idx`'s
    /// data nodes when its safepoint references values computed inside `block_idx`.
    pub(in crate::ir_lower) fn emit_preheader_end_layout_epoch_guard(&mut self, block_idx: usize) {
        let Some(&pre_bci) = self.preheader_epoch_guards.get(&block_idx) else {
            return;
        };
        if !self.call_throw_entry_blocks.is_empty() || self.epoch_proof_holds(block_idx) {
            return;
        }
        let saved_frame = self.cur_node_frame.take();
        let site_named_ok = self
            .safepoint_first_by_bci
            .get(&pre_bci)
            .and_then(|&si| self.graph.safepoints.get(si))
            .is_some_and(|sp| {
                sp.locals
                    .iter()
                    .chain(sp.stack.iter())
                    .chain(sp.monitors.iter())
                    .all(|&v| {
                        if v == NO_NODE
                            || !self.site_named.get(v as usize).copied().unwrap_or(false)
                        {
                            return true;
                        }
                        self.graph
                            .nodes
                            .get(v as usize)
                            .is_some_and(|n| self.register_frame_value(v, n.ty).is_some())
                    })
            });
        let ready = site_named_ok && self.flat_site_frame_located(pre_bci);
        self.cur_node_frame = saved_frame;
        if !ready {
            return;
        }
        if self.emit_layout_epoch_cmp() {
            self.emit_deopt_unless(0x84, pre_bci, DeoptReason::ClassLoading);
            self.layout_proven.push((NO_NODE, block_idx));
        }
    }

    pub(in crate::ir_lower) fn field_site_no_preceding_side_effects(
        &self,
        pc: usize,
        own: Option<u32>,
    ) -> bool {
        let Some(cur_id) = self.cur_def else {
            return false;
        };
        let Some(cur_node) = self.graph.nodes.get(cur_id as usize) else {
            return false;
        };
        if !op_is_readonly_trapping(&cur_node.op) {
            return false;
        }
        let same_site = |n: &Node| {
            n.bytecode_pc == Some(pc)
                && n.frame_snapshot
                    .filter(|_| node_names_own_frame_at_its_pc(self.graph, n))
                    == own
        };
        let is_side_effect = |n: &Node| {
            n.op != Op::Dead
                && !op_cannot_deopt(&n.op)
                && !guard_const_true_cannot_trap(self.graph, n)
                && !op_is_readonly_trapping(&n.op)
        };
        let cur_b = self.cur_lower_block;
        for (b_idx, blk) in self.schedule.blocks.iter().enumerate() {
            if b_idx == cur_b {
                for &nid in &blk.nodes {
                    if nid == cur_id {
                        break;
                    }
                    if let Some(n) = self.graph.nodes.get(nid as usize) {
                        if same_site(n) && is_side_effect(n) {
                            return false;
                        }
                    }
                }
            } else {
                for &nid in blk.nodes.iter().chain(blk.terminator.iter()) {
                    if let Some(n) = self.graph.nodes.get(nid as usize) {
                        if same_site(n) && is_side_effect(n) {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    pub(in crate::ir_lower) fn find_dead_add_remat_deopt_node(
        &self,
        after_nodes: &[NodeId],
        base_pos: usize,
        target_bci: usize,
        sp_indices: &[usize],
    ) -> Option<(usize, NodeId)> {
        let mut graph_count = 0usize;
        let mut single_nid = None;
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            let nid = nid as NodeId;
            if node.bytecode_pc == Some(target_bci) && !self.node_cannot_deopt_here(node) {
                graph_count += 1;
                single_nid = Some(nid);
            }
        }
        if graph_count == 1 {
            let nid = single_nid?;
            let dpos = after_nodes.iter().position(|&n| n == nid)?;
            return Some((base_pos + dpos, nid));
        }
        if sp_indices.len() != 1 {
            return None;
        }
        let si = sp_indices[0];
        let mut matched: Option<(usize, NodeId)> = None;
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            let nid = nid as NodeId;
            if self.node_id_cannot_deopt_here(nid, node) {
                continue;
            }
            let Some(pc) = node.bytecode_pc else {
                continue;
            };
            let matches_si = self.snapshot_published_by_site(node, pc) == Some(si)
                || (self.resume_bci(pc) != pc
                    && self.snapshot_published_by_site(node, self.resume_bci(pc)) == Some(si))
                || node.frame_snapshot == Some(si as u32);
            if !matches_si {
                continue;
            }
            if matched.is_some() {
                return None;
            }
            let dpos = after_nodes.iter().position(|&n| n == nid)?;
            matched = Some((base_pos + dpos, nid));
        }
        matched
    }

    pub(in crate::ir_lower) fn array_known_non_boolean(&self, arr_id: NodeId) -> bool {
        let mut work = vec![arr_id];
        let mut visited = Vec::new();
        let mut saw_base = false;
        let byte_tag = cratonvm_types::primitive_array_kind_tags_byte("[B");
        while let Some(cur) = work.pop() {
            if cur == NO_NODE || visited.contains(&cur) {
                continue;
            }
            visited.push(cur);
            if visited.len() > 32 {
                return false;
            }
            if self.graph.byte_array_nodes.contains(&cur) {
                saw_base = true;
                continue;
            }
            if self
                .graph
                .const_ref_meta
                .get(&(cur as usize))
                .is_some_and(|m| m.prim_array_tag.is_some() && m.prim_array_tag == byte_tag)
            {
                saw_base = true;
                continue;
            }
            let Some(node) = self.graph.nodes.get(cur as usize) else {
                return false;
            };
            match &node.op {
                Op::NewArray {
                    element_type: 8, ..
                } => {
                    saw_base = true;
                }
                Op::CheckCast { .. } => {
                    let Some(&inner) = node.inputs.get(2) else {
                        return false;
                    };
                    work.push(inner);
                }
                Op::Phi => {
                    if node.inputs.len() <= 1 {
                        return false;
                    }
                    for &inp in &node.inputs[1..] {
                        work.push(inp);
                    }
                }
                Op::Load(MemKind::Ref) => {
                    if !self.ref_field_load_known_byte_array(cur, node) {
                        return false;
                    }
                    saw_base = true;
                }
                _ => return false,
            }
        }
        saw_base
    }

    pub(in crate::ir_lower) fn node_exact_class_for(
        &self,
        recv: NodeId,
        block: usize,
    ) -> Option<u32> {
        self.dominating_exact_class(recv, block).or_else(|| {
            let canon = self.field_proof_canon(recv);
            crate::ir_lower::block_cse::node_exact_non_null_class(self.graph, recv, 0).or_else(
                || {
                    (canon != recv)
                        .then(|| {
                            crate::ir_lower::block_cse::node_exact_non_null_class(
                                self.graph, canon, 0,
                            )
                        })
                        .flatten()
                },
            )
        })
    }

    pub(in crate::ir_lower) fn ref_field_load_known_byte_array(&self, load_id: NodeId, node: &Node) -> bool {
        let Some(ref layout) = self.graph.string_layout else {
            return false;
        };
        let Some(&idx_id) = node.inputs.get(3) else {
            return false;
        };
        let Some(Op::Const(field_idx)) = self.graph.nodes.get(idx_id as usize).map(|n| &n.op)
        else {
            return false;
        };
        let Some(&recv) = node.inputs.get(2) else {
            return false;
        };
        let row = self.graph.field_rows.get(&load_id).copied();
        if layout.has_coder
            && *field_idx == layout.value_field_index as i64
            && row
                .is_some_and(|(off, is_ref, _)| is_ref && off as i32 == layout.value_compact_offset)
            && layout.string_class_id != 0
            && self
                .schedule
                .node_to_block
                .get(load_id as usize)
                .is_some_and(|&b| self.node_exact_class_for(recv, b) == Some(layout.string_class_id))
        {
            return true;
        }
        if let Some(b) = layout.builder {
            if layout.has_coder
                && b.class_id != 0
                && *field_idx == i64::from(b.value_field_index)
                && row
                    .is_some_and(|(off, is_ref, _)| is_ref && off as i32 == b.value_compact_offset)
                && (self
                    .schedule
                    .node_to_block
                    .get(load_id as usize)
                    .is_some_and(|&blk| self.node_exact_class_for(recv, blk) == Some(b.class_id))
                    || matches!(
                        self.graph.nodes.get(recv as usize).map(|n| &n.op),
                        Some(Op::New { class_id, .. }) if *class_id == b.class_id
                    ))
            {
                return true;
            }
        }
        false
    }

    pub(in crate::ir_lower) fn final_instanceof_class_id(op: &Op) -> Option<u32> {
        let Op::InstanceOf {
            name_ptr, name_len, ..
        } = *op
        else {
            return None;
        };
        if name_ptr == 0 || name_len == 0 {
            return None;
        }
        let ptr = name_ptr as *const u8;
        if !crate::typecheck_target_is_final_class(ptr) {
            return None;
        }
        let cid = crate::typecheck_target_for_site(ptr).filter(|&id| id != 0)?;
        // SAFETY: `typecheck_target_is_final_class` succeeded, so `ptr` is an interned target name.
        let first = unsafe { *ptr };
        if first == b'[' {
            return None;
        }
        Some(cid)
    }

    pub(in crate::ir_lower) fn instanceof_exact_class_id(&self, op: &Op) -> Option<u32> {
        self.final_or_cha_leaf_instanceof_class_id(op)
    }

    pub(in crate::ir_lower) fn final_or_cha_leaf_instanceof_class_id(&self, op: &Op) -> Option<u32> {
        if let Some(cid) = Self::final_instanceof_class_id(op) {
            return Some(cid);
        }
        let Op::InstanceOf {
            name_ptr, name_len, ..
        } = *op
        else {
            return None;
        };
        if name_ptr == 0 || name_len == 0 {
            return None;
        }
        let ptr = name_ptr as *const u8;
        let cid = crate::typecheck_target_for_site(ptr).filter(|&id| id != 0)?;
        // SAFETY: `typecheck_target_for_site` succeeded, so `ptr` is an interned target name.
        let first = unsafe { *ptr };
        if first == b'[' {
            return None;
        }
        if crate::typecheck_target_is_final_class(ptr)
            || self.graph.final_classes.contains(&cid)
            || self.cha_leaf_classes.contains(&cid)
            || self.graph.cha_leaf_classes.contains(&cid)
        {
            Some(cid)
        } else {
            None
        }
    }

    pub(in crate::ir_lower) fn exact_or_final_instanceof_info(&self, op: &Op, inputs: &[NodeId]) -> Option<(NodeId, u32)> {
        match *op {
            Op::ExactClassIs { class_id } if class_id != 0 && !inputs.is_empty() => {
                Some((inputs[0], class_id))
            }
            Op::InstanceOf { .. } if inputs.len() >= 3 => self
                .final_or_cha_leaf_instanceof_class_id(op)
                .map(|cid| (inputs[2], cid)),
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn cmp_exact_or_final_instanceof_inner(
        &self,
        cmp_node: &Node,
    ) -> Option<(NodeId, NodeId, u32, bool)> {
        if cmp_node.inputs.len() != 2 {
            return None;
        }
        let imm_const = |x: NodeId| -> Option<i64> {
            match self.graph.nodes.get(x as usize).map(|n| &n.op) {
                Some(Op::Const(v @ (0 | 1))) => Some(*v),
                _ => None,
            }
        };
        let (inst_id, val) = if let Some(v) = imm_const(cmp_node.inputs[1]) {
            (cmp_node.inputs[0], v)
        } else if let Some(v) = imm_const(cmp_node.inputs[0]) {
            (cmp_node.inputs[1], v)
        } else {
            return None;
        };
        let invert = match (&cmp_node.op, val) {
            (Op::Cmp(CmpOp::Ne), 0) | (Op::Cmp(CmpOp::Eq), 1) => false,
            (Op::Cmp(CmpOp::Eq), 0) | (Op::Cmp(CmpOp::Ne), 1) => true,
            _ => return None,
        };
        let inst = self.graph.nodes.get(inst_id as usize)?;
        let (recv, cid) = self.exact_or_final_instanceof_info(&inst.op, &inst.inputs)?;
        Some((inst_id, recv, cid, invert))
    }

    pub(in crate::ir_lower) fn exact_class_from_guard_cond(
        &self,
        cond: &Node,
    ) -> Option<(NodeId, u32)> {
        if let Some((recv, cid)) = self.exact_or_final_instanceof_info(&cond.op, &cond.inputs) {
            return Some((recv, cid));
        }
        let (_, recv, cid, invert) = self.cmp_exact_or_final_instanceof_inner(cond)?;
        (!invert).then_some((recv, cid))
    }

    pub(in crate::ir_lower) fn exact_class_from_branch_cond(
        &self,
        cond: &Node,
        proj: u32,
    ) -> Option<(NodeId, u32)> {
        if proj == 0 {
            return self.exact_class_from_guard_cond(cond);
        }
        if proj == 1 {
            let (_, recv, cid, invert) = self.cmp_exact_or_final_instanceof_inner(cond)?;
            return invert.then_some((recv, cid));
        }
        None
    }

    pub(in crate::ir_lower) fn fuse_final_instanceof_sites(
        &self,
        use_count: &[u32],
        deopt_named: &[bool],
        fused_cmp: &mut [bool],
    ) {
        let nb = self.schedule.blocks.len();
        let can_fuse_cond = |id: NodeId, blk: usize| {
            let i = id as usize;
            use_count.get(i).copied().unwrap_or(0) == 1
                && !deopt_named.get(i).copied().unwrap_or(true)
                && self.schedule.node_to_block.get(i).copied() == Some(blk)
        };
        for (b_idx, blk) in self.schedule.blocks.iter().enumerate() {
            if b_idx >= nb {
                continue;
            }
            if let Some(tid) = blk.terminator {
                if let Some(tn) = self.graph.nodes.get(tid as usize) {
                    if tn.op == Op::If && tn.inputs.len() >= 2 {
                        let cond = tn.inputs[1];
                        if let Some(cn) = self.graph.nodes.get(cond as usize) {
                            if self
                                .exact_or_final_instanceof_info(&cn.op, &cn.inputs)
                                .is_some()
                                && !fused_cmp.get(cond as usize).copied().unwrap_or(true)
                                && can_fuse_cond(cond, b_idx)
                            {
                                fused_cmp[cond as usize] = true;
                            } else if can_fuse_cond(cond, b_idx) {
                                if let Some((inst_id, _, _, _)) =
                                    self.cmp_exact_or_final_instanceof_inner(cn)
                                {
                                    if !fused_cmp.get(inst_id as usize).copied().unwrap_or(true)
                                        && can_fuse_cond(inst_id, b_idx)
                                    {
                                        fused_cmp[cond as usize] = true;
                                        fused_cmp[inst_id as usize] = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for &nid in &blk.nodes {
                let Some(gn) = self.graph.nodes.get(nid as usize) else {
                    continue;
                };
                if !matches!(gn.op, Op::Guard { .. })
                    || gn.inputs.len() < 2
                    || self.implicit_throw_plans.contains_key(&nid)
                    || self.check_elision.guard_elided(nid)
                {
                    continue;
                }
                let cond = gn.inputs[1];
                let Some(cn) = self.graph.nodes.get(cond as usize) else {
                    continue;
                };
                if self
                    .exact_or_final_instanceof_info(&cn.op, &cn.inputs)
                    .is_some()
                    && !fused_cmp.get(cond as usize).copied().unwrap_or(true)
                    && can_fuse_cond(cond, b_idx)
                {
                    fused_cmp[cond as usize] = true;
                } else if can_fuse_cond(cond, b_idx) {
                    if let Some((inst_id, _, _, invert)) =
                        self.cmp_exact_or_final_instanceof_inner(cn)
                    {
                        if !invert
                            && !fused_cmp.get(inst_id as usize).copied().unwrap_or(true)
                            && can_fuse_cond(inst_id, b_idx)
                        {
                            fused_cmp[cond as usize] = true;
                            fused_cmp[inst_id as usize] = true;
                        }
                    }
                }
            }
        }
    }

    pub(in crate::ir_lower) fn fused_final_instanceof_cmp_info(
        &self,
        cmp_id: NodeId,
    ) -> Option<(NodeId, u32, bool)> {
        if !self
            .fused_cmp
            .get(cmp_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        let cn = self.graph.nodes.get(cmp_id as usize)?;
        let (inst_id, recv, cid, invert) = self.cmp_exact_or_final_instanceof_inner(cn)?;
        if !self
            .fused_cmp
            .get(inst_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }

        Some((recv, cid, invert))
    }

    pub(in crate::ir_lower) fn fused_guard_exact_class_info(
        &self,
        cond_id: NodeId,
    ) -> Option<(u32, NodeId)> {
        if !self
            .fused_cmp
            .get(cond_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        let cn = self.graph.nodes.get(cond_id as usize)?;
        match cn.op {
            Op::ExactClassIs { class_id } if class_id != 0 && cn.inputs.len() == 1 => {
                Some((class_id, cn.inputs[0]))
            }
            Op::InstanceOf { .. } if cn.inputs.len() >= 3 => self
                .final_or_cha_leaf_instanceof_class_id(&cn.op)
                .map(|cid| (cid, cn.inputs[2])),
            Op::Cmp(_) => {
                let (recv, cid, invert) = self.fused_final_instanceof_cmp_info(cond_id)?;
                (!invert).then_some((cid, recv))
            }
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn fused_guard_class_init_test(
        &self,
        cond_id: NodeId,
    ) -> Option<(usize, u8)> {
        if !self
            .fused_cmp
            .get(cond_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        match self.graph.nodes.get(cond_id as usize)?.op {
            Op::ClassInitTest {
                state_addr,
                initialized,
            } => Some((state_addr, initialized)),
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn emit_cmp_byte_abs_imm8(&mut self, addr: usize, imm: u8) {
        const LEN: usize = 7;
        // Cast: buffer base plus a non-negative offset.
        let here = self.buf.as_ptr() as usize + self.buf.pos();
        if let Some(disp) = rip_disp32(here, LEN, addr) {
            self.buf.emit(&[0x80, 0x3D]); // CMP BYTE PTR [rip + disp32], imm8
            self.buf.emit(&disp.to_le_bytes());
            self.buf.emit_byte(imm);
        } else {
            self.emit_mov_reg_imm64(R11, addr as u64);
            self.buf.emit(&[0x41, 0x80, 0x3B, imm]); // CMP BYTE PTR [R11], imm8
        }
    }

    pub(in crate::ir_lower) fn note_checkcast_compact_proven(&mut self, _id: NodeId, _obj: NodeId, _cid: u32) {
        // A checkcast proves the class, not the layout: native allocators build
        // legacy-layout instances of compact classes (see `exact_class_compact_proven`).
    }

    pub(in crate::ir_lower) fn class_is_final_or_cha_leaf(&self, cid: u32) -> bool {
        cid != 0
            && (self.graph.final_classes.contains(&cid)
                || self.cha_leaf_classes.contains(&cid)
                || self.graph.cha_leaf_classes.contains(&cid))
    }

    pub(in crate::ir_lower) fn exact_ref_array_component_class(&self, arr: NodeId) -> Option<u32> {
        let node = self.graph.nodes.get(arr as usize)?;
        match node.op {
            Op::NewArray {
                element_type: 0,
                component_class_id,
            } if component_class_id != 0 => Some(component_class_id),
            Op::IndyRootRef { slot_addr } => {
                let arr_cid = self
                    .graph
                    .const_ref_meta
                    .get(&slot_addr)
                    .and_then(|m| m.exact_class_id)?;
                self.graph
                    .exact_array_components
                    .get(&arr_cid)
                    .copied()
                    .or_else(|| crate::ir_lower::typecheck_array_component(&self.direct_helpers, arr_cid))
            }
            Op::LoadStatic {
                class_id,
                field_index,
                ..
            } => {
                let arr_cid = self.graph.const_ref_meta.values().find_map(|m| {
                    (m.static_field == Some((class_id, field_index)))
                        .then_some(m.exact_class_id)
                        .flatten()
                })?;
                self.graph
                    .exact_array_components
                    .get(&arr_cid)
                    .copied()
                    .or_else(|| crate::ir_lower::typecheck_array_component(&self.direct_helpers, arr_cid))
            }
            _ => None,
        }
    }

    /// Exact component class ID when `val` is a `MemKind::Ref` element loaded
    /// from an exact reference array whose component class is `final` or a CHA
    /// leaf. Does NOT prove `val` is non-null.
    pub(in crate::ir_lower) fn array_load_exact_elem_class(&self, val: NodeId) -> Option<u32> {
        let node = self.graph.nodes.get(val as usize)?;
        if node.op != Op::ArrayLoad(MemKind::Ref) {
            return None;
        }
        let arr = *node.inputs.get(2)?;
        let comp = self.exact_ref_array_component_class(arr)?;
        self.class_is_final_or_cha_leaf(comp).then_some(comp)
    }

    pub(in crate::ir_lower) fn exact_class_of_static_or_indy(&self, op: &Op) -> Option<u32> {
        match *op {
            Op::IndyRootRef { slot_addr } => self
                .graph
                .const_ref_meta
                .get(&slot_addr)
                .and_then(|m| m.exact_class_id)
                .filter(|&cid| cid != 0),
            Op::LoadStatic {
                class_id,
                field_index,
                ..
            } => self
                .graph
                .const_ref_meta
                .values()
                .find_map(|m| {
                    (m.static_field == Some((class_id, field_index)))
                        .then_some(m.exact_class_id)
                        .flatten()
                })
                .filter(|&cid| cid != 0)
                .or_else(|| {
                    vh_const_ref_facts(&self.direct_helpers, class_id, field_index as usize)
                        .filter(|f| {
                            !f.unchecked && self.class_is_final_or_cha_leaf(f.type_class_id)
                        })
                        .map(|f| f.type_class_id)
                }),
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn exact_class_if_non_null_inner(
        &self,
        val: NodeId,
        block: usize,
        visiting: &mut Vec<NodeId>,
        hypotheses: &mut Vec<(NodeId, u32)>,
    ) -> Option<u32> {
        if val == NO_NODE || visiting.len() + hypotheses.len() >= 16 {
            return None;
        }
        if let Some(&(_, cid)) = hypotheses.iter().find(|&&(phi, _)| phi == val) {
            return Some(cid);
        }
        if visiting.contains(&val) {
            return None;
        }
        if let Some(cid) = self.dominating_exact_class(val, block) {
            return Some(cid);
        }
        let canon = self.field_proof_canon(val);
        if let Some(&(_, cid)) = self
            .checkcast_null_or_exact_proven
            .iter()
            .find(|&&(n, _)| n == val || n == canon)
        {
            return Some(cid);
        }
        if let Some(cid) = self
            .array_load_exact_elem_class(val)
            .or_else(|| (canon != val).then(|| self.array_load_exact_elem_class(canon)).flatten())
        {
            return Some(cid);
        }
        let node = self.graph.nodes.get(val as usize)?;
        match node.op {
            Op::IndyRootRef { .. } | Op::LoadStatic { .. } => {
                self.exact_class_of_static_or_indy(&node.op)
            }
            Op::New { class_id, .. } if class_id != 0 => Some(class_id),
            Op::CheckCast {
                name_ptr, name_len, ..
            } if name_ptr != 0 && name_len != 0 => {
                let ptr = name_ptr as *const u8;
                if let Some(cid) = crate::typecheck_target_for_site(ptr).filter(|&id| id != 0) {
                    // SAFETY: `typecheck_target_for_site` succeeded on an interned name.
                    if unsafe { *ptr } != b'[' && self.class_is_final_or_cha_leaf(cid) {
                        return Some(cid);
                    }
                }
                let &inp = node.inputs.get(2)?;
                visiting.push(val);
                let res = self.exact_class_if_non_null_inner(inp, block, visiting, hypotheses);
                visiting.pop();
                res
            }
            Op::Load(MemKind::Ref) if node.inputs.len() >= 4 => {
                let recv = node.inputs[2];
                let idx_nid = node.inputs[3];
                let Some(Op::Const(field_idx)) =
                    self.graph.nodes.get(idx_nid as usize).map(|n| &n.op)
                else {
                    return None;
                };
                if *field_idx < 0 {
                    return None;
                }
                visiting.push(val);
                let recv_cid =
                    self.exact_class_if_non_null_inner(recv, block, visiting, hypotheses);
                visiting.pop();
                let base_cid = recv_cid.or_else(|| self.graph.field_decl_class.get(&val).copied())?;
                if let Some(facts) =
                    vh_const_ref_facts(&self.direct_helpers, base_cid, *field_idx as usize)
                {
                    if !facts.unchecked && self.class_is_final_or_cha_leaf(facts.type_class_id) {
                        return Some(facts.type_class_id);
                    }
                }
                instance_field_type_class_id(&self.direct_helpers, base_cid, *field_idx as usize)
                    .and_then(|(cid, is_final)| {
                        (is_final || self.class_is_final_or_cha_leaf(cid)).then_some(cid)
                    })
            }
            Op::Phi if node.ty == IrType::Ref && node.inputs.len() >= 2 => {
                let is_null_const = |nid: NodeId| {
                    nid != NO_NODE
                        && self
                            .graph
                            .nodes
                            .get(nid as usize)
                            .is_some_and(|n| matches!(n.op, Op::Const(0)))
                };
                visiting.push(val);
                let mut seed_cid = None;
                for &inp in &node.inputs[1..] {
                    if inp == NO_NODE || inp == val || is_null_const(inp) {
                        continue;
                    }
                    if let Some(cid) =
                        self.exact_class_if_non_null_inner(inp, block, visiting, hypotheses)
                    {
                        seed_cid = Some(cid);
                        break;
                    }
                }
                visiting.pop();
                let seed = seed_cid?;
                hypotheses.push((val, seed));
                let mut verify_visiting = Vec::new();
                let mut all_match = true;
                for &inp in &node.inputs[1..] {
                    if inp == NO_NODE || inp == val || is_null_const(inp) {
                        continue;
                    }
                    if self.exact_class_if_non_null_inner(
                        inp,
                        block,
                        &mut verify_visiting,
                        hypotheses,
                    ) != Some(seed)
                    {
                        all_match = false;
                        break;
                    }
                }
                hypotheses.pop();
                all_match.then_some(seed)
            }
            _ => None,
        }
    }

    pub(in crate::ir_lower) fn exact_class_if_non_null(
        &self,
        val: NodeId,
        block: usize,
    ) -> Option<u32> {
        let mut visiting = Vec::new();
        let mut hypotheses = Vec::new();
        self.exact_class_if_non_null_inner(val, block, &mut visiting, &mut hypotheses)
    }

    pub(in crate::ir_lower) fn emit_exact_class_is_to(
        &mut self,
        slot: i32,
        recv: NodeId,
        class_id: u32,
    ) {
        let null_done = if self.value_known_non_null_at(recv, self.cur_lower_block) {
            self.gp_load_value(RAX, recv);
            None
        } else {
            self.gp_load_value(RAX, recv);
            self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
            Some(self.emit_jcc_rel32(0x84)) // JZ done: RAX == 0
        };
        const _: () = assert!(cratonvm_types::KIND_TAGS_BYTE_OFFSET <= 127);
        self.buf.emit(&[
            0xF6,
            0x40,
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
            cratonvm_types::KIND_TAG_BYTE_MASK,
        ]);
        let not_plain = self.emit_jcc_rel32(0x85); // JNE miss
        self.buf.emit(&[0x81, 0x78, 0x00]); // CMP DWORD [RAX+0], class_id
        self.buf.emit(&class_id.to_le_bytes());
        let wrong_class = self.emit_jcc_rel32(0x85); // JNE miss
        self.buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // MOV EAX, 1
        let hit_done = self.emit_jmp_rel32();
        self.patch_rel32_to_here(not_plain);
        self.patch_rel32_to_here(wrong_class);
        self.buf.emit(&[0x31, 0xC0]); // XOR EAX, EAX
        if let Some(p) = null_done {
            self.patch_rel32_to_here(p);
        }
        self.patch_rel32_to_here(hit_done);
        if let Some(dst) = self.integer_result_gpr(IrType::Int, slot) {
            if dst != RAX {
                self.emit_mov_reg_reg64(dst, RAX);
            }
            self.publish_integer_result(dst, slot);
        } else {
            self.store_rax(slot);
        }
    }

    pub(in crate::ir_lower) fn emit_class_word_of_to(&mut self, slot: i32, recv: NodeId) {
        let id = self.cur_def.unwrap_or(NO_NODE);
        const _: () = assert!(cratonvm_types::KIND_TAGS_BYTE_OFFSET <= 127);
        let direct_result = self.integer_result_gpr(IrType::Int, slot);
        let non_null = self.value_known_non_null_at(recv, self.cur_lower_block);
        let src_gpr = if !self.carry_names(recv) {
            self.resident_gpr(recv).filter(|&r| {
                let low = r & 7;
                low != 4 && low != 5
            })
        } else {
            None
        };
        let dst = direct_result.unwrap_or_else(|| match src_gpr {
            Some(s) if s != RAX => RAX,
            _ => RCX,
        });
        let base = match src_gpr {
            Some(s) if s != dst => s,
            _ => {
                self.gp_load_value(RAX, recv);
                RAX
            }
        };
        if dst == RCX {
            self.note_rcx_written();
        }
        // XOR dst32, dst32
        if dst >= 8 {
            self.buf
                .emit(&[0x45, 0x31, 0xC0 | ((dst & 7) << 3) | (dst & 7)]);
        } else {
            self.buf
                .emit(&[0x31, 0xC0 | ((dst & 7) << 3) | (dst & 7)]);
        }
        let je_disp_pos = if non_null {
            None
        } else {
            // TEST base, base
            let rex_test = 0x48 | if base >= 8 { 0x05 } else { 0 };
            self.buf
                .emit(&[rex_test, 0x85, 0xC0 | ((base & 7) << 3) | (base & 7)]);
            self.buf.emit(&[0x74, 0x00]); // JE done
            Some(self.buf.pos() - 1)
        };
        // TEST BYTE PTR [base + KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK
        if base >= 8 {
            self.buf.emit(&[
                0x41,
                0xF6,
                0x40 | (base & 7),
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                cratonvm_types::KIND_TAG_BYTE_MASK,
            ]);
        } else {
            self.buf.emit(&[
                0xF6,
                0x40 | (base & 7),
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                cratonvm_types::KIND_TAG_BYTE_MASK,
            ]);
        }
        self.buf.emit(&[0x75, 0x00]); // JNE done
        let jne_disp_pos = self.buf.pos() - 1;
        // MOV dst32, DWORD PTR [base]
        let rex_mov = if dst >= 8 { 0x04 } else { 0 } | if base >= 8 { 0x01 } else { 0 };
        if rex_mov != 0 {
            self.buf.emit_byte(0x40 | rex_mov);
        }
        self.buf.emit(&[0x8B, ((dst & 7) << 3) | (base & 7)]);
        let done_pos = self.buf.pos();
        if let Some(p) = je_disp_pos {
            if let Ok(je_rel) = u8::try_from(done_pos - (p + 1)) {
                let _ = self.buf.try_patch_byte(p, je_rel);
            }
        }
        if let Ok(jne_rel) = u8::try_from(done_pos - (jne_disp_pos + 1)) {
            let _ = self.buf.try_patch_byte(jne_disp_pos, jne_rel);
        }
        if direct_result.is_some() {
            self.publish_integer_result(dst, slot);
        } else if dst == RAX {
            self.store_rax(slot);
        } else {
            let needs_rax = id == NO_NODE
                || self.poisons_int_def(id)
                || self.tail_carry.is_some_and(|(p, _, _)| p == id)
                || self.carry_of.get(id as usize).copied().flatten().is_some();
            if id != NO_NODE
                && self.home_dropped.get(id as usize).copied().unwrap_or(false)
                && !needs_rax
            {
                self.store_rax(slot);
            } else if needs_rax {
                self.emit_mov_reg_reg64(RAX, dst);
                self.store_rax(slot);
            } else {
                self.store_abi_reg(dst, slot);
                if id != NO_NODE && self.home_offset_of(id) == Some(slot) {
                    if let Some(cell) = self.own_home_written.get_mut(id as usize) {
                        *cell = slot;
                    }
                }
                if self.rax_home_mirror.is_some_and(|(_, home, _, _)| home == slot) {
                    self.rax_home_mirror = None;
                }
            }
        }
    }

    pub(in crate::ir_lower) fn finish_array_load_result(
        &mut self,
        kind: MemKind,
        slot: i32,
        direct_result: Option<u8>,
    ) {
        let wrote_home = !self.cur_def_home_dropped()
            && !self.cur_def.is_some_and(|id| self.is_cold_spill_only(id));
        if let Some(dst) = direct_result {
            self.publish_integer_result(dst, slot);
            if matches!(kind, MemKind::Ref) && wrote_home {
                self.ref_def_home_stores += 1;
            }
            return;
        }
        if matches!(kind, MemKind::Ref) && self.ref_residency_on {
            if let Some(dst) = self.reference_result_gpr(slot) {
                self.emit_mov_reg_reg64(dst, RAX);
                self.publish_integer_result(dst, slot);
                if wrote_home {
                    self.ref_def_home_stores += 1;
                }
                return;
            }
        }
        self.store_rax(slot);
    }

    pub(in crate::ir_lower) fn exact_class_compact_proven(&self, _cid: u32, _block: usize) -> bool {
        // Class-level compactness is unsound: native/synthetic allocators
        // (e.g. create_method_object, ModuleDescriptor) can allocate legacy
        // 16-byte-cell instances without GC_FLAG_COMPACT even when
        // compact_field_count > 0 and layout_replace_epoch == 0.
        false
    }

    pub(in crate::ir_lower) fn note_exact_class_compact_proven(
        &mut self,
        recv: NodeId,
        cid: u32,
        block: usize,
    ) {
        if !self.exact_class_compact_proven(cid, block) {
            return;
        }
        if !self.compact_proven.contains(&(recv, block)) {
            self.compact_proven.push((recv, block));
        }
        let canon = self.field_proof_canon(recv);
        if canon != recv && !self.compact_proven.contains(&(canon, block)) {
            self.compact_proven.push((canon, block));
        }
    }
}

mod index_and_phi_opt;
#[allow(unused_imports)]
pub(in crate::ir_lower) use index_and_phi_opt::*;


#[cfg(all(test, target_arch = "x86_64"))]
#[path = "w2_exact_class_compact_tests.rs"]
mod w2_exact_class_compact_tests;
