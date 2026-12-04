// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Direct-branch lowering for `Op::ExactClassIs` (and `Cmp(Eq/Ne, ExactClassIs, 0)`),
//! `Op::Guard` exact-class checks, and non-null / resident-GPR elision for `Op::ClassWordOf`.

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// True if `base` is proven non-null at the current lowering point (either a
    /// data node or a block terminator).
    pub(in crate::ir_lower) fn exact_class_receiver_non_null(&self, base: NodeId) -> bool {
        self.receiver_already_non_null(base)
            || self.block_guard_proves_non_null_here(base)
            || self.node_never_null(base)
            || (self.cur_lower_block < self.schedule.blocks.len()
                && self.dominating_instanceof_proves_non_null(base, self.cur_lower_block))
    }

    fn block_guard_proves_non_null_here(&self, base: NodeId) -> bool {
        if self.cur_def.is_some() {
            return self.block_guard_proves_non_null(base);
        }
        if !ir_getfield_guard_non_null_enabled() {
            return false;
        }
        let Some(block) = self.schedule.blocks.get(self.cur_lower_block) else {
            return false;
        };
        let is_null = |x: NodeId| {
            self.graph
                .nodes
                .get(x as usize)
                .is_some_and(|k| k.op == Op::Const(0) && k.ty == IrType::Ref)
        };
        for &id in &block.nodes {
            let Some(n) = self.graph.nodes.get(id as usize) else {
                continue;
            };
            if !matches!(n.op, Op::Guard { .. }) || n.inputs.len() != 2 {
                continue;
            }
            let Some(c) = self.graph.nodes.get(n.inputs[1] as usize) else {
                continue;
            };
            if c.op != Op::Cmp(CmpOp::Ne) || c.inputs.len() != 2 {
                continue;
            }
            if (c.inputs[0] == base && is_null(c.inputs[1]))
                || (c.inputs[1] == base && is_null(c.inputs[0]))
            {
                return true;
            }
        }
        false
    }

    /// Return the GPR holding `obj` if resident (without clobbering any GPR),
    /// otherwise load `obj` into `RAX` and return `RAX`.
    fn exact_class_test_reg(&mut self, obj: NodeId) -> u8 {
        let carried = self.carry_names(obj)
            || matches!(self.tail_carry, Some((prod, _, _)) if prod == obj);
        if !carried {
            if let Some(reg) = self.resident_gpr(obj) {
                self.gp_reg_reads += 1;
                return reg;
            }
        }
        self.gp_load_value(RAX, obj);
        RAX
    }

    fn emit_test_reg_self(&mut self, reg: u8) {
        let rex = 0x48 | if reg >= 8 { 0x05 } else { 0 };
        let modrm = 0xC0 | ((reg & 7) << 3) | (reg & 7);
        self.buf.emit(&[rex, 0x85, modrm]);
    }

    fn emit_test_kind_tags_byte(&mut self, reg: u8) {
        const _: () = assert!(cratonvm_types::KIND_TAGS_BYTE_OFFSET <= 127);
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        self.buf.emit(&[0xF6, 0x40 | (reg & 7)]);
        if (reg & 7) == 4 {
            self.buf.emit_byte(0x24);
        }
        self.buf.emit(&[
            cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
            cratonvm_types::KIND_TAG_BYTE_MASK,
        ]);
    }

    fn emit_cmp_class_id_dword(&mut self, reg: u8, class_id: u32) {
        if reg >= 8 {
            self.buf.emit_byte(0x41);
        }
        self.buf.emit_byte(0x81);
        match reg & 7 {
            4 => self.buf.emit(&[0x3C, 0x24]),
            5 => self.buf.emit(&[0x7D, 0x00]),
            low => self.buf.emit_byte(0x38 | low),
        }
        self.buf.emit(&class_id.to_le_bytes());
    }

    fn emit_movsxd_rax_dword_mem(&mut self, reg: u8) {
        let rex = 0x48 | if reg >= 8 { 0x01 } else { 0 };
        self.buf.emit(&[rex, 0x63]);
        match reg & 7 {
            4 => self.buf.emit(&[0x04, 0x24]),
            5 => self.buf.emit(&[0x45, 0x00]),
            low => self.buf.emit_byte(low),
        }
    }

    fn emit_jcc_rel8(&mut self, cc_short: u8) -> usize {
        self.buf.emit(&[cc_short, 0x00]);
        self.buf.pos() - 1
    }

    fn emit_jmp_rel8(&mut self) -> usize {
        self.buf.emit(&[0xEB, 0x00]);
        self.buf.pos() - 1
    }

    fn patch_rel8_to_here(&mut self, patch: usize) {
        let rel = (self.buf.pos() as i64) - (patch as i64 + 1);
        self.buf.patch_rel8_or_bail(patch, rel);
    }

    fn emit_jcc_block(&mut self, jcc_far: u8, target_block: usize) {
        self.buf.emit(&[0x0F, jcc_far]);
        let patch = self.buf.pos();
        self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
        self.branch_patches.push((patch, target_block));
    }

    /// Fuse `Cmp(Eq | Ne, ExactClassIs, 0)` (and `(0, ExactClassIs)`) for
    /// `Op::If` and `Op::Guard` when both the compare and `ExactClassIs` are
    /// single-use, unpinned, and `ExactClassIs`'s receiver is unclobbered up to
    /// the branch or guard.
    pub(in crate::ir_lower) fn fuse_exact_class_cmp_sites(
        &self,
        use_count: &[u32],
        deopt_named: &[bool],
        back_edge_terms: &std::collections::HashSet<NodeId>,
        fused_cmp: &mut [bool],
        unnamed_fuse_candidates: &mut Vec<NodeId>,
    ) {
        if !ir_fused_class_test_branch_enabled() || !self.fused_branch_on {
            return;
        }
        let color_of = |id: NodeId| -> Option<u32> {
            self.slot_plan.node_color.get(id as usize).copied().flatten()
        };
        let is_zero = |x: NodeId| {
            self.graph
                .nodes
                .get(x as usize)
                .is_some_and(|n| matches!(n.op, Op::Const(0)))
        };
        let exact_input_of = |cmp: &Node| -> Option<(NodeId, NodeId)> {
            let Op::Cmp(CmpOp::Eq | CmpOp::Ne) = cmp.op else {
                return None;
            };
            if cmp.inputs.len() != 2 {
                return None;
            }
            let exact_id = if is_zero(cmp.inputs[1]) {
                cmp.inputs[0]
            } else if is_zero(cmp.inputs[0]) {
                cmp.inputs[1]
            } else {
                return None;
            };
            let exact_node = self.graph.nodes.get(exact_id as usize)?;
            if !matches!(exact_node.op, Op::ExactClassIs { .. }) || exact_node.inputs.len() != 1 {
                return None;
            }
            let recv = exact_node.inputs[0];
            (recv != NO_NODE).then_some((exact_id, recv))
        };
        let unreached_pinned = |id: NodeId, term: Option<NodeId>| -> bool {
            let pinned = deopt_named.get(id as usize).copied().unwrap_or(true);
            if !pinned {
                return false;
            }
            self.elide_unnamed_homes_on
                && !self.elide_reach.get(id as usize).copied().unwrap_or(true)
                && !self.elide_held.get(id as usize).copied().unwrap_or(true)
                && !self
                    .elide_excluded
                    .get(id as usize)
                    .copied()
                    .unwrap_or(true)
                && term.is_none_or(|t| !back_edge_terms.contains(&t))
        };
        let can_use_node = |id: NodeId, term: Option<NodeId>| -> (bool, bool) {
            if use_count.get(id as usize).copied().unwrap_or(0) != 1 {
                return (false, false);
            }
            let pinned = deopt_named.get(id as usize).copied().unwrap_or(true);
            if !pinned {
                return (true, false);
            }
            if term.is_some() && unreached_pinned(id, term) {
                (true, true)
            } else {
                (false, false)
            }
        };
        let recv_clobbered = |slice: &[NodeId], recv: NodeId| -> bool {
            let r_color = color_of(recv);
            let r_gp = self.assigned_gpr(recv);
            slice.iter().any(|&later| {
                let c = color_of(later);
                let g = self.assigned_gpr(later);
                (c.is_some() && c == r_color) || (g.is_some() && g == r_gp)
            })
        };

        for block in &self.schedule.blocks {
            if let Some(term) = block.terminator {
                if let Some(if_node) = self.graph.nodes.get(term as usize) {
                    if matches!(if_node.op, Op::If) {
                        if let Some(&cond) = if_node.inputs.get(1) {
                            if cond != NO_NODE {
                                if let Some(pos) = block.nodes.iter().position(|&id| id == cond) {
                                    if let Some(cmp) = self.graph.nodes.get(cond as usize) {
                                        if let Some((exact_id, recv)) = exact_input_of(cmp) {
                                            if let Some(epos) =
                                                block.nodes[..pos].iter().position(|&id| id == exact_id)
                                            {
                                                let (cond_ok, cond_unnamed) =
                                                    can_use_node(cond, Some(term));
                                                let (exact_ok, exact_unnamed) =
                                                    can_use_node(exact_id, Some(term));
                                                if cond_ok
                                                    && exact_ok
                                                    && !recv_clobbered(&block.nodes[epos + 1..], recv)
                                                {
                                                    fused_cmp[cond as usize] = true;
                                                    fused_cmp[exact_id as usize] = true;
                                                    if cond_unnamed {
                                                        unnamed_fuse_candidates.push(cond);
                                                    }
                                                    if exact_unnamed {
                                                        unnamed_fuse_candidates.push(exact_id);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            for (gpos, &gid) in block.nodes.iter().enumerate() {
                let Some(gnode) = self.graph.nodes.get(gid as usize) else {
                    continue;
                };
                if !matches!(gnode.op, Op::Guard { .. })
                    || self.implicit_throw_plans.contains_key(&gid)
                    || self.check_elision.guard_elided(gid)
                {
                    continue;
                }
                let Some(&cond) = gnode.inputs.get(1) else {
                    continue;
                };
                if cond == NO_NODE {
                    continue;
                }
                let Some(before) = block.nodes.get(..gpos) else {
                    continue;
                };
                let Some(cpos) = before.iter().position(|&id| id == cond) else {
                    continue;
                };
                let Some(cmp) = self.graph.nodes.get(cond as usize) else {
                    continue;
                };
                let Some((exact_id, recv)) = exact_input_of(cmp) else {
                    continue;
                };
                let Some(epos) = before[..cpos].iter().position(|&id| id == exact_id) else {
                    continue;
                };
                let (cond_ok, _) = can_use_node(cond, None);
                let (exact_ok, _) = can_use_node(exact_id, None);
                if cond_ok && exact_ok && !recv_clobbered(&before[epos + 1..], recv) {
                    fused_cmp[cond as usize] = true;
                    fused_cmp[exact_id as usize] = true;
                }
            }
        }
    }

    fn fused_cmp_exact_class_inner(&self, cond_id: NodeId) -> Option<(NodeId, u32, bool)> {
        if !self
            .fused_cmp
            .get(cond_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        let cn = self.graph.nodes.get(cond_id as usize)?;
        let invert = match cn.op {
            Op::Cmp(CmpOp::Ne) => false,
            Op::Cmp(CmpOp::Eq) => true,
            _ => return None,
        };
        if cn.inputs.len() != 2 {
            return None;
        }
        let is_zero = |x: NodeId| {
            self.graph
                .nodes
                .get(x as usize)
                .is_some_and(|n| matches!(n.op, Op::Const(0)))
        };
        let exact_id = if is_zero(cn.inputs[1]) {
            cn.inputs[0]
        } else if is_zero(cn.inputs[0]) {
            cn.inputs[1]
        } else {
            return None;
        };
        if !self
            .fused_cmp
            .get(exact_id as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        let exact_node = self.graph.nodes.get(exact_id as usize)?;
        if let Op::ExactClassIs { class_id } = exact_node.op {
            if exact_node.inputs.len() == 1 {
                return Some((exact_node.inputs[0], class_id, invert));
            }
        }
        None
    }

    /// If `cond_id` is a fused `ExactClassIs`, `Cmp(Eq/Ne, ExactClassIs, 0)`,
    /// final `InstanceOf`, or `Cmp(Eq/Ne, final InstanceOf, 0)`, return
    /// `(receiver, class_id, invert)`.
    pub(in crate::ir_lower) fn fused_if_exact_class_info(
        &self,
        cond_id: NodeId,
    ) -> Option<(NodeId, u32, bool)> {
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
            Op::ExactClassIs { class_id } if cn.inputs.len() == 1 => {
                Some((cn.inputs[0], class_id, false))
            }
            Op::InstanceOf { .. } if cn.inputs.len() >= 3 => {
                Self::final_instanceof_class_id(&cn.op).map(|cid| (cn.inputs[2], cid, false))
            }
            Op::Cmp(_) => self
                .fused_cmp_exact_class_inner(cond_id)
                .or_else(|| self.fused_final_instanceof_cmp_info(cond_id)),
            _ => None,
        }
    }

    /// Return `Some((class_id, receiver, invert))` for a fused `Op::Guard`
    /// exact-class check (`ExactClassIs`, final `InstanceOf`, or `Cmp(Ne/Eq, ..., 0)`).
    pub(in crate::ir_lower) fn fused_guard_exact_class_branch_info(
        &self,
        cond_id: NodeId,
    ) -> Option<(u32, NodeId, bool)> {
        if let Some((cid, recv)) = self.fused_guard_exact_class_info(cond_id) {
            return Some((cid, recv, false));
        }
        self.fused_cmp_exact_class_inner(cond_id)
            .map(|(recv, cid, invert)| (cid, recv, invert))
    }

    /// Emit direct conditional branches for an `Op::If` over `ExactClassIs` /
    /// final `InstanceOf` without `OR EAX, 1` or `JMP +3`.
    pub(in crate::ir_lower) fn emit_if_exact_class_branch(
        &mut self,
        block_idx: usize,
        if_node: &Node,
        recv: NodeId,
        class_id: u32,
        invert: bool,
    ) {
        let succ0 = self.schedule.blocks[block_idx].successors.first().copied();
        let succ1 = self.schedule.blocks[block_idx].successors.get(1).copied();
        match (succ0, succ1) {
            (Some(true_block), Some(false_block))
                if (self.exact_class_receiver_non_null(recv)
                    || self.value_known_non_null_at(recv, block_idx))
                    && (self.exact_array_elem_matches_final_class(recv, class_id)
                        || self.exact_class_if_non_null(recv, block_idx) == Some(class_id)) =>
            {
                let hit_block = if invert { false_block } else { true_block };
                self.emit_phi_copies(block_idx, hit_block);
                self.emit_jmp_to_block_or_fall_through(hit_block, block_idx);
            }
            (Some(true_block), Some(false_block))
                if self.fused_branch_on
                    && !self.edge_has_phi_copies(block_idx, true_block)
                    && !self.edge_has_phi_copies(block_idx, false_block) =>
            {
                let hint = if_node
                    .bytecode_pc
                    .and_then(|pc| self.branch_hints.get(&pc).copied());
                let favor_false = match hint {
                    Some(h) => !h,
                    None if !ir_branch_layout_polarity_enabled() => false,
                    None if false_block == block_idx + 1 => true,
                    None if true_block == block_idx + 1 => false,
                    None => false,
                };
                if hint.is_none() && favor_false {
                    BRANCH_POLARITY_FROM_LAYOUT
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                let near_block = if favor_false { false_block } else { true_block };
                let hit_block = if invert { false_block } else { true_block };
                let miss_block = if invert { true_block } else { false_block };
                let reg = self.exact_class_test_reg(recv);
                let non_null = self.exact_class_receiver_non_null(recv)
                    || self.value_known_non_null_at(recv, block_idx);
                let class_proven = self.exact_array_elem_matches_final_class(recv, class_id)
                    || self.exact_class_if_non_null(recv, block_idx) == Some(class_id);

                if class_proven {
                    self.emit_test_reg_self(reg);
                    if miss_block == block_idx + 1 {
                        self.emit_jcc_block(0x85, hit_block);
                        return;
                    }
                    self.emit_jcc_block(0x84, miss_block);
                    self.emit_jmp_to_block_or_fall_through(hit_block, block_idx);
                } else if near_block == hit_block {
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        self.emit_jcc_block(0x84, miss_block);
                    }
                    self.emit_test_kind_tags_byte(reg);
                    self.emit_jcc_block(0x85, miss_block);
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.emit_jcc_block(0x85, miss_block);
                    if hit_block != block_idx + 1 {
                        self.emit_jmp_to_block_or_fall_through(hit_block, block_idx);
                    }
                } else if miss_block == block_idx + 1 {
                    let mut end_patches = Vec::new();
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        end_patches.push(self.emit_jcc_rel8(0x74));
                    }
                    self.emit_test_kind_tags_byte(reg);
                    end_patches.push(self.emit_jcc_rel8(0x75));
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.emit_jcc_block(0x84, hit_block);
                    for p in end_patches {
                        self.patch_rel8_to_here(p);
                    }
                } else {
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        self.emit_jcc_block(0x84, miss_block);
                    }
                    self.emit_test_kind_tags_byte(reg);
                    self.emit_jcc_block(0x85, miss_block);
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.emit_jcc_block(0x84, hit_block);
                    self.emit_jmp_to_block_or_fall_through(miss_block, block_idx);
                }
            }
            (Some(true_block), Some(false_block))
                if self.fused_branch_on
                    && (!self.edge_has_phi_copies(block_idx, true_block)
                        || !self.edge_has_phi_copies(block_idx, false_block)) =>
            {
                let hit_block = if invert { false_block } else { true_block };
                let miss_block = if invert { true_block } else { false_block };
                let reg = self.exact_class_test_reg(recv);
                let non_null = self.exact_class_receiver_non_null(recv);

                if !self.edge_has_phi_copies(block_idx, miss_block) {
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        self.emit_jcc_block(0x84, miss_block);
                    }
                    self.emit_test_kind_tags_byte(reg);
                    self.emit_jcc_block(0x85, miss_block);
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.emit_jcc_block(0x85, miss_block);
                    self.emit_phi_copies(block_idx, hit_block);
                    self.emit_jmp_to_block_or_fall_through(hit_block, block_idx);
                } else {
                    let mut miss_patches = Vec::new();
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        miss_patches.push(self.emit_jcc_rel8(0x74));
                    }
                    self.emit_test_kind_tags_byte(reg);
                    miss_patches.push(self.emit_jcc_rel8(0x75));
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.emit_jcc_block(0x84, hit_block);
                    for p in miss_patches {
                        self.patch_rel8_to_here(p);
                    }
                    self.emit_phi_copies(block_idx, miss_block);
                    self.emit_jmp_to_block_or_fall_through(miss_block, block_idx);
                }
            }
            (Some(true_block), Some(false_block)) => {
                let favor_false = if_node
                    .bytecode_pc
                    .and_then(|pc| self.branch_hints.get(&pc).copied())
                    == Some(false);
                let first_block = if favor_false { false_block } else { true_block };
                let hit_block = if invert { false_block } else { true_block };
                let miss_block = if invert { true_block } else { false_block };
                let reg = self.exact_class_test_reg(recv);
                let non_null = self.exact_class_receiver_non_null(recv);

                if first_block == hit_block {
                    let mut miss_patches = Vec::new();
                    let emit_local_jcc = |this: &mut Self, cc: u8| -> usize {
                        this.buf.emit(&[0x0F, cc]);
                        let p = this.buf.pos();
                        this.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
                        p
                    };
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        miss_patches.push(emit_local_jcc(self, 0x84));
                    }
                    self.emit_test_kind_tags_byte(reg);
                    miss_patches.push(emit_local_jcc(self, 0x85));
                    self.emit_cmp_class_id_dword(reg, class_id);
                    miss_patches.push(emit_local_jcc(self, 0x85));

                    self.emit_phi_copies(block_idx, hit_block);
                    self.buf.emit_byte(0xE9);
                    let jmp_first = self.buf.pos();
                    self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
                    self.branch_patches.push((jmp_first, hit_block));

                    let around_first = self.buf.pos();
                    for p in miss_patches {
                        let rel = around_first as i32 - (p as i32 + 4);
                        Self::patch_or_bail(&mut self.buf, p, rel);
                    }
                    self.emit_phi_copies(block_idx, miss_block);
                    self.emit_jmp_to_block_or_fall_through(miss_block, block_idx);
                } else {
                    let mut miss_local = Vec::new();
                    if !non_null {
                        self.emit_test_reg_self(reg);
                        miss_local.push(self.emit_jcc_rel8(0x74));
                    }
                    self.emit_test_kind_tags_byte(reg);
                    miss_local.push(self.emit_jcc_rel8(0x75));
                    self.emit_cmp_class_id_dword(reg, class_id);
                    self.buf.emit(&[0x0F, 0x84]);
                    let hit_patch = self.buf.pos();
                    self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
                    for p in miss_local {
                        self.patch_rel8_to_here(p);
                    }
                    self.emit_phi_copies(block_idx, miss_block);
                    self.buf.emit_byte(0xE9);
                    let jmp_first = self.buf.pos();
                    self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
                    self.branch_patches.push((jmp_first, miss_block));

                    let around_first = self.buf.pos();
                    let rel = around_first as i32 - (hit_patch as i32 + 4);
                    Self::patch_or_bail(&mut self.buf, hit_patch, rel);
                    self.emit_phi_copies(block_idx, hit_block);
                    self.emit_jmp_to_block_or_fall_through(hit_block, block_idx);
                }
            }
            (Some(only_block), None) => {
                self.emit_phi_copies(block_idx, only_block);
                self.emit_jmp_to_block_or_fall_through(only_block, block_idx);
            }
            _ => {}
        }
    }

    /// True when a fused `Op::Guard` exact-class check is already proven in
    /// the current block (e.g. by a dominating `Op::Unbox` or `Op::CheckCast`)
    /// and needs neither a deopt branch nor an implicit-throw handler.
    pub(in crate::ir_lower) fn fused_exact_class_guard_proven(
        &self,
        guard_id: NodeId,
        fused_class: Option<(u32, NodeId, bool)>,
    ) -> bool {
        !self.implicit_throw_plans.contains_key(&guard_id)
            && !self.forced_chain_deopts
            && fused_class.is_some_and(|(cid, recv, invert)| {
                !invert
                    && (self.unbox_exact_class_proven(recv, cid)
                        || self.checkcast_exact_proven(recv, cid))
            })
    }

    /// Lower `Op::ExactClassIs { class_id }` on `recv`, returning `1` directly
    /// when a dominating `Op::Unbox` or `Op::CheckCast` already proved `recv`
    /// non-null with exact `class_id`.
    pub(in crate::ir_lower) fn emit_exact_class_is(
        &mut self,
        id: NodeId,
        class_id: u32,
        recv: NodeId,
    ) {
        let slot = self.alloc_slot(id);
        if self.unbox_exact_class_proven(recv, class_id) || self.checkcast_exact_proven(recv, class_id)
        {
            self.buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00]); // MOV EAX, 1
            self.store_rax(slot);
            return;
        }
        let null_done = if self.exact_class_receiver_non_null(recv) {
            self.gp_load_value(RAX, recv);
            None
        } else {
            self.gp_load_value(RAX, recv);
            self.buf.emit(&[0x48, 0x85, 0xC0]); // TEST RAX, RAX
            Some(self.emit_jcc_rel32(0x84)) // JZ done: RAX is already 0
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
        self.store_rax(slot);
    }

    /// Emit direct branches to `point_ptr`'s deopt pad for a fused `Op::Guard`
    /// exact-class check without `OR EAX, 1` or `JMP +3`.
    pub(in crate::ir_lower) fn emit_exact_class_guard_branches(
        &mut self,
        recv: NodeId,
        class_id: u32,
        invert: bool,
        point_ptr: u64,
    ) {
        let non_null = self.exact_class_receiver_non_null(recv)
            || self.value_known_non_null_at(recv, self.cur_lower_block);
        if !invert
            && (self.exact_array_elem_matches_final_class(recv, class_id)
                || self.exact_class_if_non_null(recv, self.cur_lower_block) == Some(class_id))
        {
            if !non_null {
                let reg = self.exact_class_test_reg(recv);
                self.emit_test_reg_self(reg);
                self.emit_deopt_jcc_to_pad(0x84, point_ptr);
            }
            self.note_fused_exact_class_guard_proven(recv, class_id);
            return;
        }
        let reg = self.exact_class_test_reg(recv);
        if invert {
            let mut pass_patches = Vec::new();
            if !non_null {
                self.emit_test_reg_self(reg);
                pass_patches.push(self.emit_jcc_rel8(0x74));
            }
            self.emit_test_kind_tags_byte(reg);
            pass_patches.push(self.emit_jcc_rel8(0x75));
            self.emit_cmp_class_id_dword(reg, class_id);
            self.emit_deopt_jcc_to_pad(0x84, point_ptr);
            for p in pass_patches {
                self.patch_rel8_to_here(p);
            }
        } else {
            let mut early_patches = Vec::with_capacity(2);
            if !non_null {
                self.emit_test_reg_self(reg);
                early_patches.push(self.emit_jcc_rel32(0x84));
            }
            self.emit_test_kind_tags_byte(reg);
            early_patches.push(self.emit_jcc_rel32(0x85));
            self.emit_cmp_class_id_dword(reg, class_id);
            self.emit_deopt_jcc_to_pad(0x85, point_ptr);
            if let Some(&(primary_patch, _)) = self.deopt_pads.last() {
                for early_patch in early_patches {
                    self.shared_deopt_pad_patches
                        .push((early_patch, primary_patch));
                }
            }
        }
    }

    /// Note exact-class and non-null facts when an unfused `Op::Guard` passes
    /// whose condition proves `ExactClassIs`.
    pub(in crate::ir_lower) fn note_unfused_exact_class_guard_if_proven(&mut self, cond_id: NodeId) {
        if let Some((recv, cid)) = self
            .graph
            .nodes
            .get(cond_id as usize)
            .and_then(|c| self.exact_class_from_guard_cond(c))
        {
            self.note_fused_exact_class_guard_proven(recv, cid);
        }
    }

    /// Emit `Op::ClassWordOf` for `recv`, testing in `resident_gpr(recv)` when
    /// available and eliding the null test when `recv` is proven non-null.
    pub(in crate::ir_lower) fn emit_class_word_of_for(&mut self, recv: NodeId) {
        let reg = self.exact_class_test_reg(recv);
        let non_null = self.exact_class_receiver_non_null(recv);
        if reg == RAX && !non_null {
            self.buf.emit(&class_word_of_bytes());
            return;
        }
        let mut zero_patches = Vec::new();
        if !non_null {
            self.emit_test_reg_self(reg);
            zero_patches.push(self.emit_jcc_rel8(0x74));
        }
        self.emit_test_kind_tags_byte(reg);
        zero_patches.push(self.emit_jcc_rel8(0x75));
        self.emit_movsxd_rax_dword_mem(reg);
        let done_patch = self.emit_jmp_rel8();
        for p in zero_patches {
            self.patch_rel8_to_here(p);
        }
        self.buf.emit(&[0x31, 0xC0]); // XOR EAX, EAX
        self.patch_rel8_to_here(done_patch);
    }

    /// JIT rx27 wave 6b: may an and-zero fold of `a = And(x, _)` into the
    /// compare `cond` take `a` and `x` although a carry is planned for them?
    pub(in crate::ir_lower) fn and_zero_moot_carries(&self, a: NodeId, x: NodeId, cond: NodeId) -> Option<Vec<NodeId>> {
        let deferred = |id: NodeId| self.carry_deferred.get(id as usize).copied().unwrap_or(false);
        let carry = |id: NodeId| self.carry_of.get(id as usize).copied().flatten();
        let mut cancel = Vec::new();
        for (producer, consumer) in [(a, cond), (x, a)] {
            match carry(producer) {
                None if !deferred(producer) => {}
                Some((_, c)) if c == consumer && !deferred(producer) => cancel.push(producer),
                _ => return None,
            }
        }
        Some(cancel)
    }

    /// Cancel the carry hand-offs an and-zero fold removes, and restore the
    /// producer homes those carries alone made unwritten.
    pub(in crate::ir_lower) fn cancel_and_zero_carries(&mut self, cancel: Vec<NodeId>) {
        for p in cancel {
            if let Some(cell) = self.carry_of.get_mut(p as usize) {
                *cell = None;
            }
            if let Some(cell) = self.home_dropped.get_mut(p as usize) {
                *cell = false;
            }
        }
    }

    /// The `If`'s flags for a [`Self::plan_and_zero_tests`] branch: ZF set
    /// exactly when `x & mask` is zero.
    pub(in crate::ir_lower) fn emit_and_zero_test(&mut self, x: NodeId, imm: i32, wide: bool) -> XLoc {
        if !self.carry_names(x) {
            if let Some(r) = self.resident_gpr(x) {
                let (bytes, len) = test_reg_imm_bytes(r, imm, wide);
                self.buf.emit(&bytes[..len]);
                return XLoc::Reg(r);
            }
            if let Ok(off) = self.slot_of_checked(x) {
                let (bytes, len) = test_frame_imm_bytes(off, imm, wide);
                self.buf.emit(&bytes[..len]);
                return XLoc::Frame(off);
            }
        }
        self.gp_load_value(RAX, x);
        let (bytes, len) = test_reg_imm_bytes(RAX, imm, wide);
        self.buf.emit(&bytes[..len]);
        XLoc::Rax
    }
}
