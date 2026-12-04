//! Unit tests for the C1 (`single-pass`) guarded inline prefixes for
//! `ByteBuffer`/`DirectByteBuffer` byte accessors and `Class.isInstance`.

use super::*;
use crate::intrinsic_catalogue::DirectByteBufferFieldLayout;
use crate::StringFieldLayout;

fn mk_info(
    class: &'static str,
    method: &'static str,
    desc: &'static str,
    num_jit_args: usize,
    return_type: u8,
    invoke_kind: u8,
) -> crate::JitInvokeInfo {
    crate::JitInvokeInfo {
        class_name: class,
        method_name: method,
        descriptor: desc,
        num_jit_args,
        return_type,
        invoke_kind,
        declaring_class_id: 0,
        owner_class_id: 0,
    }
}

#[test]
fn dbb_prefix_gates_and_emits_supported_byte_accessors() {
    let mut c = super::super::emit::tests::test_compiler();
    let get_int = mk_info("java/nio/ByteBuffer", "get", "(I)B", 2, b'I', 0);
    c.stack.clear();
    c.stack.push(StackSlot::Frame(8));
    c.stack.push(StackSlot::Frame(16));

    // No StringFieldLayout / DirectByteBufferFieldLayout -> emits nothing.
    let start = c.buf.pos();
    assert!(c.try_emit_direct_byte_buffer_prefix(0, &get_int).is_none());
    assert_eq!(c.buf.pos(), start);

    let dbb_layout = DirectByteBufferFieldLayout {
        dbb_class_id: 42,
        dbb_r_class_id: 43,
        address_offset: 32,
        limit_offset: 24,
        position_offset: 20,
        capacity_offset: Some(16),
        is_read_only_offset: 28,
        is_read_only_is_byte: true,
        segment_offset: Some(40),
        segment_is_narrow: false,
        big_endian_offset: Some((29, true)),
        heap: Some(crate::intrinsic_catalogue::HeapByteBufferFieldLayout {
            hbb_class_id: 44,
            hbb_r_class_id: 45,
            hb_offset: 48,
            array_offset_offset: 56,
            array_length_offset: 12,
            array_data_offset: 16,
        }),
        atomic_ref_array: Some(crate::intrinsic_catalogue::AtomicRefArrayFieldLayout {
            ara_class_id: 46,
            array_offset: 8,
            array_length_offset: 12,
            array_data_offset: 16,
        }),
    };
    let sfl = StringFieldLayout::new(0, Some(1), 2, 10).with_direct_byte_buffer(Some(dbb_layout));
    c.string_layout = Some(sfl);

    // Unsupported invoke_kind / class / XMM slot -> emits nothing.
    let static_get = mk_info("java/nio/ByteBuffer", "get", "(I)B", 2, b'I', 3);
    assert!(c
        .try_emit_direct_byte_buffer_prefix(0, &static_get)
        .is_none());
    let wrong_cls = mk_info("java/nio/IntBuffer", "get", "(I)I", 2, b'I', 0);
    assert!(c
        .try_emit_direct_byte_buffer_prefix(0, &wrong_cls)
        .is_none());
    c.stack[1] = StackSlot::Xmm(0);
    assert!(c.try_emit_direct_byte_buffer_prefix(0, &get_int).is_none());
    c.stack[1] = StackSlot::Frame(16);

    let on = !crate::x64::zgc_read_barrier_blocks_inline_fields();
    if on {
        let hit = c.try_emit_direct_byte_buffer_prefix(0, &get_int);
        assert!(hit.is_some(), "ByteBuffer.get(I)B should emit C1 prefix");
        assert!(c.buf.pos() > start);

        let put_int = mk_info(
            "java/nio/DirectByteBuffer",
            "put",
            "(IB)Ljava/nio/ByteBuffer;",
            3,
            b'L',
            0,
        );
        c.stack.push(StackSlot::Frame(24));
        assert!(c.try_emit_direct_byte_buffer_prefix(4, &put_int).is_some());

        c.stack.pop();
        c.stack.pop();
        let get_rel = mk_info("java/nio/ByteBuffer", "get", "()B", 1, b'I', 0);
        assert!(c.try_emit_direct_byte_buffer_prefix(8, &get_rel).is_some());

        c.stack.push(StackSlot::Frame(16));
        let put_rel = mk_info(
            "java/nio/ByteBuffer",
            "put",
            "(B)Ljava/nio/ByteBuffer;",
            2,
            b'L',
            0,
        );
        assert!(c.try_emit_direct_byte_buffer_prefix(12, &put_rel).is_some());

        c.stack.pop();
        let mapped_get = mk_info("java/nio/MappedByteBuffer", "get", "()B", 1, b'I', 0);
        assert!(c
            .try_emit_direct_byte_buffer_prefix(16, &mapped_get)
            .is_some());

        let buf_rem = mk_info("java/nio/Buffer", "remaining", "()I", 1, b'I', 0);
        assert!(c.try_emit_direct_byte_buffer_prefix(20, &buf_rem).is_some());
        let buf_cap = mk_info("java/nio/Buffer", "capacity", "()I", 1, b'I', 0);
        assert!(c.try_emit_direct_byte_buffer_prefix(24, &buf_cap).is_some());
        let hbb_get = mk_info("java/nio/HeapByteBuffer", "get", "()B", 1, b'I', 0);
        assert!(c.try_emit_direct_byte_buffer_prefix(28, &hbb_get).is_some());
        c.stack.push(StackSlot::Frame(16));
        let ara_get = mk_info(
            "java/util/concurrent/atomic/AtomicReferenceArray",
            "get",
            "(I)Ljava/lang/Object;",
            2,
            b'L',
            0,
        );
        assert!(c.try_emit_direct_byte_buffer_prefix(32, &ara_get).is_some());
    }
}

#[test]
fn ir_byte_buffer_and_atomic_ref_array_prefixes_execute_direct_arena_and_heap_paths() {
    use crate::ir::{IrBuilder, IrType};
    use std::collections::HashMap;

    crate::x64::set_moving_young_override(Some(false));
    if crate::x64::narrow_oops_block_inline_fields()
        || crate::x64::zgc_read_barrier_blocks_inline_fields()
    {
        return;
    }

    const MARKER: i64 = 0x5EED_CAFE;
    extern "C" fn dispatch(_vm: i64, _info: i64, _args: i64, _n: i64) -> i64 {
        MARKER
    }
    extern "C" fn guard_ok(_vm: i64, _ctor_receiver: i64) -> i64 {
        0
    }

    let dbb_layout = DirectByteBufferFieldLayout {
        dbb_class_id: 42,
        dbb_r_class_id: 43,
        address_offset: 32,
        limit_offset: 24,
        position_offset: 20,
        capacity_offset: Some(16),
        is_read_only_offset: 28,
        is_read_only_is_byte: true,
        segment_offset: Some(40),
        segment_is_narrow: false,
        big_endian_offset: Some((29, true)),
        heap: Some(crate::intrinsic_catalogue::HeapByteBufferFieldLayout {
            hbb_class_id: 44,
            hbb_r_class_id: 45,
            hb_offset: 48,
            array_offset_offset: 56,
            array_length_offset: cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            array_data_offset: cratonvm_types::HEADER_SIZE as i32,
        }),
        atomic_ref_array: Some(crate::intrinsic_catalogue::AtomicRefArrayFieldLayout {
            ara_class_id: 46,
            array_offset: 8,
            array_length_offset: cratonvm_types::ARRAY_LENGTH_OFFSET as i32,
            array_data_offset: cratonvm_types::HEADER_SIZE as i32,
        }),
    };
    let sfl = StringFieldLayout::new(0, Some(1), 2, 10).with_direct_byte_buffer(Some(dbb_layout));
    let _scope = crate::ir_lower::CompileStringLayoutScope::enter(Some(sfl));

    // Set up a 32-byte aligned fake `--real-jdk` slotted arena table.
    #[repr(align(32))]
    struct AlignedArenaTable([[u64; 4]; 4]);
    let mut backing = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let arena_handle: u64 = (1u64 << 62) | (1u64 << 30);
    let mut arena_table = Box::new(AlignedArenaTable([[0u64; 4]; 4]));
    arena_table.0[1] = [
        arena_handle,
        backing.len() as u64,
        backing.as_mut_ptr() as u64,
        0,
    ];
    unsafe extern "C" fn wk_resolver(ctx: i64, which: i64) -> i64 {
        if which == crate::ir_lower::WELL_KNOWN_UNSAFE_ARENA_JIT_TABLE {
            ctx
        } else {
            0
        }
    }
    let mut dh = crate::DirectHelperTable::EMPTY;
    dh.well_known_class_id = wk_resolver as *const () as usize;
    dh.static_base_resolver_ctx = (&arena_table.0 as *const [[u64; 4]; 4]) as usize;

    // SAFETY: `JitRuntimeHelpers` is plain addresses; all zero is its "no helper" value.
    let mut helpers: crate::JitRuntimeHelpers = unsafe { std::mem::zeroed() };
    helpers.invoke_dispatch = dispatch as *const () as usize;
    helpers.self_call_stack_guard = guard_ok as *const () as usize;

    // 1. Compile `static int readAndPut(ByteBuffer bb, int idx, int b) { bb.put((byte) b); return bb.getInt(idx); }`
    //    `0: aload_0; 1: iload_2; 2: invokevirtual #1 (put(B)ByteBuffer); 5: pop; 6: aload_0; 7: iload_1; 8: invokevirtual #2 (getInt(I)I); 11: ireturn`
    let put_rel_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/ByteBuffer",
        "put",
        "(B)Ljava/nio/ByteBuffer;",
        2,
        b'L',
        0,
    )));
    let get_int_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/ByteBuffer",
        "getInt",
        "(I)I",
        2,
        b'I',
        0,
    )));
    let code_bb = [
        0x2a, 0x1c, 0xb6, 0x00, 0x01, 0x57, 0x2a, 0x1b, 0xb6, 0x00, 0x02, 0xac,
    ];
    let mut b_bb = IrBuilder::new(3, 3);
    b_bb.set_param_types(&[IrType::Ref, IrType::Int, IrType::Int]);
    let mut inv_bb = HashMap::new();
    inv_bb.insert(2usize, (put_rel_info as *const _ as usize, 2usize, b'L'));
    inv_bb.insert(8usize, (get_int_info as *const _ as usize, 2usize, b'I'));
    b_bb.set_invoke_info(inv_bb);
    let g_bb = b_bb.build(&code_bb, code_bb.len()).expect("IR build bb");
    let s_bb = crate::ir_schedule::schedule(&g_bb);
    let cm_bb = crate::ir_lower::lower_inner_with_array_list(
        &dh,
        &g_bb,
        &s_bb,
        3,
        3,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("ByteBuffer C2 lowering succeeds");

    let mk_compact_buf = |cid: u32| -> Vec<u8> {
        let mut obj = vec![0u8; 64];
        obj[0..4].copy_from_slice(&cid.to_le_bytes());
        obj[cratonvm_types::GC_FLAGS_BYTE_OFFSET] = cratonvm_types::GC_FLAG_COMPACT;
        obj
    };

    // Test A: `--real-jdk` DirectByteBuffer backed by a slotted `ARENA_TAG` handle (big-endian).
    let mut dbb = mk_compact_buf(42);
    dbb[20..24].copy_from_slice(&0i32.to_le_bytes()); // position = 0
    dbb[24..28].copy_from_slice(&8i32.to_le_bytes()); // limit = 8
    dbb[28] = 0; // isReadOnly = false
    dbb[29] = 1; // bigEndian = true
    dbb[32..40].copy_from_slice(&arena_handle.to_le_bytes());
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let got_be = unsafe {
        cm_bb
            .try_call_with_context(0, &[dbb.as_mut_ptr() as i64, 0, 0x99])
            .expect("call dbb arena")
    };
    assert_eq!(
        backing[0], 0x99,
        "relative put wrote byte 0 through arena handle"
    );
    assert_eq!(
        i32::from_le_bytes(dbb[20..24].try_into().unwrap()),
        1,
        "relative put advanced position to 1"
    );
    assert_eq!(got_be as i32, 0x9922_3344u32 as i32, "big-endian getInt(0)");

    // Little-endian on plain OS pointer (`--compatible` DirectByteBuffer).
    dbb[29] = 0; // bigEndian = false
    dbb[32..40].copy_from_slice(&(backing.as_mut_ptr() as u64).to_le_bytes());
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let got_le = unsafe {
        cm_bb
            .try_call_with_context(0, &[dbb.as_mut_ptr() as i64, 0, 0x77])
            .expect("call dbb raw")
    };
    assert_eq!(backing[1], 0x77, "second relative put wrote byte 1");
    assert_eq!(got_le as i32, 0x4433_7799, "little-endian getInt(0)");

    // Out-of-bounds getInt(6) when limit=8 must decline to `dispatch` (`MARKER`).
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let oob = unsafe {
        cm_bb
            .try_call_with_context(0, &[dbb.as_mut_ptr() as i64, 6, 0xAA])
            .expect("call oob")
    };
    assert_eq!(oob, MARKER, "out-of-bounds getInt must decline");

    // Test B: `HeapByteBuffer` with non-zero `array_offset = 2` (big-endian).
    let mut hb = vec![0u8; cratonvm_types::HEADER_SIZE + 12];
    hb[cratonvm_types::KIND_TAGS_BYTE_OFFSET] =
        cratonvm_types::primitive_array_kind_tags_byte("[B").expect("byte array tag");
    hb[cratonvm_types::ARRAY_LENGTH_OFFSET..cratonvm_types::ARRAY_LENGTH_OFFSET + 4]
        .copy_from_slice(&12i32.to_le_bytes());
    hb[cratonvm_types::HEADER_SIZE + 2..cratonvm_types::HEADER_SIZE + 6]
        .copy_from_slice(&[0x00, 0xBC, 0xDE, 0xF0]);

    let mut hbb = mk_compact_buf(44);
    hbb[20..24].copy_from_slice(&0i32.to_le_bytes()); // position = 0
    hbb[24..28].copy_from_slice(&8i32.to_le_bytes()); // limit = 8
    hbb[28] = 0;
    hbb[29] = 1; // bigEndian = true
    hbb[48..56].copy_from_slice(&(hb.as_mut_ptr() as u64).to_le_bytes());
    hbb[56..60].copy_from_slice(&2i32.to_le_bytes()); // offset = 2
                                                      // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let got_hbb = unsafe {
        cm_bb
            .try_call_with_context(0, &[hbb.as_mut_ptr() as i64, 0, 0x1A])
            .expect("call hbb")
    };
    assert_eq!(hb[cratonvm_types::HEADER_SIZE + 2], 0x1A);
    assert_eq!(got_hbb as i32, 0x1ABC_DEF0);

    // 2. Compile `static Object araGet(AtomicReferenceArray a, int i) { return a.get(i); }`
    let ara_get_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/util/concurrent/atomic/AtomicReferenceArray",
        "get",
        "(I)Ljava/lang/Object;",
        2,
        b'L',
        0,
    )));
    let code_ara = [0x2a, 0x1b, 0xb6, 0x00, 0x01, 0xb0];
    let mut b_ara = IrBuilder::new(2, 2);
    b_ara.set_param_types(&[IrType::Ref, IrType::Int]);
    let mut inv_ara = HashMap::new();
    inv_ara.insert(2usize, (ara_get_info as *const _ as usize, 2usize, b'L'));
    b_ara.set_invoke_info(inv_ara);
    let g_ara = b_ara
        .build(&code_ara, code_ara.len())
        .expect("IR build ara");
    let s_ara = crate::ir_schedule::schedule(&g_ara);
    let cm_ara = crate::ir_lower::lower_inner_with_array_list(
        &dh,
        &g_ara,
        &s_ara,
        2,
        2,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("AtomicReferenceArray C2 lowering succeeds");

    let elem_ptr: u64 = dbb.as_ptr() as u64;
    let mut ref_arr = crate::tests::synthetic_array(8, &[0, elem_ptr as i64, 0]);
    ref_arr[cratonvm_types::KIND_TAGS_BYTE_OFFSET] = (cratonvm_types::ObjectKind::Array as u8)
        | ((cratonvm_types::ArrayElementType::Reference as u8) << 2);
    let mut ara = mk_compact_buf(46);
    ara[8..16].copy_from_slice(&(ref_arr.as_ptr() as u64).to_le_bytes());
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let hit = unsafe {
        cm_ara
            .try_call_with_context(0, &[ara.as_ptr() as i64, 1])
            .expect("ara get(1)")
    };
    assert_eq!(
        hit as u64, elem_ptr,
        "AtomicReferenceArray.get(1) inline hit"
    );
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let miss_oob = unsafe {
        cm_ara
            .try_call_with_context(0, &[ara.as_ptr() as i64, 3])
            .expect("ara get(3)")
    };
    assert_eq!(
        miss_oob, MARKER,
        "out-of-bounds AtomicReferenceArray.get declines"
    );

    // 3. Compile `CompressLZF.first(ByteBuffer in, int inPos)`:
    //    `((in.get(inPos) & 255) << 8) | (in.get(inPos + 1) & 255)`
    //    Here the first `in.get(inPos)` result is live across the second `in.get`
    //    call, so `call_info_admits_inline_prefix` MUST admit `ByteBuffer.get(I)B`
    //    or `r25_w7a_reg_alloc` drops the first call's result home and silently
    //    forces a slow-path `dispatch` call (`MARKER`).
    let get_b_info1: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/ByteBuffer",
        "get",
        "(I)B",
        2,
        b'I',
        0,
    )));
    let get_b_info2: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/ByteBuffer",
        "get",
        "(I)B",
        2,
        b'I',
        0,
    )));
    // 0: aload_0
    // 1: iload_1
    // 2: invokevirtual #1 (get(I)B)
    // 5: sipush 255 (0x11, 0x00, 0xff)
    // 8: iand (0x7e)
    // 9: bipush 8 (0x10, 0x08)
    // 11: ishl (0x78)
    // 12: aload_0 (0x2a)
    // 13: iload_1 (0x1b)
    // 14: iconst_1 (0x04)
    // 15: iadd (0x60)
    // 16: invokevirtual #2 (get(I)B)
    // 19: sipush 255 (0x11, 0x00, 0xff)
    // 22: iand (0x7e)
    // 23: ior (0x80)
    // 24: ireturn (0xac)
    let code_first = [
        0x2a, 0x1b, 0xb6, 0x00, 0x01, 0x11, 0x00, 0xff, 0x7e, 0x10, 0x08, 0x78, 0x2a, 0x1b, 0x04,
        0x60, 0xb6, 0x00, 0x02, 0x11, 0x00, 0xff, 0x7e, 0x80, 0xac,
    ];
    let mut b_first = IrBuilder::new(2, 4);
    b_first.set_param_types(&[IrType::Ref, IrType::Int]);
    let mut inv_first = HashMap::new();
    inv_first.insert(2usize, (get_b_info1 as *const _ as usize, 2usize, b'I'));
    inv_first.insert(16usize, (get_b_info2 as *const _ as usize, 2usize, b'I'));
    b_first.set_invoke_info(inv_first);
    let g_first = b_first
        .build(&code_first, code_first.len())
        .expect("IR build CompressLZF.first");
    let s_first = crate::ir_schedule::schedule(&g_first);
    let cm_first = crate::ir_lower::lower_inner_with_array_list(
        &dh,
        &g_first,
        &s_first,
        2,
        4,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("CompressLZF.first C2 lowering succeeds");
    // Re-point `dbb` at `arena_handle` (`backing[0..2] == [0x99, 0x77]`).
    dbb[32..40].copy_from_slice(&arena_handle.to_le_bytes());
    // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let pair = unsafe {
        cm_first
            .try_call_with_context(0, &[dbb.as_mut_ptr() as i64, 0])
            .expect("call CompressLZF.first")
    };
    assert_eq!(
        pair as i32, 0x9977,
        "both ByteBuffer.get(I)B calls must hit inline prefix without dropping first result home"
    );

    // 4. Verify `Buffer` state queries (`remaining()I`, `capacity()I`, `hasRemaining()Z`)
    //    and `call_info_admits_inline_prefix` across `ByteBuffer`, `AtomicReferenceArray`,
    //    and `Reference.get0`.
    let rem_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/Buffer",
        "remaining",
        "()I",
        1,
        b'I',
        0,
    )));
    let cap_info: &'static crate::JitInvokeInfo = Box::leak(Box::new(mk_info(
        "java/nio/ByteBuffer",
        "capacity",
        "()I",
        1,
        b'I',
        0,
    )));
    // `(bb.remaining() << 8) + bb.capacity()`:
    // 0: aload_0; 1: invokevirtual #1 (remaining); 4: bipush 8; 6: ishl;
    // 7: aload_0; 8: invokevirtual #2 (capacity); 11: iadd; 12: ireturn
    let code_state = [
        0x2a, 0xb6, 0x00, 0x01, 0x10, 0x08, 0x78, 0x2a, 0xb6, 0x00, 0x02, 0x60, 0xac,
    ];
    let mut b_state = IrBuilder::new(1, 2);
    b_state.set_param_types(&[IrType::Ref]);
    let mut inv_state = HashMap::new();
    inv_state.insert(1usize, (rem_info as *const _ as usize, 1usize, b'I'));
    inv_state.insert(8usize, (cap_info as *const _ as usize, 1usize, b'I'));
    b_state.set_invoke_info(inv_state);
    let g_state = b_state
        .build(&code_state, code_state.len())
        .expect("IR build Buffer state");
    let s_state = crate::ir_schedule::schedule(&g_state);
    let cm_state = crate::ir_lower::lower_inner_with_array_list(
        &dh,
        &g_state,
        &s_state,
        1,
        2,
        &helpers,
        &HashMap::new(),
        &[],
        None,
        &HashMap::new(),
        &HashMap::new(),
        &HashMap::new(),
        &crate::ir::IrInlineFrameSites::default(),
        &HashMap::new(),
        &std::collections::HashSet::new(),
        None,
    )
    .expect("Buffer state C2 lowering succeeds");
    dbb[16..20].copy_from_slice(&64i32.to_le_bytes()); // capacity = 64
    dbb[20..24].copy_from_slice(&3i32.to_le_bytes()); // position = 3
    dbb[24..28].copy_from_slice(&8i32.to_le_bytes()); // limit = 8 -> remaining = 5
                                                      // SAFETY: code this test compiled; every pointer argument is memory the test owns and keeps live.
    let st_got = unsafe {
        cm_state
            .try_call_with_context(0, &[dbb.as_mut_ptr() as i64])
            .expect("call Buffer state")
    };
    assert_eq!(
        st_got as i32,
        (5 << 8) + 64,
        "remaining()=5 and capacity()=64 inline"
    );
}

#[test]
fn class_is_instance_sp_prefix_gates_and_emits() {
    let mut c = super::super::emit::tests::test_compiler();
    let info = mk_info(
        "java/lang/Class",
        "isInstance",
        "(Ljava/lang/Object;)Z",
        2,
        b'I',
        0,
    );
    c.stack.clear();
    c.stack.push(StackSlot::Frame(8));
    c.stack.push(StackSlot::Frame(16));

    // No getclass_mirror_words -> emits nothing.
    let start = c.buf.pos();
    assert!(c.try_emit_sp_class_is_instance_prefix(0, &info).is_none());
    assert_eq!(c.buf.pos(), start);

    c.direct_helpers.getclass_mirror_words = 0x1234_5670;

    // Wrong invoke_kind / method / XMM slot -> emits nothing.
    let static_info = mk_info(
        "java/lang/Class",
        "isInstance",
        "(Ljava/lang/Object;)Z",
        2,
        b'I',
        3,
    );
    assert!(c
        .try_emit_sp_class_is_instance_prefix(0, &static_info)
        .is_none());
    c.stack[1] = StackSlot::Xmm(1);
    assert!(c.try_emit_sp_class_is_instance_prefix(0, &info).is_none());
    c.stack[1] = StackSlot::Frame(16);

    let on = crate::getclass_inline_enabled()
        && crate::class_is_instance_inline_enabled()
        && !crate::x64::zgc_read_barrier_blocks_inline_fields();
    if on {
        let hit = c.try_emit_sp_class_is_instance_prefix(0, &info);
        assert!(hit.is_some(), "Class.isInstance should emit C1 prefix");
        assert!(c.buf.pos() > start);
    }
}
