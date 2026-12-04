use super::*;
use crate::runtime_lowering::{
    emit_inline_tlab_new_ir_cold_half, emit_inline_tlab_new_ir_split, emit_store_frame,
    InlineTlabPlan, ENTRY_ABI_REGS,
};

const THREAD_OFF: i32 = 8;
const CONTEXT_OFF: i32 = 16;

#[repr(C)]
#[derive(Default)]
struct Seen {
    helper_calls: u64,
    helper_answers_zero: u64,
    stub_calls: u64,
    last_size: u64,
}

extern "C" fn fake_announce(ctx: u64, obj: u64, size: u64) -> u64 {
    // SAFETY: `ctx` is the `Seen` this test passed in, live for the callback.
    let seen = unsafe { &mut *(ctx as *mut Seen) };
    seen.helper_calls += 1;
    seen.last_size = size;
    if seen.helper_answers_zero != 0 {
        0
    } else {
        obj
    }
}

extern "C" fn fake_stub(ctx: u64, _cid: u64, _nf: u64) -> u64 {
    // SAFETY: `ctx` is the `Seen` this test passed in, live for the callback.
    let seen = unsafe { &mut *(ctx as *mut Seen) };
    seen.stub_calls += 1;
    0xDEAD_BEEF
}

#[repr(C, align(512))]
struct Chunk([u64; 512]);

fn build_new_split() -> Option<ExecutableBuffer> {
    let mut buf = ExecutableBuffer::new(4096)?;
    buf.emit(&[0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x40]);
    emit_store_frame(&mut buf, THREAD_OFF, ENTRY_ABI_REGS[0]);
    emit_store_frame(&mut buf, CONTEXT_OFF, ENTRY_ABI_REGS[1]);
    let plan = InlineTlabPlan {
        thread_slot_off: THREAD_OFF,
        thread_tls_disp: 0,
        cursor_off: 0,
        end_off: 8,
        post_init: fake_announce as usize,
        context_off: CONTEXT_OFF,
        class_id: 915_172,
        num_fields: 2,
        announce: fake_announce as usize,
        skip_post_init: false,
        register_first: 0,
        post_init_helper_first: false,
    };
    let split = emit_inline_tlab_new_ir_split(&mut buf, &plan, fake_stub as usize)?;
    let resume = buf.pos();
    buf.emit(&[0xC9, 0xC3]);
    emit_inline_tlab_new_ir_cold_half(&mut buf, &plan, fake_stub as usize, 0, split, |_| {});
    buf.emit(&[0x48, 0x85, 0xC0]);
    let ok = emit_jcc_rel32(&mut buf, 0x85);
    let rel = i32::try_from(resume).ok()? - (i32::try_from(ok).ok()? + 4);
    let _ = buf.try_patch_i32(ok, rel);
    buf.emit(&[0xC9, 0xC3]);
    if buf.overflowed() {
        return None;
    }
    buf.finalize();
    Some(buf)
}

#[test]
fn lean_split_announce_matches_inline_and_helper_boundary_routes() {
    let buf = build_new_split().expect("emits");
    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let f =
        unsafe { std::mem::transmute::<*const u8, extern "C" fn(u64, u64) -> u64>(buf.as_ptr()) };
    let chunk = Box::new(Chunk([0; 512]));
    let base = chunk.0.as_ptr() as u64;
    for (name, cursor_off, end_off, blocked, epoch, expected_helper, expected_bit) in [
        ("inline_interior", 576u64, 4096u64, 0u64, 7u64, 0u64, true),
        ("first_partial_granule", 64u64, 4096u64, 0u64, 7u64, 1u64, false),
        ("last_partial_granule", 3584u64, 4000u64, 0u64, 7u64, 1u64, false),
        ("short_blocked", 576u64, 4096u64, 1u64, 7u64, 1u64, false),
        ("epoch_mismatch", 576u64, 4096u64, 0u64, 6u64, 1u64, false),
    ] {
        let mut bitmap = [0u64; 8];
        let tab = [
            bitmap.as_mut_ptr() as u64,
            base,
            4096,
            blocked,
            7,
            0,
            blocked,
            (bitmap.as_mut_ptr() as u64).wrapping_sub((base >> 9) * 8),
        ];
        let mut thread = [
            base + cursor_off,
            base + end_off,
            base + 64,
            epoch,
            tab.as_ptr() as u64,
            8u64 << 32,
        ];
        let mut seen = Seen::default();
        let r = f(
            thread.as_mut_ptr() as u64,
            std::ptr::addr_of_mut!(seen) as u64,
        );
        assert_eq!(r, base + cursor_off, "{name}: returned object");
        assert_eq!(thread[0], base + cursor_off + 48, "{name}: cursor committed");
        assert_eq!(seen.helper_calls, expected_helper, "{name}: helper calls");
        assert_eq!(seen.stub_calls, 0, "{name}: stub calls");
        let word = (cursor_off >> 9) as usize;
        let bit = ((cursor_off >> 3) & 63) as u32;
        let bit_set = (bitmap[word] >> bit) & 1 == 1;
        assert_eq!(bit_set, expected_bit, "{name}: start bit");
    }
}
