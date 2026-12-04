use super::*;
use crate::deopt::DeoptReason;
use crate::ir::IrBuilder;

/// `int f(int n) { if (n <= 0) return 0; return 1 + R.f(n - 1); }` with
/// `R` = `this` (`aload_0`) or `null` (`aconst_null`), the invokevirtual
/// at pc 11 bound to this method.
fn code(receiver_op: u8) -> [u8; 18] {
    [
        0x1b, // 0:  iload_1
        0x9d, 0x00, 0x05, // 1:  ifgt +5 -> 6
        0x03, // 4:  iconst_0
        0xac, // 5:  ireturn
        0x04, // 6:  iconst_1
        receiver_op, // 7:  aload_0 | aconst_null
        0x1b, // 8:  iload_1
        0x04, // 9:  iconst_1
        0x64, // 10: isub
        0xb6, 0x00, 0x02, // 11: invokevirtual #2 (this method)
        0x60, // 14: iadd
        0xac, // 15: ireturn
        0, 0,
    ]
}

extern "C" fn guard_ok(_vm: i64, _ctor_receiver: i64) -> i64 {
    0
}

extern "C" fn service(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
    0
}

fn rows_for(desc: &'static str, num_jit_args: usize) -> (usize, usize) {
    let ir_row: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        class_name: "pkg/Inst",
        method_name: "f",
        descriptor: desc,
        num_jit_args,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));
    let twin: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        invoke_kind: 1,
        ..*ir_row
    }));
    (
        ir_row as *const JitInvokeInfo as usize,
        twin as *const JitInvokeInfo as usize,
    )
}

fn graph(receiver_op: u8, with_twin: bool) -> (Graph, usize, usize) {
    let (ir_row, twin) = rows_for("(I)I", 2);
    let mut b = IrBuilder::new(2, 2);
    b.set_param_types(&[IrType::Ref, IrType::Int]);
    b.graph.receiver_param = Some(0);
    let mut invoke_info = HashMap::new();
    invoke_info.insert(11usize, (ir_row, 2usize, b'I'));
    b.set_invoke_info(invoke_info);
    let mut g = b.build(&code(receiver_op), 16).expect("IR build");
    if with_twin {
        g.self_call_service_infos = vec![(ir_row, twin)];
    }
    (g, ir_row, twin)
}

fn lower_graph_arity(g: &Graph, num_params: usize) -> Option<CompiledMethod> {
    let schedule = crate::ir_schedule::schedule(g);
    // SAFETY: zeroed helper table with self-call stack guard and deopt service wired.
    let mut helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.self_call_stack_guard = guard_ok as *const () as usize;
    helpers.service_callee_deopt = service as *const () as usize;
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    lower_inner(
        g,
        &schedule,
        num_params,
        num_params,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
    )
}

fn the_call(g: &Graph) -> &Node {
    let calls: Vec<&Node> = g
        .nodes
        .iter()
        .filter(|n| Lowerer::is_direct_self_call(n))
        .collect();
    assert_eq!(calls.len(), 1, "fixture: one direct self-call");
    calls[0]
}

fn null_checks(cm: &CompiledMethod) -> usize {
    cm._deopt_point_boxes
        .iter()
        .filter(|p| p.reason == DeoptReason::NullCheck)
        .count()
}

fn bakes(cm: &CompiledMethod, word: usize) -> bool {
    let needle = (word as u64).to_le_bytes();
    cm.code_bytes().windows(8).any(|w| w == needle)
}

#[test]
fn the_receiver_is_argument_0_of_an_instance_row_only() {
    let (g, _, _) = graph(0x2a, true);
    let call = the_call(&g);
    let recv = Lowerer::direct_self_call_receiver(call).expect("a receiver");
    assert!(matches!(g.nodes[recv as usize].op, Op::Param(0)));
    let fib: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        num_jit_args: 1,
        // SAFETY: rows_for returns a leaked, initialized JitInvokeInfo.
        ..*unsafe { &*(rows_for("(I)I", 2).0 as *const JitInvokeInfo) }
    }));
    assert!(!crate::self_call_info_has_receiver(fib));
}

#[test]
fn a_self_call_on_this_plants_no_null_check_and_bakes_the_twin() {
    let (g, ir_row, twin) = graph(0x2a, true);
    let cm = lower_graph_arity(&g, 2).expect("the instance self-call lowers");
    assert_eq!(null_checks(&cm), 0);
    assert!(bakes(&cm, twin), "the service is handed the kind-1 twin");
    assert!(!bakes(&cm, ir_row), "the kind-4 row never reaches the VM");
}

#[test]
fn a_self_call_on_another_receiver_null_checks_it() {
    let (g, _, twin) = graph(0x01, true);
    {
        let call = the_call(&g);
        let recv = Lowerer::direct_self_call_receiver(call).expect("a receiver");
        assert!(!matches!(g.nodes[recv as usize].op, Op::Param(0)));
    }
    let cm = lower_graph_arity(&g, 2).expect("the instance self-call lowers");
    assert_eq!(null_checks(&cm), 1, "one NullCheck deopt, at the invoke");
    assert!(bakes(&cm, twin));
}

#[test]
fn a_receiver_carrying_self_call_without_its_twin_is_refused() {
    let (g, _, _) = graph(0x2a, false);
    assert!(lower_graph_arity(&g, 2).is_none());
}

/// Static 6-arg self-call (`vm_ptr` + 6 Java ints = 7 ABI slots, spilling onto
/// the outgoing stack block on both Win64 and SysV), including negative `int`
/// propagation across recursion:
/// `static int s(int n, int a, int b, int c, int d, int e)`:
/// `if (n <= 0) return a + b + c + d + e;`
/// `return s(n - 1, a + 1, b + 2, c + 3, d + 4, e - 10);`
#[test]
fn static_self_call_executes_with_overflow_stack_arguments() {
    #[rustfmt::skip]
    let bc: &[u8] = &[
        0x1a,             //  0: iload_0 (n)
        0x9d, 0x00, 0x10, //  1: ifgt +16 -> 17
        0x1b,             //  4: iload_1 (a)
        0x1c, 0x60,       //  5: iload_2 (b), iadd
        0x1d, 0x60,       //  7: iload_3 (c), iadd
        0x15, 0x04, 0x60, //  9: iload 4 (d), iadd
        0x15, 0x05, 0x60, // 12: iload 5 (e), iadd
        0xac,             // 15: ireturn
        0x00,             // 16: nop (pad so target 17 is exact)
        0x1a, 0x04, 0x64, // 17: iload_0, iconst_1, isub
        0x1b, 0x04, 0x60, // 20: iload_1, iconst_1, iadd
        0x1c, 0x05, 0x60, // 23: iload_2, iconst_2, iadd
        0x1d, 0x06, 0x60, // 26: iload_3, iconst_3, iadd
        0x15, 0x04, 0x07, 0x60, // 29: iload 4, iconst_4, iadd
        0x15, 0x05, 0x10, 0x0a, 0x64, // 33: iload 5, bipush 10, isub
        0xb8, 0x00, 0x02, // 38: invokestatic #2
        0xac,             // 41: ireturn
    ];
    let info: &'static JitInvokeInfo = Box::leak(Box::new(JitInvokeInfo {
        class_name: "pkg/Stat",
        method_name: "s",
        descriptor: "(IIIIII)I",
        num_jit_args: 6,
        return_type: b'I',
        invoke_kind: 4,
        declaring_class_id: 0,
        owner_class_id: 0,
    }));
    let info_ptr = info as *const JitInvokeInfo as usize;
    let mut b = IrBuilder::new(6, 6);
    b.set_param_types(&[IrType::Int; 6]);
    let mut invoke_info = HashMap::new();
    invoke_info.insert(38usize, (info_ptr, 6usize, b'I'));
    b.set_invoke_info(invoke_info);
    let mut g = b.build(bc, bc.len()).expect("IR build");
    crate::ir_optimize::optimize(&mut g);
    let cm = lower_graph_arity(&g, 6).expect("6-arg static self-call lowers");
    // n=5: (10+5) + (20+10) + (30+15) + (40+20) + (-5 - 50) = 15 + 30 + 45 + 60 - 55 = 95
    // SAFETY: lowered body takes vm_ptr + 6 integer args and calls no VM pointer.
    let got = unsafe { cm.try_call_with_context(0, &[5, 10, 20, 30, 40, -5]) };
    assert_eq!(got.map(|v| v as i32), Ok(95));
}

/// Instance 5-arg self-call (`this` + 5 ints = 6 Java args + `vm_ptr` = 7 ABI
/// slots, spilling onto the outgoing stack block on both Win64 and SysV):
/// `int m(int n, int a, int b, int c, int d)`:
/// `if (n <= 0) return a + b + c + d; return 1 + this.m(n - 1, a, b, c, d + 2);`
#[test]
fn instance_self_call_executes_with_overflow_stack_arguments() {
    #[rustfmt::skip]
    let bc: &[u8] = &[
        0x1b,             //  0: iload_1 (n)
        0x9d, 0x00, 0x0d, //  1: ifgt +13 -> 14
        0x1c,             //  4: iload_2 (a)
        0x1d, 0x60,       //  5: iload_3 (b), iadd
        0x15, 0x04, 0x60, //  7: iload 4 (c), iadd
        0x15, 0x05, 0x60, // 10: iload 5 (d), iadd
        0xac,             // 13: ireturn
        0x04,             // 14: iconst_1
        0x2a,             // 15: aload_0 (this)
        0x1b, 0x04, 0x64, // 16: iload_1, iconst_1, isub
        0x1c,             // 19: iload_2
        0x1d,             // 20: iload_3
        0x15, 0x04,       // 21: iload 4
        0x15, 0x05, 0x05, 0x60, // 23: iload 5, iconst_2, iadd
        0xb6, 0x00, 0x02, // 27: invokevirtual #2 (this.m)
        0x60,             // 30: iadd
        0xac,             // 31: ireturn
    ];
    let (ir_row, twin) = rows_for("(IIIII)I", 6);
    let mut b = IrBuilder::new(6, 6);
    b.set_param_types(&[
        IrType::Ref,
        IrType::Int,
        IrType::Int,
        IrType::Int,
        IrType::Int,
        IrType::Int,
    ]);
    b.graph.receiver_param = Some(0);
    let mut invoke_info = HashMap::new();
    invoke_info.insert(27usize, (ir_row, 6usize, b'I'));
    b.set_invoke_info(invoke_info);
    let mut g = b.build(bc, bc.len()).expect("IR build");
    g.self_call_service_infos = vec![(ir_row, twin)];
    crate::ir_optimize::optimize(&mut g);
    let cm = lower_graph_arity(&g, 6).expect("6-slot instance self-call lowers");
    assert_eq!(null_checks(&cm), 0);
    // n=4: 4 + (1 + 2 + 3 + (4 + 4*2)) = 4 + 1 + 2 + 3 + 12 = 22
    // SAFETY: dummy non-null receiver word is forwarded untouched across recursion.
    let got = unsafe { cm.try_call_with_context(0, &[0x1234_5678, 4, 1, 2, 3, 4]) };
    assert_eq!(got.map(|v| v as i32), Ok(22));
}
