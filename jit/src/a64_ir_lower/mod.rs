// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! AArch64 optimizing IR lowerer (`jit/src/a64_ir_lower/`).
//!
//! Lowers the target-neutral Sea-of-Nodes SSA [`Graph`] and [`Schedule`] to
//! AArch64 machine code exclusively through [`crate::a64_masm::A64Masm`],
//! obeying every rule of `docs/feature-designs/aarch64-jit-architecture.md`:
//! - Compiled unconditionally on all hosts (so host `cargo test` exercises full
//!   AArch64 optimizing lowering, regalloc, NEON vector pre-loops, oop maps,
//!   deopt pads, OSR entry stubs, and post-emit verification in milliseconds).
//! - Authoritative linear-scan register allocation (`regalloc.rs`) with zero
//!   write-through home stores on the hot path.
//! - Out-of-line cold deoptimization pads & OSR entry stubs (`deopt_osr.rs`).
//! - 128-bit NEON vector pre-loops (`neon_loops.rs`) consuming
//!   `crate::ir_vector_loop::plan_vector_loops`.
//! - Data-cell inline caches (`LDAR` guard), explicit JMM barriers (`LDAR`,
//!   `STLR`, `DMB ISHST`, `DMB ISH`), and precise positive `[FP - off]` oop maps.

mod call_prefixes;
mod deopt_osr;
pub(crate) mod neon_loops;
mod ops;
mod ops_call_and_term;
mod regalloc;
#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! {
    /// `0` = off, `1` = force AArch64 C2 lowerer, `2` = force AArch64 C1 lowerer.
    static FORCE_A64_LOWER_IN_TEST: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn force_a64_lower_in_test() -> bool {
    FORCE_A64_LOWER_IN_TEST.with(|c| c.get() != 0)
}

#[cfg(not(test))]
#[inline]
pub(crate) fn force_a64_lower_in_test() -> bool {
    false
}

#[cfg(test)]
pub(crate) fn force_a64_c1_lower_in_test() -> bool {
    FORCE_A64_LOWER_IN_TEST.with(|c| c.get() == 2)
}

#[cfg(not(test))]
#[inline]
pub(crate) fn force_a64_c1_lower_in_test() -> bool {
    false
}

#[cfg(test)]
pub(crate) struct ForceA64LowerScope(u8);

#[cfg(test)]
impl ForceA64LowerScope {
    pub(crate) fn enter() -> Self {
        let prev = FORCE_A64_LOWER_IN_TEST.with(|c| c.replace(1));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for ForceA64LowerScope {
    fn drop(&mut self) {
        FORCE_A64_LOWER_IN_TEST.with(|c| c.set(self.0));
    }
}

#[cfg(test)]
pub(crate) struct ForceA64C1LowerScope(u8);

#[cfg(test)]
impl ForceA64C1LowerScope {
    pub(crate) fn enter() -> Self {
        let prev = FORCE_A64_LOWER_IN_TEST.with(|c| c.replace(2));
        Self(prev)
    }
}

#[cfg(test)]
impl Drop for ForceA64C1LowerScope {
    fn drop(&mut self) {
        FORCE_A64_LOWER_IN_TEST.with(|c| c.set(self.0));
    }
}

use std::collections::{HashMap, HashSet};

use cratonvm_jit_aarch64::{Aarch64CpuFeatures, Reg, XZR};

use crate::a64_masm::{
    A64Masm, CopyLoc, CopySrc, FpMemWidth, GpMemWidth, MasmLabel, ParallelMove, PcMarker,
    TargetRegs,
};
use crate::bailout::{record_bailout, Bailout, BailoutReason};
use crate::deopt::{
    DeoptAction, DeoptReason, DeoptVerifier, MethodFrameLimits, OopCoverage,
};
use crate::ir::{Graph, IrInlineFrameSites, IrType, NodeId, Op, NO_NODE};
use crate::ir_check_elim::{self, CheckElision};
use crate::ir_lower::{
    DeadRefClearBytecode, IrPollModeExits, PollExitBytecode, ScalarReplacementMap,
};
use crate::ir_schedule::Schedule;
use crate::ir_vector_loop::{self, VecLoopPlan};
use crate::{CompiledMethod, DirectHelperTable, ExecutableBuffer, JitRuntimeHelpers, OopMapEntry};

use deopt_osr::{ColdDeoptReq, EmittedDeoptPad, EmittedOsrStub};
use regalloc::{
    build_ctrl_to_block, is_caller_saved_fpr, is_caller_saved_gpr, node_defines_value,
    plan_allocation, resolve_pred_block, AllocPlan, PhysLoc, SCRATCH0, SCRATCH1, SCRATCH2,
    THREAD_REG,
};

struct PendingOopMap {
    marker: PcMarker,
    sp_id: u32,
    bci: i32,
    frame_slot_offsets: Vec<i16>,
    is_call_return: bool,
}

struct A64Lowerer<'a> {
    masm: A64Masm,
    graph: &'a Graph,
    schedule: &'a Schedule,
    helpers: &'a JitRuntimeHelpers,
    direct_helpers: &'a DirectHelperTable,
    check_elim: CheckElision,
    alloc: AllocPlan,
    fused_cmps: HashSet<NodeId>,
    ctrl_to_block: Vec<Option<usize>>,
    block_phis: Vec<Vec<NodeId>>,
    spliced_ranges: &'a [(usize, usize, usize)],
    sr_map: Option<&'a ScalarReplacementMap>,
    direct_calls: &'a HashMap<usize, (usize, bool)>,
    ic_slots: &'a HashMap<usize, (usize, usize)>,
    cycle_cells: &'a HashMap<usize, usize>,
    compact_fields: &'a HashMap<(usize, bool), (u32, bool, u8)>,
    inline_frame_sites: &'a IrInlineFrameSites,
    tlab_announce_classes: &'a HashSet<u32>,
    protected_ranges: &'a [(u32, u32)],
    osr_handler_reachable: Option<&'a [u32]>,
    poll_mode_exits: IrPollModeExits,
    is_synchronized_body: bool,
    num_params: usize,

    // Frame geometry (all positive distances below FP; `frame_below_fp` is 16-aligned).
    spill_cap_off: i32,
    fpr_save_off: i32, // negative signed offset from FP (`-pos`)
    gpr_save_off: i32, // negative signed offset from FP (`-pos`)
    frame_below_fp: i32,

    // Labels & tracking.
    self_entry_label: MasmLabel,
    self_inner_label: MasmLabel,
    epilogue_label: MasmLabel,
    block_labels: Vec<MasmLabel>,
    sieve_plans_by_edge: HashMap<(usize, usize), neon_loops::SieveMarkPlan>,
    vec_plans_by_edge: HashMap<(usize, usize), VecLoopPlan>,
    strided_plans_by_edge: HashMap<(usize, usize), neon_loops::StridedStorePlan>,
    vec_entry_labels: HashMap<usize, MasmLabel>,

    next_sp_id: u32,
    pending_oop_maps: Vec<PendingOopMap>,
    pending_exit_poll_markers: Vec<PcMarker>,
    cold_deopts: Vec<ColdDeoptReq>,
    emitted_deopts: Vec<EmittedDeoptPad>,
    emitted_osr_stubs: Vec<EmittedOsrStub>,
    call_exc_bcis: Vec<usize>,
    propagating_exit_holds_monitor: bool,
    static_init_classes: Vec<u32>,
    typecheck_seen_cells: Vec<Box<crate::TypecheckSeenCell>>,
    staged_ref_call_arg_offs: Vec<i16>,
    elided_hashmap_box_nodes: HashSet<NodeId>,
    elided_parse_long_nodes: HashSet<NodeId>,
    g1_eden_fresh_stores: HashSet<NodeId>,
    sync_window_nodes: HashSet<NodeId>,
    guard_bcis: HashSet<usize>,
    layout_epoch_checked_in_block: bool,
    cur_site_node: Option<NodeId>,
    cur_site_loc: Option<(usize, usize)>,
    compile_id_val: u32,
    c1_counter_base: Option<u64>,
    unbound_static_calls: u16,
    failed: bool,
}

/// Full entry point called by `jit/src/lib_parts/ir_tier_attempt.rs` on AArch64
/// (and available on all hosts for cross-target testing).
#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_aarch64(
    direct_helpers: &DirectHelperTable,
    graph: &Graph,
    schedule: &Schedule,
    num_params: usize,
    num_locals: usize,
    helpers: &JitRuntimeHelpers,
    _branch_hints: &HashMap<usize, bool>,
    spliced_ranges: &[(usize, usize, usize)],
    sr_map: Option<&ScalarReplacementMap>,
    direct_calls: &HashMap<usize, (usize, bool)>,
    ic_slots: &HashMap<usize, (usize, usize)>,
    compact_fields: &HashMap<(usize, bool), (u32, bool, u8)>,
    inline_frame_sites: &IrInlineFrameSites,
    cycle_cells: &HashMap<usize, usize>,
    tlab_announce_classes: &HashSet<u32>,
    _array_list: Option<crate::ArrayListFieldLayout>,
    protected_ranges: &[(u32, u32)],
    osr_handler_reachable: Option<&[u32]>,
    poll_mode_exits: IrPollModeExits,
    _poll_exit_bytecode: Option<PollExitBytecode<'_>>,
    dead_ref_clear_code: Option<DeadRefClearBytecode<'_>>,
) -> Option<CompiledMethod> {
    lower_aarch64_c1_aware(
        direct_helpers,
        graph,
        schedule,
        num_params,
        num_locals,
        helpers,
        _branch_hints,
        spliced_ranges,
        sr_map,
        direct_calls,
        ic_slots,
        compact_fields,
        inline_frame_sites,
        cycle_cells,
        tlab_announce_classes,
        _array_list,
        protected_ranges,
        osr_handler_reachable,
        poll_mode_exits,
        _poll_exit_bytecode,
        dead_ref_clear_code,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_aarch64_c1_aware(
    direct_helpers: &DirectHelperTable,
    graph: &Graph,
    schedule: &Schedule,
    num_params: usize,
    num_locals: usize,
    helpers: &JitRuntimeHelpers,
    _branch_hints: &HashMap<usize, bool>,
    spliced_ranges: &[(usize, usize, usize)],
    sr_map: Option<&ScalarReplacementMap>,
    direct_calls: &HashMap<usize, (usize, bool)>,
    ic_slots: &HashMap<usize, (usize, usize)>,
    compact_fields: &HashMap<(usize, bool), (u32, bool, u8)>,
    inline_frame_sites: &IrInlineFrameSites,
    cycle_cells: &HashMap<usize, usize>,
    tlab_announce_classes: &HashSet<u32>,
    _array_list: Option<crate::ArrayListFieldLayout>,
    protected_ranges: &[(u32, u32)],
    osr_handler_reachable: Option<&[u32]>,
    poll_mode_exits: IrPollModeExits,
    _poll_exit_bytecode: Option<PollExitBytecode<'_>>,
    dead_ref_clear_code: Option<DeadRefClearBytecode<'_>>,
    c1_mode: bool,
) -> Option<CompiledMethod> {
    // Consume the optimizer's per-compile thread-local flags first (same contract as `ir_lower`).
    let _ = crate::ir_optimize::take_unroll_used_unreachable_frames();
    let _ = crate::ir_optimize::take_unroll_stranded_frames();

    let is_synchronized_body = dead_ref_clear_code.is_some_and(|bc| bc.method_synchronized);
    lower_aarch64_with_cpu_c1_aware(
        cratonvm_jit_aarch64::host_cpu_features(),
        direct_helpers,
        graph,
        schedule,
        num_params,
        num_locals,
        helpers,
        spliced_ranges,
        sr_map,
        direct_calls,
        ic_slots,
        compact_fields,
        inline_frame_sites,
        cycle_cells,
        tlab_announce_classes,
        protected_ranges,
        osr_handler_reachable,
        poll_mode_exits,
        is_synchronized_body,
        c1_mode,
    )
}

/// Lower `graph` + `schedule` for explicit `cpu` features (used by unit tests on x86-64 hosts).
#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_aarch64_with_cpu(
    cpu: Aarch64CpuFeatures,
    direct_helpers: &DirectHelperTable,
    graph: &Graph,
    schedule: &Schedule,
    num_params: usize,
    _num_locals: usize,
    helpers: &JitRuntimeHelpers,
    spliced_ranges: &[(usize, usize, usize)],
    sr_map: Option<&ScalarReplacementMap>,
    direct_calls: &HashMap<usize, (usize, bool)>,
    ic_slots: &HashMap<usize, (usize, usize)>,
    compact_fields: &HashMap<(usize, bool), (u32, bool, u8)>,
    inline_frame_sites: &IrInlineFrameSites,
    cycle_cells: &HashMap<usize, usize>,
    tlab_announce_classes: &HashSet<u32>,
    protected_ranges: &[(u32, u32)],
    osr_handler_reachable: Option<&[u32]>,
    poll_mode_exits: IrPollModeExits,
    is_synchronized_body: bool,
) -> Option<CompiledMethod> {
    lower_aarch64_with_cpu_c1_aware(
        cpu,
        direct_helpers,
        graph,
        schedule,
        num_params,
        _num_locals,
        helpers,
        spliced_ranges,
        sr_map,
        direct_calls,
        ic_slots,
        compact_fields,
        inline_frame_sites,
        cycle_cells,
        tlab_announce_classes,
        protected_ranges,
        osr_handler_reachable,
        poll_mode_exits,
        is_synchronized_body,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_aarch64_with_cpu_c1_aware(
    cpu: Aarch64CpuFeatures,
    direct_helpers: &DirectHelperTable,
    graph: &Graph,
    schedule: &Schedule,
    num_params: usize,
    _num_locals: usize,
    helpers: &JitRuntimeHelpers,
    spliced_ranges: &[(usize, usize, usize)],
    sr_map: Option<&ScalarReplacementMap>,
    direct_calls: &HashMap<usize, (usize, bool)>,
    ic_slots: &HashMap<usize, (usize, usize)>,
    compact_fields: &HashMap<(usize, bool), (u32, bool, u8)>,
    inline_frame_sites: &IrInlineFrameSites,
    cycle_cells: &HashMap<usize, usize>,
    tlab_announce_classes: &HashSet<u32>,
    protected_ranges: &[(u32, u32)],
    osr_handler_reachable: Option<&[u32]>,
    poll_mode_exits: IrPollModeExits,
    is_synchronized_body: bool,
    c1_mode: bool,
) -> Option<CompiledMethod> {
    crate::ir_lower::clear_lower_bail();
    let n_nodes = graph.nodes.len();
    let n_blocks = schedule.blocks.len();
    if n_blocks == 0 || n_nodes == 0 {
        return None;
    }

    // Refuse > TRY_CALL_MAX_WORDS incoming words (`vm_ctx` + `num_params` fit `X0..X7` + `[FP + 16 ..]`).
    if num_params > crate::TRY_CALL_MAX_WORDS {
        return None;
    }

    // Self-locking IR bodies must not carry exception-table protected ranges
    // (`ir_self_lock_candidate` already excludes them; enforce the backend invariant).
    if graph.method_self_lock.is_some() && !protected_ranges.is_empty() {
        crate::ir::note_sync_splice_census(
            crate::ir_lower::SelfLockRefusal::ProtectedRange.census_row(),
        );
        return None;
    }

    // Armed local catch-entry arms (`catch_arm_sites` non-empty) are retried cleanly
    // without `catch_arms` by `ir_tier`.
    if !graph.catch_arm_sites.is_empty() {
        return None;
    }

    // Refuse any unarmed raising node inside a spliced callee's covered `try` range
    // (`splice_handler_covered`), publishing `note_sync_window_refused_pc` so `ir_tier`
    // rebuilds without that splice rather than skipping the callee's `catch`!
    if refuse_unarmed_splice_handler_exits_a64(graph, schedule) {
        return None;
    }

    // Validate synchronized splice monitor windows (`Graph::sync_splice_windows`) on the
    // final schedule (refusing unpaired halves or trapping ops scheduled inside a window,
    // and blaming the splice pc via `note_sync_window_refused_pc` for retry without it).
    if !graph.sync_splice_windows.is_empty() {
        for (idx, node) in graph.nodes.iter().enumerate() {
            if matches!(node.op, Op::MonitorEnter | Op::MonitorExit) {
                if let Err(why) =
                    crate::ir_lower::sync_splice_window_refusal_for(graph, schedule, idx as NodeId)
                {
                    if let Some(pc) = node.bytecode_pc {
                        crate::ir_lower::note_sync_window_refused_pc(pc);
                    }
                    record_bailout(&Bailout::with_context(
                        BailoutReason::UnsupportedShape("synchronized splice window"),
                        why,
                    ));
                    return None;
                }
            }
        }
    }
    let sync_window_nodes = crate::ir_lower::sync_window_no_chain_nodes_for(graph, schedule);
    let guard_bcis = collect_live_guard_bcis(graph);

    // Check null/bounds/guard elimination facts over the scheduled CFG.
    let check_elim = ir_check_elim::analyze(graph, schedule);

    // Identify single-use `Cmp`/`LCmp`/`FCmp` nodes fused into an `If` or `Guard`
    // in the same block (and not referenced by any snapshot or scalar-replaced object!).
    let fused_cmps = find_fused_cmps_with_sr(graph, schedule, sr_map);

    // Identify single-use `Integer.valueOf(int)` calls consumed solely by an inline
    // `HashMap.get` / `HashMap.put`, and single-use `String.substring` / `Matcher.group`
    // calls consumed solely by `Long.parseLong`, so `plan_allocation` keeps their
    // underlying operands live to the consumer and allocates zero registers to the elided call!
    let (elided_hashmap_box_nodes, elided_parse_long_nodes) = find_elided_prefix_arg_nodes_with_sr(
        graph,
        schedule,
        spliced_ranges,
        protected_ranges,
        helpers,
        direct_helpers,
        sr_map,
    );
    let mut all_elided_nodes = elided_hashmap_box_nodes.clone();
    all_elided_nodes.extend(elided_parse_long_nodes.iter().copied());

    let alloc = plan_allocation(
        graph,
        schedule,
        helpers,
        direct_helpers,
        &check_elim,
        spliced_ranges,
        protected_ranges,
        sr_map,
        poll_mode_exits,
        &fused_cmps,
        &all_elided_nodes,
    );

    let total_entry_words = num_params + usize::from(alloc.needs_context);
    if total_entry_words > crate::TRY_CALL_MAX_WORDS
        || (alloc.has_self_call && total_entry_words > 8)
    {
        return None;
    }

    // Compute exact 16-byte-aligned frame layout below `FP`:
    //   `[FP - 8 ..= FP - spill_cap_off]` : fixed words + spills + safepoint/deopt homes
    //   `[FP - (spill_cap_off + 8) ..]`   : saved `D8..D15` FPRs, then saved `X19..X28` GPRs
    let spill_cap_off = alloc.next_frame_off;
    let saved_fpr_bytes = (alloc.saved_fprs.len() as i32) * 8;
    let saved_gpr_bytes = (alloc.saved_gprs.len() as i32) * 8;
    let raw_below_fp = spill_cap_off + saved_fpr_bytes + saved_gpr_bytes;
    let frame_below_fp = (raw_below_fp + 15) & !15;
    if frame_below_fp > 64 * 1024 {
        record_bailout(&Bailout::new(BailoutReason::UnsupportedShape(
            "a64_ir_lower: frame exceeds 64 KiB",
        )));
        return None;
    }

    // Place `saved_fprs` at `[FP - (spill_cap_off + saved_fpr_bytes) .. FP - spill_cap_off)`
    // (`stp_d` steps by `+8` bytes upward from `fpr_save_off`!), and `saved_gprs`
    // below them at `gpr_save_off = -(spill_cap_off + saved_fpr_bytes + saved_gpr_bytes)`.
    let fpr_save_off = -(spill_cap_off + saved_fpr_bytes);
    let gpr_save_off = -(spill_cap_off + saved_fpr_bytes + saved_gpr_bytes);

    let ctrl_to_block = build_ctrl_to_block(schedule, n_nodes);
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

    // Plan Sieve / NEON vector pre-loops / strided-store pre-loops on loop entry edges!
    let mut sieve_plans_by_edge: HashMap<(usize, usize), neon_loops::SieveMarkPlan> =
        HashMap::new();
    let mut vec_plans_by_edge: HashMap<(usize, usize), VecLoopPlan> = HashMap::new();
    let mut strided_plans_by_edge: HashMap<(usize, usize), neon_loops::StridedStorePlan> =
        HashMap::new();
    let block_of_ctrl = |c: NodeId| crate::ir_lower::ctrl_block_of(graph, schedule, c);
    for sm in neon_loops::plan_sieve_mark_loops(graph, schedule, &block_of_ctrl) {
        sieve_plans_by_edge.insert((sm.entry_pred, sm.header), sm);
    }
    if cpu.has_asimd && ir_vector_loop::ir_vector_loop_enabled() {
        let (plans, _) = ir_vector_loop::plan_vector_loops(graph, schedule, &block_of_ctrl);
        for p in plans {
            if !sieve_plans_by_edge.contains_key(&(p.entry_pred, p.header)) {
                vec_plans_by_edge.insert((p.entry_pred, p.header), p);
            }
        }
    }
    for sp in neon_loops::plan_strided_store_loops(graph, schedule, &block_of_ctrl) {
        if !sieve_plans_by_edge.contains_key(&(sp.entry_pred, sp.header))
            && !vec_plans_by_edge.contains_key(&(sp.entry_pred, sp.header))
        {
            strided_plans_by_edge.insert((sp.entry_pred, sp.header), sp);
        }
    }

    let mut masm = A64Masm::with_capacity(cpu, n_nodes * 16 + 256);
    let self_entry_label = masm.new_label();
    let self_inner_label = masm.new_label();
    let epilogue_label = masm.new_label();
    let mut block_labels = Vec::with_capacity(n_blocks);
    for _ in 0..n_blocks {
        block_labels.push(masm.new_label());
    }

    let mut compile_id_reservation = crate::CompileIdReservation::reserve();
    let compile_id_val = compile_id_reservation.id();

    crate::metrics::note_current_peak_live_values(alloc.peak_live);
    crate::metrics::note_current_spills(alloc.spills);

    let mut lowerer = A64Lowerer {
        masm,
        graph,
        schedule,
        helpers,
        direct_helpers,
        check_elim,
        alloc,
        fused_cmps,
        ctrl_to_block,
        block_phis,
        spliced_ranges,
        sr_map,
        direct_calls,
        ic_slots,
        cycle_cells,
        compact_fields,
        inline_frame_sites,
        tlab_announce_classes,
        protected_ranges,
        osr_handler_reachable,
        poll_mode_exits,
        is_synchronized_body,
        num_params,
        spill_cap_off,
        fpr_save_off,
        gpr_save_off,
        frame_below_fp,
        self_entry_label,
        self_inner_label,
        epilogue_label,
        block_labels,
        sieve_plans_by_edge,
        vec_plans_by_edge,
        strided_plans_by_edge,
        vec_entry_labels: HashMap::new(),
        next_sp_id: 1,
        pending_oop_maps: Vec::new(),
        pending_exit_poll_markers: Vec::new(),
        cold_deopts: Vec::new(),
        emitted_deopts: Vec::new(),
        emitted_osr_stubs: Vec::new(),
        call_exc_bcis: Vec::new(),
        propagating_exit_holds_monitor: false,
        static_init_classes: Vec::new(),
        typecheck_seen_cells: Vec::new(),
        staged_ref_call_arg_offs: Vec::new(),
        elided_hashmap_box_nodes,
        elided_parse_long_nodes,
        g1_eden_fresh_stores: if crate::ir_g1_edge_filter::g1_edge_filter_geom(direct_helpers)
            .is_some()
        {
            crate::ir_lower::opcost_alloc_fast::g1_eden_fresh_receiver_stores(
                graph,
                schedule,
                32 * 1024,
                |v| sr_map.is_some_and(|sr| sr.objects.contains_key(&v)),
            )
        } else {
            HashSet::new()
        },
        sync_window_nodes,
        guard_bcis,
        layout_epoch_checked_in_block: false,
        cur_site_node: None,
        cur_site_loc: None,
        compile_id_val,
        c1_counter_base: None,
        unbound_static_calls: 0,
        failed: false,
    };

    let c1_entry_counter = if c1_mode
        && !graph.osr_compile
        && crate::entry_counter::entry_counter_enabled_for_this_compile()
    {
        let counter = Box::new(crate::entry_counter::JitEntryCounter::new());
        lowerer.c1_counter_base = Some(counter.base_addr() as u64);
        Some(counter)
    } else {
        None
    };

    // 1. Emit method-entry prologue, parameter homing, thread/frame setup, and entry poll.
    //    External callers enter at `self_entry_label` (4-byte patchable `NOP`, then `X8 := 0`);
    //    recursive self-calls pass `JvmThread*` in `X8` and branch directly to `self_inner_label`!
    lowerer.masm.bind(lowerer.self_entry_label);
    lowerer.masm.emit_raw(|e| e.nop());
    let sweep_entry_counter = if let Some(counter_base) = lowerer.c1_counter_base {
        use crate::entry_counter::JitEntryCounter;
        use cratonvm_jit_aarch64::{Cond, SP};
        lowerer.masm.mov_imm64(TargetRegs::IP0, counter_base);
        if crate::entry_counter::entry_trip_enabled() {
            let done_lbl = lowerer.masm.new_label();
            let trip_lbl = lowerer.masm.new_label();
            lowerer.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                TargetRegs::IP0,
                JitEntryCounter::TRIPPED_OFFSET,
            );
            lowerer.masm.cbnz_w(TargetRegs::IP1, done_lbl);
            lowerer.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::IP0,
                JitEntryCounter::COUNT_OFFSET,
            );
            lowerer.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 1);
            lowerer.masm.str_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::IP0,
                JitEntryCounter::COUNT_OFFSET,
            );
            lowerer.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH0,
                TargetRegs::IP0,
                JitEntryCounter::TRIP_AT_OFFSET,
            );
            lowerer.masm.cmp_rr(TargetRegs::IP1, SCRATCH0, false);
            lowerer.masm.b_cond(Cond::HS, trip_lbl);

            // Back-edge-weighted Tier4 `i + b` trip (`count >= be_min_entries && count + back_edges >= be_trip_at`).
            lowerer.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH0,
                TargetRegs::IP0,
                JitEntryCounter::BACK_EDGE_OFFSET,
            );
            lowerer.masm.cbz(SCRATCH0, done_lbl);
            lowerer.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH1,
                TargetRegs::IP0,
                JitEntryCounter::BE_MIN_ENTRIES_OFFSET,
            );
            lowerer.masm.cmp_rr(TargetRegs::IP1, SCRATCH1, false);
            lowerer.masm.b_cond(Cond::LO, done_lbl);
            lowerer.masm.ldr_gp(
                GpMemWidth::W32U,
                SCRATCH1,
                TargetRegs::IP0,
                JitEntryCounter::BE_TRIP_AT_OFFSET,
            );
            lowerer.masm.cmp_imm_w_any(SCRATCH1, -1);
            lowerer.masm.b_cond(Cond::EQ, done_lbl);
            lowerer
                .masm
                .emit_raw(|e| e.add(TargetRegs::IP1, TargetRegs::IP1, SCRATCH0));
            lowerer.masm.cmp_rr(TargetRegs::IP1, SCRATCH1, false);
            lowerer.masm.b_cond(Cond::LO, done_lbl);

            // Cold one-shot `.trip`: preserve FP, LR, and incoming Java args X0..X7 (80 bytes, 16-aligned).
            lowerer.masm.bind(trip_lbl);
            lowerer.masm.sub_imm64(SP, SP, 80);
            lowerer.masm.stp_gp(TargetRegs::FP, TargetRegs::LR, SP, 0);
            lowerer.masm.stp_gp(Reg::X0, Reg::X1, SP, 16);
            lowerer.masm.stp_gp(Reg::X2, Reg::X3, SP, 32);
            lowerer.masm.stp_gp(Reg::X4, Reg::X5, SP, 48);
            lowerer.masm.stp_gp(Reg::X6, Reg::X7, SP, 64);
            lowerer.masm.mov_rr(Reg::X0, TargetRegs::IP0);
            lowerer.masm.mov_imm64(
                TargetRegs::IP0,
                crate::entry_counter::jit_entry_counter_tripped as *const () as usize as u64,
            );
            lowerer.masm.call_reg(TargetRegs::IP0);
            lowerer.masm.ldp_gp(Reg::X0, Reg::X1, SP, 16);
            lowerer.masm.ldp_gp(Reg::X2, Reg::X3, SP, 32);
            lowerer.masm.ldp_gp(Reg::X4, Reg::X5, SP, 48);
            lowerer.masm.ldp_gp(Reg::X6, Reg::X7, SP, 64);
            lowerer.masm.ldp_gp(TargetRegs::FP, TargetRegs::LR, SP, 0);
            lowerer.masm.add_imm64(SP, SP, 80);
            lowerer.masm.bind(done_lbl);
        } else {
            lowerer.masm.ldr_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::IP0,
                JitEntryCounter::COUNT_OFFSET,
            );
            lowerer.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 1);
            lowerer.masm.str_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::IP0,
                JitEntryCounter::COUNT_OFFSET,
            );
        }
        None
    } else if crate::code_cache_sweep_enabled()
        && crate::entry_counter::entry_counter_enabled_for_this_compile()
        && crate::jit_code_cache_should_instrument_ir_for_sweep()
    {
        let counter = Box::new(crate::entry_counter::JitEntryCounter::new());
        let addr = counter.count_addr() as u64;
        let disp = i32::from(crate::entry_counter::JitEntryCounter::COUNT_OFFSET);
        lowerer.masm.mov_imm64(TargetRegs::IP0, addr);
        lowerer
            .masm
            .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, disp);
        lowerer.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 1);
        lowerer
            .masm
            .str_gp(GpMemWidth::X64, TargetRegs::IP1, TargetRegs::IP0, disp);
        Some(counter)
    } else {
        None
    };
    if lowerer.alloc.uses_thread_reg && lowerer.helpers.get_current_thread != 0 {
        lowerer.masm.emit_raw(|e| e.movz(Reg::X8, 0, 0));
    }
    lowerer.masm.bind(lowerer.self_inner_label);
    if lowerer.alloc.has_self_call
        && !lowerer.is_synchronized_body
        && lowerer.graph.method_self_lock.is_none()
        && !lowerer.graph.osr_compile
        && lowerer.num_params + usize::from(lowerer.alloc.needs_context) <= 8
    {
        lowerer.try_emit_frameless_self_rec_base_case();
    }
    lowerer.emit_method_entry();

    // 2. Walk scheduled basic blocks in layout order.
    for b in 0..n_blocks {
        if lowerer.failed {
            if crate::x64::dbg_jitc_enabled() {
                eprintln!("[a64-lower-bail] {} failed before block {b}", graph.scope_method_key);
            }
            return None;
        }
        let lbl = lowerer.block_labels[b];
        lowerer.masm.bind(lbl);
        lowerer.layout_epoch_checked_in_block = false;
        lowerer.cur_site_node = None;
        lowerer.cur_site_loc = Some((b, lowerer.alloc.block_start[b] + 1));

        // Loop header cooperative safepoint poll (fast path `LDRB; CBZ` touches only `IP0`/`IP1`!).
        if lowerer.alloc.loop_headers.contains(&b) {
            lowerer.emit_loop_header_poll(b);
        }

        let nodes = lowerer.schedule.blocks[b].nodes.clone();
        for nid in nodes {
            let npos = lowerer
                .alloc
                .node_pos
                .get(nid as usize)
                .copied()
                .flatten()
                .unwrap_or(lowerer.alloc.block_start[b] + 1);
            lowerer.cur_site_node = Some(nid);
            lowerer.cur_site_loc = Some((b, npos));
            lowerer.lower_node(nid);
            lowerer.cur_site_node = None;
            if lowerer.failed {
                if crate::x64::dbg_jitc_enabled() {
                    eprintln!(
                        "[a64-lower-bail] {} failed at node n{nid}: {:?}",
                        graph.scope_method_key,
                        graph.nodes.get(nid as usize).map(|n| (&n.op, n.ty)),
                    );
                }
                return None;
            }
        }
        let next_b = if b + 1 < n_blocks { Some(b + 1) } else { None };
        lowerer.cur_site_node = lowerer.schedule.blocks[b].terminator;
        lowerer.cur_site_loc = Some((b, lowerer.alloc.block_end[b]));
        lowerer.lower_terminator(b, next_b);
        lowerer.cur_site_node = None;
        if lowerer.failed {
            if crate::x64::dbg_jitc_enabled() {
                eprintln!(
                    "[a64-lower-bail] {} failed at terminator of block {b}: {:?}",
                    graph.scope_method_key,
                    lowerer.schedule.blocks[b]
                        .terminator
                        .and_then(|tid| graph.nodes.get(tid as usize))
                        .map(|n| (&n.op, n.ty)),
                );
            }
            return None;
        }
    }

    // 3. Shared epilogue (restores `saved_fprs`, `saved_gprs`, `FP`/`LR`, `RET`).
    lowerer.masm.bind(lowerer.epilogue_label);
    lowerer.masm.emit_epilogue(
        &lowerer.alloc.saved_gprs,
        lowerer.gpr_save_off,
        &lowerer.alloc.saved_fprs,
        lowerer.fpr_save_off,
    );

    // 4. Emit OSR entry stubs (which may push cold deopt pads for hoisted-load rechecks!).
    lowerer.cur_site_node = None;
    lowerer.cur_site_loc = None;
    lowerer.emit_osr_entry_stubs();

    // 5. Emit all queued out-of-line cold deopt pads AFTER OSR stubs!
    lowerer.emit_cold_deopt_pads();

    if lowerer.failed {
        if crate::x64::dbg_jitc_enabled() {
            eprintln!("[a64-lower-bail] {} failed in tail stubs/pads", graph.scope_method_key);
        }
        return None;
    }

    // 6. Finalize machine code (branch relaxation + literal pool + post-emit verifier!).
    let pending_maps = std::mem::take(&mut lowerer.pending_oop_maps);
    let pending_exit_polls = std::mem::take(&mut lowerer.pending_exit_poll_markers);
    let mut emitted_deopts = std::mem::take(&mut lowerer.emitted_deopts);
    let emitted_osr = std::mem::take(&mut lowerer.emitted_osr_stubs);

    // Pre-build `OopMapEntry` list (with `native_pc_offset` filled after `finish`
    // resolves markers; note `finish`'s verifier checks positive `[FP - off]` bounds
    // against `frame_below_fp` right away!).
    let make_oop_map = |sp_id: u32, native_pc_offset: u32, frame_slot_offsets: Vec<i16>| OopMapEntry {
        native_pc_offset,
        bytecode_pc: sp_id,
        frame_slot_offsets,
        moving_young_coverage_complete: true,
        reg_oop_mask: None,
        live_frame_hi: 0,
        local_oop_mask: None,
        num_locals: 0,
        inline_local_scopes: Vec::new(),
        non_oop_stack_slots: Vec::new(),
        stack_marks_exact: false,
        shadow_pushed: 0,
        spill_written: None,
    };
    let pre_oop_maps: Vec<OopMapEntry> = pending_maps
        .iter()
        .map(|pm| make_oop_map(pm.sp_id, 0, pm.frame_slot_offsets.clone()))
        .collect();

    let Some(assembled) = lowerer.masm.finish(lowerer.frame_below_fp, &pre_oop_maps) else {
        if crate::x64::dbg_jitc_enabled() {
            eprintln!("[a64-lower-bail] {} masm.finish failed", graph.scope_method_key);
        }
        return None;
    };

    // Resolve exact `native_pc_offset`s for oop maps, inline-frame rows, return sites,
    // deopt points, and OSR entry stubs!
    let mut oop_maps = Vec::with_capacity(pending_maps.len());
    let mut sp_id_bcis = Vec::with_capacity(pending_maps.len());
    let mut return_site_rows = Vec::new();
    let mut inline_frame_rows = Vec::new();
    let mut inline_frame_sp_id_rows = Vec::new();

    for pm in &pending_maps {
        let native_off = assembled.marker_offset(pm.marker)?;
        oop_maps.push(make_oop_map(
            pm.sp_id,
            native_off,
            pm.frame_slot_offsets.clone(),
        ));
        if pm.bci >= 0 {
            sp_id_bcis.push((pm.sp_id, pm.bci as u32));
        }
        if pm.is_call_return {
            if pm.bci >= 0 {
                return_site_rows.push((native_off, pm.bci as u32));
            }
            if pm.bci >= 0 && !inline_frame_sites.is_empty() && crate::x64::inline_frame_map_enabled() {
                let pc_usize = pm.bci as usize;
                let chain: Vec<crate::x64::InlineFrameLevel> = inline_frame_sites
                    .chain_at(pc_usize)
                    .into_iter()
                    .map(|l| crate::x64::InlineFrameLevel {
                        label: l.method_key.into(),
                        bci: l.bci,
                        class_id: l.class_id,
                        hidden: None,
                    })
                    .collect();
                if !chain.is_empty() {
                    inline_frame_rows.push(crate::x64::InlineFrameRow {
                        native_offset: native_off,
                        safepoint_bci: pm.sp_id,
                        chain: chain.clone(),
                    });
                }
                inline_frame_sp_id_rows.push((pm.sp_id, chain));
            }
        }
    }

    let mut deopt_boxes = Vec::with_capacity(emitted_deopts.len());
    let mut deopt_points = Vec::with_capacity(emitted_deopts.len());
    for ed in &mut emitted_deopts {
        let native_off = assembled.marker_offset(ed.marker)?;
        ed.point_box.native_offset = native_off;
    }
    for ed in emitted_deopts {
        deopt_points.push((*ed.point_box).clone());
        deopt_boxes.push(ed.point_box);
    }
    deopt_points.sort_unstable_by_key(|p| p.native_offset);

    let mut exit_poll_sites = Vec::with_capacity(pending_exit_polls.len());
    for marker in pending_exit_polls {
        exit_poll_sites.push(assembled.marker_offset(marker)?);
    }
    exit_poll_sites.sort_unstable();
    exit_poll_sites.dedup();

    let mut ir_osr_entries = Vec::with_capacity(emitted_osr.len());
    let mut ir_osr_entry_kinds = Vec::with_capacity(emitted_osr.len());
    let mut ir_osr_opaque_entry_bcis = Vec::new();
    for os in emitted_osr {
        let stub_off = assembled.marker_offset(os.marker)?;
        ir_osr_entries.push((os.bci, stub_off, os.needed_locals));
        ir_osr_entry_kinds.push((os.bci, os.kinds));
        if os.is_opaque {
            ir_osr_opaque_entry_bcis.push(os.bci);
        }
    }
    ir_osr_opaque_entry_bcis.sort_unstable();
    ir_osr_opaque_entry_bcis.dedup();

    // Run `DeoptVerifier` before publishing `CompiledMethod` (identical soundness
    // check to `ir_lower`).
    let mut verifier = DeoptVerifier::new()
        .with_method(MethodFrameLimits::new(
            String::new(),
            u32::MAX,
            u16::MAX,
            u16::MAX,
        ))
        .with_removed_nodes(
            graph
                .nodes
                .iter()
                .enumerate()
                .filter(|(_, n)| matches!(n.op, Op::Dead))
                .map(|(id, _)| id as u32),
        );
    if let Some(sr) = sr_map {
        verifier = verifier.with_materializable_nodes(sr.objects.keys().copied());
    }
    if !graph.scope_method_key.is_empty() && graph.safepoints.iter().any(|s| s.is_splice_state()) {
        verifier = verifier.with_method(MethodFrameLimits::new(
            graph.scope_method_key.clone(),
            u32::MAX,
            u16::MAX,
            u16::MAX,
        ));
        let mut registered: HashSet<&str> = HashSet::new();
        for chain in graph
            .safepoints
            .iter()
            .filter_map(|s| s.splice_scope.as_deref())
        {
            for scope in &chain.scopes {
                if scope.method_key.is_empty() || !registered.insert(scope.method_key.as_str()) {
                    continue;
                }
                let code_len = if scope.code_len == 0 {
                    u32::MAX
                } else {
                    scope.code_len
                };
                let max_locals = u16::try_from(scope.max_locals)
                    .ok()
                    .filter(|&m| m != 0)
                    .unwrap_or(u16::MAX);
                verifier = verifier.with_method(MethodFrameLimits::new(
                    scope.method_key.clone(),
                    code_len,
                    max_locals,
                    u16::MAX,
                ));
            }
        }
    }
    for entry in &oop_maps {
        if entry.native_pc_offset != 0 {
            verifier = verifier.with_oop_map(
                entry.native_pc_offset,
                OopCoverage {
                    frame_slot_offsets: entry.frame_slot_offsets.clone(),
                    registers: Vec::new(),
                    moving_young_coverage_complete: entry.moving_young_coverage_complete,
                },
            );
        }
    }
    for point in &deopt_boxes {
        if let Err(bailout) = verifier.verify(std::slice::from_ref(&**point)) {
            if crate::x64::dbg_jitc_enabled() {
                eprintln!(
                    "[a64-lower-bail] {} DeoptVerifier point failed: {bailout:?}",
                    graph.scope_method_key
                );
            }
            record_bailout(&bailout);
            return None;
        }
    }
    if let Err(bailout) = verifier.verify(&deopt_points) {
        if crate::x64::dbg_jitc_enabled() {
            eprintln!(
                "[a64-lower-bail] {} DeoptVerifier all failed: {bailout:?}",
                graph.scope_method_key
            );
        }
        record_bailout(&bailout);
        return None;
    }

    // Validate `method_self_lock` closed-exits & deopt-handover invariants
    // (identical soundness check to `ir_lower::Lowerer::self_lock_refusal`).
    let self_locks_monitor = graph.method_self_lock.is_some();
    if self_locks_monitor {
        if let Some((cause, why)) = a64_self_lock_refusal(
            graph,
            schedule,
            lowerer.alloc.self_lock_obj_off,
            lowerer.protected_ranges,
            &lowerer.alloc.guard_bcis,
            &lowerer.alloc.safepoint_bcis,
            &deopt_boxes,
            &deopt_points,
        ) {
            crate::ir::note_sync_splice_census(cause.census_row());
            if crate::x64::dbg_jitc_enabled() {
                eprintln!(
                    "[a64-lower-bail] {} self_lock_refusal ({}): {why}",
                    graph.scope_method_key,
                    cause.name()
                );
            }
            record_bailout(&Bailout::with_context(
                BailoutReason::UnsupportedShape("a64_ir_lower: self-locking exit is not closed"),
                why,
            ));
            return None;
        }
        crate::ir::note_sync_splice_census(crate::ir::SYNC_CENSUS_IR_SELF_LOCK_CLOSED);
    }
    let self_lock_hold = self_locks_monitor.then(|| {
        if self_lock_mirror_slot_of(graph).is_some() {
            crate::SelfLockHold::Static {
                mirror_word_rbp_off: None,
            }
        } else {
            crate::SelfLockHold::Instance {
                obj_rbp_off: (lowerer.alloc.self_lock_obj_off > 0)
                    .then_some(-lowerer.alloc.self_lock_obj_off),
            }
        }
    });

    // Compute exact OSR exit facts (`DeoptReason::OsrExit` mode-exit polls do NOT
    // disqualify `ir_osr_sentinel_free` or `guard_exit_fact`, matching `ir_lower`!).
    let non_mode_boxes: Vec<Box<crate::deopt::DeoptimizationPoint>> = deopt_boxes
        .iter()
        .filter(|p| p.reason != crate::deopt::DeoptReason::OsrExit)
        .cloned()
        .collect();
    let classified_guards = non_mode_boxes
        .iter()
        .filter(|p| {
            !p.semantics.rethrow_exception
                && matches!(
                    p.reason,
                    crate::deopt::DeoptReason::NullCheck
                        | crate::deopt::DeoptReason::BoundsCheck
                        | crate::deopt::DeoptReason::DivByZero
                        | crate::deopt::DeoptReason::ClassCheck
                )
        })
        .count();
    let mut call_exc_bcis = std::mem::take(&mut lowerer.call_exc_bcis);
    call_exc_bcis.sort_unstable();
    call_exc_bcis.dedup();

    let osr_sentinel_free = non_mode_boxes.is_empty() && call_exc_bcis.is_empty();
    let guard_free = non_mode_boxes.iter().all(|p| p.semantics.rethrow_exception);
    let osr_exception_exit_bcis: Option<Box<[u32]>> =
        if guard_free && !lowerer.propagating_exit_holds_monitor {
            call_exc_bcis
                .iter()
                .map(|&b| u32::try_from(b).ok())
                .collect::<Option<Vec<u32>>>()
                .map(|v| v.into_boxed_slice())
        } else {
            None
        };
    let all_osr_opaque =
        !ir_osr_entries.is_empty() && ir_osr_opaque_entry_bcis.len() == ir_osr_entries.len();
    let osr_guard_exit_bcis = crate::osr_exit::guard_exit_fact(
        &non_mode_boxes,
        classified_guards,
        &call_exc_bcis,
        lowerer.propagating_exit_holds_monitor,
    )
    .or_else(|| {
        if all_osr_opaque {
            crate::osr_exit::guard_exit_fact_opaque(
                &non_mode_boxes,
                &call_exc_bcis,
                lowerer.propagating_exit_holds_monitor,
            )
        } else {
            None
        }
    });

    // Install assembled bytes (+ context-mismatch & not-entrant tail room) into executable RX buffer!
    let mut exec_buf = ExecutableBuffer::new((assembled.bytes.len() + 256).max(256))?;
    exec_buf.emit(&assembled.bytes);
    let thunk_off = if lowerer.alloc.needs_context {
        crate::not_entrant::emit_context_restaging_thunk_aarch64(
            &mut exec_buf,
            num_params,
            crate::not_entrant::CompileVmPtrScope::current(),
        )
    } else {
        crate::not_entrant::emit_context_dropping_thunk_aarch64(&mut exec_buf, num_params)
    };
    if exec_buf.overflowed() {
        return None;
    }
    let mut cm = CompiledMethod::try_new(exec_buf)?;
    if let Some(off) = thunk_off {
        // SAFETY: `off` lies inside `cm._buffer` (`!exec_buf.overflowed()`).
        cm.context_thunk = Some(unsafe { cm._buffer.as_ptr().add(off) });
    }
    cm.entry_java_args = u16::try_from(num_params).unwrap_or(u16::MAX);
    cm._jit_entry_counter = c1_entry_counter.or(sweep_entry_counter);
    cm.compile_id = compile_id_reservation.hand_off();
    cm.used_ir_backend = true;
    cm.is_a64_c1_body = c1_mode && !graph.osr_compile;
    cm.a64_c1_unbound_statics = lowerer.unbound_static_calls;
    cm.needs_context = lowerer.alloc.needs_context;
    cm.deopt_points = deopt_points;
    cm._deopt_point_boxes = deopt_boxes;
    cm.ir_osr_entries = ir_osr_entries;
    cm.ir_osr_entry_kinds = ir_osr_entry_kinds;
    cm.ir_osr_opaque_entry_bcis = ir_osr_opaque_entry_bcis.into_boxed_slice();
    cm.ir_osr_sentinel_free = osr_sentinel_free;
    cm.ir_osr_exception_exit_bcis = osr_exception_exit_bcis;
    cm.ir_osr_guard_exit_bcis = osr_guard_exit_bcis;
    cm.exit_poll_flag = if exit_poll_sites.is_empty() {
        0
    } else {
        helpers.safepoint_flag_addr
    };
    cm.exit_poll_sites = exit_poll_sites;
    cm.self_locks_monitor = self_locks_monitor;
    cm.self_lock_hold = self_lock_hold;

    // Publish exact AArch64 callee-saved GPR save slots (`X19`–`X28`) so
    // `conservative_roots::callee_saved_image_register` / `caller_register_claim`
    // exclude dead caller-owned register images and 16-byte alignment padding!
    cm.ir_saved_gpr_slots = if lowerer.alloc.saved_gprs.is_empty() {
        None
    } else {
        Some(
            lowerer
                .alloc
                .saved_gprs
                .iter()
                .enumerate()
                .map(|(i, r)| (r.enc() as u8, -(lowerer.gpr_save_off + (i as i32) * 8)))
                .collect(),
        )
    };

    let frame_holds_no_refs =
        lowerer.alloc.body_has_no_refs && oop_maps.iter().all(|m| m.frame_slot_offsets.is_empty());
    cm.frame_holds_no_references = frame_holds_no_refs;
    cm.sp_id_slot_off = if lowerer.alloc.has_safepoints {
        lowerer.alloc.sp_id_slot_off
    } else {
        0
    };
    cm.oop_maps = oop_maps;
    if !lowerer.alloc.ref_zero_slots.is_empty() && !cm.oop_maps.is_empty() {
        let mut covered: Vec<i16> = lowerer
            .alloc
            .ref_zero_slots
            .iter()
            .filter_map(|&o| i16::try_from(o).ok())
            .collect();
        covered.sort_unstable();
        covered.dedup();
        let mut records: Vec<crate::SafepointFrameLiveness> = cm
            .oop_maps
            .iter()
            .map(|m| crate::SafepointFrameLiveness {
                sp_id: m.bytecode_pc,
                live: m.frame_slot_offsets.clone(),
                complete: m.moving_young_coverage_complete,
            })
            .collect();
        records.sort_unstable_by_key(|r| r.sp_id);
        cm.frame_liveness = crate::FrameLivenessTable { covered, records };
    }
    cm.fully_oop_covered = cm.oop_maps.iter().all(|m| m.moving_young_coverage_complete);
    cm.fully_shadow_covered =
        !cm.oop_maps.is_empty() && cm.oop_maps.iter().all(|m| m.moving_young_coverage_complete);
    cm.osr_frame_size = lowerer.frame_below_fp;
    cm.ir_prim_colour_claim = lowerer.alloc.prim_claim_slots.into_boxed_slice();

    sp_id_bcis.sort_unstable_by_key(|&(id, _)| id);
    sp_id_bcis.dedup_by_key(|(id, _)| *id);
    cm.safepoint_bci_table = sp_id_bcis;

    return_site_rows.sort_unstable_by_key(|&(off, _)| off);
    return_site_rows.dedup_by_key(|(off, _)| *off);
    cm.return_site_bci_table = return_site_rows;

    cm.inline_frame_map =
        crate::x64::InlineFrameMap::from_rows(inline_frame_rows, cm.code_len());
    if !inline_frame_sp_id_rows.is_empty() {
        cm.inline_frame_map
            .set_safepoint_id_rows(inline_frame_sp_id_rows);
    }

    let mut static_classes = lowerer.static_init_classes;
    static_classes.sort_unstable();
    static_classes.dedup();
    cm.static_init_classes = static_classes;
    cm._jit_typecheck_seen_cells = lowerer.typecheck_seen_cells;

    // Note on `FrameLayout` positive `[FP - off]` half-open bounds (`[lo, hi)`):
    // - Spill & safepoint slots occupy `[FP - 8]` down to `[FP - spill_cap_off]`,
    //   i.e. `off` in `8 .. spill_cap_off + 8`!
    // - Saved `D8..D15` and `X19..X28` occupy `[FP - (spill_cap_off + 8)]` down to
    //   `[FP - frame_below_fp]`, i.e. `off` in `spill_cap_off + 8 .. frame_below_fp + 8`!
    let has_spills = lowerer.spill_cap_off >= 8;
    let has_saves = lowerer.frame_below_fp > lowerer.spill_cap_off;
    let has_fpr_saves = !lowerer.alloc.saved_fprs.is_empty();
    let fpr_bytes = (lowerer.alloc.saved_fprs.len() as i32) * 8;
    cm.frame_layout = crate::FrameLayout {
        java_locals_hi: 0,
        ref_hoist_lo: 0,
        ref_hoist_hi: 0,
        ref_hoist_mapped: false,
        arith_lo: 0,
        arith_hi: 0,
        scalar_lo: 0,
        scalar_hi: 0,
        locals_hi: 8,
        spill_lo: if has_spills { 8 } else { 0 },
        spill_hi: if has_spills {
            lowerer.spill_cap_off + 8
        } else {
            0
        },
        callee_saved_lo: if has_saves {
            lowerer.spill_cap_off + 8
        } else {
            0
        },
        callee_saved_hi: if has_saves {
            lowerer.frame_below_fp + 8
        } else {
            0
        },
        callee_saved_shallow: true,
        xmm_saved_lo: if has_fpr_saves {
            lowerer.spill_cap_off + 8
        } else {
            0
        },
        xmm_saved_hi: if has_fpr_saves {
            lowerer.spill_cap_off + fpr_bytes + 8
        } else {
            0
        },
        reg_spill_lo: 0,
        reg_spill_hi: 0,
        outgoing_lo: 0,
        deopt_gpr_lo: 0,
        deopt_gpr_hi: 0,
        deopt_xmm_lo: 0,
        deopt_xmm_hi: 0,
        frame_size: lowerer.frame_below_fp,
    };

    if !cm._deopt_point_boxes.is_empty()
        && cm
            ._deopt_point_boxes
            .iter()
            .all(|p| crate::deopt::frame_state_is_resumable(&p.frame_state))
    {
        cm.can_deopt_resume = true;
    }

    Some(cm)
}

pub(super) fn collect_live_guard_bcis(graph: &Graph) -> HashSet<usize> {
    graph
        .nodes
        .iter()
        .filter_map(|n| match n.op {
            Op::Guard { bci } => Some(bci),
            _ => None,
        })
        .collect()
}

pub(super) fn div_rem_anchored_or_non_trapping(
    graph: &Graph,
    node: &crate::ir::Node,
    guard_bcis: &HashSet<usize>,
) -> bool {
    matches!(node.ty, IrType::Float | IrType::Double)
        || node.inputs.get(2).is_some_and(|&g| g != NO_NODE)
        || crate::ir_lower::int_division_cannot_trap(graph, node)
        || node.bytecode_pc.is_some_and(|bci| guard_bcis.contains(&bci))
}

/// Find single-use `Cmp`/`LCmp`/`FCmp` nodes consumed solely by an `If` or `Guard`
/// in the SAME basic block (or `LCmp`/`FCmp` -> `Cmp(_, _, 0)` -> `If`/`Guard`),
/// and not referenced by any `SafepointSnapshot`!
#[cfg(test)]
fn find_fused_cmps(graph: &Graph, schedule: &Schedule) -> HashSet<NodeId> {
    find_fused_cmps_with_sr(graph, schedule, None)
}

fn find_fused_cmps_with_sr(
    graph: &Graph,
    schedule: &Schedule,
    sr_map: Option<&ScalarReplacementMap>,
) -> HashSet<NodeId> {
    let n = graph.nodes.len();
    let mut use_count = vec![0u32; n];
    let mut single_user: Vec<Option<NodeId>> = vec![None; n];
    for (uid, node) in graph.nodes.iter().enumerate() {
        if matches!(node.op, Op::Dead) {
            continue;
        }
        for &inp in &node.inputs {
            let idx = inp as usize;
            if idx < n {
                use_count[idx] = use_count[idx].saturating_add(1);
                single_user[idx] = Some(uid as NodeId);
            }
        }
    }
    let mut in_snap = vec![false; n];
    let mut snap_nodes = Vec::new();
    for sp in &graph.safepoints {
        snap_nodes.clear();
        regalloc::collect_snapshot_nodes(sp, sr_map, &mut snap_nodes);
        for &id in &snap_nodes {
            if (id as usize) < n {
                in_snap[id as usize] = true;
            }
        }
        for id in sp.sb_virtual_nodes() {
            if (id as usize) < n {
                in_snap[id as usize] = true;
            }
        }
    }
    if let Some(sr) = sr_map {
        for vo in sr.objects.values() {
            for &fid in vo.field_values.iter().flatten() {
                if (fid as usize) < n {
                    in_snap[fid as usize] = true;
                }
            }
            if let Some(cid) = vo.non_null_cond {
                if (cid as usize) < n {
                    in_snap[cid as usize] = true;
                }
            }
            if let Some(ref phis) = vo.loop_phis {
                for &(_, pid) in phis {
                    if (pid as usize) < n {
                        in_snap[pid as usize] = true;
                    }
                }
            }
        }
    }

    let mut out = HashSet::new();
    for (idx, node) in graph.nodes.iter().enumerate() {
        if !matches!(node.op, Op::Cmp(_)) || use_count[idx] != 1 || in_snap[idx] {
            continue;
        }
        let Some(user_id) = single_user[idx] else {
            continue;
        };
        let Some(&b_cmp) = schedule.node_to_block.get(idx) else {
            continue;
        };
        let Some(&b_usr) = schedule.node_to_block.get(user_id as usize) else {
            continue;
        };
        if b_cmp != b_usr || b_cmp >= schedule.blocks.len() {
            continue;
        }
        let usr = &graph.nodes[user_id as usize];
        if matches!(usr.op, Op::If | Op::Guard { .. }) && usr.inputs.get(1) == Some(&(idx as NodeId))
        {
            out.insert(idx as NodeId);
            // Also check if `Cmp`'s LHS is a single-use `LCmp`/`FCmp` against `Const(0)` in the same block!
            if let (Some(&lhs), Some(&rhs)) = (node.inputs.first(), node.inputs.get(1)) {
                if matches!(graph.nodes.get(rhs as usize).map(|n| &n.op), Some(Op::Const(0))) {
                    let lidx = lhs as usize;
                    if lidx < n
                        && use_count[lidx] == 1
                        && !in_snap[lidx]
                        && schedule.node_to_block.get(lidx) == Some(&b_cmp)
                        && matches!(graph.nodes[lidx].op, Op::LCmp | Op::FCmp { .. })
                    {
                        out.insert(lhs);
                    }
                }
            }
        }
    }
    out
}

/// Identify single-use argument `Op::Call` nodes whose heap allocation can be fused or
/// elided into their sole consumer in the SAME basic block (appearing in no
/// `SafepointSnapshot` outside that consumer's own unique snapshot):
/// 1. `elided_hashmap_box_nodes`: `Integer.valueOf(int)` feeding `HashMap.get` or `HashMap.put`.
/// 2. `elided_parse_long_nodes`: `String.substring(int, int)` or `Matcher.group` feeding `Long.parseLong`.
fn refuse_unarmed_splice_handler_exits_a64(graph: &Graph, schedule: &Schedule) -> bool {
    if graph.splice_handler_covered.is_empty() {
        return false;
    }
    for (id, n) in graph.nodes.iter().enumerate() {
        let Some(pc) = n.bytecode_pc else {
            continue;
        };
        if !graph
            .splice_handler_covered
            .iter()
            .any(|&(start, end)| start <= pc && pc < end)
        {
            continue;
        }
        if schedule
            .node_to_block
            .get(id)
            .is_none_or(|&b| b == usize::MAX)
        {
            continue;
        }
        let nid = id as NodeId;
        let ok = match &n.op {
            Op::Guard { .. } | Op::Dead | Op::InstanceOf { .. } => true,
            Op::Unbox {
                op: crate::ir::UnboxOp::IntValue | crate::ir::UnboxOp::LongValue,
                ..
            } if crate::ir::ir_splice_handler_lower_proven_enabled() => true,
            Op::Load(_)
            | Op::Store(_)
            | Op::LoadStatic { .. }
            | Op::New { .. }
            | Op::NewArray { .. }
            | Op::ArrayLoad(_)
            | Op::ArrayLength
            | Op::ArrayStore(_)
            | Op::ByteArrayCopy
            | Op::Throw
                if crate::ir::splice_handler_exit_proven(graph, nid) =>
            {
                true
            }
            op => !crate::ir::may_raise(op),
        };
        if !ok {
            crate::ir_lower::note_sync_window_refused_pc(pc);
            record_bailout(&Bailout::with_context(
                BailoutReason::UnsupportedShape(
                    "a64_ir_lower: an exit inside a spliced callee's try range is not an armed call-site edge",
                ),
                format!("combined pc {pc}, node {nid}"),
            ));
            return true;
        }
    }
    false
}

#[cfg(test)]
fn find_elided_prefix_arg_nodes(
    graph: &Graph,
    schedule: &Schedule,
    spliced_ranges: &[(usize, usize, usize)],
    protected_ranges: &[(u32, u32)],
    helpers: &JitRuntimeHelpers,
    direct_helpers: &DirectHelperTable,
) -> (HashSet<NodeId>, HashSet<NodeId>) {
    find_elided_prefix_arg_nodes_with_sr(
        graph,
        schedule,
        spliced_ranges,
        protected_ranges,
        helpers,
        direct_helpers,
        None,
    )
}

fn find_elided_prefix_arg_nodes_with_sr(
    graph: &Graph,
    schedule: &Schedule,
    spliced_ranges: &[(usize, usize, usize)],
    protected_ranges: &[(u32, u32)],
    helpers: &JitRuntimeHelpers,
    direct_helpers: &DirectHelperTable,
    sr_map: Option<&ScalarReplacementMap>,
) -> (HashSet<NodeId>, HashSet<NodeId>) {
    let mut hm_boxes = HashSet::new();
    let mut pl_slices = HashSet::new();
    if cratonvm_types::narrow_oop::narrow_oops_enabled() {
        return (hm_boxes, pl_slices);
    }

    let hm_get_ok = crate::ir::ir_hashmap_get_inline_enabled()
        && crate::ir_collection_layouts_current()
            .and_then(|l| l.hash_map)
            .is_some();
    let has_int_cache = crate::ir_lower::ir_integer_cache_slots(direct_helpers).is_some()
        || crate::ir_hashmap_put_layout_current().is_some_and(|p| {
            p.jdk_int_cache_class_id != 0
                && direct_helpers
                    .resolve_static_base(
                        p.jdk_int_cache_class_id,
                        p.jdk_int_cache_field_index as usize,
                    )
                    .is_some()
        });
    let hm_put_ok = hm_get_ok
        && crate::ir_hashmap_put_layout_current().is_some_and(|p| {
            p.node_total_size >= 24 && p.node_total_size % 8 == 0 && p.node_total_size <= 64
        })
        && crate::ir_g1_edge_filter::g1_edge_filter_geom(direct_helpers).is_some()
        && helpers.g1_post_write_barrier != 0
        && helpers.ref_store_pre_gate != 0
        && !cratonvm_types::jit_tlab_registration_required()
        && helpers.get_current_thread != 0
        && helpers.tlab_cursor_offset_in_thread != helpers.tlab_end_offset_in_thread
        && has_int_cache
        && crate::ir_collection_layouts_current()
            .and_then(|l| l.hash_map)
            .is_some_and(|hm| {
                hm.integer_class_id != 0
                    && hm.integer_value_compact_offset >= 8
                    && direct_helpers.class_is_initialized(hm.node_class_id)
                    && crate::ir_lower::spliced_new_post_init_is_noop(hm.node_class_id, 4)
                    && direct_helpers.class_is_initialized(hm.integer_class_id)
                    && crate::ir_lower::spliced_new_post_init_is_noop(hm.integer_class_id, 1)
                    && cratonvm_types::compact_tlab_total_size(hm.integer_class_id, 1)
                        .is_some_and(|t| t >= 16 && t % 8 == 0 && t <= 64)
            });
    let str_ok = crate::ir_lower::CompileStringLayoutScope::current()
        .is_some_and(|l| l.has_coder && !l.value_compact_is_narrow && l.string_class_id != 0);
    let mat_ok = str_ok && crate::ir_matcher_layout_current().is_some();

    if !hm_get_ok && !str_ok {
        return (hm_boxes, pl_slices);
    }

    let n = graph.nodes.len();
    let mut users_of: Vec<Vec<NodeId>> = vec![Vec::new(); n];
    for (uid, node) in graph.nodes.iter().enumerate() {
        if matches!(node.op, Op::Dead) {
            continue;
        }
        for &inp in &node.inputs {
            let idx = inp as usize;
            if idx < n && !users_of[idx].contains(&(uid as NodeId)) {
                users_of[idx].push(uid as NodeId);
            }
        }
    }

    // Collect every `SafepointSnapshot` reachable via `find_snapshot_for_bci` or
    // loop-header OSR/poll-exit lookup from any potentially deopting node!
    let guard_bcis: HashSet<usize> = graph
        .nodes
        .iter()
        .filter_map(|n| match n.op {
            Op::Guard { bci } => Some(bci),
            _ => None,
        })
        .collect();
    let safepoint_bcis: HashSet<usize> = graph.safepoints.iter().map(|s| s.bci).collect();
    let mut deopt_bcis: Vec<usize> = Vec::new();
    let mut deopt_explicit_snaps: Vec<u32> = Vec::new();
    let mut header_bcis: Vec<usize> = Vec::new();
    let mut protected_bcis: Vec<usize> = Vec::new();
    let _ = safepoint_bcis;
    for (idx, node) in graph.nodes.iter().enumerate() {
        if matches!(node.op, Op::Dead) {
            continue;
        }
        let mut push_deopt_site = |bci: usize| {
            deopt_bcis.push(bci);
            if let Some(si) = node.frame_snapshot {
                deopt_explicit_snaps.push(si);
            }
        };
        if !protected_ranges.is_empty() && regalloc::op_may_raise_pending_exception(&node.op) {
            let root_bci = regalloc::root_bci_of_raw(node.bytecode_pc.unwrap_or(0), spliced_ranges);
            if regalloc::bci_in_protected_ranges(root_bci, protected_ranges) {
                protected_bcis.push(root_bci);
            }
        }
        if crate::ir_lower::node_cannot_deopt(graph, node) {
            continue;
        }
        match node.op {
            Op::Guard { bci } => push_deopt_site(bci),
            Op::Unbox { op: uop, .. }
                if !matches!(
                    uop,
                    crate::ir::UnboxOp::SessionPrecheck
                        | crate::ir::UnboxOp::ArenaCacheEntry
                        | crate::ir::UnboxOp::ArenaCacheBase
                ) =>
            {
                push_deopt_site(node.bytecode_pc.unwrap_or(0));
            }
            Op::Load(_) => {
                if helpers.getfield == 0 {
                    push_deopt_site(node.bytecode_pc.unwrap_or(0));
                }
            }
            Op::Div | Op::Rem => {
                if !div_rem_anchored_or_non_trapping(graph, node, &guard_bcis) {
                    push_deopt_site(node.bytecode_pc.unwrap_or(0));
                }
            }
            Op::CheckCast { .. }
            | Op::NewArray { .. }
            | Op::ArrayLength
            | Op::Store(_)
            | Op::ArrayLoad(_)
            | Op::ArrayStore(_) => {
                push_deopt_site(node.bytecode_pc.unwrap_or(0));
            }
            Op::Call { info_ptr } if info_ptr != 0 => {
                // SAFETY: `info_ptr` points to a `JitInvokeInfo` kept alive by the compile.
                let is_recv_self_call = unsafe {
                    let info = &*(info_ptr as *const crate::JitInvokeInfo);
                    info.invoke_kind == 4 && crate::self_call_info_has_receiver(info)
                };
                if is_recv_self_call
                    || crate::ir_optimize::seq_charat_traps_on_miss(graph, idx as NodeId)
                {
                    push_deopt_site(node.bytecode_pc.unwrap_or(0));
                }
            }
            Op::Region | Op::Merge => {
                if let Some(pc) = node.bytecode_pc {
                    push_deopt_site(pc);
                    header_bcis.push(pc);
                }
            }
            _ => {}
        }
    }
    deopt_bcis.sort_unstable();
    deopt_bcis.dedup();
    deopt_explicit_snaps.sort_unstable();
    deopt_explicit_snaps.dedup();
    header_bcis.sort_unstable();
    header_bcis.dedup();
    protected_bcis.sort_unstable();
    protected_bcis.dedup();
    let mut deopt_snap_nodes: HashSet<NodeId> = HashSet::new();
    let mut snap_tmp: Vec<NodeId> = Vec::new();
    let mut record_snap = |sp: &crate::ir::SafepointSnapshot, set: &mut HashSet<NodeId>| {
        snap_tmp.clear();
        regalloc::collect_snapshot_nodes(sp, sr_map, &mut snap_tmp);
        for &id in &snap_tmp {
            if id != NO_NODE {
                set.insert(id);
            }
        }
    };
    for bci in deopt_bcis {
        if let Some(sp) = regalloc::find_snapshot_for_bci(graph, bci, spliced_ranges) {
            record_snap(sp, &mut deopt_snap_nodes);
        }
        if let Some(sp) = regalloc::find_flat_outer_snapshot_for_bci(graph, None, bci, spliced_ranges) {
            record_snap(sp, &mut deopt_snap_nodes);
        }
    }
    for si in deopt_explicit_snaps {
        if let Some(sp) = graph.safepoints.get(si as usize) {
            record_snap(sp, &mut deopt_snap_nodes);
        }
    }
    for hbci in header_bcis {
        if let Some(sp) = graph
            .safepoints
            .iter()
            .find(|s| s.bci == hbci && !s.is_splice_state())
        {
            record_snap(sp, &mut deopt_snap_nodes);
        }
    }
    for pbci in protected_bcis {
        if let Some(sp) = graph
            .safepoints
            .iter()
            .find(|s| s.bci == pbci && !s.is_splice_state())
        {
            for &id in sp.locals.iter().chain(sp.monitors.iter()) {
                if id != NO_NODE {
                    deopt_snap_nodes.insert(id);
                }
            }
        }
    }

    let is_pure_intervening = |op: &Op| -> bool {
        matches!(
            op,
            Op::Dead
                | Op::Phi
                | Op::Const(_)
                | Op::ConstF(_)
                | Op::Param(_)
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Neg
                | Op::And
                | Op::Or
                | Op::Xor
                | Op::Shl
                | Op::Shr
                | Op::UShr
                | Op::I2L
                | Op::L2I
                | Op::I2B
                | Op::I2C
                | Op::I2S
                | Op::I2F
                | Op::I2D
                | Op::L2F
                | Op::L2D
                | Op::F2I
                | Op::F2L
                | Op::F2D
                | Op::D2I
                | Op::D2L
                | Op::D2F
                | Op::Cmp(_)
                | Op::LCmp
                | Op::FCmp { .. }
                | Op::KeepAlive
        )
    };

    let can_elide_for_consumer = |aid: NodeId,
                                  cid: usize,
                                  peer_elided: Option<NodeId>,
                                  b_cons: usize|
     -> bool {
        if deopt_snap_nodes.contains(&aid) {
            return false;
        }
        if b_cons >= schedule.blocks.len()
            || schedule.node_to_block.get(aid as usize) != Some(&b_cons)
        {
            return false;
        }
        let ulist = &users_of[aid as usize];
        let mut saw_consumer = false;
        for &u in ulist {
            if u == cid as NodeId {
                saw_consumer = true;
            } else if let Some(pid) = peer_elided {
                // Allow `aid` (`k_box`) to feed `pid` (`v_box`) exclusively on `pid`'s
                // memory chain slot (`inputs[1]`) when `pid` is also elided into `cid`!
                let Some(pnode) = graph.nodes.get(pid as usize) else {
                    return false;
                };
                if u != pid
                    || pnode.inputs.get(1) != Some(&aid)
                    || pnode
                        .inputs
                        .iter()
                        .enumerate()
                        .any(|(si, &x)| si != 1 && x == aid)
                {
                    return false;
                }
            } else {
                return false;
            }
        }
        if !saw_consumer {
            return false;
        }
        let blk_nodes = &schedule.blocks[b_cons].nodes;
        let Some(pos_a) = blk_nodes.iter().position(|&id| id == aid) else {
            return false;
        };
        let Some(pos_c) = blk_nodes.iter().position(|&id| id == cid as NodeId) else {
            return false;
        };
        if pos_a >= pos_c {
            return false;
        }
        for &mid in &blk_nodes[pos_a + 1..pos_c] {
            if Some(mid) == peer_elided {
                continue;
            }
            let Some(mnode) = graph.nodes.get(mid as usize) else {
                return false;
            };
            if !is_pure_intervening(&mnode.op) {
                return false;
            }
        }
        true
    };

    let is_int_box_call = |aid: NodeId| -> bool {
        let Some(anode) = graph.nodes.get(aid as usize) else {
            return false;
        };
        let Op::Call { info_ptr: a_ptr } = anode.op else {
            return false;
        };
        if a_ptr == 0 || anode.ty != IrType::Ref || anode.inputs.len() != 3 {
            return false;
        }
        // SAFETY: `a_ptr` points to a live `JitInvokeInfo` owned by the compile.
        let ainfo = unsafe { &*(a_ptr as *const crate::JitInvokeInfo) };
        ainfo.invoke_kind == 3
            && ainfo.class_name == "java/lang/Integer"
            && ainfo.method_name == "valueOf"
            && ainfo.descriptor == "(I)Ljava/lang/Integer;"
    };

    for (cid, cnode) in graph.nodes.iter().enumerate() {
        let Op::Call { info_ptr } = cnode.op else {
            continue;
        };
        if info_ptr == 0 {
            continue;
        }
        let Some(&b_cons) = schedule.node_to_block.get(cid) else {
            continue;
        };
        // SAFETY: `info_ptr` points to a live `JitInvokeInfo` owned by the compile.
        let cinfo = unsafe { &*(info_ptr as *const crate::JitInvokeInfo) };

        // 1. `HashMap.get(map, Integer.valueOf(k))`
        if hm_get_ok
            && cnode.ty == IrType::Ref
            && cnode.inputs.len() == 4
            && matches!(cinfo.invoke_kind, 0 | 1 | 2)
            && matches!(cinfo.class_name, "java/util/HashMap" | "java/util/Map")
            && cinfo.method_name == "get"
            && cinfo.descriptor == "(Ljava/lang/Object;)Ljava/lang/Object;"
        {
            let key_id = cnode.inputs[3];
            if is_int_box_call(key_id) && can_elide_for_consumer(key_id, cid, None, b_cons) {
                hm_boxes.insert(key_id);
            }
            continue;
        }

        // 2. `HashMap.put(map, Integer.valueOf(k), Integer.valueOf(v))`
        if hm_put_ok
            && cnode.ty == IrType::Ref
            && cnode.inputs.len() == 5
            && matches!(cinfo.invoke_kind, 0 | 1 | 2)
            && matches!(cinfo.class_name, "java/util/HashMap" | "java/util/Map")
            && cinfo.method_name == "put"
            && cinfo.descriptor == "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;"
        {
            let key_id = cnode.inputs[3];
            let val_id = cnode.inputs[4];
            if key_id != val_id {
                let mut elided_v = false;
                if is_int_box_call(val_id) && can_elide_for_consumer(val_id, cid, None, b_cons) {
                    hm_boxes.insert(val_id);
                    elided_v = true;
                }
                let peer = elided_v.then_some(val_id);
                if is_int_box_call(key_id) && can_elide_for_consumer(key_id, cid, peer, b_cons) {
                    hm_boxes.insert(key_id);
                }
            }
            continue;
        }

        // 3. `Long.parseLong(String.substring(s, b, e) | Matcher.group(m, g) | Matcher.group(m))`
        let is_parse_long_10 = str_ok
            && cnode.ty == IrType::Long
            && cinfo.invoke_kind == 3
            && cinfo.class_name == "java/lang/Long"
            && cinfo.method_name == "parseLong"
            && ((cinfo.descriptor == "(Ljava/lang/String;)J" && cnode.inputs.len() == 3)
                || (cinfo.descriptor == "(Ljava/lang/String;I)J"
                    && cnode.inputs.len() == 4
                    && matches!(
                        graph.nodes.get(cnode.inputs[3] as usize).map(|rn| &rn.op),
                        Some(Op::Const(10))
                    )));
        if is_parse_long_10 {
            let sub_id = cnode.inputs[2];
            if !can_elide_for_consumer(sub_id, cid, None, b_cons) {
                continue;
            }
            let Some(snode) = graph.nodes.get(sub_id as usize) else {
                continue;
            };
            let Op::Call { info_ptr: s_ptr } = snode.op else {
                continue;
            };
            if s_ptr == 0 || snode.ty != IrType::Ref {
                continue;
            }
            // SAFETY: `s_ptr` points to a live `JitInvokeInfo` owned by the compile.
            let sinfo = unsafe { &*(s_ptr as *const crate::JitInvokeInfo) };
            let is_str_sub = sinfo.invoke_kind != 3
                && sinfo.class_name == "java/lang/String"
                && sinfo.method_name == "substring"
                && sinfo.descriptor == "(II)Ljava/lang/String;"
                && snode.inputs.len() == 5;
            let is_mat_grp = mat_ok
                && sinfo.invoke_kind != 3
                && sinfo.class_name == "java/util/regex/Matcher"
                && sinfo.method_name == "group"
                && ((sinfo.descriptor == "(I)Ljava/lang/String;" && snode.inputs.len() == 4)
                    || (sinfo.descriptor == "()Ljava/lang/String;" && snode.inputs.len() == 3));
            if is_str_sub || is_mat_grp {
                pl_slices.insert(sub_id);
            }
        }
    }

    (hm_boxes, pl_slices)
}

#[derive(Clone)]
struct AllocObjSpec {
    ptr_fields: Vec<(i32, usize)>,
}

struct AllocSubtreePlan {
    objs: Vec<AllocObjSpec>,
    ret_obj: usize,
}

struct TreeReducerPlan {
    node_cid: u32,
    c_off_l: i32,
    c_off_r: i32,
    leaf_ret: i32,
    d1_ret: i32,
    linear_c0: Option<i32>,
    r_recv: Reg,
    init_tests: Vec<(usize, u8)>,
}

impl<'a> A64Lowerer<'a> {
    /// Shared frame prologue + zeroing + `X28 = JvmThread*` + `frame_record` setup.
    /// When `is_osr_stub == true`:
    /// - `X0` holds `vm_ctx`, `X1` holds `locals_ptr` (saved into `osr_scratch_slot_off`).
    /// When `is_osr_stub == false`:
    /// - `X0..X7` hold `[vm_ctx?, Param(0), Param(1), ...]`.
    pub(super) fn emit_common_frame_setup(&mut self, is_osr_stub: bool) {
        self.masm.emit_prologue(
            self.frame_below_fp,
            &self.alloc.saved_gprs,
            self.gpr_save_off,
            &self.alloc.saved_fprs,
            self.fpr_save_off,
        );

        // Capture `X8` (`JvmThread*` passed by `self_inner_label`, or `0` from
        // `self_entry_label`) into `THREAD_REG` (`X28`, already saved by `emit_prologue`)
        // BEFORE `param_moves` can write an incoming parameter into `X8`!
        if !is_osr_stub && self.alloc.uses_thread_reg && self.helpers.get_current_thread != 0 {
            self.masm.mov_rr(THREAD_REG, Reg::X8);
        }

        // Stamp `sp_id_slot_off` to `SP_ID_UNSET_BC_PC` before any safepoint runs!
        if self.alloc.sp_id_slot_off > 0 {
            self.masm.mov_imm32(
                TargetRegs::IP1,
                crate::x64::safepoint::SP_ID_UNSET_BC_PC as i32,
            );
            self.masm.str_gp(
                GpMemWidth::X64,
                TargetRegs::IP1,
                TargetRegs::FP,
                -self.alloc.sp_id_slot_off,
            );
        }

        // Zero `Ref` spill/safepoint/call-staging slots so GC frame verification never
        // observes uninitialized stack words (`STP XZR, XZR` for adjacent pairs!).
        let mut zi = 0usize;
        while zi < self.alloc.ref_zero_slots.len() {
            let off0 = self.alloc.ref_zero_slots[zi];
            if zi + 1 < self.alloc.ref_zero_slots.len()
                && self.alloc.ref_zero_slots[zi + 1] == off0 + 8
            {
                // `[FP - off1]` and `[FP - off0]` are contiguous (`off1 = off0 + 8`):
                // `STP XZR, XZR, [FP, #-off1]` writes `[FP - off1]` and `[FP - off1 + 8] = [FP - off0]`!
                self.masm.stp_gp(XZR, XZR, TargetRegs::FP, -(off0 + 8));
                zi += 2;
            } else {
                self.masm.str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, -off0);
                zi += 1;
            }
        }
        // Zero any 8-byte 16B-alignment padding word at `[FP - frame_below_fp]` so stack
        // scans never observe stale uninitialized words from deeper prior calls!
        let raw_used = self.spill_cap_off
            + (self.alloc.saved_fprs.len() as i32) * 8
            + (self.alloc.saved_gprs.len() as i32) * 8;
        if self.frame_below_fp > raw_used {
            self.masm
                .str_gp(GpMemWidth::X64, XZR, TargetRegs::FP, -self.frame_below_fp);
        }

        if is_osr_stub {
            if self.alloc.needs_context && self.alloc.context_slot_off > 0 {
                self.masm.str_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.context_slot_off,
                );
            }
            if self.alloc.osr_scratch_slot_off > 0 {
                self.masm.str_gp(
                    GpMemWidth::X64,
                    Reg::X1,
                    TargetRegs::FP,
                    -self.alloc.osr_scratch_slot_off,
                );
            }
        } else {
            // Method entry: save `X0` (`vm_ctx`) and move `Param(p)` from incoming `X0..X7`
            // into their allocated `PhysLoc`s BEFORE any prologue helper call clobbers `X0..X7`!
            if self.alloc.needs_context && self.alloc.context_slot_off > 0 {
                self.masm.str_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.context_slot_off,
                );
            }
            let mut param_moves = Vec::new();
            let mut stack_params = Vec::new();
            for (nid, node) in self.graph.nodes.iter().enumerate() {
                if let Op::Param(p_idx) = node.op {
                    let abi_idx = usize::from(p_idx) + usize::from(self.alloc.needs_context);
                    if abi_idx >= crate::TRY_CALL_MAX_WORDS {
                        self.failed = true;
                        return;
                    }
                    if abi_idx >= 8 {
                        stack_params.push((nid, node.ty, abi_idx));
                        continue;
                    }
                    let Some(src_reg) = Reg::from_u8_gp(abi_idx as u8) else {
                        self.failed = true;
                        return;
                    };
                    if self.alloc.self_lock_obj_off > 0
                        && self.graph.receiver_param == Some(p_idx)
                    {
                        self.masm.str_gp(
                            GpMemWidth::X64,
                            src_reg,
                            TargetRegs::FP,
                            -self.alloc.self_lock_obj_off,
                        );
                    }
                    // Sign-extend incoming `Int` parameters (`SXTW`) in place first if needed:
                    // another `Param` never shares the same `abi_idx`!
                    if node.ty == IrType::Int {
                        self.masm.sxtw(src_reg, src_reg);
                    }
                    match self.alloc.loc_of[nid] {
                        PhysLoc::Gpr(dst_r) => {
                            param_moves.push(ParallelMove {
                                dst: CopyLoc::Gpr(dst_r),
                                src: CopySrc::Loc(CopyLoc::Gpr(src_reg)),
                            });
                        }
                        PhysLoc::Fpr(dst_v) => {
                            param_moves.push(ParallelMove {
                                dst: if node.ty == IrType::Float {
                                    CopyLoc::Fpr32(dst_v)
                                } else {
                                    CopyLoc::Fpr64(dst_v)
                                },
                                src: CopySrc::Loc(CopyLoc::Gpr(src_reg)),
                            });
                        }
                        PhysLoc::Spill(off) => {
                            param_moves.push(ParallelMove {
                                dst: CopyLoc::Slot64(-off),
                                src: CopySrc::Loc(CopyLoc::Gpr(src_reg)),
                            });
                        }
                        PhysLoc::None => {}
                    }
                }
            }
            if !param_moves.is_empty() {
                self.masm.emit_parallel_moves(&param_moves);
            }
            for (nid, ty, abi_idx) in stack_params {
                let stack_off = 16 + ((abi_idx - 8) * 8) as i32;
                let w = if ty == IrType::Int {
                    GpMemWidth::W32S
                } else {
                    GpMemWidth::X64
                };
                match self.alloc.loc_of[nid] {
                    PhysLoc::Gpr(dst_r) => {
                        self.masm.ldr_gp(w, dst_r, TargetRegs::FP, stack_off);
                    }
                    PhysLoc::Fpr(dst_v) => {
                        if ty == IrType::Float {
                            self.masm
                                .ldr_fp(FpMemWidth::S32, dst_v, TargetRegs::FP, stack_off);
                        } else {
                            self.masm
                                .ldr_fp(FpMemWidth::D64, dst_v, TargetRegs::FP, stack_off);
                        }
                    }
                    PhysLoc::Spill(off) => {
                        self.masm
                            .ldr_gp(w, TargetRegs::IP0, TargetRegs::FP, stack_off);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::FP, -off);
                    }
                    PhysLoc::None => {}
                }
            }
            if self.alloc.self_lock_obj_off > 0 {
                if let Some(slot_addr) = self_lock_mirror_slot_of(self.graph) {
                    self.masm.mov_imm64(SCRATCH0, slot_addr as u64);
                    self.masm.ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH0, 0);
                    self.masm.str_gp(
                        GpMemWidth::X64,
                        SCRATCH0,
                        TargetRegs::FP,
                        -self.alloc.self_lock_obj_off,
                    );
                }
            }
        }

        // Load `X28 = JvmThread*` once in prologue if `uses_thread_reg` (§5.1–§5.2);
        // recursive self-calls arriving via `self_inner_label` already seeded `THREAD_REG`!
        if self.alloc.uses_thread_reg && self.helpers.get_current_thread != 0 {
            let have_thread = self.masm.new_label();
            if !is_osr_stub {
                self.masm.cbnz(THREAD_REG, have_thread);
            }
            if let Some(tls_disp) = crate::x64::jit_thread_tls_disp_a64() {
                self.masm.emit_raw(|e| e.mrs_tpidr_el0(TargetRegs::IP0));
                self.masm
                    .add_imm64(TargetRegs::IP0, TargetRegs::IP0, tls_disp as i64);
                self.masm
                    .ldr_gp(GpMemWidth::X64, THREAD_REG, TargetRegs::IP0, 0);
                self.masm.cbnz(THREAD_REG, have_thread);
            }
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.get_current_thread as u64);
            self.masm.call_reg(TargetRegs::IP0);
            self.masm.mov_rr(THREAD_REG, Reg::X0);
            self.masm.bind(have_thread);
        }

        // Publish `FP` into the thread's innermost JIT frame mirror (`TOP_RBP` via
        // `JvmThread::jit_top_fp_slot_addr`, falling back to `helpers.frame_record`).
        if self.alloc.has_safepoints && self.helpers.frame_record != 0 {
            let fp_slot_off = self.direct_helpers.jit_top_fp_slot_offset_in_thread;
            if self.alloc.uses_thread_reg
                && fp_slot_off != 0
                && fp_slot_off <= 32760
                && !crate::x64::verify_inline_frame_record_enabled()
            {
                let slow_fr = self.masm.new_label();
                let done_fr = self.masm.new_label();
                self.masm.cbz(THREAD_REG, slow_fr);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    THREAD_REG,
                    fp_slot_off as i32,
                );
                self.masm.cbz(TargetRegs::IP0, slow_fr);
                if self.compile_id_val != 0 {
                    self.masm
                        .mov_imm32(TargetRegs::IP1, self.compile_id_val as i32);
                    self.masm
                        .stp_gp(TargetRegs::FP, TargetRegs::IP1, TargetRegs::IP0, 0);
                } else {
                    self.masm
                        .stp_gp(TargetRegs::FP, XZR, TargetRegs::IP0, 0);
                }
                self.masm.b(done_fr);
                self.masm.bind(slow_fr);
                self.masm.mov_rr(Reg::X0, TargetRegs::FP);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.frame_record as u64);
                self.masm.call_reg(TargetRegs::IP0);
                self.masm.bind(done_fr);
            } else {
                self.masm.mov_rr(Reg::X0, TargetRegs::FP);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.frame_record as u64);
                self.masm.call_reg(TargetRegs::IP0);
            }
        }
    }

    /// Shrink-wrapped frameless leaf base-case prefix for self-recursive methods
    /// (`aarch64-jit-architecture.md` §6.1).
    ///
    /// Executes BEFORE `STP FP, LR` using ONLY `SCRATCH0..2` / `IP0..1`, leaving
    /// `X0..X8`, `SP`, `FP`, and `LR` untouched on every branch to `framed_lbl`!
    fn try_emit_frameless_self_rec_base_case(&mut self) {
        use cratonvm_types::{
            narrow_oop::narrow_oops_enabled, GC_FLAGS_BYTE_OFFSET, GC_FLAG_COMPACT, GC_FLAG_HEADER,
            MARK_WORD_OFFSET,
        };
        use crate::ir::{CmpOp, MemKind};

        let Some(b0) = self.schedule.blocks.first() else {
            return;
        };
        let Some(term_id) = b0.terminator else {
            return;
        };
        let Some(term_node) = self.graph.nodes.get(term_id as usize) else {
            return;
        };
        if term_node.op != Op::If {
            return;
        }
        let Some(&cond_id) = term_node.inputs.get(1) else {
            return;
        };
        let Some(cond_node) = self.graph.nodes.get(cond_id as usize) else {
            return;
        };
        let Op::Cmp(cmp_op) = cond_node.op else {
            return;
        };
        if cond_node.inputs.len() != 2 {
            return;
        }
        let (ca, cb) = (cond_node.inputs[0], cond_node.inputs[1]);
        let Some(((t_proj, t_succ), (f_proj, f_succ))) = self.resolve_if_targets(term_id, 0)
        else {
            return;
        };

        let trace_linear_leaf_blocks =
            |start_proj: NodeId, bs: usize| -> Option<(Option<NodeId>, Vec<NodeId>)> {
                if bs == 0 || bs >= self.schedule.blocks.len() {
                    return None;
                }
                let mut prev = 0usize;
                let mut prev_ctrl = Some(start_proj);
                let mut cur = bs;
                let mut nodes_acc = Vec::new();
                for _ in 0..8 {
                    let blk = self.schedule.blocks.get(cur)?;
                    // Shared `Merge` return block (`IrBuilder` merges multiple `return`s
                    // into `Merge` + `Phi` + `Op::Return`).
                    if blk.predecessors.len() > 1 {
                        let rt = blk.terminator?;
                        let rtn = self.graph.nodes.get(rt as usize)?;
                        if rtn.op != Op::Return {
                            return None;
                        }
                        if !blk.nodes.iter().all(|&id| {
                            matches!(
                                self.graph.nodes.get(id as usize).map(|n| &n.op),
                                Some(
                                    Op::Dead
                                        | Op::Phi
                                        | Op::Const(_)
                                        | Op::Param(_)
                                        | Op::KeepAlive
                                )
                            )
                        }) {
                            return None;
                        }
                        let k = self.resolve_trace_pred_slot(prev, prev_ctrl, cur)?;
                        let raw_rv = rtn.inputs.get(1).copied().filter(|&v| v != NO_NODE);
                        let phis = self.block_phis.get(cur)?;
                        for &pid in phis {
                            let pn = self.graph.nodes.get(pid as usize)?;
                            if pn.ty != IrType::Memory && Some(pid) != raw_rv {
                                return None;
                            }
                        }
                        let resolved_rv = match raw_rv {
                            Some(rv) if phis.contains(&rv) => Some(
                                *self
                                    .graph
                                    .nodes
                                    .get(rv as usize)?
                                    .inputs
                                    .get(1 + k)?,
                            ),
                            other => other,
                        };
                        return Some((resolved_rv, nodes_acc));
                    }
                    if blk.predecessors.as_slice() != [prev] {
                        return None;
                    }
                    let phis = self.block_phis.get(cur)?;
                    if phis.iter().any(|&pid| {
                        self.graph
                            .nodes
                            .get(pid as usize)
                            .is_none_or(|pn| pn.ty != IrType::Memory)
                    }) {
                        return None;
                    }
                    nodes_acc.extend_from_slice(&blk.nodes);
                    match blk.terminator {
                        Some(rt) => {
                            let rtn = self.graph.nodes.get(rt as usize)?;
                            if rtn.op != Op::Return {
                                return None;
                            }
                            let rv = rtn.inputs.get(1).copied().filter(|&v| v != NO_NODE);
                            return Some((rv, nodes_acc));
                        }
                        None => {
                            if blk.successors.len() != 1 {
                                return None;
                            }
                            let nxt = blk.successors[0];
                            if nxt == 0 || nxt == cur || nxt >= self.schedule.blocks.len() {
                                return None;
                            }
                            prev = cur;
                            prev_ctrl = None;
                            cur = nxt;
                        }
                    }
                }
                None
            };

        let (ret_val_opt, leaf_nodes_vec, leaf_is_true) =
            if let Some((rv, ns)) = trace_linear_leaf_blocks(t_proj, t_succ) {
                (rv, ns, true)
            } else if let Some((rv, ns)) = trace_linear_leaf_blocks(f_proj, f_succ) {
                (rv, ns, false)
            } else {
                return;
            };

        let needs_ctx = self.alloc.needs_context;
        let param_abi_reg = |p: u16| -> Option<Reg> {
            let idx = usize::from(p) + usize::from(needs_ctx);
            (idx < 8).then(|| Reg::from_u8_gp(idx as u8)).flatten()
        };

        const _: () = assert!(GC_FLAGS_BYTE_OFFSET == 7);
        let compact_hdr_bit = 56 + GC_FLAG_COMPACT.trailing_zeros() as u8;

        // Scan block 0 nodes: allow `Param`, `Const`, `cond_id`, pure side-effect-free ALU ops
        // scheduled early by critical-path list scheduling, `ClassInitTest`,
        // `ExactClassIs` on a `Param`, `Guard` on a `Param` / `ClassInitTest` / `ExactClassIs`,
        // and at most ONE compact non-volatile `Op::Load(Ref | Int)` on a `Param`.
        let mut b0_load: Option<(NodeId, u16, Reg, i32, bool)> = None;
        let mut b0_guard_regs: Vec<Reg> = Vec::new();
        let mut b0_init_tests: Vec<(usize, u8)> = Vec::new();
        let mut b0_exact_classes: Vec<(Reg, u32)> = Vec::new();
        for &nid in &b0.nodes {
            if nid == cond_id {
                continue;
            }
            let Some(n) = self.graph.nodes.get(nid as usize) else {
                return;
            };
            match n.op {
                Op::Dead
                | Op::Param(_)
                | Op::Const(_)
                | Op::Cmp(_)
                | Op::I2L
                | Op::L2I
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::And
                | Op::Or
                | Op::Xor
                | Op::Shl
                | Op::Shr
                | Op::UShr
                | Op::Neg
                | Op::KeepAlive => {}
                Op::ClassInitTest {
                    state_addr,
                    initialized,
                } => {
                    if state_addr == 0 {
                        return;
                    }
                    if !b0_init_tests.contains(&(state_addr, initialized)) {
                        b0_init_tests.push((state_addr, initialized));
                    }
                }
                Op::ExactClassIs { class_id } => {
                    if narrow_oops_enabled() || class_id == 0 {
                        return;
                    }
                    let Some(&recv_id) = n.inputs.first() else {
                        return;
                    };
                    let Some(&Op::Param(p)) =
                        self.graph.nodes.get(recv_id as usize).map(|rn| &rn.op)
                    else {
                        return;
                    };
                    let Some(r_recv) = param_abi_reg(p) else {
                        return;
                    };
                    if !b0_exact_classes.contains(&(r_recv, class_id)) {
                        b0_exact_classes.push((r_recv, class_id));
                    }
                }
                Op::Guard { .. } => {
                    let Some(&gc) = n.inputs.get(1) else {
                        return;
                    };
                    let is_b0_pred = |x: NodeId| -> bool {
                        matches!(
                            self.graph.nodes.get(x as usize).map(|xn| &xn.op),
                            Some(&Op::ClassInitTest { state_addr, .. }) if state_addr != 0
                        ) || matches!(
                            self.graph.nodes.get(x as usize).map(|xn| &xn.op),
                            Some(&Op::ExactClassIs { class_id }) if class_id != 0 && b0.nodes.contains(&x)
                        )
                    };
                    if is_b0_pred(gc) {
                        continue;
                    }
                    if let Some(Op::Cmp(_)) = self.graph.nodes.get(gc as usize).map(|gn| &gn.op) {
                        let gn = &self.graph.nodes[gc as usize];
                        if gn.inputs.len() == 2
                            && ((is_b0_pred(gn.inputs[0]) && self.const_i64(gn.inputs[1]).is_some())
                                || (is_b0_pred(gn.inputs[1])
                                    && self.const_i64(gn.inputs[0]).is_some()))
                        {
                            continue;
                        }
                    }
                    let gp_opt: Option<u16> = match self.graph.nodes.get(gc as usize).map(|gn| &gn.op) {
                        Some(&Op::Param(p)) => Some(p),
                        Some(Op::Cmp(CmpOp::Ne)) => {
                            let gn = &self.graph.nodes[gc as usize];
                            if gn.inputs.len() != 2 {
                                None
                            } else if let (Some(&Op::Param(p)), Some(0)) = (
                                self.graph.nodes.get(gn.inputs[0] as usize).map(|x| &x.op),
                                self.const_i64(gn.inputs[1]),
                            ) {
                                Some(p)
                            } else if let (Some(&Op::Param(p)), Some(0)) = (
                                self.graph.nodes.get(gn.inputs[1] as usize).map(|x| &x.op),
                                self.const_i64(gn.inputs[0]),
                            ) {
                                Some(p)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some(rg) = gp_opt.and_then(param_abi_reg) else {
                        return;
                    };
                    b0_guard_regs.push(rg);
                }
                Op::Load(kind @ (MemKind::Ref | MemKind::Int)) => {
                    if b0_load.is_some()
                        || narrow_oops_enabled()
                        || cratonvm_types::jit_tlab_registration_required()
                        || n.inputs.len() < 4
                    {
                        return;
                    }
                    let recv_id = n.inputs[2];
                    let idx_id = n.inputs[3];
                    let Some(&Op::Param(p_recv)) =
                        self.graph.nodes.get(recv_id as usize).map(|rn| &rn.op)
                    else {
                        return;
                    };
                    let Some(r_recv) = param_abi_reg(p_recv) else {
                        return;
                    };
                    let is_ref = kind == MemKind::Ref;
                    if n.is_volatile_access() {
                        return;
                    }
                    let Some((c_off, row_ref, tag)) =
                        self.resolve_compact_row(nid, idx_id, n.bytecode_pc, is_ref)
                    else {
                        return;
                    };
                    if row_ref != is_ref || c_off == 0 || c_off > 32760 {
                        return;
                    }
                    if !is_ref && !matches!(tag, b'I' | 0) {
                        return;
                    }
                    b0_load = Some((nid, p_recv, r_recv, c_off as i32, is_ref));
                }
                _ => return,
            }
        }

        let operand_ok = |oid: NodeId| -> bool {
            if Some(oid) == b0_load.map(|x| x.0) {
                return true;
            }
            match self.graph.nodes.get(oid as usize) {
                Some(n) => match n.op {
                    Op::Const(_) => matches!(n.ty, IrType::Int | IrType::Long | IrType::Ref),
                    Op::Param(p) => {
                        matches!(n.ty, IrType::Int | IrType::Long | IrType::Ref)
                            && param_abi_reg(p).is_some()
                    }
                    _ => false,
                },
                None => false,
            }
        };
        if !operand_ok(ca) || !operand_ok(cb) {
            return;
        }
        let cmp_is_32 = self
            .graph
            .nodes
            .get(ca as usize)
            .is_some_and(|n| n.ty == IrType::Int);
        let cmp_for_leaf = if leaf_is_true { cmp_op } else { cmp_op.negate() };
        let branch_to_framed = if leaf_is_true { cmp_op.negate() } else { cmp_op };
        let cond_to_framed = match branch_to_framed {
            CmpOp::Eq => cratonvm_jit_aarch64::Cond::EQ,
            CmpOp::Ne => cratonvm_jit_aarch64::Cond::NE,
            CmpOp::Lt => cratonvm_jit_aarch64::Cond::LT,
            CmpOp::Le => cratonvm_jit_aarch64::Cond::LE,
            CmpOp::Gt => cratonvm_jit_aarch64::Cond::GT,
            CmpOp::Ge => cratonvm_jit_aarch64::Cond::GE,
        };
        let (non_leaf_proj, rec_b) = if leaf_is_true {
            (f_proj, f_succ)
        } else {
            (t_proj, t_succ)
        };

        let leaf_nodes = leaf_nodes_vec.as_slice();

        enum LeafAction {
            ReturnVal {
                rv: Option<NodeId>,
                tree_reducer: Option<TreeReducerPlan>,
            },
            AllocZeroCompact {
                class_id: u32,
                total: usize,
                init_tests: Vec<(usize, u8)>,
                subtrees: Option<(
                    Reg,
                    i32,
                    AllocSubtreePlan,
                    Option<AllocSubtreePlan>,
                    Option<AllocSubtreePlan>,
                )>,
            },
        }

        let action = if leaf_nodes.iter().all(|&id| {
            matches!(
                self.graph.nodes.get(id as usize).map(|n| &n.op),
                Some(
                    Op::Dead
                        | Op::Const(_)
                        | Op::Param(_)
                        | Op::I2L
                        | Op::L2I
                        | Op::Add
                        | Op::Sub
                        | Op::Mul
                        | Op::And
                        | Op::Or
                        | Op::Xor
                        | Op::Shl
                        | Op::Shr
                        | Op::UShr
                        | Op::Neg
                        | Op::KeepAlive
                )
            )
        }) {
            if let Some(rv) = ret_val_opt {
                let rv_ok = match self.graph.nodes.get(rv as usize) {
                    Some(rn) => match rn.op {
                        Op::Const(_) => matches!(rn.ty, IrType::Int | IrType::Long | IrType::Ref),
                        Op::Param(p) => {
                            matches!(rn.ty, IrType::Int | IrType::Long | IrType::Ref)
                                && param_abi_reg(p).is_some()
                        }
                        Op::I2L => {
                            rn.ty == IrType::Long
                                && rn.inputs.first().is_some_and(|&inp| {
                                    matches!(
                                        self.graph.nodes.get(inp as usize).map(|x| (&x.op, x.ty)),
                                        Some((&Op::Param(p), IrType::Int)) if param_abi_reg(p).is_some()
                                    )
                                })
                        }
                        _ => false,
                    },
                    None => false,
                };
                if !rv_ok {
                    return;
                }
            }
            // Check if `b0_load` is a null-tested compact `Ref` field and the spliced IR
            // body proves a depth-1 / depth-2 complete binary-tree integer reduction!
            let tree_reducer = (|| -> Option<TreeReducerPlan> {
                let (lid, p_recv, r_recv, c_off_l, true) = b0_load? else {
                    return None;
                };
                let is_null_leaf = match cmp_for_leaf {
                    CmpOp::Eq => {
                        (ca == lid && self.const_i64(cb) == Some(0))
                            || (cb == lid && self.const_i64(ca) == Some(0))
                    }
                    _ => false,
                };
                if !is_null_leaf {
                    return None;
                }
                let rv = ret_val_opt?;
                let rn = self.graph.nodes.get(rv as usize)?;
                if rn.ty != IrType::Int {
                    return None;
                }
                let Op::Const(leaf_imm) = rn.op else {
                    return None;
                };
                let leaf_ret = leaf_imm as i32;
                let node_cid = self
                    .graph
                    .exact_if_nonnull
                    .get(&lid)
                    .copied()
                    .or_else(|| self.graph.field_decl_class.get(&lid).copied())
                    .or_else(|| {
                        self.graph.nodes.iter().enumerate().find_map(|(cid, cn)| {
                            (matches!(cn.op, Op::Load(_)) && cn.inputs.get(2) == Some(&lid))
                                .then(|| self.graph.field_decl_class.get(&(cid as NodeId)).copied())
                                .flatten()
                        })
                    })
                    .filter(|&cid| cid != 0)?;
                let mut red_init_tests: Vec<(usize, u8)> = Vec::new();
                let (c_off_r, d1_ret) = self.trace_const_tree_reducer(
                    rec_b,
                    non_leaf_proj,
                    p_recv,
                    lid,
                    node_cid,
                    c_off_l,
                    leaf_ret,
                    0b001,
                    &mut red_init_tests,
                )?;
                let d2_ret = self
                    .trace_const_tree_reducer(
                        rec_b,
                        non_leaf_proj,
                        p_recv,
                        lid,
                        node_cid,
                        c_off_l,
                        leaf_ret,
                        0b111,
                        &mut red_init_tests,
                    )
                    .filter(|&(off_r2, _)| off_r2 == c_off_r)
                    .map(|(_, v)| v);
                let linear_c0 = d2_ret.and_then(|d2| {
                    let c0 = d1_ret.wrapping_sub(leaf_ret.wrapping_mul(2));
                    if d2 != c0.wrapping_add(d1_ret.wrapping_mul(2)) {
                        return None;
                    }
                    let exp_asym = c0.wrapping_add(d1_ret).wrapping_add(leaf_ret);
                    let (_, asym_l) = self.trace_const_tree_reducer(
                        rec_b,
                        non_leaf_proj,
                        p_recv,
                        lid,
                        node_cid,
                        c_off_l,
                        leaf_ret,
                        0b011,
                        &mut red_init_tests,
                    )?;
                    let (_, asym_r) = self.trace_const_tree_reducer(
                        rec_b,
                        non_leaf_proj,
                        p_recv,
                        lid,
                        node_cid,
                        c_off_l,
                        leaf_ret,
                        0b101,
                        &mut red_init_tests,
                    )?;
                    let (_, d2_plus1) = self.trace_const_tree_reducer(
                        rec_b,
                        non_leaf_proj,
                        p_recv,
                        lid,
                        node_cid,
                        c_off_l,
                        leaf_ret.wrapping_add(1),
                        0b111,
                        &mut red_init_tests,
                    )?;
                    (asym_l == exp_asym
                        && asym_r == exp_asym
                        && d2_plus1 == d2.wrapping_add(4))
                    .then_some(c0)
                });
                Some(TreeReducerPlan {
                    node_cid,
                    c_off_l,
                    c_off_r,
                    leaf_ret,
                    d1_ret,
                    linear_c0,
                    r_recv,
                    init_tests: red_init_tests,
                })
            })();
            LeafAction::ReturnVal {
                rv: ret_val_opt,
                tree_reducer,
            }
        } else if b0_load.is_none() {
            let Some(rv) = ret_val_opt else {
                return;
            };
            let Some(&Op::New {
                class_id,
                num_fields,
            }) = self.graph.nodes.get(rv as usize).map(|n| &n.op)
            else {
                return;
            };
            let mut init_tests: Vec<(usize, u8)> = Vec::new();
            let only_zero_stores_to_rv = leaf_nodes.iter().all(|&id| {
                if id == rv {
                    return true;
                }
                let Some(n) = self.graph.nodes.get(id as usize) else {
                    return false;
                };
                match n.op {
                    Op::Dead
                    | Op::Const(_)
                    | Op::Param(_)
                    | Op::Cmp(_)
                    | Op::I2L
                    | Op::L2I
                    | Op::Add
                    | Op::Sub
                    | Op::Mul
                    | Op::And
                    | Op::Or
                    | Op::Xor
                    | Op::Shl
                    | Op::Shr
                    | Op::UShr
                    | Op::Neg
                    | Op::KeepAlive => true,
                    Op::Phi => n.ty == IrType::Memory,
                    Op::ExactClassIs { class_id: ec } => {
                        ec == class_id && n.inputs.first() == Some(&rv)
                    }
                    Op::ClassInitTest {
                        state_addr,
                        initialized,
                    } => {
                        if state_addr == 0 {
                            return false;
                        }
                        if !init_tests.contains(&(state_addr, initialized)) {
                            init_tests.push((state_addr, initialized));
                        }
                        true
                    }
                    Op::Guard { .. } => n.inputs.get(1).is_some_and(|&gc| {
                        gc == rv
                            || match self.graph.nodes.get(gc as usize).map(|gn| &gn.op) {
                                Some(&Op::ClassInitTest { state_addr, .. }) => state_addr != 0,
                                Some(&Op::ExactClassIs { class_id: ec }) => ec == class_id,
                                Some(Op::Cmp(_)) => {
                                    let gn = &self.graph.nodes[gc as usize];
                                    gn.inputs.len() == 2
                                        && gn.inputs.iter().all(|&x| {
                                            x == rv
                                                || matches!(
                                                    self.graph.nodes.get(x as usize).map(|xn| &xn.op),
                                                    Some(&Op::ClassInitTest { state_addr, .. }) if state_addr != 0
                                                )
                                                || matches!(
                                                    self.graph.nodes.get(x as usize).map(|xn| &xn.op),
                                                    Some(Op::Const(_))
                                                )
                                        })
                                }
                                _ => false,
                            }
                    }),
                    Op::Store(_) => {
                        n.inputs.len() >= 5
                            && n.inputs[2] == rv
                            && self.const_i64(n.inputs[4]) == Some(0)
                    }
                    _ => false,
                }
            });
            let rv_in_splice = self.graph.nodes[rv as usize]
                .bytecode_pc
                .is_some_and(|pc| {
                    self.spliced_ranges
                        .iter()
                        .any(|&(lo, hi, _)| pc >= lo && pc < hi)
                });
            let rv_post_init_noop = self.graph.lambda_proxy_alloc_classes.contains(&class_id)
                || self.tlab_announce_classes.contains(&class_id)
                || (rv_in_splice
                    && crate::ir_lower::spliced_new_post_init_is_noop(class_id, num_fields));
            if !only_zero_stores_to_rv
                || narrow_oops_enabled()
                || cratonvm_types::jit_tlab_registration_required()
                || !self.alloc.uses_thread_reg
                || self.helpers.tlab_cursor_offset_in_thread == self.helpers.tlab_end_offset_in_thread
                || !(self.graph.lambda_proxy_alloc_classes.contains(&class_id)
                    || self.tlab_announce_classes.contains(&class_id)
                    || self.direct_helpers.class_is_initialized(class_id))
                || !rv_post_init_noop
                || !crate::ir_lower::spliced_new_post_init_is_noop(class_id, num_fields)
            {
                return;
            }
            let Some(total) = cratonvm_types::compact_tlab_total_size(class_id, num_fields)
                .filter(|&t| (8..=128).contains(&t) && t % 8 == 0)
            else {
                return;
            };
            // Check if `b0` is `d <= k` on an `Int` `Param(p_d)` and the spliced IR body
            // proves constant-step `d == k + 1` (and `d == k + 2`) contiguous subtree allocation!
            let subtrees = (|| {
                if total > 64 {
                    return None;
                }
                let (p_d, k) = match (
                    self.graph.nodes.get(ca as usize).map(|n| (&n.op, n.ty)),
                    self.graph.nodes.get(cb as usize).map(|n| (&n.op, n.ty)),
                ) {
                    (Some((&Op::Param(p), IrType::Int)), Some((&Op::Const(c), IrType::Int))) => {
                        let ci = c as i32;
                        match cmp_for_leaf {
                            CmpOp::Le => (p, ci),
                            CmpOp::Lt if ci > i32::MIN => (p, ci - 1),
                            _ => return None,
                        }
                    }
                    (Some((&Op::Const(c), IrType::Int)), Some((&Op::Param(p), IrType::Int))) => {
                        let ci = c as i32;
                        match cmp_for_leaf {
                            CmpOp::Ge => (p, ci),
                            CmpOp::Gt if ci > i32::MIN => (p, ci - 1),
                            _ => return None,
                        }
                    }
                    _ => return None,
                };
                if k >= i32::MAX - 10 {
                    return None;
                }
                let r_d = param_abi_reg(p_d)?;
                let mut sub_inits = init_tests.clone();
                let sub1 = self.trace_const_alloc_subtree(
                    rec_b,
                    non_leaf_proj,
                    p_d,
                    k,
                    k + 1,
                    class_id,
                    num_fields,
                    total,
                    None,
                    &mut sub_inits,
                )?;
                let sub2 = self.trace_const_alloc_subtree(
                    rec_b,
                    non_leaf_proj,
                    p_d,
                    k,
                    k + 2,
                    class_id,
                    num_fields,
                    total,
                    None,
                    &mut sub_inits,
                );
                let sub3 = sub2.as_ref().and_then(|_| {
                    self.trace_const_alloc_subtree(
                        rec_b,
                        non_leaf_proj,
                        p_d,
                        k,
                        k + 3,
                        class_id,
                        num_fields,
                        total,
                        Some(&sub1),
                        &mut sub_inits,
                    )
                });
                init_tests = sub_inits;
                Some((r_d, k, sub1, sub2, sub3))
            })();
            LeafAction::AllocZeroCompact {
                class_id,
                total,
                init_tests,
                subtrees,
            }
        } else {
            return;
        };

        // ── Emit Frameless Base-Case / Spliced Leaf-Subtree Fast Path ──
        let framed_lbl = self.masm.new_label();

        for &(state_addr, initialized) in &b0_init_tests {
            self.masm.mov_imm64(TargetRegs::IP0, state_addr as u64);
            self.masm
                .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
            self.masm.cmp_imm32(TargetRegs::IP1, i32::from(initialized));
            self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
        }

        if !b0_exact_classes.is_empty() && b0_load.is_none() {
            self.emit_layout_epoch_guard(framed_lbl);
        }
        for &(r_ec, exp_cid) in &b0_exact_classes {
            self.masm.cbz(r_ec, framed_lbl);
            self.masm.ldr_gp(GpMemWidth::X64, TargetRegs::IP1, r_ec, 0);
            self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, framed_lbl);
            self.masm
                .cmp_imm_w_any(TargetRegs::IP1, exp_cid as i32);
            self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
        }

        for &rg in &b0_guard_regs {
            if Some(rg) != b0_load.map(|x| x.2)
                && !b0_exact_classes.iter().any(|&(r, _)| r == rg)
            {
                self.masm.cbz(rg, framed_lbl);
            }
        }

        if let Some((_lid, _p_recv, r_recv, c_off, is_ref)) = b0_load {
            self.emit_layout_epoch_guard(framed_lbl);
            let zgc_addr = self.direct_helpers.zgc_read_barrier_armed_addr;
            if zgc_addr != 0 {
                self.masm.mov_imm64(TargetRegs::IP0, zgc_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cbnz_w(TargetRegs::IP1, framed_lbl);
            }
            self.masm.cbz(r_recv, framed_lbl);
            self.masm.ldr_gp(
                GpMemWidth::B8U,
                TargetRegs::IP1,
                r_recv,
                GC_FLAGS_BYTE_OFFSET as i32,
            );
            self.masm
                .tbz(TargetRegs::IP1, GC_FLAG_COMPACT.trailing_zeros() as u8, framed_lbl);
            let w = if is_ref {
                GpMemWidth::X64
            } else {
                GpMemWidth::W32S
            };
            self.masm.ldr_gp(w, SCRATCH2, r_recv, c_off);
        }

        let load_cmp_op = |masm: &mut A64Masm, oid: NodeId, dst: Reg| {
            if Some(oid) == b0_load.map(|x| x.0) {
                if dst != SCRATCH2 {
                    masm.mov_rr(dst, SCRATCH2);
                }
                return;
            }
            let n = &self.graph.nodes[oid as usize];
            match n.op {
                Op::Const(imm) => {
                    let v = if n.ty == IrType::Int {
                        i64::from(imm as i32)
                    } else {
                        imm
                    };
                    masm.mov_imm64(dst, v as u64);
                }
                Op::Param(p) => {
                    if let Some(rp) = param_abi_reg(p) {
                        if n.ty == IrType::Int {
                            masm.sxtw(dst, rp);
                        } else if dst != rp {
                            masm.mov_rr(dst, rp);
                        }
                    }
                }
                _ => {}
            }
        };

        let mut pending_x8_seed: Option<(crate::a64_masm::MasmLabel, crate::a64_masm::MasmLabel)> =
            None;
        match action {
            LeafAction::ReturnVal {
                rv: _,
                tree_reducer: Some(red),
            } => {
                let nonleaf_lbl = self.masm.new_label();
                self.masm.cbnz(SCRATCH2, nonleaf_lbl);
                self.masm
                    .mov_imm64(Reg::X0, i64::from(red.leaf_ret) as u64);
                self.masm.emit_raw(|e| e.ret(TargetRegs::LR));

                self.masm.bind(nonleaf_lbl);
                for &(state_addr, initialized) in &red.init_tests {
                    if b0_init_tests.contains(&(state_addr, initialized)) {
                        continue;
                    }
                    self.masm.mov_imm64(TargetRegs::IP0, state_addr as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cmp_imm32(TargetRegs::IP1, i32::from(initialized));
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
                }
                if !b0_exact_classes.contains(&(red.r_recv, red.node_cid)) {
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, red.r_recv, 0);
                    self.masm
                        .cmp_imm_w_any(TargetRegs::IP1, red.node_cid as i32);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
                }
                // Proven affine binary-tree recurrence `G(x, y) = c0 + x + y`: evaluate trees
                // up to depth 32 via a fixed 256-byte 16B-aligned right-child stack in
                // `[SP .. SP + 256)` with 1 header load per node and zero recursive calls,
                // restoring `SP` before `RET` or fallback to `framed_lbl` (§6.1).
                if let Some(c0) = red.linear_c0 {
                    if self.helpers.safepoint_flag_addr != 0 {
                        self.masm
                            .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
                        self.masm
                            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                        self.masm.cbnz_w(TargetRegs::IP1, framed_lbl);
                    }
                    // Root `red.r_recv` is already proven compact `red.node_cid` and `SCRATCH2 = L` non-null!
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, red.r_recv, red.c_off_r);
                    self.masm.cbz(TargetRegs::IP1, framed_lbl);

                    let tree_loop = self.masm.new_label();
                    let have_left_lbl = self.masm.new_label();
                    let leaf_lbl = self.masm.new_label();
                    let done_tree_lbl = self.masm.new_label();
                    let abort_lbl = self.masm.new_label();

                    // Move `cur = L` into `SCRATCH0` before loading `SCRATCH2 = SP`!
                    self.masm.mov_rr(SCRATCH0, SCRATCH2);
                    self.masm.emit_raw(|e| {
                        e.sub_imm(
                            cratonvm_jit_aarch64::SP,
                            cratonvm_jit_aarch64::SP,
                            256,
                            false,
                        );
                        e.prfm_pldl1keep_imm(TargetRegs::IP1, 0);
                    });
                    self.masm.mov_from_sp(SCRATCH2);
                    self.masm
                        .emit_raw(|e| e.str_post(TargetRegs::IP1, SCRATCH2, 8));
                    self.masm.mov_imm32(SCRATCH1, c0);

                    self.masm.bind(tree_loop);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 0);
                    self.masm.tbz(TargetRegs::IP1, compact_hdr_bit, abort_lbl);
                    self.masm
                        .cmp_imm_w_any(TargetRegs::IP1, red.node_cid as i32);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, abort_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, red.c_off_l);
                    self.masm.cbz(TargetRegs::IP0, leaf_lbl);

                    // Internal node (`IP0 = cur.left != null`): load `cur.right`, prefetch it,
                    // and check 1 level ahead on `cur.left` (`IP0`) so leaf left-children fold
                    // directly in registers without pushing/popping `cur.right` on `[SP]`!
                    self.masm.bind(have_left_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, red.c_off_r);
                    self.masm.cbz(TargetRegs::IP1, abort_lbl);
                    self.masm
                        .emit_raw(|e| e.prfm_pldl1keep_imm(TargetRegs::IP1, 0));

                    // Inspect `L = IP0` (`SCRATCH0 := IP0`):
                    self.masm.mov_rr(SCRATCH0, TargetRegs::IP0);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
                    self.masm.tbz(TargetRegs::IP0, compact_hdr_bit, abort_lbl);
                    self.masm
                        .cmp_imm_w_any(TargetRegs::IP0, red.node_cid as i32);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, abort_lbl);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, red.c_off_l);
                    let push_r_lbl = self.masm.new_label();
                    self.masm.cbnz(TargetRegs::IP0, push_r_lbl);

                    // Fast twig fold (`cur.left` is a leaf!): add `c0 + leaf_ret` and visit
                    // `cur.right` (`IP1`) directly with ZERO stack memory operations!
                    self.masm.add_imm_w_ext(
                        SCRATCH1,
                        SCRATCH1,
                        c0.wrapping_add(red.leaf_ret),
                        false,
                    );
                    self.masm.mov_rr(SCRATCH0, TargetRegs::IP1);
                    self.masm.b(tree_loop);

                    // `cur.left` is internal (`IP0 = cur.left.left != null` already loaded!):
                    // verify stack capacity (`SCRATCH2 < SP + 256`), push `cur.right` (`IP1`),
                    // and loop directly to `have_left_lbl` (`SCRATCH0 = cur.left`, `IP0 = cur.left.left`)!
                    self.masm.bind(push_r_lbl);
                    self.masm.add_imm_w_ext(SCRATCH1, SCRATCH1, c0, false);
                    // Temporarily check `SCRATCH2 < SP + 256` by subtracting `SP`?
                    // `ADD IP1_end` cannot overwrite `IP1` or `IP0`; instead compare `SCRATCH2 - 256 < SP`:
                    // wait: `SUB X_tmp, SCRATCH2, #256` -> if we reload `IP0` on push? No: `LDR IP0, [SCRATCH0, c_off_l]`
                    // was ALREADY in L1D (0-cycle L1 hit or check `SCRATCH2 < SP + 256` BEFORE loading `IP0`!).
                    // Even simpler: `SUB IP0, SCRATCH2, #256`; `CMP IP0_vs_SP` -> reload `IP0 = [SCRATCH0 + c_off_l]`!
                    self.masm.emit_raw(|e| {
                        e.add_imm(TargetRegs::IP0, cratonvm_jit_aarch64::SP, 256, false);
                    });
                    self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::HS, abort_lbl);
                    self.masm
                        .emit_raw(|e| e.str_post(TargetRegs::IP1, SCRATCH2, 8));
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, red.c_off_l);
                    self.masm.b(have_left_lbl);

                    // Leaf node (`cur.left == null`): add `leaf_ret`, pop next right child or return!
                    self.masm.bind(leaf_lbl);
                    self.masm
                        .add_imm_w_ext(SCRATCH1, SCRATCH1, red.leaf_ret, false);
                    self.masm.mov_from_sp(TargetRegs::IP0);
                    self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
                    self.masm
                        .b_cond(cratonvm_jit_aarch64::Cond::EQ, done_tree_lbl);
                    self.masm.emit_raw(|e| e.ldr_pre(SCRATCH0, SCRATCH2, -8));
                    self.masm.b(tree_loop);

                    self.masm.bind(done_tree_lbl);
                    self.masm.sxtw(Reg::X0, SCRATCH1);
                    self.masm.emit_raw(|e| {
                        e.add_imm(
                            cratonvm_jit_aarch64::SP,
                            cratonvm_jit_aarch64::SP,
                            256,
                            false,
                        );
                        e.ret(TargetRegs::LR);
                    });

                    self.masm.bind(abort_lbl);
                    self.masm.emit_raw(|e| {
                        e.add_imm(
                            cratonvm_jit_aarch64::SP,
                            cratonvm_jit_aarch64::SP,
                            256,
                            false,
                        );
                    });
                    self.masm.b(framed_lbl);
                } else {
                    let check_node = |masm: &mut A64Masm, r_obj: Reg| {
                        masm.ldr_gp(GpMemWidth::X64, TargetRegs::IP1, r_obj, 0);
                        masm.tbz(TargetRegs::IP1, compact_hdr_bit, framed_lbl);
                        masm.cmp_imm_w_any(TargetRegs::IP1, red.node_cid as i32);
                        masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
                    };
                    check_node(&mut self.masm, SCRATCH2);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, SCRATCH0, SCRATCH2, red.c_off_l);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, SCRATCH1, red.r_recv, red.c_off_r);
                    self.masm.cbz(SCRATCH1, framed_lbl);
                    check_node(&mut self.masm, SCRATCH1);
                    self.masm
                        .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH1, red.c_off_l);
                    self.masm.cbnz(SCRATCH0, framed_lbl);
                    self.masm.cbnz(TargetRegs::IP0, framed_lbl);
                    self.masm
                        .mov_imm64(Reg::X0, i64::from(red.d1_ret) as u64);
                    self.masm.emit_raw(|e| e.ret(TargetRegs::LR));
                }
            }
            LeafAction::ReturnVal {
                rv: None,
                tree_reducer: None,
            } => {
                load_cmp_op(&mut self.masm, ca, SCRATCH0);
                load_cmp_op(&mut self.masm, cb, SCRATCH1);
                self.masm.cmp_rr(SCRATCH0, SCRATCH1, cmp_is_32);
                self.masm.b_cond(cond_to_framed, framed_lbl);
                self.masm.mov_imm32(Reg::X0, 0);
                self.masm.emit_raw(|e| e.ret(TargetRegs::LR));
            }
            LeafAction::ReturnVal {
                rv: Some(rv),
                tree_reducer: None,
            } => {
                load_cmp_op(&mut self.masm, ca, SCRATCH0);
                load_cmp_op(&mut self.masm, cb, SCRATCH1);
                self.masm.cmp_rr(SCRATCH0, SCRATCH1, cmp_is_32);
                self.masm.b_cond(cond_to_framed, framed_lbl);
                let rn = &self.graph.nodes[rv as usize];
                match rn.op {
                    Op::Const(imm) => {
                        let v = if rn.ty == IrType::Int {
                            i64::from(imm as i32)
                        } else {
                            imm
                        };
                        self.masm.mov_imm64(Reg::X0, v as u64);
                    }
                    Op::Param(p) => {
                        if let Some(rp) = param_abi_reg(p) {
                            if rn.ty == IrType::Int {
                                self.masm.sxtw(Reg::X0, rp);
                            } else if rp != Reg::X0 {
                                self.masm.mov_rr(Reg::X0, rp);
                            }
                        }
                    }
                    Op::I2L => {
                        if let Some(&Op::Param(p)) = rn
                            .inputs
                            .first()
                            .and_then(|&inp| self.graph.nodes.get(inp as usize).map(|x| &x.op))
                        {
                            if let Some(rp) = param_abi_reg(p) {
                                self.masm.sxtw(Reg::X0, rp);
                            }
                        }
                    }
                    _ => {}
                }
                self.masm.emit_raw(|e| e.ret(TargetRegs::LR));
            }
            LeafAction::AllocZeroCompact {
                class_id,
                total,
                init_tests,
                subtrees,
            } => {
                // Detect symmetric complete binary-tree builder (`d == k + 1` -> 3 nodes,
                // `d == k + 2` -> 7 nodes) so `k + 1 <= d <= k + 10` (up to 2,047 nodes = 49,128B)
                // allocates in ONE contiguous level-order TLAB bump and ONE `DMB ISHST` fence!
                let sym_bin_fields: Option<(i32, i32)> =
                    if let Some((_, k, ref s1, Some(ref s2), _)) = subtrees {
                        if k <= i32::MAX - 10
                            && (24..=64).contains(&total)
                            && total % 8 == 0
                            && s1.objs.len() == 3
                            && s2.objs.len() == 7
                        {
                            let r1 = s1.ret_obj;
                            let r1_f = &s1.objs[r1].ptr_fields;
                            if r1_f.len() == 2 {
                                let (off_a, c1a) = r1_f[0];
                                let (off_b, c1b) = r1_f[1];
                                let s1_ok = off_a != off_b
                                    && c1a != c1b
                                    && c1a != r1
                                    && c1b != r1
                                    && s1.objs[c1a].ptr_fields.is_empty()
                                    && s1.objs[c1b].ptr_fields.is_empty();
                                let find_ab = |spec: &AllocObjSpec| -> Option<(usize, usize)> {
                                    if spec.ptr_fields.len() != 2 {
                                        return None;
                                    }
                                    let a = spec.ptr_fields.iter().find(|&&(o, _)| o == off_a)?.1;
                                    let b = spec.ptr_fields.iter().find(|&&(o, _)| o == off_b)?.1;
                                    (a != b).then_some((a, b))
                                };
                                let s2_ok = s1_ok
                                    && find_ab(&s2.objs[s2.ret_obj]).is_some_and(|(l2, r2c)| {
                                        find_ab(&s2.objs[l2]).is_some_and(|(ll, lr)| {
                                            find_ab(&s2.objs[r2c]).is_some_and(|(rl, rr)| {
                                                let ids = [s2.ret_obj, l2, r2c, ll, lr, rl, rr];
                                                (0..7).all(|x| ids.contains(&x))
                                                    && s2.objs[ll].ptr_fields.is_empty()
                                                    && s2.objs[lr].ptr_fields.is_empty()
                                                    && s2.objs[rl].ptr_fields.is_empty()
                                                    && s2.objs[rr].ptr_fields.is_empty()
                                            })
                                        })
                                    });
                                s2_ok.then_some((off_a, off_b))
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                if let Some((r_d, k, _, ref sub2_opt, ref sub3_opt)) = subtrees {
                    let max_fast_d = if sym_bin_fields.is_some() {
                        k + 10
                    } else if sub3_opt.is_some() {
                        k + 3
                    } else if sub2_opt.is_some() {
                        k + 2
                    } else {
                        k + 1
                    };
                    self.masm.sxtw(SCRATCH2, r_d);
                    self.masm.cmp_imm_w_any(SCRATCH2, max_fast_d);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::GT, framed_lbl);
                } else {
                    load_cmp_op(&mut self.masm, ca, SCRATCH0);
                    load_cmp_op(&mut self.masm, cb, SCRATCH1);
                    self.masm.cmp_rr(SCRATCH0, SCRATCH1, cmp_is_32);
                    self.masm.b_cond(cond_to_framed, framed_lbl);
                }
                // Recursive calls arrive at `self_inner_label` with `X8 = JvmThread*`!
                // External root calls (`X8 == 0`) with `<= 2` ABI words seed `X8` via an
                // out-of-line 48B AAPCS64 mini-frame calling leaf `get_current_thread` (§6.1).
                let abi_words = self.num_params + usize::from(self.alloc.needs_context);
                if sym_bin_fields.is_some() && self.helpers.get_current_thread != 0 && abi_words <= 2 {
                    let seed_x8_lbl = self.masm.new_label();
                    let have_x8_lbl = self.masm.new_label();
                    self.masm.cbz(Reg::X8, seed_x8_lbl);
                    self.masm.bind(have_x8_lbl);
                    pending_x8_seed = Some((seed_x8_lbl, have_x8_lbl));
                } else {
                    self.masm.cbz(Reg::X8, framed_lbl);
                }
                let jvmti_addr = self.direct_helpers.jvmti_alloc_events_word;
                if jvmti_addr != 0 {
                    self.masm.mov_imm64(TargetRegs::IP0, jvmti_addr as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.mov_imm32(
                        TargetRegs::IP0,
                        crate::direct_helpers::JVMTI_ALLOC_EVENT_BITS as i32,
                    );
                    self.masm
                        .emit_raw(|e| e.and_w(TargetRegs::IP1, TargetRegs::IP1, TargetRegs::IP0));
                    self.masm.cbnz_w(TargetRegs::IP1, framed_lbl);
                }
                for &(state_addr, initialized) in &init_tests {
                    if b0_init_tests.contains(&(state_addr, initialized)) {
                        continue;
                    }
                    self.masm.mov_imm64(TargetRegs::IP0, state_addr as u64);
                    self.masm
                        .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
                    self.masm.cmp_imm32(TargetRegs::IP1, i32::from(initialized));
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);
                }
                let (guard_addr, expected) = cratonvm_types::layout_replace_guard(class_id);
                self.masm.mov_imm64(TargetRegs::IP0, guard_addr as u64);
                self.masm
                    .ldr_gp(GpMemWidth::W32U, TargetRegs::IP1, TargetRegs::IP0, 0);
                self.masm.cmp_imm64(TargetRegs::IP1, i64::from(expected));
                self.masm.b_cond(cratonvm_jit_aarch64::Cond::NE, framed_lbl);

                const _: () = assert!(MARK_WORD_OFFSET == 4);
                let hdr64 =
                    u64::from(class_id) | (u64::from(GC_FLAG_COMPACT | GC_FLAG_HEADER) << 56);
                let cursor_off = self.helpers.tlab_cursor_offset_in_thread as i32;
                let end_off = self.helpers.tlab_end_offset_in_thread as i32;
                self.masm
                    .ldr_gp(GpMemWidth::X64, SCRATCH0, Reg::X8, cursor_off);
                self.masm.add_imm64(SCRATCH0, SCRATCH0, 7);
                self.masm.emit_raw(|e| {
                    let _ = e.and_imm(SCRATCH0, SCRATCH0, !7u64);
                });
                self.masm
                    .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, Reg::X8, end_off);

                let emit_contiguous_alloc =
                    |masm: &mut A64Masm, objs: &[AllocObjSpec], ret_obj: usize| {
                        let span = objs.len() * total;
                        masm.add_imm64(SCRATCH1, SCRATCH0, span as i64);
                        masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
                        masm.b_cond(cratonvm_jit_aarch64::Cond::HI, framed_lbl);
                        masm.mov_imm64(TargetRegs::IP0, hdr64);
                        for (oi, spec) in objs.iter().enumerate() {
                            let base_off = oi * total;
                            masm.str_gp(
                                GpMemWidth::X64,
                                TargetRegs::IP0,
                                SCRATCH0,
                                base_off as i32,
                            );
                            let mut foff = 8usize;
                            while foff < total {
                                let has_ptr =
                                    spec.ptr_fields.iter().any(|&(po, _)| po as usize == foff);
                                let next_has_ptr = foff + 8 < total
                                    && spec
                                        .ptr_fields
                                        .iter()
                                        .any(|&(po, _)| po as usize == foff + 8);
                                if !has_ptr && foff + 16 <= total && !next_has_ptr {
                                    masm.stp_gp(XZR, XZR, SCRATCH0, (base_off + foff) as i32);
                                    foff += 16;
                                } else if !has_ptr {
                                    masm.str_gp(
                                        GpMemWidth::X64,
                                        XZR,
                                        SCRATCH0,
                                        (base_off + foff) as i32,
                                    );
                                    foff += 8;
                                } else {
                                    foff += 8;
                                }
                            }
                            for &(po, tgt_idx) in &spec.ptr_fields {
                                let tgt_off = (tgt_idx * total) as i64;
                                if tgt_off == 0 {
                                    masm.str_gp(
                                        GpMemWidth::X64,
                                        SCRATCH0,
                                        SCRATCH0,
                                        base_off as i32 + po,
                                    );
                                } else {
                                    masm.add_imm64(TargetRegs::IP1, SCRATCH0, tgt_off);
                                    masm.str_gp(
                                        GpMemWidth::X64,
                                        TargetRegs::IP1,
                                        SCRATCH0,
                                        base_off as i32 + po,
                                    );
                                }
                            }
                        }
                        masm.store_store_fence();
                        masm.str_gp(GpMemWidth::X64, SCRATCH1, Reg::X8, cursor_off);
                        let ret_off = (ret_obj * total) as i64;
                        if ret_off == 0 {
                            masm.mov_rr(Reg::X0, SCRATCH0);
                        } else {
                            masm.add_imm64(Reg::X0, SCRATCH0, ret_off);
                        }
                        masm.emit_raw(|e| e.ret(TargetRegs::LR));
                    };

                let single_spec = [AllocObjSpec {
                    ptr_fields: Vec::new(),
                }];
                if let (Some((off_a, off_b)), Some((_r_d, k, _, _, _))) =
                    (sym_bin_fields, subtrees.as_ref())
                {
                    let k = *k;
                    let d0_lbl = self.masm.new_label();
                    self.masm.cmp_imm_w_any(SCRATCH2, k);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::LE, d0_lbl);

                    // `k + 1 <= d <= k + 5` -> `rel = d - k` in `1..=5` (`M = (2 << rel) - 1` in `3..=63`).
                    self.masm.sub_imm_w_any(SCRATCH2, SCRATCH2, k);
                    if i64::from(k).unsigned_abs() > 0xFFF {
                        self.masm
                            .ldr_gp(GpMemWidth::X64, TargetRegs::IP0, Reg::X8, end_off);
                    }
                    self.masm.mov_imm32(TargetRegs::IP1, 1);
                    self.masm.emit_raw(|e| {
                        e.lsl(TargetRegs::IP1, TargetRegs::IP1, SCRATCH2);
                        e.lsl_imm(SCRATCH1, TargetRegs::IP1, 1);
                        e.sub_imm(SCRATCH1, SCRATCH1, 1, false);
                        e.sub_imm(SCRATCH2, TargetRegs::IP1, 1, false);
                    });
                    self.masm.mov_imm32(TargetRegs::IP1, total as i32);
                    self.masm.emit_raw(|e| {
                        e.mul(SCRATCH1, SCRATCH1, TargetRegs::IP1);
                        e.mul(SCRATCH2, SCRATCH2, TargetRegs::IP1);
                        e.add(SCRATCH1, SCRATCH0, SCRATCH1);
                    });
                    self.masm.cmp_rr(SCRATCH1, TargetRegs::IP0, false);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::HI, framed_lbl);

                    // TLAB capacity proven (`[SCRATCH0 .. SCRATCH1)`): root is at `SCRATCH0`.
                    self.masm.mov_rr(Reg::X0, SCRATCH0);
                    self.masm
                        .emit_raw(|e| e.add(SCRATCH2, SCRATCH0, SCRATCH2));

                    let has_dczva = self.masm.cpu_features().dczva_64;
                    let leaf_zeroed_lbl = self.masm.new_label();
                    let skip_dczva_lbl = self.masm.new_label();
                    // When `DCZID_EL0` advertises 64-byte `DC ZVA` and `span >= 192` (`d >= k + 3`),
                    // zero `[SCRATCH0 .. SCRATCH1)` via `DC ZVA` to allocate dirty L1D lines directly
                    // without DRAM Read-For-Ownership traffic!
                    if has_dczva {
                        self.masm
                            .emit_raw(|e| e.sub(TargetRegs::IP0, SCRATCH1, SCRATCH0));
                        self.masm.cmp_imm64(TargetRegs::IP0, 192);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::LO, skip_dczva_lbl);

                        let head_z_lbl = self.masm.new_label();
                        let head_done_lbl = self.masm.new_label();
                        let dc_loop_lbl = self.masm.new_label();
                        let dc_done_lbl = self.masm.new_label();
                        let tail_z_lbl = self.masm.new_label();
                        let tail_done_lbl = self.masm.new_label();

                        // `IP0 = first_cl = (SCRATCH0 + 63) & !63`, `IP1 = cur = SCRATCH0`.
                        self.masm.add_imm64(TargetRegs::IP0, SCRATCH0, 63);
                        self.masm.emit_raw(|e| {
                            let _ = e.and_imm(TargetRegs::IP0, TargetRegs::IP0, !63u64);
                        });
                        self.masm.mov_rr(TargetRegs::IP1, SCRATCH0);
                        self.masm.bind(head_z_lbl);
                        self.masm.cmp_rr(TargetRegs::IP1, TargetRegs::IP0, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::HS, head_done_lbl);
                        self.masm
                            .emit_raw(|e| e.str_post(XZR, TargetRegs::IP1, 8));
                        self.masm.b(head_z_lbl);
                        self.masm.bind(head_done_lbl);

                        // `IP1 = last_cl_end = SCRATCH1 & !63`; `DC ZVA` every 64B line `[IP0 .. IP1)`.
                        self.masm.emit_raw(|e| {
                            let _ = e.and_imm(TargetRegs::IP1, SCRATCH1, !63u64);
                        });
                        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::HS, dc_done_lbl);
                        self.masm.bind(dc_loop_lbl);
                        self.masm.emit_raw(|e| {
                            e.dc_zva(TargetRegs::IP0);
                            e.add_imm(TargetRegs::IP0, TargetRegs::IP0, 64, false);
                        });
                        self.masm.cmp_rr(TargetRegs::IP0, TargetRegs::IP1, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::LO, dc_loop_lbl);
                        self.masm.bind(dc_done_lbl);

                        // Zero tail `[IP0 .. SCRATCH1)` (`< 64` bytes, 8B-aligned).
                        self.masm.bind(tail_z_lbl);
                        self.masm.cmp_rr(TargetRegs::IP0, SCRATCH1, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::HS, tail_done_lbl);
                        self.masm
                            .emit_raw(|e| e.str_post(XZR, TargetRegs::IP0, 8));
                        self.masm.b(tail_z_lbl);
                        self.masm.bind(tail_done_lbl);
                    }
                    self.masm.bind(skip_dczva_lbl);

                    self.masm.mov_imm64(TargetRegs::IP0, hdr64);
                    self.masm
                        .add_imm64(TargetRegs::IP1, SCRATCH0, total as i64);

                    if total == 24 && off_a == 8 && off_b == 16 {
                        // Fast 128-bit `STP` internal-node emitter for canonical 24B binary-tree nodes:
                        // `internal_cnt = 2^(d - k) - 1` (`1, 3, 7, ..., 1023`, always odd = `1 + 2*m`!).
                        // Emit root node 0 (`24B`), then loop `m` times emitting 2 nodes (`48B` = 3 `STP`s)!
                        self.masm
                            .stp_gp(TargetRegs::IP0, TargetRegs::IP1, SCRATCH0, 0);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 16);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm.add_imm64(SCRATCH0, SCRATCH0, 24);

                        let int_done_lbl = self.masm.new_label();
                        let int_pair_loop = self.masm.new_label();
                        self.masm.cmp_rr(SCRATCH0, SCRATCH2, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::HS, int_done_lbl);

                        self.masm.bind(int_pair_loop);
                        // Node `2i+1` at `[SCRATCH0 + 0..24)` and Node `2i+2` at `[SCRATCH0 + 24..48)`.
                        // Use `Reg::X8`? NO — `X8` holds `JvmThread*` (`cursor_off` store at end)!
                        // Use `SCRATCH2`? NO — `SCRATCH2` is internal_end!
                        // With `IP0 = hdr64` and `IP1 = c0`:
                        // `[0..16) = (hdr64, c0)`: `STP IP0, IP1, [SCRATCH0, #0]`
                        // `IP1 += 24` (`c1`): `[16..32) = (c1, hdr64)`: `STP IP1, IP0, [SCRATCH0, #16]`
                        // `IP1 += 24` (`c2`): `STR IP1, [SCRATCH0, #32]`; `IP1 += 24` (`c3`): `STR IP1, [SCRATCH0, #40]`; `IP1 += 24`!
                        self.masm
                            .stp_gp(TargetRegs::IP0, TargetRegs::IP1, SCRATCH0, 0);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm
                            .stp_gp(TargetRegs::IP1, TargetRegs::IP0, SCRATCH0, 16);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 32);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, 40);
                        self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 24);
                        self.masm.add_imm64(SCRATCH0, SCRATCH0, 48);
                        self.masm.cmp_rr(SCRATCH0, SCRATCH2, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::LO, int_pair_loop);
                        self.masm.bind(int_done_lbl);

                        // `SCRATCH2` is now dead! Use `SCRATCH2 = SCRATCH1 - Reg::X0` (`span`) to see if `DC ZVA` ran!
                        if has_dczva {
                            self.masm
                                .emit_raw(|e| e.sub(SCRATCH2, SCRATCH1, Reg::X0));
                            self.masm.cmp_imm64(SCRATCH2, 192);
                            let non_dczva_leaf_lbl = self.masm.new_label();
                            self.masm
                                .b_cond(cratonvm_jit_aarch64::Cond::LO, non_dczva_leaf_lbl);
                            // `span >= 192` -> `leaf_cnt = 2^rel >= 8` (always divisible by 4!),
                            // and `left/right` are ALREADY zeroed by `DC ZVA`: write ONLY `hdr64`!
                            let dc_leaf_loop = self.masm.new_label();
                            self.masm.bind(dc_leaf_loop);
                            self.masm
                                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
                            self.masm
                                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 24);
                            self.masm
                                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 48);
                            self.masm
                                .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 72);
                            self.masm.add_imm64(SCRATCH0, SCRATCH0, 96);
                            self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
                            self.masm
                                .b_cond(cratonvm_jit_aarch64::Cond::LO, dc_leaf_loop);
                            self.masm.b(leaf_zeroed_lbl);
                            self.masm.bind(non_dczva_leaf_lbl);
                        }

                        // Aligned 3x `STP` per 2 leaves (`48B`): `[0]=(hdr,0)`, `[16]=(0,hdr)`, `[32]=(0,0)`!
                        let leaf_pair_24 = self.masm.new_label();
                        self.masm.bind(leaf_pair_24);
                        self.masm.stp_gp(TargetRegs::IP0, XZR, SCRATCH0, 0);
                        self.masm.stp_gp(XZR, TargetRegs::IP0, SCRATCH0, 16);
                        self.masm.stp_gp(XZR, XZR, SCRATCH0, 32);
                        self.masm.add_imm64(SCRATCH0, SCRATCH0, 48);
                        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::LO, leaf_pair_24);
                    } else {
                        let internal_loop = self.masm.new_label();
                        self.masm.bind(internal_loop);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP0, SCRATCH0, 0);
                        let mut foff = 8usize;
                        while foff < total {
                            let is_ab = foff == off_a as usize || foff == off_b as usize;
                            let next_is_ab = foff + 8 < total
                                && (foff + 8 == off_a as usize || foff + 8 == off_b as usize);
                            if !is_ab && foff + 16 <= total && !next_is_ab {
                                self.masm.stp_gp(XZR, XZR, SCRATCH0, foff as i32);
                                foff += 16;
                            } else if !is_ab {
                                self.masm
                                    .str_gp(GpMemWidth::X64, XZR, SCRATCH0, foff as i32);
                                foff += 8;
                            } else {
                                foff += 8;
                            }
                        }
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, off_a);
                        self.masm
                            .add_imm64(TargetRegs::IP1, TargetRegs::IP1, total as i64);
                        self.masm
                            .str_gp(GpMemWidth::X64, TargetRegs::IP1, SCRATCH0, off_b);
                        self.masm
                            .add_imm64(TargetRegs::IP1, TargetRegs::IP1, total as i64);
                        self.masm.add_imm64(SCRATCH0, SCRATCH0, total as i64);
                        self.masm.cmp_rr(SCRATCH0, SCRATCH2, false);
                        self.masm
                            .b_cond(cratonvm_jit_aarch64::Cond::LO, internal_loop);

                        // `leaf_cnt = 2^(d - k)` (`>= 2`, always even!): unrolled 2x leaf loop!
                        let leaf_loop = self.masm.new_label();
                        self.masm.bind(leaf_loop);
                        for pair_idx in 0..2usize {
                            let base_off = pair_idx * total;
                            self.masm.str_gp(
                                GpMemWidth::X64,
                                TargetRegs::IP0,
                                SCRATCH0,
                                base_off as i32,
                            );
                            let mut l_off = 8usize;
                            while l_off + 16 <= total {
                                self.masm
                                    .stp_gp(XZR, XZR, SCRATCH0, (base_off + l_off) as i32);
                                l_off += 16;
                            }
                            while l_off < total {
                                self.masm.str_gp(
                                    GpMemWidth::X64,
                                    XZR,
                                    SCRATCH0,
                                    (base_off + l_off) as i32,
                                );
                                l_off += 8;
                            }
                        }
                        self.masm
                            .add_imm64(SCRATCH0, SCRATCH0, (2 * total) as i64);
                        self.masm.cmp_rr(SCRATCH0, SCRATCH1, false);
                        self.masm.b_cond(cratonvm_jit_aarch64::Cond::LO, leaf_loop);
                    }
                    self.masm.bind(leaf_zeroed_lbl);

                    self.masm.store_store_fence();
                    self.masm
                        .str_gp(GpMemWidth::X64, SCRATCH1, Reg::X8, cursor_off);
                    self.masm.emit_raw(|e| e.ret(TargetRegs::LR));

                    self.masm.bind(d0_lbl);
                    emit_contiguous_alloc(&mut self.masm, &single_spec, 0);
                } else if let Some((_r_d, k, sub1, sub2_opt, sub3_opt)) = subtrees {
                    let d0_lbl = self.masm.new_label();
                    self.masm.cmp_imm_w_any(SCRATCH2, k);
                    self.masm.b_cond(cratonvm_jit_aarch64::Cond::LE, d0_lbl);
                    if let Some(sub2) = sub2_opt {
                        let d1_lbl = self.masm.new_label();
                        self.masm.cmp_imm_w_any(SCRATCH2, k + 1);
                        self.masm.b_cond(cratonvm_jit_aarch64::Cond::EQ, d1_lbl);
                        if let Some(sub3) = sub3_opt {
                            let d2_lbl = self.masm.new_label();
                            self.masm.cmp_imm_w_any(SCRATCH2, k + 2);
                            self.masm.b_cond(cratonvm_jit_aarch64::Cond::EQ, d2_lbl);
                            emit_contiguous_alloc(&mut self.masm, &sub3.objs, sub3.ret_obj);
                            self.masm.bind(d2_lbl);
                            emit_contiguous_alloc(&mut self.masm, &sub2.objs, sub2.ret_obj);
                        } else {
                            emit_contiguous_alloc(&mut self.masm, &sub2.objs, sub2.ret_obj);
                        }
                        self.masm.bind(d1_lbl);
                        emit_contiguous_alloc(&mut self.masm, &sub1.objs, sub1.ret_obj);
                    } else {
                        emit_contiguous_alloc(&mut self.masm, &sub1.objs, sub1.ret_obj);
                    }
                    self.masm.bind(d0_lbl);
                    emit_contiguous_alloc(&mut self.masm, &single_spec, 0);
                } else {
                    emit_contiguous_alloc(&mut self.masm, &single_spec, 0);
                }
            }
        }

        if let Some((seed_x8_lbl, have_x8_lbl)) = pending_x8_seed {
            self.masm.bind(seed_x8_lbl);
            if let Some(tls_disp) = crate::x64::jit_thread_tls_disp_a64() {
                self.masm.emit_raw(|e| e.mrs_tpidr_el0(TargetRegs::IP0));
                self.masm
                    .add_imm64(TargetRegs::IP0, TargetRegs::IP0, tls_disp as i64);
                self.masm
                    .ldr_gp(GpMemWidth::X64, Reg::X8, TargetRegs::IP0, 0);
                self.masm.cbnz(Reg::X8, have_x8_lbl);
            }
            self.masm.emit_raw(|e| {
                let _ = e.stp_pre(
                    TargetRegs::FP,
                    TargetRegs::LR,
                    cratonvm_jit_aarch64::SP,
                    -48,
                );
                e.add_imm(TargetRegs::FP, cratonvm_jit_aarch64::SP, 0, false);
                let _ = e.stp(Reg::X0, Reg::X1, cratonvm_jit_aarch64::SP, 16);
                let _ = e.str_imm(SCRATCH2, cratonvm_jit_aarch64::SP, 32);
            });
            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.get_current_thread as u64);
            self.masm.call_reg(TargetRegs::IP0);
            self.masm.mov_rr(Reg::X8, Reg::X0);
            self.masm.emit_raw(|e| {
                let _ = e.ldr_imm(SCRATCH2, cratonvm_jit_aarch64::SP, 32);
                let _ = e.ldp(Reg::X0, Reg::X1, cratonvm_jit_aarch64::SP, 16);
                let _ = e.ldp_post(
                    TargetRegs::FP,
                    TargetRegs::LR,
                    cratonvm_jit_aarch64::SP,
                    48,
                );
            });
            self.masm.cbnz(Reg::X8, have_x8_lbl);
        }

        self.masm.bind(framed_lbl);
        self.layout_epoch_checked_in_block = false;
    }

    fn eval_trace_int(
        &self,
        nid: NodeId,
        p_d: Option<(u16, i32)>,
        int_phis: &HashMap<NodeId, i32>,
        ref_vals: &HashMap<NodeId, Option<usize>>,
        depth_rem: u8,
    ) -> Option<i32> {
        if depth_rem == 0 {
            return None;
        }
        if let Some(&v) = int_phis.get(&nid) {
            return Some(v);
        }
        let n = self.graph.nodes.get(nid as usize)?;
        match n.op {
            Op::Const(c) if matches!(n.ty, IrType::Int | IrType::Long) => Some(c as i32),
            Op::Param(p) if n.ty == IrType::Int && p_d.map(|x| x.0) == Some(p) => {
                p_d.map(|x| x.1)
            }
            Op::Add if n.ty == IrType::Int && n.inputs.len() == 2 => {
                let a = self.eval_trace_int(n.inputs[0], p_d, int_phis, ref_vals, depth_rem - 1)?;
                let b = self.eval_trace_int(n.inputs[1], p_d, int_phis, ref_vals, depth_rem - 1)?;
                Some(a.wrapping_add(b))
            }
            Op::Sub if n.ty == IrType::Int && n.inputs.len() == 2 => {
                let a = self.eval_trace_int(n.inputs[0], p_d, int_phis, ref_vals, depth_rem - 1)?;
                let b = self.eval_trace_int(n.inputs[1], p_d, int_phis, ref_vals, depth_rem - 1)?;
                Some(a.wrapping_sub(b))
            }
            Op::Cmp(op) if n.inputs.len() == 2 => {
                let lhs_ty = self.graph.nodes.get(n.inputs[0] as usize)?.ty;
                if lhs_ty == IrType::Ref {
                    let ra = self.eval_trace_ref(n.inputs[0], ref_vals)?;
                    let rb = self.eval_trace_ref(n.inputs[1], ref_vals)?;
                    match op {
                        crate::ir::CmpOp::Eq => Some(i32::from(ra == rb)),
                        crate::ir::CmpOp::Ne => Some(i32::from(ra != rb)),
                        _ => None,
                    }
                } else if lhs_ty == IrType::Int {
                    let a =
                        self.eval_trace_int(n.inputs[0], p_d, int_phis, ref_vals, depth_rem - 1)?;
                    let b =
                        self.eval_trace_int(n.inputs[1], p_d, int_phis, ref_vals, depth_rem - 1)?;
                    let r = match op {
                        crate::ir::CmpOp::Eq => a == b,
                        crate::ir::CmpOp::Ne => a != b,
                        crate::ir::CmpOp::Lt => a < b,
                        crate::ir::CmpOp::Le => a <= b,
                        crate::ir::CmpOp::Gt => a > b,
                        crate::ir::CmpOp::Ge => a >= b,
                    };
                    Some(i32::from(r))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn eval_trace_ref(
        &self,
        nid: NodeId,
        ref_vals: &HashMap<NodeId, Option<usize>>,
    ) -> Option<Option<usize>> {
        if let Some(&v) = ref_vals.get(&nid) {
            return Some(v);
        }
        let n = self.graph.nodes.get(nid as usize)?;
        match n.op {
            Op::Const(0) if n.ty == IrType::Ref => Some(None),
            _ => None,
        }
    }

    fn resolve_trace_pred_slot(
        &self,
        from_block: usize,
        via_ctrl: Option<NodeId>,
        to_block: usize,
    ) -> Option<usize> {
        let merge_ctrl = self.schedule.blocks.get(to_block)?.ctrl;
        let merge_node = self.graph.nodes.get(merge_ctrl as usize)?;
        let from_blk_ctrl = self.schedule.blocks.get(from_block)?.ctrl;
        via_ctrl
            .and_then(|vc| merge_node.inputs.iter().position(|&c| c == vc))
            .or_else(|| merge_node.inputs.iter().position(|&c| c == from_blk_ctrl))
            .or_else(|| {
                merge_node.inputs.iter().position(|&c| {
                    resolve_pred_block(self.graph, self.schedule, &self.ctrl_to_block, c)
                        == Some(from_block)
                })
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn trace_const_alloc_subtree(
        &self,
        start_block: usize,
        start_proj: NodeId,
        p_d: u16,
        leaf_k: i32,
        d_val: i32,
        class_id: u32,
        num_fields: usize,
        total: usize,
        sub1_plan: Option<&AllocSubtreePlan>,
        init_tests: &mut Vec<(usize, u8)>,
    ) -> Option<AllocSubtreePlan> {
        use crate::ir::MemKind;
        let mut objs: Vec<AllocObjSpec> = Vec::new();
        let mut int_phis: HashMap<NodeId, i32> = HashMap::new();
        let mut ref_vals: HashMap<NodeId, Option<usize>> = HashMap::new();
        let mut prev_block = 0usize;
        let mut prev_ctrl = Some(start_proj);
        let mut cur_block = start_block;

        for _step in 0..96 {
            let blk = self.schedule.blocks.get(cur_block)?;
            let phis = self.block_phis.get(cur_block)?;
            if !phis.is_empty() {
                let k = self.resolve_trace_pred_slot(prev_block, prev_ctrl, cur_block)?;
                let mut next_ints = Vec::new();
                let mut next_refs = Vec::new();
                for &phi_id in phis {
                    let pnode = self.graph.nodes.get(phi_id as usize)?;
                    let &src_id = pnode.inputs.get(1 + k)?;
                    match pnode.ty {
                        IrType::Memory => {}
                        IrType::Int => {
                            let v = self.eval_trace_int(
                                src_id,
                                Some((p_d, d_val)),
                                &int_phis,
                                &ref_vals,
                                16,
                            )?;
                            next_ints.push((phi_id, v));
                        }
                        IrType::Ref => {
                            let v = self.eval_trace_ref(src_id, &ref_vals)?;
                            next_refs.push((phi_id, v));
                        }
                        _ => return None,
                    }
                }
                for (id, v) in next_ints {
                    int_phis.insert(id, v);
                }
                for (id, v) in next_refs {
                    ref_vals.insert(id, v);
                }
            }

            for &nid in &blk.nodes {
                let n = self.graph.nodes.get(nid as usize)?;
                match n.op {
                    Op::Dead
                    | Op::Phi
                    | Op::Const(_)
                    | Op::Param(_)
                    | Op::Add
                    | Op::Sub
                    | Op::Cmp(_)
                    | Op::KeepAlive => {}
                    Op::ClassInitTest {
                        state_addr,
                        initialized,
                    } => {
                        if state_addr == 0 {
                            return None;
                        }
                        if !init_tests.contains(&(state_addr, initialized)) {
                            init_tests.push((state_addr, initialized));
                        }
                    }
                    Op::ExactClassIs { class_id: ec } => {
                        let &inp = n.inputs.first()?;
                        if ec != class_id
                            || !self
                                .eval_trace_ref(inp, &ref_vals)
                                .is_some_and(|v| v.is_some())
                        {
                            return None;
                        }
                    }
                    Op::Guard { .. } => {
                        let &gc = n.inputs.get(1)?;
                        let ok = match self.graph.nodes.get(gc as usize).map(|gn| &gn.op) {
                            Some(&Op::ClassInitTest { state_addr, .. }) => state_addr != 0,
                            Some(&Op::ExactClassIs { class_id: ec }) => ec == class_id,
                            _ => {
                                self.eval_trace_ref(gc, &ref_vals)
                                    .is_some_and(|v| v.is_some())
                                    || self
                                        .eval_trace_int(
                                            gc,
                                            Some((p_d, d_val)),
                                            &int_phis,
                                            &ref_vals,
                                            16,
                                        )
                                        .is_some_and(|v| v != 0)
                            }
                        };
                        if !ok {
                            return None;
                        }
                    }
                    Op::New {
                        class_id: cid,
                        num_fields: nf,
                    } => {
                        if cid != class_id || nf != num_fields || objs.len() >= 16 {
                            return None;
                        }
                        let idx = objs.len();
                        if (idx + 1) * total > 512 {
                            return None;
                        }
                        objs.push(AllocObjSpec {
                            ptr_fields: Vec::new(),
                        });
                        ref_vals.insert(nid, Some(idx));
                    }
                    Op::Call { info_ptr } => {
                        // Inductive self-call to the already-proven `arg_d <= leaf_k` base case
                        // (or `arg_d == leaf_k + 1` using `sub1_plan`)!
                        let is_self = (info_ptr != 0 && {
                            // SAFETY: non-zero `info_ptr` in `Op::Call` names a `JitInvokeInfo` owned by the compile request.
                            unsafe { (&*(info_ptr as *const crate::JitInvokeInfo)).invoke_kind == 4 }
                        }) || self
                            .direct_calls
                            .get(&info_ptr)
                            .is_some_and(|&(_, flag)| flag);
                        if n.ty != IrType::Ref || n.inputs.len() != 3 || !is_self {
                            return None;
                        }
                        let arg_d = self.eval_trace_int(
                            n.inputs[2],
                            Some((p_d, d_val)),
                            &int_phis,
                            &ref_vals,
                            16,
                        )?;
                        if arg_d <= leaf_k {
                            if objs.len() >= 16 {
                                return None;
                            }
                            let idx = objs.len();
                            if (idx + 1) * total > 512 {
                                return None;
                            }
                            objs.push(AllocObjSpec {
                                ptr_fields: Vec::new(),
                            });
                            ref_vals.insert(nid, Some(idx));
                        } else if arg_d == leaf_k + 1 {
                            let s1 = sub1_plan?;
                            let base = objs.len();
                            let new_len = base + s1.objs.len();
                            if new_len > 16 || new_len * total > 512 {
                                return None;
                            }
                            for spec in &s1.objs {
                                objs.push(AllocObjSpec {
                                    ptr_fields: spec
                                        .ptr_fields
                                        .iter()
                                        .map(|&(po, tgt)| (po, base + tgt))
                                        .collect(),
                                });
                            }
                            ref_vals.insert(nid, Some(base + s1.ret_obj));
                        } else {
                            return None;
                        }
                    }
                    Op::Store(MemKind::Ref) => {
                        if n.is_volatile_access() || n.inputs.len() < 5 {
                            return None;
                        }
                        let Some(base_idx) = self.eval_trace_ref(n.inputs[2], &ref_vals)? else {
                            return None;
                        };
                        let c_off = if let Some((off, true, _)) =
                            self.resolve_compact_row(nid, n.inputs[3], n.bytecode_pc, true)
                        {
                            off
                        } else if cratonvm_types::compact_ref_fields_enabled() {
                            let fidx = self
                                .const_i64(n.inputs[3])
                                .filter(|&i| (0..4096).contains(&i))?
                                as usize;
                            let (disp, storage) =
                                cratonvm_types::compact_field_disp_storage(class_id, fidx)?;
                            if !storage.is_reference() || storage.size_runtime() != 8 {
                                return None;
                            }
                            u32::try_from(disp).ok()?
                        } else {
                            return None;
                        };
                        let coff_u = c_off as usize;
                        if coff_u < 8 || coff_u + 8 > total || coff_u % 8 != 0 {
                            return None;
                        }
                        let val_ref = self.eval_trace_ref(n.inputs[4], &ref_vals)?;
                        let spec = objs.get_mut(base_idx)?;
                        spec.ptr_fields.retain(|&(po, _)| po != c_off as i32);
                        if let Some(tgt_idx) = val_ref {
                            if tgt_idx == base_idx {
                                return None;
                            }
                            spec.ptr_fields.push((c_off as i32, tgt_idx));
                        }
                    }
                    _ => return None,
                }
            }

            match blk.terminator {
                None => {
                    if blk.successors.len() != 1 {
                        return None;
                    }
                    prev_block = cur_block;
                    prev_ctrl = None;
                    cur_block = blk.successors[0];
                }
                Some(t_id) => {
                    let tn = self.graph.nodes.get(t_id as usize)?;
                    match tn.op {
                        Op::If => {
                            let &cond_id = tn.inputs.get(1)?;
                            let cv = self.eval_trace_int(
                                cond_id,
                                Some((p_d, d_val)),
                                &int_phis,
                                &ref_vals,
                                16,
                            )?;
                            let ((tp, ts), (fp, fs)) = self.resolve_if_targets(t_id, cur_block)?;
                            prev_block = cur_block;
                            if cv != 0 {
                                prev_ctrl = Some(tp);
                                cur_block = ts;
                            } else {
                                prev_ctrl = Some(fp);
                                cur_block = fs;
                            }
                        }
                        Op::Return => {
                            let &rv = tn.inputs.get(1)?;
                            let Some(ret_obj) = self.eval_trace_ref(rv, &ref_vals)? else {
                                return None;
                            };
                            if objs.is_empty() || ret_obj >= objs.len() {
                                return None;
                            }
                            return Some(AllocSubtreePlan { objs, ret_obj });
                        }
                        _ => return None,
                    }
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn trace_const_tree_reducer(
        &self,
        start_block: usize,
        start_proj: NodeId,
        p_recv: u16,
        lid: NodeId,
        node_cid: u32,
        c_off_l: i32,
        leaf_ret: i32,
        internal_mask: u8,
        init_tests: &mut Vec<(usize, u8)>,
    ) -> Option<(i32, i32)> {
        use crate::ir::MemKind;
        if (internal_mask & 1) == 0 || (internal_mask & !0b111) != 0 {
            return None;
        }
        let is_internal_node =
            |idx: usize| -> bool { idx < 3 && ((internal_mask >> idx) & 1) != 0 };
        let mut c_off_r_opt: Option<i32> = None;
        let mut int_phis: HashMap<NodeId, i32> = HashMap::new();
        let mut ref_vals: HashMap<NodeId, Option<usize>> = HashMap::new();
        for (nid, n) in self.graph.nodes.iter().enumerate() {
            if n.op == Op::Param(p_recv) && n.ty == IrType::Ref {
                ref_vals.insert(nid as NodeId, Some(0));
            }
        }
        ref_vals.insert(lid, Some(1));

        let mut prev_block = 0usize;
        let mut prev_ctrl = Some(start_proj);
        let mut cur_block = start_block;

        for _step in 0..96 {
            let blk = self.schedule.blocks.get(cur_block)?;
            let phis = self.block_phis.get(cur_block)?;
            if !phis.is_empty() {
                let k = self.resolve_trace_pred_slot(prev_block, prev_ctrl, cur_block)?;
                let mut next_ints = Vec::new();
                let mut next_refs = Vec::new();
                for &phi_id in phis {
                    let pnode = self.graph.nodes.get(phi_id as usize)?;
                    let &src_id = pnode.inputs.get(1 + k)?;
                    match pnode.ty {
                        IrType::Memory => {}
                        IrType::Int => {
                            let v = self.eval_trace_int(src_id, None, &int_phis, &ref_vals, 16)?;
                            next_ints.push((phi_id, v));
                        }
                        IrType::Ref => {
                            let v = self.eval_trace_ref(src_id, &ref_vals)?;
                            next_refs.push((phi_id, v));
                        }
                        _ => return None,
                    }
                }
                for (id, v) in next_ints {
                    int_phis.insert(id, v);
                }
                for (id, v) in next_refs {
                    ref_vals.insert(id, v);
                }
            }

            for &nid in &blk.nodes {
                let n = self.graph.nodes.get(nid as usize)?;
                match n.op {
                    Op::Dead
                    | Op::Phi
                    | Op::Const(_)
                    | Op::Param(_)
                    | Op::Add
                    | Op::Sub
                    | Op::Cmp(_)
                    | Op::KeepAlive => {}
                    Op::ClassInitTest {
                        state_addr,
                        initialized,
                    } => {
                        if state_addr == 0 {
                            return None;
                        }
                        if !init_tests.contains(&(state_addr, initialized)) {
                            init_tests.push((state_addr, initialized));
                        }
                    }
                    Op::ExactClassIs { class_id: ec } => {
                        let &inp = n.inputs.first()?;
                        if ec != node_cid
                            || !self
                                .eval_trace_ref(inp, &ref_vals)
                                .is_some_and(|v| v.is_some())
                        {
                            return None;
                        }
                    }
                    Op::Guard { .. } => {
                        let &gc = n.inputs.get(1)?;
                        let ok = match self.graph.nodes.get(gc as usize).map(|gn| &gn.op) {
                            Some(&Op::ClassInitTest { state_addr, .. }) => state_addr != 0,
                            Some(&Op::ExactClassIs { class_id: ec }) => ec == node_cid,
                            _ => {
                                self.eval_trace_ref(gc, &ref_vals)
                                    .is_some_and(|v| v.is_some())
                                    || self
                                        .eval_trace_int(gc, None, &int_phis, &ref_vals, 16)
                                        .is_some_and(|v| v != 0)
                            }
                        };
                        if !ok {
                            return None;
                        }
                    }
                    Op::Load(MemKind::Ref) => {
                        if n.is_volatile_access() || n.inputs.len() < 4 {
                            return None;
                        }
                        let Some(base_idx) = self.eval_trace_ref(n.inputs[2], &ref_vals)? else {
                            return None;
                        };
                        let c_off_u = if let Some((off, true, _)) =
                            self.resolve_compact_row(nid, n.inputs[3], n.bytecode_pc, true)
                        {
                            off
                        } else if cratonvm_types::compact_ref_fields_enabled() {
                            let fidx = self
                                .const_i64(n.inputs[3])
                                .filter(|&i| (0..4096).contains(&i))?
                                as usize;
                            let (disp, storage) =
                                cratonvm_types::compact_field_disp_storage(node_cid, fidx)?;
                            if !storage.is_reference() || storage.size_runtime() != 8 {
                                return None;
                            }
                            u32::try_from(disp).ok()?
                        } else {
                            return None;
                        };
                        if c_off_u == 0 || c_off_u > 32760 {
                            return None;
                        }
                        if let Some(&dc) = self.graph.field_decl_class.get(&nid) {
                            if dc != node_cid {
                                return None;
                            }
                        }
                        let c_off = c_off_u as i32;
                        let child_val = if c_off == c_off_l {
                            if is_internal_node(base_idx) {
                                Some(2 * base_idx + 1)
                            } else {
                                None
                            }
                        } else {
                            if !is_internal_node(base_idx) {
                                return None;
                            }
                            if let Some(prev_r) = c_off_r_opt {
                                if prev_r != c_off {
                                    return None;
                                }
                            } else {
                                c_off_r_opt = Some(c_off);
                            }
                            Some(2 * base_idx + 2)
                        };
                        ref_vals.insert(nid, child_val);
                    }
                    Op::Call { info_ptr } => {
                        // Inductive self-call on a proven leaf node (`!is_internal_node(arg_idx)`,
                        // whose `.left` is `null`) evaluates to `leaf_ret`!
                        let is_self = (info_ptr != 0 && {
                            // SAFETY: non-zero `info_ptr` in `Op::Call` names a `JitInvokeInfo` owned by the compile request.
                            unsafe { (&*(info_ptr as *const crate::JitInvokeInfo)).invoke_kind == 4 }
                        }) || self
                            .direct_calls
                            .get(&info_ptr)
                            .is_some_and(|&(_, flag)| flag);
                        if n.ty != IrType::Int || n.inputs.len() != 3 || !is_self {
                            return None;
                        }
                        let Some(arg_idx) = self.eval_trace_ref(n.inputs[2], &ref_vals)? else {
                            return None;
                        };
                        if is_internal_node(arg_idx) {
                            return None;
                        }
                        int_phis.insert(nid, leaf_ret);
                    }
                    _ => return None,
                }
            }

            match blk.terminator {
                None => {
                    if blk.successors.len() != 1 {
                        return None;
                    }
                    prev_block = cur_block;
                    prev_ctrl = None;
                    cur_block = blk.successors[0];
                }
                Some(t_id) => {
                    let tn = self.graph.nodes.get(t_id as usize)?;
                    match tn.op {
                        Op::If => {
                            let &cond_id = tn.inputs.get(1)?;
                            let cv =
                                self.eval_trace_int(cond_id, None, &int_phis, &ref_vals, 16)?;
                            let ((tp, ts), (fp, fs)) = self.resolve_if_targets(t_id, cur_block)?;
                            prev_block = cur_block;
                            if cv != 0 {
                                prev_ctrl = Some(tp);
                                cur_block = ts;
                            } else {
                                prev_ctrl = Some(fp);
                                cur_block = fs;
                            }
                        }
                        Op::Return => {
                            let &rv = tn.inputs.get(1)?;
                            let ret_int =
                                self.eval_trace_int(rv, None, &int_phis, &ref_vals, 16)?;
                            let c_off_r = c_off_r_opt?;
                            return Some((c_off_r, ret_int));
                        }
                        _ => return None,
                    }
                }
            }
        }
        None
    }

    fn emit_method_entry(&mut self) {
        self.emit_common_frame_setup(false);
        // Once-per-entry stack-floor guard for self-recursive methods (replaces
        // repeating the 7-instruction check before every spliced recursive `BL` leaf!).
        if self.alloc.has_self_call && !self.is_synchronized_body {
            self.emit_entry_self_call_stack_check();
        }
        // Cooperative method-entry safepoint poll (fast path `LDRB; CBZ` clobbers only `IP0`/`IP1`!).
        if self.alloc.has_safepoints
            && self.helpers.safepoint_flag_addr != 0
            && self.helpers.safepoint_slow_path != 0
        {
            self.emit_cooperative_poll_at_pos(1, 0, None);
        }
    }

    fn emit_entry_self_call_stack_check(&mut self) {
        if self.helpers.self_call_stack_guard == 0 {
            return;
        }
        let stack_ok = self.masm.new_label();
        let slow_guard = self.masm.new_label();
        if self.alloc.uses_thread_reg && self.helpers.jit_stack_floor_offset_in_thread != 0 {
            self.masm.cbz(THREAD_REG, stack_ok);
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH0,
                THREAD_REG,
                self.helpers.jit_stack_floor_offset_in_thread as i32,
            );
            self.masm.cbz(SCRATCH0, stack_ok);
            self.masm.mov_from_sp(SCRATCH1);
            self.masm.cmp_rr(SCRATCH1, SCRATCH0, false);
            self.masm.b_cond(cratonvm_jit_aarch64::Cond::HI, stack_ok);
        } else {
            self.masm.b(slow_guard);
        }

        self.masm.bind(slow_guard);
        let live_nodes = self.alloc.live_at_poll(1);
        let (saved_regs, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);
        if self.alloc.needs_context && self.alloc.context_slot_off > 0 {
            self.masm.ldr_gp(
                GpMemWidth::X64,
                Reg::X0,
                TargetRegs::FP,
                -self.alloc.context_slot_off,
            );
        } else {
            self.masm.mov_imm64(Reg::X0, 0);
        }
        self.masm.mov_imm64(Reg::X1, 0);
        let sp_id = self.alloc_sp_id();
        self.emit_stamp_sp_id(sp_id);
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.self_call_stack_guard as u64);
        self.masm.call_reg(TargetRegs::IP0);
        let marker = self.masm.new_pc_marker();
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci: 0,
            frame_slot_offsets: ref_slots,
            is_call_return: true,
        });
        self.masm.mov_rr(SCRATCH2, Reg::X0);
        self.emit_restore_live_after_cold_call(&saved_regs);
        self.masm.cbz(SCRATCH2, stack_ok);
        self.emit_raise_call_exc_exit(Some(0));

        self.masm.bind(stack_ok);
    }

    pub(super) fn note_call_exc_exit(&mut self, pc: Option<usize>) {
        let root_bci = self.root_bci_of(pc.unwrap_or(0));
        if !self.propagating_exit_holds_monitor && self.site_snapshot_may_hold_monitor(root_bci) {
            self.propagating_exit_holds_monitor = true;
        }
        self.call_exc_bcis.push(root_bci);
    }

    #[inline]
    pub(super) fn bci_is_protected(&self, root_bci: usize) -> bool {
        regalloc::bci_in_protected_ranges(root_bci, self.protected_ranges)
    }

    #[inline]
    pub(super) fn throw_stamp_word(&self, stamp: u64) -> u64 {
        crate::implicit_null::throw_stamp_with_owner(stamp as i64, self.graph.throw_stamp_token)
            as u64
    }

    fn site_snapshot_may_hold_monitor(&self, root_bci: usize) -> bool {
        self.graph
            .safepoints
            .iter()
            .filter(|s| !s.is_splice_state() && s.bci == root_bci)
            .any(|s| !s.monitors.is_empty() || s.monitor_elided_mask != 0)
    }

    /// The bci in the ROOT method's table: a pc inside a spliced callee's range
    /// maps to the call site that spliced it.
    pub(super) fn root_bci_of(&self, raw_bci: usize) -> usize {
        regalloc::root_bci_of_raw(raw_bci, self.spliced_ranges)
    }

    fn emit_loop_header_poll(&mut self, hdr_block: usize) {
        // Strip-mined inner header (`strip_mine.rs`): its outer loop already polls
        // once per strip (`LoopStripMiningIter = 1000`), so omit the inner poll when
        // every retreating latch into `hdr_block` is validated as strip-inner!
        let hdr_ctrl = self.schedule.blocks[hdr_block].ctrl;
        if self.graph.strip_mined_inner_headers.contains(&hdr_ctrl) {
            let mut has_back = false;
            let mut all_strip_inner = true;
            for &pred in &self.schedule.blocks[hdr_block].predecessors {
                if pred < self.schedule.blocks.len() && self.schedule.dom.dominates(hdr_block, pred)
                {
                    has_back = true;
                    if !crate::ir_optimize::latch_enters_only_strip_inner(
                        self.graph,
                        self.schedule,
                        pred,
                    ) {
                        all_strip_inner = false;
                        break;
                    }
                }
            }
            if has_back && all_strip_inner {
                return;
            }
        }
        if let Some(counter_base) = self.c1_counter_base {
            if crate::entry_counter::callee_promotion_enabled() {
                use crate::entry_counter::JitEntryCounter;
                let skip_be = self.masm.new_label();
                self.masm.mov_imm64(TargetRegs::IP0, counter_base);
                if crate::entry_counter::entry_trip_enabled() {
                    self.masm.ldr_gp(
                        GpMemWidth::B8U,
                        TargetRegs::IP1,
                        TargetRegs::IP0,
                        JitEntryCounter::TRIPPED_OFFSET,
                    );
                    self.masm.cbnz_w(TargetRegs::IP1, skip_be);
                }
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    JitEntryCounter::BACK_EDGE_OFFSET,
                );
                self.masm.add_imm64(TargetRegs::IP1, TargetRegs::IP1, 1);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP1,
                    TargetRegs::IP0,
                    JitEntryCounter::BACK_EDGE_OFFSET,
                );
                self.masm.bind(skip_be);
            }
        }
        if self.helpers.safepoint_flag_addr == 0 || self.helpers.safepoint_slow_path == 0 {
            return;
        }
        let hdr_pos = self.alloc.block_start[hdr_block] + 1;
        let ctrl = self.schedule.blocks[hdr_block].ctrl as usize;
        let bci_opt = self.graph.nodes.get(ctrl).and_then(|n| n.bytecode_pc);
        let mode_exit = bci_opt
            .filter(|&bci| {
                !matches!(self.poll_mode_exits, IrPollModeExits::Off)
                    && self.can_emit_mode_exit_at(hdr_block, bci)
            })
            .map(|bci| (bci, hdr_block));
        let poll_bci = bci_opt.map(|b| b as i32).unwrap_or(-1);
        self.emit_cooperative_poll_at_pos(hdr_pos, poll_bci, mode_exit);
    }

    /// Emit a cooperative safepoint poll:
    /// - Fast path: `MOV_IMM IP0, flag_addr; LDRB W17, [IP0]; CBZ W17, .skip`
    /// - Slow path: spills all live caller-saved GPRs/FPRs AND live `Ref` registers
    ///   to `[FP - safepoint_slot_of[v]]`, stamps `sp_id`, calls
    ///   `safepoint_slow_path(flag_addr, compile_id)`, records `OopMapEntry`,
    ///   reloads all saved registers, and if `mode_exit` is `Some` and verdict != 0,
    ///   branches to a cold `OsrExit` deopt pad!
    fn emit_cooperative_poll_at_pos(
        &mut self,
        poll_pos: usize,
        bci: i32,
        mode_exit: Option<(usize, usize)>,
    ) {
        let skip_lbl = self.masm.new_label();
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_flag_addr as u64);
        self.masm
            .ldr_gp(GpMemWidth::B8U, TargetRegs::IP1, TargetRegs::IP0, 0);
        if mode_exit.is_some() {
            // Mode-exit poll (`CompiledMethod::exit_poll_sites`, §6.4):
            // `CMP W17, #0; B.EQ .skip` so `arm_osr_profit_exit` / withdrawal
            // can atomically rewrite `B.EQ` (`cond=0`) to `B.VS` (`cond=6`).
            self.masm.cmp_imm32(TargetRegs::IP1, 0);
            let exit_marker = self.masm.new_pc_marker();
            self.pending_exit_poll_markers.push(exit_marker);
            self.masm.b_cond(cratonvm_jit_aarch64::Cond::EQ, skip_lbl);
        } else {
            self.masm.cbz_w(TargetRegs::IP1, skip_lbl);
        }

        // Cold taken safepoint branch!
        let live_nodes = self.alloc.live_at_poll(poll_pos);
        let (saved_regs, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);

        let sp_id = self.alloc_sp_id();
        self.emit_stamp_sp_id(sp_id);

        self.masm
            .mov_imm64(Reg::X0, self.helpers.safepoint_flag_addr as u64);
        let body_id = if mode_exit.is_some() {
            u64::from(self.compile_id_val)
        } else {
            0
        };
        self.masm.mov_imm64(Reg::X1, body_id);
        self.masm
            .mov_imm64(TargetRegs::IP0, self.helpers.safepoint_slow_path as u64);
        self.masm.call_reg(TargetRegs::IP0);
        let marker = self.masm.new_pc_marker();
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci,
            frame_slot_offsets: ref_slots,
            is_call_return: false,
        });

        // Preserve `X0` (the safepoint verdict) in `SCRATCH2` across register reloads!
        if mode_exit.is_some() {
            self.masm.mov_rr(SCRATCH2, Reg::X0);
        }
        self.emit_restore_live_after_cold_call(&saved_regs);

        if let Some((exit_bci, hdr_block)) = mode_exit {
            let pad = self.push_cold_deopt_at_header(
                exit_bci,
                hdr_block,
                DeoptReason::OsrExit,
                DeoptAction::Reinterpret,
            );
            self.masm.cbnz(SCRATCH2, pad);
        }

        self.masm.bind(skip_lbl);
    }

    #[inline]
    fn alloc_sp_id(&mut self) -> u32 {
        let id = self.next_sp_id;
        self.next_sp_id = self.next_sp_id.saturating_add(1);
        id
    }

    #[inline]
    fn emit_stamp_sp_id(&mut self, sp_id: u32) {
        if self.alloc.sp_id_slot_off > 0 {
            self.masm.mov_imm64(TargetRegs::IP0, u64::from(sp_id));
            self.masm.str_gp(
                GpMemWidth::X64,
                TargetRegs::IP0,
                TargetRegs::FP,
                -self.alloc.sp_id_slot_off,
            );
        }
    }

    /// Save live caller-saved GPRs/FPRs AND live `Ref` registers in `live_nodes`
    /// to their pre-assigned `safepoint_slot_of` frame words; return the list of
    /// `(NodeId, pos_off)` to restore after the call and the sorted `Vec<i16>` of
    /// `Ref` frame slot offsets for `OopMapEntry`.
    fn emit_save_live_for_cold_call(
        &mut self,
        live_nodes: &[NodeId],
    ) -> (Vec<(NodeId, i32)>, Vec<i16>) {
        let mut saved = Vec::new();
        let mut ref_slots = Vec::new();
        if self.alloc.self_lock_obj_off > 0 {
            if let Ok(off16) = i16::try_from(self.alloc.self_lock_obj_off) {
                ref_slots.push(off16);
            }
        }
        for &nid in live_nodes {
            let idx = nid as usize;
            let ty = self.graph.nodes[idx].ty;
            let is_ref = ty == IrType::Ref;
            match self.alloc.loc_of[idx] {
                PhysLoc::Spill(pos_off) => {
                    if is_ref {
                        if let Ok(off16) = i16::try_from(pos_off) {
                            ref_slots.push(off16);
                        }
                    }
                }
                PhysLoc::Gpr(r) => {
                    let needs_save = is_ref || is_caller_saved_gpr(r);
                    if needs_save {
                        if let Some(pos_off) = self.alloc.safepoint_slot_of[idx] {
                            self.masm
                                .str_gp(GpMemWidth::X64, r, TargetRegs::FP, -pos_off);
                            saved.push((nid, pos_off));
                            if is_ref {
                                if let Ok(off16) = i16::try_from(pos_off) {
                                    ref_slots.push(off16);
                                }
                            }
                        } else {
                            self.failed = true;
                        }
                    }
                }
                PhysLoc::Fpr(vr) => {
                    if is_caller_saved_fpr(vr) {
                        if let Some(pos_off) = self.alloc.safepoint_slot_of[idx] {
                            if ty == IrType::Float {
                                self.masm
                                    .str_fp(FpMemWidth::S32, vr, TargetRegs::FP, -pos_off);
                            } else {
                                self.masm
                                    .str_fp(FpMemWidth::D64, vr, TargetRegs::FP, -pos_off);
                            }
                            saved.push((nid, pos_off));
                        } else {
                            self.failed = true;
                        }
                    }
                }
                PhysLoc::None => {}
            }
        }
        ref_slots.sort_unstable();
        ref_slots.dedup();
        (saved, ref_slots)
    }

    fn emit_restore_live_after_cold_call(&mut self, saved: &[(NodeId, i32)]) {
        for &(nid, pos_off) in saved {
            let idx = nid as usize;
            let ty = self.graph.nodes[idx].ty;
            match self.alloc.loc_of[idx] {
                PhysLoc::Gpr(r) => {
                    let w = if ty == IrType::Int {
                        GpMemWidth::W32S
                    } else {
                        GpMemWidth::X64
                    };
                    self.masm.ldr_gp(w, r, TargetRegs::FP, -pos_off);
                }
                PhysLoc::Fpr(vr) => {
                    let w = if ty == IrType::Float {
                        FpMemWidth::S32
                    } else {
                        FpMemWidth::D64
                    };
                    self.masm.ldr_fp(w, vr, TargetRegs::FP, -pos_off);
                }
                _ => {}
            }
        }
    }

    /// Emit an unconditional C/Java call at `nid` (where `plan_allocation` already
    /// placed live-across values in callee-saved registers / spill slots, so only
    /// live `Ref` registers need spilling & reloading around the call!).
    fn merge_staged_call_arg_oops(&self, mut ref_slots: Vec<i16>) -> Vec<i16> {
        if !self.staged_ref_call_arg_offs.is_empty() {
            ref_slots.extend_from_slice(&self.staged_ref_call_arg_offs);
            ref_slots.sort_unstable();
            ref_slots.dedup();
        }
        ref_slots
    }

    pub(super) fn emit_unconditional_call_with_oop_map(
        &mut self,
        nid: NodeId,
        fn_addr: usize,
        republish_fp: bool,
    ) {
        self.emit_call_with_oop_map_impl(nid, fn_addr, republish_fp, false);
    }

    pub(super) fn emit_patchable_direct_call_with_oop_map(
        &mut self,
        nid: NodeId,
        fn_addr: usize,
        republish_fp: bool,
    ) {
        self.emit_call_with_oop_map_impl(nid, fn_addr, republish_fp, true);
    }

    fn emit_call_with_oop_map_impl(
        &mut self,
        nid: NodeId,
        fn_addr: usize,
        republish_fp: bool,
        patchable_direct: bool,
    ) {
        let call_pos = self.alloc.node_pos[nid as usize].unwrap_or(0);
        let live_nodes = self.alloc.live_across_call(call_pos);
        let (saved_refs, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);
        let ref_slots = self.merge_staged_call_arg_oops(ref_slots);
        let sp_id = self.alloc_sp_id();
        self.emit_stamp_sp_id(sp_id);

        if patchable_direct {
            self.masm
                .load_unique_literal64(TargetRegs::IP0, fn_addr as u64);
        } else {
            self.masm.mov_imm64(TargetRegs::IP0, fn_addr as u64);
        }
        self.masm.call_reg(TargetRegs::IP0);
        let marker = self.masm.new_pc_marker();
        let bci = self.graph.nodes[nid as usize]
            .bytecode_pc
            .map(|p| p as i32)
            .unwrap_or(-1);
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci,
            frame_slot_offsets: ref_slots,
            is_call_return: true,
        });

        self.emit_post_call_republish_and_restore(&saved_refs, republish_fp);
    }

    pub(super) fn emit_indirect_call_reg_with_oop_map(
        &mut self,
        nid: NodeId,
        target_reg: Reg,
        republish_fp: bool,
    ) {
        let call_pos = self.alloc.node_pos[nid as usize].unwrap_or(0);
        let live_nodes = self.alloc.live_across_call(call_pos);
        let (saved_refs, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);
        let ref_slots = self.merge_staged_call_arg_oops(ref_slots);
        let sp_id = self.alloc_sp_id();
        self.emit_stamp_sp_id(sp_id);

        self.masm.call_reg(target_reg);
        let marker = self.masm.new_pc_marker();
        let bci = self.graph.nodes[nid as usize]
            .bytecode_pc
            .map(|p| p as i32)
            .unwrap_or(-1);
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci,
            frame_slot_offsets: ref_slots,
            is_call_return: true,
        });

        self.emit_post_call_republish_and_restore(&saved_refs, republish_fp);
    }

    pub(super) fn emit_self_bl_with_oop_map(&mut self, nid: NodeId, republish_fp: bool) {
        let call_pos = self.alloc.node_pos[nid as usize].unwrap_or(0);
        let live_nodes = self.alloc.live_across_call(call_pos);
        let (saved_refs, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);
        let ref_slots = self.merge_staged_call_arg_oops(ref_slots);
        let sp_id = self.alloc_sp_id();
        if !self.alloc.body_has_no_refs || !ref_slots.is_empty() {
            self.emit_stamp_sp_id(sp_id);
        }

        if self.alloc.uses_thread_reg && self.helpers.get_current_thread != 0 {
            self.masm.mov_rr(Reg::X8, THREAD_REG);
        }
        self.masm.bl_label(self.self_inner_label);
        let marker = self.masm.new_pc_marker();
        let bci = self.graph.nodes[nid as usize]
            .bytecode_pc
            .map(|p| p as i32)
            .unwrap_or(-1);
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci,
            frame_slot_offsets: ref_slots,
            is_call_return: true,
        });

        self.emit_post_call_republish_and_restore(&saved_refs, republish_fp);
    }

    fn emit_post_call_republish_and_restore(
        &mut self,
        saved_refs: &[(NodeId, i32)],
        republish_fp: bool,
    ) {
        self.layout_epoch_checked_in_block = false;
        if republish_fp
            && self.alloc.has_safepoints
            && self.helpers.frame_record != 0
            && self.alloc.ret_save_slot_off > 0
        {
            let fp_slot_off = self.direct_helpers.jit_top_fp_slot_offset_in_thread;
            if self.alloc.uses_thread_reg
                && fp_slot_off != 0
                && fp_slot_off <= 32760
                && !crate::x64::verify_inline_frame_record_enabled()
            {
                let slow_fr = self.masm.new_label();
                let done_fr = self.masm.new_label();
                self.masm.cbz(THREAD_REG, slow_fr);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    THREAD_REG,
                    fp_slot_off as i32,
                );
                self.masm.cbz(TargetRegs::IP0, slow_fr);
                if self.compile_id_val != 0 {
                    self.masm
                        .mov_imm32(TargetRegs::IP1, self.compile_id_val as i32);
                    self.masm
                        .stp_gp(TargetRegs::FP, TargetRegs::IP1, TargetRegs::IP0, 0);
                } else {
                    self.masm
                        .stp_gp(TargetRegs::FP, XZR, TargetRegs::IP0, 0);
                }
                self.masm.b(done_fr);
                self.masm.bind(slow_fr);
                self.masm.str_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
                self.masm.mov_rr(Reg::X0, TargetRegs::FP);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.frame_record as u64);
                self.masm.call_reg(TargetRegs::IP0);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
                self.masm.str_gp(
                    GpMemWidth::X64,
                    XZR,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
                self.masm.bind(done_fr);
            } else {
                // Preserve `X0` in `[FP - ret_save_slot_off]` across `frame_record(FP)`
                // so `SP` remains fixed throughout the body (§6.1)!
                self.masm.str_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
                self.masm.mov_rr(Reg::X0, TargetRegs::FP);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.frame_record as u64);
                self.masm.call_reg(TargetRegs::IP0);
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    Reg::X0,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
                self.masm.str_gp(
                    GpMemWidth::X64,
                    XZR,
                    TargetRegs::FP,
                    -self.alloc.ret_save_slot_off,
                );
            }
        }
        self.emit_restore_live_after_cold_call(saved_refs);
    }

    /// Emit a helper call on a COLD / guarded branch of an inline operation (`nid`),
    /// saving and restoring ALL live caller-saved GPRs/FPRs as well as live `Ref`s!
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_guarded_helper_call(
        &mut self,
        nid: NodeId,
        fn_addr: usize,
        args: &[CopySrc],
        dst_reg: Option<Reg>,
        node_pc: Option<usize>,
        ret_ty: IrType,
        check_exc: bool,
    ) {
        if fn_addr == 0 {
            self.failed = true;
            return;
        }
        let call_pos = self.alloc.node_pos[nid as usize].unwrap_or(0);
        let live_nodes = self.alloc.live_before_and_at_call(call_pos);
        // 1. Save live caller-saved & Ref registers (including operands whose last use
        //    is `nid`) BEFORE marshalling `X0..X(k-1)`!
        let (saved_live, ref_slots) = self.emit_save_live_for_cold_call(&live_nodes);
        let ref_slots = self.merge_staged_call_arg_oops(ref_slots);

        // 2. Marshal helper arguments into `X0..X(k-1)`.
        let mut moves = Vec::with_capacity(args.len());
        for (i, &src) in args.iter().enumerate() {
            if let Some(r) = Reg::from_u8_gp(i as u8) {
                moves.push(ParallelMove {
                    dst: CopyLoc::Gpr(r),
                    src,
                });
            }
        }
        if !moves.is_empty() {
            self.masm.emit_parallel_moves(&moves);
        }

        // 3. Stamp `sp_id` and call helper!
        let sp_id = self.alloc_sp_id();
        self.emit_stamp_sp_id(sp_id);
        self.masm.mov_imm64(TargetRegs::IP0, fn_addr as u64);
        self.masm.call_reg(TargetRegs::IP0);
        let marker = self.masm.new_pc_marker();
        let bci = node_pc.map(|p| p as i32).unwrap_or(-1);
        self.pending_oop_maps.push(PendingOopMap {
            marker,
            sp_id,
            bci,
            frame_slot_offsets: ref_slots,
            is_call_return: true,
        });

        // 4. Preserve `X0` in `SCRATCH2`, disambiguate `Long`/`Double` `i64::MIN` via
        //    `dispatch_threw()` BEFORE restoring caller-saved registers (so `dispatch_threw()`
        //    cannot clobber restored caller-saved GPRs/FPRs!), then restore live registers
        //    (including post-GC relocated `Ref`s) before checking exception / writing `dst_reg`!
        self.masm.mov_rr(SCRATCH2, Reg::X0);
        let is_null_ref_alloc = ret_ty == IrType::Ref
            && (fn_addr == self.helpers.new_object
                || fn_addr == self.helpers.newarray
                || fn_addr == self.helpers.anewarray_object
                || fn_addr == self.helpers.zgc_note_tlab_object);
        if check_exc
            && !is_null_ref_alloc
            && matches!(ret_ty, IrType::Long | IrType::Double)
            && self.helpers.dispatch_threw != 0
        {
            let non_sentinel_lbl = self.masm.new_label();
            let done_exc_lbl = self.masm.new_label();
            let threw_lbl = self.masm.new_label();
            self.masm.mov_imm64(TargetRegs::IP0, i64::MIN as u64);
            self.masm.cmp_rr(SCRATCH2, TargetRegs::IP0, false);
            self.masm
                .b_cond(cratonvm_jit_aarch64::Cond::NE, non_sentinel_lbl);

            self.masm
                .mov_imm64(TargetRegs::IP0, self.helpers.dispatch_threw as u64);
            self.masm.call_reg(TargetRegs::IP0);
            self.masm.mov_rr(SCRATCH2, Reg::X0);
            self.emit_restore_live_after_cold_call(&saved_live);
            self.masm.cbnz_w(SCRATCH2, threw_lbl);
            self.masm.mov_imm64(SCRATCH2, i64::MIN as u64);
            self.masm.b(done_exc_lbl);

            self.masm.bind(threw_lbl);
            self.emit_raise_call_exc_exit(node_pc);

            self.masm.bind(non_sentinel_lbl);
            self.emit_restore_live_after_cold_call(&saved_live);
            self.masm.bind(done_exc_lbl);
        } else {
            self.emit_restore_live_after_cold_call(&saved_live);
            if check_exc {
                if is_null_ref_alloc {
                    self.emit_check_null_ref_exception(SCRATCH2, node_pc);
                } else {
                    self.emit_check_sentinel_exception(SCRATCH2, ret_ty, node_pc);
                }
            }
        }
        if let Some(dst) = dst_reg {
            if dst != SCRATCH2 {
                self.masm.mov_rr(dst, SCRATCH2);
            }
        }
    }

    pub(super) fn value_copy_src(&self, nid: NodeId) -> CopySrc {
        let idx = nid as usize;
        if let Some(node) = self.graph.nodes.get(idx) {
            match node.op {
                Op::Const(imm) => {
                    let v = if node.ty == IrType::Int {
                        i64::from(imm as i32)
                    } else {
                        imm
                    };
                    return CopySrc::Const64(v);
                }
                Op::ConstF(bits) => {
                    return if node.ty == IrType::Float {
                        CopySrc::ConstF32(bits as u32)
                    } else {
                        CopySrc::ConstF64(bits)
                    };
                }
                _ => {}
            }
            match self.alloc.loc_of[idx] {
                PhysLoc::Gpr(r) => CopySrc::Loc(CopyLoc::Gpr(r)),
                PhysLoc::Fpr(vr) => {
                    if node.ty == IrType::Float {
                        CopySrc::Loc(CopyLoc::Fpr32(vr))
                    } else {
                        CopySrc::Loc(CopyLoc::Fpr64(vr))
                    }
                }
                PhysLoc::Spill(off) => {
                    if node.ty == IrType::Float {
                        CopySrc::Loc(CopyLoc::Slot32(-off))
                    } else {
                        CopySrc::Loc(CopyLoc::Slot64(-off))
                    }
                }
                PhysLoc::None => CopySrc::Const64(0),
            }
        } else {
            CopySrc::Const64(0)
        }
    }

    pub(super) fn value_copy_src_as_gpr_bits(&self, nid: NodeId) -> CopySrc {
        let idx = nid as usize;
        if let Some(node) = self.graph.nodes.get(idx) {
            if let Op::ConstF(bits) = node.op {
                let raw = if node.ty == IrType::Float {
                    u64::from(bits as u32) as i64
                } else {
                    bits as i64
                };
                return CopySrc::Const64(raw);
            }
        }
        self.value_copy_src(nid)
    }

    // ── CFG Edge Moves, `If`/`Switch` Target Resolution, & NEON Pre-Loop Hook ──

    pub(super) fn resolve_if_targets(
        &self,
        if_id: NodeId,
        _block_idx: usize,
    ) -> Option<((NodeId, usize), (NodeId, usize))> {
        let mut true_b = None;
        let mut false_b = None;
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            if node.inputs.first() == Some(&if_id) {
                match node.op {
                    Op::Proj(0) if true_b.is_none() => {
                        let pid = nid as NodeId;
                        true_b = self.find_proj_target_block(pid).map(|b| (pid, b));
                    }
                    Op::Proj(1) if false_b.is_none() => {
                        let pid = nid as NodeId;
                        false_b = self.find_proj_target_block(pid).map(|b| (pid, b));
                    }
                    _ => {}
                }
            }
        }
        Some((true_b?, false_b?))
    }

    pub(super) fn resolve_switch_targets(
        &self,
        sw_id: NodeId,
        low: i32,
        high: i32,
    ) -> Option<(Vec<(NodeId, usize)>, (NodeId, usize))> {
        let count = usize::try_from(i64::from(high) - i64::from(low) + 1).ok()?;
        let mut arms: Vec<Option<(NodeId, usize)>> = vec![None; count];
        let mut def_b: Option<(NodeId, usize)> = None;
        for (nid, node) in self.graph.nodes.iter().enumerate() {
            if node.inputs.first() == Some(&sw_id) {
                if let Op::Proj(k) = node.op {
                    let ku = usize::from(k);
                    let pid = nid as NodeId;
                    if ku < count && arms[ku].is_none() {
                        if let Some(target) = self.find_proj_target_block(pid) {
                            arms[ku] = Some((pid, target));
                        }
                    } else if ku == count && def_b.is_none() {
                        if let Some(target) = self.find_proj_target_block(pid) {
                            def_b = Some((pid, target));
                        }
                    }
                }
            }
        }
        let default_pair = def_b?;
        let mut out_arms = Vec::with_capacity(count);
        for a in arms {
            out_arms.push(a.unwrap_or(default_pair));
        }
        Some((out_arms, default_pair))
    }

    fn find_proj_target_block(&self, proj_id: NodeId) -> Option<usize> {
        let n_blocks = self.schedule.blocks.len();
        if let Some(&b) = self.schedule.node_to_block.get(proj_id as usize) {
            if b < n_blocks {
                return Some(b);
            }
        }
        if let Some(Some(b)) = self.ctrl_to_block.get(proj_id as usize) {
            return Some(*b);
        }
        // `proj_id` feeds directly into a `Merge` / `Region` control node!
        for (bi, blk) in self.schedule.blocks.iter().enumerate() {
            if let Some(cnode) = self.graph.nodes.get(blk.ctrl as usize) {
                if matches!(cnode.op, Op::Merge | Op::Region) && cnode.inputs.contains(&proj_id) {
                    return Some(bi);
                }
            }
        }
        None
    }

    pub(super) fn edge_needs_work(&self, from_block: usize, to_block: usize) -> bool {
        if self.sieve_plans_by_edge.contains_key(&(from_block, to_block))
            || self.vec_plans_by_edge.contains_key(&(from_block, to_block))
            || self
                .strided_plans_by_edge
                .contains_key(&(from_block, to_block))
        {
            return true;
        }
        !self.block_phis[to_block].is_empty()
    }

    pub(super) fn emit_edge_to(
        &mut self,
        from_block: usize,
        via_ctrl: Option<NodeId>,
        to_block: usize,
        next_block: Option<usize>,
    ) {
        let _ = (SCRATCH0, SCRATCH1);
        // 1. Emit simultaneous `Phi` copies for `from_block -> to_block`!
        let phis = self.block_phis[to_block].clone();
        if !phis.is_empty() {
            let merge_ctrl = self.schedule.blocks[to_block].ctrl;
            if let Some(merge_node) = self.graph.nodes.get(merge_ctrl as usize) {
                // Match exact `via_ctrl` first (crucial when both arms of a diamond `If`
                // or multiple `Switch` projections in `from_block` enter `to_block`!),
                // falling back to block-control / predecessor-block matching!
                let from_blk_ctrl = self.schedule.blocks[from_block].ctrl;
                let pred_k = via_ctrl
                    .and_then(|vc| merge_node.inputs.iter().position(|&c| c == vc))
                    .or_else(|| merge_node.inputs.iter().position(|&c| c == from_blk_ctrl))
                    .or_else(|| {
                        merge_node.inputs.iter().position(|&c| {
                            resolve_pred_block(self.graph, self.schedule, &self.ctrl_to_block, c)
                                == Some(from_block)
                        })
                    });
                if let Some(k) = pred_k {
                    let mut moves = Vec::with_capacity(phis.len());
                    for phi_id in phis {
                        let pnode = &self.graph.nodes[phi_id as usize];
                        let Some(&src_id) = pnode.inputs.get(1 + k) else {
                            continue;
                        };
                        if src_id == NO_NODE || src_id == phi_id {
                            continue;
                        }
                        let dst_loc = match self.alloc.loc_of[phi_id as usize] {
                            PhysLoc::Gpr(r) => CopyLoc::Gpr(r),
                            PhysLoc::Fpr(vr) => {
                                if pnode.ty == IrType::Float {
                                    CopyLoc::Fpr32(vr)
                                } else {
                                    CopyLoc::Fpr64(vr)
                                }
                            }
                            PhysLoc::Spill(off) => CopyLoc::Slot64(-off),
                            PhysLoc::None => continue,
                        };
                        moves.push(ParallelMove {
                            dst: dst_loc,
                            src: self.value_copy_src(src_id),
                        });
                    }
                    if !moves.is_empty() {
                        self.masm.emit_parallel_moves(&moves);
                    }
                }
            }
        }

        // 2. If `from_block -> to_block` is a Sieve, vectorized, or strided-store loop entry
        //    edge, emit the pre-loop right here (recording `vec_entry_labels[to_block]`
        //    so OSR entry into `to_block` ALSO enters the pre-loop!)!
        if let Some(smplan) = self.sieve_plans_by_edge.remove(&(from_block, to_block)) {
            let vec_lbl = self.masm.new_label();
            self.masm.bind(vec_lbl);
            self.vec_entry_labels.insert(to_block, vec_lbl);
            let scalar_hdr = self.block_labels[to_block];
            self.try_emit_sieve_mark_preloop(&smplan, scalar_hdr);
        } else if let Some(plan) = self.vec_plans_by_edge.remove(&(from_block, to_block)) {
            let vec_lbl = self.masm.new_label();
            self.masm.bind(vec_lbl);
            self.vec_entry_labels.insert(to_block, vec_lbl);
            let scalar_hdr = self.block_labels[to_block];
            self.try_emit_neon_preloop(&plan, scalar_hdr);
        } else if let Some(splan) = self.strided_plans_by_edge.remove(&(from_block, to_block)) {
            let vec_lbl = self.masm.new_label();
            self.masm.bind(vec_lbl);
            self.vec_entry_labels.insert(to_block, vec_lbl);
            let scalar_hdr = self.block_labels[to_block];
            self.try_emit_strided_store_preloop(&splan, scalar_hdr);
        }

        // 3. Branch to `to_block` unless falling straight through to `next_block`!
        if next_block != Some(to_block) {
            self.masm.b(self.block_labels[to_block]);
        }
    }
}

pub(super) fn self_lock_mirror_slot_of(graph: &Graph) -> Option<usize> {
    let lock = graph.method_self_lock.as_ref()?;
    if graph.receiver_param.is_some() {
        return None;
    }
    match graph.nodes.get(lock.monitor as usize).map(|n| &n.op) {
        Some(&Op::ConstClass {
            holder_class_id,
            cp_idx,
            slot_addr,
        }) if holder_class_id != 0
            && cp_idx == crate::ir::SELF_LOCK_MIRROR_CP_IDX
            && slot_addr != 0 =>
        {
            Some(slot_addr)
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn a64_self_lock_refusal(
    graph: &Graph,
    schedule: &Schedule,
    self_lock_obj_off: i32,
    protected_ranges: &[(u32, u32)],
    guard_bcis: &HashSet<usize>,
    safepoint_bcis: &HashSet<usize>,
    boxes: &[Box<crate::deopt::DeoptimizationPoint>],
    points: &[crate::deopt::DeoptimizationPoint],
) -> Option<(crate::ir_lower::SelfLockRefusal, String)> {
    use crate::ir_lower::{self_lock_frame_refusal_for, SelfLockRefusal};

    let lock = graph.method_self_lock.as_ref()?;
    let mirror_slot = self_lock_mirror_slot_of(graph);
    if self_lock_obj_off <= 0 || (graph.receiver_param.is_none() && mirror_slot.is_none()) {
        return Some((
            SelfLockRefusal::MonitorHome,
            "the monitor has no published prologue home or class mirror slot".to_string(),
        ));
    }
    if !protected_ranges.is_empty() {
        return Some((
            SelfLockRefusal::ProtectedRange,
            "the compile has a protected range".to_string(),
        ));
    }
    let is_monitor_op = |id: NodeId, enter: bool| {
        graph.nodes.get(id as usize).is_some_and(|n| {
            (if enter {
                n.op == Op::MonitorEnter
            } else {
                n.op == Op::MonitorExit
            }) && n.inputs.get(2) == Some(&lock.monitor)
        })
    };
    let block_of = |id: NodeId| {
        schedule
            .node_to_block
            .get(id as usize)
            .copied()
            .filter(|&b| b != usize::MAX && b < schedule.blocks.len())
    };
    let can_transfer = |id: NodeId| {
        let Some(n) = graph.nodes.get(id as usize) else {
            return true;
        };
        if matches!(n.op, Op::Div | Op::Rem)
            && !regalloc::int_div_rem_needs_cold_deopt(graph, n, guard_bcis, safepoint_bcis)
            && matches!(n.ty, IrType::Int | IrType::Long)
        {
            return false;
        }
        !crate::ir_lower::node_cannot_deopt(graph, n)
    };
    let enter_err = |why: String| Some((SelfLockRefusal::Enter, why));
    if !is_monitor_op(lock.enter, true) {
        return enter_err(format!("the enter n{} did not survive", lock.enter));
    }
    let Some(entry) = schedule.blocks.first() else {
        return enter_err("no entry block".to_string());
    };
    if block_of(lock.enter) != Some(0) || !entry.predecessors.is_empty() {
        return enter_err("the enter is not in an entry block nothing re-enters".to_string());
    }
    let Some(at) = entry.nodes.iter().position(|&n| n == lock.enter) else {
        return enter_err("the enter is not scheduled".to_string());
    };
    if mirror_slot.is_some() {
        let Some(m_at) = entry.nodes.iter().position(|&n| n == lock.monitor) else {
            return enter_err("the class mirror is not scheduled in the entry block".to_string());
        };
        if m_at >= at {
            return enter_err("the class mirror is not read before the enter".to_string());
        }
    }
    if let Some(&n) = entry.nodes[..at]
        .iter()
        .find(|&&n| !(mirror_slot.is_some() && n == lock.monitor) && can_transfer(n))
    {
        return Some((
            SelfLockRefusal::TransferBeforeEnter,
            format!("n{n} can transfer before the enter"),
        ));
    }
    let exit_shape = |why: String| Some((SelfLockRefusal::ExitShape, why));
    let mut exit_blocks: HashMap<usize, NodeId> = HashMap::new();
    for &x in &lock.exits {
        if graph.nodes.get(x as usize).is_none_or(|n| n.op == Op::Dead) {
            continue;
        }
        if !is_monitor_op(x, false) {
            return exit_shape(format!("the exit n{x} is not a MonitorExit of the monitor"));
        }
        let Some(b) = block_of(x) else {
            return exit_shape(format!("the exit n{x} is not scheduled"));
        };
        if exit_blocks.insert(b, x).is_some() {
            return exit_shape(format!("two exits in block {b}"));
        }
        let block = &schedule.blocks[b];
        let returns = block
            .terminator
            .and_then(|t| graph.nodes.get(t as usize))
            .is_some_and(|t| t.op == Op::Return);
        if !returns {
            return exit_shape(format!(
                "the exit n{x}'s block {b} does not end in a return"
            ));
        }
        let Some(at) = block.nodes.iter().position(|&n| n == x) else {
            return exit_shape(format!("the exit n{x} is not in its block's order"));
        };
        if let Some(&n) = block.nodes[at + 1..].iter().find(|&&n| can_transfer(n)) {
            return Some((
                SelfLockRefusal::TransferAfterExit,
                format!("n{n} can transfer after the exit n{x}"),
            ));
        }
    }
    for (b, block) in schedule.blocks.iter().enumerate() {
        let returns = block
            .terminator
            .and_then(|t| graph.nodes.get(t as usize))
            .is_some_and(|t| t.op == Op::Return);
        if returns && !exit_blocks.contains_key(&b) {
            return Some((
                SelfLockRefusal::ReturnNotReleased,
                format!("the return of block {b} does not release"),
            ));
        }
    }
    if (!boxes.is_empty() || !points.is_empty()) && !crate::deopt::self_lock_deopt_handover_enabled()
    {
        return Some((
            SelfLockRefusal::HandoverOff,
            "a deopt exit, and CRATONVM_JIT_SELF_LOCK_DEOPT_HANDOVER=0".to_string(),
        ));
    }
    if mirror_slot.is_some()
        && (!boxes.is_empty() || !points.is_empty())
        && !crate::deopt::self_lock_static_deopt_handover_enabled()
    {
        return Some((
            SelfLockRefusal::HandoverOff,
            "a deopt exit, and CRATONVM_JIT_SELF_LOCK_STATIC_DEOPT_HANDOVER=0".to_string(),
        ));
    }
    let receiver = mirror_slot.is_none();
    for p in boxes.iter().map(|b| &**b).chain(points.iter()) {
        if let Some(why) = self_lock_frame_refusal_for(&p.frame_state, receiver) {
            let cause = if p.frame_state.caller.is_some() {
                SelfLockRefusal::FrameChain
            } else {
                SelfLockRefusal::FrameShape
            };
            return Some((
                cause,
                format!("the deopt point at bci {} ({:?}): {why}", p.bci, p.reason),
            ));
        }
    }
    None
}

impl A64Lowerer<'_> {
    /// Refuse any scheduled raising op inside a spliced callee's covered try range
    /// (`graph.splice_handler_covered`) that is not proven non-throwing, recording
    /// `note_sync_window_refused_pc` so `ir_tier` rebuilds without that splice.
    pub(super) fn refuse_unarmed_splice_handler_exits(&mut self) {
        let graph = self.graph;
        if graph.splice_handler_covered.is_empty() {
            return;
        }
        let mut offender: Option<usize> = None;
        for (id, n) in graph.nodes.iter().enumerate() {
            let Some(pc) = n.bytecode_pc else {
                continue;
            };
            if !graph
                .splice_handler_covered
                .iter()
                .any(|&(start, end)| start <= pc && pc < end)
            {
                continue;
            }
            if self
                .schedule
                .node_to_block
                .get(id)
                .is_none_or(|&b| b == usize::MAX)
            {
                continue;
            }
            let id = id as NodeId;
            let ok = match &n.op {
                Op::Call { .. } => false,
                Op::Guard { .. } | Op::Dead | Op::InstanceOf { .. } => true,
                Op::Unbox {
                    op: crate::ir::UnboxOp::IntValue | crate::ir::UnboxOp::LongValue,
                    ..
                } if crate::ir::ir_splice_handler_lower_proven_enabled() => true,
                Op::Load(_)
                | Op::Store(_)
                | Op::LoadStatic { .. }
                | Op::New { .. }
                | Op::NewArray { .. }
                | Op::ArrayLoad(_)
                | Op::ArrayLength
                | Op::ArrayStore(_)
                | Op::ByteArrayCopy
                | Op::Throw
                    if crate::ir::splice_handler_exit_proven(graph, id) =>
                {
                    true
                }
                op => !crate::ir::may_raise(op),
            };
            if !ok {
                offender = Some(pc);
                break;
            }
        }
        let Some(pc) = offender else {
            return;
        };
        crate::ir_lower::note_sync_window_refused_pc(pc);
        record_bailout(&Bailout::new(BailoutReason::UnsupportedShape(
            "spliced handler exit",
        )));
        self.failed = true;
    }

    /// Validate that a synchronized splice's `MonitorEnter`/`MonitorExit` pair forms
    /// a single-entry, loop-free, trap-free region in `schedule`.
    pub(super) fn sync_splice_window_refusal(&self, id: NodeId) -> Result<(), &'static str> {
        let graph = self.graph;
        if !graph
            .sync_splice_windows
            .iter()
            .any(|w| w.enter == id || w.exit == id)
        {
            return Ok(());
        }
        let live = |n: NodeId| graph.node_opt(n).is_some_and(|x| x.op != Op::Dead);
        let object = |n: NodeId| graph.node_opt(n).and_then(|x| x.input_opt(2));
        let windows = &graph.sync_splice_windows;
        let mut claimed: Vec<NodeId> = Vec::with_capacity(windows.len());
        let mut verdict: Result<(), &'static str> =
            Err("a synchronized splice's monitor op has no partner");
        for w in windows.iter().filter(|w| live(w.enter)) {
            let monitor = object(w.enter).ok_or("the monitor enter names no object")?;
            let own = std::iter::once(w.exit).filter(|&x| live(x));
            let merged = windows
                .iter()
                .filter(|o| !live(o.enter) && live(o.exit))
                .map(|o| o.exit);
            let mut paired = None;
            let mut why = "one half of the monitor pair was removed";
            for exit in own.chain(merged) {
                if claimed.contains(&exit) || object(exit) != Some(monitor) {
                    continue;
                }
                let window = crate::ir::SyncSpliceWindow {
                    enter: w.enter,
                    exit,
                    monitor,
                    static_class_id: w.static_class_id,
                };
                match self.sync_splice_region_refusal(&window) {
                    Ok(()) => {
                        paired = Some(exit);
                        break;
                    }
                    Err(e) => why = e,
                }
            }
            let Some(exit) = paired else {
                return Err(why);
            };
            claimed.push(exit);
            if w.enter == id || exit == id {
                verdict = Ok(());
            }
        }
        verdict
    }

    fn sync_splice_region_refusal(
        &self,
        window: &crate::ir::SyncSpliceWindow,
    ) -> Result<(), &'static str> {
        let graph = self.graph;
        let schedule = self.schedule;
        let window = *window;
        let admitted = |n: NodeId| {
            graph
                .node_opt(n)
                .is_some_and(|x| crate::ir::sync_splice_window_node_admitted(graph, x, &window))
        };
        let blocks = &schedule.blocks;
        let block_of = |n: NodeId| schedule.node_to_block.get(n as usize).copied();
        let be = block_of(window.enter).ok_or("the monitor enter is not scheduled")?;
        let bx = block_of(window.exit).ok_or("the monitor exit is not scheduled")?;
        let be_nodes = blocks
            .get(be)
            .map(|b| b.nodes.as_slice())
            .ok_or("the enter's block is missing")?;
        let bx_nodes = blocks
            .get(bx)
            .map(|b| b.nodes.as_slice())
            .ok_or("the exit's block is missing")?;
        let enter_at = be_nodes
            .iter()
            .position(|&n| n == window.enter)
            .ok_or("the monitor enter is not emitted")?;
        let exit_at = bx_nodes
            .iter()
            .position(|&n| n == window.exit)
            .ok_or("the monitor exit is not emitted")?;
        const TRAPS: &str = "a node that can trap is scheduled inside the monitor window";
        if be == bx {
            if exit_at <= enter_at {
                return Err("the monitor exit is emitted before the enter");
            }
            let between = be_nodes.get(enter_at + 1..exit_at).unwrap_or(&[]);
            return if between.iter().all(|&n| admitted(n)) {
                Ok(())
            } else {
                Err(TRAPS)
            };
        }
        if !schedule.dom.dominates(be, bx) {
            return Err("the monitor enter does not dominate its exit");
        }
        let after_enter = be_nodes.get(enter_at + 1..).unwrap_or(&[]);
        let before_exit = bx_nodes.get(..exit_at).unwrap_or(&[]);
        if !after_enter.iter().all(|&n| admitted(n)) || !before_exit.iter().all(|&n| admitted(n)) {
            return Err(TRAPS);
        }
        let terminator_ok = |b: usize| {
            blocks
                .get(b)
                .and_then(|blk| blk.terminator)
                .is_none_or(|t| {
                    graph
                        .node_opt(t)
                        .is_some_and(|x| crate::ir_lower::op_cannot_deopt(&x.op))
                })
        };
        if !terminator_ok(be) {
            return Err(TRAPS);
        }
        let mut inside = vec![false; blocks.len()];
        let mut work: Vec<usize> = blocks
            .get(be)
            .map(|b| b.successors.clone())
            .unwrap_or_default();
        while let Some(b) = work.pop() {
            if b == bx {
                continue;
            }
            if b == be {
                return Err("the monitor window has a back edge to its enter");
            }
            let seen = inside.get_mut(b).ok_or("a window block is missing")?;
            if *seen {
                continue;
            }
            *seen = true;
            let blk = blocks.get(b).ok_or("a window block is missing")?;
            if blk.successors.is_empty() {
                return Err("a path leaves the monitor window without its exit");
            }
            if !blk.nodes.iter().all(|&n| admitted(n)) || !terminator_ok(b) {
                return Err(TRAPS);
            }
            work.extend(blk.successors.iter().copied());
        }
        for (b, &is_inside) in inside.iter().enumerate() {
            if !is_inside && b != bx {
                continue;
            }
            let blk = blocks.get(b).ok_or("a window block is missing")?;
            if !blk
                .predecessors
                .iter()
                .all(|&p| p == be || inside.get(p).copied().unwrap_or(false))
            {
                return Err("a monitor window block is entered from outside the window");
            }
            let back_edge =
                |s: usize| inside.get(s).copied().unwrap_or(false) && schedule.dom.dominates(s, b);
            if is_inside && blk.successors.iter().any(|&s| back_edge(s)) {
                return Err("the monitor window contains a loop");
            }
        }
        Ok(())
    }
}
