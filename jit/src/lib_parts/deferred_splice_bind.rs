use super::super::*;

pub(super) struct DeferredSpliceDirectBind {
    pub pc: usize,
    pub cp_idx: u16,
    pub opcode: u8,
    pub is_static: bool,
    pub is_special: bool,
    pub closes_cycle: bool,
    pub cycle_declaring_is_none: bool,
    pub direct_class: String,
    pub cycle_class: String,
    pub direct_class_id: Option<cratonvm_types::ClassId>,
    pub mn: String,
    pub desc: String,
    pub site_is_gpu_kernel: bool,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_direct_or_late_cell(
    pc: usize,
    cp_idx: u16,
    opcode: u8,
    is_static: bool,
    is_special: bool,
    closes_cycle: bool,
    cycle_declaring_is_none: bool,
    direct_class: &str,
    cycle_class: &str,
    direct_class_id: impl Fn() -> Option<cratonvm_types::ClassId>,
    mn: &str,
    desc: &str,
    cached_declaring_class_id: cratonvm_types::ClassId,
    cached_class_name: &str,
    cached_method_name: &str,
    cached_method_descriptor: &str,
    verdicts: &crate::JitVerdictRegistry,
    callee_compiler: &Option<&dyn Fn(&str, &str, &str) -> Option<(usize, bool)>>,
    indy_context: Option<(u32, &dyn Fn(u32, &str, &str, &str) -> Option<(usize, bool)>)>,
    helpers: &JitRuntimeHelpers,
    cycle_edge_admission: Option<&dyn Fn(u32, &str, &str, &str) -> bool>,
    cp_invoke_class_id_resolver: Option<&dyn Fn(u16) -> Option<u32>>,
    ir_cycle_cells: &mut std::collections::HashMap<usize, usize>,
    ir_owned_cycle_cells: &mut Vec<Arc<JitCycleEdgeCell>>,
) -> Option<(usize, bool)> {
    let mut direct_target: Option<(usize, bool)> = None;
    let mut late_static_cell_candidate = false;
    if !closes_cycle
        && !(is_special && ir::is_jdk_throwable_init_candidate(direct_class, mn, desc))
        && !verdicts.direct_call_requires_dispatch_of(cycle_class, mn, desc, &direct_class_id)
    {
        if let Some(compiler) = callee_compiler.as_ref() {
            let bound = match indy_context {
                Some((context, by_context)) => by_context(context, direct_class, mn, desc),
                None => compiler(direct_class, mn, desc),
            };
            if let Some((entry, callee_needs_ctx)) = bound {
                if entry != 0
                    && !verdicts.direct_call_requires_dispatch_of(
                        cycle_class,
                        mn,
                        desc,
                        &direct_class_id,
                    )
                {
                    direct_target = Some((entry, callee_needs_ctx));
                    DIRECT_CALLEE_BIND_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                } else {
                    verdicts.mark_current_compile_method_recursive_cycle();
                    DIRECT_CALLEE_BIND_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            } else {
                DIRECT_CALLEE_BIND_MISSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                late_static_cell_candidate = true;
            }
        }
    }
    let late_static_cell = late_static_cell_site(closes_cycle, late_static_cell_candidate);
    if direct_target.is_none()
        && (closes_cycle
            || (late_static_cell
                && !crate::offload_hook::keeps_dispatch_helper(direct_class, mn, desc)))
        && cycle_declaring_is_none
        && is_static
        && opcode == 0xb8
        && jit_cycle_edge_cell_enabled()
        && jit_cycle_direct_bind_enabled()
        && direct_jit_callee_calls_enabled()
        && !verdicts.direct_call_requires_dispatch_of(cycle_class, mn, desc, &direct_class_id)
        && helpers.self_call_stack_guard != 0
        && helpers.invoke_dispatch != 0
        && cycle_edge_admission
            .is_some_and(|admit| admit(cached_declaring_class_id.as_u32(), direct_class, mn, desc))
    {
        if let Some(target_class_id) = cp_invoke_class_id_resolver.and_then(|r| r(cp_idx)) {
            let cell = JitCycleEdgeCell::new_any_abi(
                direct_class,
                mn,
                desc,
                cratonvm_types::ClassId::new(target_class_id),
            );
            ir_cycle_cells.insert(pc, Arc::as_ptr(&cell) as usize);
            ir_owned_cycle_cells.push(cell);
            if crate::x64::dbg_jitc_enabled() {
                eprintln!(
                    "[cratonvm-jitc] ir {} {cached_class_name}.{cached_method_name}{cached_method_descriptor} @pc={pc} -> {direct_class}.{mn}{desc} class_id={target_class_id}",
                    if closes_cycle {
                        "cycle-edge-cell"
                    } else {
                        "late-static-cell"
                    },
                );
            }
        }
    }
    direct_target
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resolve_unspliced_binds(
    deferred: &[DeferredSpliceDirectBind],
    graph: &ir::Graph,
    cached_declaring_class_id: cratonvm_types::ClassId,
    cached_class_name: &str,
    cached_method_name: &str,
    cached_method_descriptor: &str,
    verdicts: &crate::JitVerdictRegistry,
    callee_compiler: &Option<&dyn Fn(&str, &str, &str) -> Option<(usize, bool)>>,
    helpers: &JitRuntimeHelpers,
    cycle_edge_admission: Option<&dyn Fn(u32, &str, &str, &str) -> bool>,
    cp_invoke_class_id_resolver: Option<&dyn Fn(u16) -> Option<u32>>,
    ir_sync_direct_sites: &std::collections::HashMap<usize, (u32, u16, usize)>,
    ir_direct_calls: &mut std::collections::HashMap<usize, (usize, bool)>,
    ir_direct_callee_entries: &mut Vec<(usize, u64)>,
    ir_ic_slots: &mut std::collections::HashMap<usize, (usize, usize)>,
    ir_cycle_cells: &mut std::collections::HashMap<usize, usize>,
    ir_owned_cycle_cells: &mut Vec<Arc<JitCycleEdgeCell>>,
) {
    for b in deferred {
        if ir_direct_calls.contains_key(&b.pc) || ir_sync_direct_sites.contains_key(&b.pc) {
            continue;
        }
        let call_survives = graph
            .nodes
            .iter()
            .any(|n| matches!(n.op, ir::Op::Call { .. }) && n.bytecode_pc == Some(b.pc));
        if !call_survives {
            continue;
        }
        let target = bind_direct_or_late_cell(
            b.pc,
            b.cp_idx,
            b.opcode,
            b.is_static,
            b.is_special,
            b.closes_cycle,
            b.cycle_declaring_is_none,
            &b.direct_class,
            &b.cycle_class,
            || b.direct_class_id,
            &b.mn,
            &b.desc,
            cached_declaring_class_id,
            cached_class_name,
            cached_method_name,
            cached_method_descriptor,
            verdicts,
            callee_compiler,
            None,
            helpers,
            cycle_edge_admission,
            cp_invoke_class_id_resolver,
            ir_cycle_cells,
            ir_owned_cycle_cells,
        );
        if let Some((entry, callee_needs_ctx)) = target.filter(|_| !b.site_is_gpu_kernel) {
            ir_direct_calls.insert(b.pc, (entry, callee_needs_ctx));
            ir_direct_callee_entries.push((entry, jit_entry_artifact_id(entry)));
            ir_ic_slots.remove(&b.pc);
        }
    }
}
