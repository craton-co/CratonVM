// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Profile-guided pruning of untaken `tableswitch` / `lookupswitch` arms.

use super::*;
use std::cell::RefCell;

type TopLevelSwitchFeed = (usize, u64, Vec<(usize, usize)>);

thread_local! {
    static TOP_LEVEL_PRUNED_SWITCH_EDGES: RefCell<Option<TopLevelSwitchFeed>> =
        const { RefCell::new(None) };
}

/// Decode a `tableswitch` / `lookupswitch` instruction at `pc` into
/// `(instr_len, default_target, case_targets)` for external profiling crates.
pub fn decode_switch_summary(
    code: &[u8],
    code_len: usize,
    pc: usize,
) -> Option<(usize, usize, Vec<usize>)> {
    let table = crate::bytecode_analysis::switch_table(code, code_len, pc)?;
    let case_targets = table.cases.into_iter().map(|(_, t)| t).collect();
    Some((table.len, table.default, case_targets))
}

/// Fast FNV-1a digest matching `(code_len, code)` between a compile request
/// wrapper and [`IrBuilder::build`] so nested compiles never consume an outer
/// compile's switch feed.
pub fn switch_feed_bytecode_hash(code: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in code {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Scope untaken `(switch_pc, target_pc)` edges for the matching top-level
/// `IrBuilder::build` running inside `f`, restoring the outer slot on exit.
pub fn with_top_level_pruned_switch_edges<R>(
    code: &[u8],
    edges: Vec<(usize, usize)>,
    f: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<TopLevelSwitchFeed>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TOP_LEVEL_PRUNED_SWITCH_EDGES.with(|slot| {
                if let Ok(mut guard) = slot.try_borrow_mut() {
                    *guard = self.0.take();
                }
            });
        }
    }
    let next = (!edges.is_empty()).then(|| (code.len(), switch_feed_bytecode_hash(code), edges));
    let prev = TOP_LEVEL_PRUNED_SWITCH_EDGES.with(|slot| {
        slot.try_borrow_mut()
            .ok()
            .and_then(|mut g| std::mem::replace(&mut *g, next))
    });
    let _restore = Restore(prev);
    f()
}

impl IrBuilder {
    /// Populate top-level pruned `(switch_pc, target_pc)` edges directly (used
    /// by unit tests; production compiles use [`with_top_level_pruned_switch_edges`]).
    pub fn set_top_level_pruned_switch_edges(&mut self, edges: Vec<(usize, usize)>) {
        self.top_level_pruned_switch_edges.clear();
        for (sw_pc, target_pc) in edges {
            self.top_level_pruned_switch_edges
                .entry(sw_pc)
                .or_default()
                .insert(target_pc);
        }
    }
}

pub(in crate::ir) fn init_top_level_pruned_switches(
    builder: &mut IrBuilder,
    code: &[u8],
    code_len: usize,
) {
    let slice = code.get(..code_len).unwrap_or(code);
    let hash = switch_feed_bytecode_hash(slice);
    let taken = TOP_LEVEL_PRUNED_SWITCH_EDGES.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            return None;
        };
        let (len, h, _) = guard.as_ref()?;
        if *len == slice.len() && *h == hash {
            guard.take().map(|(_, _, edges)| edges)
        } else {
            None
        }
    });
    if let Some(edges) = taken {
        builder.set_top_level_pruned_switch_edges(edges);
    }
}

fn emit_eq_if(
    builder: &mut IrBuilder,
    sw_pc: usize,
    key: NodeId,
    match_val: i32,
    target: usize,
) {
    let cval = builder.iconst(i64::from(match_val));
    let cmp = builder.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![key, cval], sw_pc);
    let if_node = builder.graph.add(
        Op::If,
        IrType::Control,
        vec![builder.ctrl, cmp],
        Some(sw_pc),
    );
    let true_ctrl = builder.graph.add(
        Op::Proj(0),
        IrType::Control,
        vec![if_node],
        Some(sw_pc),
    );
    let false_ctrl = builder.graph.add(
        Op::Proj(1),
        IrType::Control,
        vec![if_node],
        Some(sw_pc),
    );
    builder.ctrl = true_ctrl;
    builder.add_merge_predecessor(target);
    builder.ctrl = false_ctrl;
}

fn emit_switch_guard(builder: &mut IrBuilder, sw_pc: usize, cmp: NodeId, is_spliced: bool) {
    let guard = builder.graph.add(
        Op::Guard { bci: sw_pc },
        IrType::Void,
        vec![builder.ctrl, cmp],
        Some(sw_pc),
    );
    if is_spliced {
        builder
            .graph
            .chain_predicate_guards
            .push((guard, crate::deopt::PredicateKind::UnstableIf as u8));
    } else if !builder.graph.unstable_if_trap_pcs.contains(&sw_pc) {
        builder.graph.unstable_if_trap_pcs.push(sw_pc);
    }
}

/// Try lowering a `tableswitch` / `lookupswitch` at `*pc` into direct `If` /
/// uncommon-trap `Guard`s using profile-pruned edges (top-level or spliced).
pub(in crate::ir) fn try_build_pruned_switch(
    builder: &mut IrBuilder,
    pc: &mut usize,
    len: usize,
    key: NodeId,
    default_target: usize,
    cases: &[(i32, usize)],
) -> bool {
    let sw_pc = *pc;
    if builder.block_walk || builder.sync_splice_open() || builder.ctrl_opt().is_none() {
        return false;
    }
    let is_spliced = !builder.splice.is_empty();
    let pruned_targets = if is_spliced {
        let can_splice = builder.splice.last().is_some_and(|frame| {
            frame.ranges.is_empty() && sw_pc >= frame.base && sw_pc < frame.end
        }) && builder.chain_state_at(sw_pc)
            && {
                let needs_chain = !builder.spliced_bodies_pure
                    || !builder.splice_committed_bases.is_empty()
                    || builder.splice_call_committed;
                !needs_chain || builder.relax_fence_by_chain(sw_pc)
            };
        if !can_splice {
            return false;
        }
        let Some(targets) = builder.splice_pruned_switch_edges.get(&sw_pc) else {
            return false;
        };
        targets.clone()
    } else {
        if !builder.has_frame_state_at(sw_pc) {
            return false;
        }
        if let Some((despec, method_key)) = builder.frozen_despec.as_ref() {
            if u32::try_from(sw_pc).is_ok_and(|b| despec.contains(method_key, b)) {
                return false;
            }
        }
        let Some(targets) = builder.top_level_pruned_switch_edges.get(&sw_pc) else {
            return false;
        };
        targets.clone()
    };

    let default_pruned = pruned_targets.contains(&default_target) && default_target >= sw_pc + len;
    let mut unpruned_cases: Vec<(i32, usize)> = Vec::new();
    let mut pruned_cases: Vec<(i32, usize)> = Vec::new();
    for &(match_val, target) in cases {
        if target == default_target {
            continue;
        }
        if pruned_targets.contains(&target) && target >= sw_pc + len {
            pruned_cases.push((match_val, target));
        } else {
            unpruned_cases.push((match_val, target));
        }
    }

    if (!default_pruned && pruned_cases.is_empty()) || unpruned_cases.len() > 4 {
        return false;
    }
    if default_pruned && unpruned_cases.is_empty() {
        return false;
    }
    if !default_pruned && unpruned_cases.is_empty() && pruned_cases.len() > 16 {
        return false;
    }

    if default_pruned {
        let Some((&(last_val, last_target), rest)) = unpruned_cases.split_last() else {
            return false;
        };
        for &(mval, target) in rest {
            emit_eq_if(builder, sw_pc, key, mval, target);
        }
        let cval = builder.iconst(i64::from(last_val));
        let eq = builder.add_data(Op::Cmp(CmpOp::Eq), IrType::Int, vec![key, cval], sw_pc);
        emit_switch_guard(builder, sw_pc, eq, is_spliced);
        builder.add_merge_predecessor(last_target);
    } else {
        for &(mval, target) in &unpruned_cases {
            emit_eq_if(builder, sw_pc, key, mval, target);
        }
        for &(mval, _) in &pruned_cases {
            let cval = builder.iconst(i64::from(mval));
            let ne = builder.add_data(Op::Cmp(CmpOp::Ne), IrType::Int, vec![key, cval], sw_pc);
            emit_switch_guard(builder, sw_pc, ne, is_spliced);
        }
        builder.add_merge_predecessor(default_target);
    }

    if !is_spliced {
        let mut recorded_targets: HashSet<usize> = pruned_cases.iter().map(|&(_, t)| t).collect();
        if default_pruned {
            recorded_targets.insert(default_target);
        }
        for target in recorded_targets {
            builder.never_taken_dead_from = builder.never_taken_dead_from.min(target);
            if !builder.never_taken_edges.contains(&(sw_pc, target)) {
                builder.never_taken_edges.push((sw_pc, target));
            }
        }
    }

    builder.never_taken_pruned += 1;
    note_branch_pruned();
    builder.ctrl = NO_NODE;
    *pc = sw_pc + len;
    true
}
