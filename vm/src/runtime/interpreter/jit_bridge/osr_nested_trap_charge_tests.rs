//! A spliced receiver guard that misses in an optimizing OSR body is charged
//! under its own nested-trap id, so the rebuild strips that one nested row
//! and the cached body that still holds it is rebuilt once
//! (`docs/feature-designs/deopt-osr.md`).
//! Before: the miss was recorded as a withdrawn loop predicate, the rebuild
//! kept the guard, and every rebuild was judged stale against it, so the loop
//! never left the interpreter.

use super::cached_osr_body_is_despec_stale;
use crate::config::VmConfig;
use crate::vm::SharedVm;
use cratonvm_jit::deopt::{
    chain_predicate_speculation_id, speculation_id, DeoptCause, DeoptReason, FrameState,
    PredicateKind, ReconstructedFrame, ResumeSemantics,
};
use std::sync::Arc;

const CLASS: &str = "nt/Loop";
const METHOD: &str = "once";
const DESC: &str = "(I)V";
const KEY: &str = "nt/Loop.once:(I)V";
/// The spliced callee, and the bci of its `invokeinterface` (`0xb9`).
const CALLEE: &str = "nt/Callee.parse:()V";
const CALLEE_INVOKE_BCI: u32 = 2;
/// The outer method's call site that spliced `CALLEE`.
const CALL_SITE_BCI: u32 = 7;

fn frame(method_key: &str, bci: u32, caller: Option<Box<FrameState>>) -> FrameState {
    FrameState {
        class_id: 0,
        method_key: method_key.to_string(),
        bci,
        locals: Vec::new(),
        stack: Vec::new(),
        monitors: Vec::new(),
        caller,
    }
}

/// An optimizing OSR body stamped with `epoch` whose one speculative point is
/// the spliced receiver guard at `CALLEE`'s invoke, plus the callee's bytecode
/// (`aload_0; nop; invokeinterface ...`) as the compile retained it.
fn osr_body(epoch: u64) -> cratonvm_jit::CompiledMethod {
    let mut buf = cratonvm_jit::ExecutableBuffer::new(64).unwrap();
    buf.emit(&[0xC3]); // ret
    let mut cm = cratonvm_jit::CompiledMethod::new(buf);
    cm.compilation_epoch = epoch;
    let outer = frame(KEY, CALL_SITE_BCI, None);
    cm.deopt_points
        .push(cratonvm_jit::deopt::DeoptimizationPoint {
            native_offset: 0,
            bci: CALLEE_INVOKE_BCI,
            reason: DeoptReason::UncommonTrap,
            action: cratonvm_jit::deopt::DeoptAction::Reinterpret,
            semantics: ResumeSemantics::REEXECUTE,
            speculation_id: speculation_id(CALLEE_INVOKE_BCI, DeoptReason::UncommonTrap),
            frame_state: frame(CALLEE, CALLEE_INVOKE_BCI, Some(Box::new(outer))),
        });
    cm.splice_scope_sources
        .push(cratonvm_jit::SpliceScopeSource {
            method_key: CALLEE.to_string(),
            class_id: 0,
            code: Arc::from(&[0x2a, 0x00, 0xb9, 0x00, 0x01, 0x01, 0x00, 0xb1][..]),
            max_locals: 1,
            is_static: false,
            exception_table: Vec::new(),
        });
    cm
}

/// The guard's exit as the OSR door reconstructs it: innermost `CALLEE` at
/// its invoke, the outer method at its call site.
fn guard_exit() -> (ReconstructedFrame, Option<DeoptCause>) {
    let outer = ReconstructedFrame {
        class_id: 0,
        method_key: KEY.to_string(),
        bci: CALL_SITE_BCI,
        locals: Vec::new(),
        stack: Vec::new(),
        monitors: Vec::new(),
        semantics: ResumeSemantics::REEXECUTE,
        caller_frames: Vec::new(),
    };
    let inner = ReconstructedFrame {
        method_key: CALLEE.to_string(),
        bci: CALLEE_INVOKE_BCI,
        caller_frames: vec![outer.clone()],
        ..outer
    };
    let cause = DeoptCause {
        reason: DeoptReason::UncommonTrap,
        speculation_id: speculation_id(CALLEE_INVOKE_BCI, DeoptReason::UncommonTrap),
    };
    (inner, Some(cause))
}

fn charge(shared: &SharedVm, body: &cratonvm_jit::CompiledMethod) -> bool {
    let (rframe, cause) = guard_exit();
    crate::runtime::interpreter::deopt_resume::charge_osr_chain_guard_exit(
        shared,
        cratonvm_types::ClassId::new(0),
        CLASS,
        METHOD,
        DESC,
        body,
        &rframe,
        cause,
    )
}

fn stale(shared: &SharedVm, body: &cratonvm_jit::CompiledMethod) -> bool {
    cached_osr_body_is_despec_stale(
        shared,
        body,
        &Arc::from(CLASS),
        &Arc::from(METHOD),
        &Arc::from(DESC),
    )
}

/// The miss is recorded under the nested trap's own id, the one the planner
/// strips (`ir_splice_strip_withdrawn_nested_traps`), not as a loop predicate.
#[test]
fn a_spliced_receiver_guard_miss_is_charged_under_its_nested_trap_id() {
    let shared = Arc::new(SharedVm::new(VmConfig::default()));
    let body = osr_body(0);
    assert!(charge(&shared, &body), "the exit is charged");
    let registry = &shared.jit.despec_registry;
    assert!(registry.contains_speculation(
        KEY,
        CALL_SITE_BCI,
        cratonvm_jit::nested_trap_speculation_id(CALLEE, CALLEE_INVOKE_BCI),
    ));
    let predicate =
        chain_predicate_speculation_id(CALLEE, CALLEE_INVOKE_BCI, PredicateKind::UnstableIf);
    let recorded_predicate = registry.contains_speculation(KEY, CALL_SITE_BCI, predicate);
    assert!(!recorded_predicate, "no loop predicate was withdrawn");
}

/// The cached body that still holds the withdrawn guard is stale (rebuilt
/// once, without the row); a rebuild without it is current and entered.
#[test]
fn a_cached_body_keeping_a_withdrawn_nested_trap_is_stale_and_its_rebuild_is_not() {
    if !cratonvm_jit::deopt_real_enabled() {
        return; // no epochs are stamped; the predicate answers `false`
    }
    let shared = Arc::new(SharedVm::new(VmConfig::default()));
    let body = osr_body(0);
    assert!(!stale(&shared, &body), "nothing withdrawn yet");
    assert!(charge(&shared, &body));
    assert!(stale(&shared, &body), "it still holds the withdrawn guard");

    let mut rebuilt = osr_body(0);
    rebuilt.deopt_points.clear();
    assert!(!stale(&shared, &rebuilt), "the rebuild has no such guard");
}

#[test]
fn a_rebuilt_body_with_a_chain_predicate_at_the_same_bci_is_not_stale_for_a_withdrawn_receiver_guard(
) {
    if !cratonvm_jit::deopt_real_enabled() {
        return;
    }
    let shared = Arc::new(SharedVm::new(VmConfig::default()));
    let body = osr_body(0);
    assert!(charge(&shared, &body));

    // Rebuilt body stripped the receiver guard at CALLEE_INVOKE_BCI, keeping
    // an unrelated chain UnstableIf predicate at the same bci.
    let mut rebuilt = osr_body(0);
    rebuilt.deopt_points.clear();
    let outer = frame(KEY, CALL_SITE_BCI, None);
    rebuilt
        .deopt_points
        .push(cratonvm_jit::deopt::DeoptimizationPoint {
            native_offset: 0,
            bci: CALLEE_INVOKE_BCI,
            reason: DeoptReason::UncommonTrap,
            action: cratonvm_jit::deopt::DeoptAction::Reinterpret,
            semantics: ResumeSemantics::REEXECUTE,
            speculation_id: chain_predicate_speculation_id(
                CALLEE,
                CALLEE_INVOKE_BCI,
                PredicateKind::UnstableIf,
            ),
            frame_state: frame(CALLEE, CALLEE_INVOKE_BCI, Some(Box::new(outer))),
        });
    assert!(
        !stale(&shared, &rebuilt),
        "chain predicate at the same bci must not be treated as the withdrawn receiver guard"
    );
}

/// A withdrawn chain predicate at a spliced BCI must not mark a rebuilt OSR
/// body stale just because that BCI still holds a receiver guard.
#[test]
fn a_withdrawn_chain_predicate_does_not_stale_a_receiver_guard_at_the_same_bci() {
    if !cratonvm_jit::deopt_real_enabled() {
        return;
    }
    let shared = Arc::new(SharedVm::new(VmConfig::default()));
    let body = osr_body(0);
    let predicate =
        chain_predicate_speculation_id(CALLEE, CALLEE_INVOKE_BCI, PredicateKind::UnstableIf);
    shared
        .jit
        .despec_registry
        .insert(KEY, CALL_SITE_BCI, predicate);
    shared.bump_compilation_epoch(KEY);
    assert!(
        !stale(&shared, &body),
        "receiver guard at the same BCI is not the withdrawn chain predicate"
    );
}
