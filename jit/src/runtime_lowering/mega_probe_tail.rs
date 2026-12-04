// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// `MOV EAX, EAX`: the class id back in a zero-extended RAX after a probe
/// that may have left a selector in its high half.
pub(super) const MOV_EAX_EAX: [u8; 2] = [0x89, 0xC0];

/// The site's two hashed ways (the stub's per-site table) read in RAX, R10
/// and R11 only (JIT round 18 wave 11, lane mega5, THROWS18-5). Entered with
/// EAX = the class id and R10 = the [`JitPICSlot`]; a hit jumps to a returned
/// rel32 with the way's tagged word in R11; a miss falls through with EAX and
/// R10 as it found them (R11 clobbered).
pub(super) fn emit_register_hashed_ways(buf: &mut ExecutableBuffer, hits: &mut Vec<usize>) {
    const _: () = assert!(JitPICSlot::MEGA_CLASS_IDS_OFFSET <= i32::MAX as usize);
    const _: () = assert!(JitPICSlot::MEGA_ENTRY_PTRS_OFFSET <= i32::MAX as usize);
    let mut to_miss: Vec<usize> = Vec::with_capacity(2);
    // IMUL R11D, EAX, imm32 (69 /r: reg = R11D via REX.R, rm = EAX).
    buf.emit(&[0x44, 0x69, 0xD8]);
    buf.emit(&JitPICSlot::MEGA_HASH_MULTIPLIER.to_le_bytes());
    buf.emit(&[0x41, 0xC1, 0xEB, JitPICSlot::MEGA_SET_SHIFT]); // SHR R11D, shift
    buf.emit(&[0x41, 0xD1, 0xE3]); // SHL R11D, 1
    let mut to_way1: Option<usize> = None;
    for way in 0..2 {
        if way == 1 {
            if let Some(p) = to_way1.take() {
                patch_rel32_to_here(buf, p);
            }
            buf.emit(&[0x41, 0xFF, 0xC3]); // INC R11D
        }
        // CMP EAX, [R10 + R11*4 + disp32] (REX.XB, 3B /r, SIB 10.011.010).
        buf.emit(&[0x43, 0x3B, 0x84, 0x9A]);
        buf.emit(&(JitPICSlot::MEGA_CLASS_IDS_OFFSET as i32).to_le_bytes());
        let next = emit_jcc(buf, 0x85); // JNE
        // MOV R11, [R10 + R11*8 + disp32] (REX.WRXB, 8B /r, SIB 11.011.010).
        buf.emit(&[0x4F, 0x8B, 0x9C, 0xDA]);
        buf.emit(&(JitPICSlot::MEGA_ENTRY_PTRS_OFFSET as i32).to_le_bytes());
        buf.emit(&[0x4D, 0x85, 0xDB]); // TEST R11, R11
        hits.push(emit_jcc(buf, 0x85)); // JNZ hit
        if way == 0 {
            // A matching id with a zero word: the stub's hashed miss too.
            to_miss.push(emit_jmp(buf));
            to_way1 = Some(next);
        } else {
            to_miss.push(next);
        }
    }
    for p in to_miss {
        patch_rel32_to_here(buf, p);
    }
}

/// The shared megamorphic table ([`emit_mega_dispatch_table_probe`]) read in
/// RAX, R10 and R11 only (JIT round 18 wave 11, lane mega5, THROWS18-5).
pub(super) fn emit_register_table_probe(
    buf: &mut ExecutableBuffer,
    hits: &mut Vec<usize>,
    misses: &mut Vec<usize>,
) {
    use crate::{MEGA_DISPATCH_SET_BITS, MEGA_DISPATCH_WAYS};
    const _: () = assert!(MEGA_DISPATCH_WAYS == 4);
    const _: () = assert!(MEGA_DISPATCH_SET_BITS >= 1 && MEGA_DISPATCH_SET_BITS <= 24);
    const _: () = assert!(JitPICSlot::MEGA_DISPATCH_SELECTOR_OFFSET <= i32::MAX as usize);
    const _: () = assert!(JitPICSlot::MEGA_DISPATCH_TABLE_OFFSET <= i32::MAX as usize);
    /// `log2(MEGA_DISPATCH_WAYS * 16)`, as in the stub's probe.
    const SET_BYTES_SHIFT: u8 = 6;

    // MOV R11D, [R10 + selector] (REX.RB, 8B /r, mod 10).
    buf.emit(&[0x45, 0x8B, 0x9A]);
    buf.emit(&(JitPICSlot::MEGA_DISPATCH_SELECTOR_OFFSET as i32).to_le_bytes());
    buf.emit(&[0x45, 0x85, 0xDB]); // TEST R11D, R11D
    misses.push(emit_jcc(buf, 0x84)); // JZ miss: an unbound site
    buf.emit(&[0x49, 0xC1, 0xE3, 0x20]); // SHL R11, 32
    buf.emit(&[0x4C, 0x09, 0xD8]); // OR RAX, R11: RAX = (selector << 32) | class id
    buf.emit(&[0x49, 0x89, 0xC3]); // MOV R11, RAX
    buf.emit(&[0x49, 0xC1, 0xCB, 0x20]); // ROR R11, 32: low half = the selector
    buf.emit(&[0x41, 0xC1, 0xC3, 16]); // ROL R11D, 16 (zero-extends)
    buf.emit(&[0x41, 0x31, 0xC3]); // XOR R11D, EAX
    buf.emit(&[0x45, 0x69, 0xDB]); // IMUL R11D, R11D, imm32
    buf.emit(&JitPICSlot::MEGA_HASH_MULTIPLIER.to_le_bytes());
    // Cast: `MEGA_DISPATCH_SET_BITS` is asserted in 1..=24 above.
    buf.emit(&[0x41, 0xC1, 0xEB, (32 - MEGA_DISPATCH_SET_BITS) as u8]); // SHR R11D
    buf.emit(&[0x41, 0xC1, 0xE3, SET_BYTES_SHIFT]); // SHL R11D
    // MOV R10, [R10 + table]; never zero once a selector is visible.
    buf.emit(&[0x4D, 0x8B, 0x92]);
    buf.emit(&(JitPICSlot::MEGA_DISPATCH_TABLE_OFFSET as i32).to_le_bytes());
    buf.emit(&[0x4D, 0x85, 0xD2]); // TEST R10, R10
    misses.push(emit_jcc(buf, 0x84)); // JZ miss
    buf.emit(&[0x4D, 0x01, 0xDA]); // ADD R10, R11: the set's first way

    for way in 0..MEGA_DISPATCH_WAYS {
        // Cast: `way < 4`, so both displacements fit a signed byte.
        let key_disp = (way * 16) as u8;
        buf.emit(&[0x49, 0x3B, 0x42, key_disp]); // CMP RAX, [R10 + key]
        buf.emit(&[0x75, 0x00]); // JNE next (rel8, patched below)
        let next = buf.pos();
        buf.emit(&[0x4D, 0x8B, 0x5A, key_disp + 8]); // MOV R11, [R10 + word]
        buf.emit(&[0x4D, 0x85, 0xDB]); // TEST R11, R11
        hits.push(emit_jcc(buf, 0x85)); // JNZ hit (rel32, forward)
        // Cast: the skipped run is 13 bytes. Saturating, because an
        // overflowed buffer stops advancing (it is discarded anyway).
        let skip = buf.pos().saturating_sub(next) as u8;
        let _ = buf.try_patch_byte(next.saturating_sub(1), skip);
    }
    // Fall-through: a miss.
}

/// The hashed stub's whole probe, in RAX, R10 and R11 only, for the
/// megamorphic gate of an optimizing-tier inline-cache site (JIT round 18
/// wave 11, lane mega5, THROWS18-5, [`mega_stage_once_enabled`]).
///
/// Entered with the [`emit_mega_vtable_column_probe`] contract: RAX = the
/// receiver's class id ZERO-EXTENDED, the receiver non-null and a plain object
/// (screened, or at a site no array reaches), R10 = the site's
/// [`JitPICSlot`] (baked again as `pic` where a step clobbered it). Never
/// touches an argument register, so the layout the cascade pre-marshalled
/// survives to the call.
///
/// * Hit: falls through with R11 = the TAGGED entry word (non-zero), the
///   column probe's hit state; the caller strips the tag and calls as its
///   inline ways do.
/// * Miss: the ONE returned rel32 exit, with EAX = the class id (RAX
///   zero-extended), R10 and R11 clobbered: the hashed stub's gate-entry
///   contract, as the column probe's misses.
///
/// Order: the class cell (the column probe), the site's hashed ways, the
/// shared table -- the cell-first stub's order; `cell_first = false` probes
/// the hashed ways first, as `CRATONVM_JIT_MEGA_STUB_HASHED_FIRST` has the
/// stub do. Each step reads exactly the words the stub's step reads, with the
/// same key, so a hit here is a hit there and runs the body the stub would
/// have called, retargeted receivers included (their word is published under
/// the receiver's own key, `CRATONVM_JIT_MEGA_CACHE_RETARGETED`). What
/// differs is only what follows a hit: the site's own call tail (its
/// pre-marshalled registers, its context shift, its hit exit with the
/// callee-deopt service staging on its cold side) in place of the stub's
/// staging and re-marshal.
pub(crate) fn emit_mega_register_probe(
    buf: &mut ExecutableBuffer,
    pic: usize,
    cell_first: bool,
) -> Vec<usize> {
    let mut imm_ats: Vec<usize> = Vec::new();
    emit_mega_register_probe_located(buf, pic, cell_first, &mut imm_ats)
}

/// [`emit_mega_register_probe`], byte for byte, that also reports where it
/// bakes `pic` again: the offset of each `MOV R10, imm64`'s 8-byte immediate
/// (the fixed 10-byte form, immediate at `+2`) is pushed onto `imm_ats`. JIT
/// round 19 (lane mega19, MEGA5-18-1): the single-pass cascade files them in
/// its `ic_patches` (kind 1), so a loop copy made by the single-pass unroller
/// probes the copy's own slot, as its stub and its cascade do.
pub(crate) fn emit_mega_register_probe_located(
    buf: &mut ExecutableBuffer,
    pic: usize,
    cell_first: bool,
    imm_ats: &mut Vec<usize>,
) -> Vec<usize> {
    let mut hits: Vec<usize> = Vec::with_capacity(8);
    let mut misses: Vec<usize> = Vec::with_capacity(2);
    // The column probe leaves R10 and RAX's high half clobbered on its every
    // miss; the next step needs both back.
    let cell = |buf: &mut ExecutableBuffer, hits: &mut Vec<usize>, imm_ats: &mut Vec<usize>| {
        let cell_misses = emit_mega_vtable_column_probe(buf);
        hits.push(emit_jmp(buf)); // its hit falls through: JMP hit
        for p in cell_misses {
            patch_rel32_to_here(buf, p);
        }
        buf.emit(&MOV_EAX_EAX);
        // `emit_mov_imm64` is always the 10-byte `REX.W B8+r imm64` form.
        imm_ats.push(buf.pos() + 2);
        emit_mov_imm64(buf, R10, pic as u64);
    };
    if cell_first {
        cell(buf, &mut hits, imm_ats);
        emit_register_hashed_ways(buf, &mut hits);    } else {
        emit_register_hashed_ways(buf, &mut hits);
        cell(buf, &mut hits, imm_ats);    }
    emit_register_table_probe(buf, &mut hits, &mut misses);
    // The miss pad: the class id back in a zero-extended RAX.
    for p in misses {
        patch_rel32_to_here(buf, p);
    }
    buf.emit(&MOV_EAX_EAX);
    let exit = emit_jmp(buf);
    for p in hits {
        patch_rel32_to_here(buf, p);
    }
    vec![exit]
}
