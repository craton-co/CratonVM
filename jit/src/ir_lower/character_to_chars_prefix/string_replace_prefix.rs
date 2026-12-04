// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// Guarded inline prefix for `String.replace(CC)`, `StringLatin1.replace([BCC)`,
    /// 1-byte `String.replace(CharSequence, CharSequence)`, and `String.concat(String)`.
    pub(in crate::ir_lower) fn try_emit_ir_string_replace_concat_prefix(
        &mut self,
        id: NodeId,
        info: &JitInvokeInfo,
        kind: crate::IrStringSearchKind,
        layout: crate::StringFieldLayout,
    ) {
        use crate::x64::concat_emit as ce;
        use crate::IrStringSearchKind as K;
        if !kind.admits_invoke_kind(info.invoke_kind)
            || !layout.has_coder
            || layout.string_class_id == 0
        {
            self.note_string_prefix_declined(
                id,
                info,
                &format!(
                    "invoke_kind={} has_coder={} string_class_id={}",
                    info.invoke_kind, layout.has_coder, layout.string_class_id
                ),
            );
            return;
        }
        if crate::x64::narrow_oops_block_inline_fields() {
            self.note_string_prefix_declined(id, info, "narrow oops / armed ZGC barrier");
            return;
        }
        let graph = self.graph;
        let Some(node) = graph.nodes.get(id as usize) else {
            return;
        };
        if node.inputs.len() != 3 + kind.num_params() || node.ty != IrType::Ref {
            self.note_string_prefix_declined(
                id,
                info,
                &format!("node shape: {} inputs, ty {:?}", node.inputs.len(), node.ty),
            );
            return;
        }
        if node.inputs[2..].iter().any(|&i| self.carry_names(i)) {
            self.note_string_prefix_declined(id, info, "an operand is a live carry");
            return;
        }
        if self.carry_of.get(id as usize).copied().flatten().is_some()
            || self.home_dropped.get(id as usize).copied().unwrap_or(false)
        {
            self.note_string_prefix_declined(id, info, "a carried or dropped result home");
            return;
        }
        let Ok(slot) = self.planned_slot_off(id) else {
            self.note_string_prefix_declined(id, info, "no result home");
            return;
        };
        let site = match self.rx27_chars_site(layout) {
            Ok(site) => site,
            Err(why) => {
                self.note_string_prefix_declined(id, info, why);
                return;
            }
        };
        self.note_rcx_written();
        let mut decline: Vec<usize> = Vec::new();
        if let Some(p) = self.emit_rejoining_layout_epoch_guard_if_unproven() {
            decline.push(p);
        }

        match kind {
            K::ReplaceChar => {
                let (recv, old_c, new_c) = (node.inputs[2], node.inputs[3], node.inputs[4]);
                self.gp_load_value(RAX, recv);
                self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_cmp_class_id(RAX, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));
                self.gp_load_value(R10, old_c);
                self.gp_load_value(R9, new_c);
                self.emit_str_value_and_coder(&layout, RAX, RCX, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));
                ce::emit_ir_latin1_replace_char(&mut self.buf, &site, &mut decline, false);
            }
            K::Latin1ReplaceChar => {
                let (val, old_c, new_c) = (node.inputs[2], node.inputs[3], node.inputs[4]);
                self.gp_load_value(RCX, val);
                self.gp_load_value(R10, old_c);
                self.gp_load_value(R9, new_c);
                ce::emit_ir_latin1_replace_char(&mut self.buf, &site, &mut decline, true);
            }
            K::ReplaceCharSeq => {
                let (recv, target, repl) = (node.inputs[2], node.inputs[3], node.inputs[4]);
                self.gp_load_value(RAX, recv);
                self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_cmp_class_id(RAX, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));

                // Screen target as non-null plain String, LATIN1, length == 1 -> R10D.
                self.gp_load_value(R11, target);
                self.buf.emit(&[0x4D, 0x85, 0xDB]); // TEST R11, R11
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_test_mem8(
                    R11,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                    cratonvm_types::KIND_TAG_BYTE_MASK,
                );
                decline.push(self.emit_jcc_rel32(0x85));
                self.emit_str_cmp_class_id(R11, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));
                self.emit_str_value_and_coder(&layout, R11, R10, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));
                ce::emit_ir_latin1_len1_char(&mut self.buf, &site, R10, &mut decline);

                // Screen replacement as non-null plain String, LATIN1, length == 1 -> R9D.
                self.gp_load_value(R11, repl);
                self.buf.emit(&[0x4D, 0x85, 0xDB]); // TEST R11, R11
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_test_mem8(
                    R11,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                    cratonvm_types::KIND_TAG_BYTE_MASK,
                );
                decline.push(self.emit_jcc_rel32(0x85));
                self.emit_str_cmp_class_id(R11, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));
                self.emit_str_value_and_coder(&layout, R11, R9, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));
                ce::emit_ir_latin1_len1_char(&mut self.buf, &site, R9, &mut decline);

                self.emit_str_value_and_coder(&layout, RAX, RCX, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));
                ce::emit_ir_latin1_replace_char(&mut self.buf, &site, &mut decline, false);
            }
            K::StringConcat => {
                let (recv, arg) = (node.inputs[2], node.inputs[3]);
                self.gp_load_value(RAX, recv);
                self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_cmp_class_id(RAX, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));

                self.gp_load_value(R11, arg);
                self.buf.emit(&[0x4D, 0x85, 0xDB]); // TEST R11, R11
                decline.push(self.emit_jcc_rel32(0x84));
                self.emit_str_cmp_class_id(R11, layout.string_class_id);
                decline.push(self.emit_jcc_rel32(0x85));
                self.emit_str_value_and_coder(&layout, R11, R10, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));

                self.emit_str_value_and_coder(&layout, RAX, RCX, Some(RDX));
                self.buf.emit(&[0x85, 0xD2]); // TEST EDX, EDX
                decline.push(self.emit_jcc_rel32(0x85));
                ce::emit_ir_latin1_concat(&mut self.buf, &site, &mut decline);
            }
            _ => return,
        }

        self.emit_integer_value_of_result_store(id, Some(slot));
        crate::ir_evidence::note(crate::ir_evidence::Transform::ScalarIntrinsic);
        let hit = self.emit_jmp_rel32();
        for p in decline {
            self.patch_rel32_to_here(p);
        }
        self.call_prefix_join = Some(hit);
    }


    #[allow(clippy::too_many_arguments)]
    pub(in crate::ir_lower) fn emit_g1_ir_ref_putfield(
        &mut self,
        pc: usize,
        base: NodeId,
        value: NodeId,
        field_index: i64,
        c_off: u32,
        c_is_ref: bool,
        type_tag: u8,
        fresh_receiver: bool,
    ) -> bool {
        if !c_is_ref || !matches!(type_tag, b'L' | b'[') {
            crate::metrics::note_ir_ref_store_decline(5);
            return false;
        }
        let trusted_oop_receiver = crate::x64::trusted_oop_receiver_getfield_enabled()
            && self.graph.nodes[base as usize].ty == IrType::Ref;
        if !trusted_oop_receiver && self.read_bounds_addr == 0 {
            crate::metrics::note_ir_ref_store_decline(6);
            return false;
        }
        let saved_gen_tlab = self.block_cse_snapshot_gen_tlab();
        let pos_before = self.buf.as_ptr() as usize + self.buf.pos();
        let cell_off = c_off as i32; // absolute compact displacement
        let mut to_helper: Vec<usize> = Vec::new();
        // JIT round 25 (item 4 wave 2): under the proven-receiver switch, the
        // shared field guard for the epoch (as `emit_inline_prim_putfield`),
        // and the compact test dropped when a proof covers the receiver, or
        // put down as the deopting guard where the site may establish one.
        let store_may_deopt = !store_receiver_cannot_be_null(self.graph, base);
        let mut epoch_rejoins = false;
        if self.proven_fields_on {
            let epoch = self.emit_field_layout_guard(base, pc, store_may_deopt);
            epoch_rejoins = epoch.is_some();
            to_helper.extend(epoch);
        } else {
            to_helper.extend(self.emit_rejoining_layout_epoch_guard_if_unproven());
        }
        let proven_mode = if self.proven_fields_on && trusted_oop_receiver {
            self.proven_receiver_mode(base, pc, store_may_deopt)
        } else {
            None
        };
        // RAX: the receiver, already null-checked by the caller.
        if !trusted_oop_receiver {
            self.pending_putfield_rdx = None;
            if let Some((_, off)) = self.pending_rdx_unspilled.take() {
                self.store_abi_reg(RDX, off);
            }
            self.emit_receiver_align_and_containment(&mut to_helper);
        }
        let mut g1_preloaded_rdx = self.pending_putfield_rdx.take();
        match proven_mode {
            Some(ProvenReceiverMode::Proven) => {
                self.proven_field_census.ref_store_proven += 1;
            }
            Some(ProvenReceiverMode::Establish) => {
                // No rejoining edge ahead (predicted): the caller's null check
                // deopts, the receiver is trusted, the epoch guard deopts.
                self.emit_compact_receiver_trap(base, pc, !epoch_rejoins);
                self.proven_field_census.store_establish += 1;
            }
            None => {
                // Compact receiver only.
                self.buf.emit(&[0xF6, 0x80]); // TEST byte [RAX + disp32], imm8
                self.buf
                    .emit(&(cratonvm_types::GC_FLAGS_BYTE_OFFSET as i32).to_le_bytes());
                self.buf.emit_byte(cratonvm_types::GC_FLAG_COMPACT);
                to_helper.push(self.emit_jcc_rel32(0x84)); // JZ -> helper
            }
        }
        // g1put: the gated form (see the doc above), only with both of its
        // addresses wired.
        let gated = ir_g1_gated_ref_store_enabled()
            && self.satb_pre_gate != 0
            && self.g1_post_write_barrier != 0;
        let defer_g1 =
            self.mir_mode == MirMode::Off && !crate::x64::ir_ref_store_trace_enabled();
        let value_is_null = matches!(
            self.graph.nodes.get(value as usize).map(|n| &n.op),
            Some(Op::Const(0))
        );
        let g1_geom = crate::ir_g1_edge_filter::g1_edge_filter_geom(&self.direct_helpers);
        let eden_fresh = fresh_receiver
            && gated
            && g1_geom
                .as_ref()
                .and_then(crate::ir_g1_edge_filter::g1_owned_young)
                .is_some()
            && self
                .cur_def
                .is_some_and(|d| self.g1_eden_fresh_stores.contains(&d));
        let mut satb_check: Option<usize> = None;
        let mut satb_resume = self.buf.pos();
        let mut cross_region: Vec<usize> = Vec::new();
        if defer_g1 {
            if !fresh_receiver {
                if gated {
                    self.emit_ir_satb_pre_cmp(self.satb_pre_gate, true);
                    satb_check = Some(self.emit_jcc_rel32(0x85)); // JNE -> cold SATB check
                    satb_resume = self.buf.pos();
                    self.note_rcx_written();
                    self.rcx_twin.take();
                } else {
                    self.buf.emit(&[0x48, 0x8B, 0x88]); // MOV RCX, [RAX + disp32]
                    self.buf.emit(&cell_off.to_le_bytes());
                    self.buf.emit(&[0x48, 0x85, 0xC9]); // TEST RCX, RCX
                    to_helper.push(self.emit_jcc_rel32(0x85)); // JNZ -> helper
                }
            }
            if value_is_null {
                self.buf.emit(&[0x48, 0xC7, 0x80]); // MOV qword [RAX + disp32], 0
                self.buf.emit(&cell_off.to_le_bytes());
                self.buf.emit(&0i32.to_le_bytes());
            } else {
                if g1_preloaded_rdx.take() != Some(value) {
                    self.gp_load_value(RDX, value);
                }
                self.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + disp32], RDX
                self.buf.emit(&cell_off.to_le_bytes());
                if !eden_fresh {
                    let skip_null = self.opcost_value_known_nonnull(value);
                    if let Some(ref g) = g1_geom {
                        if gated {
                            let screen =
                                crate::ir_g1_edge_filter::g1_post_screen_bytes(g, skip_null);
                            let at = self.buf.pos();
                            self.buf.emit(&screen.bytes);
                            for d in screen.done {
                                self.patch_rel32_to_here(at + d);
                            }
                            cross_region.extend(screen.cross.into_iter().map(|c| at + c));
                        } else {
                            let mut plain_done: Vec<usize> = Vec::new();
                            if !skip_null {
                                self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
                                plain_done.push(self.emit_jcc_rel32(0x84));
                            }
                            let aligned = g.arena_base & ((1usize << g.region_shift) - 1) == 0;
                            if aligned {
                                self.buf.emit(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
                                self.buf.emit(&[0x48, 0x31, 0xC1]); // XOR RCX, RAX
                                self.buf.emit(&[0x48, 0xC1, 0xE9, g.region_shift]);
                            } else {
                                self.emit_mov_reg_imm64(R9, g.arena_base as u64);
                                self.buf.emit(&[0x48, 0x89, 0xC1]);
                                self.buf.emit(&[0x4C, 0x29, 0xC9]);
                                self.buf.emit(&[0x49, 0x89, 0xD2]);
                                self.buf.emit(&[0x4D, 0x29, 0xCA]);
                                self.buf.emit(&[0x4C, 0x31, 0xD1]);
                                self.buf.emit(&[0x48, 0xC1, 0xE9, g.region_shift]);
                            }
                            to_helper.push(self.emit_jcc_rel32(0x85)); // JNZ -> helper
                            for d in plain_done {
                                self.patch_rel32_to_here(d);
                            }
                        }
                    } else {
                        let mut plain_done: Vec<usize> = Vec::new();
                        if !skip_null {
                            self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
                            plain_done.push(self.emit_jcc_rel32(0x84));
                        }
                        self.emit_mov_reg_imm64(R11, self.g1_barrier_addr as u64);
                        self.buf.emit(&[0x4D, 0x8B, 0x8B]);
                        self.buf.emit(&G1B_ARENA_BASE.to_le_bytes());
                        self.buf.emit(&[0x48, 0x89, 0xC1]);
                        self.buf.emit(&[0x4C, 0x29, 0xC9]);
                        self.buf.emit(&[0x49, 0x89, 0xD2]);
                        self.buf.emit(&[0x4D, 0x29, 0xCA]);
                        self.buf.emit(&[0x4C, 0x31, 0xD1]);
                        self.buf.emit(&[0x49, 0x23, 0x8B]);
                        self.buf.emit(&G1B_REGION_MASK.to_le_bytes());
                        if gated {
                            if let Some((bytes, skips)) =
                                crate::x64::g1_young_holder_skip_bytes(RCX, Some(R10), R11)
                            {
                                plain_done.push(self.emit_jcc_rel32(0x84));
                                let at = self.buf.pos();
                                self.buf.emit(&bytes);
                                cross_region.push(self.emit_jmp_rel32());
                                for s in skips {
                                    self.patch_rel32_to_here(at + s);
                                }
                            } else {
                                cross_region.push(self.emit_jcc_rel32(0x85));
                            }
                        } else {
                            to_helper.push(self.emit_jcc_rel32(0x85));
                        }
                        for d in plain_done {
                            self.patch_rel32_to_here(d);
                        }
                    }
                }
            }
            let (kept_mask, lazy_spills, cold_ref_reloads) = self.collect_kept_ref_state(None);
            let lazy_base = self
                .cur_def
                .and_then(|d| self.lazy_new_ref_sites.get(&d))
                .is_some_and(|vs| vs.contains(&base));
            let base_slot = if lazy_base {
                self.planned_slot_off(base)
                    .unwrap_or_else(|_| self.slot_of(base))
            } else {
                self.slot_of(base)
            };
            let lazy_val = self
                .cur_def
                .and_then(|d| self.lazy_new_ref_sites.get(&d))
                .is_some_and(|vs| vs.contains(&value));
            let value_slot = if lazy_val {
                self.planned_slot_off(value)
                    .unwrap_or_else(|_| self.slot_of(value))
            } else {
                self.slot_of(value)
            };
            let rdx_spill_off = self
                .pending_rdx_unspilled
                .take()
                .filter(|&(nid, _)| nid == value)
                .map(|(_, s)| s);
            let pos_after = self.buf.as_ptr() as usize + self.buf.pos();
            let satb_rip_ok = fresh_receiver
                || (gated
                    && crate::ir_lower::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(
                        pos_before,
                        self.satb_pre_gate,
                    )
                    .is_some()
                    && crate::ir_lower::promoted_pending_mark::zgc_pre_byte_cmp_rip_bytes(
                        pos_after,
                        self.satb_pre_gate,
                    )
                    .is_some());
            let can_reload =
                self.peek_tlab_thread_tls_disp() != 0 || self.shadow_thread_slot_off > 0;
            let needs_cold_reload = satb_check.is_some() || !to_helper.is_empty();
            let preserve_gen = saved_gen_tlab.0
                && trusted_oop_receiver
                && proven_mode.is_some()
                && (eden_fresh || value_is_null)
                && cross_region.is_empty()
                && satb_rip_ok
                && (!needs_cold_reload || can_reload);
            let tls_disp = self.peek_tlab_thread_tls_disp();
            let reload_r10 = preserve_gen.then_some((tls_disp, self.shadow_thread_slot_off));
            let reload_r9 = (preserve_gen && saved_gen_tlab.2).then_some(self.tlab_cursor_off);
            if satb_check.is_some() || !cross_region.is_empty() || !to_helper.is_empty() {
                self.deferred_putfield_tails.push(DeferredPutfieldTail::G1 {
                    satb_check,
                    satb_resume,
                    already_stored: true,
                    cross_region,
                    to_helper,
                    cell_off,
                    base_slot,
                    field_index,
                    value_slot,
                    done: self.buf.pos(),
                    lazy_spills,
                    cold_ref_reloads,
                    rdx_spill_off,
                    restore_gen_tlab_r10: reload_r10,
                    restore_gen_cursor_r9: reload_r9,
                });
            }
            self.note_kept_ref_residency(kept_mask);
            self.block_cse_finish_gen_tlab_after_store(saved_gen_tlab, preserve_gen, preserve_gen);
            crate::metrics::note_ir_ref_store_gated();
            return true;
        }
        if let Some((_, off)) = self.pending_rdx_unspilled.take() {
            self.store_abi_reg(RDX, off);
        }
        if !fresh_receiver {
            // g1put: no mark running -> the old value does not matter.
            let mut no_satb: Option<usize> = None;
            if gated {
                self.emit_ir_satb_pre_cmp(self.satb_pre_gate, true);
                no_satb = Some(self.emit_jcc_rel32(0x84)); // JE -> past the old-value test
            }
            // The old value must be null: nothing for the SATB pre-barrier.
            self.buf.emit(&[0x48, 0x8B, 0x88]); // MOV RCX, [RAX + disp32]
            self.buf.emit(&cell_off.to_le_bytes());
            self.buf.emit(&[0x48, 0x85, 0xC9]); // TEST RCX, RCX
            to_helper.push(self.emit_jcc_rel32(0x85)); // JNZ -> helper
            if let Some(p) = no_satb {
                self.patch_rel32_to_here(p);
            }
        }
        let mut cross_region_opt: Option<usize> = None;
        if value_is_null {
            self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_INLINE_TAKEN);
            self.buf.emit(&[0x48, 0xC7, 0x80]); // MOV qword [RAX + disp32], 0
            self.buf.emit(&cell_off.to_le_bytes());
            self.buf.emit(&0i32.to_le_bytes());
        } else {
            self.gp_load_value(RDX, value);
            let value_non_null = self.receiver_already_non_null(value)
                || crate::ir_lower::store_receiver_cannot_be_null(self.graph, value);
            let mut store_patches: Vec<usize> = Vec::new();
            if !value_non_null {
                // A null value needs no post barrier.
                self.buf.emit(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
                store_patches.push(self.emit_jcc_rel32(0x84)); // JZ -> store
            }
            let young = if gated {
                crate::x64::g1_young_holder_skip_bytes(RCX, Some(R10), R11)
            } else {
                None
            };
            let aligned_g1 = g1_geom
                .as_ref()
                .filter(|g| crate::ir_g1_edge_filter::g1_arena_is_region_aligned(g));
            // Same region: aligned arenas use `(RAX ^ RDX) >> shift` directly;
            // unaligned bases subtract `arena_base` before XORing.
            if let Some(g) = aligned_g1 {
                let mut sr = Vec::with_capacity(12);
                crate::ir_g1_edge_filter::g1_emit_aligned_same_region_check(&mut sr, g.region_shift);
                self.buf.emit(&sr);
                let defer_needs_offsets = gated
                    && defer_g1
                    && crate::x64::g1_young_holder_skip_bytes(RCX, Some(R10), R11).is_some();
                if let Some((bytes, skips)) = young {
                    store_patches.push(self.emit_jcc_rel32(0x84)); // JZ -> same region: store
                    self.emit_g1_offset_xor_rcx_r10(g.arena_base);
                    let at = self.buf.pos();
                    self.buf.emit(&bytes);
                    store_patches.extend(skips.into_iter().map(|s| at + s));
                    cross_region_opt = Some(self.emit_jmp_rel32());
                } else if defer_needs_offsets {
                    let cross_prep = self.emit_jcc_rel32(0x85); // JNZ -> cross_prep
                    for p in store_patches {
                        self.patch_rel32_to_here(p);
                    }
                    self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_INLINE_TAKEN);
                    self.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + disp32], RDX
                    self.buf.emit(&cell_off.to_le_bytes());
                    let done_jmp = self.emit_jmp_rel32();
                    self.patch_rel32_to_here(cross_prep);
                    self.emit_g1_offset_xor_rcx_r10(g.arena_base);
                    cross_region_opt = Some(self.emit_jmp_rel32());
                    self.patch_rel32_to_here(done_jmp);
                } else {
                    let cross_region = self.emit_jcc_rel32(0x85); // JNZ -> cross-region
                    if !gated {
                        to_helper.push(cross_region);
                    } else {
                        cross_region_opt = Some(cross_region);
                    }
                    for p in store_patches {
                        self.patch_rel32_to_here(p);
                    }
                    self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_INLINE_TAKEN);
                    self.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + disp32], RDX
                    self.buf.emit(&cell_off.to_le_bytes());
                }
            } else {
                if let Some(ref g) = g1_geom {
                    self.emit_g1_offset_xor_rcx_r10(g.arena_base);
                    self.buf.emit(&[0x49, 0x89, 0xCB]); // MOV R11, RCX
                    self.buf.emit(&[0x49, 0xC1, 0xEB, g.region_shift]); // SHR R11, region_shift
                } else {
                    self.emit_mov_reg_imm64(R11, self.g1_barrier_addr as u64);
                    // Load G1B_ARENA_BASE once into R9 (`MOV R9, [R11 + disp32]`).
                    self.buf.emit(&[0x4D, 0x8B, 0x8B]);
                    self.buf.emit(&G1B_ARENA_BASE.to_le_bytes());
                    self.buf.emit(&[0x48, 0x89, 0xC1]); // MOV RCX, RAX
                    self.buf.emit(&[0x4C, 0x29, 0xC9]); // SUB RCX, R9
                    self.buf.emit(&[0x49, 0x89, 0xD2]); // MOV R10, RDX
                    self.buf.emit(&[0x4D, 0x29, 0xCA]); // SUB R10, R9
                    self.buf.emit(&[0x4C, 0x31, 0xD1]); // XOR RCX, R10
                    self.buf.emit(&[0x49, 0x23, 0x8B]); // AND RCX, [R11 + disp32]
                    self.buf.emit(&G1B_REGION_MASK.to_le_bytes());
                }
                let cross_region = if let Some((bytes, skips)) = young {
                    store_patches.push(self.emit_jcc_rel32(0x84)); // JZ -> same region: store
                    let at = self.buf.pos();
                    self.buf.emit(&bytes);
                    store_patches.extend(skips.into_iter().map(|s| at + s));
                    self.emit_jmp_rel32() // not young -> cross-region
                } else {
                    self.emit_jcc_rel32(0x85) // JNZ -> cross-region
                };
                if !gated {
                    to_helper.push(cross_region);
                } else {
                    cross_region_opt = Some(cross_region);
                }
                // The barrier-free store.
                for p in store_patches {
                    self.patch_rel32_to_here(p);
                }
                self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_INLINE_TAKEN);
                self.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + disp32], RDX
                self.buf.emit(&cell_off.to_le_bytes());
            }

        }
        if cross_region_opt.is_some() || !to_helper.is_empty() {
            let stored = self.emit_jmp_rel32();
            let mut barriered: Option<usize> = None;
            let mut filtered: Option<usize> = None;
            if let Some(cross_region) = cross_region_opt {
                self.patch_rel32_to_here(cross_region);
                self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_INLINE_TAKEN);
                self.buf.emit(&[0x48, 0x89, 0x90]); // MOV [RAX + disp32], RDX
                self.buf.emit(&cell_off.to_le_bytes());
                if let Some(ref g) = g1_geom {
                    let (bytes, misses) = crate::ir_g1_edge_filter::g1_edge_filter_hit_bytes(g);
                    let at = self.buf.pos();
                    self.buf.emit(&bytes);
                    filtered = Some(self.emit_jmp_rel32());
                    for m in misses {
                        self.patch_rel32_to_here(at + m);
                    }
                }
                self.load_context(CALL_ARG_REGS[0]);
                self.load_reg_from_frame(CALL_ARG_REGS[1], self.slot_of(base));
                self.load_reg_from_frame(CALL_ARG_REGS[2], self.slot_of(value));
                cratonvm_jit_api::assert_helper_call_shape!(
                    "g1_post_write_barrier",
                    int_args = 3,
                    returns_value = false
                );
                self.emit_mov_reg_imm64(RAX, self.g1_post_write_barrier as u64);
                self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
                self.emit_cold_gpr_reloads_all(false);
                barriered = Some(self.emit_jmp_rel32());
            }
            for patch in to_helper {
                self.patch_rel32_to_here(patch);
            }
            self.emit_ref_store_path_trace(&crate::metrics::IR_REF_STORE_HELPER_TAKEN);
            self.load_context(CALL_ARG_REGS[0]);
            self.load_reg_from_frame(CALL_ARG_REGS[1], self.slot_of(base));
            self.emit_mov_reg_imm64(CALL_ARG_REGS[2], field_index as u64);
            self.load_reg_from_frame(CALL_ARG_REGS[3], self.slot_of(value));
            self.emit_mov_reg_imm64(RAX, self.putfield_object as u64);
            self.buf.emit(&[0xFF, 0xD0]); // CALL RAX
            self.emit_cold_gpr_reloads_all(false);
            self.patch_rel32_to_here(stored);
            if let Some(p) = barriered {
                self.patch_rel32_to_here(p);
            }
            if let Some(p) = filtered {
                self.patch_rel32_to_here(p);
            }
        }
        crate::metrics::note_ir_ref_store_gated();
        true
    }

    /// JIT round 23 wave 9 (lane W9-L7, `CRATONVM_JIT_IR_GETFIELD_GUARD_NON_NULL`):
    /// does a `Guard(base != null)` (`Cmp(Ne)` against the `null` constant,
    /// either order) come before the node being lowered in its own block?
    /// A guard leaves the compiled code when its condition is false, and a
    /// block runs straight through in schedule order, so past the guard `base`
    /// is non-null. That is the null-base load predicate's shape
    /// (`ir_optimize::plant_null_base_load_predicates`): its guard is planted
    /// in the pre-header ahead of the copies of the reads it licenses, which
    /// therefore owe no null test. Asked of the SCHEDULE at lowering time, so
    /// no pass that moves a read away from its guard can make it wrong.
    pub(in crate::ir_lower) fn block_guard_proves_non_null(&self, base: NodeId) -> bool {
        if !ir_getfield_guard_non_null_enabled() {
            return false;
        }
        let Some(def) = self.cur_def else {
            return false;
        };
        let Some(b) = self.schedule.node_to_block.get(def as usize).copied() else {
            return false;
        };
        let Some(block) = self.schedule.blocks.get(b) else {
            return false;
        };
        let is_null = |x: NodeId| {
            self.graph
                .nodes
                .get(x as usize)
                .is_some_and(|k| k.op == Op::Const(0) && k.ty == IrType::Ref)
        };
        let guard_proves = |id: NodeId| -> bool {
            let Some(n) = self.graph.nodes.get(id as usize) else {
                return false;
            };
            if !matches!(n.op, Op::Guard { .. }) || n.inputs.len() != 2 {
                return false;
            }
            let Some(c) = self.graph.nodes.get(n.inputs[1] as usize) else {
                return false;
            };
            if matches!(c.op, Op::ExactClassIs { .. }) && c.inputs.first() == Some(&base) {
                return true;
            }
            c.op == Op::Cmp(CmpOp::Ne)
                && c.inputs.len() == 2
                && ((c.inputs[0] == base && is_null(c.inputs[1]))
                    || (c.inputs[1] == base && is_null(c.inputs[0])))
        };
        for &id in &block.nodes {
            if id == def {
                return false;
            }
            if guard_proves(id) {
                return true;
            }
        }
        false
    }
}
