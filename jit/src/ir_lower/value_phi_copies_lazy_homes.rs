#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// JIT round 25 item 2, wave 4 (`CRATONVM_JIT_IR_LAZY_REF_HOMES`; the
    /// section above [`ir_lazy_ref_homes_enabled`]): choose the reference
    /// values whose definition stops storing their home, mark them
    /// home-dropped, and record, per hooked node in their ranges, which ones
    /// its helper calls spill and reload. Runs once, before the prologue.
    pub(in crate::ir_lower) fn plan_lazy_ref_homes(&mut self) {
        self.lazy_ref_home.clear();
        self.lazy_ref_sites.clear();
        self.lazy_new_ref_sites.clear();
        self.lazy_hook_regions.clear();
        self.lazy_ref_planned = 0;
        self.lazy_ref_blocked_by_calls = 0;
        self.lazy_ref_blocked_other = 0;
        if !(self.ref_residency_on && self.publish_at_def_on && self.phi_copy_regs_on) {
            return;
        }
        let graph = self.graph;
        let schedule = self.schedule;
        let plan = self.slot_plan;
        let n = graph.nodes.len();
        let Some(edges) = block_edge_positions(schedule, &plan.pos_of) else {
            return;
        };
        // Every position a collection may run at that is no hookable node:
        // non-allowlisted nodes and terminators, and back-edge polls (at the
        // terminator, which they precede, or the block's edge).
        let mut blocked_pos: Vec<usize> = Vec::new();
        // Wave 5: the blocking positions that are NOT a real call, for the
        // census of what a call-crossing extension would add.
        let mut other_pos: Vec<usize> = Vec::new();
        let mut hookable_at: Vec<(usize, NodeId)> = Vec::new();
        let mut aastore_at: std::collections::HashMap<usize, NodeId> =
            std::collections::HashMap::new();
        let mut putfield_at: std::collections::HashMap<usize, NodeId> =
            std::collections::HashMap::new();
        let gated_aastore_ready = self.aastore != 0
            && (self.gated_ir_aastore_gates().is_some() || self.ir_g1_aastore_plan().is_some());
        let putfield_defer_ready =
            self.mir_mode == MirMode::Off && !crate::x64::ir_ref_store_trace_enabled();
        let prim_store_gc_free = |nid: NodeId, node: &Node| -> bool {
            let Op::Store(kind) = node.op else {
                return false;
            };
            if matches!(kind, MemKind::Ref) {
                return false;
            }
            if self.ref_node_never_runs_gc(nid)
                || (self.node_id_cannot_deopt_here(nid, node) && self.putfield_int == 0)
            {
                return true;
            }
            let Some(base) = node.inputs.get(2).copied() else {
                return false;
            };
            let compact_prim_ok = self.reg_alloc_on
                && self.mir_mode == MirMode::Off
                && self.inline_prim_putfield_on
                && crate::x64::inline_putfield_enabled()
                && cratonvm_types::compact_ref_fields_enabled()
                && self.proven_fields_on
                && (!crate::x64::narrow_oops_block_inline_fields()
                    || crate::x64::zgc_armed_inline_primitive_fields_enabled())
                && crate::x64::trusted_oop_receiver_getfield_enabled()
                && self.node_has_resolved_inline_field_row(nid, node, false)
                && matches!(
                    graph.nodes.get(base as usize).map(|n| &n.op),
                    Some(Op::New {
                        class_id,
                        num_fields,
                    }) if cratonvm_types::compact_tlab_total_size(*class_id, *num_fields).is_some()
                );
            compact_prim_ok
        };
        let non_zgc_ref_aload_ok = |nid: NodeId, node: &Node| -> bool {
            node.op == Op::ArrayLoad(MemKind::Ref)
                && !cratonvm_types::narrow_oops_enabled()
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                && !self.zgc_plain_read_barrier_active()
                && (self.node_id_cannot_deopt_here(nid, node)
                    || (!self.implicit_throw_plans.contains_key(&nid)
                        && ((self.check_elision.null_elided(nid)
                            && self.check_elision.bounds_elided(nid))
                            || crate::ir_lower::const_array_bounds_proven(graph, node))))
        };
        let non_zgc_ref_aload_gc_free = |nid: NodeId, node: &Node| -> bool {
            node.op == Op::ArrayLoad(MemKind::Ref)
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                && !self.zgc_plain_read_barrier_active()
                && !self.implicit_throw_plans.contains_key(&nid)
        };
        let mut aload_deopt_at: std::collections::HashMap<usize, NodeId> =
            std::collections::HashMap::new();
        let mut guard_deopt_at: std::collections::HashMap<usize, NodeId> =
            std::collections::HashMap::new();
        for (b, block) in schedule.blocks.iter().enumerate() {
            for &id in &block.nodes {
                let Some(node) = graph.nodes.get(id as usize) else {
                    continue;
                };
                let Some(p) = plan.pos_of.get(id as usize).copied().flatten() else {
                    continue;
                };
                if non_zgc_ref_aload_ok(id, node) || prim_store_gc_free(id, node) {
                    continue;
                }
                let class = match lazy_ref_node_class(&node.op) {
                    LazyRefNodeClass::Transparent
                        if matches!(node.op, Op::Unbox { .. })
                            && !self.ref_node_never_runs_gc(id) =>
                    {
                        if matches!(
                            node.op,
                            Op::Unbox { op, .. } if op.is_load() && !op.is_ffm_element_read()
                        ) {
                            LazyRefNodeClass::Hookable
                        } else {
                            LazyRefNodeClass::Blocking
                        }
                    }
                    other => other,
                };
                match class {
                    LazyRefNodeClass::Transparent => {}
                    LazyRefNodeClass::Hookable if self.lazy_ref_site_ok(id) => {
                        hookable_at.push((p, id));
                    }
                    _ => {
                        if self.lazy_aastore_target(id, node, gated_aastore_ready) {
                            aastore_at.insert(p, id);
                        } else if self.lazy_putfield_target(id, node, putfield_defer_ready) {
                            putfield_at.insert(p, id);
                        } else if non_zgc_ref_aload_gc_free(id, node) {
                            aload_deopt_at.insert(p, id);
                        } else if matches!(node.op, Op::Guard { .. })
                            && self.lazy_ref_site_ok(id)
                            && node.inputs.get(1).is_none_or(|&c| {
                                self.test_guard_cond
                                    .get(c as usize)
                                    .copied()
                                    .flatten()
                                    .is_none()
                            })
                        {
                            guard_deopt_at.insert(p, id);
                        }
                        blocked_pos.push(p);
                        if !matches!(node.op, Op::Call { .. }) {
                            other_pos.push(p);
                        }
                    }
                }
            }
            let term_pos = block
                .terminator
                .and_then(|t| plan.pos_of.get(t as usize).copied().flatten());
            if let Some(t) = block.terminator {
                let calls = graph
                    .nodes
                    .get(t as usize)
                    .is_none_or(|n| !op_cannot_deopt(&n.op));
                if calls {
                    let p = term_pos.unwrap_or(edges.get(b).copied().unwrap_or(0));
                    blocked_pos.push(p);
                    other_pos.push(p);
                }
            }
            if block.successors.iter().any(|&s| s <= b) {
                if let Some(p) = term_pos.or_else(|| edges.get(b).copied()) {
                    blocked_pos.push(p);
                    other_pos.push(p);
                }
            }
        }
        blocked_pos.sort_unstable();
        other_pos.sort_unstable();
        let excluded: std::collections::HashSet<NodeId> =
            elide_excluded_ids().into_iter().collect();
        let mut chosen: Vec<NodeId> = Vec::new();
        let mut chosen_new: Vec<(NodeId, NodeId)> = Vec::new();
        let mut chosen_cold_new: Vec<(NodeId, NodeId)> = Vec::new();
        let mut chosen_cold_putfield: Vec<(NodeId, Vec<(NodeId, bool)>)> = Vec::new();
        let mut chosen_aastore_spills: std::collections::HashMap<NodeId, Vec<NodeId>> =
            std::collections::HashMap::new();
        let mut blocked_other = 0usize;
        let mut blocked_by_calls = 0usize;
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let (guard_bcis, entry_preheader_bcis) = self.opcost_guard_bcis();
        for id in 0..n {
            let Some(node) = graph.nodes.get(id) else {
                continue;
            };
            let Ok(nid) = NodeId::try_from(id) else {
                continue;
            };
            let inline_getfield_publishes_gpr = matches!(node.op, Op::Load(_))
                && !cratonvm_types::narrow_oops_enabled()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                && !node.is_volatile_access()
                && node.bytecode_pc.is_some_and(|pc| {
                    !graph.referent_load_pcs.contains(&pc) && self.getfield_no_keepalive_bit(pc) == 0
                })
                && (self.read_bounds_addr != 0
                    || self.gen_bounds_always_live()
                    || self.proven_fields_on)
                && self.node_has_resolved_inline_field_row(nid, node, true);
            let is_load = inline_getfield_publishes_gpr
                || (node.op == Op::ArrayLoad(MemKind::Ref)
                    && !cratonvm_types::narrow_oops_enabled()
                    && !crate::x64::zgc_ref_element_load_calls_helper()
                    && !crate::x64::zgc_read_barrier_blocks_inline_fields());
            let is_new = matches!(node.op, Op::New { .. } | Op::NewArray { .. });
            let deopt_named = self.deopt_named_reachable.get(id).copied().unwrap_or(true);
            if self.mir_mode != MirMode::Off
                || node.ty != IrType::Ref
                || (!is_load && !is_new)
                || excluded.contains(&nid)
                || self.home_dropped.get(id).copied().unwrap_or(false)
                || self.ls_managed.get(id).copied().unwrap_or(false)
                || self.phi_coalesced_src.get(id).copied().unwrap_or(false)
                || self.carry_names(nid)
                || self.carry_of.get(id).copied().flatten().is_some()
                || self.carry_deferred.get(id).copied().unwrap_or(false)
                || self.tail_carry_of.get(id).copied().flatten().is_some()
            {
                continue;
            }
            let Some(reg) = self.gp_reg_of.get(id).copied().flatten() else {
                continue;
            };
            if !IR_LOWER_LS_GPRS.contains(&reg)
                || IR_LS_CALLER_SAVED_GPRS.contains(&reg)
                || reg == DEOPT_ARG0
            {
                continue;
            }
            let Some(range) = plan.range.get(id).copied().flatten() else {
                continue;
            };
            if range.hi <= range.lo {
                continue;
            }
            let span_stays_straight_line_and_unclobbered = |lo: usize, hi: usize, r: u8| -> bool {
                let Some(&def_b) = schedule.node_to_block.get(id) else {
                    return false;
                };
                for (bk, &edge_pos) in edges.iter().enumerate() {
                    if bk <= def_b {
                        continue;
                    }
                    let blk_start = edges.get(bk.wrapping_sub(1)).map_or(0, |&prev| prev + 1);
                    if blk_start > hi || edge_pos <= lo {
                        continue;
                    }
                    let preds = &schedule.blocks[bk].predecessors;
                    let straight_line = preds.len() == 1
                        && preds[0] + 1 == bk
                        && !self.call_throw_entry_blocks.contains(&bk)
                        && !self.block_is_opaque_osr_arm(bk);
                    if !straight_line {
                        return false;
                    }
                }
                if self.biased_card_reg.is_some_and(|(br, _)| br == r) {
                    return false;
                }
                if (lo + 1..=hi).any(|lp| {
                    self.ls_at.get(lp).is_some_and(|ts| {
                        ts.iter().any(|t| t.destination() == Some((r, true)))
                    })
                }) {
                    return false;
                }
                (0..n).all(|w| {
                    if w == id {
                        return true;
                    }
                    if self.gp_reg_of.get(w).copied().flatten() == Some(r) {
                        if let Some(wp) = plan.pos_of.get(w).copied().flatten() {
                            if wp > lo && wp <= hi {
                                return false;
                            }
                        }
                        if graph.nodes.get(w).is_some_and(|wn| wn.op == Op::Phi) {
                            if let Some(&wb) = schedule.node_to_block.get(w) {
                                if wb > def_b {
                                    let blk_start =
                                        edges.get(wb.wrapping_sub(1)).map_or(0, |&p| p + 1);
                                    if blk_start <= hi
                                        && edges.get(wb).is_some_and(|&we| we > lo)
                                    {
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    if self.ls_managed.get(w).copied().unwrap_or(false)
                        && self.ls_split_registers(w as NodeId, true).contains(&r)
                    {
                        return plan
                            .range
                            .get(w)
                            .copied()
                            .flatten()
                            .is_some_and(|wr| wr.hi <= lo || wr.lo > hi);
                    }
                    true
                })
            };
            if is_new {
                let Some(&site) = aastore_at.get(&range.hi) else {
                    continue;
                };
                let sole_user_is_site = graph
                    .nodes
                    .iter()
                    .enumerate()
                    .all(|(uid, un)| {
                        un.op == Op::Dead
                            || !un.inputs.contains(&nid)
                            || uid == site as usize
                            || (prim_store_gc_free(uid as NodeId, un)
                                && (!deopt_named
                                    || self.node_id_cannot_deopt_here(uid as NodeId, un))
                                && un.inputs.get(2).copied() == Some(nid)
                                && !un.inputs.get(3..).is_some_and(|rest| rest.contains(&nid))
                                && plan
                                    .pos_of
                                    .get(uid)
                                    .copied()
                                    .flatten()
                                    .is_some_and(|up| up > range.lo && up < range.hi))
                    })
                    && self.dead_ref_clear_site_for(site).is_none()
                    && graph.nodes.get(site as usize).is_some_and(|sn| {
                        sn.inputs.get(4).copied() == Some(nid)
                            && (self.aastore_type_check == 0
                                || aastore_covariance_known_safe(graph, sn.inputs[2], nid))
                    });
                if !sole_user_is_site {
                    continue;
                }
                let first_blocked = blocked_pos.partition_point(|&p| p <= range.lo);
                if blocked_pos.get(first_blocked).is_some_and(|&p| p < range.hi) {
                    continue;
                }
                if !deopt_named {
                    if span_stays_straight_line_and_unclobbered(range.lo, range.hi, reg) {
                        chosen_new.push((nid, site));
                    }
                } else {
                    let sp_ok = self.elide_unnamed_homes_on
                        && self.planned_slot_off(nid).is_ok()
                        && self.deopt_image_holds_gpr(reg)
                        && self.graph.safepoints.iter().enumerate().all(|(si, sp)| {
                            let in_sb = sp.sb_virtual_nodes().any(|v| v == nid);
                            let names_id = in_sb
                                || sp.locals.contains(&nid)
                                || sp.stack.contains(&nid)
                                || sp.monitors.contains(&nid);
                            if !names_id {
                                return true;
                            }
                            if in_sb || poll_header_bcis.contains(&sp.bci) {
                                return false;
                            }
                            if sp_users[si].is_empty() {
                                !self.opcost_empty_sp_consulted(
                                    si,
                                    sp.bci,
                                    &guard_bcis,
                                    &entry_preheader_bcis,
                                )
                            } else {
                                sp_users[si].iter().all(|&(_, tid)| {
                                    tid == site && !self.implicit_throw_plans.contains_key(&tid)
                                })
                            }
                        });
                    if sp_ok && span_stays_straight_line_and_unclobbered(range.lo, range.hi, reg) {
                        chosen_cold_new.push((nid, site));
                    }
                }
                continue;
            }
            // No position in `(lo, hi]` a collection may run at, but the
            // hooked nodes' (plus `putfield_at` / covariance-safe `aastore_at`).
            let first_blocked = blocked_pos.partition_point(|&p| p <= range.lo);
            let mut blocked = false;
            let mut putfield_sites_in_span: Vec<NodeId> = Vec::new();
            let mut aastore_sites_in_span: Vec<NodeId> = Vec::new();
            let mut aload_deopt_sites_in_span: Vec<NodeId> = Vec::new();
            let mut guard_deopt_sites_in_span: Vec<NodeId> = Vec::new();
            for &p in &blocked_pos[first_blocked..] {
                if p > range.hi {
                    break;
                }
                if let Some(&pf) = putfield_at.get(&p) {
                    putfield_sites_in_span.push(pf);
                } else if let Some(&aa) = aastore_at.get(&p) {
                    aastore_sites_in_span.push(aa);
                } else if let Some(&al) = aload_deopt_at.get(&p) {
                    aload_deopt_sites_in_span.push(al);
                } else if p < range.hi {
                    if let Some(&gd) = guard_deopt_at.get(&p) {
                        guard_deopt_sites_in_span.push(gd);
                    } else {
                        blocked = true;
                        break;
                    }
                } else {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                let first_other = other_pos.partition_point(|&p| p <= range.lo);
                if other_pos.get(first_other).is_some_and(|&p| p <= range.hi) {
                    blocked_other += 1;
                } else {
                    blocked_by_calls += 1;
                }
                continue;
            }
            if !self.elide_unnamed_homes_on
                && putfield_sites_in_span.len() == 1
                && aastore_sites_in_span.is_empty()
                && guard_deopt_sites_in_span.is_empty()
            {
                let site = putfield_sites_in_span[0];
                if putfield_at.get(&range.hi) == Some(&site)
                    && span_stays_straight_line_and_unclobbered(range.lo, range.hi, reg)
                {
                    let sole_user_is_site = graph.nodes.iter().enumerate().all(|(uid, un)| {
                        un.op == Op::Dead || !un.inputs.contains(&nid) || uid == site as usize
                    }) && self.dead_ref_clear_site_for(site).is_none();
                    let same_blk = schedule.node_to_block.get(id).copied()
                        == schedule.node_to_block.get(site as usize).copied();
                    let deopt_site_only = !deopt_named
                        || (self.deopt_image_holds_gpr(reg)
                            && graph.nodes.get(site as usize).is_some_and(|sn| {
                                sn.inputs.get(2) == Some(&nid)
                                    && sn.bytecode_pc.is_some_and(|site_bci| {
                                        let site_rbci = self.resume_bci(site_bci);
                                        self.graph.catch_arm_sites.is_empty()
                                            && !self.bci_is_protected(site_bci)
                                            && !self.bci_is_protected(site_rbci)
                                            && self.graph.safepoints.iter().all(|sp| {
                                                !Self::safepoint_names_node(sp, nid)
                                                    || sp.bci == site_bci
                                                    || sp.bci == site_rbci
                                                    || (same_blk
                                                        && aload_deopt_sites_in_span.iter().any(
                                                            |&al| {
                                                                graph
                                                                    .nodes
                                                                    .get(al as usize)
                                                                    .and_then(|an| an.bytecode_pc)
                                                                    .is_some_and(|apc| {
                                                                        let arbci =
                                                                            self.resume_bci(apc);
                                                                        !self.bci_is_protected(apc)
                                                                            && !self
                                                                                .bci_is_protected(
                                                                                    arbci,
                                                                                )
                                                                            && (sp.bci == apc
                                                                                || sp.bci == arbci)
                                                                    })
                                                            },
                                                        ))
                                            })
                                    })
                            }));
                    if sole_user_is_site && deopt_site_only {
                        chosen_new.push((nid, site));
                        continue;
                    }
                }
            }
            if !putfield_sites_in_span.is_empty()
                || !aload_deopt_sites_in_span.is_empty()
                || !guard_deopt_sites_in_span.is_empty()
                || deopt_named
            {
                let mut sites: Vec<(NodeId, bool)> = Vec::new();
                sites.extend(putfield_sites_in_span.into_iter().map(|s| (s, true)));
                sites.extend(aastore_sites_in_span.into_iter().map(|s| (s, true)));
                sites.extend(aload_deopt_sites_in_span.into_iter().map(|s| (s, true)));
                sites.extend(guard_deopt_sites_in_span.into_iter().map(|s| (s, false)));
                let sp_ok = !deopt_named
                    || (!sites.is_empty()
                        && self.deopt_image_holds_gpr(reg)
                        && self.graph.safepoints.iter().enumerate().all(|(si, sp)| {
                            let in_sb = sp.sb_virtual_nodes().any(|v| v == nid);
                            let names_id = in_sb
                                || sp.locals.contains(&nid)
                                || sp.stack.contains(&nid)
                                || sp.monitors.contains(&nid);
                            if !names_id {
                                return true;
                            }
                            if in_sb || poll_header_bcis.contains(&sp.bci) {
                                return false;
                            }
                            if sp_users[si].is_empty() {
                                !self.opcost_empty_sp_consulted(
                                    si,
                                    sp.bci,
                                    &guard_bcis,
                                    &entry_preheader_bcis,
                                )
                            } else {
                                sp_users[si].iter().all(|&(_, tid)| {
                                    sites.iter().any(|&(s, _)| s == tid)
                                        && !self.implicit_throw_plans.contains_key(&tid)
                                })
                            }
                        }));
                if sp_ok
                    && !sites.is_empty()
                    && self.elide_unnamed_homes_on
                    && self.planned_slot_off(nid).is_ok()
                    && span_stays_straight_line_and_unclobbered(range.lo, range.hi, reg)
                {
                    chosen_cold_putfield.push((nid, sites));
                } else {
                    blocked_other += 1;
                }
                continue;
            }
            if !span_stays_straight_line_and_unclobbered(range.lo, range.hi, reg) {
                blocked_other += 1;
                continue;
            }
            if !aastore_sites_in_span.is_empty() {
                chosen_aastore_spills.insert(nid, aastore_sites_in_span);
            }
            chosen.push(nid);
        }
        self.lazy_ref_blocked_other += blocked_other;
        self.lazy_ref_blocked_by_calls += blocked_by_calls;
        if self.home_dropped.len() < n {
            self.home_dropped.resize(n, false);
        }
        self.lazy_ref_home = vec![false; n];
        for &v in &chosen {
            let i = v as usize;
            self.home_dropped[i] = true;
            self.lazy_ref_home[i] = true;
            let Some(range) = plan.range.get(i).copied().flatten() else {
                continue;
            };
            for &(p, site) in &hookable_at {
                if p > range.lo && p <= range.hi {
                    self.lazy_ref_sites.entry(site).or_default().push(v);
                }
            }
            if let Some(aas) = chosen_aastore_spills.get(&v) {
                for &site in aas {
                    self.lazy_ref_sites.entry(site).or_default().push(v);
                }
            }
        }
        for (v, sites) in chosen_cold_putfield {
            // `DeferredPutfieldTail::Helper` / `G1` calls `slot_of(base)` and `slot_of(value)`,
            // which require `home_dropped[v] == false`. Marking `is_cold_spill_only` drops the
            // hot `[rbp - off]` store while spilling on cold `to_helper` / deopt pads.
            self.cold_spill_nodes.insert(v);
            for &(site, needs_lazy_hook) in &sites {
                self.extra_dead_add_remats
                    .entry(site)
                    .or_default()
                    .push((v, 0, true));
                if needs_lazy_hook {
                    self.lazy_ref_sites.entry(site).or_default().push(v);
                }
            }
            if let Some(range) = plan.range.get(v as usize).copied().flatten() {
                for &(p, hsite) in &hookable_at {
                    if p > range.lo && p <= range.hi {
                        self.lazy_ref_sites.entry(hsite).or_default().push(v);
                    }
                }
            }
        }
        for &(v, site) in &chosen_new {
            let i = v as usize;
            self.home_dropped[i] = true;
            self.lazy_ref_home[i] = true;
            self.lazy_new_ref_sites.entry(site).or_default().push(v);
            let Some(range) = plan.range.get(i).copied().flatten() else {
                continue;
            };
            for &(p, hsite) in &hookable_at {
                if p > range.lo && p <= range.hi {
                    self.lazy_ref_sites.entry(hsite).or_default().push(v);
                }
            }
        }
        for (v, site) in chosen_cold_new {
            self.cold_spill_nodes.insert(v);
            self.extra_dead_add_remats
                .entry(site)
                .or_default()
                .push((v, 0, true));
            self.lazy_new_ref_sites.entry(site).or_default().push(v);
            let Some(range) = plan.range.get(v as usize).copied().flatten() else {
                continue;
            };
            for &(p, hsite) in &hookable_at {
                if p > range.lo && p <= range.hi {
                    self.lazy_ref_sites.entry(hsite).or_default().push(v);
                }
            }
        }
        let aastore_by_node: std::collections::HashSet<NodeId> =
            aastore_at.values().copied().collect();
        let putfield_by_node: std::collections::HashSet<NodeId> =
            putfield_at.values().copied().collect();
        self.plan_single_use_caller_saved_ref_homes(&aastore_by_node, &putfield_by_node, &excluded);
        self.lazy_ref_planned = chosen.len() + chosen_new.len();
    }

    fn lazy_aastore_target(&self, id: NodeId, node: &Node, gated_aastore_ready: bool) -> bool {
        gated_aastore_ready
            && matches!(node.op, Op::ArrayStore(MemKind::Ref))
            && self.lazy_ref_site_ok(id)
            && self.node_preserves_kept_ref_residency(id)
            && self.dead_ref_clear_site_for(id).is_none()
            && node.inputs.len() >= 5
            && (self.aastore_type_check == 0
                || aastore_covariance_known_safe(
                    self.graph,
                    node.inputs[2],
                    node.inputs[4],
                ))
    }

    fn lazy_putfield_target(&self, id: NodeId, node: &Node, putfield_defer_ready: bool) -> bool {
        putfield_defer_ready
            && matches!(node.op, Op::Store(MemKind::Ref))
            && self.lazy_ref_site_ok(id)
            && self.node_preserves_kept_ref_residency(id)
            && self.dead_ref_clear_site_for(id).is_none()
            && node.inputs.get(2).is_some_and(|&b| {
                (crate::x64::trusted_oop_receiver_getfield_enabled()
                    && self
                        .graph
                        .nodes
                        .get(b as usize)
                        .is_some_and(|bn| bn.ty == IrType::Ref))
                    || self.read_bounds_addr != 0
            })
    }

    /// Second-chance caller-saved `Ref` home assignment after `prepare_fusion_tables`
    /// frees registers previously held by now-fused index ops (e.g. `i+1` / `i+2`).
    pub(in crate::ir_lower) fn plan_post_fusion_caller_saved_ref_homes(&mut self) {
        if !(self.ref_residency_on && self.publish_at_def_on && self.phi_copy_regs_on) {
            return;
        }
        // Drop stale `(nid, 0, _)` pad remats whenever `nid`'s home was dropped
        // so `attach_add_pad_remats` never tries to read a dropped home word.
        if !self.extra_dead_add_remats.is_empty() {
            let home_dropped = &self.home_dropped;
            self.extra_dead_add_remats.retain(|_, list| {
                list.retain(|&(nid, imm, _)| {
                    !(imm == 0
                        && home_dropped
                            .get(nid as usize)
                            .copied()
                            .unwrap_or(false))
                });
                !list.is_empty()
            });
        }
        let gated_aastore_ready = self.aastore != 0
            && (self.gated_ir_aastore_gates().is_some() || self.ir_g1_aastore_plan().is_some());
        let putfield_defer_ready =
            self.mir_mode == MirMode::Off && !crate::x64::ir_ref_store_trace_enabled();
        let mut aastore_by_node = std::collections::HashSet::new();
        let mut putfield_by_node = std::collections::HashSet::new();
        for block in &self.schedule.blocks {
            for &id in &block.nodes {
                let Some(node) = self.graph.nodes.get(id as usize) else {
                    continue;
                };
                if self.lazy_aastore_target(id, node, gated_aastore_ready) {
                    aastore_by_node.insert(id);
                } else if self.lazy_putfield_target(id, node, putfield_defer_ready) {
                    putfield_by_node.insert(id);
                }
            }
        }
        let excluded: std::collections::HashSet<NodeId> =
            elide_excluded_ids().into_iter().collect();
        self.plan_single_use_caller_saved_ref_homes(&aastore_by_node, &putfield_by_node, &excluded);
    }

    /// Assign a free caller-saved GPR (`R8` or `R9`) to single-use `Ref` values
    /// (e.g. `o[i&7]`) feeding an inline deferred `Store(Ref)` or covariance-safe
    /// `ArrayStore(Ref)`, dropping their hot `[rbp - off]` store via `is_cold_spill_only`.
    fn plan_single_use_caller_saved_ref_homes(
        &mut self,
        aastore_by_node: &std::collections::HashSet<NodeId>,
        putfield_by_node: &std::collections::HashSet<NodeId>,
        excluded: &std::collections::HashSet<NodeId>,
    ) {
        if !(crate::ir_lower::promoted_pending_mark::ir_ls_caller_saved_admitted()
            && self.reg_alloc_on
            && self.mir_mode == MirMode::Off
            && self.elide_unnamed_homes_on
            && self.ref_residency_on
            && self.publish_at_def_on
            && self.gp_reg_of.len() >= self.graph.nodes.len())
        {
            return;
        }
        let (sp_users, poll_header_bcis) = self.collect_safepoint_trapping_users();
        let (guard_bcis, entry_preheader_bcis) = self.opcost_guard_bcis();
        let n = self.graph.nodes.len();
        // `plan_lazy_ref_homes` runs before `prepare_fusion_tables`, so `self.use_count`
        // may still be empty at runtime; compute value use counts from the graph then.
        let mut local_use_count: Vec<u32> = Vec::new();
        let use_count: &[u32] = if self.use_count.len() >= n {
            &self.use_count
        } else {
            local_use_count.resize(n, 0);
            for (uid, un) in self.graph.nodes.iter().enumerate() {
                for inp in self.value_flow.operands(uid as NodeId, un, false) {
                    if inp != NO_NODE {
                        if let Some(c) = local_use_count.get_mut(inp as usize) {
                            *c = c.saturating_add(1);
                        }
                    }
                }
            }
            &local_use_count
        };
        let fused_cmp_ready = self.fused_cmp.len() >= n;
        for id in 0..n {
            let Ok(nid) = NodeId::try_from(id) else {
                continue;
            };
            let Some(node) = self.graph.nodes.get(id) else {
                continue;
            };
            let producer_ok = (node.op == Op::ArrayLoad(MemKind::Ref)
                && !crate::x64::zgc_ref_element_load_calls_helper()
                && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                && !self.implicit_throw_plans.contains_key(&nid)
                && self.ref_node_never_runs_gc(nid))
                || (matches!(
                    node.op,
                    Op::Load(MemKind::Ref) | Op::New { .. } | Op::NewArray { .. }
                ) && self.node_preserves_kept_ref_residency(nid));
            let carry_for_putfield = self.carry_of.get(id).copied().flatten().is_some_and(|(r, user)| {
                r == RAX && user != NO_NODE && self.graph.nodes.get(user as usize).is_some_and(|un| {
                    un.op == Op::Store(MemKind::Ref)
                        && un.inputs.get(4) == Some(&nid)
                        && un.inputs.get(2) != Some(&nid)
                })
            });
            let carry_for_ref_cmp = self.carry_of.get(id).copied().flatten().is_some_and(|(r, user)| {
                r == RAX && user != NO_NODE && self.graph.nodes.get(user as usize).is_some_and(|un| {
                    matches!(un.op, Op::Cmp(CmpOp::Eq | CmpOp::Ne))
                        && un.inputs.len() == 2
                        && (un.inputs[0] == nid || un.inputs[1] == nid)
                })
            });
            let carry_admissible = carry_for_putfield || carry_for_ref_cmp;
            let carry_idx_ok = self.carry_of.get(id).copied().flatten().is_none() || carry_admissible;
            if node.ty != IrType::Ref
                || !producer_ok
                || self.gp_reg_of.get(id).copied().flatten().is_some()
                || self.ls_managed.get(id).copied().unwrap_or(false)
                || self.home_dropped.get(id).copied().unwrap_or(false)
                || self.is_cold_spill_only(nid)
                || self.site_named.get(id).copied().unwrap_or(false)
                || excluded.contains(&nid)
                || self.elide_excluded.get(id).copied().unwrap_or(false)
                || self.phi_coalesced_src.get(id).copied().unwrap_or(false)
                || self.carry_names(nid)
                || !carry_idx_ok
                || (self.carry_deferred.get(id).copied().unwrap_or(false) && !carry_admissible)
                || self.tail_carry_of.get(id).copied().flatten().is_some()
                || use_count.get(id).copied() != Some(1)
                || self.planned_slot_off(nid).is_err()
            {
                continue;
            }
            let Some(&b) = self.schedule.node_to_block.get(id) else {
                continue;
            };
            let Some(blk) = self.schedule.blocks.get(b) else {
                continue;
            };
            let Some(pos) = blk.nodes.iter().position(|&x| x == nid) else {
                continue;
            };
            let mut cons_opt = None;
            for (u_idx, &uid) in blk.nodes.iter().enumerate().skip(pos + 1) {
                if self
                    .graph
                    .nodes
                    .get(uid as usize)
                    .is_some_and(|un| un.op != Op::Dead && un.inputs.contains(&nid))
                {
                    cons_opt = Some((u_idx, uid));
                    break;
                }
            }
            let Some((cpos, cons)) = cons_opt else {
                continue;
            };
            let start_ls_pos = self.slot_plan.pos_of.get(id).copied().flatten();
            let range = self.slot_plan.range.get(id).copied().flatten().or_else(|| {
                let lo = start_ls_pos?;
                let hi = self
                    .slot_plan
                    .pos_of
                    .get(cons as usize)
                    .copied()
                    .flatten()
                    .unwrap_or(lo);
                Some(crate::ir_lower::LiveRange { lo, hi: hi.max(lo) })
            });
            let Some(range) = range else {
                continue;
            };
            let Some(cn) = self.graph.nodes.get(cons as usize) else {
                continue;
            };
            let is_putfield = putfield_by_node.contains(&cons)
                && cn.op == Op::Store(MemKind::Ref)
                && !self.implicit_throw_plans.contains_key(&cons)
                && self.lazy_ref_site_ok(cons)
                && ((cn.inputs.get(4) == Some(&nid) && cn.inputs.get(2) != Some(&nid))
                    || (cn.inputs.get(2) == Some(&nid) && cn.inputs.get(4) != Some(&nid)))
                && self.node_has_resolved_inline_field_row(cons, cn, true);
            let is_aastore = !is_putfield
                && aastore_by_node.contains(&cons)
                && cn.op == Op::ArrayStore(MemKind::Ref)
                && !self.implicit_throw_plans.contains_key(&cons)
                && self.lazy_ref_site_ok(cons)
                && self.node_preserves_kept_ref_residency(cons)
                && cn.inputs.get(4) == Some(&nid)
                && cn.inputs.get(2) != Some(&nid)
                && cn.inputs.get(3) != Some(&nid)
                && (self.aastore_type_check == 0
                    || aastore_covariance_known_safe(self.graph, cn.inputs[2], nid));
            let is_ref_cmp = !is_putfield
                && !is_aastore
                && matches!(cn.op, Op::Cmp(CmpOp::Eq | CmpOp::Ne))
                && cn.inputs.len() == 2
                && (cn.inputs[0] == nid || cn.inputs[1] == nid);
            if !is_putfield && !is_aastore && !is_ref_cmp {
                continue;
            }
            let mut cmp_guard_site: Option<NodeId> = None;
            let cmp_may_fuse = if fused_cmp_ready {
                self.fused_cmp.get(cons as usize).copied().unwrap_or(false)
            } else {
                use_count.get(cons as usize).copied() == Some(1)
                    && self.gp_reg_of.get(cons as usize).copied().flatten().is_none()
            };
            let (effective_end_pos, effective_hi) = if is_ref_cmp && cmp_may_fuse {
                if use_count.get(cons as usize).copied() != Some(1)
                    || self.gp_reg_of.get(cons as usize).copied().flatten().is_some()
                {
                    continue;
                }
                if let Some((g_idx, g_id)) = blk
                    .nodes
                    .iter()
                    .enumerate()
                    .skip(cpos + 1)
                    .find_map(|(idx, &uid)| {
                        self.graph
                            .nodes
                            .get(uid as usize)
                            .is_some_and(|un| un.op != Op::Dead && un.inputs.contains(&cons))
                            .then_some((idx, uid))
                    })
                {
                    let Some(gn) = self.graph.nodes.get(g_id as usize) else {
                        continue;
                    };
                    if !matches!(gn.op, Op::Guard { .. })
                        || gn.inputs.get(1) != Some(&cons)
                        || self.implicit_throw_plans.contains_key(&g_id)
                        || self
                            .test_guard_cond
                            .get(g_id as usize)
                            .copied()
                            .flatten()
                            .is_some()
                        || self
                            .test_guard_cond
                            .get(cons as usize)
                            .copied()
                            .flatten()
                            .is_some()
                    {
                        continue;
                    }
                    cmp_guard_site = Some(g_id);
                    let g_hi = self
                        .slot_plan
                        .pos_of
                        .get(g_id as usize)
                        .copied()
                        .flatten()
                        .unwrap_or(range.hi);
                    (g_idx, range.hi.max(g_hi))
                } else if let Some(tid) = blk.terminator.filter(|&tid| {
                    self.graph.nodes.get(tid as usize).is_some_and(|tn| {
                        tn.op == Op::If
                            && tn.inputs.get(1) == Some(&cons)
                            && self.caller_saved_survive_terminator(b)
                    })
                }) {
                    let t_hi = self
                        .slot_plan
                        .pos_of
                        .get(tid as usize)
                        .copied()
                        .flatten()
                        .unwrap_or(range.hi);
                    (blk.nodes.len(), range.hi.max(t_hi))
                } else if fused_cmp_ready {
                    continue;
                } else {
                    (cpos, range.hi)
                }
            } else {
                (cpos, range.hi)
            };
            let deopt_named = self.deopt_named_reachable.get(id).copied().unwrap_or(true);
            let mut intermediate_loads: Vec<NodeId> = Vec::new();
            let mut covered_deopt_sites: Vec<NodeId> = Vec::new();
            if is_putfield || is_aastore {
                covered_deopt_sites.push(cons);
            } else if let Some(g_id) = cmp_guard_site {
                covered_deopt_sites.push(g_id);
            }
            let span_transparent = blk.nodes[pos + 1..effective_end_pos]
                .iter()
                .enumerate()
                .all(|(rel, &mid)| {
                    if is_ref_cmp && pos + 1 + rel == cpos {
                        return true;
                    }
                    if self.implicit_throw_plans.contains_key(&mid) {
                        return false;
                    }
                    let Some(mn) = self.graph.nodes.get(mid as usize) else {
                        return false;
                    };
                    if matches!(mn.op, Op::Load(_)) {
                        let ok = !mn.is_volatile_access()
                            && self.getfield != 0
                            && self.lazy_ref_site_ok(mid)
                            && self.node_preserves_kept_ref_residency(mid);
                        if ok {
                            intermediate_loads.push(mid);
                            covered_deopt_sites.push(mid);
                        }
                        return ok;
                    }
                    let inline_ref_aload = mn.op == Op::ArrayLoad(MemKind::Ref)
                        && !crate::x64::zgc_ref_element_load_calls_helper()
                        && !crate::x64::zgc_read_barrier_blocks_inline_fields()
                        && !self.implicit_throw_plans.contains_key(&mid)
                        && self.ref_node_never_runs_gc(mid);
                    if inline_ref_aload {
                        return !deopt_named || self.node_id_cannot_deopt_here(mid, mn);
                    }
                    if !self.ref_node_never_runs_gc(mid) || !ir_op_caller_saved_transparent(mn) {
                        return false;
                    }
                    if !deopt_named || self.node_id_cannot_deopt_here(mid, mn) {
                        return true;
                    }
                    if matches!(mn.op, Op::Guard { .. })
                        && self
                            .test_guard_cond
                            .get(mid as usize)
                            .copied()
                            .flatten()
                            .is_none()
                        && mn.inputs.get(1).is_none_or(|&c| {
                            self.test_guard_cond
                                .get(c as usize)
                                .copied()
                                .flatten()
                                .is_none()
                        })
                    {
                        covered_deopt_sites.push(mid);
                        return true;
                    }
                    false
                });
            if !span_transparent {
                continue;
            }
            if deopt_named {
                let sp_ok = self.graph.safepoints.iter().enumerate().all(|(si, sp)| {
                    let in_sb = sp.sb_virtual_nodes().any(|v| v == nid);
                    let names_id = in_sb
                        || sp.locals.contains(&nid)
                        || sp.stack.contains(&nid)
                        || sp.monitors.contains(&nid);
                    if !names_id {
                        return true;
                    }
                    if in_sb || poll_header_bcis.contains(&sp.bci) {
                        return false;
                    }
                    if sp_users[si].is_empty() {
                        !self.opcost_empty_sp_consulted(
                            si,
                            sp.bci,
                            &guard_bcis,
                            &entry_preheader_bcis,
                        )
                    } else {
                        sp_users[si].iter().all(|&(_, tid)| {
                            covered_deopt_sites.contains(&tid)
                                && !self.implicit_throw_plans.contains_key(&tid)
                        })
                    }
                });
                if !sp_ok {
                    continue;
                }
            }
            let end_ls_pos = self
                .slot_plan
                .pos_of
                .get(blk.nodes.get(effective_end_pos).copied().unwrap_or(cons) as usize)
                .copied()
                .flatten();
            let effective_lo = start_ls_pos.unwrap_or(range.lo).max(range.lo);
            let span_hi = end_ls_pos.unwrap_or(effective_hi).min(effective_hi);
            let blk_ls_start = self.ls_block_start.get(b).copied();
            let picked = [8u8, 9u8].into_iter().find(|&reg| {
                if (is_putfield || is_aastore)
                    && reg == 9
                    && (self.ref_store_gates.is_none()
                        || is_aastore
                        || (node.op == Op::ArrayLoad(MemKind::Ref) && self.zgc_fused_gate.is_some()))
                {
                    return false;
                }
                if deopt_named && !self.deopt_image_holds_gpr(reg) {
                    return false;
                }
                if let (Some(slo), Some(shi)) = (start_ls_pos, end_ls_pos) {
                    if (slo + 1..=shi).any(|lp| {
                        self.ls_at.get(lp).is_some_and(|ts| {
                            ts.iter()
                                .any(|t| t.destination() == Some((reg, true)))
                        })
                    }) {
                        return false;
                    }
                }
                let ls_reg_written_before_slo = if let (Some(bstart), Some(slo)) = (blk_ls_start, start_ls_pos) {
                    (bstart..=slo).any(|lp| {
                        self.ls_at.get(lp).is_some_and(|ts| {
                            ts.iter().any(|t| t.destination() == Some((reg, true)))
                        })
                    })
                } else {
                    true
                };
                self.biased_card_reg.is_none_or(|(br, _)| br != reg)
                    && (0..n).all(|w| {
                        let fused_dropped = self.home_dropped.get(w).copied().unwrap_or(false)
                            && (self.fused_index_add.get(w).is_some_and(Option::is_some)
                                || self.fused_index_and.get(w).is_some_and(Option::is_some)
                                || self.fused_test_and.get(w).copied().unwrap_or(false)
                                || self.test_and_remat.get(w).copied().unwrap_or(false)
                                || self.fused_cmp.get(w).copied().unwrap_or(false)
                                || self.fused_i2l.get(w).copied().unwrap_or(false)
                                || self.elided_byte_mask_ands.contains_key(&(w as NodeId)));
                        if fused_dropped {
                            return true;
                        }
                        let direct_reg = self.gp_reg_of.get(w).copied().flatten() == Some(reg);
                        let split_reg = self.ls_managed.get(w).copied().unwrap_or(false)
                            && self.ls_split_registers(w as NodeId, true).contains(&reg);
                        if !direct_reg && !split_reg {
                            return true;
                        }
                        if self
                            .slot_plan
                            .range
                            .get(w)
                            .copied()
                            .flatten()
                            .is_some_and(|wr| wr.hi < effective_lo || wr.lo > span_hi)
                        {
                            return true;
                        }
                        if split_reg && !ls_reg_written_before_slo {
                            return true;
                        }
                        if direct_reg
                            && !self.ls_managed.get(w).copied().unwrap_or(false)
                            && IR_LS_CALLER_SAVED_GPRS.contains(&reg)
                            && !self.graph.nodes.get(w).is_some_and(|wn| wn.op == Op::Phi)
                        {
                            // Caller-saved R8/R9 never survive block boundaries.
                            if self.schedule.node_to_block.get(w).copied() != Some(b) {
                                return true;
                            }
                            if let Some(w_pos) = blk.nodes.iter().position(|&x| x as usize == w) {
                                if w_pos > effective_end_pos {
                                    return true;
                                }
                            }
                        }
                        false
                    })
            });
            let Some(reg) = picked else {
                continue;
            };
            let Some(reg_slot) = self.gp_reg_of.get_mut(id) else {
                continue;
            };
            *reg_slot = Some(reg);
            if let Some(carry) = self.carry_of.get_mut(id) {
                *carry = None;
            }
            if let Some(deferred) = self.carry_deferred.get_mut(id) {
                *deferred = false;
            }
            self.ls_caller_saved_values += 1;
            self.ls_caller_saved_on = true;
            self.cold_spill_nodes.insert(nid);
            if !is_ref_cmp || deopt_named {
                for site in covered_deopt_sites {
                    self.extra_dead_add_remats
                        .entry(site)
                        .or_default()
                        .push((nid, 0, true));
                }
            }
            if is_putfield {
                self.lazy_ref_sites.entry(cons).or_default().push(nid);
            } else if is_aastore {
                self.lazy_new_ref_sites.entry(cons).or_default().push(nid);
            }
            for mid in intermediate_loads {
                self.lazy_ref_sites.entry(mid).or_default().push(nid);
            }
        }
    }

    pub(in crate::ir_lower) fn emit_unbox_guards_at_base(
        &mut self,
        recv: NodeId,
        uop: crate::ir::UnboxOp,
        class_id: u32,
        bci: usize,
    ) -> (u8, bool) {
        let direct_base = if uop.is_load()
            && !uop.is_ffm_element_read()
            && !self.carry_names(recv)
            && !matches!(self.tail_carry, Some((p, _, _)) if p == recv)
        {
            self.resident_gpr(recv).filter(|&r| r != RAX && r != R11)
        } else {
            None
        };
        let base_reg = if let Some(reg) = direct_base {
            self.gp_reg_reads += 1;
            reg
        } else {
            self.gp_load_value(RAX, recv); // receiver
            RAX
        };
        let unbox_cse = crate::ir::ir_unbox_guard_cse_enabled();
        let class_proven = self.unbox_exact_class_proven(recv, class_id);
        let exact_if_non_null = self.unbox_exact_if_non_null(recv, class_id, class_proven);
        let non_null_proven = class_proven || self.receiver_already_non_null(recv);
        if !non_null_proven {
            // null -> deopt
            let rex = 0x48 | if base_reg >= 8 { 0x05 } else { 0 };
            let rm = base_reg & 7;
            self.buf.emit(&[rex, 0x85, 0xC0 | (rm << 3) | rm]); // TEST base_reg, base_reg
            self.emit_deopt_if_zero(bci, DeoptReason::NullCheck);
            self.note_receiver_non_null(recv);
        }

        // Tier proposal 27 phase 3 (round 11 wave 12, lane irexc): for
        // the FINAL `Integer`/`Long` the site's receiver is one, so a failure
        // of either guard below is a layout event, and the interpreter returns
        // the payload. Not so for `Atomic*` families: a subclass can override.
        let value_equivalent = matches!(
            uop,
            crate::ir::UnboxOp::IntValue | crate::ir::UnboxOp::LongValue
        );

        if !class_proven && !exact_if_non_null {
            let rm = base_reg & 7;
            // Reject arrays before comparing [base_reg+0] against class_id
            // (e.g. Integer[] stores element class_id = Integer at [base_reg+0]
            // while KIND_TAGS != 0).
            if !self.unbox_compact_proven(recv, class_id) {
                if base_reg >= 8 {
                    self.buf.emit_byte(0x41);
                }
                if rm == 4 {
                    self.buf.emit(&[
                        0xF6,
                        0x44,
                        0x24,
                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                        cratonvm_types::KIND_TAG_BYTE_MASK,
                    ]);
                } else {
                    self.buf.emit(&[
                        0xF6,
                        0x40 | rm,
                        cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8,
                        cratonvm_types::KIND_TAG_BYTE_MASK,
                    ]);
                }
                self.emit_value_equivalent_deopt_unless(
                    0x84, // JZ continue (0 = plain instance)
                    bci,
                    DeoptReason::ReceiverTypeChanged,
                    value_equivalent,
                );
            }
            // exact receiver class guard: CMP DWORD [base_reg+0], class_id
            if base_reg >= 8 {
                self.buf.emit_byte(0x41);
            }
            if rm == 4 {
                self.buf.emit(&[0x81, 0x7C, 0x24, 0x00]);
            } else {
                self.buf.emit(&[0x81, 0x78 | rm, 0x00]);
            }
            self.buf.emit(&class_id.to_le_bytes());
            self.emit_value_equivalent_deopt_unless(
                0x84, // JE continue
                bci,
                DeoptReason::ReceiverTypeChanged,
                value_equivalent,
            );
        }
        if unbox_cse {
            self.note_fused_exact_class_guard_proven(recv, class_id);
        }

        if !self.unbox_layout_epoch_proven() && self.emit_layout_epoch_cmp() {
            self.emit_value_equivalent_deopt_unless(
                0x84, // JE continue
                bci,
                DeoptReason::ReceiverTypeChanged,
                value_equivalent,
            );
            self.block_cse_mark_layout_epoch_checked();
        }
        if matches!(uop, crate::ir::UnboxOp::FieldRef(_)) {
            self.emit_ffm_element_read_bounds_live_deopt(bci);
        }
        if class_proven || exact_if_non_null {
            self.note_exact_class_compact_proven(recv, class_id, self.cur_lower_block);
        }
        (base_reg, value_equivalent)
    }
}
