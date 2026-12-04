// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Lean ZGC inline TLAB start-bit announce lowering for split `new` / `newarray`
//! fast paths.
//!
//! When `JitZgcAnnounceTable::short_blocked == 0` (table published, not
//! marking/blocked, 512-byte aligned arena base), `(obj >> 9)` granule
//! boundaries match the bitmap words directly via `granule_bias = words -
//! (base >> 9) * 8`, and `BTS QWORD [granule_bias], obj >> 3` sets the start
//! bit without loading `table.words`, checking `words != 0`, or loading
//! `table.base`.

use crate::ExecutableBuffer;
use crate::x64::{
    ZgcAnnounceCommit, emit_zgc_inline_announce_raw_committing_end_in_rax_fall_through,
    zgc_lean_start_bit_enabled,
};

const ZGC_TLAB_START_OFFSET: i32 = 16;
const ZGC_TLAB_OWNED_EPOCH_OFFSET: i32 = 24;
const ZGC_TLAB_ANNOUNCE_OFFSET: i32 = 32;
const ZGC_ANNOUNCE_EPOCH: u8 = 32;
const ZGC_ANNOUNCE_SHORT_BLOCKED: u8 = 48;
const ZGC_ANNOUNCE_GRANULE_BIAS: u8 = 56;

fn emit_jcc_rel32(buf: &mut ExecutableBuffer, cc: u8) -> usize {
    buf.emit(&[0x0F, cc]);
    let p = buf.pos();
    buf.emit(&[0; 4]);
    p
}

/// Emit the split-form fall-through ZGC inline start-bit store + commit.
///
/// Entry: `R10 = JvmThread*`, `R11 = align8(cursor)` (object base), `RAX =
/// object end` (when `commit != AlreadyCommitted`). Preserves `R10` and `R11` on
/// every `to_helper` exit with `cursor` still uncommitted; falls through on the
/// inline arm with `cursor` committed and `RAX = R11`.
pub(super) fn emit_zgc_inline_announce_split(
    buf: &mut ExecutableBuffer,
    cursor_off: i32,
    end_off: i32,
    commit: ZgcAnnounceCommit,
) -> Vec<usize> {
    if commit == ZgcAnnounceCommit::AlreadyCommitted || !zgc_lean_start_bit_enabled() {
        return emit_zgc_inline_announce_raw_committing_end_in_rax_fall_through(
            buf, cursor_off, end_off, commit,
        );
    }
    let tlab = cursor_off;
    let mut to_helper = Vec::with_capacity(5);
    // MOV R9, [R10 + tlab + announce] ; TEST R9, R9 ; JE helper
    buf.emit(&[0x4D, 0x8B, 0x8A]);
    buf.emit(&(tlab + ZGC_TLAB_ANNOUNCE_OFFSET).to_le_bytes());
    buf.emit(&[0x4D, 0x85, 0xC9]);
    to_helper.push(emit_jcc_rel32(buf, 0x84));

    // MOV RDX, [R9 + epoch] ; CMP RDX, [R10 + tlab + owned_epoch] ; JNE helper
    buf.emit(&[0x49, 0x8B, 0x51, ZGC_ANNOUNCE_EPOCH]);
    buf.emit(&[0x49, 0x3B, 0x92]);
    buf.emit(&(tlab + ZGC_TLAB_OWNED_EPOCH_OFFSET).to_le_bytes());
    to_helper.push(emit_jcc_rel32(buf, 0x85));

    // CMP QWORD [R9 + short_blocked], 0 ; JNE helper
    buf.emit(&[0x49, 0x83, 0x79, ZGC_ANNOUNCE_SHORT_BLOCKED, 0x00]);
    to_helper.push(emit_jcc_rel32(buf, 0x85));

    // Granule fits wholly inside [start, end) (only whole 512-byte words are owned).
    // MOV RCX, R11 ; AND RCX, -512 ; CMP RCX, [R10 + tlab + start] ; JB helper
    buf.emit(&[0x4C, 0x89, 0xD9]);
    buf.emit(&[0x48, 0x81, 0xE1]);
    buf.emit(&(-512i32).to_le_bytes());
    buf.emit(&[0x49, 0x3B, 0x8A]);
    buf.emit(&(tlab + ZGC_TLAB_START_OFFSET).to_le_bytes());
    to_helper.push(emit_jcc_rel32(buf, 0x82));

    // OR RCX, 511 ; CMP RCX, [R10 + end_off] ; JAE helper
    buf.emit(&[0x48, 0x81, 0xC9]);
    buf.emit(&511i32.to_le_bytes());
    buf.emit(&[0x49, 0x3B, 0x8A]);
    buf.emit(&end_off.to_le_bytes());
    to_helper.push(emit_jcc_rel32(buf, 0x83));

    // MOV RDX, [R9 + granule_bias] ; MOV RCX, R11 ; SHR RCX, 3 ; BTS QWORD [RDX], RCX
    buf.emit(&[0x49, 0x8B, 0x51, ZGC_ANNOUNCE_GRANULE_BIAS]);
    buf.emit(&[0x4C, 0x89, 0xD9]);
    buf.emit(&[0x48, 0xC1, 0xE9, 0x03]);
    buf.emit(&[0x48, 0x0F, 0xAB, 0x0A]);

    // Commit RAX (= object end) and fall through with RAX = R11.
    buf.emit(&[0x49, 0x89, 0x82]);
    buf.emit(&cursor_off.to_le_bytes());
    buf.emit(&[0x4C, 0x89, 0xD8]);
    to_helper
}

#[cfg(all(test, target_arch = "x86_64"))]
mod zgc_alloc_opt_tests;
