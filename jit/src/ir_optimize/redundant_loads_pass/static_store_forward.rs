// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// Intra-block non-volatile direct `Op::StoreStatic` forwarding and
/// overwritten-store elimination along a single control block's memory chain.
pub(in crate::ir_optimize) fn forward_intra_block_static_stores(graph: &mut Graph) -> bool {
    if graph.direct_static_fields.is_empty() {
        return false;
    }
    if graph.nodes.iter().any(|n| {
        n.op != Op::Dead
            && n.op.memory_shape().is_some()
            && crate::ir::memory_token_slot(n).is_none()
    }) {
        return false;
    }

    super::orphan_frames::collecting_orphaned_frames(graph, |graph| {
        let mut any_changed = false;
        for _ in 0..8 {
            let mut round_changed = false;

            // (a) Forward `StoreStatic -> LoadStatic` of the exact same `(class_id, field_index, type_tag)`.
            for id in 0..graph.nodes.len() {
                let load_id = id as NodeId;
                let (class_id, field_index, type_tag, ctrl, load_mem) = {
                    let Some(node) = graph.node_opt(load_id) else {
                        continue;
                    };
                    let Op::LoadStatic {
                        class_id,
                        field_index,
                        type_tag,
                        is_volatile: false,
                    } = node.op
                    else {
                        continue;
                    };
                    if node.is_volatile_access()
                        || !matches!(type_tag, b'I' | b'J' | b'F' | b'D' | b'L' | b'[')
                        || graph.direct_static_access(node).is_none()
                    {
                        continue;
                    }
                    let (Some(ctrl), Some(load_mem)) = (node.input_opt(0), node.input_opt(1))
                    else {
                        continue;
                    };
                    (class_id, field_index, type_tag, ctrl, load_mem)
                };

                let mut cur = load_mem;
                let mut found_val = None;
                for _ in 0..LOAD_CSE_CHAIN_BUDGET {
                    let Some(cn) = graph.node_opt(cur) else {
                        break;
                    };
                    if cn.op == Op::Dead || cn.inputs.first() != Some(&ctrl) {
                        break;
                    }
                    if let Op::StoreStatic {
                        class_id: sc,
                        field_index: sf,
                        type_tag: st,
                        is_volatile: false,
                    } = cn.op
                    {
                        if (sc, sf, st) == (class_id, field_index, type_tag)
                            && !cn.is_volatile_access()
                            && graph.direct_static_access(cn).is_some()
                        {
                            found_val = cn.input_opt(2);
                            break;
                        }
                    }
                    let Some(next) = can_step_past_static_forward(graph, cn, class_id, field_index)
                    else {
                        break;
                    };
                    cur = next;
                }
                if let Some(val) = found_val {
                    rewire_static_mem_users(graph, load_id, load_mem);
                    graph.replace_all_uses(load_id, val);
                    graph.kill(load_id);
                    round_changed = true;
                }
            }

            // (b) Eliminate earlier `StoreStatic` overwritten along the same-block memory chain.
            for id in 0..graph.nodes.len() {
                let later = id as NodeId;
                let (class_id, field_index, type_tag, ctrl, start_mem) = {
                    let Some(ln) = graph.node_opt(later) else {
                        continue;
                    };
                    let Op::StoreStatic {
                        class_id,
                        field_index,
                        type_tag,
                        is_volatile: false,
                    } = ln.op
                    else {
                        continue;
                    };
                    if ln.is_volatile_access() || graph.direct_static_access(ln).is_none() {
                        continue;
                    }
                    let (Some(ctrl), Some(mem)) = (ln.input_opt(0), ln.input_opt(1)) else {
                        continue;
                    };
                    (class_id, field_index, type_tag, ctrl, mem)
                };

                let mut prev = later;
                let mut cur = start_mem;
                for _ in 0..LOAD_CSE_CHAIN_BUDGET {
                    let Some(cn) = graph.node_opt(cur) else {
                        break;
                    };
                    if cn.op == Op::Dead
                        || cn.inputs.first() != Some(&ctrl)
                        || !unique_static_mem_user_is(graph, cur, prev)
                    {
                        break;
                    }
                    if let Op::StoreStatic {
                        class_id: sc,
                        field_index: sf,
                        type_tag: st,
                        is_volatile: false,
                    } = cn.op
                    {
                        if (sc, sf, st) == (class_id, field_index, type_tag)
                            && !cn.is_volatile_access()
                            && graph.direct_static_access(cn).is_some()
                        {
                            let Some(cur_mem) = cn.input_opt(1) else {
                                break;
                            };
                            if has_intervening_deopt_or_barrier(
                                graph,
                                ctrl,
                                cur,
                                later,
                                class_id,
                                field_index,
                            ) {
                                break;
                            }
                            rewire_static_mem_users(graph, cur, cur_mem);
                            graph.kill(cur);
                            round_changed = true;
                            cur = cur_mem;
                            continue;
                        }
                        if !cn.is_volatile_access() && graph.direct_static_access(cn).is_some() {
                            let Some(next) = cn.input_opt(1) else {
                                break;
                            };
                            prev = cur;
                            cur = next;
                            continue;
                        }
                        break;
                    }
                    if let Op::LoadStatic {
                        class_id: lc,
                        field_index: lf,
                        is_volatile: false,
                        ..
                    } = cn.op
                    {
                        if (lc, lf) != (class_id, field_index)
                            && !cn.is_volatile_access()
                            && graph.direct_static_access(cn).is_some()
                        {
                            let Some(next) = cn.input_opt(1) else {
                                break;
                            };
                            prev = cur;
                            cur = next;
                            continue;
                        }
                    }
                    break;
                }
            }

            any_changed |= round_changed;
            if !round_changed {
                break;
            }
        }
        any_changed
    })
}
