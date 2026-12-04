use crate::{CompiledMethod, ExecutableBuffer, ENTRY_PATCH_PAD};

/// A body answering `value`, taking the VM context when `context`.
fn body(value: u8, context: bool, args: u16) -> CompiledMethod {
    let mut buf = ExecutableBuffer::new(64).expect("executable buffer");
    buf.emit(&ENTRY_PATCH_PAD);
    buf.emit(&[0xB8, value, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, value ; RET
    let mut cm = if context {
        CompiledMethod::new_with_context(buf)
    } else {
        CompiledMethod::new(buf)
    };
    cm.entry_java_args = args;
    cm
}

/// The refusal is the admissibility test's own, named: the context ABI in
/// both directions, the arity, and `None` exactly when admissible.
#[test]
fn w10_2b_the_refused_forward_names_its_conjunct() {
    let c1_ctx = body(7, true, 3);
    let c2_plain = body(9, false, 3);
    let c2_ctx = body(9, true, 3);
    let why = super::supersede_forward_refusal(&c1_ctx, &c2_plain).expect("refused");
    assert!(why.contains("the C1 body takes the VM context"), "{why}");
    let why = super::supersede_forward_refusal(&c2_plain, &c1_ctx).expect("refused");
    assert!(why.contains("the C2 body takes the VM context"), "{why}");
    assert_eq!(super::supersede_forward_refusal(&c1_ctx, &c2_ctx), None);
    assert!(super::supersede_forward_admissible(&c1_ctx, &c2_ctx));
    let other_arity = body(9, true, 2);
    assert_eq!(
        super::supersede_forward_refusal(&c1_ctx, &other_arity),
        Some("argument count")
    );
    for (old, new) in [
        (&c1_ctx, &c2_plain),
        (&c1_ctx, &c2_ctx),
        (&c1_ctx, &other_arity),
    ] {
        assert_eq!(
            super::supersede_forward_admissible(old, new),
            super::supersede_forward_refusal(old, new).is_none()
        );
    }
}

/// Build a context-taking body that returns `vm_ptr ^ (a0 + a1*3 + a2*7)`
/// (only summing the first `args` Java args) and attach its re-staging thunk.
#[cfg(target_arch = "x86_64")]
fn body_with_context_thunk(vm_ptr: usize, args: usize) -> CompiledMethod {
    let mut buf = ExecutableBuffer::new(256).expect("executable buffer");
    buf.emit(&ENTRY_PATCH_PAD);
    // Win64: ARG0=RCX, ARG1=RDX, ARG2=R8, ARG3=R9
    // SysV:  ARG0=RDI, ARG1=RSI, ARG2=RDX, ARG3=RCX
    // Compute RAX = ARG0 (vm_ptr) + sum of Java args in ARG1..=ARG{args}.
    #[cfg(target_os = "windows")]
    let regs = [1u8, 2, 8, 9];
    #[cfg(not(target_os = "windows"))]
    let regs = [7u8, 6, 2, 1, 8, 9];
    // MOV RAX, regs[0]
    buf.emit(&[0x48 | if regs[0] >= 8 { 4 } else { 0 }, 0x89, 0xC0 | ((regs[0] & 7) << 3)]);
    for &r in &regs[1..=(args.min(regs.len() - 1))] {
        // ADD RAX, r
        buf.emit(&[0x48 | if r >= 8 { 4 } else { 0 }, 0x01, 0xC0 | ((r & 7) << 3)]);
    }
    buf.emit_byte(0xC3); // RET
    let thunk_off = super::emit_context_restaging_thunk(&mut buf, args, vm_ptr);
    let mut cm = CompiledMethod::new_with_context(buf);
    cm.entry_java_args = args as u16;
    if let Some(off) = thunk_off {
        // SAFETY: `off` was emitted inside `buf` before `new_with_context`.
        cm.context_thunk = Some(unsafe { cm._buffer.as_ptr().add(off) });
    }
    cm
}

#[cfg(target_arch = "x86_64")]
#[test]
fn nbb_context_restaging_thunk_admits_and_forwards_context_free_to_context_body() {
    use std::sync::Arc;
    let vm_ptr = 0x1234_5678_9ABCusize;
    let c1_plain = body(7, false, 3);
    let c2_ctx = Arc::new(body_with_context_thunk(vm_ptr, 3));
    assert!(!c2_ctx.context_thunk_ptr().is_null());
    assert_eq!(super::supersede_forward_refusal(&c1_plain, &c2_ctx), None);
    assert!(super::supersede_forward_admissible(&c1_plain, &c2_ctx));

    // Call the thunk directly with the context-free ABI (3 args: 10, 20, 30).
    // SAFETY: `c2_ctx` is live RX code whose thunk expects 3 i64 args and
    // tail-jumps to the context-taking body.
    let thunk_fn: unsafe extern "C" fn(i64, i64, i64) -> i64 =
        unsafe { std::mem::transmute(c2_ctx.context_thunk_ptr()) };
    // SAFETY: a thunk this test installed for exactly this signature.
    let res = unsafe { thunk_fn(10, 20, 30) };
    assert_eq!(res, (vm_ptr as i64) + 10 + 20 + 30);

    // Cycle-edge cell expecting context-free ABI admits and installs the thunk,
    // and invalidate_target with both entry & thunk clears it.
    let cell = crate::JitCycleEdgeCell::new("T", "m", "(III)J", cratonvm_types::ClassId::new(1), false);
    assert!(cell.install(&c2_ctx));
    assert_eq!(cell.current_entry(), c2_ctx.context_thunk_ptr() as u64);
    let mut doomed = std::collections::HashSet::new();
    doomed.insert(c2_ctx.entry_ptr() as usize);
    doomed.insert(c2_ctx.context_thunk_ptr() as usize);
    cell.invalidate_target(&doomed);
    assert_eq!(cell.current_entry(), 0);

    // Wide-arity: framed thunk shifts register args and copies incoming stack args.
    #[cfg(target_os = "windows")]
    const SHADOW: usize = 32;
    #[cfg(not(target_os = "windows"))]
    const SHADOW: usize = 0;
    #[cfg(target_os = "windows")]
    let regs = [1u8, 2, 8, 9];
    #[cfg(not(target_os = "windows"))]
    let regs = [7u8, 6, 2, 1, 8, 9];
    let wide_args = regs.len() + 2;
    let mut wbuf = ExecutableBuffer::new(128).expect("executable buffer");
    wbuf.emit(&ENTRY_PATCH_PAD);
    // Sum ARG0 (vm_ptr) + ARG1..ARG{r-1} + 3 stack args at [RSP + 8 + SHADOW + 0..24].
    wbuf.emit(&[0x48 | if regs[0] >= 8 { 4 } else { 0 }, 0x89, 0xC0 | ((regs[0] & 7) << 3)]);
    for &r in &regs[1..] {
        wbuf.emit(&[0x48 | if r >= 8 { 4 } else { 0 }, 0x01, 0xC0 | ((r & 7) << 3)]);
    }
    for s in 0..3 {
        let disp = (8 + SHADOW + s * 8) as i32;
        wbuf.emit(&[0x48, 0x03, 0x84, 0x24]); // ADD RAX, [RSP + disp32]
        wbuf.emit(&disp.to_le_bytes());
    }
    wbuf.emit_byte(0xC3); // RET
    let mut wide_cm = CompiledMethod::new_with_context(wbuf);
    wide_cm.entry_java_args = wide_args as u16;
    wide_cm.attach_wide_context_restaging_thunk(wide_args, vm_ptr);
    let wide_cm = Arc::new(wide_cm);
    assert!(!wide_cm.context_thunk_ptr().is_null());
    let c1_wide = body(7, false, wide_args as u16);
    assert_eq!(super::supersede_forward_refusal(&c1_wide, &wide_cm), None);

    // Call the wide framed thunk with 6 args on Win64 (or 8 on SysV).
    #[cfg(target_os = "windows")]
    let wide_res = {
        let f: unsafe extern "C" fn(i64, i64, i64, i64, i64, i64) -> i64 =
            // SAFETY: a thunk this test installed for exactly this signature.
            unsafe { std::mem::transmute(wide_cm.context_thunk_ptr()) };
        // SAFETY: a thunk this test installed for exactly this signature.
        unsafe { f(1, 2, 3, 4, 5, 6) }
    };
    #[cfg(not(target_os = "windows"))]
    let wide_res = {
        let f: unsafe extern "C" fn(i64, i64, i64, i64, i64, i64, i64, i64) -> i64 =
            // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
            unsafe { std::mem::transmute(wide_cm.context_thunk_ptr()) };
        // SAFETY: a thunk this test installed for exactly this signature.
        unsafe { f(1, 2, 3, 4, 5, 6, 7, 8) }
    };
    let expected_sum: i64 = (1..=(wide_args as i64)).sum();
    assert_eq!(wide_res, (vm_ptr as i64) + expected_sum);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn context_restaging_thunk_terminates_and_returns_none_on_overflowed_unaligned_buffer() {
    let mut buf = ExecutableBuffer::new(32).expect("executable buffer");
    buf.emit_byte(0x90); // pos() = 1 (unaligned mod 16)
    buf.emit(&[0x90; 40]); // overflows capacity; pos() remains 1
    assert!(buf.overflowed());
    assert_ne!(buf.pos() & 15, 0);
    let wanted_before = buf.wanted();
    assert_eq!(super::emit_context_restaging_thunk(&mut buf, 1, 0x1000), None);
    assert!(buf.overflowed());
    assert!(buf.wanted() > wanted_before);
}
