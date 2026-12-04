// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl TieredCompilationManager {
    /// Pure policy check: determine if the method should be compiled (and at what tier).
    pub(super) fn should_compile(
        &self,
        state: &MethodState,
        policy: &CompilationPolicy,
    ) -> Option<CompilationTier> {
        // Give up after repeated compile-attempt failures (the attempt ran
        // but never published a body — see `finish`). Without this, a method
        // whose compile step keeps failing for a reason outside the (fast)
        // permanent bail-list — e.g. an in-flight class redefine — would be
        // re-recommended and re-enqueued on every
        // single invocation forever, since a failed attempt no longer
        // advances `current_tier`. The code-cache cap is NOT one of these any
        // more: `CompilerCore::admit` refuses it before a worker runs, and it
        // is never charged here -- see `MethodState::deferred_at_cap`. A
        // policy decline is permanent by
        // construction, so one is enough — unlike `tier_fail_count`, which
        // deliberately allows retries.
        if state.ineligible || state.entry_ineligible {
            return None;
        }
        if state.entry_out_of_retries() {
            return None;
        }
        match state.current_tier {
            CompilationTier::Interpreter => {
                // Can we skip straight to C2?
                if !state.c2_bailout
                    && state.invocation_count >= policy.c2_threshold as u64
                    && state.invocation_count >= policy.c2_min_invocations as u64
                {
                    return Some(CompilationTier::C2);
                }
                // Otherwise go to C1. Under bootstrap queue pressure, gate
                // loopless methods on higher invocation evidence so cold
                // initialization methods stay interpreted.
                let effective_c1 = if policy.c1_threshold >= 32
                    && state.backedge_count == 0
                    && state.last_drained_back_edges.unwrap_or(0) == 0
                    && self.core.lanes[C1_LANE].queue.lock().len() >= 16
                {
                    (policy.c1_threshold as u64).saturating_mul(4)
                } else {
                    policy.c1_threshold as u64
                };
                if state.invocation_count >= effective_c1 {
                    return Some(CompilationTier::C1);
                }
                None
            }
            CompilationTier::C1 | CompilationTier::C1WithProfiling => {
                if state.c2_bailout {
                    return None;
                }
                if state.invocation_count >= policy.c2_threshold as u64
                    && state.invocation_count >= policy.c2_min_invocations as u64
                {
                    return Some(CompilationTier::C2);
                }
                // MON11-4 (JIT round 19 wave 12, lane mon12;
                // `CRATONVM_JIT_TIER4_I_PLUS_B`, opt-in): HotSpot's Tier4
                // `i + b` predicate on the drained back edges.
                if state
                    .last_drained_back_edges
                    .is_some_and(|b| tier4_i_plus_b_due(state.invocation_count, b))
                {
                    return Some(CompilationTier::C2);
                }
                None
            }
            // Already at C2 or FullProfile — nothing to do.
            _ => None,
        }
    }

    /// [`Self::on_method_invocation_observed`], also reporting whether the
    /// method's tiering is settled — see [`InvocationVerdict`].
    ///
    /// This is the door the interpreter's hooks use. A method that will never
    /// compile used to take this global mutex and build a key at every stride
    /// for the life of the process; the settled stamp lets the call site stop
    /// asking until something changes.
    pub fn on_method_invocation_settling(
        &self,
        key: &MethodKey,
        observed_count: u64,
    ) -> InvocationVerdict {
        self.invocation_verdict(key, observed_count, true, None, false)
    }

    /// [`Self::on_method_invocation_settling`] with `direct_c2` fast-tracking
    /// self-recursive methods straight to [`CompilationTier::C2`] (`C2_LANE`)
    /// once `c1_threshold` invocations are reached.
    pub fn on_method_invocation_settling_with_c2_fast_track(
        &self,
        key: &MethodKey,
        observed_count: u64,
        direct_c2: bool,
    ) -> InvocationVerdict {
        self.invocation_verdict(key, observed_count, true, None, direct_c2)
    }

    /// [`Self::on_method_invocation_settling`] for a caller that is REPORTING
    /// invocations counted elsewhere, not making one: the same fast-forward to
    /// `observed_count` and the same recommendation/enqueue, but without the
    /// `+= 1` the invocation hook charges for the call itself.
    ///
    /// The VM's compiled-prologue entry-counter drain
    /// (`drain_jit_entry_counters`) is the caller: a drain is not an
    /// invocation, and through the settling door every drain of every counted
    /// method was one phantom invocation. `observed_count == 0` (or a value
    /// not above the manager's own count) leaves the count exactly as it was.
    ///
    /// One recommendation differs from the hook's (round 9 wave 3): a method
    /// the manager still has at `Interpreter` is never recommended for C1
    /// here, only straight for C2 once it crosses the C2 bar. A drained
    /// method has a published counted body by construction, so a C1 request
    /// would recompile the body it already runs.
    ///
    /// Test-only since JIT round 22 wave 7 (lane review): the VM's drain calls
    /// [`Self::on_observed_invocations_with_back_edges`].
    #[cfg(test)]
    pub fn on_observed_invocations(
        &self,
        key: &MethodKey,
        observed_count: u64,
    ) -> InvocationVerdict {
        self.invocation_verdict(key, observed_count, false, None, false)
    }

    /// [`Self::on_observed_invocations`], also handed the body's RAW back-edge
    /// word as the drain read it (HANDLER8-2, JIT round 19 wave 9, lane
    /// handler9). Recorded on the method's state before anything else, so the
    /// `CRATONVM_DBG_TIER_ENQUEUE` line of an enqueue this report causes (or a
    /// later one) prints it as `drained-be=`. Diagnostic only: no decision
    /// reads it.
    pub fn on_observed_invocations_with_back_edges(
        &self,
        key: &MethodKey,
        observed_count: u64,
        back_edges: u64,
    ) -> InvocationVerdict {
        self.invocation_verdict(key, observed_count, false, Some(back_edges), false)
    }
}

pub(super) fn charge_optimizing_withdrawal(state: &mut MethodState, cutoff_on: bool) -> bool {
    state.c2_withdrawals = state.c2_withdrawals.saturating_add(1);
    if cutoff_on && !state.c2_bailout && state.c2_withdrawals >= WITHDRAWAL_RECOMPILE_CUTOFF {
        state.c2_bailout = true;
        return true;
    }
    false
}

pub(super) fn withdrawal_census_line(mut rows: Vec<(u32, bool, String)>) -> Option<String> {
    if rows.is_empty() {
        return None;
    }
    let methods = rows.len();
    let bailed = rows.iter().filter(|(_, b, _)| *b).count();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(&b.2)));
    let top: Vec<String> = rows
        .iter()
        .take(5)
        .map(|(n, b, name)| format!("{name}={n}{}", if *b { "(bailed)" } else { "" }))
        .collect();
    Some(format!(
        "[cratonvm] JIT withdrawal census: methods={methods} bailed={bailed} cutoff={WITHDRAWAL_RECOMPILE_CUTOFF} | top: {}",
        top.join(" ")
    ))
}

impl crate::JitBodyWithdrawalSink for CompilerCore {
    fn bodies_withdrawn(&self, keys: &[crate::WithdrawnMethodKey]) {
        let mut lowered = false;
        {
            let mut methods = self.methods.lock();
            for (class_name, method_name, descriptor, class_id) in keys {
                let key = MethodKey::with_class_id(
                    *class_id,
                    Arc::clone(class_name),
                    Arc::clone(method_name),
                    Arc::clone(descriptor),
                );
                if let Some(state) = methods.get_mut(&key) {
                    if state.current_tier != CompilationTier::Interpreter {
                        state.current_tier = CompilationTier::Interpreter;
                        lowered = true;
                    }
                }
            }
        }
        if lowered {
            self.bump_settled_generation();
        }
    }

    fn optimizing_bodies_invalidated(&self, keys: &[crate::WithdrawnMethodKey]) {
        let cutoff_on = true;
        let mut bailed = false;
        {
            let mut methods = self.methods.lock();
            for (class_name, method_name, descriptor, class_id) in keys {
                let key = MethodKey::with_class_id(
                    *class_id,
                    Arc::clone(class_name),
                    Arc::clone(method_name),
                    Arc::clone(descriptor),
                );
                if let Some(state) = methods.get_mut(&key) {
                    if charge_optimizing_withdrawal(state, cutoff_on) {
                        self.stats.c2_bailouts.fetch_add(1, Ordering::Relaxed);
                        bailed = true;
                    }
                }
            }
        }
        if bailed {
            self.bump_settled_generation();
        }
    }

    fn requeue_collateral_callers(&self, keys: &[(crate::WithdrawnMethodKey, bool)]) {
        if !self.active.load(Ordering::Relaxed) || self.tiering_is_disabled() {
            return;
        }
        let stamp_on = crate::ir_evidence::ir_memo_method_input_stamp_enabled();
        let mut methods = self.methods.lock();
        for ((class_name, method_name, descriptor, class_id), was_optimizing) in keys {
            if stamp_on && *class_id != ClassId::new(0) {
                self.verdicts.note_ir_method_inputs_changed(
                    class_name,
                    method_name,
                    descriptor,
                    *class_id,
                );
            }
            let key = MethodKey::with_class_id(
                *class_id,
                Arc::clone(class_name),
                Arc::clone(method_name),
                Arc::clone(descriptor),
            );
            let state = methods
                .entry(key.clone())
                .or_insert_with(|| MethodState::new(key.clone()));
            if state.queued_for_compilation
                || state.current_tier != CompilationTier::Interpreter
                || state.ineligible
                || state.entry_ineligible
                || state.entry_out_of_retries()
            {
                continue;
            }
            let c2_queued = *was_optimizing && !state.c2_bailout && self.admit_one_shot_c2(state);
            if !c2_queued {
                let _ = self.admit(
                    state,
                    CompilationTask {
                        method_key: key,
                        target_tier: CompilationTier::C1,
                        priority: CompilationPriority::High,
                        enqueue_time_ms: 0,
                        osr_bci: None,
                    },
                );
            }
        }
    }

    fn forward_must_dispatch(
        &self,
        class_name: &str,
        method_name: &str,
        descriptor: &str,
        class_id: u32,
    ) -> bool {
        self.verdicts
            .direct_call_requires_dispatch_of(class_name, method_name, descriptor, || {
                (class_id != 0).then_some(ClassId::new(class_id))
            })
    }
}
