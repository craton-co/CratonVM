// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Out-of-line cold deoptimization pads (§8.2) & optimizing OSR entry stubs (§10)
//! for `a64_ir_lower`.

use std::collections::HashSet;

use cratonvm_jit_aarch64::{Cond, FpReg, Reg, XZR};
use cratonvm_types::{ARRAY_DATA_OFFSET, ARRAY_LENGTH_OFFSET};

use crate::a64_masm::{
    FpMemWidth, GpMemWidth, MasmLabel, PcMarker, TargetRegs,
};
use crate::deopt::{
    DeoptAction, DeoptReason, DeoptimizationPoint, EliminatedValue, EliminationCause, FrameState,
    FrameValue, MonitorInfo, ResumeSemantics, VirtualObjectState,
};
use crate::ir::{IrType, MemKind, NodeId, Op, SafepointSnapshot, NO_NODE};

use super::regalloc::{
    root_bci_of_raw, AllocPlan, FP_SCRATCH0, PhysLoc, SCRATCH0, SCRATCH1, SCRATCH2, THREAD_REG,
};
use super::A64Lowerer;

enum PadSpill {
    Gpr { reg: Reg, pos_off: i32 },
    Fpr { vreg: FpReg, pos_off: i32, is_f32: bool },
    ConstRef { imm: u64, pos_off: i32 },
}

/// Pending out-of-line cold deopt pad queued during hot-body lowering.
pub(super) struct ColdDeoptReq {
    pub(super) pad_label: MasmLabel,
    pub(super) bci: usize,
    pub(super) reason: DeoptReason,
    pub(super) action: DeoptAction,
    pub(super) guard_node: Option<NodeId>,
    pub(super) site_node: Option<NodeId>,
    pub(super) site_loc: Option<(usize, usize)>,
}

/// Finalized cold deopt metadata awaiting exact `native_offset` resolution after
/// `A64Masm::finish`.
pub(super) struct EmittedDeoptPad {
    pub(super) marker: PcMarker,
    pub(super) point_box: Box<DeoptimizationPoint>,
}

/// Finalized OSR entry stub awaiting exact `stub_offset` resolution after
/// `A64Masm::finish`.
pub(super) struct EmittedOsrStub {
    pub(super) bci: u32,
    pub(super) marker: PcMarker,
    pub(super) needed_locals: u32,
    pub(super) kinds: Box<[u8]>,
    pub(super) is_opaque: bool,
}

#[derive(Clone, Copy, Debug)]
enum OsrRematSrc {
    Node(NodeId),
    LocalSlot(usize, IrType),
}

/// Hoisted preheader computation an OSR entry stub rematerializes before
/// jumping into the loop header.
#[derive(Clone, Debug)]
enum OsrRematStep {
    Add { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Sub { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Mul { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Shl { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Shr { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    UShr { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    And { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Or { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    Xor { dst: NodeId, a: OsrRematSrc, b: OsrRematSrc, is_32: bool },
    I2L { dst: NodeId, a: OsrRematSrc },
    L2I { dst: NodeId, a: OsrRematSrc },
    ArrayLength { dst: NodeId, arr: OsrRematSrc },
    ArrayLoad { dst: NodeId, kind: MemKind, arr: OsrRematSrc, idx: OsrRematSrc },
}

impl<'a> A64Lowerer<'a> {
    pub(super) fn push_cold_deopt(
        &mut self,
        bci: usize,
        reason: DeoptReason,
        action: DeoptAction,
    ) -> MasmLabel {
        self.push_cold_deopt_for_guard(bci, reason, action, None)
    }

    pub(super) fn push_cold_deopt_for_guard(
        &mut self,
        bci: usize,
        reason: DeoptReason,
        action: DeoptAction,
        guard_node: Option<NodeId>,
    ) -> MasmLabel {
        let pad_label = self.masm.new_label();
        let site_loc = guard_node
            .and_then(|gid| {
                let b = *self.schedule.node_to_block.get(gid as usize)?;
                if b >= self.schedule.blocks.len() {
                    return None;
                }
                let p = self.alloc.node_pos.get(gid as usize).copied().flatten()?;
                Some((b, p))
            })
            .or(self.cur_site_loc);
        self.cold_deopts.push(ColdDeoptReq {
            pad_label,
            bci,
            reason,
            action,
            guard_node,
            site_node: guard_node.or(self.cur_site_node),
            site_loc,
        });
        pad_label
    }

    pub(super) fn push_cold_deopt_at_header(
        &mut self,
        bci: usize,
        hdr_block: usize,
        reason: DeoptReason,
        action: DeoptAction,
    ) -> MasmLabel {
        let pad_label = self.masm.new_label();
        let site_loc = self
            .alloc
            .block_start
            .get(hdr_block)
            .map(|&s| (hdr_block, s + 1));
        self.cold_deopts.push(ColdDeoptReq {
            pad_label,
            bci,
            reason,
            action,
            guard_node: None,
            site_node: None,
            site_loc,
        });
        pad_label
    }

    fn node_defined_at_site(&self, sid: NodeId, site_loc: Option<(usize, usize)>) -> bool {
        let Some((site_block, site_pos)) = site_loc else {
            return true;
        };
        let blocks = self.schedule.blocks.len();
        if site_block >= blocks || sid == NO_NODE {
            return true;
        }
        // Scalar-replaced `Op::New`/`Op::NewArray` nodes are never emitted (and for
        // `ConditionalVirtualObject` may reside on a non-dominating diamond arm);
        // temporal dominance of their resolved fields and `non_null_cond` is checked
        // inside `resolve_node_for_pad` via `sr_resolve_virtual_object_fields_for`.
        if self.sr_map.is_some_and(|sr| sr.objects.contains_key(&sid)) {
            return true;
        }
        let Some(node) = self.graph.nodes.get(sid as usize) else {
            return true;
        };
        if matches!(node.op, Op::Const(_) | Op::ConstF(_) | Op::Param(_) | Op::Dead) {
            return true;
        }
        let Some(&def_block) = self.schedule.node_to_block.get(sid as usize) else {
            return true;
        };
        if def_block >= blocks {
            return true;
        }
        if def_block != site_block {
            return self.schedule.dom.dominates(def_block, site_block);
        }
        if matches!(node.op, Op::Phi) {
            return true;
        }
        match self.alloc.node_pos.get(sid as usize).copied().flatten() {
            Some(dp) => dp < site_pos,
            None => true,
        }
    }

    fn snapshot_defined_at_site(
        &self,
        snap: &SafepointSnapshot,
        site_loc: Option<(usize, usize)>,
        include_stack: bool,
    ) -> bool {
        if site_loc.is_none() {
            return true;
        }
        let stack_slice: &[NodeId] = if include_stack { &snap.stack } else { &[] };
        snap.locals
            .iter()
            .chain(stack_slice.iter())
            .chain(snap.monitors.iter())
            .copied()
            .chain(include_stack.then(|| snap.sb_virtual_nodes()).into_iter().flatten())
            .all(|sid| self.node_defined_at_site(sid, site_loc))
    }

    /// Emit all queued cold deoptimization pads out-of-line after the epilogue (§8.2).
    pub(super) fn emit_cold_deopt_pads(&mut self) {
        let reqs = std::mem::take(&mut self.cold_deopts);
        for req in reqs {
            if self.failed {
                return;
            }
            self.masm.bind(req.pad_label);
            let marker = self.masm.new_pc_marker();

            let raw_bci = req.bci;
            let resume_bci = root_bci_of_raw(raw_bci, self.spliced_ranges);
            let is_pending_exc = req.reason == DeoptReason::PendingException;
            let deopt_site: Option<(usize, NodeId)> = match (req.site_loc, req.site_node) {
                (Some((b, _)), Some(sn)) => Some((b, sn)),
                (Some((b, _)), None) if req.reason == DeoptReason::OsrExit => {
                    self.schedule.blocks.get(b).map(|blk| (b, blk.ctrl))
                }
                _ => None,
            };

            let (frame_state, pending_spills) = if is_pending_exc {
                let snap_opt = req
                    .site_node
                    .and_then(|nid| self.graph.nodes.get(nid as usize))
                    .and_then(|n| n.frame_snapshot)
                    .and_then(|si| self.graph.safepoints.get(si as usize))
                    .filter(|sp| {
                        !sp.is_splice_state()
                            && !sp.post_call_only
                            && sp.bci == resume_bci
                            && self.snapshot_defined_at_site(sp, req.site_loc, false)
                    })
                    .or_else(|| {
                        self.graph.safepoints.iter().find(|sp| {
                            !sp.is_splice_state()
                                && !sp.post_call_only
                                && !sp.copy_frame
                                && sp.bci == resume_bci
                                && self.snapshot_defined_at_site(sp, req.site_loc, false)
                        })
                    })
                    .or_else(|| {
                        self.graph.safepoints.iter().find(|sp| {
                            !sp.is_splice_state()
                                && !sp.post_call_only
                                && sp.bci == resume_bci
                                && self.snapshot_defined_at_site(sp, req.site_loc, false)
                        })
                    })
                    .or_else(|| {
                        self.graph
                            .safepoints
                            .iter()
                            .find(|sp| !sp.is_splice_state() && !sp.post_call_only && sp.bci == resume_bci)
                    });
                let Some(snap) = snap_opt else {
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[a64-lower-bail] {} protected throw site bci {resume_bci} has no flat root snapshot",
                            self.graph.scope_method_key
                        );
                    }
                    crate::bailout::record_bailout(&crate::bailout::Bailout::new(
                        crate::bailout::BailoutReason::UnsupportedShape(
                            "a64_ir_lower: protected throw site has no flat root snapshot",
                        ),
                    ));
                    self.failed = true;
                    return;
                };
                if !self.snapshot_defined_at_site(snap, req.site_loc, false) {
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[a64-lower-bail] {} PendingException frame bci {resume_bci} names value not defined at {:?}",
                            self.graph.scope_method_key, req.site_loc
                        );
                    }
                    crate::bailout::record_bailout(&crate::bailout::Bailout::new(
                        crate::bailout::BailoutReason::UnsupportedShape(
                            "a64_ir_lower: deopt frame names value not defined at site",
                        ),
                    ));
                    self.failed = true;
                    return;
                }
                let mut spilled_in_pad: HashSet<NodeId> = HashSet::new();
                let mut pending_spills: Vec<PadSpill> = Vec::new();
                let mut defined_vo: HashSet<usize> = HashSet::new();
                let mut building_vo: HashSet<NodeId> = HashSet::new();
                let locals = self.resolve_local_slots_for_pad(
                    &snap.locals,
                    deopt_site,
                    &mut spilled_in_pad,
                    &mut pending_spills,
                    &mut defined_vo,
                    &mut building_vo,
                );
                let monitors = self.resolve_monitors_for_pad(
                    snap,
                    deopt_site,
                    &mut spilled_in_pad,
                    &mut pending_spills,
                    &mut defined_vo,
                    &mut building_vo,
                );
                let fs = FrameState {
                    class_id: 0,
                    method_key: String::new(),
                    bci: u32::try_from(snap.bci).unwrap_or(u32::try_from(resume_bci).unwrap_or(0)),
                    locals,
                    stack: Vec::new(),
                    monitors,
                    caller: None,
                };
                let osr_virtuals =
                    self.graph.osr_compile && crate::deopt::osr_exception_exit_virtuals_enabled();
                if let Some(why) = crate::ir_lower::rethrow_frame_refusal(&fs, osr_virtuals) {
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[a64-lower-bail] {} PendingException frame bci {resume_bci} refused: {why}",
                            self.graph.scope_method_key
                        );
                    }
                    crate::bailout::record_bailout(&crate::bailout::Bailout::with_context(
                        crate::bailout::BailoutReason::UnsupportedShape(
                            "a64_ir_lower: protected throw site's exceptional frame cannot be published",
                        ),
                        format!("throw bci {resume_bci}: {why}"),
                    ));
                    self.failed = true;
                    return;
                }
                (fs, pending_spills)
            } else {
                let in_sync_window = req
                    .site_node
                    .is_some_and(|nid| self.sync_window_nodes.contains(&nid));
                let mut chain_accepted: Option<(FrameState, Vec<PadSpill>)> = None;
                if !in_sync_window {
                    let in_splice = self
                        .spliced_ranges
                        .iter()
                        .any(|&(s, e, _)| raw_bci >= s && raw_bci < e);
                    let has_guard_splice_at_raw = self
                        .graph
                        .safepoints
                        .iter()
                        .any(|s| s.is_guard_splice_state() && s.bci == raw_bci);
                    let graph_requires = self.graph.splice_chains_required
                        && (in_splice || has_guard_splice_at_raw)
                        && !self.inline_frame_sites.pc_resumes_flat_under_forwarder(
                            raw_bci,
                            &self.graph.opaque_forwarder_bases,
                        );
                    match self.splice_chain_snapshot_for_req(&req, raw_bci) {
                        None => {
                            if graph_requires {
                                crate::ir_lower::note_sync_window_refused_pc(raw_bci);
                                if crate::x64::dbg_jitc_enabled() {
                                    eprintln!(
                                        "[a64-lower-bail] {} spliced guard at combined pc {raw_bci} (reason {:?}) has no caller chain",
                                        self.graph.scope_method_key, req.reason
                                    );
                                }
                                crate::bailout::record_bailout(
                                    &crate::bailout::Bailout::with_context(
                                        crate::bailout::BailoutReason::Internal(
                                            "a64_ir_lower: a spliced guard after a chain-relaxed fence has no caller chain",
                                        ),
                                        format!("combined pc {raw_bci}"),
                                    ),
                                );
                                self.failed = true;
                                return;
                            }
                        }
                        Some((chain_snap, named)) => {
                            let required = named || graph_requires;
                            match self.try_build_splice_chain_frame_state(
                                chain_snap,
                                req.site_loc,
                                deopt_site,
                            ) {
                                Ok(pair) => chain_accepted = Some(pair),
                                Err(why) => {
                                    if required {
                                        crate::ir_lower::note_sync_window_refused_pc(raw_bci);
                                        if crate::x64::dbg_jitc_enabled() {
                                            eprintln!(
                                                "[a64-lower-bail] {} required caller chain at combined pc {raw_bci} (reason {:?}, site_node {:?}) failed: {why}",
                                                self.graph.scope_method_key, req.reason, req.site_node
                                            );
                                        }
                                        crate::bailout::record_bailout(
                                            &crate::bailout::Bailout::with_context(
                                                crate::bailout::BailoutReason::Internal(
                                                    "a64_ir_lower: a spliced guard's required caller chain cannot be published",
                                                ),
                                                format!("combined pc {raw_bci}: {why}"),
                                            ),
                                        );
                                        self.failed = true;
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(pair) = chain_accepted {
                    pair
                } else {
                    let flat_opt = req
                        .site_node
                        .and_then(|nid| self.graph.nodes.get(nid as usize))
                        .and_then(|n| n.frame_snapshot)
                        .and_then(|si| self.graph.safepoints.get(si as usize))
                        .filter(|sp| {
                            !sp.is_splice_state()
                                && !sp.post_call_only
                                && sp.bci == resume_bci
                                && self.snapshot_defined_at_site(sp, req.site_loc, true)
                        })
                        .or_else(|| {
                            self.graph.safepoints.iter().find(|sp| {
                                !sp.is_splice_state()
                                    && !sp.post_call_only
                                    && !sp.copy_frame
                                    && sp.bci == resume_bci
                                    && self.snapshot_defined_at_site(sp, req.site_loc, true)
                            })
                        })
                        .or_else(|| {
                            self.graph.safepoints.iter().find(|sp| {
                                !sp.is_splice_state()
                                    && !sp.post_call_only
                                    && sp.bci == resume_bci
                                    && self.snapshot_defined_at_site(sp, req.site_loc, true)
                            })
                        })
                        .or_else(|| {
                            self.graph
                                .safepoints
                                .iter()
                                .find(|sp| !sp.is_splice_state() && !sp.post_call_only && sp.bci == resume_bci)
                        });
                    match flat_opt {
                        Some(flat_snap) => {
                            if !self.snapshot_defined_at_site(flat_snap, req.site_loc, true) {
                                if crate::x64::dbg_jitc_enabled() {
                                    eprintln!(
                                        "[a64-lower-bail] {} flat deopt frame bci {resume_bci} (raw {raw_bci}, reason {:?}, site_node {:?}) names value not defined at {:?}",
                                        self.graph.scope_method_key, req.reason, req.site_node, req.site_loc
                                    );
                                }
                                crate::bailout::record_bailout(&crate::bailout::Bailout::new(
                                    crate::bailout::BailoutReason::UnsupportedShape(
                                        "a64_ir_lower: deopt frame names value not defined at site",
                                    ),
                                ));
                                self.failed = true;
                                return;
                            }
                            self.build_flat_deopt_frame_state(flat_snap, resume_bci, deopt_site)
                        }
                        None => (
                            FrameState {
                                class_id: 0,
                                method_key: String::new(),
                                // When no flat snapshot exists at `resume_bci` (e.g. hand-built
                                // unit-test fixtures or a pruned unreachable guard), `Unsupported`
                                // prevents the VM sink from fabricating blank mid-method locals.
                                bci: u32::try_from(resume_bci).unwrap_or(u32::MAX),
                                locals: vec![FrameValue::Unsupported],
                                stack: Vec::new(),
                                monitors: Vec::new(),
                                caller: None,
                            },
                            Vec::new(),
                        ),
                    }
                }
            };

            self.emit_pad_spills(&pending_spills);

            let is_chain_point = frame_state.caller.is_some();
            let point_bci = frame_state.bci;
            let flat_bci_matches_raw =
                !is_chain_point && point_bci != u32::MAX && (point_bci as usize) == raw_bci;

            let reason = if req.guard_node.is_some() && req.reason == DeoptReason::UncommonTrap {
                if is_chain_point && self.graph.class_loading_trap_pcs.contains(&raw_bci) {
                    DeoptReason::ClassLoading
                } else if flat_bci_matches_raw && self.graph.unstable_if_trap_pcs.contains(&raw_bci)
                {
                    DeoptReason::UnstableIf
                } else {
                    DeoptReason::UncommonTrap
                }
            } else {
                req.reason
            };

            let resume_spec_bci = u32::try_from(resume_bci).unwrap_or(0);
            let mut speculation_id = crate::deopt::speculation_id(resume_spec_bci, reason);
            if let Some(gid) = req.guard_node {
                if let Some(kind) = self
                    .graph
                    .predicate_guard_kinds
                    .iter()
                    .find(|&&(g, _)| g == gid)
                    .and_then(|&(_, k)| crate::deopt::PredicateKind::from_u8(k))
                {
                    if flat_bci_matches_raw && reason == DeoptReason::UncommonTrap {
                        speculation_id =
                            crate::deopt::predicate_speculation_id(resume_spec_bci, kind);
                    }
                }
                if let Some(kind) = self
                    .graph
                    .chain_predicate_guards
                    .iter()
                    .find(|&&(g, _)| g == gid)
                    .and_then(|&(_, k)| crate::deopt::PredicateKind::from_u8(k))
                {
                    if is_chain_point
                        && matches!(reason, DeoptReason::UncommonTrap | DeoptReason::UnstableIf)
                        && !frame_state.method_key.is_empty()
                    {
                        speculation_id = crate::deopt::chain_predicate_speculation_id(
                            &frame_state.method_key,
                            point_bci,
                            kind,
                        );
                    }
                }
            }

            let expected_throw = is_chain_point
                && !self.graph.splice_expected_throw.is_empty()
                && self
                    .graph
                    .splice_expected_throw
                    .iter()
                    .any(|(key, b, r)| {
                        *r == reason && *b == point_bci && *key == frame_state.method_key
                    });
            let semantics = ResumeSemantics::for_reason(reason).with_expected_throw(expected_throw);
            let point_box = Box::new(DeoptimizationPoint {
                native_offset: 0,
                bci: point_bci,
                reason,
                action: req.action,
                speculation_id,
                frame_state,
                semantics,
            });
            let point_ptr = (&*point_box) as *const DeoptimizationPoint as usize;

            // After `frame_state` has spilled every register-resident value to `[FP - off]`,
            // stamp `set_throw_bci` with this method's owner token on `PendingException` pads!
            if reason == DeoptReason::PendingException && self.helpers.set_throw_bci != 0 {
                let stamped = self.throw_stamp_word(u64::from(point_bci));
                self.masm.mov_imm64(Reg::X0, stamped);
                self.masm
                    .mov_imm64(TargetRegs::IP0, self.helpers.set_throw_bci as u64);
                self.masm.call_reg(TargetRegs::IP0);
            }

            // Call `ir_deopt_entry_named(point_ptr, FP, 0, compile_id)` -> `X0 = i64::MIN`!
            self.masm.mov_imm64(Reg::X0, point_ptr as u64);
            self.masm.mov_rr(Reg::X1, TargetRegs::FP);
            self.masm.mov_imm64(Reg::X2, 0);
            self.masm.mov_imm64(Reg::X3, u64::from(self.compile_id_val));
            let deopt_fn = crate::deopt::ir_deopt_entry_named as *const () as usize;
            self.masm.mov_imm64(TargetRegs::IP0, deopt_fn as u64);
            self.masm.call_reg(TargetRegs::IP0);
            self.masm.mov_imm64(Reg::X0, i64::MIN as u64);
            self.masm.b(self.epilogue_label);

            self.emitted_deopts.push(EmittedDeoptPad { marker, point_box });
        }
    }

    fn emit_pad_spills(&mut self, spills: &[PadSpill]) {
        for sp in spills {
            match *sp {
                PadSpill::Gpr { reg, pos_off } => {
                    self.masm
                        .str_gp(GpMemWidth::X64, reg, TargetRegs::FP, -pos_off);
                }
                PadSpill::Fpr {
                    vreg,
                    pos_off,
                    is_f32,
                } => {
                    let w = if is_f32 {
                        FpMemWidth::S32
                    } else {
                        FpMemWidth::D64
                    };
                    self.masm.str_fp(w, vreg, TargetRegs::FP, -pos_off);
                }
                PadSpill::ConstRef { imm, pos_off } => {
                    self.masm.mov_imm64(TargetRegs::IP0, imm);
                    self.masm
                        .str_gp(GpMemWidth::X64, TargetRegs::IP0, TargetRegs::FP, -pos_off);
                }
            }
        }
    }

    fn splice_chain_snapshot_for_req(
        &self,
        req: &ColdDeoptReq,
        raw_pc: usize,
    ) -> Option<(&'a SafepointSnapshot, bool)> {
        if !self.graph.safepoints.iter().any(|s| s.is_splice_state()) {
            return None;
        }
        if let Some(si) = req
            .site_node
            .and_then(|nid| self.graph.nodes.get(nid as usize))
            .and_then(|n| n.frame_snapshot)
        {
            return match self.graph.safepoints.get(si as usize) {
                Some(sp) if sp.is_splice_state() && sp.bci == raw_pc => Some((sp, true)),
                Some(_) => None,
                None => self
                    .graph
                    .safepoints
                    .iter()
                    .find(|s| s.is_guard_splice_state() && s.bci == raw_pc)
                    .map(|sp| (sp, false)),
            };
        }
        self.graph
            .safepoints
            .iter()
            .find(|s| s.is_guard_splice_state() && s.bci == raw_pc)
            .map(|sp| (sp, false))
    }

    fn try_build_splice_chain_frame_state(
        &self,
        snap: &SafepointSnapshot,
        site_loc: Option<(usize, usize)>,
        deopt_site: Option<(usize, NodeId)>,
    ) -> Result<(FrameState, Vec<PadSpill>), &'static str> {
        if !self.snapshot_defined_at_site(snap, site_loc, true) {
            return Err("deopt chain frame names value not defined at site");
        }
        let chain = snap
            .splice_scope
            .as_deref()
            .ok_or("not a chain snapshot")?;
        if self.graph.scope_method_key.is_empty() {
            return Err("the compiling method's key is unknown");
        }
        let n_scopes = chain.scopes.len();
        if n_scopes < 2 {
            return Err("a chain names no caller");
        }

        let mut spilled_in_pad: HashSet<NodeId> = HashSet::new();
        let mut pending_spills: Vec<PadSpill> = Vec::new();
        let mut defined_vo: HashSet<usize> = HashSet::new();
        let mut building_vo: HashSet<NodeId> = HashSet::new();

        // Resolve in `snap.locals` then `snap.stack` then `snap.monitors` order (innermost
        // to outermost, matching `ir_lower::resolve_frame_values`) so scalar-replaced
        // `VirtualObject` definitions precede later `VirtualObjectRef` back-references!
        let mut locals = self.resolve_local_slots_for_pad(
            &snap.locals,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        let mut stack = self.resolve_stack_slots_for_pad(
            &snap.stack,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        let monitors = self.resolve_monitors_for_pad(
            snap,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        if !snap.sb_virtual_builders.is_empty() {
            self.apply_sb_virtual_builders_for_pad(
                snap,
                deopt_site,
                &mut locals,
                &mut stack,
                &mut spilled_in_pad,
                &mut pending_spills,
                &mut defined_vo,
                &mut building_vo,
            );
        }

        let per_scope = chain
            .split(&locals, &stack)
            .ok_or("the chain's layout does not match its snapshot")?;
        if per_scope.len() != n_scopes {
            return Err("the chain's layout does not match its snapshot");
        }

        let mut monitors_opt = Some(monitors);
        let mut linked: Option<FrameState> = None;
        for (idx, (scope, (scope_locals, scope_stack))) in chain
            .scopes
            .iter()
            .zip(per_scope.into_iter())
            .enumerate()
            .rev()
        {
            let outermost = idx + 1 == n_scopes;
            let method_key = if outermost {
                self.graph.scope_method_key.clone()
            } else if scope.method_key.is_empty() {
                return Err("a spliced scope has no method key");
            } else {
                scope.method_key.clone()
            };
            linked = Some(FrameState {
                class_id: if outermost { 0 } else { scope.class_id },
                method_key,
                bci: scope.bci,
                locals: scope_locals.to_vec(),
                stack: scope_stack.to_vec(),
                monitors: if outermost {
                    monitors_opt.take().unwrap_or_default()
                } else {
                    Vec::new()
                },
                caller: linked.map(Box::new),
            });
        }
        let fs = linked.ok_or("an empty chain")?;
        if let Some(why) = crate::deopt::inlined_chain_refusal(&fs) {
            return Err(why);
        }
        Ok((fs, pending_spills))
    }

    fn build_flat_deopt_frame_state(
        &self,
        snap: &SafepointSnapshot,
        fallback_bci: usize,
        deopt_site: Option<(usize, NodeId)>,
    ) -> (FrameState, Vec<PadSpill>) {
        debug_assert!(!snap.is_splice_state());
        let mut spilled_in_pad: HashSet<NodeId> = HashSet::new();
        let mut pending_spills: Vec<PadSpill> = Vec::new();
        let mut defined_vo: HashSet<usize> = HashSet::new();
        let mut building_vo: HashSet<NodeId> = HashSet::new();

        let mut locals = self.resolve_local_slots_for_pad(
            &snap.locals,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        let mut stack = self.resolve_stack_slots_for_pad(
            &snap.stack,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        let monitors = self.resolve_monitors_for_pad(
            snap,
            deopt_site,
            &mut spilled_in_pad,
            &mut pending_spills,
            &mut defined_vo,
            &mut building_vo,
        );
        if !snap.sb_virtual_builders.is_empty() {
            self.apply_sb_virtual_builders_for_pad(
                snap,
                deopt_site,
                &mut locals,
                &mut stack,
                &mut spilled_in_pad,
                &mut pending_spills,
                &mut defined_vo,
                &mut building_vo,
            );
        }
        (
            FrameState {
                class_id: 0,
                method_key: String::new(),
                bci: u32::try_from(snap.bci).unwrap_or(u32::try_from(fallback_bci).unwrap_or(0)),
                locals,
                stack,
                monitors,
                caller: None,
            },
            pending_spills,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_sb_virtual_builders_for_pad(
        &self,
        sp: &SafepointSnapshot,
        deopt_site: Option<(usize, NodeId)>,
        locals: &mut [FrameValue],
        stack: &mut [FrameValue],
        spilled_in_pad: &mut HashSet<NodeId>,
        pending_spills: &mut Vec<PadSpill>,
        defined_vo: &mut HashSet<usize>,
        building_vo: &mut HashSet<NodeId>,
    ) {
        let mut next_id = self
            .graph
            .nodes
            .len()
            .max(defined_vo.iter().copied().max().map_or(0, |m| m + 1))
            .max(
                locals
                    .iter()
                    .chain(stack.iter())
                    .filter_map(|fv| match fv {
                        FrameValue::VirtualObject(v) => Some(v.id + 1),
                        FrameValue::VirtualObjectRef(id) => Some(*id + 1),
                        FrameValue::ConditionalVirtualObject(pair) => Some(pair.1.id + 1),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0),
            );
        for vb in &sp.sb_virtual_builders {
            let vid = next_id;
            next_id += 1;
            defined_vo.insert(vid);
            let mut field_values = Vec::with_capacity(vb.parts.len() * 2);
            for part in &vb.parts {
                match part {
                    crate::ir::SbVirtualPart::Literal { text } => {
                        for &ch in text {
                            field_values.push(FrameValue::Long(crate::deopt::SB_VIRTUAL_TAG_CHAR));
                            field_values.push(FrameValue::Int(i64::from(ch)));
                        }
                    }
                    crate::ir::SbVirtualPart::Value { kind, val } => {
                        field_values.push(FrameValue::Long(kind.virtual_tag()));
                        field_values.push(self.resolve_node_for_pad(
                            *val,
                            deopt_site,
                            spilled_in_pad,
                            pending_spills,
                            defined_vo,
                            building_vo,
                        ));
                    }
                }
            }
            let state = VirtualObjectState {
                id: vid,
                class_id: 0,
                num_fields: field_values.len(),
                field_values,
                array_element_type: Some(crate::deopt::VIRTUAL_STRING_BUILDER_ATYPE),
            };
            let mut placed = false;
            if let Some(s) = vb.stack_slot {
                if s < stack.len() {
                    stack[s] = FrameValue::VirtualObject(state.clone());
                    placed = true;
                }
            }
            if let Some(l) = vb.local_slot {
                if l < locals.len() {
                    locals[l] = if placed {
                        FrameValue::VirtualObjectRef(vid)
                    } else {
                        FrameValue::VirtualObject(state)
                    };
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_local_slots_for_pad(
        &self,
        raw_locals: &[NodeId],
        deopt_site: Option<(usize, NodeId)>,
        spilled_in_pad: &mut HashSet<NodeId>,
        pending_spills: &mut Vec<PadSpill>,
        defined_vo: &mut HashSet<usize>,
        building_vo: &mut HashSet<NodeId>,
    ) -> Vec<FrameValue> {
        let mut out = Vec::with_capacity(raw_locals.len());
        for &nid in raw_locals {
            if nid == NO_NODE {
                out.push(FrameValue::Undefined);
                continue;
            }
            out.push(self.resolve_node_for_pad(
                nid,
                deopt_site,
                spilled_in_pad,
                pending_spills,
                defined_vo,
                building_vo,
            ));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_stack_slots_for_pad(
        &self,
        raw_stack: &[NodeId],
        deopt_site: Option<(usize, NodeId)>,
        spilled_in_pad: &mut HashSet<NodeId>,
        pending_spills: &mut Vec<PadSpill>,
        defined_vo: &mut HashSet<usize>,
        building_vo: &mut HashSet<NodeId>,
    ) -> Vec<FrameValue> {
        let mut out = Vec::with_capacity(raw_stack.len());
        for &nid in raw_stack {
            if nid == NO_NODE {
                out.push(FrameValue::Undefined);
                continue;
            }
            out.push(self.resolve_node_for_pad(
                nid,
                deopt_site,
                spilled_in_pad,
                pending_spills,
                defined_vo,
                building_vo,
            ));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_monitors_for_pad(
        &self,
        snap: &SafepointSnapshot,
        deopt_site: Option<(usize, NodeId)>,
        spilled_in_pad: &mut HashSet<NodeId>,
        pending_spills: &mut Vec<PadSpill>,
        defined_vo: &mut HashSet<usize>,
        building_vo: &mut HashSet<NodeId>,
    ) -> Vec<MonitorInfo> {
        let mut out: Vec<MonitorInfo> = Vec::new();
        for (k, &nid) in snap.monitors.iter().enumerate() {
            if nid == NO_NODE {
                continue;
            }
            let is_elided = snap.monitor_elided(k)
                || self
                    .graph
                    .nodes
                    .get(nid as usize)
                    .is_some_and(|n| matches!(n.op, Op::Dead))
                || self.sr_map.is_some_and(|sr| sr.objects.contains_key(&nid));
            let obj_fv = self.resolve_node_for_pad(
                nid,
                deopt_site,
                spilled_in_pad,
                pending_spills,
                defined_vo,
                building_vo,
            );
            if !is_elided {
                if let Some(prev) = out.iter_mut().find(|m| !m.relock && m.object == obj_fv) {
                    prev.lock_depth = prev.lock_depth.saturating_add(1);
                    continue;
                }
            }
            out.push(MonitorInfo {
                object: obj_fv,
                lock_depth: 1,
                relock: is_elided,
            });
        }
        out
    }

    fn resolve_node_for_pad(
        &self,
        nid: NodeId,
        deopt_site: Option<(usize, NodeId)>,
        spilled_in_pad: &mut HashSet<NodeId>,
        pending_spills: &mut Vec<PadSpill>,
        defined_vo: &mut HashSet<usize>,
        building_vo: &mut HashSet<NodeId>,
    ) -> FrameValue {
        if self.alloc.self_lock_obj_off > 0
            && self
                .graph
                .method_self_lock
                .as_ref()
                .is_some_and(|l| l.monitor == nid)
        {
            return FrameValue::StackSlotRef(-self.alloc.self_lock_obj_off);
        }
        let idx = nid as usize;
        let Some(node) = self.graph.nodes.get(idx) else {
            return FrameValue::Unsupported;
        };

        // Scalar-replaced virtual object (checked against exact temporal gates & loop φs)!
        if let Some(sr) = self.sr_map {
            if let Some(vo) = sr.objects.get(&nid).cloned() {
                let vo_id = nid as usize;
                if building_vo.contains(&nid) {
                    return FrameValue::VirtualObjectRef(vo_id);
                }
                let deopt_block = deopt_site.map(|(b, _)| b);
                let site_span = deopt_site.map(|(_, s)| (s, s));
                let resolved_fields = match crate::ir_lower::sr_resolve_virtual_object_fields_for(
                    self.graph,
                    self.schedule,
                    sr,
                    nid,
                    &vo,
                    deopt_block,
                    site_span,
                ) {
                    Ok(v) => v,
                    Err(cause) => {
                        return FrameValue::MaterializationRequired(EliminatedValue::allocation(
                            nid,
                            vo.class_id,
                            cause,
                        ));
                    }
                };
                if defined_vo.contains(&vo_id) {
                    return FrameValue::VirtualObjectRef(vo_id);
                }
                let Some(field_nodes) = resolved_fields else {
                    defined_vo.insert(vo_id);
                    return FrameValue::VirtualObject(VirtualObjectState {
                        array_element_type: vo.array_element_type,
                        id: vo_id,
                        class_id: vo.class_id,
                        num_fields: vo.num_fields,
                        field_values: (0..vo.num_fields).map(|_| FrameValue::Int(0)).collect(),
                    });
                };
                building_vo.insert(nid);
                let mut field_values = Vec::with_capacity(vo.num_fields);
                for f_idx in 0..vo.num_fields {
                    let f_nid_opt = field_nodes.get(f_idx).copied().flatten();
                    match f_nid_opt {
                        Some(fid) if fid != NO_NODE => {
                            let fv = self.resolve_node_for_pad(
                                fid,
                                deopt_site,
                                spilled_in_pad,
                                pending_spills,
                                defined_vo,
                                building_vo,
                            );
                            if matches!(
                                fv,
                                FrameValue::Undefined
                                    | FrameValue::Unsupported
                                    | FrameValue::MaterializationRequired(_)
                            ) {
                                building_vo.remove(&nid);
                                let cause = if sr.objects.contains_key(&fid) {
                                    EliminationCause::NestedVirtualObject
                                } else {
                                    EliminationCause::ScalarReplacedObject
                                };
                                return FrameValue::MaterializationRequired(
                                    EliminatedValue::allocation(nid, vo.class_id, cause),
                                );
                            }
                            field_values.push(fv);
                        }
                        _ => {
                            field_values.push(FrameValue::Int(0));
                        }
                    }
                }
                building_vo.remove(&nid);
                let vo_state = VirtualObjectState {
                    array_element_type: vo.array_element_type,
                    id: vo_id,
                    class_id: vo.class_id,
                    num_fields: vo.num_fields,
                    field_values,
                };
                if let Some(cond_id) = vo.non_null_cond {
                    let derived_loc = deopt_site.map(|(b, sn)| {
                        let p = self
                            .alloc
                            .node_pos
                            .get(sn as usize)
                            .copied()
                            .flatten()
                            .unwrap_or_else(|| {
                                self.alloc
                                    .block_start
                                    .get(b)
                                    .copied()
                                    .unwrap_or(0)
                                    + 1
                            });
                        (b, p)
                    });
                    if !self.node_defined_at_site(cond_id, derived_loc) {
                        return FrameValue::MaterializationRequired(EliminatedValue::allocation(
                            nid,
                            vo.class_id,
                            EliminationCause::ScalarReplacedObject,
                        ));
                    }
                    let cond_fv = self.resolve_node_for_pad(
                        cond_id,
                        deopt_site,
                        spilled_in_pad,
                        pending_spills,
                        defined_vo,
                        building_vo,
                    );
                    if matches!(
                        cond_fv,
                        FrameValue::Undefined
                            | FrameValue::Unsupported
                            | FrameValue::MaterializationRequired(_)
                    ) {
                        return FrameValue::MaterializationRequired(EliminatedValue::allocation(
                            nid,
                            vo.class_id,
                            EliminationCause::ScalarReplacedObject,
                        ));
                    }
                    defined_vo.insert(vo_id);
                    return FrameValue::ConditionalVirtualObject(Box::new((cond_fv, vo_state)));
                }
                defined_vo.insert(vo_id);
                return FrameValue::VirtualObject(vo_state);
            }
        }

        if matches!(node.op, Op::Dead) {
            return FrameValue::MaterializationRequired(EliminatedValue::new(
                nid,
                EliminationCause::Unclassified,
            ));
        }

        // Compile-time constants need no stack slot at all!
        match node.op {
            Op::Const(imm) => {
                return match node.ty {
                    IrType::Int => FrameValue::Int(i64::from(imm as i32)),
                    IrType::Long => FrameValue::Long(imm),
                    IrType::Ref if imm == 0 => FrameValue::Object(0),
                    IrType::Ref => {
                        let Some(pos_off) =
                            self.alloc.safepoint_slot_of.get(idx).copied().flatten()
                        else {
                            return FrameValue::Unsupported;
                        };
                        if spilled_in_pad.insert(nid) {
                            pending_spills.push(PadSpill::ConstRef {
                                imm: imm as u64,
                                pos_off,
                            });
                        }
                        FrameValue::StackSlotRef(-pos_off)
                    }
                    _ => FrameValue::Unsupported,
                };
            }
            Op::ConstF(bits) => {
                return match node.ty {
                    IrType::Float => FrameValue::Float(u64::from(bits as u32)),
                    IrType::Double => FrameValue::Double(bits),
                    _ => FrameValue::Unsupported,
                };
            }
            _ => {}
        }

        let ty = node.ty;
        let loc = self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None);
        match loc {
            PhysLoc::Spill(pos_off) => Self::stack_slot_frame_value(ty, pos_off),
            PhysLoc::Gpr(reg) => {
                let Some(pos_off) = self.alloc.safepoint_slot_of.get(idx).copied().flatten() else {
                    return FrameValue::Unsupported;
                };
                if spilled_in_pad.insert(nid) {
                    pending_spills.push(PadSpill::Gpr { reg, pos_off });
                }
                Self::stack_slot_frame_value(ty, pos_off)
            }
            PhysLoc::Fpr(vreg) => {
                let Some(pos_off) = self.alloc.safepoint_slot_of.get(idx).copied().flatten() else {
                    return FrameValue::Unsupported;
                };
                if spilled_in_pad.insert(nid) {
                    pending_spills.push(PadSpill::Fpr {
                        vreg,
                        pos_off,
                        is_f32: ty == IrType::Float,
                    });
                }
                Self::stack_slot_frame_value(ty, pos_off)
            }
            PhysLoc::None => FrameValue::Unsupported,
        }
    }

    #[inline]
    fn stack_slot_frame_value(ty: IrType, pos_off: i32) -> FrameValue {
        let neg = -pos_off;
        match ty {
            IrType::Int => FrameValue::StackSlot(neg),
            IrType::Long => FrameValue::StackSlotLong(neg),
            IrType::Float => FrameValue::StackSlotFloat(neg),
            IrType::Double => FrameValue::StackSlotDouble(neg),
            IrType::Ref => FrameValue::StackSlotRef(neg),
            _ => FrameValue::Unsupported,
        }
    }

    /// Whether a cooperative loop-header poll at `bci` can soundly emit an optional
    /// `DeoptReason::OsrExit` pad (requires a non-spliced, non-promoted root-method
    /// snapshot at `bci` with zero held monitors and every referenced value resolvable).
    pub(super) fn can_emit_mode_exit_at(&self, hdr_block: usize, bci: usize) -> bool {
        if self.spliced_ranges.iter().any(|&(s, e, _)| bci >= s && bci < e) {
            return false;
        }
        if self.graph.promoted_cell_header_bcis.contains(&bci) {
            return false;
        }
        let Some(snap) = self
            .graph
            .safepoints
            .iter()
            .find(|s| s.bci == bci && !s.is_splice_state())
        else {
            return false;
        };
        if !snap.monitors.is_empty() || snap.monitor_elided_mask != 0 {
            return false;
        }
        let hdr_loc = self
            .alloc
            .block_start
            .get(hdr_block)
            .map(|&s| (hdr_block, s + 1));
        if !self.snapshot_defined_at_site(snap, hdr_loc, true) {
            return false;
        }
        let hdr_site = self
            .schedule
            .blocks
            .get(hdr_block)
            .map(|blk| (hdr_block, blk.ctrl));
        let mut visited_vo = HashSet::new();
        for &nid in snap.locals.iter().chain(snap.stack.iter()) {
            if nid != NO_NODE && !self.node_is_resumable_for_pad(nid, hdr_site, &mut visited_vo) {
                return false;
            }
        }
        true
    }

    fn node_is_resumable_for_pad(
        &self,
        nid: NodeId,
        deopt_site: Option<(usize, NodeId)>,
        visited_vo: &mut HashSet<NodeId>,
    ) -> bool {
        if self.alloc.self_lock_obj_off > 0
            && self
                .graph
                .method_self_lock
                .as_ref()
                .is_some_and(|l| l.monitor == nid)
        {
            return true;
        }
        let idx = nid as usize;
        let Some(node) = self.graph.nodes.get(idx) else {
            return false;
        };
        if let Some(sr) = self.sr_map {
            if let Some(vo) = sr.objects.get(&nid) {
                if !visited_vo.insert(nid) {
                    return true;
                }
                let Ok(fields_opt) = crate::ir_lower::sr_resolve_virtual_object_fields_for(
                    self.graph,
                    self.schedule,
                    sr,
                    nid,
                    vo,
                    deopt_site.map(|(b, _)| b),
                    deopt_site.map(|(_, s)| (s, s)),
                ) else {
                    return false;
                };
                if let Some(fields) = fields_opt {
                    for f_opt in &fields {
                        if let Some(fid) = *f_opt {
                            if fid != NO_NODE
                                && !self.node_is_resumable_for_pad(fid, deopt_site, visited_vo)
                            {
                                return false;
                            }
                        }
                    }
                }
                if let Some(cid) = vo.non_null_cond {
                    if !self.node_is_resumable_for_pad(cid, deopt_site, visited_vo) {
                        return false;
                    }
                }
                return true;
            }
        }
        if matches!(node.op, Op::Dead) {
            return false;
        }
        match node.op {
            Op::Const(imm) => {
                return matches!(node.ty, IrType::Int | IrType::Long)
                    || (node.ty == IrType::Ref && imm == 0);
            }
            Op::ConstF(_) => {
                return matches!(node.ty, IrType::Float | IrType::Double);
            }
            _ => {}
        }
        match self.alloc.loc_of.get(idx).copied().unwrap_or(PhysLoc::None) {
            PhysLoc::Spill(_) => true,
            PhysLoc::Gpr(_) | PhysLoc::Fpr(_) => {
                self.alloc.safepoint_slot_of.get(idx).copied().flatten().is_some()
            }
            PhysLoc::None => false,
        }
    }

    // ── Optimizing OSR Entry Stubs (§10) ──────────────────────────────────

    /// Emit optimizing OSR entry stubs for every eligible loop header (both opaque
    /// `Op::OsrEntryFlag` arms and plain natural-loop headers) in `schedule`.
    ///
    /// ABI (`CompiledMethod::ir_osr_enter`):
    ///   `extern "C" fn(ctx: i64, locals_ptr: *const i64) -> i64` (`X0 = ctx`, `X1 = locals_ptr`).
    pub(super) fn emit_osr_entry_stubs(&mut self) {
        // 1. Discover opaque OSR arms (`Proj(0)` of `If(_, OsrEntryFlag { header_bci })`).
        let mut opaque_arms: Vec<(usize, usize)> = Vec::new();
        let mut opaque_blocks: HashSet<usize> = HashSet::new();
        for bi in 0..self.schedule.blocks.len() {
            let ctrl = self.schedule.blocks[bi].ctrl;
            let Some(proj) = self.graph.nodes.get(ctrl as usize) else {
                continue;
            };
            let Op::Proj(which) = proj.op else {
                continue;
            };
            let flag = proj
                .inputs
                .first()
                .and_then(|&iff| self.graph.nodes.get(iff as usize))
                .filter(|iff| iff.op == Op::If)
                .and_then(|iff| iff.inputs.get(1))
                .and_then(|&cond| self.graph.nodes.get(cond as usize));
            let Some(Op::OsrEntryFlag { header_bci }) = flag.map(|n| &n.op) else {
                continue;
            };
            opaque_blocks.insert(bi);
            if which == 0 {
                opaque_arms.push((*header_bci, bi));
            }
        }

        let mut osr_locals_by_arm: std::collections::HashMap<NodeId, Vec<(u16, IrType)>> =
            std::collections::HashMap::new();
        if !opaque_arms.is_empty() {
            for n in &self.graph.nodes {
                if let Op::OsrLocal(i) = n.op {
                    if let Some(&c) = n.inputs.first() {
                        osr_locals_by_arm.entry(c).or_default().push((i, n.ty));
                    }
                }
            }
        }

        // Emit stubs for opaque OSR arms first!
        for &(bci, arm_block) in &opaque_arms {
            if self.failed {
                return;
            }
            if opaque_arms.iter().filter(|&&(b, _)| b == bci).count() > 1 {
                continue;
            }
            let Ok(bci_u32) = u32::try_from(bci) else {
                continue;
            };
            if self.emitted_osr_stubs.iter().any(|s| s.bci == bci_u32) {
                continue;
            }
            if self
                .graph
                .safepoints
                .iter()
                .find(|s| s.bci == bci && !s.is_splice_state())
                .is_some_and(|sp| sp.monitor_elided_mask != 0)
            {
                continue;
            }

            // Check `regalloc`'s authoritative `block_live_in[arm_block]` (which includes
            // `SafepointSnapshot`s, `fused_cmps`, and `elided_box_nodes` leaves!).
            let snap_opt = self
                .graph
                .safepoints
                .iter()
                .find(|s| s.bci == bci && !s.is_splice_state());
            let mut local_of_node: std::collections::HashMap<NodeId, usize> =
                std::collections::HashMap::new();
            if let Some(snap) = snap_opt {
                for (li, &nid) in snap.locals.iter().enumerate() {
                    if nid != NO_NODE {
                        local_of_node.entry(nid).or_insert(li);
                    }
                }
            }
            let entry_live = |nid: NodeId| -> bool {
                AllocPlan::bit_is_set(&self.alloc.block_live_in[arm_block], nid as usize)
            };
            let snap_all_entry_live = snap_opt.is_some_and(|sp| {
                sp.locals.iter().all(|&sid| {
                    sid == NO_NODE
                        || entry_live(sid)
                        || self
                            .graph
                            .nodes
                            .get(sid as usize)
                            .is_some_and(|n| matches!(n.op, Op::Const(_) | Op::ConstF(_)))
                })
            });
            let mut direct_seeds: Vec<(usize, NodeId)> = Vec::new();
            let mut extra_local_reads: Vec<(usize, IrType)> = Vec::new();
            let mut remat_steps: Vec<OsrRematStep> = Vec::new();
            let mut remat_ready: HashSet<NodeId> = local_of_node
                .keys()
                .copied()
                .filter(|&nid| entry_live(nid))
                .collect();
            let mut visiting: HashSet<NodeId> = HashSet::new();
            let mut ok = true;
            for id in 0..self.graph.nodes.len() {
                let nid = id as NodeId;
                if entry_live(nid) {
                    let node = &self.graph.nodes[id];
                    if matches!(
                        node.op,
                        Op::Const(_) | Op::ConstF(_) | Op::OsrMemory | Op::OsrEntryFlag { .. }
                    ) || !super::regalloc::node_defines_value(node.ty, &node.op)
                    {
                        continue;
                    }
                    if let Some(&li) = local_of_node.get(&nid) {
                        direct_seeds.push((li, nid));
                    } else if !self.plan_osr_remat(
                        nid,
                        &entry_live,
                        snap_all_entry_live,
                        &local_of_node,
                        &mut direct_seeds,
                        &mut extra_local_reads,
                        &mut remat_steps,
                        &mut remat_ready,
                        &mut visiting,
                    ) {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            if Self::remat_steps_have_checks(&remat_steps) {
                continue;
            }
            direct_seeds.sort_unstable_by_key(|&(li, nid)| (li, nid));
            direct_seeds.dedup();

            let arm_ctrl = self.schedule.blocks[arm_block].ctrl;
            let arm_locals = osr_locals_by_arm
                .get(&arm_ctrl)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut needed_locals: usize = arm_locals
                .iter()
                .map(|&(i, _)| usize::from(i) + 1)
                .max()
                .unwrap_or(0);
            for &(li, _) in &direct_seeds {
                if li + 1 > needed_locals {
                    needed_locals = li + 1;
                }
            }
            for &(li, _) in &extra_local_reads {
                if li + 1 > needed_locals {
                    needed_locals = li + 1;
                }
            }
            let mut kinds_vec = vec![0u8; needed_locals];
            for &(i, ty) in arm_locals {
                if let Some(k) = kinds_vec.get_mut(usize::from(i)) {
                    *k = crate::ir_osr_slot_kind(ty);
                }
            }
            for &(li, nid) in &direct_seeds {
                if let Some(k) = kinds_vec.get_mut(li) {
                    if *k == 0 {
                        *k = crate::ir_osr_slot_kind(self.graph.nodes[nid as usize].ty);
                    }
                }
            }
            for &(li, ty) in &extra_local_reads {
                if let Some(k) = kinds_vec.get_mut(li) {
                    if *k == 0 {
                        *k = crate::ir_osr_slot_kind(ty);
                    }
                }
            }

            if self.alloc.osr_scratch_slot_off <= 0 {
                self.failed = true;
                return;
            }
            let marker = self.masm.new_pc_marker();
            self.emit_common_frame_setup(true);

            // If any hoisted invariant needed seeding before the opaque arm, seed it now
            // while keeping `[FP - osr_scratch_slot_off]` intact for the arm's `Op::OsrLocal`s!
            if !direct_seeds.is_empty() || !remat_steps.is_empty() {
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    SCRATCH2,
                    TargetRegs::FP,
                    -self.alloc.osr_scratch_slot_off,
                );
                for &(li, nid) in &direct_seeds {
                    let byte_off = (li * 8) as i32;
                    let ty = self.graph.nodes[nid as usize].ty;
                    match ty {
                        IrType::Float => {
                            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                            self.masm.ldr_fp(FpMemWidth::S32, vd, SCRATCH2, byte_off);
                            self.finish_fpr_write(nid, vd);
                        }
                        IrType::Double => {
                            let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                            self.masm.ldr_fp(FpMemWidth::D64, vd, SCRATCH2, byte_off);
                            self.finish_fpr_write(nid, vd);
                        }
                        IrType::Int => {
                            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                            self.masm.ldr_gp(GpMemWidth::W32S, dst, SCRATCH2, byte_off);
                            self.finish_gpr_write(nid, dst);
                        }
                        _ => {
                            let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                            self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH2, byte_off);
                            self.finish_gpr_write(nid, dst);
                        }
                    }
                }
                self.cur_site_node = Some(arm_ctrl);
                self.cur_site_loc = Some((arm_block, self.alloc.block_start[arm_block] + 1));
                for step in &remat_steps {
                    self.emit_osr_remat_step(step, bci, arm_block);
                }
                self.cur_site_node = None;
                self.cur_site_loc = None;
            }

            self.masm.b(self.block_labels[arm_block]);
            self.emitted_osr_stubs.push(EmittedOsrStub {
                bci: bci_u32,
                marker,
                needed_locals: needed_locals as u32,
                kinds: kinds_vec.into_boxed_slice(),
                is_opaque: true,
            });
        }

        // 2. Emit non-opaque OSR stubs for remaining natural-loop headers!
        if !self.protected_ranges.is_empty() && self.osr_handler_reachable.is_none() {
            return;
        }
        let mut headers: Vec<usize> = self.alloc.loop_headers.iter().copied().collect();
        headers.sort_unstable();

        for hdr_block in headers {
            if self.failed {
                return;
            }
            if opaque_blocks.contains(&hdr_block) {
                continue;
            }
            let ctrl = self.schedule.blocks[hdr_block].ctrl;
            let Some(bci) = self.graph.nodes.get(ctrl as usize).and_then(|n| n.bytecode_pc) else {
                continue;
            };
            let Ok(bci_u32) = u32::try_from(bci) else {
                continue;
            };
            if let Some(blocked) = self.osr_handler_reachable {
                if blocked.contains(&bci_u32) {
                    continue;
                }
            }
            // Only emit one entry per `bci` (opaque arm wins if already emitted!).
            if self.emitted_osr_stubs.iter().any(|s| s.bci == bci_u32) {
                continue;
            }
            let Some(snap) = self
                .graph
                .safepoints
                .iter()
                .find(|s| s.bci == bci && !s.is_splice_state())
                .cloned()
            else {
                continue;
            };
            if snap.stack.iter().any(|&id| id != NO_NODE)
                || !snap.monitors.is_empty()
                || snap.monitor_elided_mask != 0
            {
                continue;
            }

            let mut local_of_node: std::collections::HashMap<NodeId, usize> =
                std::collections::HashMap::new();
            for (li, &nid) in snap.locals.iter().enumerate() {
                if nid != NO_NODE {
                    local_of_node.entry(nid).or_insert(li);
                }
            }

            let entry_live = |nid: NodeId| -> bool {
                let id = nid as usize;
                let is_live_hdr_phi = self.block_phis[hdr_block].contains(&nid)
                    && !matches!(
                        self.alloc.loc_of.get(id).copied().unwrap_or(PhysLoc::None),
                        PhysLoc::None
                    );
                is_live_hdr_phi
                    || AllocPlan::bit_is_set(&self.alloc.block_live_in[hdr_block], id)
            };
            let snap_all_entry_live = {
                let mut used_locs: Vec<PhysLoc> = Vec::new();
                let mut disjoint = true;
                for id in 0..self.graph.nodes.len() {
                    let nid = id as NodeId;
                    let in_snap = snap.locals.contains(&nid);
                    if entry_live(nid) || in_snap {
                        let n = &self.graph.nodes[id];
                        if matches!(
                            n.op,
                            Op::Const(_) | Op::ConstF(_) | Op::OsrMemory | Op::OsrEntryFlag { .. }
                        ) || !super::regalloc::node_defines_value(n.ty, &n.op)
                        {
                            continue;
                        }
                        let loc = self.alloc.loc_of.get(id).copied().unwrap_or(PhysLoc::None);
                        if matches!(loc, PhysLoc::None) {
                            if in_snap {
                                disjoint = false;
                                break;
                            }
                            continue;
                        }
                        if used_locs.contains(&loc) {
                            disjoint = false;
                            break;
                        }
                        used_locs.push(loc);
                    }
                }
                disjoint
            };

            let mut direct_seeds: Vec<(usize, NodeId)> = Vec::new();
            let mut extra_local_reads: Vec<(usize, IrType)> = Vec::new();
            let mut remat_steps: Vec<OsrRematStep> = Vec::new();
            let mut remat_ready: HashSet<NodeId> = local_of_node
                .keys()
                .copied()
                .filter(|&nid| entry_live(nid))
                .collect();
            let mut visiting: HashSet<NodeId> = HashSet::new();
            let mut ok = true;

            // Use `regalloc`'s authoritative `block_live_in[hdr_block]` PLUS live `Phi`s of
            // `hdr_block` so every register/slot live across safepoints or cold deopt pads
            // inside the loop is seeded on OSR entry!
            for id in 0..self.graph.nodes.len() {
                let nid = id as NodeId;
                if entry_live(nid) {
                    let node = &self.graph.nodes[id];
                    if matches!(
                        node.op,
                        Op::Const(_) | Op::ConstF(_) | Op::OsrMemory | Op::OsrEntryFlag { .. }
                    ) || !super::regalloc::node_defines_value(node.ty, &node.op)
                    {
                        continue;
                    }
                    if let Some(&li) = local_of_node.get(&nid) {
                        direct_seeds.push((li, nid));
                    } else if !self.plan_osr_remat(
                        nid,
                        &entry_live,
                        snap_all_entry_live,
                        &local_of_node,
                        &mut direct_seeds,
                        &mut extra_local_reads,
                        &mut remat_steps,
                        &mut remat_ready,
                        &mut visiting,
                    ) {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            if Self::remat_steps_have_checks(&remat_steps) {
                let hdr_loc = self
                    .alloc
                    .block_start
                    .get(hdr_block)
                    .map(|&s| (hdr_block, s + 1));
                if !self.snapshot_defined_at_site(&snap, hdr_loc, false) {
                    continue;
                }
                for (li, &nid) in snap.locals.iter().enumerate() {
                    if nid != NO_NODE
                        && !matches!(
                            self.alloc.loc_of.get(nid as usize).copied().unwrap_or(PhysLoc::None),
                            PhysLoc::None
                        )
                    {
                        direct_seeds.push((li, nid));
                    }
                }
            }
            direct_seeds.sort_unstable_by_key(|&(li, nid)| (li, nid));
            direct_seeds.dedup();

            let mut needed_locals: usize = 0;
            let mut kinds_vec = vec![0u8; snap.locals.len()];
            for &(li, nid) in &direct_seeds {
                if li + 1 > needed_locals {
                    needed_locals = li + 1;
                }
                if li < kinds_vec.len() {
                    kinds_vec[li] = crate::ir_osr_slot_kind(self.graph.nodes[nid as usize].ty);
                }
            }
            for &(li, ty) in &extra_local_reads {
                if li + 1 > needed_locals {
                    needed_locals = li + 1;
                }
                if li < kinds_vec.len() && kinds_vec[li] == 0 {
                    kinds_vec[li] = crate::ir_osr_slot_kind(ty);
                }
            }

            // ── Emit the OSR entry stub! ──
            let marker = self.masm.new_pc_marker();
            self.emit_common_frame_setup(true);

            if self.alloc.osr_scratch_slot_off <= 0 {
                self.failed = true;
                return;
            }
            self.masm.ldr_gp(
                GpMemWidth::X64,
                SCRATCH2,
                TargetRegs::FP,
                -self.alloc.osr_scratch_slot_off,
            );

            for &(li, nid) in &direct_seeds {
                let byte_off = (li * 8) as i32;
                let ty = self.graph.nodes[nid as usize].ty;
                match ty {
                    IrType::Float => {
                        let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                        self.masm.ldr_fp(FpMemWidth::S32, vd, SCRATCH2, byte_off);
                        self.finish_fpr_write(nid, vd);
                    }
                    IrType::Double => {
                        let vd = self.fpr_for_write(nid, FP_SCRATCH0);
                        self.masm.ldr_fp(FpMemWidth::D64, vd, SCRATCH2, byte_off);
                        self.finish_fpr_write(nid, vd);
                    }
                    IrType::Int => {
                        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                        self.masm.ldr_gp(GpMemWidth::W32S, dst, SCRATCH2, byte_off);
                        self.finish_gpr_write(nid, dst);
                    }
                    _ => {
                        let (dst, _) = self.gpr_for_write(nid, SCRATCH0);
                        self.masm.ldr_gp(GpMemWidth::X64, dst, SCRATCH2, byte_off);
                        self.finish_gpr_write(nid, dst);
                    }
                }
            }

            self.cur_site_node = Some(ctrl);
            self.cur_site_loc = Some((hdr_block, self.alloc.block_start[hdr_block] + 1));
            for step in &remat_steps {
                self.emit_osr_remat_step(step, bci, hdr_block);
            }
            self.cur_site_node = None;
            self.cur_site_loc = None;

            self.masm.str_gp(
                GpMemWidth::X64,
                XZR,
                TargetRegs::FP,
                -self.alloc.osr_scratch_slot_off,
            );

            if let Some(vec_lbl) = self.vec_entry_labels.get(&hdr_block).copied() {
                self.masm.b(vec_lbl);
            } else {
                self.masm.b(self.block_labels[hdr_block]);
            }

            let _ = THREAD_REG;
            self.emitted_osr_stubs.push(EmittedOsrStub {
                bci: bci_u32,
                marker,
                needed_locals: needed_locals as u32,
                kinds: kinds_vec.into_boxed_slice(),
                is_opaque: false,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_osr_remat_operand(
        &self,
        op_id: NodeId,
        entry_live: &dyn Fn(NodeId) -> bool,
        snap_all_entry_live: bool,
        local_of_node: &std::collections::HashMap<NodeId, usize>,
        direct_seeds: &mut Vec<(usize, NodeId)>,
        extra_local_reads: &mut Vec<(usize, IrType)>,
        steps: &mut Vec<OsrRematStep>,
        ready: &mut HashSet<NodeId>,
        visiting: &mut HashSet<NodeId>,
    ) -> Option<OsrRematSrc> {
        let node = self.graph.nodes.get(op_id as usize)?;
        if matches!(node.op, Op::Const(_) | Op::ConstF(_)) {
            return Some(OsrRematSrc::Node(op_id));
        }
        if !entry_live(op_id) {
            // `op_id` died in the preheader, so `loc_of[op_id]` may be reused by a live
            // header value! Read it directly from `locals_ptr` if it sits in `snap.locals`,
            // otherwise decline OSR cleanly rather than clobbering `loc_of[op_id]`.
            let &li = local_of_node.get(&op_id)?;
            extra_local_reads.push((li, node.ty));
            return Some(OsrRematSrc::LocalSlot(li, node.ty));
        }
        if self.plan_osr_remat(
            op_id,
            entry_live,
            snap_all_entry_live,
            local_of_node,
            direct_seeds,
            extra_local_reads,
            steps,
            ready,
            visiting,
        ) {
            Some(OsrRematSrc::Node(op_id))
        } else {
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_osr_remat(
        &self,
        nid: NodeId,
        entry_live: &dyn Fn(NodeId) -> bool,
        snap_all_entry_live: bool,
        local_of_node: &std::collections::HashMap<NodeId, usize>,
        direct_seeds: &mut Vec<(usize, NodeId)>,
        extra_local_reads: &mut Vec<(usize, IrType)>,
        steps: &mut Vec<OsrRematStep>,
        ready: &mut HashSet<NodeId>,
        visiting: &mut HashSet<NodeId>,
    ) -> bool {
        if !entry_live(nid) {
            return false;
        }
        if ready.contains(&nid) {
            if let Some(&li) = local_of_node.get(&nid) {
                direct_seeds.push((li, nid));
            }
            return true;
        }
        let Some(node) = self.graph.nodes.get(nid as usize) else {
            return false;
        };
        if matches!(node.op, Op::Const(_) | Op::ConstF(_)) {
            return true;
        }
        if !visiting.insert(nid) {
            return false;
        }
        let is_32 = node.ty == IrType::Int;
        let step = match node.op {
            Op::Add | Op::Sub | Op::Mul | Op::Shl | Op::Shr | Op::UShr | Op::And | Op::Or | Op::Xor
                if matches!(node.ty, IrType::Int | IrType::Long) && node.inputs.len() >= 2 =>
            {
                let (Some(a), Some(b)) = (
                    self.plan_osr_remat_operand(
                        node.inputs[0],
                        entry_live,
                        snap_all_entry_live,
                        local_of_node,
                        direct_seeds,
                        extra_local_reads,
                        steps,
                        ready,
                        visiting,
                    ),
                    self.plan_osr_remat_operand(
                        node.inputs[1],
                        entry_live,
                        snap_all_entry_live,
                        local_of_node,
                        direct_seeds,
                        extra_local_reads,
                        steps,
                        ready,
                        visiting,
                    ),
                ) else {
                    visiting.remove(&nid);
                    return false;
                };
                match node.op {
                    Op::Add => OsrRematStep::Add { dst: nid, a, b, is_32 },
                    Op::Sub => OsrRematStep::Sub { dst: nid, a, b, is_32 },
                    Op::Mul => OsrRematStep::Mul { dst: nid, a, b, is_32 },
                    Op::Shl => OsrRematStep::Shl { dst: nid, a, b, is_32 },
                    Op::Shr => OsrRematStep::Shr { dst: nid, a, b, is_32 },
                    Op::UShr => OsrRematStep::UShr { dst: nid, a, b, is_32 },
                    Op::And => OsrRematStep::And { dst: nid, a, b, is_32 },
                    Op::Or => OsrRematStep::Or { dst: nid, a, b, is_32 },
                    _ => OsrRematStep::Xor { dst: nid, a, b, is_32 },
                }
            }
            Op::I2L if !node.inputs.is_empty() => {
                let Some(a) = self.plan_osr_remat_operand(
                    node.inputs[0],
                    entry_live,
                    snap_all_entry_live,
                    local_of_node,
                    direct_seeds,
                    extra_local_reads,
                    steps,
                    ready,
                    visiting,
                ) else {
                    visiting.remove(&nid);
                    return false;
                };
                OsrRematStep::I2L { dst: nid, a }
            }
            Op::L2I if !node.inputs.is_empty() => {
                let Some(a) = self.plan_osr_remat_operand(
                    node.inputs[0],
                    entry_live,
                    snap_all_entry_live,
                    local_of_node,
                    direct_seeds,
                    extra_local_reads,
                    steps,
                    ready,
                    visiting,
                ) else {
                    visiting.remove(&nid);
                    return false;
                };
                OsrRematStep::L2I { dst: nid, a }
            }
            Op::ArrayLength if snap_all_entry_live => {
                let raw_arr = if node.inputs.len() >= 3 {
                    node.inputs[2]
                } else if !node.inputs.is_empty() {
                    node.inputs[0]
                } else {
                    visiting.remove(&nid);
                    return false;
                };
                let Some(arr) = self.plan_osr_remat_operand(
                    raw_arr,
                    entry_live,
                    snap_all_entry_live,
                    local_of_node,
                    direct_seeds,
                    extra_local_reads,
                    steps,
                    ready,
                    visiting,
                ) else {
                    visiting.remove(&nid);
                    return false;
                };
                OsrRematStep::ArrayLength { dst: nid, arr }
            }
            Op::ArrayLoad(kind)
                if snap_all_entry_live
                    && node.inputs.len() >= 4
                    && !(kind == MemKind::Ref
                        && (cratonvm_types::narrow_oops_enabled()
                            || cratonvm_types::jit_tlab_registration_required())) =>
            {
                let (Some(arr), Some(idx)) = (
                    self.plan_osr_remat_operand(
                        node.inputs[2],
                        entry_live,
                        snap_all_entry_live,
                        local_of_node,
                        direct_seeds,
                        extra_local_reads,
                        steps,
                        ready,
                        visiting,
                    ),
                    self.plan_osr_remat_operand(
                        node.inputs[3],
                        entry_live,
                        snap_all_entry_live,
                        local_of_node,
                        direct_seeds,
                        extra_local_reads,
                        steps,
                        ready,
                        visiting,
                    ),
                ) else {
                    visiting.remove(&nid);
                    return false;
                };
                OsrRematStep::ArrayLoad { dst: nid, kind, arr, idx }
            }
            _ => {
                visiting.remove(&nid);
                return false;
            }
        };
        visiting.remove(&nid);
        ready.insert(nid);
        steps.push(step);
        true
    }

    fn read_osr_remat_src(&mut self, src: OsrRematSrc, scratch: Reg) -> Reg {
        match src {
            OsrRematSrc::Node(nid) => self.gpr_for_read(nid, scratch),
            OsrRematSrc::LocalSlot(li, ty) => {
                self.masm.ldr_gp(
                    GpMemWidth::X64,
                    TargetRegs::IP0,
                    TargetRegs::FP,
                    -self.alloc.osr_scratch_slot_off,
                );
                let byte_off = (li * 8) as i32;
                let w = if ty == IrType::Int {
                    GpMemWidth::W32S
                } else {
                    GpMemWidth::X64
                };
                self.masm.ldr_gp(w, scratch, TargetRegs::IP0, byte_off);
                scratch
            }
        }
    }

    fn remat_steps_have_checks(steps: &[OsrRematStep]) -> bool {
        steps.iter().any(|s| {
            matches!(
                s,
                OsrRematStep::ArrayLength { .. } | OsrRematStep::ArrayLoad { .. }
            )
        })
    }

    fn emit_osr_remat_step(&mut self, step: &OsrRematStep, header_bci: usize, hdr_block: usize) {
        match *step {
            OsrRematStep::Add { dst, a, b, is_32 }
            | OsrRematStep::Sub { dst, a, b, is_32 }
            | OsrRematStep::Mul { dst, a, b, is_32 }
            | OsrRematStep::Shl { dst, a, b, is_32 }
            | OsrRematStep::Shr { dst, a, b, is_32 }
            | OsrRematStep::UShr { dst, a, b, is_32 }
            | OsrRematStep::And { dst, a, b, is_32 }
            | OsrRematStep::Or { dst, a, b, is_32 }
            | OsrRematStep::Xor { dst, a, b, is_32 } => {
                let ra = self.read_osr_remat_src(a, SCRATCH0);
                let rb = self.read_osr_remat_src(b, SCRATCH1);
                let (rd, _) = self.gpr_for_write(dst, SCRATCH0);
                self.masm.emit_raw(|e| match (step, is_32) {
                    (OsrRematStep::Add { .. }, true) => e.add_w(rd, ra, rb),
                    (OsrRematStep::Add { .. }, false) => e.add(rd, ra, rb),
                    (OsrRematStep::Sub { .. }, true) => e.sub_w(rd, ra, rb),
                    (OsrRematStep::Sub { .. }, false) => e.sub(rd, ra, rb),
                    (OsrRematStep::Mul { .. }, true) => e.mul_w(rd, ra, rb),
                    (OsrRematStep::Mul { .. }, false) => e.mul(rd, ra, rb),
                    (OsrRematStep::Shl { .. }, true) => e.lsl_w(rd, ra, rb),
                    (OsrRematStep::Shl { .. }, false) => e.lsl(rd, ra, rb),
                    (OsrRematStep::Shr { .. }, true) => e.asr_w(rd, ra, rb),
                    (OsrRematStep::Shr { .. }, false) => e.asr(rd, ra, rb),
                    (OsrRematStep::UShr { .. }, true) => e.lsr_w(rd, ra, rb),
                    (OsrRematStep::UShr { .. }, false) => e.lsr(rd, ra, rb),
                    (OsrRematStep::And { .. }, true) => e.and_w(rd, ra, rb),
                    (OsrRematStep::And { .. }, false) => e.and(rd, ra, rb),
                    (OsrRematStep::Or { .. }, true) => e.orr_w(rd, ra, rb),
                    (OsrRematStep::Or { .. }, false) => e.orr(rd, ra, rb),
                    (_, true) => e.eor_w(rd, ra, rb),
                    (_, false) => e.eor(rd, ra, rb),
                });
                self.finish_gpr_write(dst, rd);
            }
            OsrRematStep::I2L { dst, a } | OsrRematStep::L2I { dst, a } => {
                let ra = self.read_osr_remat_src(a, SCRATCH0);
                let (rd, _) = self.gpr_for_write(dst, SCRATCH0);
                self.masm.sxtw(rd, ra);
                self.finish_gpr_write(dst, rd);
            }
            OsrRematStep::ArrayLength { dst, arr } => {
                let r_arr = self.read_osr_remat_src(arr, SCRATCH0);
                let pad = self.push_cold_deopt_at_header(
                    header_bci,
                    hdr_block,
                    DeoptReason::OsrExit,
                    DeoptAction::Reinterpret,
                );
                self.masm.cbz(r_arr, pad);
                let (rd, _) = self.gpr_for_write(dst, SCRATCH0);
                self.masm
                    .ldr_gp(GpMemWidth::W32S, rd, r_arr, ARRAY_LENGTH_OFFSET as i32);
                self.finish_gpr_write(dst, rd);
            }
            OsrRematStep::ArrayLoad { dst, kind, arr, idx } => {
                let r_arr = self.read_osr_remat_src(arr, SCRATCH0);
                let r_idx = self.read_osr_remat_src(idx, SCRATCH1);
                let pad_null = self.push_cold_deopt_at_header(
                    header_bci,
                    hdr_block,
                    DeoptReason::OsrExit,
                    DeoptAction::Reinterpret,
                );
                self.masm.cbz(r_arr, pad_null);
                let pad_oob = self.push_cold_deopt_at_header(
                    header_bci,
                    hdr_block,
                    DeoptReason::OsrExit,
                    DeoptAction::Reinterpret,
                );
                self.masm
                    .ldr_gp(GpMemWidth::W32U, SCRATCH2, r_arr, ARRAY_LENGTH_OFFSET as i32);
                self.masm.cmp_rr(r_idx, SCRATCH2, true);
                self.masm.b_cond(Cond::HS, pad_oob);

                self.masm
                    .add_imm64(SCRATCH2, r_arr, ARRAY_DATA_OFFSET as i64);
                match kind {
                    MemKind::Float | MemKind::Double => {
                        let vd = self.fpr_for_write(dst, FP_SCRATCH0);
                        let is_f32 = kind == MemKind::Float;
                        self.masm.emit_raw(|e| {
                            if is_f32 {
                                e.ldr_s_reg_sxtw_lsl2(vd, SCRATCH2, r_idx);
                            } else {
                                e.ldr_d_reg_sxtw_lsl3(vd, SCRATCH2, r_idx);
                            }
                        });
                        self.finish_fpr_write(dst, vd);
                    }
                    _ => {
                        let (rd, _) = self.gpr_for_write(dst, SCRATCH2);
                        self.masm.emit_raw(|e| match kind {
                            MemKind::Byte => e.ldrsb_x_reg_sxtw(rd, SCRATCH2, r_idx),
                            MemKind::Short => e.ldrsh_x_reg_sxtw_lsl1(rd, SCRATCH2, r_idx),
                            MemKind::Char => e.ldrh_reg_sxtw_lsl1(rd, SCRATCH2, r_idx),
                            MemKind::Int => e.ldrsw_reg_sxtw_lsl2(rd, SCRATCH2, r_idx),
                            _ => e.ldr_x_reg_sxtw_lsl3(rd, SCRATCH2, r_idx),
                        });
                        self.finish_gpr_write(dst, rd);
                    }
                }
            }
        }
    }
}
