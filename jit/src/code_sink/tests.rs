// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use cratonvm_jit_api::reloc::{HelperId, ImageObjectOffset};

#[test]
fn abs64_bakes_the_live_helper_address_and_rel32_reaches_it() {
    let mut buf = ExecutableBuffer::new(4096).expect("exec buffer");
    let mut helpers = JitRuntimeHelpers::default();
    let id = HelperId::all().next().expect("a callable helper");
    let target_addr = buf.as_ptr() as usize + 2048;
    let words = &mut helpers as *mut JitRuntimeHelpers as *mut usize;
    // SAFETY: `#[repr(C)]` table of `usize`; descriptor offset in bounds.
    unsafe { *words.add(id.desc().offset / cratonvm_jit_api::HELPER_FIELD_STRIDE) = target_addr };
    let t = RelocTarget::RuntimeHelper(id);
    let mut sink = InMemoryJitSink {
        buf: &mut buf,
        helpers: &helpers,
    };
    sink.put_bytes(&[0xE8]);
    sink.put_pcrel32(t).unwrap();
    sink.put_abs64(t).unwrap();
    let img = RelocTarget::ImageHeapObject(ImageObjectOffset(0));
    assert_eq!(sink.put_abs64(img), Err(RelocError::Unsupported(img)));
    assert_eq!(sink.position(), 13);
    // SAFETY: 13 bytes were emitted into the buffer.
    let code = unsafe { std::slice::from_raw_parts(buf.as_ptr(), 13) };
    let disp = i32::from_le_bytes(code[1..5].try_into().unwrap());
    assert_eq!(buf.as_ptr() as usize + 5 + disp as usize, target_addr);
    assert_eq!(
        u64::from_le_bytes(code[5..13].try_into().unwrap()),
        target_addr as u64
    );
}
