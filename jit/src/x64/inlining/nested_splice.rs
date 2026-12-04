// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl Compiler {

    /// Splice a body into a body: `try_emit_inline_site`'s rollback contract,
    /// for a call site whose pc lives in a CALLEE's bytecode space.
    ///
    /// Two things differ from the outer wrapper, both because the pc is a
    /// callee pc:
    ///
    ///  * no `push_inline_scope`. A scope is built by `build_frame_state_at`,
    ///    which reads the ENCLOSING method's locals at a bci — and a callee pc
    ///    indexes a different bytecode. There is no honest frame to record
    ///    here, so none is recorded.
    ///
    ///    **M1 closed half of that; round 10 wave 7 closed the other half, and
    ///    what keeps this rule in place is now a different, smaller thing.**
    ///    `current_bytecode_owner` / `resume_bci_for` give a point published
    ///    inside a splice the right IDENTITY and the right BCI SPACE, and
    ///    `build_frame_state_at` now builds its CONTENTS to the callee's own
    ///    geometry instead of reading the enclosing method's `local_liveness` /
    ///    `local_kinds` / `sr_local_prov_at` at a foreign pc. So a scope built
    ///    here would no longer be wrong about its contents — it would be
    ///    `[Unsupported; max_locals]`, i.e. an honest "cannot be described".
    ///
    ///    What is still missing at THIS level is the geometry itself: the
    ///    enclosing splice's `InlineCalleeScope` is the one on the stack, so a
    ///    frame captured here would be sized to the OUTER callee's `max_locals`
    ///    and measured against the OUTER callee's stack floor. Recording one
    ///    means pushing this level's own scope, and the reason not to is
    ///    unchanged: nothing here has a use for it, and an unused scope on the
    ///    stack is a scope `inline_caller_chain` would attach to points that
    ///    are not inside this body.
    ///  * consequently the postcondition stays the STRICT one the outer
    ///    wrapper used before inline scopes existed: any deopt metadata at all
    ///    refuses the nested splice. Nothing on this path publishes (the
    ///    invoke arm deliberately omits `snapshot_pre_intrinsic_call`, precise
    ///    exception frames and inlining are mutually exclusive, and every
    ///    trap-carrying opcode is refused by the resolver), so the rule is
    ///    inert — which is exactly why it is cheap to keep as a ratchet
    ///    against a future edit that starts publishing.
    ///
    /// A `false` return leaves the emitter byte-identical to before the
    /// attempt, so the invoke arm falls through to the ordinary dispatch call.
    pub(super) fn try_emit_nested_inline(
        &mut self,
        site: &crate::InlineSite,
        enclosing: &crate::InlineSite,
    ) -> bool {
        // Everything the rollback below restores (`SpliceCheckpoint`),
        // including the inline-frame row count this level's rows are
        // discarded back to.
        let checkpoint = self.splice_checkpoint();
        // The scope a post-call exit site INSIDE this nested body leaves
        // through (`op_invoke.rs::NestedSpliceLevel`; nothing under
        // `CRATONVM_JIT_SP_NESTED_POST_CALL_SPLICE_EXITS=0`). Read by those
        // sites only -- not pushed on `inline_scope_stack`, for the reason
        // above -- and popped on both exits below.
        let level = self.capture_nested_splice_level(enclosing, site, self.inline_walk_at.0);
        let pushed_level = level.is_some();
        if let Some(level) = level {
            self.sp_nested_splice_levels.push(level);
        }

        // `try_emit_inline_body` reads no per-pc state off `self` for the
        // OUTER pc it is handed — it uses it only for the `CRATONVM_DBG_JITC`
        // trace — so passing the enclosing splice's pc keeps that trace
        // pointing at the caller-visible call site.
        let outer_pc = self.dbg_last_pc;
        // The inline-frame scope for this level. `entry_bci` is the
        // ENCLOSING callee's pc -- `inline_walk_at.0`, read HERE, before
        // `try_emit_inline_body` overwrites it and does not restore it.
        push_inline_frame_scope(
            inline_site_label(site),
            site.class_id,
            site.hidden,
            self.inline_walk_at.0,
        );
        note_sp_row_census_mark(self.buf.pos());
        // The callee-local oop scope `try_emit_inline_body` pushes lives
        // exactly as long as this nested body is being emitted -- the same
        // contract `try_emit_inline_site` keeps for a top-level splice, and
        // for the same reasons, on BOTH exits.
        //
        // This wrapper used to leave it behind. Every scope a nested splice
        // pushed then stayed open for the rest of the ENCLOSING body, and
        // three things read that stack as "the splices that are open now":
        //
        //  * `inline_locals_clear_of_range` exempts only the LAST scope as
        //    "the one that is returning". With a leaked inner scope on top, the
        //    enclosing splice's OWN locals read as an enclosing scope's live
        //    locals when it returns, and its result -- which lands on its own
        //    local 0 whenever `caller_post_pop_spill == callee_local_base` --
        //    was bumped one word up. The cursor is then restored to
        //    `caller_post_pop_spill + 8`, which IS that word, so the next push
        //    overwrote the result; and at a receiver-guarded site the miss
        //    edge's dispatch parks its result at the unbumped word, so the two
        //    arms of the guard disagreed about where the value lives.
        //  * `scope.cur_pc = cpc` goes to `last_mut()`, i.e. to the dead inner
        //    scope, so the enclosing body's safepoints read its oop-local
        //    masks at a stale pc.
        //  * the safepoint oop-map builders walk every scope, so dead inner
        //    locals kept being published as roots.
        //
        // Measured on netty `HttpPostMultipartRequestDecoder.
        // loadDataMultipartOptimized`: `delimiter.getBytes(data.getCharset())`
        // with `getCharset()` guard-spliced for `MixedAttribute`, whose body
        // nests `AbstractMixedHttpData.getCharset()` and, inside that, a
        // guarded `wrapped.getCharset()`. The hit arm left the receiver copy in
        // the word the continuation read, and `String.getBytes` was handed the
        // `MixedAttribute` as its `Charset`: `NoSuchMethodError:
        // MixedAttribute.newEncoder()`.
        let oop_scope_checkpoint = self.inline_oop_scopes.len();
        let inline_ok = self.try_emit_inline_body(outer_pc, site, 0);
        self.inline_oop_scopes.truncate(oop_scope_checkpoint);
        pop_inline_frame_scope();
        note_sp_row_census_mark(self.buf.pos());
        if pushed_level {
            self.sp_nested_splice_levels.pop();
        }
        // The strict postcondition, with one admission: the chain points the
        // post-call exit sites inside this body (or a body nested in it)
        // queued, exactly those and nothing else (each names its innermost
        // callee under one parked frame per spliced level, built from the
        // level this wrapper pushed). Any other publication still refuses.
        let published = self.deopt_stubs.len() > checkpoint.deopt_stubs
            || !self.only_splice_post_call_points_since(&checkpoint);
        if inline_ok && !published {
            return true;
        }
        self.rollback_splice(checkpoint);
        false
    }

    /// Are the deopt points recorded since `checkpoint` exactly the points
    /// of the splice post-call exit sites queued since it, one each
    /// (identity boxes compared by address)? True when neither list grew.
    pub(super) fn only_splice_post_call_points_since(&self, checkpoint: &SpliceCheckpoint) -> bool {
        let new_points = self
            .deopt_points
            .len()
            .saturating_sub(checkpoint.deopt_points);
        let new_exits = self
            .splice_post_call_exits
            .get(checkpoint.splice_post_call_exits..)
            .unwrap_or_default();
        if new_points != new_exits.len() {
            return false;
        }
        let new_boxes = self
            .deopt_boxes
            .get(checkpoint.deopt_points..)
            .unwrap_or_default();
        new_boxes.len() == new_points
            && new_exits.iter().all(|exit| {
                new_boxes
                    .iter()
                    .any(|boxed| std::ptr::eq(std::ptr::addr_of!(**boxed), exit.point))
            })
    }
}
