// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {
    /// After a `getstatic` / `putstatic` node `id` whose helper may have run
    /// `<clinit>` (its class not proven initialized, so the lowering took the
    /// helper route): the post-call exit site an invoke gets
    /// ([`Self::maybe_emit_post_call_exit_site`]), its frame built from the
    /// access's own snapshot ([`Self::post_static_helper_exit_state`]). A `<clinit>` is Java code
    /// that can redefine a class this body spliced (item 1 of
    /// `interpreter-L6-a-compiled-frame-in-a-call-at-the-redefinition-keeps-its-old-splice-FIXED-20261007`,
    /// 2026-10-07; probe `I24PostHelperRedefinition.java`).
    /// Under [`ir_post_static_helper_exits_enabled`] and the conditions of
    /// the invoke's site.
    pub(in crate::ir_lower) fn maybe_emit_post_static_helper_exit_site(&mut self, id: NodeId) {
        let graph = self.graph;
        let Some(node) = graph.nodes.get(id as usize) else {
            return;
        };
        let (class_id, is_load) = match node.op {
            Op::LoadStatic { class_id, .. } => (class_id, true),
            Op::StoreStatic { class_id, .. } => (class_id, false),
            _ => return,
        };
        let Some(pc) = node.bytecode_pc else {
            return;
        };
        if !ir_post_static_helper_exits_enabled()
            || self.direct_helpers.class_is_initialized(class_id)
        {
            return;
        }
        let mode_admitted = match self.poll_mode_exits {
            IrPollModeExits::OsrDoor => true,
            IrPollModeExits::MethodEntry => Self::IR_ENTRY_POST_CALL_EXITS_ENABLED,
            IrPollModeExits::MethodEntryNamedOnly | IrPollModeExits::Off => false,
        };
        if !Self::IR_POST_CALL_EXITS_ENABLED
            || !mode_admitted
            || self.compile_id.id() == 0
            || self.post_call_exits_pending.len() >= Self::IR_POST_CALL_EXIT_SITES_MAX
            || self.buf.overflowed()
        {
            return;
        }
        let Some(frame_state) = self.post_static_helper_exit_state(id, pc, is_load) else {
            return;
        };
        self.emit_post_call_exit_site_for(frame_state);
    }

    /// The interpreter frame a `getstatic` / `putstatic` at `pc` (node `id`)
    /// returns into after its helper, resumed at the next instruction
    /// (`REEXECUTE` there): the access's own snapshot -- the one a deopt AT
    /// the access reads, kept because the helper can raise -- with the loaded
    /// value pushed, or the stored one popped, exactly as an invoke's site
    /// pops its arguments and pushes its result
    /// ([`Self::post_call_exit_state`]). Fail closed: the compiling method's
    /// own code only, the access's own (or only) snapshot at its bci, and
    /// every check [`Self::post_site_frame_state`] makes.
    pub(in crate::ir_lower) fn post_static_helper_exit_state(
        &self,
        id: NodeId,
        pc: usize,
        is_load: bool,
    ) -> Option<FrameState> {
        let sought = match self.poll_mode_exits {
            IrPollModeExits::OsrDoor => ir_osr_guard_exit_entries_enabled(),
            IrPollModeExits::MethodEntry => true,
            IrPollModeExits::MethodEntryNamedOnly | IrPollModeExits::Off => false,
        };
        if !sought || !crate::deopt_real_enabled() || self.pc_is_in_a_spliced_body(pc) {
            return None;
        }
        let graph = self.graph;
        let bytecode = self.poll_exit_bytecode.as_ref()?;
        if !matches!(bytecode.code.get(pc).copied(), Some(0xb2 | 0xb3)) {
            return None;
        }
        let next = pc + 3;
        if next >= bytecode.code_len {
            return None;
        }
        let bci = u32::try_from(next).ok()?;
        let node = graph.nodes.get(id as usize)?;
        let own = node
            .frame_snapshot
            .and_then(|si| graph.safepoints.get(si as usize))
            .filter(|sp| sp.bci == pc);
        let sp = match own {
            Some(sp) => sp,
            None => {
                if graph
                    .safepoints
                    .iter()
                    .filter(|sp| sp.bci == pc && !sp.is_splice_state())
                    .count()
                    != 1
                {
                    return self
                        .post_call_exit_refused(pc, "no single snapshot at the static access");
                }
                self.safepoint_first_by_bci
                    .get(&pc)
                    .and_then(|&si| graph.safepoints.get(si))?
            }
        };
        if sp.bci != pc {
            return None;
        }
        // `getstatic` consumes nothing and pushes the value; `putstatic`
        // consumes the value it stored.
        let keep = if is_load {
            sp.stack.len()
        } else {
            sp.stack.len().checked_sub(1)?
        };
        self.post_site_frame_state(id, pc, next, bci, sp, keep, is_load.then_some(id))
    }


    // ── Post-call exit sites (interpreter round i1 wave 28, lane L6) ──────
    //
    // Stage 3 of
    // `docs/feature-designs/profile-guided-inlining.md`:
    // the optimizing tier's twin of the single-pass OSR compile's post-call
    // exit (`x64/op_invoke.rs::emit_post_call_exit_site`, wave 27). After a
    // real call of an OSR-door compile, a five-byte `NOP` inside one 8-aligned
    // word; a class redefinition that withdraws the body rewrites it into a
    // `JMP` to a stub (`JitCache::force_withdrawn_exit_polls`), which asks the
    // safepoint slow path for the verdict alone (`POST_CALL_EXIT_VERDICT_ONLY`,
    // every register preserved) and, on "leave", jumps to the shared deopt
    // stub with an `OsrExit` point at the invoke's SUCCESSOR -- a frame whose
    // thread was inside the call (a parked peer, the redefining thread itself)
    // then leaves as soon as the call returns, before the rest of its
    // iteration runs a splice of the redefined class's old bytecode.
    //
    // The frame state is the invoke's own snapshot with the call's arguments
    // popped and its result pushed ([`Self::post_call_exit_state`]): an invoke
    // reads and writes no local, so its locals are the successor's. Every value
    // that snapshot names is PINNED by `plan_slots` (a call can deopt, so
    // `ea_ir_bridge::ir_prune_unconsumable_snapshots` keeps the invoke's
    // snapshot, and `plan_slots` gives every value a kept snapshot names a
    // colour of its own), so no value defined between its last use and the
    // site can share its home -- the colouring hazard the proposal's point 3
    // named does not arise for these values. The call's result is described
    // right after the node stored it.

    /// Kill switch for the optimizing tier's post-call exit sites. `false`
    /// emits no site, no stub and no point: every compile is byte-identical
    /// to wave 27's.
    pub(in crate::ir_lower) const IR_POST_CALL_EXITS_ENABLED: bool = true;

    /// Kill switch for post-call exit sites in a METHOD-ENTRY compile
    /// ([`IrPollModeExits::MethodEntry`]; interpreter round i1 wave 38, lane
    /// L3, the i24-L6 page's "optimizing METHOD-ENTRY body" item). `false`
    /// restores the OSR-door-only rule of waves 28-37: every method-entry
    /// compile is then byte-identical to wave 37's.
    ///
    /// Why a method-entry body may take one where waves 27-29 held back: the
    /// cost they named is the caller-held direct `CALL` of a `synchronized`
    /// callee (`jit_bridge::caller_held_body_is_closed`), which refuses any
    /// body with a deopt box. But both of that route's predicates also require
    /// the body to CALL NOTHING (`wrapped_body_attempt_never_reruns`:
    /// `_jit_invoke_infos`, the direct-callee entries, cycle cells and inline
    /// caches all empty), and a site exists only after an `Op::Call`, whose
    /// info the artifact keeps (`ir_call_infos` -> `_jit_invoke_infos`). A body
    /// that gets a site was already refused there, so the new box changes no
    /// binding. The exit is the method-entry back-edge poll exit's (wave 18):
    /// the same verdict bit (`SAFEPOINT_VERDICT_POLLING_BODY`), the same
    /// `OsrExit` point shape, the same stash sinks, which rebuild a NEW frame
    /// at the point's bci through `build_deopt_frame_inner`.
    pub(in crate::ir_lower) const IR_ENTRY_POST_CALL_EXITS_ENABLED: bool = true;

    /// At most this many post-call exit sites per compile; past the cap a call
    /// keeps wave 27's behaviour (its frame leaves at the next exit-capable
    /// back edge).
    ///
    /// 64 until interpreter round i2 wave 54 (lane L2), on the ground that a
    /// graph has at most `ir::IR_MAX_INVOKES` (64) calls. That bounds the
    /// method's OWN invokes only (`scan.invoke_ops`); since wave 47 a real
    /// call inside a spliced body gets a site too, and the splices add up to
    /// `IR_INLINE_MAX_TOTAL_BYTES` (1300) bytes of bytecode, so a method near
    /// the invoke budget that splices callees with calls ran out of sites and
    /// its last calls kept no exit. 512 is above any graph the two budgets
    /// admit (64 own calls, and at most one call per three spliced bytes);
    /// each site costs a five-byte `NOP`, a stub and a point, all proportional
    /// to the call it follows.
    pub(in crate::ir_lower) const IR_POST_CALL_EXIT_SITES_MAX: usize = 512;

    /// After the call node `id` was lowered: emit a post-call exit site when
    /// [`Self::post_call_exit_state`] describes the frame the call returns
    /// into. Only in a compile whose polls read a verdict -- an OSR-door
    /// compile, or since wave 38 a method-entry one
    /// ([`Self::IR_ENTRY_POST_CALL_EXITS_ENABLED`]) -- that reserved a compile
    /// id (the stub names its body to the verdict). Emits nothing and records
    /// nothing otherwise.
    pub(in crate::ir_lower) fn maybe_emit_post_call_exit_site(&mut self, id: NodeId) {
        let mode_admitted = match self.poll_mode_exits {
            IrPollModeExits::OsrDoor => true,
            IrPollModeExits::MethodEntry => Self::IR_ENTRY_POST_CALL_EXITS_ENABLED,
            // Wave 53 (lane L2): its graph has no call, and its boxes must be
            // poll exits only (`CompiledMethod::named_poll_exits_only`).
            IrPollModeExits::MethodEntryNamedOnly | IrPollModeExits::Off => false,
        };
        if !Self::IR_POST_CALL_EXITS_ENABLED
            || !mode_admitted
            || self.compile_id.id() == 0
            || self.post_call_exits_pending.len() >= Self::IR_POST_CALL_EXIT_SITES_MAX
            || self.buf.overflowed()
        {
            return;
        }
        let graph = self.graph;
        let Some(node) = graph.nodes.get(id as usize) else {
            return;
        };
        let Op::Call { info_ptr } = node.op else {
            return;
        };
        let Some(frame_state) = self.post_call_exit_state(id, info_ptr) else {
            return;
        };
        self.emit_post_call_exit_site_for(frame_state);
    }

}
