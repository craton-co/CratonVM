//! Size and contract checks for shared cold tails in `deopt_stubs.rs` and
//! outlined compact `getfield` slowpaths in `op_field.rs`.

use crate::x64::Compiler;

fn stub_test_compiler() -> Compiler {
    let alloc_result = crate::regalloc::RegAllocResult {
        assignments: vec![None],
        xmm_assignments: Vec::new(),
        used_callee_saved: Vec::new(),
        used_xmm_regs: Vec::new(),
        block_live_in: Vec::new(),
    };
    let mut helpers = cratonvm_jit_api::JitRuntimeHelpers::default();
    helpers.throw_aioobe = stub_test_compiler as usize;
    helpers.jit_npe_with_action = stub_test_compiler as usize + 0x20;
    helpers.set_throw_bci = stub_test_compiler as usize + 0x40;
    helpers.getfield = stub_test_compiler as usize + 0x60;
    helpers.read_bounds_addr = stub_test_compiler as usize + 0x80;
    Compiler::new(
        "shared-cold-tail-size-test".to_string(),
        crate::ExecutableBuffer::new(16384).expect("test executable buffer"),
        1,
        1,
        16,
        true,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        alloc_result,
        false,
        helpers,
        0,
        false,
        false,
        false,
        false,
        false,
        Vec::new(),
    )
}

#[test]
fn exception_check_stubs_share_cold_tail_across_bcis() {
    let mut one = stub_test_compiler();
    let p0 = one.emit_jcc_rel32_patch(0x84);
    one.exception_check_stubs.push((p0, 3));
    let start1 = one.buf.pos();
    one.emit_exception_check_stub();
    let single_bytes = one.buf.pos() - start1;

    let mut many = stub_test_compiler();
    for bci in 0..20usize {
        let p = many.emit_jcc_rel32_patch(0x84);
        many.exception_check_stubs.push((p, bci * 3));
    }
    let start20 = many.buf.pos();
    many.emit_exception_check_stub();
    let twenty_bytes = many.buf.pos() - start20;

    // 20 distinct BCIs share one cold tail (~7-10B per additional BCI, ~177B
    // total vs 20 * 32B = 640B unshared).
    assert!(
        twenty_bytes < single_bytes * 7,
        "expected shared exception-check tail: 1 site = {single_bytes}B, 20 sites = {twenty_bytes}B"
    );
}

#[test]
fn null_check_store_stubs_eliminate_duplicate_trap_key_loop_and_share_tail() {
    let mut one = stub_test_compiler();
    let p0 = one.emit_jcc_rel32_patch(0x84);
    one.null_check_store_stubs.push((1, p0, 7, 12));
    let start1 = one.buf.pos();
    one.emit_null_check_store_stubs();
    let single_bytes = one.buf.pos() - start1;

    let mut many = stub_test_compiler();
    for i in 0..12usize {
        let p = many.emit_jcc_rel32_patch(0x84);
        many.null_check_store_stubs
            .push(((i % 4) as u8 + 1, p, (i as u32) + 1, i * 4));
    }
    let start12 = many.buf.pos();
    many.emit_null_check_store_stubs();
    let twelve_bytes = many.buf.pos() - start12;

    // Previously a trap_key != 0 entry emitted TWO full stubs (~175B/site).
    // Unified + tail-shared emission keeps 1 site at ~49B and 12 sites at ~331B.
    assert!(
        single_bytes < 80 && twelve_bytes < single_bytes * 8,
        "expected unified + shared null-check stubs: 1 site = {single_bytes}B, 12 sites = {twelve_bytes}B"
    );
}

#[test]
fn bounds_check_stubs_dedup_same_bci_and_keep_len_load_header() {
    let mut one = stub_test_compiler();
    let p0 = one.emit_jcc_rel32_patch(0x83);
    one.bounds_check_stubs.push((p0, 6));
    let start1 = one.buf.pos();
    one.emit_bounds_check_stubs();
    let single_bytes = one.buf.pos() - start1;

    let mut dup = stub_test_compiler();
    let pa = dup.emit_jcc_rel32_patch(0x83);
    let pb = dup.emit_jcc_rel32_patch(0x83);
    dup.bounds_check_stubs.push((pa, 6));
    dup.bounds_check_stubs.push((pb, 6));
    let start_dup = dup.buf.pos();
    dup.emit_bounds_check_stubs();
    let dup_bytes = dup.buf.pos() - start_dup;
    assert_eq!(
        dup_bytes, single_bytes,
        "two bounds-check edges at the same bci must share one stub"
    );
    let len_disp = u8::try_from(cratonvm_types::ARRAY_LENGTH_OFFSET).unwrap();
    assert_eq!(
        &dup.buf.as_slice()[start_dup..start_dup + 4],
        &[0x44, 0x8B, 0x50, len_disp],
        "bounds-check stub must start with MOV R10D, [RAX + ARRAY_LENGTH_OFFSET]"
    );

    let mut many = stub_test_compiler();
    for i in 0..12usize {
        let p = many.emit_jcc_rel32_patch(0x83);
        many.bounds_check_stubs.push((p, i * 5));
    }
    let start12 = many.buf.pos();
    many.emit_bounds_check_stubs();
    let twelve_bytes = many.buf.pos() - start12;
    assert!(
        twelve_bytes < single_bytes * 7,
        "expected shared AIOOBE tail: 1 site = {single_bytes}B, 12 sites = {twelve_bytes}B"
    );
}

#[test]
fn compact_getfield_outlines_cold_tail_during_compile_bytecode() {
    let mut c = stub_test_compiler();
    c.method_key = "Test.f:()I".to_string();
    // Bytecode: aload_0 (0x2a), getfield #1 (0xb4, 0x00, 0x01), ireturn (0xac)
    let code = [0x2au8, 0xb4, 0x00, 0x01, 0xac];
    c.field_info.push((1, 0, b'I'));
    c.field_info_idx.insert(1, 0);
    c.compact_field_off.insert(1, (16, false));
    assert!(c.compile_bytecode(&code, code.len()));
    assert!(
        !c.failed,
        "compile_bytecode with outlined compact getfield must succeed"
    );
    // pc_to_native[4] (`ireturn`) sits right after the hot compact load + push,
    // well under 55 bytes from pc_to_native[1] (`getfield`), while the ~95B
    // legacy + helper slowpath sits after `ireturn`.
    let gf_native = c.pc_to_native[1];
    let ret_native = c.pc_to_native[4];
    assert!(gf_native >= 0 && ret_native > gf_native);
    let hot_span = (ret_native - gf_native) as usize;
    assert!(
        hot_span < 64 && c.buf.pos() > ret_native as usize + 80,
        "expected hot compact getfield span < 64B with outlined cold tail after ireturn, got hot={hot_span}B total={}B ret={ret_native}",
        c.buf.pos()
    );
}
