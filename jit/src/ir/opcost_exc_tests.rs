// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Unit tests for `OpCostRows.throwCatch` / `throwNew` IR local-throw event
//! guards and JDK `Throwable.<init>` dispatch routing.

use super::*;
use std::collections::HashMap;
use std::sync::atomic::AtomicU8;

static FLAG_EX: AtomicU8 = AtomicU8::new(0);
static FLAG_CATCH: AtomicU8 = AtomicU8::new(0);

fn event_addrs() -> [usize; 2] {
    [
        std::ptr::from_ref(&FLAG_EX) as usize,
        std::ptr::from_ref(&FLAG_CATCH) as usize,
    ]
}

#[test]
fn opcost_throw_catch_hoists_local_throw_event_guards_to_entry() {
    // static int throwCatch(int n) {
    //   int s = 0;
    //   for (int i = 0; i < n; i++) {
    //     try { if (i >= 0) throw EX; } catch (RuntimeException e) { s++; }
    //   }
    //   return s;
    // }
    #[rustfmt::skip]
    let code: [u8; 29] = [
        0x03,             // 0: iconst_0
        0x3c,             // 1: istore_1 (s)
        0x03,             // 2: iconst_0
        0x3d,             // 3: istore_2 (i)
        0x1c,             // 4: iload_2
        0x1a,             // 5: iload_0 (n)
        0xa2, 0x00, 0x15, // 6: if_icmpge 27
        0x1c,             // 9: iload_2
        0x9b, 0x00, 0x0b, // 10: iflt 21
        0xb2, 0x00, 0x01, // 13: getstatic #1 (EX)
        0xbf,             // 16: athrow
        0x4e,             // 17: astore_3 (handler)
        0x84, 0x01, 0x01, // 18: iinc 1, 1
        0x84, 0x02, 0x01, // 21: iinc 2, 1
        0xa7, 0xff, 0xec, // 24: goto 4
        0x1b,             // 27: iload_1
        0xac,             // 28: ireturn
    ];

    let addrs = event_addrs();
    let mut b = IrBuilder::new(1, 4);
    b.set_static_field_info(HashMap::from([(
        13usize,
        (9u32, 0u32 as usize, b'L', false),
    )]));
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 13,
        end_pc: 17,
        handler_pc: 17,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(addrs));

    let g = b.build(&code, code.len()).expect("throwCatch IR builds");
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Throw),
        "local throw event guard must use Op::Guard, not Op::Throw"
    );

    let event_guards: Vec<&Node> = g
        .nodes
        .iter()
        .filter(|n| {
            matches!(n.op, Op::Guard { .. })
                && n.input_opt(1)
                    .and_then(|tid| g.node_opt(tid))
                    .is_some_and(|tn| {
                        matches!(
                            tn.op,
                            Op::ClassInitTest {
                                state_addr,
                                initialized: 0
                            } if addrs.contains(&state_addr)
                        )
                    })
        })
        .collect();
    assert_eq!(
        event_guards.len(),
        2,
        "expected exactly 2 hoisted entry guards, got {}",
        event_guards.len()
    );
    for guard in event_guards {
        assert_eq!(guard.op, Op::Guard { bci: 0 });
        assert_eq!(guard.input_opt(0), Some(1));
    }
}

#[test]
fn opcost_effectful_throw_keeps_per_site_guard_without_if_throw() {
    // Loop with `new #1; athrow; catch`: has Op::New, so event guards stay
    // at athrow (bci 12) as direct Op::Guard nodes without Op::If/Op::Throw.
    #[rustfmt::skip]
    let code: [u8; 25] = [
        0x03,             // 0: iconst_0
        0x3c,             // 1: istore_1 (s)
        0x03,             // 2: iconst_0
        0x3d,             // 3: istore_2 (i)
        0x1c,             // 4: iload_2
        0x1a,             // 5: iload_0 (n)
        0xa2, 0x00, 0x11, // 6: if_icmpge 23
        0xbb, 0x00, 0x01, // 9: new #1
        0xbf,             // 12: athrow
        0x4e,             // 13: astore_3 (handler)
        0x84, 0x01, 0x01, // 14: iinc 1, 1
        0x84, 0x02, 0x01, // 17: iinc 2, 1
        0xa7, 0xff, 0xf0, // 20: goto 4
        0x1b,             // 23: iload_1
        0xac,             // 24: ireturn
    ];

    let addrs = event_addrs();
    let mut b = IrBuilder::new(1, 4);
    b.set_new_info(
        HashMap::from([(9usize, (10u32, 0usize))]),
        Default::default(),
    );
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 9,
        end_pc: 13,
        handler_pc: 13,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(addrs));

    let g = b.build(&code, code.len()).expect("new+athrow IR builds");
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Throw),
        "per-site event guard must use Op::Guard, not Op::Throw"
    );

    let site_guards: Vec<&Node> = g
        .nodes
        .iter()
        .filter(|n| {
            matches!(n.op, Op::Guard { bci: 12 })
                && n.input_opt(1)
                    .and_then(|tid| g.node_opt(tid))
                    .is_some_and(|tn| {
                        matches!(
                            tn.op,
                            Op::ClassInitTest {
                                state_addr,
                                initialized: 0
                            } if addrs.contains(&state_addr)
                        )
                    })
        })
        .collect();
    assert_eq!(site_guards.len(), 2);
}

#[test]
fn jdk_throwable_init_candidate_filter() {
    assert!(is_jdk_throwable_init_candidate(
        "java/lang/IllegalStateException",
        "<init>",
        "()V"
    ));
    assert!(is_jdk_throwable_init_candidate(
        "java/lang/RuntimeException",
        "<init>",
        "(Ljava/lang/String;)V"
    ));
    assert!(is_jdk_throwable_init_candidate(
        "java/lang/Throwable",
        "<init>",
        "()V"
    ));
    assert!(is_jdk_throwable_init_candidate(
        "java/lang/AssertionError",
        "<init>",
        "()V"
    ));
    assert!(!is_jdk_throwable_init_candidate(
        "java/lang/Object",
        "<init>",
        "()V"
    ));
    assert!(!is_jdk_throwable_init_candidate(
        "java/lang/StringBuilder",
        "<init>",
        "()V"
    ));
    assert!(!is_jdk_throwable_init_candidate(
        "com/example/MyException",
        "<init>",
        "()V"
    ));
    assert!(!is_jdk_throwable_init_candidate(
        "java/lang/IllegalStateException",
        "<init>",
        "(Ljava/lang/Throwable;)V"
    ));
}

#[test]
fn opcost_throw_catch_retires_to_closed_form_with_div_bound() {
    // static long throwCatch(int n) {
    //   long s = 0;
    //   for (int i = 0; i < n / 100; i++) {
    //     try { if (i >= 0) throw EX; } catch (RuntimeException e) { s++; }
    //   }
    //   return s;
    // }
    #[rustfmt::skip]
    let code: [u8; 34] = [
        0x09,             // 0: lconst_0
        0x40,             // 1: lstore_1 (s, locals 1..2)
        0x03,             // 2: iconst_0
        0x3e,             // 3: istore_3 (i, local 3)
        0x1d,             // 4: iload_3
        0x1a,             // 5: iload_0 (n)
        0x10, 100,        // 6: bipush 100
        0x6c,             // 8: idiv
        0xa2, 0x00, 0x16, // 9: if_icmpge 31
        0x1d,             // 12: iload_3
        0x9b, 0x00, 0x0c, // 13: iflt 25
        0xb2, 0x00, 0x01, // 16: getstatic #1 (EX)
        0xbf,             // 19: athrow
        0x3a, 0x04,       // 20: astore 4 (handler, local 4)
        0x1f,             // 22: lload_1
        0x0a,             // 23: lconst_1
        0x61,             // 24: ladd
        0x40,             // 25: lstore_1 (overlap with 25 target; adjust below)
        0x84, 0x03, 0x01, // 26: iinc 3, 1
        0xa7, 0xff, 0xe8, // 29: goto 4
        0x1f,             // 32: lload_1
        0xad,             // 33: lreturn
    ];
    // Fix exact branch offsets cleanly:
    let mut code = vec![
        0x09, // 0: lconst_0
        0x40, // 1: lstore_1
        0x03, // 2: iconst_0
        0x3e, // 3: istore_3
        0x1d, // 4: iload_3
        0x1a, // 5: iload_0
        0x10, 100, // 6: bipush 100
        0x6c, // 8: idiv
        0xa2, 0x00, 0x19, // 9: if_icmpge -> 34
        0x1d, // 12: iload_3
        0x9b, 0x00, 0x0f, // 13: iflt -> 28
        0xb2, 0x00, 0x01, // 16: getstatic #1
        0xbf, // 19: athrow
        0x3a, 0x04, // 20: astore 4 (handler)
        0x1f, // 22: lload_1
        0x0a, // 23: lconst_1
        0x61, // 24: ladd
        0x40, // 25: lstore_1
        0xa7, 0x00, 0x03, // 26: goto -> 29 (Wait: iflt goes to 28 -> noop? Use direct 29!)
    ];
    // Re-encode compactly without extra goto:
    code = vec![
        0x09,             // 0: lconst_0
        0x40,             // 1: lstore_1
        0x03,             // 2: iconst_0
        0x3e,             // 3: istore_3
        0x1d,             // 4: iload_3
        0x1a,             // 5: iload_0
        0x10, 100,        // 6: bipush 100
        0x6c,             // 8: idiv
        0xa2, 0x00, 0x17, // 9: if_icmpge -> 32 (9 + 23 = 32)
        0x1d,             // 12: iload_3
        0x9b, 0x00, 0x0e, // 13: iflt -> 27 (13 + 14 = 27)
        0xb2, 0x00, 0x01, // 16: getstatic #1
        0xbf,             // 19: athrow
        0x3a, 0x04,       // 20: astore 4 (handler)
        0x1f,             // 22: lload_1
        0x0a,             // 23: lconst_1
        0x61,             // 24: ladd
        0x40,             // 25: lstore_1
        0x00,             // 26: nop
        0x84, 0x03, 0x01, // 27: iinc 3, 1
        0xa7, 0xff, 0xe6, // 30: goto -> 4 (30 - 26 = 4)
        0x1f,             // 33: lload_1
        0xad,             // 34: lreturn
    ];
    // Fix if_icmpge offset: 33 - 9 = 24 = 0x18
    code[11] = 0x18;

    let addrs = event_addrs();
    let mut b = IrBuilder::new(1, 5);
    b.set_static_field_info(HashMap::from([(
        16usize,
        (9u32, 0u32 as usize, b'L', false),
    )]));
    b.add_plain_static_reads([(9u32, 0u32)]);
    b.set_static_initialized_classes(HashSet::from([9u32]));
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 16,
        end_pc: 20,
        handler_pc: 20,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(addrs));

    let mut g = b.build(&code, code.len()).expect("throwCatch IR builds");
    g.direct_static_fields = vec![(9u32, 0u32)];
    g.trusted_final_static_fields = vec![(9u32, 0u32)];
    g.static_final_non_null.insert((9u32, 0u32));
    crate::ir_optimize::optimize(&mut g);
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Phi),
        "OpCostRows.throwCatch must retire to closed form with zero loop Phis"
    );
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Throw),
        "OpCostRows.throwCatch must keep zero Op::Throw nodes"
    );
    assert_eq!(
        g.nodes.iter().filter(|n| n.op == Op::Div).count(),
        1,
        "OpCostRows.throwCatch must compute n / 100 once"
    );
}

#[test]
fn opcost_throw_new_dead_catch_elides_alloc_and_init() {
    // static long throwNew(int n) {
    //   long s = 0;
    //   for (int i = 0; i < n / 100; i++) {
    //     try { if (i >= 0) throw new IllegalStateException(); }
    //     catch (IllegalStateException e) { s++; }
    //   }
    //   return s;
    // }
    let mut code = vec![
        0x09,             // 0: lconst_0
        0x40,             // 1: lstore_1
        0x03,             // 2: iconst_0
        0x3e,             // 3: istore_3
        0x1d,             // 4: iload_3
        0x1a,             // 5: iload_0
        0x10, 100,        // 6: bipush 100
        0x6c,             // 8: idiv
        0xa2, 0x00, 0x1c, // 9: if_icmpge -> 37
        0x1d,             // 12: iload_3
        0x9b, 0x00, 0x12, // 13: iflt -> 31
        0xbb, 0x00, 0x01, // 16: new #1 (IllegalStateException)
        0x59,             // 19: dup
        0xb7, 0x00, 0x02, // 20: invokespecial #2 (<init>()V)
        0xbf,             // 23: athrow
        0x3a, 0x04,       // 24: astore 4 (dead caught exception e)
        0x1f,             // 26: lload_1
        0x0a,             // 27: lconst_1
        0x61,             // 28: ladd
        0x40,             // 29: lstore_1
        0x00,             // 30: nop
        0x84, 0x03, 0x01, // 31: iinc 3, 1
        0xa7, 0xff, 0xe2, // 34: goto -> 4 (34 - 30 = 4)
        0x1f,             // 37: lload_1
        0xad,             // 38: lreturn
    ];
    let _ = &mut code;

    let init_info = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/IllegalStateException",
        method_name: "<init>",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 9,
        owner_class_id: 10,
    }));
    let info_ptr = init_info as *const JitInvokeInfo as usize;

    let addrs = event_addrs();
    let mut b = IrBuilder::new(1, 5);
    b.set_new_info(HashMap::from([(16usize, (10u32, 0usize))]), Default::default());
    b.set_invoke_info(HashMap::from([(20usize, (info_ptr, 1usize, b'V'))]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 16,
        end_pc: 24,
        handler_pc: 24,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(addrs));

    let mut g = b.build(&code, code.len()).expect("throwNew IR builds");
    assert!(
        !g.nodes.iter().any(|n| matches!(n.op, Op::New { .. })),
        "dead locally-caught IllegalStateException allocation must be elided"
    );
    assert!(
        !g.nodes.iter().any(|n| matches!(n.op, Op::Call { .. })),
        "dead locally-caught IllegalStateException.<init> must be elided"
    );
    crate::ir_optimize::optimize(&mut g);
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Phi),
        "elided throwNew must also retire to closed form"
    );
}

#[test]
fn opcost_throw_new_used_exception_keeps_alloc_and_init() {
    // int test() {
    //   int s = 0;
    //   try {
    //     throw new IllegalStateException("bad");
    //   } catch (IllegalStateException e) {
    //     if (e.getMessage() != null) s++;
    //   }
    //   return s;
    // }
    let code = vec![
        0x03,             // 0: iconst_0
        0x3c,             // 1: istore_1 (s)
        0xbb, 0x00, 0x01, // 2: new #1 (IllegalStateException)
        0x59,             // 5: dup
        0x01,             // 6: aconst_null (msg arg)
        0xb7, 0x00, 0x02, // 7: invokespecial #2 (<init>(String)V)
        0xbf,             // 10: athrow
        0x4d,             // 11: astore_2 (e)
        0x2c,             // 12: aload_2
        0xb6, 0x00, 0x03, // 13: invokevirtual #3 (getMessage()String)
        0xc6, 0x00, 0x06, // 16: ifnull -> 22
        0x84, 0x01, 0x01, // 19: iinc 1, 1
        0x1b,             // 22: iload_1
        0xac,             // 23: ireturn
    ];

    let init_info = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/IllegalStateException",
        method_name: "<init>",
        descriptor: "(Ljava/lang/String;)V",
        num_jit_args: 2,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 9,
        owner_class_id: 10,
    }));
    let msg_info = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/Throwable",
        method_name: "getMessage",
        descriptor: "()Ljava/lang/String;",
        num_jit_args: 1,
        return_type: b'L',
        invoke_kind: 0,
        declaring_class_id: 9,
        owner_class_id: 10,
    }));
    let init_ptr = init_info as *const JitInvokeInfo as usize;
    let msg_ptr = msg_info as *const JitInvokeInfo as usize;

    let mut b = IrBuilder::new(0, 3);
    b.set_new_info(HashMap::from([(2usize, (10u32, 2usize))]), Default::default());
    b.set_invoke_info(HashMap::from([
        (7usize, (init_ptr, 2usize, b'V')),
        (13usize, (msg_ptr, 1usize, b'L')),
    ]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 2,
        end_pc: 11,
        handler_pc: 11,
        catch: IrCatchClass::Class(10),
    }]);

    let g = b.build(&code, code.len()).expect("escape throwNew IR builds");
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| matches!(n.op, Op::New { .. }))
            .count(),
        1,
        "exception with e.getMessage() use must keep Op::New"
    );
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| matches!(n.op, Op::Call { .. }))
            .count(),
        2,
        "exception with e.getMessage() use must keep both <init> and getMessage calls"
    );
}

#[test]
fn opcost_throw_new_surviving_div_guard_keeps_alloc_and_init() {
    // int test(int d) {
    //   try {
    //     new IllegalStateException; dup; (10 / d); <init>(); athrow;
    //   } catch (IllegalStateException ex) { return 1; }
    // }
    // The surviving Op::Guard / Op::Div between `new` and `<init>`/`athrow`
    // captures the allocated exception in its safepoint snapshot, so elision
    // must preserve Op::New and Op::Call (no null-replacement on deopt).
    let code = vec![
        0xbb, 0x00, 0x01, // 0: new #1 (IllegalStateException)
        0x59,             // 3: dup
        0x10, 10,         // 4: bipush 10
        0x1a,             // 6: iload_0 (d)
        0x6c,             // 7: idiv (surviving Guard/Div capturing new_id on stack)
        0x57,             // 8: pop
        0xb7, 0x00, 0x02, // 9: invokespecial #2 (<init>()V)
        0xbf,             // 12: athrow
        0x4c,             // 13: astore_1 (dead caught ex)
        0x04,             // 14: iconst_1
        0xac,             // 15: ireturn
    ];

    let init_info = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/IllegalStateException",
        method_name: "<init>",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 9,
        owner_class_id: 10,
    }));
    let info_ptr = init_info as *const JitInvokeInfo as usize;

    let mut b = IrBuilder::new(1, 2);
    b.set_param_types(&[IrType::Int]);
    b.set_new_info(HashMap::from([(0usize, (10u32, 0usize))]), Default::default());
    b.set_invoke_info(HashMap::from([(9usize, (info_ptr, 1usize, b'V'))]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 0,
        end_pc: 13,
        handler_pc: 13,
        catch: IrCatchClass::Class(10),
    }]);

    let g = b.build(&code, code.len()).expect("div-guarded throwNew builds");
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| matches!(n.op, Op::New { .. }))
            .count(),
        1,
        "surviving Guard/Div snapshot between new and <init> must keep Op::New"
    );
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| matches!(n.op, Op::Call { .. }))
            .count(),
        1,
        "surviving Guard/Div snapshot between new and <init> must keep <init> call"
    );
}

#[test]
fn opcost_throw_catch_retires_hoisted_static_loop_to_closed_form() {
    #[rustfmt::skip]
    let code: [u8; 29] = [
        0x03,             // 0: iconst_0
        0x3c,             // 1: istore_1 (s)
        0x03,             // 2: iconst_0
        0x3d,             // 3: istore_2 (i)
        0x1c,             // 4: iload_2
        0x1a,             // 5: iload_0 (n)
        0xa2, 0x00, 0x15, // 6: if_icmpge 27
        0x1c,             // 9: iload_2
        0x9b, 0x00, 0x0b, // 10: iflt 21
        0xb2, 0x00, 0x01, // 13: getstatic #1 (EX)
        0xbf,             // 16: athrow
        0x4e,             // 17: astore_3 (handler)
        0x84, 0x01, 0x01, // 18: iinc 1, 1
        0x84, 0x02, 0x01, // 21: iinc 2, 1
        0xa7, 0xff, 0xec, // 24: goto 4
        0x1b,             // 27: iload_1
        0xac,             // 28: ireturn
    ];

    let addrs = event_addrs();
    let mut b = IrBuilder::new(1, 4);
    b.set_static_field_info(HashMap::from([(
        13usize,
        (9u32, 0u32 as usize, b'L', false),
    )]));
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 13,
        end_pc: 17,
        handler_pc: 17,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(addrs));

    let mut g = b.build(&code, code.len()).expect("throwCatch IR builds");
    g.direct_static_fields.push((9, 0));
    crate::ir_optimize::optimize(&mut g);
    let has_loop = g.nodes.iter().any(|n| n.op == Op::Region);
    assert!(
        !has_loop,
        "throwCatch loop should retire to closed form after LoadStatic(EX) is hoisted"
    );
    let has_load_static = g
        .nodes
        .iter()
        .any(|n| matches!(n.op, Op::LoadStatic { .. }));
    assert!(
        !has_load_static,
        "dead direct LoadStatic(EX) should be removed once throwCatch loop retires"
    );
}

#[test]
fn opcost_throw_catch_dynamic_edge_direct_guard_retires_loop() {
    #[rustfmt::skip]
    let code: [u8; 29] = [
        0x03,             // 0: iconst_0
        0x3c,             // 1: istore_1 (s)
        0x03,             // 2: iconst_0
        0x3d,             // 3: istore_2 (i)
        0x1c,             // 4: iload_2
        0x1a,             // 5: iload_0 (n)
        0xa2, 0x00, 0x15, // 6: if_icmpge 27
        0x1c,             // 9: iload_2
        0x9b, 0x00, 0x0b, // 10: iflt 21
        0xb2, 0x00, 0x01, // 13: getstatic #1 (EX)
        0xbf,             // 16: athrow
        0x4e,             // 17: astore_3 (handler)
        0x84, 0x01, 0x01, // 18: iinc 1, 1
        0x84, 0x02, 0x01, // 21: iinc 2, 1
        0xa7, 0xff, 0xec, // 24: goto 4
        0x1b,             // 27: iload_1
        0xac,             // 28: ireturn
    ];

    let addrs = event_addrs();
    let (name_ptr, name_len) =
        crate::intern_typecheck_target_with_finality("java/lang/RuntimeException", None, false);
    let mut b = IrBuilder::new(1, 4);
    b.set_static_field_info(HashMap::from([(13usize, (9u32, 0usize, b'L', false))]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 13,
        end_pc: 17,
        handler_pc: 17,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_local_throw_catch_targets(vec![Some((name_ptr as usize, name_len))]);
    b.set_exception_event_guard(Some(addrs));

    let mut g = b
        .build(&code, code.len())
        .expect("throwCatch dynamic-edge IR builds");
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Throw),
        "dynamic local throw edge with frame state must emit Op::Guard, not Op::Throw"
    );
    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op == Op::If && n.bytecode_pc == Some(16)),
        "dynamic local throw edge with frame state must not emit Op::If at athrow"
    );
    assert!(
        g.nodes.iter().any(|n| {
            matches!(n.op, Op::Guard { bci: 16 })
                && n.input_opt(1)
                    .and_then(|cid| g.node_opt(cid))
                    .is_some_and(|cn| matches!(cn.op, Op::InstanceOf { .. }))
        }),
        "expected direct Op::Guard(InstanceOf) at athrow pc 16"
    );

    g.direct_static_fields = vec![(9, 0)];
    let despec = crate::deopt::DespecRegistry::new();
    crate::ir_optimize::optimize_with(
        &mut g,
        crate::ir_optimize::OptimizeContext {
            despec: Some(&despec),
            method_key: "T.f(I)I",
            osr_route: false,
        },
    );

    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Phi),
        "throwCatch loop must collapse to closed form after hoisting Guard(InstanceOf)"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "post-optimize")
        .expect("retired throwCatch IR must verify");
}

#[test]
fn opcost_throw_new_in_local_across_deopting_div_keeps_alloc_and_local_slot() {
    // int test(int d) {
    //   try {
    //     IllegalStateException ex = new IllegalStateException(); // astore_1
    //     int q = 10 / d; // deopts when d == 0 with local 1 live!
    //     throw ex;       // aload_1; athrow
    //   } catch (IllegalStateException e) { return 1; }
    // }
    let code = vec![
        0xbb, 0x00, 0x01, // 0: new #1 (IllegalStateException)
        0x59,             // 3: dup
        0xb7, 0x00, 0x02, // 4: invokespecial #2 (<init>()V)
        0x4c,             // 7: astore_1
        0x10, 0x0a,       // 8: bipush 10
        0x1a,             // 10: iload_0 (d)
        0x6c,             // 11: idiv
        0x57,             // 12: pop
        0x2b,             // 13: aload_1
        0xbf,             // 14: athrow
        0x4d,             // 15: astore_2 (handler)
        0x04,             // 16: iconst_1
        0xac,             // 17: ireturn
    ];
    let init_info = Box::leak(Box::new(JitInvokeInfo {
        class_name: "java/lang/IllegalStateException",
        method_name: "<init>",
        descriptor: "()V",
        num_jit_args: 1,
        return_type: b'V',
        invoke_kind: 1,
        declaring_class_id: 9,
        owner_class_id: 10,
    }));
    let init_ptr = init_info as *const JitInvokeInfo as usize;

    let mut b = IrBuilder::new(1, 3);
    b.set_new_info(HashMap::from([(0usize, (10u32, 2usize))]), Default::default());
    b.set_invoke_info(HashMap::from([(4usize, (init_ptr, 1usize, b'V'))]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 0,
        end_pc: 15,
        handler_pc: 15,
        catch: IrCatchClass::Class(10),
    }]);

    let g = b.build(&code, code.len()).expect("local throw across idiv builds");
    assert_eq!(
        g.nodes
            .iter()
            .filter(|n| matches!(n.op, Op::New { .. }))
            .count(),
        1,
        "exception stored in local across deopting idiv must keep Op::New"
    );
    crate::ir_verify::verify_graph_at_phase(&g, "build").expect("IR must verify");
}
