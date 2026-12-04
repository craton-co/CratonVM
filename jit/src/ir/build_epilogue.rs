//! Post-walk IR build verification and finalization epilogue.

use super::*;

impl IrBuilder {
    /// Runs post-walk structural audits and emits build censuses before returning the built IR graph.
    pub(in crate::ir) fn finish_build_epilogue(mut self, code_len: usize) -> Option<Graph> {
        // The walk is over: from here a refusal names its own pc or nothing
        // (round 12 wave 6, W5-2; see `set_splice_refusal_sink`).
        self.note_splice_refusal_pc(None, code_len);
        // A splice still open here means the walk left a relocated body without
        // passing its return — only reachable if the loop condition and the
        // splice bookkeeping disagree. The graph would be missing the caller
        // frame it saved, so refuse rather than emit it.
        if !self.splice.is_empty() {
            return ir_build_bail(line!(), code_len);
        }
        // See `splice_guard_seen`.
        if self.splice_guard_seen {
            self.note_splice_refusal_pc(self.splice_guard_pc, code_len);
            return ir_build_bail(line!(), self.splice_guard_pc.unwrap_or(code_len));
        }
        // A join the walk activated at the very end of the method (no
        // instruction after it to trip the per-instruction check).
        if self.unstructured_monitors {
            return ir_build_bail(line!(), code_len);
        }
        // OSR round (2026-10-06): arm tests and hoisted local-throw event guards.
        self.finish_osr_arm_checks();
        self.finish_local_throws_and_elide();
        // JIT round 21 wave 19 (lane lambda3fix, LAMBDA321-4): the loop-phi
        // receivers `lambda_impl_opcode` admitted before their back edges were
        // patched, asked again with every input in place.
        for (pc, receiver, proxy) in std::mem::take(&mut self.lambda_impl_phi_checks) {
            if !self.lambda_receiver_resolves_to(receiver, proxy) {
                if ir_bail_reporting() || crate::x64::dbg_jitc_enabled() {
                    eprintln!(
                        "[ir] lambda-impl-loop-slot refused at bytecode pc {pc} in {} -- a back \
                         edge feeds the receiver's loop phi another value \
                         (CRATONVM_JIT_IR_LAMBDA_IMPL_LOOP_SLOT)",
                        self.method_label.as_deref().unwrap_or("<unknown>"),
                    );
                }
                self.refuse(line!(), pc);
            }
        }
        // Same reason, for the refusals a bookkeeping helper latches: the last
        // `patch_loop_backedge` of a method is very often performed by the very
        // last instruction (the back edge of the outermost loop), so the
        // per-instruction check above never runs again. The site and pc are the
        // helper's own, not this line's, so the census names the real refusal.
        if let Some((site, at)) = self.build_refused {
            self.note_splice_refusal_pc(Some(at), code_len);
            return ir_build_bail(site, at);
        }
        // Every merge the pre-scan registered was either activated by the walk
        // or never reached; see `audit_unactivated_merges`.
        if let Some(lost_at) = self.audit_unactivated_merges() {
            self.note_splice_refusal_pc(Some(lost_at), code_len);
            return ir_build_bail(line!(), lost_at);
        }
        self.retire_untypeable_phis();
        self.emit_build_censuses();

        Some(self.graph)
    }
}
