// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Pure matcher for leaf `try { return arr[idx]; } catch (ArrayIndexOutOfBoundsException | IndexOutOfBoundsException e) { return const; }` methods.

use super::{CmpOp, IrBuilder, IrType, MemKind, NodeId, Op};
use crate::bytecode_analysis::insn_len;

/// Matched plan for a pure leaf array-load with an index-bounds catch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoundsCatchLeafPlan {
    /// Body-relative bytecode pc of the single `ArrayLoad` (`0x2e..=0x35`).
    pub load_pc: usize,
    /// Constant returned by the catch handler (`iconst_*`, `bipush`, `sipush`, `lconst_*`, or `0` for `aconst_null`).
    pub fallback_const: i64,
}

fn is_disallowed_leaf_op(op: u8) -> bool {
    matches!(
        op,
        // stores (local, array, iinc, putstatic, putfield)
        0x36..=0x56 | 0x84 | 0xb3 | 0xb5
        // branches, ret, switches, ifnull/ifnonnull, goto_w/jsr_w
        | 0x99..=0xab | 0xc6..=0xc9
        // invokes
        | 0xb6..=0xba
        // allocations
        | 0xbb | 0xbc | 0xbd | 0xc5
        // athrow, monitors, wide, unused/reserved
        | 0xbf | 0xc2..=0xc4 | 0xca..=0xff
    )
}

fn expected_return_for_array_load(op: u8) -> Option<u8> {
    match op {
        0x2e | 0x33 | 0x34 | 0x35 => Some(0xac), // iaload/baload/caload/saload -> ireturn
        0x2f => Some(0xad),                      // laload -> lreturn
        0x30 => Some(0xae),                      // faload -> freturn
        0x31 => Some(0xaf),                      // daload -> dreturn
        0x32 => Some(0xb0),                      // aaload -> areturn
        _ => None,
    }
}

/// Match a pure leaf `try { return arr[idx]; } catch (AIOOBE | IOB e) { return const; }` body.
pub fn bounds_catch_leaf_plan(
    code: &[u8],
    code_len: usize,
    start_pc: usize,
    end_pc: usize,
    handler_pc: usize,
) -> Option<BoundsCatchLeafPlan> {
    if code_len > code.len()
        || start_pc >= end_pc
        || end_pc > code_len
        || handler_pc < end_pc
        || handler_pc >= code_len
    {
        return None;
    }

    // Straight-line prefix before `start_pc`, if any.
    let mut pc = 0usize;
    while pc < start_pc {
        let op = code[pc];
        if is_disallowed_leaf_op(op) || matches!(op, 0x2e..=0x35 | 0xac..=0xb1) {
            return None;
        }
        let len = insn_len(code, pc)?;
        pc = pc.checked_add(len)?;
    }
    if pc != start_pc {
        return None;
    }

    // Straight-line `[start_pc..end_pc)` with one `ArrayLoad` followed by `*return`.
    let mut load_pc = None;
    let mut expected_ret = None;
    while pc < end_pc {
        let op = code[pc];
        if let Some(ret_op) = expected_return_for_array_load(op) {
            if load_pc.is_some() {
                return None;
            }
            load_pc = Some(pc);
            expected_ret = Some(ret_op);
            pc += 1;
            continue;
        }
        if matches!(op, 0xac..=0xb1) {
            // Only allowed immediately after `load_pc` as the final instruction of `try`.
            if load_pc.is_some_and(|lp| lp + 1 == pc && Some(op) == expected_ret && pc + 1 == end_pc)
            {
                pc += 1;
                break;
            }
            return None;
        }
        if load_pc.is_some() || is_disallowed_leaf_op(op) {
            return None;
        }
        let len = insn_len(code, pc)?;
        pc = pc.checked_add(len)?;
    }

    let load_pc = load_pc?;
    let ret_op = expected_ret?;
    if pc != end_pc {
        return None;
    }
    // `try` may end right after `ArrayLoad` (before `*return`) or right after `*return`.
    if end_pc == load_pc + 1 {
        if load_pc + 1 >= code_len || code[load_pc + 1] != ret_op {
            return None;
        }
    } else if end_pc != load_pc + 2 {
        return None;
    }

    // Handler `[handler_pc..]`: `astore_0..3` / `astore <n>` / `pop`, then constant push, then matching `*return`.
    let mut hpc = handler_pc;
    let pop_len = match code[hpc] {
        0x4b..=0x4e | 0x57 => 1usize,
        0x3a => 2usize,
        _ => return None,
    };
    hpc = hpc.checked_add(pop_len)?;
    if hpc >= code_len {
        return None;
    }

    let (fallback_const, const_len) = match code[hpc] {
        0x01 if ret_op == 0xb0 => (0i64, 1usize),
        op @ 0x02..=0x08 if ret_op == 0xac => ((op as i64) - 3, 1usize),
        op @ 0x09..=0x0a if ret_op == 0xad => ((op - 0x09) as i64, 1usize),
        0x10 if ret_op == 0xac && hpc + 1 < code_len => ((code[hpc + 1] as i8) as i64, 2usize),
        0x11 if ret_op == 0xac && hpc + 2 < code_len => (
            i16::from_be_bytes([code[hpc + 1], code[hpc + 2]]) as i64,
            3usize,
        ),
        _ => return None,
    };
    hpc = hpc.checked_add(const_len)?;
    if hpc >= code_len || code[hpc] != ret_op {
        return None;
    }

    Some(BoundsCatchLeafPlan {
        load_pc,
        fallback_const,
    })
}

impl IrBuilder {
    /// Lower a `bounds_catch_leaf` `ArrayLoad` at `pc` with explicit null + bounds
    /// checks that merge with `fallback_const` on OOB instead of deopting.
    pub(in crate::ir) fn try_lower_bounds_catch_leaf(
        &mut self,
        pc: usize,
        kind: MemKind,
        ty: IrType,
        array: NodeId,
        index: NodeId,
    ) -> bool {
        let Some(fallback) = self.bounds_catch_leaf_loads.get(&pc).copied() else {
            return false;
        };
        let fallback_node = match ty {
            IrType::Int => self.iconst(fallback),
            IrType::Long => self.lconst(fallback),
            IrType::Ref => self.aconst_null(),
            _ => return false,
        };
        let mem_before = self.mem;
        let needs_null_guard = self
            .graph
            .nodes
            .get(array as usize)
            .is_none_or(|n| !crate::ir_check_elim::definitely_non_null(&n.op));
        let mut len_inputs = vec![self.ctrl, mem_before, array];
        if needs_null_guard && self.has_frame_state_at(pc) {
            let null = self.aconst_null();
            let non_null = self.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![array, null], pc);
            let guard = self.graph.add(
                Op::Guard { bci: pc },
                IrType::Void,
                vec![self.ctrl, non_null],
                Some(pc),
            );
            len_inputs.push(guard);
        }
        let len = self
            .graph
            .add(Op::ArrayLength, IrType::Int, len_inputs, Some(pc));

        let zero = self.iconst(0);
        let cmp_lt = self.add_data(Op::Cmp(CmpOp::Lt), IrType::Int, vec![index, zero], pc);
        let if_lt = self
            .graph
            .add(Op::If, IrType::Control, vec![self.ctrl, cmp_lt], Some(pc));
        let oob_lt = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![if_lt], Some(pc));
        let non_neg = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![if_lt], Some(pc));

        let cmp_ge = self.add_data(Op::Cmp(CmpOp::Ge), IrType::Int, vec![index, len], pc);
        let if_ge = self
            .graph
            .add(Op::If, IrType::Control, vec![non_neg, cmp_ge], Some(pc));
        let oob_ge = self
            .graph
            .add(Op::Proj(0), IrType::Control, vec![if_ge], Some(pc));
        let in_bounds = self
            .graph
            .add(Op::Proj(1), IrType::Control, vec![if_ge], Some(pc));

        let load = self.graph.add(
            Op::ArrayLoad(kind),
            ty,
            vec![in_bounds, mem_before, array, index],
            Some(pc),
        );
        self.note_aaload_element_facts(load, array);

        let oob_merge = self
            .graph
            .add(Op::Merge, IrType::Control, vec![oob_lt, oob_ge], Some(pc));
        let exit_merge = self.graph.add(
            Op::Merge,
            IrType::Control,
            vec![in_bounds, oob_merge],
            Some(pc),
        );
        let mem_phi = self.graph.add(
            Op::Phi,
            IrType::Memory,
            vec![exit_merge, load, mem_before],
            Some(pc),
        );
        let val_phi = self.graph.add(
            Op::Phi,
            ty,
            vec![exit_merge, load, fallback_node],
            Some(pc),
        );
        self.ctrl = exit_merge;
        self.mem = mem_phi;
        self.push(val_phi);
        true
    }
}

#[cfg(test)]
mod tests;
