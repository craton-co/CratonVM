// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::ExecutableBuffer;
use cratonvm_types::ClassId;

fn make_ret_imm_callee(ret_val: u32, ir: bool) -> CompiledMethod {
    let mut buf = ExecutableBuffer::new(64).expect("exec buf");
    buf.emit_byte(0xB8); // mov eax, imm32
    buf.emit(&ret_val.to_le_bytes());
    buf.emit_byte(0xC3); // ret
    let mut cm = CompiledMethod::new(buf);
    cm.entry_java_args = 0;
    cm.used_ir_backend = ir;
    cm
}

fn make_caller_calling(callee_entry: usize, ir: bool) -> CompiledMethod {
    let mut buf = ExecutableBuffer::new(128).expect("exec buf");
    let at = buf.as_ptr() as usize + buf.pos();
    let pad = crate::ir_lower::direct_call_imm_align_pad(at);
    crate::ir_lower::emit_multibyte_nop(&mut buf, pad);
    buf.emit(&[0x48, 0xB8]); // MOV RAX, imm64 (8-aligned)
    buf.emit(&(callee_entry as u64).to_le_bytes());
    buf.emit(&[0xFF, 0xD0]); // CALL RAX
    buf.emit_byte(0xC3);
    let mut cm = CompiledMethod::new(buf);
    cm.entry_java_args = 0;
    cm.used_ir_backend = ir;
    cm
}

#[test]
fn direct_call_site_is_atomically_retargeted_across_c1_to_c2_supersede() {
    let cache = JitCache::new();
    let cid = ClassId::new(901);
    let mut c1 = make_ret_imm_callee(11, false);
    c1.stamp_published_key(
        &Arc::from("T/Direct"),
        &Arc::from("callee"),
        &Arc::from("()I"),
        cid.as_u32(),
    );
    cache.put(
        Arc::from("T/Direct"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c1,
    );
    let c1_arc = cache
        .get("T/Direct", "callee", "()I", cid)
        .expect("c1 published");

    let mut caller = make_caller_calling(c1_arc.entry_ptr() as usize, true);
    caller
        ._direct_callee_entries
        .push(c1_arc.entry_ptr() as usize);
    caller
        ._direct_callee_roots
        .push(RetainedCode::new(Arc::clone(&c1_arc)));
    cache.put(
        Arc::from("T/Direct"),
        Arc::from("caller"),
        Arc::from("()I"),
        cid,
        caller,
    );
    let caller_arc = cache
        .get("T/Direct", "caller", "()I", cid)
        .expect("caller published");

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let call_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
    assert_eq!(call_fn(), 11);

    let mut c2 = make_ret_imm_callee(22, true);
    c2.stamp_published_key(
        &Arc::from("T/Direct"),
        &Arc::from("callee"),
        &Arc::from("()I"),
        cid.as_u32(),
    );
    cache.put(
        Arc::from("T/Direct"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c2,
    );
    let c2_arc = cache
        .get("T/Direct", "callee", "()I", cid)
        .expect("c2 published");

    assert_eq!(
        call_fn(),
        22,
        "caller direct call should be patched directly to C2"
    );
    assert!(caller_arc.has_rebound_call_sites());
    assert!(caller_arc.rebound_call_reaches(|e| e == c2_arc.entry_ptr() as usize));
}

#[test]
fn direct_call_mid_compile_supersede_patches_caller_at_publish() {
    let cache = JitCache::new();
    let cid = ClassId::new(902);
    let c1 = make_ret_imm_callee(33, false);
    cache.put(
        Arc::from("T/Race"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c1,
    );
    let c1_arc = cache
        .get("T/Race", "callee", "()I", cid)
        .expect("c1 published");

    // Caller compiled against c1 before c2 lands.
    let mut caller = make_caller_calling(c1_arc.entry_ptr() as usize, true);
    caller
        ._direct_callee_entries
        .push(c1_arc.entry_ptr() as usize);
    caller
        ._direct_callee_roots
        .push(RetainedCode::new(Arc::clone(&c1_arc)));

    // c2 lands before caller finishes publishing.
    let c2 = make_ret_imm_callee(44, true);
    cache.put(
        Arc::from("T/Race"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c2,
    );

    cache.put(
        Arc::from("T/Race"),
        Arc::from("caller"),
        Arc::from("()I"),
        cid,
        caller,
    );
    let caller_arc = cache
        .get("T/Race", "caller", "()I", cid)
        .expect("caller published");
    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let call_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
    assert_eq!(
        call_fn(),
        44,
        "mid-compile supersede must retarget caller at publish"
    );
}

#[test]
fn direct_call_retarget_does_not_downgrade_c2_to_c1() {
    let cache = JitCache::new();
    let cid = ClassId::new(903);
    let c2 = make_ret_imm_callee(55, true);
    cache.put(
        Arc::from("T/NoDown"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c2,
    );
    let c2_arc = cache
        .get("T/NoDown", "callee", "()I", cid)
        .expect("c2 published");

    let mut caller = make_caller_calling(c2_arc.entry_ptr() as usize, true);
    caller
        ._direct_callee_entries
        .push(c2_arc.entry_ptr() as usize);
    caller
        ._direct_callee_roots
        .push(RetainedCode::new(Arc::clone(&c2_arc)));
    cache.put(
        Arc::from("T/NoDown"),
        Arc::from("caller"),
        Arc::from("()I"),
        cid,
        caller,
    );
    let caller_arc = cache
        .get("T/NoDown", "caller", "()I", cid)
        .expect("caller");

    let c1 = make_ret_imm_callee(66, false);
    cache.put(
        Arc::from("T/NoDown"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c1,
    );

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let call_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
    assert_eq!(
        call_fn(),
        55,
        "C1 displacing C2 must not downgrade direct callers"
    );
}

#[test]
fn direct_call_retarget_via_context_thunk_withdraws_caller_when_c2_invalidated() {
    let cache = JitCache::new();
    let cid = ClassId::new(904);

    let mut c1 = make_ret_imm_callee(71, false);
    c1.needs_context = false;
    c1.stamp_published_key(
        &Arc::from("T/Evict"),
        &Arc::from("callee"),
        &Arc::from("()I"),
        cid.as_u32(),
    );
    cache.put(
        Arc::from("T/Evict"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c1,
    );
    let c1_arc = cache
        .get("T/Evict", "callee", "()I", cid)
        .expect("c1 published");

    let mut caller = make_caller_calling(c1_arc.entry_ptr() as usize, true);
    caller
        ._direct_callee_entries
        .push(c1_arc.entry_ptr() as usize);
    caller
        ._direct_callee_roots
        .push(RetainedCode::new(Arc::clone(&c1_arc)));
    cache.put(
        Arc::from("T/Evict"),
        Arc::from("caller"),
        Arc::from("()I"),
        cid,
        caller,
    );
    let caller_arc = cache
        .get("T/Evict", "caller", "()I", cid)
        .expect("caller published");

    let thunk_cm = make_ret_imm_callee(88, true);
    let mut c2 = make_ret_imm_callee(88, true);
    c2.needs_context = true;
    c2.context_thunk = Some(thunk_cm.entry_ptr());
    c2._wide_context_thunk = Some(Box::new(thunk_cm));
    c2.stamp_published_key(
        &Arc::from("T/Evict"),
        &Arc::from("callee"),
        &Arc::from("()I"),
        cid.as_u32(),
    );
    cache.put(
        Arc::from("T/Evict"),
        Arc::from("callee"),
        Arc::from("()I"),
        cid,
        c2,
    );
    let c2_arc = cache
        .get("T/Evict", "callee", "()I", cid)
        .expect("c2 published");

    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let call_fn: extern "C" fn() -> u32 = unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
    assert_eq!(call_fn(), 88);
    assert!(
        caller_arc.rebound_call_reaches(|e| e == c2_arc.entry_ptr() as usize),
        "rebound_callees must record canonical entry_ptr even when patched to context_thunk"
    );

    let withdrawn = cache.invalidate_matching(0, |k, _| *k.method_name == *"callee");
    assert_eq!(
        withdrawn, 2,
        "invalidating C2 must transitively withdraw rebound direct caller"
    );
    assert!(cache.get("T/Evict", "caller", "()I", cid).is_none());
}

#[test]
fn inlined_by_class_index_scopes_cha_and_counts_witness_checks() {
    let cache = JitCache::new();
    let cid_a = ClassId::new(910);
    let cid_b = ClassId::new(911);
    let cid_c = ClassId::new(912);

    // Body A inlines only `<init>` of `pkg/Super` (fixed -> NOT subtype-sensitive).
    let mut body_a = make_ret_imm_callee(1, true);
    body_a.inlined_methods = vec![(
        "pkg/Super".to_string(),
        "<init>".to_string(),
        "()V".to_string(),
    )];
    cache.put(
        Arc::from("pkg/A"),
        Arc::from("m"),
        Arc::from("()I"),
        cid_a,
        body_a,
    );

    // Body B inlines two virtual methods of `pkg/Super` (`foo` and `bar`).
    let mut body_b = make_ret_imm_callee(2, true);
    body_b.inlined_methods = vec![
        (
            "pkg/Super".to_string(),
            "foo".to_string(),
            "()I".to_string(),
        ),
        (
            "pkg/Super".to_string(),
            "bar".to_string(),
            "()I".to_string(),
        ),
    ];
    cache.put(
        Arc::from("pkg/B"),
        Arc::from("m"),
        Arc::from("()I"),
        cid_b,
        body_b,
    );

    // Body C inlines an unrelated class `pkg/Other`.
    let mut body_c = make_ret_imm_callee(3, true);
    body_c.inlined_methods = vec![(
        "pkg/Other".to_string(),
        "baz".to_string(),
        "()I".to_string(),
    )];
    cache.put(
        Arc::from("pkg/C"),
        Arc::from("m"),
        Arc::from("()I"),
        cid_c,
        body_c,
    );

    let fixed: Arc<[(Arc<str>, Arc<str>)]> = Arc::from([]);
    let introduced_unrelated: Arc<[(Arc<str>, Arc<str>)]> =
        Arc::from([(Arc::from("qux"), Arc::from("()I"))]);
    assert_eq!(
        cache.invalidate_for_new_subtypes(
            &[(Arc::from("pkg/Super"), Arc::clone(&fixed))],
            introduced_unrelated
        ),
        0,
        "subtype introducing non-inlined method must evict nothing"
    );

    let introduced_bar: Arc<[(Arc<str>, Arc<str>)]> =
        Arc::from([(Arc::from("bar"), Arc::from("()I"))]);
    assert_eq!(
        cache.invalidate_for_new_subtypes(
            &[(Arc::from("pkg/Super"), Arc::clone(&fixed))],
            introduced_bar
        ),
        1,
        "subtype overriding bar() must evict B while sparing A (<init>) and C"
    );
    assert!(cache.get("pkg/A", "m", "()I", cid_a).is_some());
    assert!(cache.get("pkg/B", "m", "()I", cid_b).is_none());
    assert!(cache.get("pkg/C", "m", "()I", cid_c).is_some());
    // Both A (1 entry) and B (2 entries) were checked against `pkg/Super` -> 3 witnesses.
    assert_eq!(cache.dependency_counter_values().find_witness_in, 3);

    assert_eq!(cache.invalidate_for_class("pkg/Other"), 1);
    assert!(cache.get("pkg/C", "m", "()I", cid_c).is_none());
}

#[test]
fn direct_call_multi_hop_retarget_preserves_call_site_context_abi() {
    // Direction 1: caller compiled against C1 (`needs_context = false`), then retargeted
    // across C2 #1 (`needs_context = true`) -> C2 #2 (`needs_context = true`).
    // Both hops must enter each C2 body's `context_thunk`, NEVER raw `entry_ptr`!
    {
        let cache = JitCache::new();
        let cid = ClassId::new(920);
        let mut c1 = make_ret_imm_callee(10, false);
        c1.needs_context = false;
        c1.stamp_published_key(
            &Arc::from("T/HopNoCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopNoCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c1,
        );
        let c1_arc = cache
            .get("T/HopNoCtx", "callee", "()I", cid)
            .expect("c1 published");

        let mut caller = make_caller_calling(c1_arc.entry_ptr() as usize, true);
        caller
            ._direct_callee_entries
            .push(c1_arc.entry_ptr() as usize);
        caller
            ._direct_callee_roots
            .push(RetainedCode::new(Arc::clone(&c1_arc)));
        cache.put(
            Arc::from("T/HopNoCtx"),
            Arc::from("caller"),
            Arc::from("()I"),
            cid,
            caller,
        );
        let caller_arc = cache
            .get("T/HopNoCtx", "caller", "()I", cid)
            .expect("caller published");
        // SAFETY: test-emitted x86-64 `() -> u32` body.
        let call_fn: extern "C" fn() -> u32 =
            unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
        assert_eq!(call_fn(), 10);

        let thunk1 = make_ret_imm_callee(88, true);
        let mut c2_v1 = make_ret_imm_callee(998, true);
        c2_v1.needs_context = true;
        c2_v1.context_thunk = Some(thunk1.entry_ptr());
        c2_v1._wide_context_thunk = Some(Box::new(thunk1));
        c2_v1.stamp_published_key(
            &Arc::from("T/HopNoCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopNoCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c2_v1,
        );
        assert_eq!(call_fn(), 88, "hop 1 must target c2_v1.context_thunk");

        let thunk2 = make_ret_imm_callee(104, true);
        let mut c2_v2 = make_ret_imm_callee(999, true);
        c2_v2.needs_context = true;
        c2_v2.context_thunk = Some(thunk2.entry_ptr());
        c2_v2._wide_context_thunk = Some(Box::new(thunk2));
        c2_v2.stamp_published_key(
            &Arc::from("T/HopNoCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopNoCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c2_v2,
        );
        assert_eq!(
            call_fn(),
            104,
            "hop 2 must preserve call-site passes_context=false and target c2_v2.context_thunk, not raw c2_v2.entry_ptr (999)"
        );
    }

    // Direction 2 (AArch64 C1 -> C2 #1 -> C2 #2 leaf pattern):
    // caller compiled against C1 (`needs_context = true`), then retargeted across
    // C2 #1 (`needs_context = false`) -> C2 #2 (`needs_context = false`).
    // Hop 2 must STILL route through `c2_v2.context_thunk` (context-dropping thunk),
    // NEVER `c2_v2.entry_ptr` (which expects arg0 in X0 instead of vm_ptr)!
    {
        let cache = JitCache::new();
        let cid = ClassId::new(921);
        let mut c1 = make_ret_imm_callee(20, false);
        c1.needs_context = true;
        c1.stamp_published_key(
            &Arc::from("T/HopWithCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopWithCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c1,
        );
        let c1_arc = cache
            .get("T/HopWithCtx", "callee", "()I", cid)
            .expect("c1 published");

        let mut caller = make_caller_calling(c1_arc.entry_ptr() as usize, true);
        caller
            ._direct_callee_entries
            .push(c1_arc.entry_ptr() as usize);
        caller
            ._direct_callee_roots
            .push(RetainedCode::new(Arc::clone(&c1_arc)));
        cache.put(
            Arc::from("T/HopWithCtx"),
            Arc::from("caller"),
            Arc::from("()I"),
            cid,
            caller,
        );
        let caller_arc = cache
            .get("T/HopWithCtx", "caller", "()I", cid)
            .expect("caller published");
        // SAFETY: test-emitted x86-64 `() -> u32` body.
        let call_fn: extern "C" fn() -> u32 =
            unsafe { std::mem::transmute(caller_arc.entry_ptr()) };
        assert_eq!(call_fn(), 20);

        let drop_thunk1 = make_ret_imm_callee(77, true);
        let mut c2_v1 = make_ret_imm_callee(991, true);
        c2_v1.needs_context = false;
        c2_v1.context_thunk = Some(drop_thunk1.entry_ptr());
        c2_v1._wide_context_thunk = Some(Box::new(drop_thunk1));
        c2_v1.stamp_published_key(
            &Arc::from("T/HopWithCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopWithCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c2_v1,
        );
        assert_eq!(call_fn(), 77, "hop 1 must target c2_v1 context-dropping thunk");

        let drop_thunk2 = make_ret_imm_callee(123, true);
        let mut c2_v2 = make_ret_imm_callee(992, true);
        c2_v2.needs_context = false;
        c2_v2.context_thunk = Some(drop_thunk2.entry_ptr());
        c2_v2._wide_context_thunk = Some(Box::new(drop_thunk2));
        c2_v2.stamp_published_key(
            &Arc::from("T/HopWithCtx"),
            &Arc::from("callee"),
            &Arc::from("()I"),
            cid.as_u32(),
        );
        cache.put(
            Arc::from("T/HopWithCtx"),
            Arc::from("callee"),
            Arc::from("()I"),
            cid,
            c2_v2,
        );
        assert_eq!(
            call_fn(),
            123,
            "hop 2 must preserve call-site passes_context=true and target c2_v2.context_thunk, not raw c2_v2.entry_ptr (992)"
        );
    }
}
