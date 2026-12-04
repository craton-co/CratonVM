// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Dead locally-caught standard exception elision (`new E(); <init>(); athrow`
//! caught in-method where the caught exception object has zero reachable uses).

use std::collections::{HashMap, HashSet};

use super::*;

fn is_elidable_dead_local_throw_class(cn: &str) -> bool {
    matches!(
        cn,
        "java/lang/Throwable"
            | "java/lang/Exception"
            | "java/lang/RuntimeException"
            | "java/lang/IllegalStateException"
            | "java/lang/IllegalArgumentException"
            | "java/lang/NullPointerException"
            | "java/lang/IndexOutOfBoundsException"
    )
}

fn call_invoke_info<'a>(builder: &'a IrBuilder, call_node: &Node) -> Option<&'a JitInvokeInfo> {
    let Op::Call { info_ptr } = call_node.op else {
        return None;
    };
    if info_ptr < 0x1_0000
        || info_ptr % std::mem::align_of::<JitInvokeInfo>() != 0
    {
        return None;
    }
    let matches_builder = builder
        .invoke_info
        .values()
        .any(|&(ptr, _, _)| ptr == info_ptr);
    if !matches_builder {
        return None;
    }
    // SAFETY: `info_ptr` came from `builder.invoke_info`, is non-null, aligned,
    // and points to a valid `JitInvokeInfo` for the duration of the build.
    Some(unsafe { &*(info_ptr as *const JitInvokeInfo) })
}

fn safepoint_names_dead_set(sp: &SafepointSnapshot, dead_set: &HashSet<NodeId>) -> bool {
    sp.locals
        .iter()
        .chain(sp.stack.iter())
        .chain(sp.monitors.iter())
        .copied()
        .chain(sp.sb_virtual_nodes())
        .any(|id| id != NO_NODE && dead_set.contains(&id))
}

fn hoistable_local_throw_event_guard(
    builder: &IrBuilder,
    guard_node: &Node,
    kill_set: &HashSet<NodeId>,
    new_id: NodeId,
) -> bool {
    let Some(flags) = builder.exception_event_guard else {
        return false;
    };
    let Op::Guard { .. } = guard_node.op else {
        return false;
    };
    let Some(cond_id) = guard_node.inputs.get(1).copied() else {
        return false;
    };
    let Some(cond_node) = builder.graph.node_opt(cond_id) else {
        return false;
    };
    let Op::ClassInitTest {
        state_addr,
        initialized: 0,
    } = cond_node.op
    else {
        return false;
    };
    if !flags.contains(&state_addr) {
        return false;
    }
    if builder.graph.osr_compile || !builder.has_frame_state_at(0) {
        return false;
    }
    let entry_ctrl_ok = builder
        .graph
        .node_opt(0)
        .is_some_and(|n| n.op == Op::Start)
        && builder.graph.node_opt(1).is_some_and(|n| {
            n.op == Op::Proj(0) && n.ty == IrType::Control && n.input_opt(0) == Some(0)
        });
    if !entry_ctrl_ok {
        return false;
    }
    !builder.graph.nodes.iter().enumerate().any(|(id, n)| {
        let nid = id as NodeId;
        nid != new_id
            && !kill_set.contains(&nid)
            && matches!(
                n.op,
                Op::Call { .. }
                    | Op::IndyBridge { .. }
                    | Op::New { .. }
                    | Op::NewArray { .. }
                    | Op::MultiNewArray { .. }
                    | Op::NewCp { .. }
                    | Op::MonitorEnter
                    | Op::MonitorExit
                    | Op::Store(_)
                    | Op::ArrayStore(_)
                    | Op::StoreStatic { .. }
                    | Op::Throw
            )
    })
}

fn catch_entry_flag_owned_by_call(graph: &Graph, flag_id: NodeId, call_id: NodeId) -> bool {
    let Some(flag_node) = graph.node_opt(flag_id) else {
        return false;
    };
    if !matches!(flag_node.op, Op::CatchEntryFlag { .. }) {
        return false;
    }
    let Some(mut cur) = flag_node.inputs.first().copied() else {
        return false;
    };
    for _ in 0..64 {
        if cur == call_id {
            return true;
        }
        let Some(n) = graph.node_opt(cur) else {
            return false;
        };
        if n.op != Op::Proj(1) {
            return false;
        }
        let Some(iff_id) = n.inputs.first().copied() else {
            return false;
        };
        let Some(iff) = graph.node_opt(iff_id) else {
            return false;
        };
        if iff.op != Op::If || iff.inputs.len() != 2 {
            return false;
        }
        if !graph
            .node_opt(iff.inputs[1])
            .is_some_and(|f| matches!(f.op, Op::CatchEntryFlag { .. }))
        {
            return false;
        }
        cur = iff.inputs[0];
    }
    false
}

impl IrBuilder {
    /// Elide dead locally-caught `new E(); <init>(); athrow` allocations before
    /// `finish_local_throw_event_guards()` runs so entry event hoisting and
    /// closed-form loop retirement can fold pure exception-counter loops.
    pub(in crate::ir) fn finish_local_throws_and_elide(&mut self) {
        self.elide_dead_local_throw_allocs();
        self.finish_local_throw_event_guards();
    }

    fn elide_dead_local_throw_allocs(&mut self) {
        if self.local_throw_edges == 0 || self.spliced_throw_edges > 0 {
            return;
        }
        let n = self.graph.nodes.len();
        let mut monitor_named = vec![false; n];
        for sp in &self.graph.safepoints {
            for &m in &sp.monitors {
                if let Some(slot) = monitor_named.get_mut(m as usize) {
                    *slot = true;
                }
            }
        }

        let mut candidates: Vec<(NodeId, NodeId, Option<usize>)> = Vec::new();
        for (cid, node) in self.graph.nodes.iter().enumerate() {
            let call_id = cid as NodeId;
            if node.ty != IrType::Void {
                continue;
            }
            let Some(info) = call_invoke_info(self, node) else {
                continue;
            };
            if info.method_name != "<init>"
                || !is_elidable_dead_local_throw_class(&info.class_name)
                || !matches!(info.descriptor, "()V" | "(Ljava/lang/String;)V")
            {
                continue;
            }
            let expected_inputs = if info.descriptor == "()V" { 3 } else { 4 };
            if node.inputs.len() != expected_inputs {
                continue;
            }
            let new_id = node.inputs[2];
            if !self
                .graph
                .node_opt(new_id)
                .is_some_and(|nn| matches!(nn.op, Op::New { .. }))
            {
                continue;
            }
            if self.uninitialized_news.contains(&new_id) {
                continue;
            }
            candidates.push((call_id, new_id, node.bytecode_pc));
        }

        if candidates.is_empty() {
            return;
        }

        // Build live users index once across all candidates.
        let mut users: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for (uid, unode) in self.graph.nodes.iter().enumerate() {
            if unode.op == Op::Dead {
                continue;
            }
            let uid = uid as NodeId;
            for &inp in &unode.inputs {
                if inp != NO_NODE {
                    users.entry(inp).or_default().push(uid);
                }
            }
        }

        let mut elided_any = false;
        for (call_id, new_id, call_pc) in candidates {
            let Some(call_node) = self.graph.node_opt(call_id).cloned() else {
                continue;
            };
            if call_node.op == Op::Dead {
                continue;
            }
            if self
                .graph
                .node_opt(new_id)
                .is_none_or(|nn| !matches!(nn.op, Op::New { .. }))
            {
                continue;
            }

            // Collect transitive Op::Phi uses of `new_id` and ensure NO non-Phi
            // node (except `call_id` itself or a dead `Op::CallThrew`) observes it.
            let mut phi_closure: Vec<NodeId> = Vec::new();
            let mut visited: HashSet<NodeId> = HashSet::from([new_id]);
            let mut work: Vec<NodeId> = vec![new_id];
            let mut escapes_or_used = monitor_named.get(new_id as usize).copied().unwrap_or(true);
            while let Some(cur) = work.pop() {
                if escapes_or_used {
                    break;
                }
                let Some(cur_users) = users.get(&cur) else {
                    continue;
                };
                for &u in cur_users {
                    if u == call_id {
                        continue;
                    }
                    let Some(un) = self.graph.node_opt(u) else {
                        escapes_or_used = true;
                        break;
                    };
                    if un.op == Op::Dead {
                        continue;
                    }
                    if un.op == Op::Phi {
                        if monitor_named.get(u as usize).copied().unwrap_or(true) {
                            escapes_or_used = true;
                            break;
                        }
                        if visited.insert(u) {
                            phi_closure.push(u);
                            work.push(u);
                        }
                    } else {
                        escapes_or_used = true;
                        break;
                    }
                }
            }
            if escapes_or_used {
                continue;
            }

            // Verify any Op::CallThrew / Op::CatchEntryFlag hung off this `<init>`
            // only feeds dead edges, and neutralize its flag so `<init>` is unused.
            let mut flag_kills: Vec<NodeId> = Vec::new();
            if let Some(call_users) = users.get(&call_id) {
                let mut bad_call_user = false;
                for &u in call_users {
                    let Some(un) = self.graph.node_opt(u) else {
                        continue;
                    };
                    if un.op == Op::Dead {
                        continue;
                    }
                    if matches!(un.op, Op::CallThrew { .. }) {
                        flag_kills.push(u);
                    } else if un.op == Op::Phi
                        && un.ty == IrType::Memory
                        && un.inputs.get(1..).is_some_and(|s| s.contains(&call_id))
                    {
                        // Memory merge on exit of try/handler: will be spliced to `mem_in`.
                    } else if !matches!(un.op, Op::MonitorExit | Op::Phi)
                        && un.inputs.get(1).copied() == Some(call_id)
                    {
                        // Normal memory successor on the memory chain: will be spliced.
                    } else {
                        bad_call_user = true;
                        break;
                    }
                }
                if bad_call_user {
                    continue;
                }
            }
            let mut flag_bci_collision = false;
            if let Some(pc) = call_pc {
                for (fid, fn_node) in self.graph.nodes.iter().enumerate() {
                    if let Op::CatchEntryFlag { call_bci, .. } = fn_node.op {
                        if u32::try_from(pc).ok() == Some(call_bci) {
                            let fid = fid as NodeId;
                            if catch_entry_flag_owned_by_call(&self.graph, fid, call_id) {
                                flag_kills.push(fid);
                            } else {
                                flag_bci_collision = true;
                                break;
                            }
                        }
                    }
                }
            }
            if flag_bci_collision {
                continue;
            }

            let mut dead_set: HashSet<NodeId> = phi_closure.iter().copied().collect();
            dead_set.insert(new_id);
            let mut kill_set: HashSet<NodeId> = flag_kills.iter().copied().collect();
            kill_set.insert(call_id);

            let osr_bcis: HashSet<usize> = self
                .graph
                .nodes
                .iter()
                .filter_map(|n| match n.op {
                    Op::OsrEntryFlag { header_bci } => Some(header_bci as usize),
                    _ => None,
                })
                .collect();
            let osr_captures_dead = self.graph.safepoints.iter().any(|sp| {
                !sp.is_splice_state()
                    && osr_bcis.contains(&sp.bci)
                    && safepoint_names_dead_set(sp, &dead_set)
            });
            if osr_captures_dead {
                continue;
            }

            let mut live_snapshot_captures_dead = false;
            for (uid, unode) in self.graph.nodes.iter().enumerate() {
                let uid = uid as NodeId;
                if unode.op == Op::Dead || kill_set.contains(&uid) {
                    continue;
                }
                if let Some(si) = unode.frame_snapshot {
                    if self
                        .graph
                        .safepoints
                        .get(si as usize)
                        .is_some_and(|sp| safepoint_names_dead_set(sp, &dead_set))
                    {
                        live_snapshot_captures_dead = true;
                        break;
                    }
                }
                let guard_const_true = matches!(unode.op, Op::Guard { .. })
                    && unode
                        .inputs
                        .get(1)
                        .and_then(|&cid| self.graph.node_opt(cid))
                        .is_some_and(|cn| matches!(cn.op, Op::Const(v) if v != 0));
                if !guard_const_true
                    && !hoistable_local_throw_event_guard(self, unode, &kill_set, new_id)
                    && (!crate::ir_lower::node_cannot_deopt(&self.graph, unode)
                        || matches!(
                            unode.op,
                            Op::Call { .. }
                                | Op::IndyBridge { .. }
                                | Op::New { .. }
                                | Op::NewArray { .. }
                                | Op::MultiNewArray { .. }
                                | Op::NewCp { .. }
                                | Op::MonitorEnter
                                | Op::MonitorExit
                                | Op::Throw
                        ))
                {
                    let check_sp = |sp: &SafepointSnapshot| {
                        !sp.is_splice_state()
                            && sp
                                .locals
                                .iter()
                                .chain(sp.stack.iter())
                                .any(|id| *id != NO_NODE && dead_set.contains(id))
                    };
                    if let Some(si) = unode.frame_snapshot {
                        if self.graph.safepoints.get(si as usize).is_some_and(check_sp) {
                            live_snapshot_captures_dead = true;
                            break;
                        }
                    }
                    let pc_opt = match unode.op {
                        Op::Guard { bci } => Some(bci),
                        _ => unode.bytecode_pc,
                    };
                    if let Some(pc) = pc_opt {
                        if self.graph.safepoints.iter().any(|sp| sp.bci == pc && check_sp(sp)) {
                            live_snapshot_captures_dead = true;
                            break;
                        }
                    }
                }
            }
            if live_snapshot_captures_dead {
                continue;
            }

            if !flag_kills.is_empty() {
                let zero = self.iconst(0);
                for fk in flag_kills {
                    self.graph.replace_all_uses(fk, zero);
                    self.graph.kill(fk);
                }
            }

            let mem_in = call_node.inputs[1];
            self.graph.replace_all_uses(call_id, mem_in);
            self.graph.kill(call_id);

            for pid in phi_closure.iter().copied() {
                self.graph.replace_all_uses(pid, NO_NODE);
                self.graph.kill(pid);
            }
            self.graph.replace_all_uses(new_id, NO_NODE);
            self.graph.kill(new_id);
            let mut null_node: Option<NodeId> = None;
            for sp_idx in 0..self.graph.safepoints.len() {
                let needs_null = self.graph.safepoints[sp_idx]
                    .locals
                    .iter()
                    .chain(self.graph.safepoints[sp_idx].stack.iter())
                    .any(|id| dead_set.contains(id));
                if !needs_null {
                    continue;
                }
                let null_id = *null_node.get_or_insert_with(|| {
                    self.graph.add(Op::Const(0), IrType::Ref, vec![], None)
                });
                let sp = &mut self.graph.safepoints[sp_idx];
                for slot in sp.locals.iter_mut().chain(sp.stack.iter_mut()) {
                    if dead_set.contains(slot) {
                        *slot = null_id;
                    }
                }
            }
            elided_any = true;
        }

        if elided_any {
            let has_call_threw = self
                .graph
                .nodes
                .iter()
                .any(|n| matches!(n.op, Op::CallThrew { .. }));
            if !has_call_threw {
                self.graph.call_throw_sites.clear();
            }
            let has_catch_entry = self
                .graph
                .nodes
                .iter()
                .any(|n| matches!(n.op, Op::CatchEntryFlag { .. }));
            if !has_catch_entry {
                self.graph.catch_arm_sites.clear();
            }
        }
    }
}
