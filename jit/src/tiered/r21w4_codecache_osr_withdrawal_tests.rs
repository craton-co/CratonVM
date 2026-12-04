use super::*;
use crate::JitBodyWithdrawalSink as _;

fn osr_withdrawn(mgr: &TieredCompilationManager, key: &MethodKey, rounds: u32) -> bool {
    mgr.on_method_invocation(key);
    let sink = mgr.withdrawal_sink().upgrade().expect("the manager is alive");
    let wkey: crate::WithdrawnMethodKey = (
        Arc::clone(&key.class_name),
        Arc::clone(&key.method_name),
        Arc::clone(&key.descriptor),
        key.class_id,
    );
    for _ in 0..rounds {
        sink.optimizing_bodies_invalidated(std::slice::from_ref(&wkey));
    }
    let methods = mgr.core.methods.lock();
    let state = &methods[key];
    assert_eq!(state.current_tier, CompilationTier::Interpreter, "no tier change");
    state.c2_bailout
}

#[test]
fn an_osr_body_withdrawn_past_the_cutoff_bails_out_of_c2() {
    let mgr = TieredCompilationManager::with_default_policy();
    let key = MethodKey::new("r21w4/OsrStorm", "loop", "()V");
    assert!(!osr_withdrawn(&mgr, &key, WITHDRAWAL_RECOMPILE_CUTOFF - 1));
    assert!(osr_withdrawn(&mgr, &key, 1));
}

#[test]
fn collateral_reverse_callers_are_requeued_and_not_charged_toward_withdrawal_cutoff() {
    let mgr = TieredCompilationManager::with_default_policy();
    mgr.set_compiler_active(true);
    let cache = crate::JitCache::new();
    assert!(cache.install_withdrawal_sink(mgr.withdrawal_sink()));

    let cid = cratonvm_types::ClassId::new(42);
    let callee_key = MethodKey::with_class_id(cid, "r21w4/Collateral", "callee", "()V");
    let caller_key = MethodKey::with_class_id(cid, "r21w4/Collateral", "caller", "()V");
    mgr.note_published_outside_manager(&callee_key, CompilationTier::C2);
    mgr.note_published_outside_manager(&caller_key, CompilationTier::C2);

    let mut callee_buf = crate::ExecutableBuffer::new(64).expect("buf");
    callee_buf.emit(&[0xC3]);
    let mut callee_cm = crate::CompiledMethod::new(callee_buf);
    callee_cm.used_ir_backend = true;
    let callee_entry = callee_cm.entry_ptr() as usize;
    cache.put(
        "r21w4/Collateral".into(),
        "callee".into(),
        "()V".into(),
        cid,
        callee_cm,
    );

    let mut caller_buf = crate::ExecutableBuffer::new(64).expect("buf");
    caller_buf.emit(&[0xC3]);
    let mut caller_cm = crate::CompiledMethod::new(caller_buf);
    caller_cm.used_ir_backend = true;
    caller_cm._direct_callee_entries.push(callee_entry);
    cache.put(
        "r21w4/Collateral".into(),
        "caller".into(),
        "()V".into(),
        cid,
        caller_cm,
    );

    cache.remove("r21w4/Collateral", "callee", "()V", cid);

    let methods = mgr.core.methods.lock();
    let callee_state = &methods[&callee_key];
    let caller_state = &methods[&caller_key];
    assert_eq!(callee_state.c2_withdrawals, 1, "root deopting callee is charged");
    assert_eq!(
        caller_state.c2_withdrawals, 0,
        "collateral reverse-closure caller must not be charged"
    );
    assert!(
        caller_state.queued_for_compilation,
        "collateral caller must be eagerly re-queued when workers are active"
    );
}

