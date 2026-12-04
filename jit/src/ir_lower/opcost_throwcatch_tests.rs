use super::*;
use crate::ir::{IrBuilder, IrCatchClass, IrLocalThrowRow};
use std::collections::HashMap;

static FLAG_THROW: u8 = 0;
static FLAG_CATCH: u8 = 0;

fn event_addrs() -> [usize; 2] {
    [
        std::ptr::from_ref(&FLAG_THROW) as usize,
        std::ptr::from_ref(&FLAG_CATCH) as usize,
    ]
}

fn lower_test_graph(g: &Graph, num_params: usize, num_locals: usize) -> CompiledMethod {
    let schedule = crate::ir_schedule::schedule(g);
    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let helpers: JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    let empty_hints: HashMap<usize, bool> = HashMap::new();
    let no_direct: HashMap<usize, (usize, bool)> = HashMap::new();
    let no_ic: HashMap<usize, (usize, usize)> = HashMap::new();
    let no_compact: HashMap<(usize, bool), (u32, bool, u8)> = HashMap::new();
    lower_inner_with_array_list(
        &crate::DirectHelperTable::EMPTY,
        g,
        &schedule,
        num_params,
        num_locals,
        &helpers,
        &empty_hints,
        &[],
        None,
        &no_direct,
        &no_ic,
        &no_compact,
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("graph lowers")
}

#[test]
fn opcost_throwcatch_retires_loop_drops_dead_loadstatic_and_skips_vpxor() {
    crate::x64::set_moving_young_override(Some(false));
    // static long throwCatch(int n) {
    //   long s = 0;
    //   for (int i = 0; i < n / 100; i++) {
    //     try { if (i >= 0) throw EX; } catch (RuntimeException e) { s++; }
    //   }
    //   return s;
    // }
    let code: Vec<u8> = vec![
        0x09,             // 0: lconst_0
        0x37, 0x01,       // 1: lstore_1
        0x03,             // 3: iconst_0
        0x36, 0x03,       // 4: istore_3
        0x15, 0x03,       // 6: iload_3
        0x1a,             // 8: iload_0
        0x10, 0x64,       // 9: bipush 100
        0x6c,             // 11: idiv
        0xa2, 0x00, 0x19, // 12: if_icmpge +25 -> 37
        0x15, 0x03,       // 15: iload_3
        0x9b, 0x00, 0x0e, // 17: iflt +14 -> 31
        0xb2, 0x00, 0x02, // 20: getstatic EX
        0xbf,             // 23: athrow
        0x3a, 0x04,       // 24: astore 4
        0x1f,             // 26: lload_1
        0x0a,             // 27: lconst_1
        0x61,             // 28: ladd
        0x37, 0x01,       // 29: lstore_1
        0x84, 0x03, 0x01, // 31: iinc 3, 1
        0xa7, 0xff, 0xe4, // 34: goto -28 -> 6
        0x1f,             // 37: lload_1
        0xad,             // 38: lreturn
    ];
    let mut b = IrBuilder::new(1, 5);
    b.set_param_types(&[IrType::Int]);
    b.set_static_field_info(HashMap::from([(20usize, (9u32, 0usize, b'L', false))]));
    b.set_static_final_exact_classes(HashMap::from([((9u32, 0u32), 10u32)]));
    b.set_local_throw_rows(vec![IrLocalThrowRow {
        start_pc: 20,
        end_pc: 24,
        handler_pc: 24,
        catch: IrCatchClass::Class(10),
    }]);
    b.set_exception_event_guard(Some(event_addrs()));

    let mut g = b.build(&code, code.len()).expect("throwCatch IR builds");
    crate::ea_ir_bridge::ir_prune_dead_snapshot_locals(&mut g, &code, code.len());
    crate::ir_optimize::optimize(&mut g);
    let pruned =
        crate::ea_ir_bridge::ir_prune_unconsumable_snapshots_and_cleanup(&mut g, &[], None);
    assert!(pruned > 0, "athrow/handler snapshots must be pruned");

    assert!(
        !g.nodes
            .iter()
            .any(|n| n.op != Op::Dead && matches!(n.op, Op::LoadStatic { .. })),
        "LoadStatic(EX) must be eliminated when EX is locally thrown & caught"
    );
    assert!(
        !g.nodes.iter().any(|n| n.op == Op::Merge),
        "closed-form loop retirement must retire throwCatch's loop"
    );

    let cm = lower_test_graph(&g, 1, 5);
    let code_bytes = cm._buffer_slice_for_debug();
    // Non-leaf lean reference-free frame: neither VPXOR XMM5/YMM5 clear nor FS thread fetch.
    assert!(
        !code_bytes
            .windows(4)
            .any(|w| w == [0xC5, 0xD1, 0xEF, 0xED] || w == [0xC5, 0xD5, 0xEF, 0xED]),
        "lean ref-free non-leaf frame must not emit VPXOR XMM5/YMM5 frame clear"
    );
    let mut dec = iced_x86::Decoder::with_ip(
        64,
        code_bytes,
        code_bytes.as_ptr() as u64,
        iced_x86::DecoderOptions::NONE,
    );
    while dec.can_decode() {
        let insn = dec.decode();
        assert!(
            !matches!(
                insn.segment_prefix(),
                iced_x86::Register::FS | iced_x86::Register::GS
            ),
            "ref-free body must not emit FS/GS thread-fetch prefix: {insn}"
        );
    }

    for (n, want) in [(-500i64, 0i64), (0, 0), (99, 0), (100, 1), (10_000, 100)] {
        // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
        let got = unsafe { cm.try_call_with_context(0, &[n]).expect("call") };
        assert_eq!(got, want, "throwCatch({n})");
    }
}

#[test]
fn non_leaf_ref_free_guard_frame_skips_avx_prologue_clear() {
    crate::x64::set_moving_young_override(Some(false));
    // Non-leaf (has Op::Guard at bci=0) yet completely reference-free.
    let mut b = IrBuilder::new(1, 2);
    b.set_param_types(&[IrType::Int]);
    b.set_exception_event_guard(Some(event_addrs()));
    let code = [0x1a, 0x04, 0x60, 0xac]; // iload_0; iconst_1; iadd; ireturn
    let mut g = b.build(&code, code.len()).expect("IR build");
    crate::ir_optimize::optimize(&mut g);

    let cm = lower_test_graph(&g, 1, 2);
    let code_bytes = cm._buffer_slice_for_debug();
    assert!(
        !code_bytes
            .windows(4)
            .any(|w| w == [0xC5, 0xD1, 0xEF, 0xED] || w == [0xC5, 0xD5, 0xEF, 0xED]),
        "lean ref-free guarded frame must skip VPXOR prologue clear"
    );
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let got = unsafe { cm.try_call_with_context(0, &[41]).expect("call") as i32 };
    assert_eq!(got, 42);
}
