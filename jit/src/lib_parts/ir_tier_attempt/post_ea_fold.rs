// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::super::super::*;

pub(super) fn mark_ir_dispatch_ops(
    compiled: &mut CompiledMethod,
    graph: &ir::Graph,
    ir_needs_dispatch_for_checkcast: bool,
) {
    if ir_needs_dispatch_for_checkcast
        || graph.nodes.iter().any(|n| {
            matches!(
                n.op,
                ir::Op::New { .. }
                    | ir::Op::NewArray { .. }
                    | ir::Op::MonitorEnter
                    | ir::Op::MonitorExit
                    | ir::Op::Throw
                    | ir::Op::ArrayStore(ir::MemKind::Ref)
                    | ir::Op::IndyBridge { .. }
            )
        })
    {
        compiled.has_dispatch = true;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn attach_ir_compiled_roots_and_frozen(
    compiled: &mut CompiledMethod,
    req: &CompileRequest<'_>,
    cached: &cratonvm_reader::CachedBytecodeMethod,
    graph: &ir::Graph,
    mut ir_static_init_classes: Vec<u32>,
    ir_mic_boxes: Vec<Box<JitMICSlot>>,
    ir_pic_boxes: Vec<Box<JitPICSlot>>,
    mut ir_typecheck_seen_cells: Vec<Box<[std::sync::atomic::AtomicU32; 4]>>,
    mut ir_owned_cycle_cells: Vec<Arc<JitCycleEdgeCell>>,
    mut ir_direct_callee_entries: Vec<(usize, u64)>,
    mut ir_baked_callee_pins: Vec<RetainedCode>,
) {
    if !ir_static_init_classes.is_empty() {
        compiled
            .static_init_classes
            .append(&mut ir_static_init_classes);
        compiled.static_init_classes.sort_unstable();
        compiled.static_init_classes.dedup();
        compiled.has_dispatch = true;
    }
    if !ir_mic_boxes.is_empty() {
        compiled._jit_mic_slots.extend(ir_mic_boxes);
        compiled._jit_pic_slots.extend(ir_pic_boxes);
    }
    compiled
        ._jit_typecheck_seen_cells
        .extend(std::mem::take(&mut ir_typecheck_seen_cells));
    if !ir_owned_cycle_cells.is_empty() {
        compiled
            ._jit_cycle_cells
            .extend(std::mem::take(&mut ir_owned_cycle_cells));
    }
    if !ir_direct_callee_entries.is_empty() {
        compiled
            ._direct_callee_entries
            .extend(ir_direct_callee_entries.iter().map(|(e, _)| *e));
        compiled
            ._direct_callee_expected
            .append(&mut ir_direct_callee_entries);
        compiled._direct_callee_entries.sort_unstable();
        compiled._direct_callee_entries.dedup();
    }
    compiled
        ._direct_callee_roots
        .extend(std::mem::take(&mut ir_baked_callee_pins));
    for dep in &graph.frozen_cha_deps {
        if !compiled.inlined_methods.iter().any(|(cn, _, _)| cn == dep) {
            compiled
                .inlined_methods
                .push((dep.clone(), "<cha-field>".into(), "()V".into()));
        }
    }
    if let (Some(_), Some(state)) = (req.frozen_facts, req.frozen_state) {
        let mkey = (
            Arc::clone(&cached.class_name),
            Arc::clone(&cached.method_name),
            Arc::clone(&cached.method_descriptor),
        );
        state.note_misses(mkey, &graph.frozen_misses);
        state.record_compile(&graph.frozen_folded_classes, &graph.frozen_failed_classes);
        if graph.frozen_identity_guards != 0 {
            state.identity_guards.fetch_add(
                graph.frozen_identity_guards,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

pub(super) fn fold_post_ea_constants_and_guards(
    graph: &mut ir::Graph,
    descriptor_pinned: &std::collections::HashSet<ir::NodeId>,
) -> usize {
    let mut total = 0usize;
    for _ in 0..4 {
        let anchors = ir::exception_edge_anchors(graph);
        let mut round_folded = 0usize;
        let len = graph.nodes.len();
        for idx in 0..len {
            let nid = idx as ir::NodeId;
            if descriptor_pinned.contains(&nid) || anchors.contains(&nid) {
                continue;
            }
            let Some(n) = graph.node_opt(nid) else {
                continue;
            };
            match n.op {
                ir::Op::ArrayLength => {
                    let array = match n.inputs.len() {
                        1 => n.inputs[0],
                        arity if arity >= 3 => n.inputs[2],
                        _ => continue,
                    };
                    let Some(len_id) = graph
                        .node_opt(array)
                        .filter(|src| matches!(src.op, ir::Op::NewArray { .. }))
                        .and_then(|src| src.inputs.get(2).copied())
                    else {
                        continue;
                    };
                    let Some(ir::Op::Const(arr_len)) = graph
                        .node_opt(len_id)
                        .filter(|ln| ln.ty == ir::IrType::Int)
                        .map(|ln| &ln.op)
                    else {
                        continue;
                    };
                    if !(0..=i64::from(i32::MAX)).contains(arr_len) {
                        continue;
                    }
                    let arr_len = *arr_len;
                    let k = graph.add(ir::Op::Const(arr_len), ir::IrType::Int, vec![], None);
                    graph.replace_all_uses(nid, k);
                    graph.kill(nid);
                    round_folded += 1;
                }
                ir::Op::Cmp(cc) if n.ty == ir::IrType::Int && n.inputs.len() == 2 => {
                    let (lhs, rhs) = (n.inputs[0], n.inputs[1]);
                    let (Some(ln), Some(rn)) = (graph.node_opt(lhs), graph.node_opt(rhs)) else {
                        continue;
                    };
                    if ln.ty != ir::IrType::Int || rn.ty != ir::IrType::Int {
                        continue;
                    }
                    let (ir::Op::Const(a), ir::Op::Const(b)) = (&ln.op, &rn.op) else {
                        continue;
                    };
                    let (av, bv) = (*a as i32, *b as i32);
                    let holds = match cc {
                        ir::CmpOp::Eq => av == bv,
                        ir::CmpOp::Ne => av != bv,
                        ir::CmpOp::Lt => av < bv,
                        ir::CmpOp::Le => av <= bv,
                        ir::CmpOp::Gt => av > bv,
                        ir::CmpOp::Ge => av >= bv,
                    };
                    let k = graph.add(
                        ir::Op::Const(i64::from(holds)),
                        ir::IrType::Int,
                        vec![],
                        None,
                    );
                    graph.replace_all_uses(nid, k);
                    graph.kill(nid);
                    round_folded += 1;
                }
                ir::Op::Guard { .. } => {
                    let is_true = n.inputs.get(1).and_then(|&cid| graph.node_opt(cid)).is_some_and(
                        |cn| cn.ty == ir::IrType::Int && matches!(cn.op, ir::Op::Const(1)),
                    );
                    if !is_true {
                        continue;
                    }
                    let users = graph.users_of(nid);
                    let only_guard_tokens = users.iter().all(|&u| {
                        graph.node_opt(u).is_some_and(|un| {
                            ir::guard_token_slot(un).is_some_and(|slot| {
                                un.inputs.get(slot) == Some(&nid)
                                    && un
                                        .inputs
                                        .iter()
                                        .enumerate()
                                        .all(|(i, &x)| x != nid || i == slot)
                            })
                        })
                    });
                    if !only_guard_tokens {
                        continue;
                    }
                    for u in users {
                        if let Some(un) = graph.node_opt(u) {
                            let mut ins = un.inputs.as_slice().to_vec();
                            ins.pop();
                            graph.set_inputs(u, ins);
                        }
                    }
                    graph.kill(nid);
                    round_folded += 1;
                }
                _ => {}
            }
        }
        total += round_folded;
        if round_folded == 0 {
            break;
        }
    }
    total
}

#[allow(clippy::too_many_arguments)]
pub(super) fn filter_lowered_ir_artifact(
    lowered: Option<CompiledMethod>,
    req: &CompileRequest<'_>,
    cached: &cratonvm_reader::CachedBytecodeMethod,
    code: &[u8],
    code_len: usize,
    num_params: usize,
    ir_combined: Option<&[u8]>,
    ir_inline_frame_sites: &ir::IrInlineFrameSites,
    ir_spliced_bodies_pure: bool,
) -> Option<CompiledMethod> {
    let lowered = lowered.map(|mut cm| {
        if (cached.is_synchronized || bytecode_holds_monitor(code, code_len))
            && !cm._deopt_point_boxes.is_empty()
        {
            cm.can_deopt_resume = true;
        }
        cm
    });
    let lowered = match lowered {
        Some(cm) if req.debugger_observes_locals => {
            let handlers: Vec<(usize, usize, usize)> = cached
                .exception_table
                .iter()
                .map(|row| {
                    (
                        usize::from(row.start_pc),
                        usize::from(row.end_pc),
                        usize::from(row.handler_pc),
                    )
                })
                .collect();
            let hides = ir_lower::ir_artifact_hides_an_assigned_local_scoped(
                &cm,
                ir_lower::PollExitBytecode {
                    code,
                    code_len,
                    num_params,
                    num_locals: cached.max_locals as usize,
                    handlers: &handlers,
                },
                Some((ir_combined.unwrap_or(code), ir_inline_frame_sites)),
            );
            if hides {
                if ir_stage_reporting() {
                    eprintln!(
                        "[ir] {}.{}{}: a resumable frame would show an assigned \
                         local as 0 to the debugger -- keeping the single-pass body",
                        cached.class_name, cached.method_name, cached.method_descriptor,
                    );
                }
                drop(cm);
                None
            } else {
                Some(cm)
            }
        }
        other => other,
    };
    let lowered = match lowered {
        Some(cm)
            if ir_artifact_names_an_undescribable_elided_object(&cm)
                && bytecode_commits_side_effect(code, code_len) =>
        {
            if ir_stage_reporting() {
                eprintln!(
                    "[ir] {}.{}{}: a deopt point names an elided allocation \
                         it cannot describe in a side-effecting body -- keeping \
                         the single-pass body",
                    cached.class_name, cached.method_name, cached.method_descriptor,
                );
            }
            drop(cm);
            None
        }
        other => other,
    };
    match lowered {
        Some(cm) => {
            let sink_resumes = (cm.can_deopt_resume && deopt_real_enabled())
                || (deopt_sink_resume_enabled()
                    && !cached.is_synchronized
                    && !bytecode_holds_monitor(code, code_len));
            match deopt::first_point_needing_unsound_replay_of_method(
                cm._deopt_point_boxes.iter().map(|p| p.as_ref()),
                code,
                code_len,
                ir_spliced_bodies_pure,
                sink_resumes,
                deopt::SinkMethodMonitor::of(cached.is_synchronized, cached.is_static),
            ) {
                Some(bci) => {
                    if ir_stage_reporting() {
                        eprintln!(
                            "[ir] {}.{}{}: the deopt at bci {bci} can only be \
                             replayed from entry and the replay would commit a \
                             side effect again -- keeping the single-pass body",
                            cached.class_name, cached.method_name, cached.method_descriptor,
                        );
                    }
                    drop(cm);
                    None
                }
                None => Some(cm),
            }
        }
        None => None,
    }
}

