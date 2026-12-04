// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {

    /// Append to `out.prog` the instructions that leave value `v` in RAX, or
    /// answer `false` for a shape [`Self::osr_entry_remat_program`] does not
    /// recompute. A value the snapshot names is read from its local, even when
    /// it is also an expression: the local is what the interpreter holds.
    pub(in crate::ir_lower) fn osr_remat_compile(
        &self,
        v: NodeId,
        locals: &[NodeId],
        policy: OsrRematPolicy,
        out: &mut OsrRemat,
        budget: &mut u32,
        depth: u32,
    ) -> bool {
        if *budget == 0 || depth > OSR_REMAT_MAX_DEPTH {
            return false;
        }
        *budget -= 1;
        let Some(node) = self.graph.nodes.get(v as usize) else {
            return false;
        };
        let ty = node.ty;
        // A reference only as a LEAF (round 15 wave 6, lane irosr2): no arm
        // below produces one, and the typed arms that take one (`Cmp`,
        // `ExactClassIs`, `ArrayLength`) check their operand types first, so a
        // reference never reaches an arithmetic instruction.
        let is_ref = ty == IrType::Ref;
        // JIT round 19 wave 4 (lane osr4, IROPS2-4): a hoisted `float` /
        // `double` / reference direct static read is re-read, before any
        // local is consulted (the cell is unchanged since the pre-header, so
        // the read IS the value; the interpreter's local, if one named it,
        // holds the same).
        if policy.static_read_wide && matches!(ty, IrType::Float | IrType::Double | IrType::Ref) {
            if let Some(insn) = self.osr_remat_wide_static_insn(v) {
                out.prog.push(insn);
                return true;
            }
        }
        if !matches!(ty, IrType::Int | IrType::Long) && !is_ref {
            return false;
        }
        let wide = ty == IrType::Long;
        // `v` is an arena node (the `get` above), so never `NO_NODE`, which an
        // unnamed local slot holds.
        if let Some(i) = locals.iter().position(|&l| l == v) {
            out.prog.push(OsrRematInsn::Local(i));
            out.leaf_locals.push(i);
            return true;
        }
        if is_ref {
            // The null constant is the one reference the stub can name itself.
            if crate::ir::is_null_const(node) {
                out.prog.push(OsrRematInsn::Imm(0));
                return true;
            }
            return false;
        }
        let ty_of = |id: NodeId| self.graph.nodes.get(id as usize).map(|n| n.ty);
        match node.op {
            Op::Const(c) => {
                out.prog.push(OsrRematInsn::Imm(c));
                true
            }
            Op::Add | Op::Sub | Op::Mul | Op::And | Op::Or | Op::Xor => {
                let op = match node.op {
                    Op::Add => OsrRematAlu::Add,
                    Op::Sub => OsrRematAlu::Sub,
                    Op::Mul => OsrRematAlu::Mul,
                    Op::And => OsrRematAlu::And,
                    Op::Or => OsrRematAlu::Or,
                    _ => OsrRematAlu::Xor,
                };
                let &[a, b] = node.inputs.as_slice() else {
                    return false;
                };
                if ty_of(a) != Some(ty) || ty_of(b) != Some(ty) {
                    return false;
                }
                if !self.osr_remat_compile_pair(a, b, locals, policy, out, budget, depth) {
                    return false;
                }
                out.prog.push(OsrRematInsn::Alu { op, wide });
                true
            }
            Op::Shl | Op::Shr | Op::UShr => {
                let op = match node.op {
                    Op::Shl => OsrRematShift::Shl,
                    Op::Shr => OsrRematShift::Shr,
                    _ => OsrRematShift::UShr,
                };
                let &[a, b] = node.inputs.as_slice() else {
                    return false;
                };
                if ty_of(a) != Some(ty) || ty_of(b) != Some(IrType::Int) {
                    return false;
                }
                if !self.osr_remat_compile_pair(a, b, locals, policy, out, budget, depth) {
                    return false;
                }
                out.prog.push(OsrRematInsn::Shift { op, wide });
                true
            }
            Op::Neg => {
                let &[a] = node.inputs.as_slice() else {
                    return false;
                };
                if ty_of(a) != Some(ty) {
                    return false;
                }
                if !self.osr_remat_compile(a, locals, policy, out, budget, depth + 1) {
                    return false;
                }
                out.prog.push(OsrRematInsn::Neg { wide });
                true
            }
            Op::ScalarIntrinsic(
                sop @ (crate::ir::ScalarOp::MinI
                | crate::ir::ScalarOp::MaxI
                | crate::ir::ScalarOp::MinL
                | crate::ir::ScalarOp::MaxL),
            ) => {
                let &[a, b] = node.inputs.as_slice() else {
                    return false;
                };
                let expected = if matches!(
                    sop,
                    crate::ir::ScalarOp::MinL | crate::ir::ScalarOp::MaxL
                ) {
                    IrType::Long
                } else {
                    IrType::Int
                };
                if ty != expected || ty_of(a) != Some(ty) || ty_of(b) != Some(ty) {
                    return false;
                }
                if !self.osr_remat_compile_pair(a, b, locals, policy, out, budget, depth) {
                    return false;
                }
                out.prog.push(OsrRematInsn::MinMax {
                    min: matches!(sop, crate::ir::ScalarOp::MinI | crate::ir::ScalarOp::MinL),
                    wide,
                });
                true
            }
            Op::I2L | Op::L2I => {
                let (from, insn) = if node.op == Op::I2L {
                    (IrType::Int, OsrRematInsn::I2L)
                } else {
                    (IrType::Long, OsrRematInsn::L2I)
                };
                let &[a] = node.inputs.as_slice() else {
                    return false;
                };
                // `I2L` is a `long`, `L2I` an `int`: the result type is the
                // other one.
                if ty == from
                    || ty_of(a) != Some(from)
                    || !self.osr_remat_compile(a, locals, policy, out, budget, depth + 1)
                {
                    return false;
                }
                out.prog.push(insn);
                true
            }
            Op::Div | Op::Rem => {
                // `[a, b]` or `[a, b, guard token]` (`ir::with_guard_token`).
                // A constant divisor other than 0 and -1 needs no guard at
                // all, so the token's block is not a precondition.
                let (a, divisor) = match node.inputs.as_slice() {
                    &[a, b] | &[a, b, _] => (a, b),
                    _ => return false,
                };
                let Some(d) = const_int_divisor(self.graph, ty, divisor) else {
                    return false;
                };
                if d == 0 || d == -1 || ty_of(a) != Some(ty) {
                    return false;
                }
                if !self.osr_remat_compile(a, locals, policy, out, budget, depth + 1) {
                    return false;
                }
                out.prog.push(OsrRematInsn::DivImm {
                    d,
                    rem: node.op == Op::Rem,
                    wide,
                });
                true
            }
            // ── Round 15 wave 6 (lane irosr2, IRO-4) ──────────────────────
            //
            // A compare's operands are both `int`, both `long` or both
            // references (`if_acmp*`, `ifnull`: a local and the null
            // constant), the `Op::Cmp` arm's width rule; a mixed pair is not
            // reasoned about. The result is the arm's `SETcc; MOVZX` 0/1.
            Op::Cmp(cc) if policy.compares => {
                let &[a, b] = node.inputs.as_slice() else {
                    return false;
                };
                let (Some(ta), Some(tb)) = (ty_of(a), ty_of(b)) else {
                    return false;
                };
                if ty != IrType::Int
                    || ta != tb
                    || !matches!(ta, IrType::Int | IrType::Long | IrType::Ref)
                {
                    return false;
                }
                if !self.osr_remat_compile_pair(a, b, locals, policy, out, budget, depth) {
                    return false;
                }
                out.prog.push(OsrRematInsn::Cmp {
                    setcc: cc.x64_cc() + 0x10,
                    wide: ta != IrType::Int,
                });
                true
            }
            Op::LCmp if policy.compares => {
                let &[a, b] = node.inputs.as_slice() else {
                    return false;
                };
                if ty != IrType::Int
                    || ty_of(a) != Some(IrType::Long)
                    || ty_of(b) != Some(IrType::Long)
                {
                    return false;
                }
                if !self.osr_remat_compile_pair(a, b, locals, policy, out, budget, depth) {
                    return false;
                }
                out.prog.push(OsrRematInsn::LCmp);
                true
            }
            Op::ExactClassIs { class_id } if policy.compares => {
                let &[obj] = node.inputs.as_slice() else {
                    return false;
                };
                if ty != IrType::Int
                    || ty_of(obj) != Some(IrType::Ref)
                    || !self.osr_remat_compile(obj, locals, policy, out, budget, depth + 1)
                {
                    return false;
                }
                out.prog.push(OsrRematInsn::ExactClassIs { class_id });
                true
            }
            // JIT round 19 (lane osr19, OSRPOLY19-2): a class-word chain head
            // live across the entry. Total like `ExactClassIs` (a null or an
            // array answers `0` with no fault; the header word is fixed at
            // allocation), so it rides the same switch.
            Op::ClassWordOf if policy.compares => {
                let &[obj] = node.inputs.as_slice() else {
                    return false;
                };
                if ty != IrType::Int
                    || ty_of(obj) != Some(IrType::Ref)
                    || !self.osr_remat_compile(obj, locals, policy, out, budget, depth + 1)
                {
                    return false;
                }
                out.prog.push(OsrRematInsn::ClassWordOf);
                true
            }
            // `[ctrl, mem, array]`. See `osr_entry_remat_program` for why the
            // array must be proven non-null unless the switch says `any`.
            Op::ArrayLength => {
                let &[_, _, arr] = node.inputs.as_slice() else {
                    return false;
                };
                if ty != IrType::Int || ty_of(arr) != Some(IrType::Ref) {
                    return false;
                }
                let proven = self
                    .graph
                    .nodes
                    .get(arr as usize)
                    .is_some_and(|n| crate::ir_check_elim::definitely_non_null(&n.op));
                let admitted = match policy.array_length {
                    OsrRematArrayLength::Off => false,
                    OsrRematArrayLength::NonNull => proven,
                    OsrRematArrayLength::Any => true,
                };
                if !admitted || !self.osr_remat_compile(arr, locals, policy, out, budget, depth + 1)
                {
                    return false;
                }
                out.prog.push(OsrRematInsn::ArrayLength);
                true
            }
            // JIT round 19 wave 2 (lane irops2, IROPS19-7): a direct static
            // read the direct-static LICM hoisted to a pre-header
            // (`Graph::licm_hoisted_static_reads`). The hoist's precondition
            // is that nothing in the loop writes the cell, so every path from
            // the pre-header to an entry inside the loop leaves it unchanged
            // (other threads aside, which the JMM lets a plain read miss or
            // see either way), and re-reading it here is the value the
            // skipped pre-header read. Two `MOV`s through the class's baked
            // statics-base cell, `emit_inline_getstatic`'s own sequence and
            // widths; total (no trap: the class was initialised at compile
            // time and its block is published). `int`-category and `long`
            // only: the stub's accumulator is a GPR (`float`/`double`/
            // reference reads keep refusing the entry, as before).
            Op::LoadStatic {
                class_id,
                field_index,
                type_tag,
                is_volatile: false,
            } if policy.static_read && self.graph.licm_hoisted_static_reads.contains(&v) => {
                let wide = match (type_tag, ty) {
                    (b'J', IrType::Long) => true,
                    (b'I' | b'Z' | b'B' | b'C' | b'S', IrType::Int) => false,
                    _ => return false,
                };
                if !crate::x64::inline_getstatic_enabled() {
                    return false;
                }
                let Some(base_cell) = self
                    .direct_helpers
                    .resolve_static_base(class_id, field_index as usize)
                else {
                    return false;
                };
                let Some((_, payload32, payload64)) = static_cell_offsets(field_index) else {
                    return false;
                };
                out.prog.push(OsrRematInsn::StaticLoad {
                    base_cell: base_cell as u64,
                    disp: if wide { payload64 } else { payload32 },
                    wide,
                });
                true
            }
            _ => false,
        }
    }

    /// Round 16 (lane matrix, MX16-1): is the `Op::Guard` node `id` at `bci`
    /// a RANGE PREDICATE (`ir_optimize::install_range_predicates`)? The shape
    /// that pass builds and nothing else does: a guard at a loop header's bci
    /// naming a frame at that bci, whose condition is `Cmp(Le | Lt)[x, len]`
    /// with `len` an `ArrayLength` at the same bci. Its failure resumes at the
    /// header with the loop-entry state, which the interpreter then runs.
    pub(in crate::ir_lower) fn op_guard_is_range_predicate(&self, id: NodeId, bci: usize) -> bool {
        if self.pc_is_in_a_spliced_body(bci) || !self.is_loop_header_bci(bci) {
            return false;
        }
        let nodes = &self.graph.nodes;
        let Some(g) = nodes.get(id as usize) else {
            return false;
        };
        if g.bytecode_pc != Some(bci)
            || !g
                .frame_snapshot
                .and_then(|si| self.graph.safepoints.get(si as usize))
                .is_some_and(|sp| sp.bci == bci)
        {
            return false;
        }
        let Some(cn) = g.inputs.get(1).and_then(|&c| nodes.get(c as usize)) else {
            return false;
        };
        if !matches!(cn.op, Op::Cmp(CmpOp::Le) | Op::Cmp(CmpOp::Lt)) || cn.inputs.len() != 2 {
            return false;
        }
        nodes.get(cn.inputs[1] as usize).is_some_and(|len| {
            len.op == Op::ArrayLength && len.bytecode_pc == Some(bci) && len.inputs.len() == 3
        })
    }
}
