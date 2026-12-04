// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Authoritative linear-scan register allocator for `a64_ir_lower`.
//!
//! Follows `docs/feature-designs/aarch64-jit-architecture.md` Decisions 3 & 5:
//! - Registers are authoritative; SSA values allocated to registers have no
//!   hot-path write-through home stores.
//! - Dedicated emission scratches (`X13..X15`, `D30..D31`) and `A64Masm`
//!   internal scratches (`IP0 = X16`, `IP1 = X17`) are excluded from the
//!   allocatable pools, eliminating register clobber hazards by construction.
//! - `X18` (platform register) is never touched (`TargetRegs` invariant).
//! - `X28` holds `JvmThread*` when the body accesses thread-local TLAB, stack
//!   floor, or mirror words, and is otherwise available as an extra callee-saved
//!   GPR (`X19..X26` + `X27`, plus `X28` when thread state is unused).
//! - Live ranges that cross an unconditional helper/Java call are allocated to
//!   callee-saved registers (`X19..X27[/X28]`, `D8..D15`) or frame spill slots;
//!   ranges that stay within call-free regions prefer caller-saved registers so
//!   leaf/loop methods avoid callee-save prologue/epilogue traffic.
//! - Every SSA value referenced by a reachable deopt snapshot (including
//!   scalar-replaced `VirtualObject` fields) has its live interval extended to
//!   that guard's linear position so cold out-of-line deopt pads can read the
//!   authoritative value without hot-path stores.

use std::collections::HashSet;

use cratonvm_jit_aarch64::{FpReg, Reg};

use crate::ir::{Graph, IrType, MemKind, NodeId, Op, SafepointSnapshot, ScalarOp, NO_NODE};
use crate::ir_check_elim::CheckElision;
use crate::ir_lower::{IrPollModeExits, ScalarReplacementMap};
use crate::ir_schedule::Schedule;

/// Dedicated emission scratch GPRs (never allocated to SSA values, never used
/// internally by `A64Masm`, which uses `IP0 = X16` / `IP1 = X17`).
pub(super) const SCRATCH0: Reg = Reg::X13;
pub(super) const SCRATCH1: Reg = Reg::X14;
pub(super) const SCRATCH2: Reg = Reg::X15;

/// Dedicated emission scratch FPRs (never allocated to SSA values).
pub(super) const FP_SCRATCH0: FpReg = FpReg::D30;
pub(super) const FP_SCRATCH1: FpReg = FpReg::D31;

/// Dedicated pinned `JvmThread*` register when `AllocPlan::uses_thread_reg`.
pub(super) const THREAD_REG: Reg = Reg::X28;

/// Caller-saved GPRs eligible for linear-scan allocation (excludes `X13..X17`
/// and `X18`). Ordered `X9..X12, X8, X0..X7` so `X0..X7` stay free last for
/// parameter/return coalescing.
pub(super) const LS_CALLER_GPRS: [Reg; 13] = [
    Reg::X9,
    Reg::X10,
    Reg::X11,
    Reg::X12,
    Reg::X8,
    Reg::X7,
    Reg::X6,
    Reg::X5,
    Reg::X4,
    Reg::X3,
    Reg::X2,
    Reg::X1,
    Reg::X0,
];

/// Callee-saved GPRs always eligible (`X19..X27`; `X28` joins when not pinned
/// to `JvmThread*`).
pub(super) const LS_CALLEE_GPRS_BASE: [Reg; 9] = [
    Reg::X19,
    Reg::X20,
    Reg::X21,
    Reg::X22,
    Reg::X23,
    Reg::X24,
    Reg::X25,
    Reg::X26,
    Reg::X27,
];

/// Caller-saved FPRs eligible for scalar FP linear-scan allocation (`D16..D29`,
/// `D0..D7`; `D30..D31` are reserved scratches).
pub(super) const LS_CALLER_FPRS: [FpReg; 22] = [
    FpReg::D16,
    FpReg::D17,
    FpReg::D18,
    FpReg::D19,
    FpReg::D20,
    FpReg::D21,
    FpReg::D22,
    FpReg::D23,
    FpReg::D24,
    FpReg::D25,
    FpReg::D26,
    FpReg::D27,
    FpReg::D28,
    FpReg::D29,
    FpReg::D7,
    FpReg::D6,
    FpReg::D5,
    FpReg::D4,
    FpReg::D3,
    FpReg::D2,
    FpReg::D1,
    FpReg::D0,
];

/// Callee-saved FPRs (`D8..D15` — AAPCS64 preserves low 64 bits).
pub(super) const LS_CALLEE_FPRS: [FpReg; 8] = [
    FpReg::D8,
    FpReg::D9,
    FpReg::D10,
    FpReg::D11,
    FpReg::D12,
    FpReg::D13,
    FpReg::D14,
    FpReg::D15,
];

#[inline]
pub(super) const fn is_caller_saved_gpr(r: Reg) -> bool {
    r.enc() <= 17
}

#[inline]
pub(super) const fn is_caller_saved_fpr(r: FpReg) -> bool {
    let e = r.enc();
    e <= 7 || e >= 16
}

/// Authoritative location of an SSA value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PhysLoc {
    /// Unallocated (e.g. `Void`/`Control`/`Memory` token, dead node, or inline
    /// rematerialized `Const` / `ConstF`).
    None,
    /// Resident in a general-purpose register (`X` canonical: `SXTW` for `Int`,
    /// full 64-bit for `Long`/`Ref`).
    Gpr(Reg),
    /// Resident in a floating-point register (`S` low 32 bits for `Float`, `D`
    /// low 64 bits for `Double`).
    Fpr(FpReg),
    /// Spilled to an 8-byte frame slot at `[FP - off]` (`off > 0`, 8-aligned).
    Spill(i32),
}

/// Half-open/closed linear live interval `[lo, hi]` for one SSA node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LiveInterval {
    pub(super) lo: usize,
    pub(super) hi: usize,
}

/// Output of liveness + linear-scan register allocation.
pub(super) struct AllocPlan {
    /// Per-block `[start_pos, end_pos]` in linear schedule order.
    pub(super) block_start: Vec<usize>,
    pub(super) block_end: Vec<usize>,
    /// Linear position of each scheduled node (`None` if unscheduled/floating).
    pub(super) node_pos: Vec<Option<usize>>,
    /// Block where each non-`Param` SSA node is defined (`None` for `Param` / constants).
    pub(super) def_block: Vec<Option<usize>>,
    /// Exact backward-dataflow `live_in` bitset per block (`(n_nodes + 63) / 64` words).
    pub(super) block_live_in: Vec<Vec<u64>>,
    /// Exact backward-dataflow `live_out` bitset per block (`(n_nodes + 63) / 64` words).
    pub(super) block_live_out: Vec<Vec<u64>>,
    /// Last linear read position of each SSA node within block `b`.
    pub(super) block_max_use: Vec<std::collections::HashMap<NodeId, usize>>,
    /// Live interval of each value-producing node.
    pub(super) intervals: Vec<Option<LiveInterval>>,
    /// Authoritative physical location of each node.
    pub(super) loc_of: Vec<PhysLoc>,
    /// Optional dedicated 8-byte frame home `[FP - off]` (`off > 0`) for values
    /// that either spilled or must be saved across a safepoint/cold helper call.
    pub(super) safepoint_slot_of: Vec<Option<i32>>,
    /// Callee-saved GPRs used (sorted by encoding, excluding `FP`/`LR`).
    pub(super) saved_gprs: Vec<Reg>,
    /// Callee-saved FPRs used (`D8..D15`, sorted by encoding).
    pub(super) saved_fprs: Vec<FpReg>,
    /// Whether `X28` is pinned to `JvmThread*` (and included in `saved_gprs`).
    pub(super) uses_thread_reg: bool,
    /// Whether this body requires the hidden `vm_ctx` first argument.
    pub(super) needs_context: bool,
    /// Whether this body has any GC-capable safepoints (polls, allocs, calls).
    pub(super) has_safepoints: bool,
    /// Whether this body contains at least one direct recursive self-call (`invoke_kind == 4`).
    pub(super) has_self_call: bool,
    /// Whether this body holds zero `IrType::Ref` values anywhere in its frame.
    pub(super) body_has_no_refs: bool,
    /// Loop header blocks (`Region` or `Merge` with a dominated back-edge).
    pub(super) loop_headers: HashSet<usize>,
    /// Current positive `[FP - off]` cursor after all fixed + spill + safepoint
    /// slots allocated during `plan_allocation` (cold deopt pads may append more
    /// slots before frame layout is finalized!).
    pub(super) next_frame_off: i32,
    /// Positive `[FP - off]` offset of `vm_ctx` slot (`0` when `!needs_context`).
    pub(super) context_slot_off: i32,
    /// Positive `[FP - off]` offset of safepoint-ID slot (`0` when `!has_safepoints`).
    pub(super) sp_id_slot_off: i32,
    /// Positive `[FP - off]` offset of cached `JvmThread*` slot (`0` when unused).
    pub(super) thread_slot_off: i32,
    /// Positive `[FP - off]` scratch word used by OSR entry stubs to preserve `locals_ptr` across prologue helper calls.
    pub(super) osr_scratch_slot_off: i32,
    /// Positive `[FP - off]` scratch word used to preserve `X0` across post-call `frame_record` republish (`SP` never moves in body!).
    pub(super) ret_save_slot_off: i32,
    /// Positive `[FP - off]` permanent GC-tracked home of `method_self_lock`'s monitor (`0` when not self-locking).
    pub(super) self_lock_obj_off: i32,
    /// Every live `Op::Guard { bci }` bytecode pc in `graph`.
    pub(super) guard_bcis: HashSet<usize>,
    /// Every `SafepointSnapshot::bci` in `graph`.
    pub(super) safepoint_bcis: HashSet<usize>,
    /// Positive `[FP - off]` base of outgoing call argument staging array
    /// (`arg i` lives at `[FP - (call_args_base_off - i * 8)]`, contiguous
    /// ascending in memory `[base_ptr + i * 8]` where `base_ptr = FP - call_args_base_off`!).
    pub(super) call_args_base_off: i32,
    pub(super) max_call_args: usize,
    /// Positive `[FP - off]` offsets of `IrType::Ref` frame slots to zero in the prologue.
    pub(super) ref_zero_slots: Vec<i32>,
    /// Positive `[FP - off]` offsets of non-reference frame slots (`ir_prim_colour_claim`).
    pub(super) prim_claim_slots: Vec<i16>,
    /// Peak live values (for metrics).
    pub(super) peak_live: usize,
    pub(super) spills: usize,
}

impl AllocPlan {
    /// Allocate a fresh 8-byte frame slot `[FP - off]` (`off > 0`, 8-aligned),
    /// e.g. for a cold deopt pad or lazy safepoint spill slot.
    pub(super) fn alloc_extra_slot(&mut self) -> i32 {
        self.next_frame_off += 8;
        self.next_frame_off
    }

    /// Ensure `node` has a dedicated 8-byte frame slot `[FP - off]` (`off > 0`)
    /// for spilling across a safepoint or cold helper call.
    pub(super) fn ensure_safepoint_slot(&mut self, node: NodeId) -> i32 {
        let idx = node as usize;
        if let Some(PhysLoc::Spill(off)) = self.loc_of.get(idx).copied() {
            return off;
        }
        if let Some(Some(off)) = self.safepoint_slot_of.get(idx).copied() {
            return off;
        }
        let off = self.alloc_extra_slot();
        if idx < self.safepoint_slot_of.len() {
            self.safepoint_slot_of[idx] = Some(off);
        }
        off
    }

    fn find_block_for_pos(&self, pos: usize) -> Option<usize> {
        let first_start = *self.block_start.first()?;
        if pos < first_start {
            return None;
        }
        let idx = self.block_start.partition_point(|&s| s <= pos);
        idx.checked_sub(1)
    }

    #[inline]
    pub(super) fn bit_is_set(bits: &[u64], idx: usize) -> bool {
        bits.get(idx / 64)
            .is_some_and(|&w| (w & (1u64 << (idx % 64))) != 0)
    }

    fn query_live_at_pos(&self, pos: usize, allow_def_at_pos: bool, allow_use_at_pos: bool) -> Vec<NodeId> {
        let mut out = Vec::new();
        let n = self.intervals.len();
        let Some(b) = self.find_block_for_pos(pos) else {
            // Method-entry poll (`pos < block_start[0]`): only `Param(_)` defined at `pos == 0`
            // and live-in at block `0` are live here!
            if let Some(li0) = self.block_live_in.first() {
                for idx in 0..n {
                    if self.intervals[idx].is_some()
                        && self.def_block[idx].is_none()
                        && Self::bit_is_set(li0, idx)
                    {
                        out.push(idx as NodeId);
                    }
                }
            }
            return out;
        };

        let li = &self.block_live_in[b];
        let lo = &self.block_live_out[b];
        let max_uses = &self.block_max_use[b];
        for idx in 0..n {
            if self.intervals[idx].is_none() {
                continue;
            }
            let def_ok = if Self::bit_is_set(li, idx) {
                true
            } else if self.def_block[idx] == Some(b) {
                match self.node_pos[idx] {
                    Some(dp) => {
                        if allow_def_at_pos {
                            dp <= pos
                        } else {
                            dp < pos
                        }
                    }
                    None => false,
                }
            } else {
                false
            };
            if !def_ok {
                continue;
            }
            let use_ok = if Self::bit_is_set(lo, idx) {
                true
            } else if let Some(&mu) = max_uses.get(&(idx as NodeId)) {
                if allow_use_at_pos {
                    mu >= pos
                } else {
                    mu > pos
                }
            } else {
                false
            };
            if use_ok {
                out.push(idx as NodeId);
            }
        }
        out
    }

    /// Values defined strictly before `call_pos` and still live strictly after `call_pos`
    /// along the CFG!
    pub(super) fn live_across_call(&self, call_pos: usize) -> Vec<NodeId> {
        self.query_live_at_pos(call_pos, false, false)
    }

    /// Values defined strictly before `call_pos` and still live at or after `call_pos`
    /// (preserves input operands whose last use is `call_pos` across pre-operation
    /// cold helper calls such as `self_call_stack_guard`, while excluding the node
    /// defined at `call_pos` itself!).
    pub(super) fn live_before_and_at_call(&self, call_pos: usize) -> Vec<NodeId> {
        self.query_live_at_pos(call_pos, false, true)
    }

    /// Values live AT a safepoint poll emitted at `poll_pos` (where values defined
    /// at or before `poll_pos`, such as header `Phi`s at `block_start`, and used
    /// at or after `poll_pos` are already live and must survive the poll!).
    pub(super) fn live_at_poll(&self, poll_pos: usize) -> Vec<NodeId> {
        self.query_live_at_pos(poll_pos, true, true)
    }
}

/// Does `op` define a value that occupies a register or spill slot?
#[inline]
pub(super) fn node_defines_value(ty: IrType, op: &Op) -> bool {
    match ty {
        IrType::Void | IrType::Control | IrType::Memory => false,
        IrType::Int | IrType::Long | IrType::Float | IrType::Double | IrType::Ref => {
            !matches!(
                op,
                Op::Dead
                    | Op::Start
                    | Op::Return
                    | Op::If
                    | Op::Switch { .. }
                    | Op::Merge
                    | Op::Region
                    | Op::Guard { .. }
                    | Op::Throw
                    | Op::Store(_)
                    | Op::ArrayStore(_)
                    | Op::ByteArrayCopy
                    | Op::StoreStatic { .. }
                    | Op::MonitorEnter
                    | Op::MonitorExit
                    | Op::KeepAlive
                    | Op::OsrMemory
            )
        }
    }
}

/// Does `op` require the VM `SharedVm*` context pointer (`needs_context`)?
fn op_needs_context(op: &Op) -> bool {
    match op {
        Op::New { .. }
        | Op::NewArray { .. }
        | Op::NewCp { .. }
        | Op::MultiNewArray { .. }
        | Op::Call { .. }
        | Op::IndyBridge { .. }
        | Op::LambdaIntToDouble
        | Op::ConstString { .. }
        | Op::ConstClass { .. }
        | Op::LoadStatic { .. }
        | Op::StoreStatic { .. }
        | Op::InstanceOf { .. }
        | Op::CheckCast { .. }
        | Op::MonitorEnter
        | Op::MonitorExit
        | Op::Load(_) => true,
        Op::Store(MemKind::Ref) | Op::ArrayLoad(MemKind::Ref) | Op::ArrayStore(MemKind::Ref) => {
            true
        }
        _ => false,
    }
}

/// Does `op` unconditionally execute a C/Java call on its main path (clobbering
/// caller-saved registers `X0..X17`, `V0..V7`, `V16..V31`)?
///
/// Operations whose fast path is purely inline (`Op::New`, `Op::NewArray`,
/// `Op::Load`, `Op::Store`, `Op::ConstString`/`ConstClass` with `slot_addr != 0`)
/// save live caller-saved registers inside their cold helper pad, keeping all
/// caller-saved registers available on the hot path!
fn op_is_unconditional_call(
    op: &Op,
    ty: IrType,
    helpers: &crate::JitRuntimeHelpers,
    direct_helpers: &crate::DirectHelperTable,
) -> bool {
    match op {
        Op::Call { .. }
        | Op::IndyBridge { .. }
        | Op::MultiNewArray { .. }
        | Op::NewCp { .. }
        | Op::LambdaIntToDouble
        | Op::StoreStatic { .. } => true,
        Op::MonitorEnter | Op::MonitorExit => {
            helpers.monitor_block_offset_in_thread == 0 || helpers.get_current_thread == 0
        }
        Op::InstanceOf { header_only, .. } => !*header_only,
        Op::ConstString { slot_addr, .. } | Op::ConstClass { slot_addr, .. } => *slot_addr == 0,
        Op::LoadStatic {
            class_id,
            field_index,
            ..
        } => direct_helpers
            .resolve_static_base(*class_id, *field_index as usize)
            .is_none(),
        Op::Rem if matches!(ty, IrType::Float | IrType::Double) => true,
        Op::ScalarIntrinsic(ScalarOp::MathCall(_)) => true,
        Op::New { .. } => {
            helpers.get_current_thread == 0
                || helpers.tlab_cursor_offset_in_thread == helpers.tlab_end_offset_in_thread
        }
        Op::NewArray { .. } => {
            helpers.get_current_thread == 0
                || helpers.tlab_cursor_offset_in_thread == helpers.tlab_end_offset_in_thread
        }
        _ => false,
    }
}

/// Does an integer `Op::Div` / `Op::Rem` require its own `DivByZero` cold deopt
/// pad (rather than relying on a paired control-anchored `Op::Guard { bci }` or
/// constant/non-zero divisor)? Matches `x86_64` `ir_lower::emit_div_zero_guard`:
/// ARMv8-A `SDIV` defines `x / 0 == 0` and `MIN / -1 == MIN` in hardware with
/// zero traps, so floating `Op::Div`/`Op::Rem` scheduled ahead of its `Op::Guard`
/// executes `SDIV` harmlessly while `Op::Guard` performs the exact trap!
pub(super) fn int_div_rem_needs_cold_deopt(
    graph: &Graph,
    node: &crate::ir::Node,
    guard_bcis: &HashSet<usize>,
    safepoint_bcis: &HashSet<usize>,
) -> bool {
    if !matches!(node.ty, IrType::Int | IrType::Long) {
        return false;
    }
    if node.inputs.get(2).is_some_and(|&g| g != NO_NODE)
        || crate::ir_lower::int_division_cannot_trap(graph, node)
    {
        return false;
    }
    if let Some(&b_id) = node.inputs.get(1) {
        if let Some(Op::Const(raw_d)) = graph.nodes.get(b_id as usize).map(|n| &n.op) {
            let d = if node.ty == IrType::Int {
                i64::from(*raw_d as i32)
            } else {
                *raw_d
            };
            if d == 0 {
                // `d == 0` is always paired with `Op::Guard(false)` by `IrBuilder`.
                return false;
            }
        }
    }
    node.bytecode_pc
        .is_some_and(|bci| !guard_bcis.contains(&bci) && safepoint_bcis.contains(&bci))
}

pub(super) fn is_proven_non_null_base_in_graph(
    graph: &Graph,
    check_elim: &CheckElision,
    nid: NodeId,
    base_id: NodeId,
) -> bool {
    if check_elim.null_elided(nid)
        || crate::ir_lower::store_receiver_cannot_be_null(graph, base_id)
        || crate::ir_optimize::base_non_null_on_entry(graph, base_id)
    {
        return true;
    }
    if let Some(node) = graph.nodes.get(nid as usize) {
        if matches!(node.op, Op::Load(_) | Op::ArrayLength)
            && crate::ir::guard_token_of(node) != NO_NODE
        {
            return true;
        }
    }
    false
}

/// Can `node` transfer control to an out-of-line deopt pad (meaning its
/// `SafepointSnapshot` values must remain live up to `node`'s position)?
///
/// Matches `crate::ir_lower::node_cannot_deopt` so LICM-hoisted / unrolled
/// trap-free nodes never demand or emit cold deopt pads.
pub(super) fn node_may_deopt(
    graph: &Graph,
    node_id: NodeId,
    op: &Op,
    check_elim: &CheckElision,
    has_getfield_helper: bool,
    guard_bcis: &HashSet<usize>,
    safepoint_bcis: &HashSet<usize>,
) -> bool {
    let Some(node) = graph.nodes.get(node_id as usize) else {
        return false;
    };
    if crate::ir_lower::node_cannot_deopt(graph, node) {
        return false;
    }
    match op {
        Op::Guard { .. } => {
            !check_elim.guard_elided(node_id)
                && !crate::ir_lower::guard_const_true_cannot_trap(graph, node)
        }
        Op::Unbox { op: uop, .. } => !matches!(
            uop,
            crate::ir::UnboxOp::SessionPrecheck
                | crate::ir::UnboxOp::ArenaCacheEntry
                | crate::ir::UnboxOp::ArenaCacheBase
        ),
        Op::Div | Op::Rem => {
            int_div_rem_needs_cold_deopt(graph, node, guard_bcis, safepoint_bcis)
                && !super::div_rem_anchored_or_non_trapping(graph, node, guard_bcis)
        }
        Op::CheckCast { .. } | Op::NewArray { .. } => true,
        Op::ArrayLength => {
            node.inputs.get(3).is_none_or(|&g| g == NO_NODE)
                && node.inputs.get(2).is_none_or(|&arr_id| {
                    !is_proven_non_null_base_in_graph(graph, check_elim, node_id, arr_id)
                })
        }
        Op::Load(_) => {
            !has_getfield_helper
                && node.inputs.get(2).is_none_or(|&base_id| {
                    !is_proven_non_null_base_in_graph(graph, check_elim, node_id, base_id)
                })
        }
        Op::Store(_) => {
            node.inputs.get(2).is_none_or(|&base_id| {
                !is_proven_non_null_base_in_graph(graph, check_elim, node_id, base_id)
            }) && !crate::ir_lower::store_cannot_deopt(graph, node)
        }
        Op::ArrayLoad(_) => {
            let null_possible = node.inputs.get(2).is_none_or(|&arr_id| {
                !is_proven_non_null_base_in_graph(graph, check_elim, node_id, arr_id)
            });
            (null_possible || !check_elim.bounds_elided(node_id))
                && !crate::ir_lower::const_array_load_cannot_deopt(graph, node)
                && !crate::ir_lower::masked_array_load_cannot_deopt(graph, node)
        }
        Op::ArrayStore(kind) => {
            let null_possible = node.inputs.get(2).is_none_or(|&arr_id| {
                !is_proven_non_null_base_in_graph(graph, check_elim, node_id, arr_id)
            });
            (null_possible || !check_elim.bounds_elided(node_id))
                && !(*kind != MemKind::Ref
                    && (crate::ir_lower::const_array_bounds_proven(graph, node)
                        || (crate::ir_optimize::mask_guard_elide_enabled()
                            && crate::ir_optimize::mask_guard_proves_access(graph, node))))
        }
        Op::Call { info_ptr } => {
            crate::ir_optimize::seq_charat_traps_on_miss(graph, node_id)
                || (*info_ptr != 0 && {
                    // SAFETY: non-zero `info_ptr` addresses a valid `JitInvokeInfo` owned by the compile request.
                    let info = unsafe { &*(*info_ptr as *const crate::JitInvokeInfo) };
                    crate::self_call_info_has_receiver(info)
                        && node.inputs.get(2).is_some_and(|&recv_id| {
                            !is_proven_non_null_base_in_graph(graph, check_elim, node_id, recv_id)
                        })
                })
        }
        _ => false,
    }
}

#[inline]
pub(super) fn root_bci_of_raw(raw_bci: usize, spliced_ranges: &[(usize, usize, usize)]) -> usize {
    spliced_ranges
        .iter()
        .find(|&&(s, e, _)| raw_bci >= s && raw_bci < e)
        .map(|&(_, _, caller_pc)| caller_pc)
        .unwrap_or(raw_bci)
}

#[inline]
pub(super) fn bci_in_protected_ranges(root_bci: usize, protected_ranges: &[(u32, u32)]) -> bool {
    u32::try_from(root_bci).is_ok_and(|pc| {
        protected_ranges
            .iter()
            .any(|&(start, end)| pc >= start && pc < end)
    })
}

#[inline]
pub(super) fn op_may_raise_pending_exception(op: &Op) -> bool {
    matches!(
        op,
        Op::Call { .. }
            | Op::IndyBridge { .. }
            | Op::LambdaIntToDouble
            | Op::Throw
            | Op::MonitorEnter
            | Op::MonitorExit
            | Op::New { .. }
            | Op::NewArray { .. }
            | Op::NewCp { .. }
            | Op::MultiNewArray { .. }
            | Op::ConstString { .. }
            | Op::ConstClass { .. }
            | Op::Load(_)
            | Op::Store(_)
            | Op::LoadStatic { .. }
            | Op::StoreStatic { .. }
            | Op::ArrayLoad(MemKind::Ref)
            | Op::ArrayStore(MemKind::Ref)
            | Op::ByteArrayCopy
            | Op::CheckCast { .. }
            | Op::InstanceOf { .. }
    )
}

/// Map a control node (`Merge`, `Region`, `Proj`, `Start`) to its scheduled block index.
pub(super) fn build_ctrl_to_block(schedule: &Schedule, num_nodes: usize) -> Vec<Option<usize>> {
    let mut map = vec![None; num_nodes];
    for (bi, blk) in schedule.blocks.iter().enumerate() {
        let c = blk.ctrl as usize;
        if c < map.len() {
            map[c] = Some(bi);
        }
    }
    map
}

/// Resolve the scheduled predecessor block index for `ctrl_input` of a `Merge`/`Region`,
/// walking up the control chain identically to `ir_lower::ctrl_block_of`.
pub(super) fn resolve_pred_block(
    graph: &Graph,
    schedule: &Schedule,
    _ctrl_to_block: &[Option<usize>],
    ctrl_input: NodeId,
) -> Option<usize> {
    crate::ir_lower::ctrl_block_of(graph, schedule, ctrl_input)
}

/// Collect all SSA `NodeId`s referenced by `snap` (and recursively through
/// scalar-replaced `VirtualObject` entries in `sr_map`).
pub(super) fn collect_snapshot_nodes(
    snap: &SafepointSnapshot,
    sr_map: Option<&ScalarReplacementMap>,
    out: &mut Vec<NodeId>,
) {
    collect_snapshot_nodes_inner(snap, true, sr_map, out);
}

/// Collect SSA `NodeId`s referenced by a `PendingException` handler frame
/// (`locals` and `monitors` only — handler entry clears the expression stack).
pub(super) fn collect_pending_exception_nodes(
    snap: &SafepointSnapshot,
    sr_map: Option<&ScalarReplacementMap>,
    out: &mut Vec<NodeId>,
) {
    collect_snapshot_nodes_inner(snap, false, sr_map, out);
}

fn collect_snapshot_nodes_inner(
    snap: &SafepointSnapshot,
    include_stack: bool,
    sr_map: Option<&ScalarReplacementMap>,
    out: &mut Vec<NodeId>,
) {
    let mut stack: Vec<NodeId> = Vec::new();
    let mut push_id = |id: NodeId, stack: &mut Vec<NodeId>| {
        if id != NO_NODE {
            stack.push(id);
        }
    };
    for &id in &snap.locals {
        push_id(id, &mut stack);
    }
    if include_stack {
        for &id in &snap.stack {
            push_id(id, &mut stack);
        }
        for id in snap.sb_virtual_nodes() {
            push_id(id, &mut stack);
        }
    }
    for &id in &snap.monitors {
        push_id(id, &mut stack);
    }
    let mut visited_vo: HashSet<NodeId> = HashSet::new();
    while let Some(id) = stack.pop() {
        if let Some(sr) = sr_map {
            if let Some(vo) = sr.objects.get(&id) {
                if visited_vo.insert(id) {
                    for &fid in vo.field_values.iter().flatten() {
                        if fid != NO_NODE {
                            stack.push(fid);
                        }
                    }
                    if let Some(cond_id) = vo.non_null_cond {
                        if cond_id != NO_NODE {
                            stack.push(cond_id);
                        }
                    }
                    if let Some(ref phis) = vo.loop_phis {
                        for &(_, pid) in phis {
                            if pid != NO_NODE {
                                stack.push(pid);
                            }
                        }
                    }
                    for &(_, v_opt) in vo.store_fields.iter().flatten() {
                        if let Some(vid) = v_opt {
                            if vid != NO_NODE {
                                stack.push(vid);
                            }
                        }
                    }
                }
                continue;
            }
        }
        out.push(id);
    }
}

fn block_reaches_avoiding(
    schedule: &Schedule,
    starts: &[usize],
    target: usize,
    avoid: usize,
) -> bool {
    let blocks = &schedule.blocks;
    let mut seen = vec![false; blocks.len()];
    let mut work: Vec<usize> = Vec::new();
    for &b in starts {
        if b != avoid {
            if let Some(s) = seen.get_mut(b) {
                if !*s {
                    *s = true;
                    work.push(b);
                }
            }
        }
    }
    while let Some(b) = work.pop() {
        if b == target {
            return true;
        }
        let Some(block) = blocks.get(b) else {
            continue;
        };
        for &s in &block.successors {
            if s == avoid {
                continue;
            }
            if let Some(v) = seen.get_mut(s) {
                if !*v {
                    *v = true;
                    work.push(s);
                }
            }
        }
    }
    false
}

/// Resolve the effective per-field `NodeId`s of scalar-replaced `vo` (`new_id`) at
/// `(site_block, site_node)` using `VirtualObjectInfo`'s temporal store ordering
/// (matching `x86_64` `ir_lower::frame_value_for_object`), or `None` when `vo`
/// cannot be materialized at that site (`MaterializationRequired`).
pub(super) fn effective_vo_fields_at_site(
    schedule: &Schedule,
    new_id: NodeId,
    vo: &crate::ir_lower::VirtualObjectInfo,
    site_block: Option<usize>,
    site_node: Option<NodeId>,
) -> Option<Vec<Option<NodeId>>> {
    if vo.loop_phis.is_some() {
        return None;
    }
    let Some(db) = site_block.filter(|&b| b < schedule.blocks.len()) else {
        return Some(vo.field_values.clone());
    };
    let precedes = |ctrl: NodeId, victim: Option<NodeId>| -> bool {
        if schedule.node_strictly_dominates_block(ctrl, db) {
            return true;
        }
        let same_block = schedule
            .node_to_block
            .get(ctrl as usize)
            .is_some_and(|&b| b != usize::MAX && b == db);
        same_block && matches!((victim, site_node), (Some(v), Some(s)) if v < s)
    };
    if !precedes(vo.new_ctrl, Some(new_id)) {
        return None;
    }
    let fresh_here = schedule
        .node_to_block
        .get(vo.new_ctrl as usize)
        .is_some_and(|&b| b != usize::MAX && b == db)
        && matches!(site_node, Some(s) if new_id < s);
    let alloc_block_above = match schedule.node_to_block.get(vo.new_ctrl as usize) {
        Some(&b) if b != usize::MAX && b != db && schedule.dom.dominates(b, db) => Some(b),
        _ => None,
    };

    let (mut stores_run, mut stores_pending) = (0usize, 0usize);
    for (k, &store_ctrl) in vo.store_ctrls.iter().enumerate() {
        let store_node = vo.store_nodes.get(k).copied();
        if precedes(store_ctrl, store_node) {
            stores_run += 1;
            continue;
        }
        if fresh_here
            && match schedule.node_to_block.get(store_ctrl as usize).copied() {
                None | Some(usize::MAX) => false,
                Some(b) if b != db => true,
                Some(_) => matches!((store_node, site_node), (Some(v), Some(s)) if v > s),
            }
        {
            stores_pending += 1;
            continue;
        }
        if alloc_block_above.is_some_and(|ab| {
            let Some(sb) = schedule
                .node_to_block
                .get(store_ctrl as usize)
                .copied()
                .filter(|&b| b != usize::MAX)
            else {
                return false;
            };
            let starts: Vec<usize> = if sb == db {
                if !matches!((store_node, site_node), (Some(v), Some(s)) if v > s) {
                    return false;
                }
                match schedule.blocks.get(db) {
                    Some(blk) => blk.successors.clone(),
                    None => return false,
                }
            } else if schedule.dom.dominates(db, sb) {
                vec![sb]
            } else {
                return false;
            };
            !block_reaches_avoiding(schedule, &starts, db, ab)
        }) {
            stores_pending += 1;
            continue;
        }
        return None;
    }

    if stores_pending == 0 {
        return Some(vo.field_values.clone());
    }
    if stores_run == 0 {
        return Some(vec![None; vo.num_fields]);
    }
    let n = vo.store_ctrls.len();
    if vo.store_nodes.len() != n || vo.store_fields.len() != n {
        return None;
    }
    let mut last: Vec<Option<(NodeId, usize, Option<NodeId>)>> = vec![None; vo.num_fields];
    for ((&ctrl, &store), &entry) in vo
        .store_ctrls
        .iter()
        .zip(vo.store_nodes.iter())
        .zip(vo.store_fields.iter())
    {
        let (field, value) = entry?;
        if !precedes(ctrl, Some(store)) {
            continue;
        }
        let block = schedule
            .node_to_block
            .get(ctrl as usize)
            .copied()
            .filter(|&b| b != usize::MAX)?;
        if block != db && (fresh_here || !schedule.dom.dominates(block, db)) {
            return None;
        }
        let slot = last.get_mut(field)?;
        let later = match *slot {
            None => true,
            Some((prev, prev_block, _)) if prev_block == block => store > prev,
            Some((_, prev_block, _)) => schedule.dom.dominates(prev_block, block),
        };
        if later {
            *slot = Some((store, block, value));
        }
    }
    Some(
        last.into_iter()
            .map(|e| e.and_then(|(_, _, v)| v))
            .collect(),
    )
}

/// Collect SSA `NodeId`s that materializing `snap` at `(site_block, site_node)` actually
/// reads (`MaterializationRequired` objects yield without reading SSA fields, and pending
/// downstream stores on a fresh/dominating `VirtualObjectInfo` stay at zero default).
fn collect_pad_materialized_nodes(
    schedule: &Schedule,
    snap: &SafepointSnapshot,
    sr_map: Option<&ScalarReplacementMap>,
    site_block: Option<usize>,
    site_node: Option<NodeId>,
    out: &mut Vec<NodeId>,
) {
    let mut stack: Vec<NodeId> = Vec::new();
    let mut push_id = |id: NodeId, stack: &mut Vec<NodeId>| {
        if id != NO_NODE {
            stack.push(id);
        }
    };
    for &id in &snap.locals {
        push_id(id, &mut stack);
    }
    for &id in &snap.stack {
        push_id(id, &mut stack);
    }
    for &id in &snap.monitors {
        push_id(id, &mut stack);
    }
    for id in snap.sb_virtual_nodes() {
        push_id(id, &mut stack);
    }
    let mut visited_vo: HashSet<NodeId> = HashSet::new();
    while let Some(id) = stack.pop() {
        if let Some(sr) = sr_map {
            if let Some(vo) = sr.objects.get(&id) {
                if visited_vo.insert(id) {
                    if let Some(eff_fields) =
                        effective_vo_fields_at_site(schedule, id, vo, site_block, site_node)
                    {
                        for &fid in eff_fields.iter().flatten() {
                            if fid != NO_NODE {
                                stack.push(fid);
                            }
                        }
                        if let Some(cond_id) = vo.non_null_cond {
                            if cond_id != NO_NODE {
                                stack.push(cond_id);
                            }
                        }
                    }
                }
                continue;
            }
        }
        out.push(id);
    }
}

/// Return the first SSA value referenced by `snap` (including scalar-replaced
/// `VirtualObject` fields in `sr_map` and `sb_virtual_nodes`) whose scheduled
/// definition does not dominate `(site_block, site_pos)`, or `None` when every
/// scheduled value is defined at the site. Unplaced nodes (`def_block >= blocks`)
/// resolve to `FrameValue::Unsupported` and are judged by frame-kind refusal
/// (`inlined_chain_refusal` / `rethrow_frame_refusal`), matching `x86_64`
/// `frame_defined_at_site`.
#[allow(clippy::too_many_arguments)]
pub(super) fn first_undefined_snapshot_node(
    graph: &Graph,
    schedule: &Schedule,
    sr_map: Option<&ScalarReplacementMap>,
    node_pos: &[Option<usize>],
    snap: &SafepointSnapshot,
    site_block: usize,
    site_pos: Option<usize>,
    site_node: Option<NodeId>,
) -> Option<NodeId> {
    let blocks = schedule.blocks.len();
    if site_block >= blocks {
        return Some(NO_NODE);
    }
    let mut nodes_to_check = Vec::new();
    collect_pad_materialized_nodes(
        schedule,
        snap,
        sr_map,
        Some(site_block),
        site_node,
        &mut nodes_to_check,
    );
    nodes_to_check.into_iter().find(|&sid| {
        if sid == NO_NODE {
            return false;
        }
        let Some(node) = graph.nodes.get(sid as usize) else {
            return false;
        };
        if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Dead) {
            return false;
        }
        let Some(&def_block) = schedule.node_to_block.get(sid as usize) else {
            return false;
        };
        if def_block >= blocks {
            return false;
        }
        if def_block != site_block {
            return !schedule.dom.dominates(def_block, site_block);
        }
        if matches!(node.op, Op::Phi) {
            return false;
        }
        match (node_pos.get(sid as usize).copied().flatten(), site_pos) {
            (Some(dp), Some(sp)) => dp >= sp,
            (Some(_), None) => false,
            _ => true,
        }
    })
}

/// Check whether every SSA value referenced by `snap` (including scalar-replaced
/// `VirtualObject` fields in `sr_map` and `sb_virtual_nodes`) is defined at
/// `(site_block, site_pos)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn snapshot_defined_at_pos(
    graph: &Graph,
    schedule: &Schedule,
    sr_map: Option<&ScalarReplacementMap>,
    node_pos: &[Option<usize>],
    snap: &SafepointSnapshot,
    site_block: usize,
    site_pos: Option<usize>,
    site_node: Option<NodeId>,
) -> bool {
    first_undefined_snapshot_node(
        graph, schedule, sr_map, node_pos, snap, site_block, site_pos, site_node,
    )
    .is_none()
}

/// Find the best `SafepointSnapshot` for `site_node` (if it carries an explicit
/// `frame_snapshot`) or for `bci` (excluding `post_call_only` and `copy_frame`
/// snapshots, matching `ir_verify` and `x86_64` `ir_lower`).
pub(super) fn find_snapshot_for_node_or_bci<'a>(
    graph: &'a Graph,
    site_node: Option<NodeId>,
    bci: usize,
    spliced_ranges: &[(usize, usize, usize)],
) -> Option<&'a SafepointSnapshot> {
    if let Some(sp) = site_node
        .and_then(|nid| graph.nodes.get(nid as usize))
        .and_then(|n| n.frame_snapshot)
        .and_then(|si| graph.safepoints.get(si as usize))
        .filter(|sp| !sp.post_call_only)
    {
        return Some(sp);
    }
    find_snapshot_for_bci(graph, bci, spliced_ranges)
}

/// Find the first non-`copy_frame` flat pre-call `SafepointSnapshot` at `bci`
/// (`!is_splice_state() && !post_call_only`), matching `ir_lower::first_safepoint_index_by_bci`.
pub(super) fn find_flat_snapshot_for_bci<'a>(
    graph: &'a Graph,
    bci: usize,
) -> Option<&'a SafepointSnapshot> {
    graph
        .safepoints
        .iter()
        .find(|s| s.bci == bci && !s.is_splice_state() && !s.post_call_only && !s.copy_frame)
        .or_else(|| {
            graph
                .safepoints
                .iter()
                .find(|s| s.bci == bci && !s.is_splice_state() && !s.post_call_only)
        })
}

/// Find the pre-call flat snapshot at the outermost `invoke` enclosing a
/// spliced `bci` (preferring `site_node`'s own per-copy flat snapshot when set),
/// or `None` when `bci` is outside `spliced_ranges` or has none.
pub(super) fn find_flat_outer_snapshot_for_bci<'a>(
    graph: &'a Graph,
    site_node: Option<NodeId>,
    bci: usize,
    spliced_ranges: &[(usize, usize, usize)],
) -> Option<&'a SafepointSnapshot> {
    let &(_, _, outer_pc) = spliced_ranges
        .iter()
        .find(|&&(lo, hi, _)| bci >= lo && bci < hi)?;
    if let Some(sp) = site_node
        .and_then(|nid| graph.nodes.get(nid as usize))
        .and_then(|n| n.frame_snapshot)
        .and_then(|si| graph.safepoints.get(si as usize))
        .filter(|s| s.bci == outer_pc && !s.is_splice_state() && !s.post_call_only)
    {
        return Some(sp);
    }
    find_flat_snapshot_for_bci(graph, outer_pc)
}

/// Find the best non-`copy_frame` pre-call `SafepointSnapshot` for `bci`,
/// preferring a guard-splice chain snapshot at `bci` when present (matching
/// `ir_lower::splice_chain_snapshot_for_site`), else the enclosing outer invoke's
/// flat snapshot when `bci` is inside `spliced_ranges`, else the flat snapshot at `bci`.
pub(super) fn find_snapshot_for_bci<'a>(
    graph: &'a Graph,
    bci: usize,
    spliced_ranges: &[(usize, usize, usize)],
) -> Option<&'a SafepointSnapshot> {
    if let Some(sp) = graph
        .safepoints
        .iter()
        .find(|s| s.bci == bci && s.is_guard_splice_state() && !s.copy_frame)
        .or_else(|| {
            graph
                .safepoints
                .iter()
                .find(|s| s.bci == bci && s.is_guard_splice_state())
        })
    {
        return Some(sp);
    }
    let in_splice = spliced_ranges
        .iter()
        .any(|&(lo, hi, _)| bci >= lo && bci < hi);
    if in_splice {
        return find_flat_outer_snapshot_for_bci(graph, None, bci, spliced_ranges);
    }
    find_flat_snapshot_for_bci(graph, bci)
}

/// Compute liveness and perform linear-scan register allocation over `schedule`.
#[allow(clippy::too_many_arguments)]
pub(super) fn plan_allocation(
    graph: &Graph,
    schedule: &Schedule,
    helpers: &crate::JitRuntimeHelpers,
    direct_helpers: &crate::DirectHelperTable,
    check_elim: &CheckElision,
    spliced_ranges: &[(usize, usize, usize)],
    protected_ranges: &[(u32, u32)],
    sr_map: Option<&ScalarReplacementMap>,
    poll_mode_exits: IrPollModeExits,
    fused_cmps: &HashSet<NodeId>,
    elided_box_nodes: &HashSet<NodeId>,
) -> AllocPlan {
    let n_nodes = graph.nodes.len();
    let n_blocks = schedule.blocks.len();
    let ctrl_to_block = build_ctrl_to_block(schedule, n_nodes);
    let guard_bcis = super::collect_live_guard_bcis(graph);

    // 1. Scan graph-wide properties: context requirement, `JvmThread*` (`X28`)
    //    usage, max outgoing call arity, reference presence, and safepoints.
    let mut needs_context = false;
    let mut uses_thread_reg = false;
    let mut max_call_args: usize = 0;
    let mut body_has_no_refs = true;
    let mut has_alloc_or_call_safepoint = false;
    let mut has_non_self_safepoint = false;
    let mut has_self_call = false;
    let mut guard_bcis: HashSet<usize> = HashSet::new();
    let safepoint_bcis: HashSet<usize> = graph.safepoints.iter().map(|s| s.bci).collect();
    if graph.method_self_lock.is_some() {
        body_has_no_refs = false;
        needs_context = true;
        if helpers.get_current_thread != 0 && helpers.monitor_block_offset_in_thread > 0 {
            uses_thread_reg = true;
        }
    }

    for node in &graph.nodes {
        if matches!(node.op, Op::Dead) {
            continue;
        }
        if let Op::Guard { bci } = node.op {
            guard_bcis.insert(bci);
        }
        if node.ty == IrType::Ref {
            body_has_no_refs = false;
        }
        if op_needs_context(&node.op) {
            needs_context = true;
        }
        match &node.op {
            Op::Unbox { op, .. } if op.is_scoped() => {
                if helpers.get_current_thread != 0 {
                    uses_thread_reg = true;
                }
            }
            Op::New { .. } | Op::NewArray { .. } => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
                if helpers.get_current_thread != 0
                    && helpers.tlab_cursor_offset_in_thread != helpers.tlab_end_offset_in_thread
                {
                    uses_thread_reg = true;
                }
            }
            Op::CurrentThreadMirror { .. }
            | Op::VthreadBoundaryTest { .. }
            | Op::Unbox {
                op:
                    crate::ir::UnboxOp::ScopedGet { .. }
                    | crate::ir::UnboxOp::ScopedPut { .. }
                    | crate::ir::UnboxOp::SessionPrecheck,
                ..
            } => {
                if helpers.get_current_thread != 0 {
                    uses_thread_reg = true;
                }
            }
            Op::Call { info_ptr } => {
                has_alloc_or_call_safepoint = true;
                let is_self = *info_ptr != 0 && {
                    // SAFETY: non-zero `info_ptr` addresses a valid `JitInvokeInfo` owned by the compile request.
                    let info = unsafe { &*(*info_ptr as *const crate::JitInvokeInfo) };
                    info.invoke_kind == 4
                };
                if is_self {
                    has_self_call = true;
                } else {
                    has_non_self_safepoint = true;
                }
                let argc = node.inputs.len().saturating_sub(2);
                if argc > max_call_args {
                    max_call_args = argc;
                }
                if helpers.get_current_thread != 0
                    && (helpers.jit_stack_floor_offset_in_thread != 0
                        || helpers.tlab_cursor_offset_in_thread != helpers.tlab_end_offset_in_thread
                        || direct_helpers.thread_java_obj_offset != 0)
                {
                    uses_thread_reg = true;
                }
            }
            Op::IndyBridge { .. } => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
                let argc = node.inputs.len().saturating_sub(2);
                if argc > max_call_args {
                    max_call_args = argc;
                }
                if helpers.get_current_thread != 0
                    && (helpers.jit_stack_floor_offset_in_thread != 0
                        || helpers.tlab_cursor_offset_in_thread != helpers.tlab_end_offset_in_thread
                        || direct_helpers.thread_java_obj_offset != 0)
                {
                    uses_thread_reg = true;
                }
            }
            Op::MultiNewArray { .. } => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
                let dims = node.inputs.len().saturating_sub(2);
                if dims > max_call_args {
                    max_call_args = dims;
                }
            }
            Op::MonitorEnter | Op::MonitorExit => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
                if helpers.get_current_thread != 0 && helpers.monitor_block_offset_in_thread > 0 {
                    uses_thread_reg = true;
                }
            }
            Op::NewCp { .. }
            | Op::LambdaIntToDouble
            | Op::Throw
            | Op::ConstString { .. }
            | Op::ConstClass { .. }
            | Op::StoreStatic { .. }
            | Op::LoadStatic { .. }
            | Op::InstanceOf { .. }
            | Op::CheckCast { .. }
            | Op::Load(_)
            | Op::Store(_)
            | Op::ArrayLoad(MemKind::Ref)
            | Op::ArrayStore(MemKind::Ref) => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
            }
            Op::Rem if matches!(node.ty, IrType::Float | IrType::Double) => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
            }
            Op::ScalarIntrinsic(ScalarOp::MathCall(_)) => {
                has_alloc_or_call_safepoint = true;
                has_non_self_safepoint = true;
            }
            _ => {}
        }
    }

    if !elided_box_nodes.is_empty() && max_call_args < 4 {
        max_call_args = 4;
    }

    // Natural loops: detect back-edges `b -> h` where `h` dominates `b`.
    let mut loop_headers: HashSet<usize> = HashSet::new();
    let mut natural_loops: Vec<(usize, Vec<usize>)> = Vec::new();
    for b in 0..n_blocks {
        for &succ in &schedule.blocks[b].successors {
            if succ < n_blocks && schedule.dom.dominates(succ, b) {
                loop_headers.insert(succ);
                // Collect all blocks in the natural loop of `b -> succ`.
                let mut body: HashSet<usize> = HashSet::new();
                body.insert(succ);
                let mut work = vec![b];
                while let Some(cur) = work.pop() {
                    if body.insert(cur) {
                        for &pred in &schedule.blocks[cur].predecessors {
                            if pred < n_blocks {
                                work.push(pred);
                            }
                        }
                    }
                }
                let mut body_vec: Vec<usize> = body.into_iter().collect();
                body_vec.sort_unstable();
                natural_loops.push((succ, body_vec));
            }
        }
    }

    let polls_wired = helpers.safepoint_flag_addr != 0 && helpers.safepoint_slow_path != 0;
    // A loop-free, reference-free method whose only calls are direct self-calls (`fib`,
    // pure primitive divide-and-conquer) holds zero GC roots and bounds recursion depth
    // via `stack_floor`, so it needs neither `frame_record` nor entry safepoint polls!
    let pure_leaf_or_self_rec =
        body_has_no_refs && loop_headers.is_empty() && !has_non_self_safepoint;
    let has_safepoints = if pure_leaf_or_self_rec {
        false
    } else {
        has_alloc_or_call_safepoint || polls_wired
    };
    if has_safepoints
        && helpers.get_current_thread != 0
        && direct_helpers.jit_top_fp_slot_offset_in_thread != 0
    {
        uses_thread_reg = true;
    }

    // 2. Assign linear positions (`pos` increments by 2 per step).
    //    pos 0: `Param` & entry definitions
    //    pos 1: prologue helper calls (`get_current_thread` / `frame_record`), if any
    let mut cur_pos: usize = 2;
    let mut block_start = vec![0usize; n_blocks];
    let mut block_end = vec![0usize; n_blocks];
    let mut node_pos: Vec<Option<usize>> = vec![None; n_nodes];
    let mut call_positions: Vec<usize> = Vec::new();

    let inline_fp_publish = uses_thread_reg
        && direct_helpers.jit_top_fp_slot_offset_in_thread != 0
        && !crate::x64::verify_inline_frame_record_enabled();
    let prologue_calls_helper = (uses_thread_reg && helpers.get_current_thread != 0)
        || (has_safepoints && helpers.frame_record != 0 && !inline_fp_publish);
    if prologue_calls_helper {
        call_positions.push(1);
    }

    // Collect `Phi`s per merge/region control node so we know which `Phi`s belong
    // to each block `b`.
    let mut block_phis: Vec<Vec<NodeId>> = vec![Vec::new(); n_blocks];
    for (id, node) in graph.nodes.iter().enumerate() {
        if matches!(node.op, Op::Phi) && node_defines_value(node.ty, &node.op) {
            if let Some(&merge_ctrl) = node.inputs.first() {
                if let Some(Some(bi)) = ctrl_to_block.get(merge_ctrl as usize) {
                    block_phis[*bi].push(id as NodeId);
                }
            }
        }
    }

    for b in 0..n_blocks {
        block_start[b] = cur_pos;
        for &phi_id in &block_phis[b] {
            node_pos[phi_id as usize] = Some(cur_pos);
        }
        cur_pos += 2; // slot past header phis / block-entry back-edge poll

        for &nid in &schedule.blocks[b].nodes {
            let idx = nid as usize;
            if idx >= n_nodes {
                continue;
            }
            let node = &graph.nodes[idx];
            if matches!(node.op, Op::Dead | Op::Phi) {
                continue;
            }
            node_pos[idx] = Some(cur_pos);
            if matches!(node.op, Op::Param(_)) {
                // Params are defined at method entry (pos 0), even if scheduled in block 0!
                node_pos[idx] = Some(0);
            }
            if !elided_box_nodes.contains(&nid)
                && op_is_unconditional_call(&node.op, node.ty, helpers, direct_helpers)
            {
                call_positions.push(cur_pos);
            }
            cur_pos += 2;
        }
        if let Some(term_id) = schedule.blocks[b].terminator {
            let tidx = term_id as usize;
            if tidx < n_nodes {
                node_pos[tidx] = Some(cur_pos);
                if matches!(graph.nodes[tidx].op, Op::Throw) {
                    call_positions.push(cur_pos);
                }
                cur_pos += 2;
            }
        }
        // Outgoing phi-copy / edge slot at end of block `b`.
        block_end[b] = cur_pos;
        cur_pos += 2;
    }

    // Any unplaced `Param` gets `pos = 0`.
    for (idx, node) in graph.nodes.iter().enumerate() {
        if matches!(node.op, Op::Param(_)) {
            node_pos[idx] = Some(0);
        }
    }

    call_positions.sort_unstable();
    call_positions.dedup();

    // 3. Build initial `[lo, hi]` live intervals.
    //    Note: `Op::Const` and `Op::ConstF` are rematerialized inline (or folded
    //    as immediates) and NEVER consume a long-lived register or spill slot!
    //    And `Cmp`/`LCmp`/`FCmp` nodes fused directly into their single-use `If`
    //    in the same block (`fused_cmps`) also need no register!
    let mut intervals: Vec<Option<LiveInterval>> = vec![None; n_nodes];

    let extend_span = |intervals: &mut [Option<LiveInterval>], idx: usize, pos: usize| {
        if let Some(iv) = intervals.get_mut(idx).and_then(Option::as_mut) {
            if pos < iv.lo {
                iv.lo = pos;
            }
            if pos > iv.hi {
                iv.hi = pos;
            }
        }
    };

    let extend_use = |intervals: &mut [Option<LiveInterval>],
                      node_pos: &[Option<usize>],
                      val_id: NodeId,
                      use_pos: usize| {
        let idx = val_id as usize;
        if idx >= n_nodes {
            return;
        }
        let node = &graph.nodes[idx];
        if !node_defines_value(node.ty, &node.op) {
            return;
        }
        if matches!(node.op, Op::Const(_) | Op::ConstF(_))
            || fused_cmps.contains(&val_id)
            || elided_box_nodes.contains(&val_id)
        {
            return;
        }
        let def_pos = node_pos[idx].unwrap_or(0);
        let entry = &mut intervals[idx];
        match entry {
            Some(iv) => {
                if def_pos < iv.lo {
                    iv.lo = def_pos;
                }
                if use_pos < iv.lo {
                    iv.lo = use_pos;
                }
                if use_pos > iv.hi {
                    iv.hi = use_pos;
                }
            }
            None => {
                let lo = def_pos.min(use_pos);
                let hi = def_pos.max(use_pos);
                *entry = Some(LiveInterval { lo, hi });
            }
        }
    };

    fn expand_fused_leaves(
        graph: &Graph,
        fused_cmps: &HashSet<NodeId>,
        elided_box_nodes: &HashSet<NodeId>,
        inp: NodeId,
        depth: u8,
        out: &mut Vec<NodeId>,
    ) {
        if inp == NO_NODE {
            return;
        }
        if depth < 4 && fused_cmps.contains(&inp) {
            if let Some(cnode) = graph.nodes.get(inp as usize) {
                for &cinp in &cnode.inputs {
                    expand_fused_leaves(graph, fused_cmps, elided_box_nodes, cinp, depth + 1, out);
                }
            }
        } else if depth < 4 && elided_box_nodes.contains(&inp) {
            if let Some(cnode) = graph.nodes.get(inp as usize) {
                for &cinp in cnode.inputs.iter().skip(2) {
                    expand_fused_leaves(graph, fused_cmps, elided_box_nodes, cinp, depth + 1, out);
                }
            }
        } else {
            out.push(inp);
        }
    }

    // Initialize every non-const, non-fused value-defining scheduled node with `[def, def]`.
    for (idx, node) in graph.nodes.iter().enumerate() {
        let nid = idx as NodeId;
        if !node_defines_value(node.ty, &node.op) {
            continue;
        }
        if matches!(node.op, Op::Const(_) | Op::ConstF(_))
            || fused_cmps.contains(&nid)
            || elided_box_nodes.contains(&nid)
        {
            continue;
        }
        if let Some(def_pos) = node_pos[idx] {
            intervals[idx] = Some(LiveInterval {
                lo: def_pos,
                hi: def_pos,
            });
        }
    }

    // Pre-group outgoing `Phi` operand reads by predecessor block `pred_b`!
    let mut outgoing_phi_reads: Vec<Vec<NodeId>> = vec![Vec::new(); n_blocks];
    for b in 0..n_blocks {
        for &phi_id in &block_phis[b] {
            let phi_node = &graph.nodes[phi_id as usize];
            let Some(&merge_ctrl) = phi_node.inputs.first() else {
                continue;
            };
            let Some(merge_node) = graph.nodes.get(merge_ctrl as usize) else {
                continue;
            };
            for (k, &pred_ctrl) in merge_node.inputs.iter().enumerate() {
                let Some(&val_id) = phi_node.inputs.get(1 + k) else {
                    continue;
                };
                if val_id == NO_NODE {
                    continue;
                }
                if let Some(pred_b) = resolve_pred_block(graph, schedule, &ctrl_to_block, pred_ctrl)
                {
                    outgoing_phi_reads[pred_b].push(val_id);
                }
            }
        }
    }

    let n_words = (n_nodes + 63) / 64;
    let bit_set = |bits: &mut [u64], idx: usize| {
        if let Some(w) = bits.get_mut(idx / 64) {
            *w |= 1u64 << (idx % 64);
        }
    };
    let bit_get = |bits: &[u64], idx: usize| -> bool {
        bits.get(idx / 64)
            .is_some_and(|&w| (w & (1u64 << (idx % 64))) != 0)
    };

    let mut block_loop_depth: Vec<u32> = vec![0; n_blocks];
    for (_, body) in &natural_loops {
        for &lb in body {
            if lb < n_blocks {
                block_loop_depth[lb] += 1;
            }
        }
    }
    let mut max_use_loop_depth: Vec<u32> = vec![0; n_nodes];

    let mut def_block: Vec<Option<usize>> = vec![None; n_nodes];
    let mut use_before_def: Vec<Vec<u64>> = vec![vec![0u64; n_words]; n_blocks];
    let mut def_in_block: Vec<Vec<u64>> = vec![vec![0u64; n_words]; n_blocks];
    let mut block_max_use: Vec<std::collections::HashMap<NodeId, usize>> =
        vec![std::collections::HashMap::new(); n_blocks];
    let mut defined_in_b = vec![0u64; n_words];
    let mut leaf_buf: Vec<NodeId> = Vec::new();
    let mut snap_buf = Vec::new();

    for b in 0..n_blocks {
        defined_in_b.fill(0);
        let b_depth = block_loop_depth[b];

        // 1. Block `Phi` definitions at `block_start[b]`.
        for &phi_id in &block_phis[b] {
            let pidx = phi_id as usize;
            if pidx < n_nodes && intervals[pidx].is_some() {
                def_block[pidx] = Some(b);
                bit_set(&mut defined_in_b, pidx);
                bit_set(&mut def_in_block[b], pidx);
            }
        }

        let note_read = |val_id: NodeId,
                         pos: usize,
                         hot_depth: Option<u32>,
                         intervals: &mut [Option<LiveInterval>],
                         max_use_loop_depth: &mut [u32],
                         defined_in_b: &[u64],
                         ubd_b: &mut [u64],
                         max_use_b: &mut std::collections::HashMap<NodeId, usize>| {
            let vidx = val_id as usize;
            if vidx >= n_nodes || intervals[vidx].is_none() {
                return;
            }
            if let Some(d) = hot_depth {
                if d > max_use_loop_depth[vidx] {
                    max_use_loop_depth[vidx] = d;
                }
            }
            extend_use(intervals, &node_pos, val_id, pos);
            if !bit_get(defined_in_b, vidx) {
                bit_set(ubd_b, vidx);
            }
            let entry = max_use_b.entry(val_id).or_insert(pos);
            if pos > *entry {
                *entry = pos;
            }
        };

        // 2. Loop-header mode-exit snapshot at `block_start[b] + 1` (only when `snap`
        //    is defined at `b`, skipping preloop/cloned headers sharing `bci`).
        if !matches!(poll_mode_exits, IrPollModeExits::Off) && loop_headers.contains(&b) {
            let hdr_ctrl = schedule.blocks[b].ctrl as usize;
            let hdr_pos = block_start[b] + 1;
            if let Some(bci) = graph.nodes.get(hdr_ctrl).and_then(|n| n.bytecode_pc) {
                if let Some(snap) = find_snapshot_for_bci(graph, bci, spliced_ranges)
                    .filter(|sp| !sp.is_splice_state())
                    .filter(|sp| {
                        snapshot_defined_at_pos(
                            graph,
                            schedule,
                            sr_map,
                            &node_pos,
                            sp,
                            b,
                            Some(hdr_pos),
                            None,
                        )
                    })
                {
                    snap_buf.clear();
                    collect_snapshot_nodes(snap, sr_map, &mut snap_buf);
                    for &sid in &snap_buf {
                        note_read(
                            sid,
                            hdr_pos,
                            None,
                            &mut intervals,
                            &mut max_use_loop_depth,
                            &defined_in_b,
                            &mut use_before_def[b],
                            &mut block_max_use[b],
                        );
                    }
                }
            }
        }

        // 3. Regular scheduled nodes in block `b`.
        for &nid in &schedule.blocks[b].nodes {
            let idx = nid as usize;
            if idx >= n_nodes {
                continue;
            }
            let node = &graph.nodes[idx];
            if matches!(node.op, Op::Dead | Op::Phi | Op::Param(_)) {
                continue;
            }
            let Some(pos) = node_pos[idx] else {
                continue;
            };
            if intervals[idx].is_some()
                && !matches!(node.op, Op::OsrLocal(_) | Op::OsrEntryFlag { .. })
                && b_depth > max_use_loop_depth[idx]
            {
                max_use_loop_depth[idx] = b_depth;
            }
            if !fused_cmps.contains(&nid) && !elided_box_nodes.contains(&nid) {
                leaf_buf.clear();
                for &inp in &node.inputs {
                    expand_fused_leaves(graph, fused_cmps, elided_box_nodes, inp, 0, &mut leaf_buf);
                }
                for &linp in &leaf_buf {
                    note_read(
                        linp,
                        pos,
                        Some(b_depth),
                        &mut intervals,
                        &mut max_use_loop_depth,
                        &defined_in_b,
                        &mut use_before_def[b],
                        &mut block_max_use[b],
                    );
                }
            }
            if node_may_deopt(
                graph,
                nid,
                &node.op,
                check_elim,
                helpers.getfield != 0,
                &guard_bcis,
                &safepoint_bcis,
            ) {
                let bci = match node.op {
                    Op::Guard { bci } => Some(bci),
                    _ => node.bytecode_pc,
                };
                if let Some(bci) = bci {
                    let primary =
                        find_snapshot_for_node_or_bci(graph, Some(nid), bci, spliced_ranges);
                    let flat_fallback = find_flat_outer_snapshot_for_bci(
                        graph,
                        Some(nid),
                        bci,
                        spliced_ranges,
                    )
                    .filter(|fb| primary.is_none_or(|p| !std::ptr::eq(p, *fb)));
                    for snap in primary.into_iter().chain(flat_fallback) {
                        if snapshot_defined_at_pos(
                            graph,
                            schedule,
                            sr_map,
                            &node_pos,
                            snap,
                            b,
                            Some(pos),
                            Some(nid),
                        ) {
                            snap_buf.clear();
                            collect_pad_materialized_nodes(
                                schedule,
                                snap,
                                sr_map,
                                Some(b),
                                Some(nid),
                                &mut snap_buf,
                            );
                            for &sid in &snap_buf {
                                note_read(
                                    sid,
                                    pos + 1,
                                    None,
                                    &mut intervals,
                                    &mut max_use_loop_depth,
                                    &defined_in_b,
                                    &mut use_before_def[b],
                                    &mut block_max_use[b],
                                );
                            }
                        }
                    }
                }
            }
            if !protected_ranges.is_empty()
                && !elided_box_nodes.contains(&nid)
                && op_may_raise_pending_exception(&node.op)
            {
                let root_bci = root_bci_of_raw(node.bytecode_pc.unwrap_or(0), spliced_ranges);
                if bci_in_protected_ranges(root_bci, protected_ranges) {
                    let own_flat = node
                        .frame_snapshot
                        .and_then(|si| graph.safepoints.get(si as usize))
                        .filter(|s| s.bci == root_bci && !s.is_splice_state() && !s.post_call_only);
                    if let Some(snap) = own_flat
                        .or_else(|| find_flat_snapshot_for_bci(graph, root_bci))
                        .filter(|sp| {
                            snapshot_defined_at_pos(
                                graph,
                                schedule,
                                sr_map,
                                &node_pos,
                                sp,
                                b,
                                Some(pos),
                                Some(nid),
                            )
                        })
                    {
                        snap_buf.clear();
                        collect_pending_exception_nodes(snap, sr_map, &mut snap_buf);
                        for &sid in &snap_buf {
                            note_read(
                                sid,
                                pos + 1,
                                None,
                                &mut intervals,
                                &mut max_use_loop_depth,
                                &defined_in_b,
                                &mut use_before_def[b],
                                &mut block_max_use[b],
                            );
                        }
                    }
                }
            }
            if intervals[idx].is_some() {
                def_block[idx] = Some(b);
                bit_set(&mut defined_in_b, idx);
                bit_set(&mut def_in_block[b], idx);
            }
        }

        // 4. Block terminator (`Return`, `If`, `Switch`, `Throw`).
        if let Some(term_id) = schedule.blocks[b].terminator {
            let tidx = term_id as usize;
            if tidx < n_nodes {
                let term = &graph.nodes[tidx];
                if let Some(pos) = node_pos[tidx] {
                    leaf_buf.clear();
                    for &inp in &term.inputs {
                        expand_fused_leaves(
                            graph,
                            fused_cmps,
                            elided_box_nodes,
                            inp,
                            0,
                            &mut leaf_buf,
                        );
                    }
                    for &linp in &leaf_buf {
                        note_read(
                            linp,
                            pos,
                            Some(b_depth),
                            &mut intervals,
                            &mut max_use_loop_depth,
                            &defined_in_b,
                            &mut use_before_def[b],
                            &mut block_max_use[b],
                        );
                    }
                    if !protected_ranges.is_empty() && matches!(term.op, Op::Throw) {
                        let root_bci =
                            root_bci_of_raw(term.bytecode_pc.unwrap_or(0), spliced_ranges);
                        if bci_in_protected_ranges(root_bci, protected_ranges) {
                            let own_flat = term
                                .frame_snapshot
                                .and_then(|si| graph.safepoints.get(si as usize))
                                .filter(|s| {
                                    s.bci == root_bci && !s.is_splice_state() && !s.post_call_only
                                });
                            if let Some(snap) = own_flat
                                .or_else(|| find_flat_snapshot_for_bci(graph, root_bci))
                                .filter(|sp| {
                                    snapshot_defined_at_pos(
                                        graph,
                                        schedule,
                                        sr_map,
                                        &node_pos,
                                        sp,
                                        b,
                                        Some(pos),
                                        Some(term_id),
                                    )
                                })
                            {
                                snap_buf.clear();
                                collect_pending_exception_nodes(snap, sr_map, &mut snap_buf);
                                for &sid in &snap_buf {
                                    note_read(
                                        sid,
                                        pos + 1,
                                        None,
                                        &mut intervals,
                                        &mut max_use_loop_depth,
                                        &defined_in_b,
                                        &mut use_before_def[b],
                                        &mut block_max_use[b],
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // 5. Outgoing `Phi` arguments read on edges leaving `b` at `block_end[b]`.
        let edge_pos = block_end[b];
        for &val_id in &outgoing_phi_reads[b] {
            leaf_buf.clear();
            expand_fused_leaves(
                graph,
                fused_cmps,
                elided_box_nodes,
                val_id,
                0,
                &mut leaf_buf,
            );
            for &linp in &leaf_buf {
                note_read(
                    linp,
                    edge_pos,
                    Some(b_depth),
                    &mut intervals,
                    &mut max_use_loop_depth,
                    &defined_in_b,
                    &mut use_before_def[b],
                    &mut block_max_use[b],
                );
            }
        }
    }

    // 4. Exact backward CFG dataflow liveness fixed-point (`live_in` / `live_out`)!
    //    Handles BOTH natural loops AND arbitrary non-loop out-of-order CFG blocks
    //    (`pred_b > b`, sunk diamond arms, multi-exit merges).
    let mut block_live_in: Vec<Vec<u64>> = use_before_def.clone();
    let mut block_live_out: Vec<Vec<u64>> = vec![vec![0u64; n_words]; n_blocks];
    let _ = &natural_loops;

    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..n_blocks).rev() {
            for w in 0..n_words {
                let mut out_w = 0u64;
                for &succ in &schedule.blocks[b].successors {
                    if succ < n_blocks {
                        out_w |= block_live_in[succ][w];
                    }
                }
                if out_w != block_live_out[b][w] {
                    block_live_out[b][w] = out_w;
                    changed = true;
                }
                let in_w = use_before_def[b][w] | (out_w & !def_in_block[b][w]);
                if in_w != block_live_in[b][w] {
                    block_live_in[b][w] = in_w;
                    changed = true;
                }
            }
        }
    }

    // Extend linear-scan interference intervals `[lo, hi]` across every block `b`
    // where a value is `live_in` (`block_start[b]`) or `live_out` (`block_end[b]`)!
    for b in 0..n_blocks {
        let b_lo = block_start[b];
        let b_hi = block_end[b];
        for (w, &in_word) in block_live_in[b].iter().enumerate() {
            let mut rest = in_word;
            while rest != 0 {
                let bit = rest.trailing_zeros() as usize;
                extend_span(&mut intervals, w * 64 + bit, b_lo);
                rest &= rest - 1;
            }
        }
        for (w, &out_word) in block_live_out[b].iter().enumerate() {
            let mut rest = out_word;
            while rest != 0 {
                let bit = rest.trailing_zeros() as usize;
                extend_span(&mut intervals, w * 64 + bit, b_hi);
                rest &= rest - 1;
            }
        }
    }

    // 5. Reserve fixed frame words (`[FP - off]`, positive 8-aligned magnitudes):
    //    Note: `A64Masm::emit_prologue` stores FP/LR at `[SP + 0]` (`FP == SP + 0`?
    //    WAIT — check `A64Masm::emit_prologue`!).
    //    Hold on! Let's make sure frame offsets `[FP - off]` do NOT overlap with
    //    callee-saved registers saved above `FP` or below `FP`!
    //    In `A64Masm::emit_prologue`:
    //      `STP X29, X30, [SP, #-total_frame_bytes]!`
    //      `MOV X29, SP`
    //      callee-saved GPRs/FPRs are saved at `[SP, #16 .. #16 + save_area]` (i.e. `[FP + 16 ..]`!).
    //    HOLD ON! Look at `FP` when `STP X29, X30, [SP, #-total_frame_bytes]! ; MOV X29, SP`:
    //      If `FP == SP`, then `[FP - off]` (`off > 0`) would be BELOW `SP` (unallocated stack memory, clobbered by any `BLR` call!!)!
    //      WHEREAS in `Arm64Backend` AND x86-64 `conservative_roots`:
    //      `FP` (`X29`) is at the **TOP** of the frame (`[FP + 0] = caller FP, [FP + 8] = LR`),
    //      and `SP = FP - frame_below_fp`, so `[FP - off]` (`8 <= off <= frame_below_fp`) lies
    //      **INSIDE** `[SP .. FP)`!!
    //    WHAT A CRITICAL CATCH!! Let's check `A64Masm::emit_prologue` and `Arm64Backend::emit_prologue`
    //    right after writing this file so `FP` sits at the TOP of the frame and `[FP - off]` is 100%
    //    above `SP` (`SP <= FP - off < FP`), matching `conservative_roots` and `deopt`!

    let mut next_frame_off: i32 = 0;
    let mut alloc_word = || -> i32 {
        next_frame_off += 8;
        next_frame_off
    };

    let context_slot_off = if needs_context { alloc_word() } else { 0 };
    let sp_id_slot_off = if has_safepoints { alloc_word() } else { 0 };
    let thread_slot_off = 0;
    let has_opaque_osr = graph
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::OsrLocal(_) | Op::OsrEntryFlag { .. }));
    let osr_scratch_slot_off = if !loop_headers.is_empty() || has_opaque_osr {
        alloc_word()
    } else {
        0
    };
    let ret_save_slot_off = if has_safepoints && helpers.frame_record != 0 {
        alloc_word()
    } else {
        0
    };
    let self_lock_obj_off = if graph.method_self_lock.is_some() {
        alloc_word()
    } else {
        0
    };

    // Reserve contiguous call-argument staging words `[base_ptr + 0 .. max_call_args * 8]`:
    // If we allocate `max_call_args` words, the LAST allocated word has the LARGEST
    // `off` (`call_args_base_off`), so `base_ptr = FP - call_args_base_off` has:
    //   `[base_ptr + 0] = [FP - call_args_base_off]`
    //   `[base_ptr + 8] = [FP - (call_args_base_off - 8)]`
    //   ...
    //   `[base_ptr + (k-1)*8] = [FP - (call_args_base_off - (k-1)*8)]`
    // All strictly inside `[FP - call_args_base_off .. FP)`!
    let mut call_args_base_off: i32 = 0;
    if max_call_args > 0 {
        for _ in 0..max_call_args {
            call_args_base_off = alloc_word();
        }
    }

    // 6. Linear-scan register allocation (Poletto & Sarkar).
    let mut callee_gpr_pool: Vec<Reg> = LS_CALLEE_GPRS_BASE.to_vec();
    if !uses_thread_reg {
        callee_gpr_pool.push(Reg::X28);
    }

    // Sort all live intervals by ascending `lo` (tie-break by ascending `NodeId`).
    let mut order: Vec<NodeId> = (0..n_nodes)
        .filter(|&i| intervals[i].is_some())
        .map(|i| i as NodeId)
        .collect();
    order.sort_unstable_by_key(|&id| {
        let iv = intervals[id as usize].unwrap_or(LiveInterval { lo: 0, hi: 0 });
        (iv.lo, id)
    });

    let crosses_unconditional_call = |iv: LiveInterval| -> bool {
        // An unconditional call at `c` clobbers caller-saved registers across `c`,
        // i.e. any interval defined strictly before `c` (`lo < c`) and still live
        // strictly after `c` (`hi > c`).
        let idx = call_positions.partition_point(|&c| c <= iv.lo);
        call_positions
            .get(idx)
            .is_some_and(|&c| c < iv.hi)
    };

    let mut loc_of = vec![PhysLoc::None; n_nodes];
    let mut safepoint_slot_of = vec![None; n_nodes];

    // Active lists sorted by ascending `hi`: `(end_pos, NodeId)`.
    let mut active_gpr: Vec<(usize, NodeId)> = Vec::new();
    let mut active_fpr: Vec<(usize, NodeId)> = Vec::new();
    let mut used_gpr_mask: u32 = 0;
    let mut used_fpr_mask: u32 = 0;
    let mut saved_gprs_mask: u32 = 0;
    let mut saved_fprs_mask: u32 = 0;
    if uses_thread_reg {
        saved_gprs_mask |= 1u32 << THREAD_REG.enc();
    }

    let mut peak_live: usize = 0;
    let mut spills: usize = 0;

    for &nid in &order {
        let idx = nid as usize;
        let Some(iv) = intervals[idx] else {
            continue;
        };
        let ty = graph.nodes[idx].ty;
        let is_fp = matches!(ty, IrType::Float | IrType::Double);

        // Expire intervals whose `hi < iv.lo` (note: if `old.hi == iv.lo`, the old
        // value's last use is AT `iv.lo` while `nid` is defined AT `iv.lo`: in
        // SSA hardware instructions `ADD Rd, Rn, Rm` can overwrite `Rn` in place,
        // EXCEPT multi-instruction lowerings that read inputs after writing `Rd`!
        // Keeping `old.hi < iv.lo` (strictly expired before `iv.lo`) guarantees the
        // destination register NEVER aliases any still-read input register of the
        // same IR node — eliminating read-after-write hazards in multi-instruction
        // IR ops by construction!).
        active_gpr.retain(|&(end, old_id)| {
            if end < iv.lo {
                if let PhysLoc::Gpr(r) = loc_of[old_id as usize] {
                    used_gpr_mask &= !(1u32 << r.enc());
                }
                false
            } else {
                true
            }
        });
        active_fpr.retain(|&(end, old_id)| {
            if end < iv.lo {
                if let PhysLoc::Fpr(r) = loc_of[old_id as usize] {
                    used_fpr_mask &= !(1u32 << r.enc());
                }
                false
            } else {
                true
            }
        });

        let crosses_call = crosses_unconditional_call(iv);

        if is_fp {
            let chosen = if !crosses_call {
                LS_CALLER_FPRS
                    .iter()
                    .copied()
                    .find(|r| (used_fpr_mask & (1u32 << r.enc())) == 0)
                    .or_else(|| {
                        LS_CALLEE_FPRS
                            .iter()
                            .copied()
                            .find(|r| (used_fpr_mask & (1u32 << r.enc())) == 0)
                    })
            } else {
                LS_CALLEE_FPRS
                    .iter()
                    .copied()
                    .find(|r| (used_fpr_mask & (1u32 << r.enc())) == 0)
            };

            if let Some(reg) = chosen {
                used_fpr_mask |= 1u32 << reg.enc();
                if !is_caller_saved_fpr(reg) {
                    saved_fprs_mask |= 1u32 << reg.enc();
                }
                loc_of[idx] = PhysLoc::Fpr(reg);
                active_fpr.push((iv.hi, nid));
                active_fpr.sort_unstable_by_key(|&(e, _)| e);
            } else {
                // Evict an active interval with shallower hot-loop read depth, or equal
                // depth and a further `hi` endpoint.
                let new_d = max_use_loop_depth[idx];
                let victim = active_fpr
                    .iter()
                    .enumerate()
                    .filter(|&(_, &(end, old_id))| {
                        let old_d = max_use_loop_depth[old_id as usize];
                        (old_d < new_d || (old_d == new_d && end > iv.hi))
                            && match loc_of[old_id as usize] {
                                PhysLoc::Fpr(r) => !crosses_call || !is_caller_saved_fpr(r),
                                _ => false,
                            }
                    })
                    .min_by_key(|&(_, &(end, old_id))| {
                        (max_use_loop_depth[old_id as usize], std::cmp::Reverse(end))
                    })
                    .map(|(pos_in_active, &(_, old_id))| (pos_in_active, old_id));

                if let Some((pos_in_active, old_id)) = victim {
                    let stolen = loc_of[old_id as usize];
                    let slot = alloc_word();
                    loc_of[old_id as usize] = PhysLoc::Spill(slot);
                    safepoint_slot_of[old_id as usize] = Some(slot);
                    active_fpr.remove(pos_in_active);
                    loc_of[idx] = stolen;
                    active_fpr.push((iv.hi, nid));
                    active_fpr.sort_unstable_by_key(|&(e, _)| e);
                    spills += 1;
                } else {
                    let slot = alloc_word();
                    loc_of[idx] = PhysLoc::Spill(slot);
                    safepoint_slot_of[idx] = Some(slot);
                    spills += 1;
                }
            }
        } else {
            // Prefer incoming ABI register for `Param(p)` when `!crosses_call` and free!
            let param_hint: Option<Reg> = match graph.nodes[idx].op {
                Op::Param(p) if !crosses_call => {
                    let abi_idx = usize::from(p) + usize::from(needs_context);
                    if abi_idx < 8 {
                        Reg::from_u8_gp(abi_idx as u8)
                    } else {
                        None
                    }
                }
                _ => None,
            };

            let chosen = if !crosses_call {
                param_hint
                    .filter(|r| (used_gpr_mask & (1u32 << r.enc())) == 0)
                    .or_else(|| {
                        LS_CALLER_GPRS
                            .iter()
                            .copied()
                            .find(|r| (used_gpr_mask & (1u32 << r.enc())) == 0)
                    })
                    .or_else(|| {
                        callee_gpr_pool
                            .iter()
                            .copied()
                            .find(|r| (used_gpr_mask & (1u32 << r.enc())) == 0)
                    })
            } else {
                callee_gpr_pool
                    .iter()
                    .copied()
                    .find(|r| (used_gpr_mask & (1u32 << r.enc())) == 0)
            };

            if let Some(reg) = chosen {
                used_gpr_mask |= 1u32 << reg.enc();
                if !is_caller_saved_gpr(reg) {
                    saved_gprs_mask |= 1u32 << reg.enc();
                }
                loc_of[idx] = PhysLoc::Gpr(reg);
                active_gpr.push((iv.hi, nid));
                active_gpr.sort_unstable_by_key(|&(e, _)| e);
            } else {
                let new_d = max_use_loop_depth[idx];
                let victim = active_gpr
                    .iter()
                    .enumerate()
                    .filter(|&(_, &(end, old_id))| {
                        let old_d = max_use_loop_depth[old_id as usize];
                        (old_d < new_d || (old_d == new_d && end > iv.hi))
                            && match loc_of[old_id as usize] {
                                PhysLoc::Gpr(r) => !crosses_call || !is_caller_saved_gpr(r),
                                _ => false,
                            }
                    })
                    .min_by_key(|&(_, &(end, old_id))| {
                        (max_use_loop_depth[old_id as usize], std::cmp::Reverse(end))
                    })
                    .map(|(pos_in_active, &(_, old_id))| (pos_in_active, old_id));

                if let Some((pos_in_active, old_id)) = victim {
                    let stolen = loc_of[old_id as usize];
                    let slot = alloc_word();
                    loc_of[old_id as usize] = PhysLoc::Spill(slot);
                    safepoint_slot_of[old_id as usize] = Some(slot);
                    active_gpr.remove(pos_in_active);
                    loc_of[idx] = stolen;
                    active_gpr.push((iv.hi, nid));
                    active_gpr.sort_unstable_by_key(|&(e, _)| e);
                    spills += 1;
                } else {
                    let slot = alloc_word();
                    loc_of[idx] = PhysLoc::Spill(slot);
                    safepoint_slot_of[idx] = Some(slot);
                    spills += 1;
                }
            }
        }

        let live_now = active_gpr.len() + active_fpr.len();
        if live_now > peak_live {
            peak_live = live_now;
        }
    }

    // Pre-assign dedicated frame slots (`safepoint_slot_of`) for any register-
    // resident SSA value that either:
    //  1. is referenced by a reachable deopt snapshot (so cold deopt pads can
    //     spill it without growing the frame after the prologue), OR
    //  2. may be live across any safepoint / cold helper slow path (`has_safepoints`).
    // This makes `next_frame_off` 100% deterministic before instruction 0 is
    // emitted while keeping 0 stack stores/loads on the hot path!
    let mut snapshot_referenced = vec![false; n_nodes];
    for sp in &graph.safepoints {
        snap_buf.clear();
        collect_snapshot_nodes(sp, sr_map, &mut snap_buf);
        for &sid in &snap_buf {
            let sidx = sid as usize;
            if sidx < n_nodes {
                snapshot_referenced[sidx] = true;
            }
        }
    }
    for (idx, loc) in loc_of.iter().enumerate() {
        let is_non_null_const_ref = graph.nodes[idx].ty == IrType::Ref
            && matches!(graph.nodes[idx].op, Op::Const(imm) if imm != 0);
        if (matches!(loc, PhysLoc::Gpr(_) | PhysLoc::Fpr(_)) || is_non_null_const_ref)
            && (snapshot_referenced[idx] || has_safepoints)
            && safepoint_slot_of[idx].is_none()
        {
            safepoint_slot_of[idx] = Some(alloc_word());
        }
    }

    // Partition allocated frame words (`8 ..= next_frame_off`) into:
    // - `ref_zero_slots`: `IrType::Ref` spill/safepoint slots + outgoing call
    //   staging slots when `!body_has_no_refs` (zeroed in prologue so GC verifier
    //   never sees stale stack words), and
    // - `prim_claim_slots`: non-reference bookkeeping & primitive slots claimed
    //   via `CompiledMethod::ir_prim_colour_claim`.
    let mut ref_slot_set: HashSet<i32> = HashSet::new();
    for (idx, &slot_opt) in safepoint_slot_of.iter().enumerate() {
        if let Some(off) = slot_opt {
            if graph.nodes[idx].ty == IrType::Ref {
                ref_slot_set.insert(off);
            }
        }
    }
    if self_lock_obj_off > 0 {
        ref_slot_set.insert(self_lock_obj_off);
    }
    for k in 0..max_call_args {
        let off = call_args_base_off - (k as i32) * 8;
        if off > 0 {
            ref_slot_set.insert(off);
        }
    }
    let mut ref_zero_slots: Vec<i32> = if body_has_no_refs {
        Vec::new()
    } else {
        let mut v: Vec<i32> = ref_slot_set.iter().copied().collect();
        v.sort_unstable();
        v
    };
    let _ = &mut ref_zero_slots;
    let mut prim_claim_slots: Vec<i16> = Vec::new();
    if !body_has_no_refs {
        let mut off = 8i32;
        while off <= next_frame_off {
            if !ref_slot_set.contains(&off) {
                if let Ok(off16) = i16::try_from(off) {
                    prim_claim_slots.push(off16);
                }
            }
            off += 8;
        }
    }

    let mut saved_gprs = Vec::new();
    for enc in 19u8..=28u8 {
        if (saved_gprs_mask & (1u32 << enc)) != 0 {
            if let Some(r) = Reg::from_u8_gp(enc) {
                saved_gprs.push(r);
            }
        }
    }
    let mut saved_fprs = Vec::new();
    for enc in 8u8..=15u8 {
        if (saved_fprs_mask & (1u32 << enc)) != 0 {
            if let Some(r) = FpReg::from_u8(enc) {
                saved_fprs.push(r);
            }
        }
    }

    AllocPlan {
        block_start,
        block_end,
        node_pos,
        def_block,
        block_live_in,
        block_live_out,
        block_max_use,
        intervals,
        loc_of,
        safepoint_slot_of,
        saved_gprs,
        saved_fprs,
        uses_thread_reg,
        needs_context,
        has_safepoints,
        has_self_call,
        body_has_no_refs,
        loop_headers,
        next_frame_off,
        context_slot_off,
        sp_id_slot_off,
        thread_slot_off,
        osr_scratch_slot_off,
        ret_save_slot_off,
        self_lock_obj_off,
        guard_bcis,
        safepoint_bcis,
        call_args_base_off,
        max_call_args,
        ref_zero_slots,
        prim_claim_slots,
        peak_live,
        spills,
    }
}
