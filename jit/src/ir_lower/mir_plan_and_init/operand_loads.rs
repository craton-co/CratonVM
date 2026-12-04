// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {

    pub(in crate::ir_lower) fn node_preserves_rcx(&self, id: NodeId) -> bool {
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        if op_preserves_rcx(&node.op) {
            return true;
        }
        if !ir_carry_rcx_folded_enabled() {
            return false;
        }
        // The FP forms of these ops go through `fp_load_value` into XMM0/XMM1
        // and never reach the arm this reasons about.
        if !matches!(node.ty, IrType::Int | IrType::Long) {
            return false;
        }
        if let Some(preserves) = self.selected_preserves_rcx(id) {
            return preserves;
        }
        if !matches!(
            node.op,
            Op::Add | Op::Sub | Op::Mul | Op::And | Op::Or | Op::Xor | Op::Shl | Op::Shr | Op::UShr
        ) {
            return false;
        }
        node.inputs
            .get(1)
            .is_some_and(|&b| self.alu_imm32(b).is_some())
    }

    /// Would `node_preserves_rcx` admit `id` if the folded widening were on?
    ///
    /// Census only, and deliberately independent of both flags: a run with
    /// `CRATONVM_JIT_IR_CARRY_RCX_FOLDED=0` still reports how many triples the
    /// widening would have converted, which is the number that prices it
    /// WITHOUT a second run.
    pub(in crate::ir_lower) fn mid_would_fold(&self, id: NodeId) -> bool {
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return false;
        };
        if let Some(preserves) = self.selected_preserves_rcx(id) {
            return preserves;
        }
        matches!(node.ty, IrType::Int | IrType::Long)
            && matches!(
                node.op,
                Op::Add
                    | Op::Sub
                    | Op::Mul
                    | Op::And
                    | Op::Or
                    | Op::Xor
                    | Op::Shl
                    | Op::Shr
                    | Op::UShr
            )
            && node.inputs.get(1).is_some_and(|&b| {
                matches!(
                    self.graph.nodes.get(b as usize).map(|c| &c.op),
                    Some(Op::Const(v)) if i32::try_from(*v).is_ok()
                )
            })
    }

    /// `<op> EAX/RAX, imm32` in the one-byte accumulator form, if `id` is a
    /// constant. Answers whether it emitted, so the caller skips its
    /// register-to-register form.
    ///
    /// `acc` is the `AL/eAX, imm` opcode: ADD 0x05, OR 0x0D, AND 0x25,
    /// SUB 0x2D, XOR 0x35 -- the same column of the opcode map, which is why
    /// one helper covers five arms.
    pub(in crate::ir_lower) fn emit_alu_acc_imm(
        &mut self,
        id: NodeId,
        acc: u8,
        wide: bool,
    ) -> bool {
        let Some(imm) = self.alu_imm32(id) else {
            return false;
        };
        if wide {
            self.buf.emit_byte(0x48); // REX.W
        }
        if let Ok(imm8) = i8::try_from(imm) {
            // Round 9: `83 /digit ib`, three bytes (four with REX.W) instead
            // of five (six). The accumulator opcodes this is handed are
            // `(digit << 3) | 5` (ADD 05, OR 0D, AND 25, SUB 2D, XOR 35), so
            // the ModRM for `rm = RAX` is `0xC0 | (acc & 0x38)`. The imm8 is
            // sign-extended to the operand width exactly as the imm32 was, so
            // result and flags are identical. `i` loops (`i + 1`, `x & 0xF`)
            // are overwhelmingly in this range.
            self.buf.emit(&[0x83, 0xC0 | (acc & 0x38), imm8 as u8]);
        } else {
            self.buf.emit_byte(acc);
            self.buf.emit(&imm.to_le_bytes());
        }
        self.alu_imms_folded += 1;
        true
    }

    /// Round 17 ([`ir_alu_reg_operand_enabled`]): `op EAX/RAX, r` straight
    /// from the register `id` is resident in, instead of `MOV RCX, r; op EAX,
    /// ECX`. `acc` is the accumulator opcode [`Self::emit_alu_acc_imm`] takes;
    /// the `r/m, r` form of the same operation is `acc - 4` (ADD 01, OR 09,
    /// AND 21, SUB 29, XOR 31). Declines -- emitting nothing -- for a value
    /// one of the two carry slots names (its read is the carry's, through
    /// `gp_load_value`), a constant (the immediate form's), a value with no
    /// resident register, and one in RAX or RCX. RCX is not written, so no
    /// carry is disturbed; the caller skips the RCX-twin offer, which needs
    /// the operand in RCX.
    pub(in crate::ir_lower) fn emit_alu_acc_reg(
        &mut self,
        id: NodeId,
        acc: u8,
        wide: bool,
    ) -> bool {
        if !ir_alu_reg_operand_enabled() || self.mir_mode != MirMode::Off {
            return false;
        }
        if matches!(self.live_carry, Some((prod, _, _, _)) if prod == id)
            || matches!(self.deferred_rcx, Some((prod, _, _)) if prod == id)
        {
            return false;
        }
        if self
            .graph
            .nodes
            .get(id as usize)
            .is_some_and(|n| matches!(n.op, Op::Const(_)))
        {
            return false;
        }
        let Some(r) = self.resident_gpr(id) else {
            return false;
        };
        if r == RAX || r == RCX {
            return false;
        }
        let mut rex = 0x40u8;
        if wide {
            rex |= 0x08; // REX.W
        }
        if r >= 8 {
            rex |= 0x04; // REX.R
        }
        if rex != 0x40 {
            self.buf.emit_byte(rex);
        }
        // ModRM: mod 11, reg = r (the source), rm = RAX.
        self.buf.emit(&[acc - 4, 0xC0 | ((r & 7) << 3)]);
        self.alu_reg_operands += 1;
        true
    }

    /// JIT rx27 wave 8 (lane regalloc, [`ir_operand_in_place_enabled`]): the
    /// ALU op whose accumulator-immediate opcode is `acc` (`0x05` ADD, `0x2D`
    /// SUB, `0x25` AND, `0x0D` OR, `0x35` XOR), with its second operand `id`
    /// read straight from its home word: `op eax/rax, [rbp - off]` (`acc - 2`,
    /// the `r, r/m` form). Asked after the immediate and register forms
    /// declined, in place of `MOV RCX, [rbp - off]; op eax, ecx`. Declines (and
    /// emits nothing) for a value a carry holds (it is in RAX/RCX, not its
    /// home), a constant (the immediate form's), a value with no readable home
    /// (`slot_of_checked`), or with the switch off. Only the read moves: the
    /// home word is the one `gp_load_value` would have read.
    pub(in crate::ir_lower) fn emit_alu_acc_frame(
        &mut self,
        id: NodeId,
        acc: u8,
        wide: bool,
    ) -> bool {
        if !self.operand_in_place_on || self.carry_names(id) || self.is_cold_spill_only(id) {
            return false;
        }
        if self
            .graph
            .nodes
            .get(id as usize)
            .is_some_and(|n| matches!(n.op, Op::Const(_)))
        {
            return false;
        }
        let Ok(off) = self.slot_of_checked(id) else {
            return false;
        };
        self.token_read_check(id);
        if wide {
            self.buf.emit_byte(0x48); // REX.W
        }
        self.buf.emit_byte(acc - 2);
        self.emit_rbp_modrm_disp(RAX, off);
        self.operand_in_place_alus += 1;
        true
    }

    /// JIT rx27 wave 8: with the first operand of a compare already in RAX,
    /// set the flags for `RAX <cc> b` reading `b` where it lives: an
    /// immediate (`CMP EAX, imm`), its register (`CMP EAX, r`) or its home word
    /// (`CMP EAX, [rbp - off]`). `false` (nothing emitted) when the switch is
    /// off or `b` is a value a carry holds; the caller then loads RCX as
    /// before.
    pub(in crate::ir_lower) fn emit_cmp_rax_with(&mut self, b: NodeId, wide: bool) -> bool {
        if !self.operand_in_place_on || self.carry_names(b) {
            return false;
        }
        if let Some(imm) = self.alu_imm32(b) {
            self.emit_cmp_reg_imm(RAX, imm, wide);
        } else if let Some(rb) = self.resident_gpr(b).filter(|&r| r != RAX && r != RCX) {
            self.emit_cmp_reg_reg(RAX, rb, wide);
        } else if !self.is_cold_spill_only(b) {
            if let Ok(off) = self.slot_of_checked(b) {
                self.token_read_check(b);
                self.emit_cmp_reg_frame(RAX, off, wide);
            } else {
                return false;
            }
        } else {
            return false;
        }
        self.operand_in_place_cmps += 1;
        true
    }

    /// `IMUL EAX/RAX, EAX/RAX, imm32` (0x69 /r id), if `id` is a constant.
    pub(in crate::ir_lower) fn emit_imul_imm(&mut self, id: NodeId, wide: bool) -> bool {
        let Some(imm) = self.alu_imm32(id) else {
            return false;
        };
        if wide {
            self.buf.emit_byte(0x48);
        }
        if let Ok(imm8) = i8::try_from(imm) {
            // Round 9: `6B /r ib` — IMUL with a sign-extended imm8, three
            // bytes instead of six; same product, same flags.
            self.buf.emit(&[0x6B, 0xC0, imm8 as u8]); // dst=rax, src=rax
        } else {
            self.buf.emit(&[0x69, 0xC0]); // dst=rax, src=rax
            self.buf.emit(&imm.to_le_bytes());
        }
        self.alu_imms_folded += 1;
        true
    }

    /// `IMUL EAX/RAX, r, imm` (`6B /r ib` / `69 /r id`) -- the THREE-operand
    /// form, reading the first operand straight from its resident register --
    /// when `b` folds and `a` is resident. Answers whether it emitted; when it
    /// did, RAX holds `a * b` exactly as `gp_load_value(RAX, a)` followed by
    /// [`Self::emit_imul_imm`] would have left it, one `MOV` shorter.
    ///
    /// Round 9 wave 10 (irl10),
    /// `perf-long-counted-loops-lose-the-optimizing-osr-body`: `s += i * 3`
    /// spent `mov rax,r15; imul rax,3` per iteration on a counter that was
    /// already in R15.
    ///
    /// Declines, EMITTING NOTHING, unless all of:
    ///
    /// * `b` folds on exactly the predicate the other fold helpers use
    ///   (`alu_imm32`), so `node_preserves_rcx`' prediction for the arm is
    ///   unchanged: when this fires the arm never reaches RCX, and when `b`
    ///   does not fold this declines and the arm's register form runs as before;
    /// * `a` is resident in the GP file and is not a value a carry is holding
    ///   (a carried value must be read through `gp_load_value`, which is what
    ///   retires the carry; a resident value is never carried, so this is the
    ///   belt to `plan_carries`' braces, as in `emit_add_lea`).
    ///
    /// Writes RAX only; reads `a`'s register. The GP file names neither RAX nor
    /// RCX (asserted in `every_folded_arm_reaches_rcx_only_in_its_register_form`).
    pub(in crate::ir_lower) fn emit_imul_reg_imm3(
        &mut self,
        a: NodeId,
        b: NodeId,
        wide: bool,
    ) -> bool {
        let Some(imm) = self.alu_imm32(b) else {
            return false;
        };
        if self.carry_names(a) || self.carry_names(b) {
            return false;
        }
        let Some(src) = self.resident_gpr(a) else {
            return false;
        };
        let (bytes, len) = imul_rax_reg_imm_bytes(src, imm, wide);
        self.buf.emit(&bytes[..len]);
        self.alu_imms_folded += 1;
        true
    }

    /// JIT round 23 wave 11 (lane L7, [`ir_imul_const_first_enabled`]):
    /// `k * x` with the CONSTANT first -- javac's order for `31 * h`, every
    /// `hashCode` loop -- as `IMUL EAX/RAX, r, imm` from `x`'s resident
    /// register, or `IMUL EAX/RAX, EAX/RAX, imm` after loading `x` into RAX,
    /// instead of `MOV EAX, k; MOV RCX, x; IMUL EAX, ECX`. Multiplication
    /// commutes exactly in two's complement (both widths wrap the same way),
    /// so RAX ends holding the same bits.
    ///
    /// Declines, EMITTING NOTHING, unless `a` folds (`alu_imm32`) and `b` does
    /// not (the second-operand forms keep that case), and `b` is no carry's
    /// value: a carried `b` was planned for this arm's `gp_load_value(RCX, ..)`
    /// and must be read there. RCX is never written; `node_preserves_rcx`
    /// answers `false` for this shape (its second operand does not fold), so
    /// no deferred carry is crossing.
    pub(in crate::ir_lower) fn emit_imul_const_first(
        &mut self,
        a: NodeId,
        b: NodeId,
        wide: bool,
    ) -> bool {
        if !ir_imul_const_first_enabled() || self.alu_imm32(b).is_some() {
            return false;
        }
        let Some(imm) = self.alu_imm32(a) else {
            return false;
        };
        if self.carry_names(a) || self.carry_names(b) {
            return false;
        }
        if let Some(src) = self.resident_gpr(b) {
            let (bytes, len) = imul_rax_reg_imm_bytes(src, imm, wide);
            self.buf.emit(&bytes[..len]);
        } else {
            self.gp_load_value(RAX, b);
            let (bytes, len) = imul_rax_reg_imm_bytes(RAX, imm, wide);
            self.buf.emit(&bytes[..len]);
        }
        self.alu_imms_folded += 1;
        true
    }

    /// `<shift> EAX/RAX, imm8` (0xC1 /digit ib), if `id` is a constant.
    ///
    /// The count is masked here to the width the JVM specifies -- 5 bits for
    /// `ishl`/`ishr`/`iushr`, 6 for the `l` forms. x86 masks a shift count the
    /// same way, which is what makes the existing `CL` form correct without a
    /// mask; doing it explicitly keeps the immediate form from depending on
    /// that coincidence.
    ///
    /// `modrm` is the WHOLE ModRM byte (`0xE0` SHL, `0xF8` SAR, `0xE8` SHR —
    /// `0xC0 | digit << 3`, rm = RAX), not the `/digit`: a bare digit here
    /// would encode a memory operand. (Named `digit` before round 9.)
    pub(in crate::ir_lower) fn emit_shift_imm(
        &mut self,
        id: NodeId,
        modrm: u8,
        wide: bool,
    ) -> bool {
        let Some(imm) = self.alu_imm32(id) else {
            return false;
        };
        let count = (imm as u32) & if wide { 63 } else { 31 };
        if wide {
            self.buf.emit_byte(0x48);
        }
        self.buf.emit(&[0xC1, modrm, count as u8]);
        self.alu_imms_folded += 1;
        true
    }

    /// Load `id` into `dst` for a value that LEAVES this tier through the
    /// compiled-entry ABI (a call argument or a return value): an `int`
    /// sign-extended to 64 bits.
    ///
    /// The backend ABI is "all JVM values are passed as i64, ints sign-extended"
    /// (`x64.rs`), and the single-pass tier's callees and callers RELY on it: its
    /// `i2l` is a no-op, so a callee that widens a parameter, or an inlined body
    /// that does, reads all 64 bits. This tier's own `int` convention is the
    /// opposite -- a consumer reads only the LOW 32 bits, and a 32-bit ALU
    /// result (`neg eax`, `add eax, ecx`, `mov eax, eax` for `l2i`) leaves the
    /// high half ZERO -- so a negative `int` computed here and handed on
    /// unextended reached a single-pass `flog10pow2` as 4294967244 where it
    /// meant -52, and `Double.toString` indexed `MathUtils.g` with garbage
    /// (`ArrayIndexOutOfBoundsException: Index 2137324 out of bounds for length
    /// 1234`, `Sbr3UnsafecasOsr`). A constant is already sign-extended by its
    /// own materialisation and is left alone.
    pub(in crate::ir_lower) fn gp_load_abi_value(&mut self, dst: u8, id: NodeId) {
        self.gp_load_value(dst, id);
        let Some(node) = self.graph.nodes.get(id as usize) else {
            return;
        };
        if node.ty == IrType::Int && !matches!(node.op, Op::Const(_)) {
            // MOVSXD dst, dst32
            let hi = u8::from(dst >= 8);
            self.buf.emit(&[
                0x48 | (hi << 2) | hi,
                0x63,
                0xC0 | ((dst & 7) << 3) | (dst & 7),
            ]);
        }
    }

    /// Load `id`'s value into `dst`, from its resident register when it has one
    /// and from its home word otherwise.
    ///
    /// The read half of the GP cache. A site that still calls
    /// `load_to_rax(self.slot_of(id))` directly is simply not accelerated,
    /// which is a missed optimization and never wrong code: the home word is
    /// written unconditionally.
    #[track_caller]
    pub(in crate::ir_lower) fn gp_load_value(&mut self, dst: u8, id: NodeId) {
        // Wave 64 (lane L2): the token-read guard, checked before the carry
        // paths below, which return without reaching `resident_gpr`. A read
        // that falls through to the register or home path is checked again
        // there; the hit count is "hits", not distinct reads.
        self.token_read_check(id);
        // ── JIT round 25 item 1a: a TAIL carry, whose home was never written ──
        //
        // Read only by its planned consumer (the data node or the terminator
        // being lowered), only into RAX, and only with nothing emitted since
        // the store that was not: `buf.pos()` is the proof that RAX is still
        // the value on the fall-through path, and `verify_tail_carry_points`
        // proves after the body that no branch enters here on another path.
        // Anything else refuses the attempt and falls through to the home read,
        // which `slot_of` refuses too.
        if let Some((prod, cons, pos)) = self.tail_carry {
            if prod == id {
                if dst == RAX
                    && pos == self.buf.pos()
                    && (self.cur_def == Some(cons) || self.cur_term == Some(cons))
                {
                    self.tail_carry = None;
                    self.tail_carry_points.push((pos, prod));
                    return;
                }
                self.refuse_tail_carry("read other than by its consumer, in RAX, right after it");
            }
        }
        // ── A carried value is already in `dst`, and only in `dst` ────
        //
        // Every clause below is checked rather than argued, because a carried
        // value exists in exactly one place and a wrong answer here would read
        // a frame word nothing wrote:
        //
        // * this really is the consumer the carry was planned for;
        // * it is asking for the register the plan chose;
        // * and for an RAX carry, NOTHING has been emitted since the producer
        //   left the value there — `buf.pos()` proves it, and no audit of what
        //   the arms emit can be wrong about it. An RCX carry cannot use that
        //   proof (the consumer's first read is emitted in between) and rests
        //   on `op_reads_rax_then_rcx` instead: that read writes RAX only.
        if let Some((prod, cons, reg, pos)) = self.live_carry {
            if prod == id {
                if self.cur_def != Some(cons) {
                    self.refuse_carry("read outside its planned consumer");
                } else if dst != reg {
                    self.refuse_carry("read into a register the plan did not choose");
                } else if reg == RAX && pos != self.buf.pos() {
                    self.refuse_carry("something was emitted between the two");
                } else {
                    self.live_carry = None;
                    self.carries_read += 1;
                    // The value is in `dst`. That is the whole optimization:
                    // no store, no load, and for an RAX carry no instruction
                    // at all.
                    return;
                }
            }
        }
        // The DEFERRED carry, read the same way and on the same three checks
        // as the adjacent one, minus the `buf.pos()` proof — which is exactly
        // what this slot cannot offer, since a whole arm was emitted in
        // between. What stands in for it is `op_preserves_rcx`, checked when
        // that arm was lowered (`lower_data_node_tracked`), plus the allowance
        // running out if more than one arm ever gets between the two.
        if let Some((prod, cons, _)) = self.deferred_rcx {
            if prod == id {
                if self.cur_def != Some(cons) {
                    self.refuse_deferred("read outside its planned consumer");
                } else if dst != RCX {
                    self.refuse_deferred("read into a register other than RCX");
                } else {
                    self.deferred_rcx = None;
                    self.carry_deferred_read += 1;
                    self.carries_read += 1;
                    return;
                }
            }
        }
        // Past both carry slots, so this read is not the one either was
        // planned for. If it names RCX it is about to overwrite whatever a
        // deferred carry left there.
        if dst == RCX {
            self.note_rcx_written();
        }
        // 2026-09-02: a constant is an IMMEDIATE, not a frame word. The
        // `Op::Const` arm still writes its home (a deopt frame may name it,
        // and some sites still read slots directly), but no reader of a
        // constant has to wait on that store any more: `fib` materialised
        // `1` and `2` into frame words and reloaded them on every call.
        if self.const_imm_on {
            if let Some(node) = self.graph.nodes.get(id as usize) {
                if let Op::Const(val) = &node.op {
                    let val = *val;
                    if !(node.ty == IrType::Ref
                        && val != 0
                        && self.gp_reg_of.get(id as usize).copied().flatten().is_some())
                    {
                        self.emit_mov_reg_imm_smart(dst, val);
                        return;
                    }
                }
            }
        }
        match self.resident_gpr(id) {
            // JIT rx27 wave 9 (`CRATONVM_JIT_IR_PUBLISH_RELOAD_ELIDE`): the
            // value's own publish is the last thing emitted, so RAX already
            // is it on the fall-through path; no branch lands here
            // (`verify_publish_reload_elides`).
            Some(src)
                if dst == RAX
                    && self.publish_reload_elide_on
                    && self.rax_reg_mirror == Some((id, src, self.buf.pos())) =>
            {
                self.gp_reg_reads += 1;
                self.publish_reload_elides.push((self.buf.pos(), id));
                if let Some(cell) = self.publish_reload_elided.get_mut(id as usize) {
                    *cell = true;
                }
            }
            Some(src) => {
                self.gp_reg_reads += 1;
                self.emit_mov_reg_reg64(dst, src);
            }
            None => {
                if self.cold_spill_nodes.contains(&id) {
                    let site = core::panic::Location::caller();
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: id },
                        format!(
                            "n{id}'s home word is cold-spill-only and not live in a register \
                             (read at {}:{})",
                            site.file(),
                            site.line(),
                        ),
                    ));
                    let off = self.poison_slot();
                    self.load_reg_from_frame(dst, off);
                    return;
                }
                let off = self.slot_of(id);
                // The write-through home remains GC-visible. With no emitted
                // instruction since its RAX store, the immediate read can use
                // RAX too; the finished-body branch audit proves that no other
                // path enters after the store. A refused value keeps its load
                // on the ordinary per-value retry.
                // Any register, not only RAX: the store left `src` holding the word.
                let mirror_match = if self.publish_reload_elide_on
                    && !self
                        .publish_reload_excluded
                        .get(id as usize)
                        .copied()
                        .unwrap_or(true)
                {
                    self.rax_home_mirror
                        .filter(|&(_, home, _, end)| home == off && end == self.buf.pos())
                } else {
                    None
                };
                if let Some((src, _, store_start, _)) = mirror_match {
                    self.gp_reg_reads += 1;
                    self.publish_reload_elides.push((self.buf.pos(), id));
                    if let Some(cell) = self.publish_reload_elided.get_mut(id as usize) {
                        *cell = true;
                    }
                    if src != dst {
                        self.emit_mov_reg_reg64(dst, src);
                        self.rax_home_mirror = Some((src, off, store_start, self.buf.pos()));
                        self.rax_home_mirror_node = Some(id);
                    }
                } else {
                    self.note_gp_home_reload(id);
                    self.load_reg_from_frame(dst, off);
                }
            }
        }
    }

    /// Load an array INDEX into RCX already zero-extended, so the bounds
    /// guard's `MOV ECX, ECX` has nothing left to do (backlog MX-B2 of
    /// `r16-matrix-2d-inner-loop-rereads-rows`).
    ///
    /// Every 32-bit write of a GPR zero-extends through the full register in
    /// hardware, so `MOV ECX, r32`, `MOV ECX, [rbp - off]` and `MOV ECX,
    /// imm32` each leave RCX with a zero high half and the low half the index
    /// node defines -- exactly what `MOV ECX, ECX` would have made of the
    /// 64-bit copy. A carried value is read through [`Self::gp_load_value`]
    /// (it is already in RCX, with whatever high half its producer left) and
    /// is not marked. The mark is a code position, consumed by
    /// [`Self::emit_array_null_bounds_guards_for`] only when NOTHING has been
    /// emitted since: the same `buf.pos()` proof the RAX carry uses.
    pub(in crate::ir_lower) fn emit_reg_and32_to(&mut self, dst: u8, ra: u8, rb: u8) {
        let emit_mov32 = |buf: &mut crate::ExecutableBuffer, d: u8, s: u8| {
            let rex = (u8::from(s >= 8) << 2) | u8::from(d >= 8);
            if rex != 0 {
                buf.emit_byte(0x40 | rex);
            }
            buf.emit(&[0x89, 0xC0 | ((s & 7) << 3) | (d & 7)]);
        };
        let emit_and32 = |buf: &mut crate::ExecutableBuffer, d: u8, s: u8| {
            let rex = (u8::from(s >= 8) << 2) | u8::from(d >= 8);
            if rex != 0 {
                buf.emit_byte(0x40 | rex);
            }
            buf.emit(&[0x21, 0xC0 | ((s & 7) << 3) | (d & 7)]);
        };
        if dst == ra {
            emit_and32(&mut self.buf, dst, rb);
        } else if dst == rb {
            emit_and32(&mut self.buf, dst, ra);
        } else {
            emit_mov32(&mut self.buf, dst, ra);
            emit_and32(&mut self.buf, dst, rb);
        }
    }

    pub(in crate::ir_lower) fn gp_load_index_rcx(&mut self, id: NodeId) {
        if self.test_and_remat.get(id as usize).copied().unwrap_or(false) {
            if let Some(node) = self.graph.nodes.get(id as usize) {
                if node.op == Op::Add && node.ty == IrType::Int && node.inputs.len() >= 2 {
                    let (a, b) = (node.inputs[0], node.inputs[1]);
                    let folded = match (
                        self.graph.nodes.get(a as usize).map(|n| &n.op),
                        self.graph.nodes.get(b as usize).map(|n| &n.op),
                    ) {
                        (_, Some(Op::Const(raw))) => Some((a, *raw as i32)),
                        (Some(Op::Const(raw)), _) => Some((b, *raw as i32)),
                        _ => None,
                    };
                    if let Some((base, k)) = folded {
                        if k == 0 {
                            self.gp_load_index_rcx(base);
                            return;
                        }
                        if !self.carry_names(base)
                            && !self.tail_carry.is_some_and(|(p, _, _)| p == base)
                        {
                            if let Some(r_base) = self.resident_gpr(base) {
                                self.note_rcx_written();
                                if r_base >= 8 {
                                    self.buf.emit_byte(0x41); // REX.B
                                }
                                self.buf.emit_byte(0x8D); // LEA ECX, [r_base + disp]
                                let rm = r_base & 7;
                                if let Ok(imm8) = i8::try_from(k) {
                                    if rm == 4 {
                                        self.buf.emit(&[0x4C, 0x24, imm8 as u8]);
                                    } else {
                                        self.buf.emit(&[0x48 | rm, imm8 as u8]);
                                    }
                                } else if rm == 4 {
                                    self.buf.emit(&[0x8C, 0x24]);
                                    self.buf.emit(&k.to_le_bytes());
                                } else {
                                    self.buf.emit_byte(0x88 | rm);
                                    self.buf.emit(&k.to_le_bytes());
                                }
                                self.index_zx_at = Some(self.buf.pos());
                                return;
                            }
                        }
                        self.gp_load_index_rcx(base);
                        if let Ok(imm8) = i8::try_from(k) {
                            self.buf.emit(&[0x83, 0xC1, imm8 as u8]); // ADD ECX, imm8
                        } else {
                            self.buf.emit(&[0x81, 0xC1]); // ADD ECX, imm32
                            self.buf.emit(&k.to_le_bytes());
                        }
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                }
            }
        }
        if let Some((x, mask)) = self.fused_index_and.get(id as usize).copied().flatten() {
            self.emit_fused_index_rcx(x, mask);
            return;
        }
        if let Some((a, b)) = self.fused_index_reg_and.get(id as usize).copied().flatten() {
            match (self.resident_gpr(a), self.resident_gpr(b)) {
                (Some(ra), Some(rb)) => {
                    self.emit_reg_and32_to(RCX, ra, rb);
                    self.note_rcx_written();
                    self.index_zx_at = Some(self.buf.pos());
                    return;
                }
                (None, Some(rb)) | (Some(rb), None) if rb != RCX && rb != RAX => {
                    let carried = if self.resident_gpr(a).is_none() { a } else { b };
                    let is_carried = matches!(self.tail_carry, Some((p, ..)) if p == carried)
                        || matches!(self.live_carry, Some((p, _, RAX, _)) if p == carried);
                    if is_carried {
                        self.gp_load_value(RAX, carried);
                        self.emit_reg_and32_to(RCX, RAX, rb);
                        self.note_rcx_written();
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                    self.gp_load_index_rcx(carried);
                    self.emit_reg_and32_to(RCX, RCX, rb);
                    self.note_rcx_written();
                    self.index_zx_at = Some(self.buf.pos());
                    return;
                }
                (ra, rb) => {
                    let a_carried = matches!(self.tail_carry, Some((p, ..)) if p == a)
                        || matches!(self.live_carry, Some((p, _, RAX, _)) if p == a);
                    let b_carried = matches!(self.tail_carry, Some((p, ..)) if p == b)
                        || matches!(self.live_carry, Some((p, _, RAX, _)) if p == b);
                    let (first, second, second_reg) = if b_carried && !a_carried {
                        (b, a, ra)
                    } else {
                        (a, b, rb)
                    };
                    self.gp_load_index_rcx(first);
                    if let Some(rs) = second_reg.filter(|&r| r != RCX) {
                        self.emit_reg_and32_to(RCX, RCX, rs);
                    } else if let Ok(off) = self.planned_slot_off(second) {
                        self.buf.emit_byte(0x23); // AND ECX, dword [rbp - off]
                        self.emit_rbp_modrm_disp(RCX, off);
                    } else {
                        self.gp_load_value(RAX, second);
                        self.emit_reg_and32_to(RCX, RCX, RAX);
                    }
                    self.note_rcx_written();
                    self.index_zx_at = Some(self.buf.pos());
                    return;
                }
            }
        }
        let rax_carried = matches!(self.tail_carry, Some((prod, ..)) if prod == id)
            || matches!(self.live_carry, Some((prod, _, RAX, _)) if prod == id);
        if rax_carried {
            self.gp_load_value(RAX, id);
            self.buf.emit(&[0x89, 0xC1]); // MOV ECX, EAX
            self.note_rcx_written();
            self.index_zx_at = Some(self.buf.pos());
            return;
        }
        if let Some((base, disp)) = self.fused_index_add.get(id as usize).copied().flatten() {
            self.note_rcx_written();
            if let Some(rb) = self.resident_gpr(base) {
                let (bytes, len) = lea_reg_base_disp_bytes(RCX, rb, disp, false);
                self.buf.emit(&bytes[..len]);
            } else {
                let off = if self.cold_spill_nodes.contains(&base) {
                    let site = core::panic::Location::caller();
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: base },
                        format!(
                            "n{base}'s home word is cold-spill-only and not live in a register \
                             (read at {}:{})",
                            site.file(),
                            site.line(),
                        ),
                    ));
                    self.poison_slot()
                } else {
                    self.slot_of(base)
                };
                self.buf.emit_byte(0x8B);
                self.emit_rbp_modrm_disp(RCX, off);
                if disp != 0 {
                    if let Ok(imm8) = i8::try_from(disp) {
                        self.buf.emit(&[0x83, 0xC1, imm8 as u8]); // ADD ECX, imm8
                    } else {
                        self.buf.emit(&[0x81, 0xC1]); // ADD ECX, imm32
                        self.buf.emit(&disp.to_le_bytes());
                    }
                }
            }
            self.index_zx_at = Some(self.buf.pos());
            return;
        }
        let carried = matches!(self.live_carry, Some((prod, ..)) if prod == id)
            || matches!(self.deferred_rcx, Some((prod, ..)) if prod == id);
        if carried {
            self.gp_load_value(RCX, id);
            if !self.poison_int_high_on && self.index_known_nonneg_i32_masked(id) {
                self.index_zx_at = Some(self.buf.pos());
            }
            return;
        }
        self.note_rcx_written();
        if self.const_imm_on {
            if let Some(Op::Const(val)) = self.graph.nodes.get(id as usize).map(|n| &n.op) {
                // MOV ECX, imm32 (the low half; the high half becomes zero).
                let v = *val as u32;
                self.buf.emit_byte(0xB9);
                self.buf.emit(&v.to_le_bytes());
                self.index_zx_at = Some(self.buf.pos());
                return;
            }
        }
        match self.resident_gpr(id) {
            Some(src) => {
                if src == RCX && (self.gp_zx32_mask & (1u16 << RCX)) != 0 {
                    self.index_zx_at = Some(self.buf.pos());
                    return;
                }
                // MOV ECX, r32 (`89 /r`, REX.R for an extended source).
                if src >= 8 {
                    self.buf.emit_byte(0x44);
                }
                self.buf.emit(&[0x89, 0xC0 | ((src & 7) << 3) | (RCX & 7)]);
            }
            None => {
                if self.cold_spill_nodes.contains(&id) {
                    let site = core::panic::Location::caller();
                    self.latch_bailout(Bailout::with_context(
                        BailoutReason::UnallocatedValue { node: id },
                        format!(
                            "n{id}'s home word is cold-spill-only and not live in a register \
                             (read at {}:{})",
                            site.file(),
                            site.line(),
                        ),
                    ));
                    let off = self.poison_slot();
                    self.buf.emit_byte(0x8B);
                    self.emit_rbp_modrm_disp(RCX, off);
                    self.index_zx_at = Some(self.buf.pos());
                    return;
                }
                let off = self.slot_of(id);
                if self.publish_reload_elide_on
                    && !self
                        .publish_reload_excluded
                        .get(id as usize)
                        .copied()
                        .unwrap_or(true)
                    && self
                        .rax_home_mirror
                        .is_some_and(|(src, home, _, end)| {
                            home == off && end == self.buf.pos() && src <= 15
                        })
                {
                    if let Some((src, _, _, _)) = self.rax_home_mirror {
                        if !(src == RCX && (self.gp_zx32_mask & (1u16 << RCX)) != 0) {
                            if src >= 8 {
                                self.buf.emit_byte(0x44);
                            }
                            self.buf.emit(&[0x89, 0xC0 | ((src & 7) << 3) | (RCX & 7)]);
                        }
                        self.index_zx_at = Some(self.buf.pos());
                        return;
                    }
                }
                // MOV ECX, dword [rbp - off]: the home word's low half.
                self.buf.emit_byte(0x8B);
                self.emit_rbp_modrm_disp(RCX, off);
            }
        }
        self.index_zx_at = Some(self.buf.pos());
    }

    /// An array address consumes the full register. Only an observed
    /// zero-extending write can let the selected index bypass staging.
    pub(in crate::ir_lower) fn load_array_index(&mut self, id: NodeId, allow_resident: bool) -> u8 {
        if allow_resident {
            if let Some(reg) = self.resident_array_index(id) {
                self.gp_reg_reads += 1;
                return reg;
            }
        }
        self.gp_load_index_rcx(id);
        RCX
    }

    pub(in crate::ir_lower) fn resident_array_index(&self, id: NodeId) -> Option<u8> {
        if !self.reg_alloc_on
            || self.carry_names(id)
            || self
                .tail_carry
                .is_some_and(|(producer, _, _)| producer == id)
        {
            return None;
        }
        self.resident_gpr(id).filter(|&reg| {
            !matches!(reg, RAX | RCX | RDX | RSP)
                && self.gp_reg_owner.get(reg as usize).copied().flatten() == Some(id)
                && self.gp_zx32_mask & (1u16 << reg) != 0
        })
    }

    pub(in crate::ir_lower) fn normalize_rcx_index(&mut self) {
        if self.index_zx_at.take() != Some(self.buf.pos()) {
            self.buf.emit(&[0x89, 0xC9]); // MOV ECX, ECX
        }
    }

    pub(in crate::ir_lower) fn gc_free_loop_blocks_if_osr_header(
        &self,
        block_idx: usize,
    ) -> Option<Vec<bool>> {
        self.w4_gc_free_loop_blocks(block_idx)
    }

    pub(in crate::ir_lower) fn loop_has_other_gpr_holder(
        &self,
        in_loop: &[bool],
        owner: NodeId,
        reg: u8,
    ) -> bool {
        let nb = self.schedule.blocks.len();
        self.gp_reg_of.iter().enumerate().any(|(id, &assigned)| {
            id != owner as usize
                && assigned == Some(reg)
                && self
                    .schedule
                    .node_to_block
                    .get(id)
                    .copied()
                    .is_some_and(|b| b < nb && in_loop.get(b).copied().unwrap_or(false))
        })
    }

    pub(in crate::ir_lower) fn node_used_in_blocks(&self, nid: NodeId, in_loop: &[bool]) -> bool {
        let nb = self.schedule.blocks.len().min(in_loop.len());
        (0..nb).any(|b| {
            in_loop[b]
                && self.schedule.blocks.get(b).is_some_and(|blk| {
                    blk.nodes
                        .iter()
                        .chain(blk.terminator.iter())
                        .any(|&uid| {
                            self.graph
                                .nodes
                                .get(uid as usize)
                                .is_some_and(|un| un.op != Op::Dead && un.inputs.contains(&nid))
                        })
                })
        })
    }

    pub(in crate::ir_lower) fn emit_preheader_ref_invariant_hoists(&mut self, block_idx: usize) {
        self.w4_emit_preheader_ref_invariant_hoists(block_idx);
    }
}
