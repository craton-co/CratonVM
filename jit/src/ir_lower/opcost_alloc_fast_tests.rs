use super::*;

#[test]
fn zgc_inline_announce_skips_lower_bound_when_valid_and_reload_zeroes_r9() {
    let mut buf_invalid = ExecutableBuffer::new(4096).expect("exec buf");
    let _ = emit_opcost_zgc_inline_announce(&mut buf_invalid, 16, Some(R8), false);
    let cmp_count_invalid = buf_invalid
        .as_slice()
        .windows(3)
        .filter(|w| *w == [0x45, 0x3B, 0x82])
        .count();
    assert_eq!(cmp_count_invalid, 2, "invalid announce checks both first and past_last");

    let mut buf_valid = ExecutableBuffer::new(4096).expect("exec buf");
    let _ = emit_opcost_zgc_inline_announce(&mut buf_valid, 16, Some(R8), true);
    let cmp_count_valid = buf_valid
        .as_slice()
        .windows(3)
        .filter(|w| *w == [0x45, 0x3B, 0x82])
        .count();
    assert_eq!(
        cmp_count_valid, 1,
        "announce_valid skips lower-bound compare against owned_words.first"
    );

    let mut g = Graph::empty(0);
    let st = g.add(Op::Start, IrType::Control, vec![], Some(0));
    let c0 = g.add(Op::Proj(0), IrType::Control, vec![st], Some(0));
    g.entry = st;
    g.exit = g.add(Op::Return, IrType::Void, vec![c0], Some(2));
    let g_leak: &'static Graph = Box::leak(Box::new(g));
    let sched_leak: &'static Schedule = Box::leak(Box::new(crate::ir_schedule::schedule(g_leak)));
    let plan_leak: &'static SlotPlan = Box::leak(Box::new(plan_slots(g_leak, sched_leak, None)));
    let mut lo = super::super::tests::lowerer_over(g_leak, sched_leak, plan_leak, 4096);
    let pos = lo.buf.pos();
    lo.emit_reload_zgc_announce_or_zero(0, 24, 16);
    let bytes = &lo.buf.as_slice()[pos..];
    assert!(
        bytes.windows(3).any(|w| w == [0x45, 0x31, 0xC9]),
        "emit_reload_zgc_announce_or_zero must emit XOR R9D, R9D: {bytes:02x?}"
    );
}
