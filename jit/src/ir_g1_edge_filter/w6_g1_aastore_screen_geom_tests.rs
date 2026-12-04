// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{
    g1_aastore_post_screen_with_geom, g1_aastore_screen_with_geom, g1_aastore_screen_with_young,
    g1_aastore_screen_with_young_opt, g1_aastore_screen_with_young_opts,
    g1_edge_filter_hit_bytes_from_offsets, g1_edge_filter_hit_bytes_from_offsets_in_regions,
    g1_edge_filter_hit_bytes_post_with_young, g1_edge_filter_hit_bytes_rip, G1EdgeFilterGeom,
    G1OwnedYoung, W_COUNT,
};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

#[cfg(windows)]
const ARG0: u8 = 1; // RCX
#[cfg(windows)]
const ARG1: u8 = 2; // RDX
#[cfg(not(windows))]
const ARG0: u8 = 7; // RDI
#[cfg(not(windows))]
const ARG1: u8 = 6; // RSI

/// Region-aligned (1 KiB regions) backing store with room for a skewed base.
#[repr(C, align(1024))]
struct Arena([u8; 8192]);

/// A fake G1 region array: 4 regions, 16-byte stride, type byte at +8.
#[repr(C, align(16))]
struct Regions([u8; 64]);

const STRIDE: usize = 16;
const TYPE_OFFSET: usize = 8;
const TYPE_EDEN: u8 = 0;
const TYPE_OLD: u8 = 2;

fn mov(dst: u8, src: u8) -> [u8; 3] {
    [
        0x48 | (u8::from(src >= 8) << 2) | u8::from(dst >= 8),
        0x89,
        0xC0 | ((src & 7) << 3) | (dst & 7),
    ]
}

#[repr(C)]
struct FilterTables {
    cards: [AtomicU8; 8],
    starts: [AtomicU8; 8],
    entries: [AtomicU64; 4],
}

/// The collector side of one test: arena, card / start / entry tables, the
/// filter words, the SATB gate.
struct Fixture {
    _arena: Box<Arena>,
    tables: Box<FilterTables>,
    _words: Box<[AtomicU64; W_COUNT]>,
    gate: Box<AtomicU8>,
    base: usize,
    g: G1EdgeFilterGeom,
}

fn fixture(skew: usize) -> Fixture {
    let arena = Box::new(Arena([0; 8192]));
    let tables = Box::new(FilterTables {
        cards: std::array::from_fn(|_| AtomicU8::new(0)),
        starts: std::array::from_fn(|_| AtomicU8::new(0xFF)),
        entries: std::array::from_fn(|_| AtomicU64::new(0)),
    });
    let mut words: Box<[AtomicU64; W_COUNT]> = Box::new(std::array::from_fn(|_| AtomicU64::new(0)));
    let base = arena.0.as_ptr() as usize + skew;
    let w = [
        0usize,
        base,
        4 << 10,
        10,
        tables.cards.as_ptr() as usize,
        tables.starts.as_ptr() as usize,
        tables.entries.as_ptr() as usize,
        4,
        cratonvm_types::CARD_SHIFT as usize,
        3,
        1,
    ];
    for (cell, v) in words.iter_mut().zip(w) {
        *cell = AtomicU64::new(v as u64);
    }
    let g = G1EdgeFilterGeom::from_words(words.as_ptr() as usize, &w).expect("geom");
    Fixture {
        _arena: arena,
        tables,
        _words: words,
        gate: Box::new(AtomicU8::new(0)),
        base,
        g,
    }
}

fn young_of(regions: &Regions) -> G1OwnedYoung {
    G1OwnedYoung {
        regions: regions.0.as_ptr() as usize,
        count: 4,
        stride: STRIDE as i32,
        type_offset: TYPE_OFFSET as i32,
        young_max: 1,
    }
}

/// `extern "C" fn(holder, value) -> i64`: 0 = plain, 1 = cross + edge-filter
/// hit, 2 = cross + edge-filter miss, -1 = decline. Also returns the screen
/// and edge-filter bytes for shape checks.
fn build(fx: &Fixture, young: Option<G1OwnedYoung>) -> (crate::ExecutableBuffer, Vec<u8>, Vec<u8>) {
    build_opts(fx, young, false, false)
}

fn build_opts(
    fx: &Fixture,
    young: Option<G1OwnedYoung>,
    value_known_non_null: bool,
    value_known_null: bool,
) -> (crate::ExecutableBuffer, Vec<u8>, Vec<u8>) {
    let plan = crate::x64::G1AastorePlan {
        pre: (&*fx.gate as *const AtomicU8) as usize,
        table: 0,
        post: 1,
    };
    let mut buf = crate::ExecutableBuffer::new(2048).expect("executable buffer");
    buf.emit(&mov(0, ARG0));
    buf.emit(&mov(2, ARG1));
    let screen_at = buf.pos();
    let s = g1_aastore_screen_with_young_opts(
        plan,
        &fx.g,
        buf.as_ptr() as usize + screen_at,
        young,
        value_known_non_null,
        value_known_null,
    );
    buf.emit(&s.bytes);
    buf.emit(&[0x31, 0xC0, 0xC3]); // XOR EAX, EAX ; RET (plain = 0)
    let cross_at = buf.pos();
    // Simulate gp_load_index_rcx clobbering RCX while leaving RAX, RDX, R10 intact.
    buf.emit(&[0xB9, 0x2A, 0x00, 0x00, 0x00]); // MOV ECX, 42
    let ef_at = buf.pos();
    let here = buf.as_ptr() as usize + ef_at;
    let (ef, misses) = if s.holder_proven_in_regions {
        g1_edge_filter_hit_bytes_from_offsets_in_regions(&fx.g, here)
    } else if s.holder_in_r10 {
        g1_edge_filter_hit_bytes_from_offsets(&fx.g, here)
    } else {
        g1_edge_filter_hit_bytes_rip(&fx.g, here)
    };
    buf.emit(&ef);
    buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 1 ; RET (hit = 1)
    let miss_at = buf.pos();
    buf.emit(&[0xB8, 0x02, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 2 ; RET (miss = 2)
    let decline_at = buf.pos();
    buf.emit(&[0x48, 0xC7, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF, 0xC3]); // MOV RAX, -1 ; RET
    let patch = |buf: &mut crate::ExecutableBuffer, field: usize, to: usize| {
        let rel = i32::try_from(to).expect("small") - i32::try_from(field + 4).expect("small");
        assert!(buf.try_patch_i32(field, rel).is_ok());
    };
    for d in &s.decline {
        patch(&mut buf, screen_at + d, decline_at);
    }
    for c in &s.cross {
        patch(&mut buf, screen_at + c, cross_at);
    }
    for m in misses {
        patch(&mut buf, ef_at + m, miss_at);
    }
    assert!(!buf.overflowed());
    buf.finalize();
    (buf, s.bytes, ef)
}

fn call(buf: &crate::ExecutableBuffer, holder: usize, value: usize) -> i64 {
    // SAFETY: self-contained extern "C" fn touching only caller-saved regs and live test tables.
    let f =
        unsafe { std::mem::transmute::<*const u8, extern "C" fn(u64, u64) -> i64>(buf.as_ptr()) };
    f(holder as u64, value as u64)
}

fn count(code: &[u8], needle: &[u8]) -> usize {
    code.windows(needle.len()).filter(|w| *w == needle).count()
}

/// The answers every configuration must give for a holder in region 0 (card
/// 1, offset 0xC0) and a value in region 2, with a non-young holder.
fn assert_cross_region_answers(
    fx: &Fixture,
    buf: &crate::ExecutableBuffer,
    out_of_arena_holder_want: i64,
) {
    let base = fx.base;
    let holder = base + 512 + 0xC0;
    let value = base + 0x0800 + 0x40;
    assert_eq!(call(buf, holder, 0), 0, "null -> plain");
    assert_eq!(
        call(buf, holder, base + 512 + 0x10),
        0,
        "same region -> plain"
    );
    assert_eq!(call(buf, holder, value), 2, "unrecorded cross -> miss");

    // Record card + start + edge for region 0 -> region 2.
    fx.tables.cards[1].store(1, Ordering::Relaxed);
    fx.tables.starts[1].store((0xC0 >> 3) as u8, Ordering::Relaxed);
    fx.tables.entries[2].store(0 << 32 | 1, Ordering::Relaxed);
    assert_eq!(call(buf, holder, value), 1, "recorded cross -> hit");
    assert_eq!(call(buf, holder - 0x40, value), 2, "lower holder -> miss");
    assert_eq!(
        call(buf, holder, base + 4096),
        2,
        "out-of-arena value -> miss"
    );
    assert_eq!(
        call(buf, base - 64, value),
        out_of_arena_holder_want,
        "out-of-arena holder"
    );

    fx.gate.store(1, Ordering::Relaxed);
    assert_eq!(call(buf, holder, value), -1, "armed SATB gate -> decline");
    fx.gate.store(0, Ordering::Relaxed);
}

#[test]
fn screen_and_offset_edge_filter_execute_end_to_end() {
    // Region-aligned base, no young table: the absolute XOR screen, the
    // edge filter forming both offsets itself.
    let fx = fixture(0);
    let (buf, screen, ef) = build(&fx, None);
    assert_cross_region_answers(&fx, &buf, 2);
    let mut base_imm = vec![0x49, 0xBB];
    base_imm.extend_from_slice(&(fx.base as u64).to_le_bytes());
    assert_eq!(
        count(&screen, &base_imm),
        0,
        "aligned base: no arena_base in the screen"
    );
    assert!(
        screen
            .windows(10)
            .any(|w| w == [0x48, 0x89, 0xD1, 0x48, 0x31, 0xC1, 0x48, 0xC1, 0xE9, 10]),
        "MOV RCX, RDX ; XOR RCX, RAX ; SHR RCX, region_shift"
    );
    assert_eq!(count(&ef, &base_imm), 1);
}

#[test]
fn owned_young_table_skips_young_holders_with_one_arena_base_load() {
    let fx = fixture(0);
    let mut regions = Box::new(Regions([0; 64]));
    for r in 0..4 {
        regions.0[r * STRIDE + TYPE_OFFSET] = TYPE_OLD;
    }
    let young = young_of(&regions);
    let (buf, screen, ef) = build(&fx, Some(young));
    assert_cross_region_answers(&fx, &buf, -1);

    // The holder's region retyped young (Eden): no barrier at all.
    regions.0[TYPE_OFFSET] = TYPE_EDEN;
    let holder = fx.base + 512 + 0xC0;
    let value = fx.base + 0x0800 + 0x40;
    fx.tables.cards[1].store(0, Ordering::Relaxed);
    assert_eq!(call(&buf, holder, value), 0, "young holder -> plain");
    regions.0[TYPE_OFFSET] = TYPE_OLD;
    assert_eq!(
        call(&buf, holder, value),
        2,
        "old holder, clean card -> miss"
    );

    // Shape: one arena_base load across screen + filter, no run-time liveness
    // compare, and the young test is the screen's LAST jump (`JA cross`), so
    // the plain store follows it with no `JBE` + `JMP` around it.
    let mut base_imm = vec![0x49, 0xBB];
    base_imm.extend_from_slice(&(fx.base as u64).to_le_bytes());
    assert_eq!(count(&screen, &base_imm) + count(&ef, &base_imm), 1);
    assert_eq!(
        count(&screen, &[0x48, 0x81, 0x79, 24]),
        0,
        "no CMP [table + 24], shift"
    );
    let tail = &screen[screen.len() - 10..screen.len() - 4];
    assert_eq!(
        tail,
        &[0x41, 0x83, 0xFB, 1, 0x0F, 0x87],
        "CMP R11D, young_max ; JA -> cross ends the screen"
    );
    assert_eq!(
        &ef[..9],
        &[0x48, 0x29, 0xC2, 0x4C, 0x01, 0xD2, 0x4C, 0x89, 0xD1],
        "value offset as RDX - RAX + R10"
    );
    assert!(
        ef.windows(8)
            .any(|w| w == [0x48, 0x81, 0xFA, 0x00, 0x10, 0x00, 0x00, 0x0F]),
        "holder proven in regions: only RDX (value - base) is bounds-checked"
    );
    assert_eq!(
        count(&ef, &[0x48, 0x09, 0xD0]),
        0,
        "no OR RAX, RDX when holder is proven in regions"
    );
    if i32::try_from(fx.g.starts_base as i128 - fx.g.cards_base as i128).is_ok() {
        assert!(
            ef.windows(4)
                .any(|w| w == [0x41, 0x38, 0x84, 0x0B]),
            "starts_base addressed as [R11 + RCX + disp32] reusing cards_base"
        );
        let mut starts_imm = vec![0x49, 0xBB];
        starts_imm.extend_from_slice(&(fx.g.starts_base as u64).to_le_bytes());
        assert_eq!(
            count(&ef, &starts_imm),
            0,
            "no separate MOV R11, starts_base when disp32 fits"
        );
    }
}

#[test]
fn unaligned_arena_base_keeps_the_offset_xor() {
    // Base 512 bytes past a region boundary: `(h ^ v) >> shift` would call
    // base + 0x3F0 and base + 0x410 one region; their offsets are not.
    let fx = fixture(512);
    let (buf, screen, _) = build(&fx, None);
    let mut base_imm = vec![0x49, 0xBB];
    base_imm.extend_from_slice(&(fx.base as u64).to_le_bytes());
    assert_eq!(count(&screen, &base_imm), 1);
    assert_eq!(
        call(&buf, fx.base + 0x3F0, fx.base + 0x410),
        2,
        "regions 0 and 1 -> cross"
    );
    assert_cross_region_answers(&fx, &buf, 2);
}

#[test]
fn value_known_non_null_and_null_omit_redundant_screen_checks() {
    let fx = fixture(0);
    let mut regions = Box::new(Regions([0; 64]));
    for r in 0..4 {
        regions.0[r * STRIDE + TYPE_OFFSET] = TYPE_OLD;
    }
    let young = young_of(&regions);
    let (buf_nn, screen_nn, _) = build_opts(&fx, Some(young), true, false);
    assert_eq!(
        count(&screen_nn, &[0x48, 0x85, 0xD2]),
        0,
        "value_known_non_null skips TEST RDX, RDX"
    );
    let holder = fx.base + 512 + 0xC0;
    let value = fx.base + 0x0800 + 0x40;
    fx.tables.cards[1].store(1, Ordering::Relaxed);
    fx.tables.starts[1].store((0xC0 >> 3) as u8, Ordering::Relaxed);
    fx.tables.entries[2].store(0 << 32 | 1, Ordering::Relaxed);
    assert_eq!(call(&buf_nn, holder, value), 1, "non-null cross -> hit");
    assert_eq!(
        call(&buf_nn, holder, fx.base + 512 + 0x10),
        0,
        "non-null same region -> plain"
    );

    let (buf_null, screen_null, _) = build_opts(&fx, Some(young), false, true);
    // 13 bytes RIP-relative; 20 when the gate is out of rel32 reach of the
    // code buffer (`MOV R11, imm64; CMP BYTE [R11], 0; JNE`).
    assert!(
        screen_null.len() <= 20,
        "value_known_null emits only the SATB pre-gate check"
    );
    assert_eq!(call(&buf_null, holder, 0), 0, "null -> plain");
    fx.gate.store(1, Ordering::Relaxed);
    assert_eq!(call(&buf_null, holder, 0), -1, "armed SATB gate -> decline");
}

#[test]
fn owned_young_table_is_refused_for_another_collector() {
    use cratonvm_types::jit_g1_young::{
        W_BASE, W_COUNT as Y_COUNT, W_REGIONS, W_SHIFT, W_STRIDE, W_TYPE_OFFSET, W_YOUNG_MAX,
    };
    let fx = fixture(0);
    let regions = Box::new(Regions([0; 64]));
    let mut w = [0usize; 8];
    w[W_REGIONS] = regions.0.as_ptr() as usize;
    w[W_BASE] = fx.base;
    w[W_SHIFT] = 10;
    w[Y_COUNT] = 4;
    w[W_STRIDE] = STRIDE;
    w[W_TYPE_OFFSET] = TYPE_OFFSET;
    w[W_YOUNG_MAX] = 1;
    assert_eq!(
        G1OwnedYoung::from_table(&fx.g, &w),
        Some(young_of(&regions))
    );
    for (i, v) in [
        (W_BASE, fx.base + 4096),
        (W_SHIFT, 0),
        (W_SHIFT, 11),
        (Y_COUNT, 3),
        (W_REGIONS, 0),
        (W_TYPE_OFFSET, STRIDE),
        (W_YOUNG_MAX, 0x80),
    ] {
        let mut bad = w;
        bad[i] = v;
        assert_eq!(
            G1OwnedYoung::from_table(&fx.g, &bad),
            None,
            "word {i} = {v:#x}"
        );
    }
}

#[test]
fn live_screen_without_a_published_table_has_no_young_test() {
    // The process table is unpublished in unit tests unless a G1 heap claims
    // it; with no owner matching this fake arena the screen never bakes one.
    let fx = fixture(0);
    let plan = crate::x64::G1AastorePlan {
        pre: (&*fx.gate as *const AtomicU8) as usize,
        table: 0,
        post: 1,
    };
    let s = g1_aastore_screen_with_geom(plan, &fx.g, 0);
    assert!(!s.holder_in_r10);
    let n = s.bytes.len();
    assert_eq!(
        &s.bytes[n - 6..n - 4],
        &[0x0F, 0x85],
        "SHR ; JNZ -> cross ends the screen"
    );
}

#[test]
fn owned_young_power_of_two_stride_avoids_imul() {
    let fx = fixture(0);
    let regions = Regions([0u8; 64]);
    let plan = crate::x64::G1AastorePlan {
        pre: (&*fx.gate as *const AtomicU8) as usize,
        table: 0,
        post: 1,
    };
    let s16 = g1_aastore_screen_with_young(plan, &fx.g, 0, Some(young_of(&regions)));
    assert!(
        !s16.bytes.windows(3).any(|w| w == [0x4D, 0x69, 0xDB]),
        "stride=16 must not emit IMUL R11"
    );
    assert!(
        s16.bytes.windows(4).any(|w| w == [0x49, 0xC1, 0xE3, 4]),
        "stride=16 must emit SHL R11, 4"
    );

    let r8 = [0u8; 32];
    let y8 = G1OwnedYoung {
        count: 4,
        stride: 8,
        regions: r8.as_ptr() as usize,
        type_offset: 4,
        young_max: 1,
    };
    let s8 = g1_aastore_screen_with_young(plan, &fx.g, 0, Some(y8));
    assert!(
        !s8.bytes.windows(3).any(|w| w == [0x4D, 0x69, 0xDB]),
        "stride=8 must not emit IMUL R11"
    );
    assert!(
        !s8.bytes.windows(3).any(|w| w == [0x49, 0xC1, 0xE3]),
        "stride=8 must fold scale into SIB without SHL"
    );
    assert!(
        s8.bytes
            .windows(5)
            .any(|w| w == [0x46, 0x0F, 0xB6, 0x9C, 0xD9]),
        "stride=8 must emit MOVZX R11D, byte [RCX + R11*8 + disp32]"
    );
}

fn build_post(
    fx: &Fixture,
    young: Option<G1OwnedYoung>,
) -> (crate::ExecutableBuffer, Vec<u8>, Vec<u8>) {
    let plan = crate::x64::G1AastorePlan {
        pre: (&*fx.gate as *const AtomicU8) as usize,
        table: 0,
        post: 1,
    };
    let mut buf = crate::ExecutableBuffer::new(2048).expect("executable buffer");
    buf.emit(&mov(0, ARG0));
    buf.emit(&mov(2, ARG1));
    let screen_at = buf.pos();
    let s = g1_aastore_post_screen_with_geom(plan, &fx.g, buf.as_ptr() as usize + screen_at);
    buf.emit(&s.bytes);
    let ef_at = buf.pos();
    let here = buf.as_ptr() as usize + ef_at;
    let (ef, misses) =
        g1_edge_filter_hit_bytes_post_with_young(&fx.g, Some(here), s.holder_in_r10, young);
    buf.emit(&ef);
    let done_at = buf.pos();
    buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 1 ; RET (hit/plain = 1)
    let miss_at = buf.pos();
    buf.emit(&[0xB8, 0x02, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 2 ; RET (miss = 2)
    let patch = |buf: &mut crate::ExecutableBuffer, field: usize, to: usize| {
        let rel = i32::try_from(to).expect("small") - i32::try_from(field + 4).expect("small");
        assert!(buf.try_patch_i32(field, rel).is_ok());
    };
    for p in &s.plain {
        patch(&mut buf, screen_at + p, done_at);
    }
    for m in misses {
        patch(&mut buf, ef_at + m, miss_at);
    }
    assert!(!buf.overflowed());
    buf.finalize();
    (buf, s.bytes, ef)
}

#[test]
fn post_screen_runs_edge_filter_before_young_holder_and_folds_table_disps() {
    for skew in [0usize, 128usize] {
        let fx = fixture(skew);
        let mut regions = Regions([TYPE_OLD; 64]);
        regions.0[TYPE_OFFSET] = TYPE_EDEN; // region 0 is young; regions 1..3 are old
        let (buf, screen, ef) = build_post(&fx, Some(young_of(&regions)));

        // Post screen itself must skip young check regardless of published young table.
        let reg_bytes = (regions.0.as_ptr() as usize as u64).to_le_bytes();
        assert!(
            !screen.windows(8).any(|w| w == reg_bytes),
            "post screen must not inline young region table before edge filter (skew={skew})"
        );
        let starts_ok = i32::try_from((fx.g.starts_base as i128) - (fx.g.cards_base as i128)).is_ok();
        if starts_ok {
            assert_eq!(
                count(&ef, &[0x41, 0x38, 0x84, 0x0B]),
                1,
                "starts_base should fold into [R11 + RCX + disp32]"
            );
        }
        let r11_base = if starts_ok {
            fx.g.cards_base
        } else {
            fx.g.starts_base
        };
        if i32::try_from((fx.g.entries as i128) - (r11_base as i128)).is_ok() {
            assert_eq!(
                count(&ef, &[0x49, 0x3B, 0x84, 0xD3]),
                1,
                "entries should fold into [R11 + RDX*8 + disp32]"
            );
        }
        let cards_pos = ef
            .windows(8)
            .position(|w| w == (fx.g.cards_base as u64).to_le_bytes())
            .expect("cards_base immediate");
        let reg_pos = ef
            .windows(8)
            .position(|w| w == reg_bytes)
            .expect("young regions immediate");
        assert!(
            cards_pos < reg_pos,
            "edge filter must run before young-holder fallback"
        );

        let base = fx.base;
        let young_holder = base + 512 + 0xC0; // region 0, card 1, grain (0xC0 >> 3) = 24
        let old_holder = base + 1024 + 512 + 0xC0; // region 1, card 3, grain 24
        let dst = base + (2 << 10) + 64; // region 2

        // Null and same-region always pass without invoking barrier.
        assert_eq!(call(&buf, old_holder, 0), 1);
        assert_eq!(call(&buf, old_holder, base + 1024 + 16), 1);

        // Young holder skips slow barrier even when edge filter misses (clean card).
        assert_eq!(call(&buf, young_holder, dst), 1);
        // Young holder with out-of-arena value also takes raw_misses -> young check -> done!
        assert_eq!(call(&buf, young_holder, base + 0x10_0000), 1);

        // Old holder misses when card clean, hits once dirty + starts<=grain + epoch key matches.
        assert_eq!(call(&buf, old_holder, dst), 2);
        fx.tables.cards[3].store(1, Ordering::Relaxed);
        fx.tables.starts[3].store(25, Ordering::Relaxed);
        assert_eq!(call(&buf, old_holder, dst), 2); // starts > grain
        fx.tables.starts[3].store(24, Ordering::Relaxed);
        assert_eq!(call(&buf, old_holder, dst), 2); // wrong edge filter key
        fx._words[0].store(7, Ordering::Relaxed);
        fx.tables.entries[2].store((7u64 << 32) | 2, Ordering::Relaxed); // src = region 1 -> key src+1 = 2
        assert_eq!(call(&buf, old_holder, dst), 1); // edge-filter HIT!

        // Out-of-arena holder misses both edge filter and young count check -> barrier (2).
        assert_eq!(call(&buf, base + (4 << 10) + 16, dst), 2);
        assert_eq!(call(&buf, base - 64, dst), 2);
        // Old holder -> out-of-arena value misses bounds -> young check finds old -> barrier (2).
        assert_eq!(call(&buf, old_holder, base + (4 << 10) + 16), 2);
    }
}

#[test]
fn post_miss_young_check_handles_sib_and_non_pow2_strides() {
    let fx = fixture(0);
    let base = fx.base;
    let young_holder = base + (1 << 10) + 64; // region 1
    let old_holder = base + (2 << 10) + 64; // region 2
    let dst = base + (3 << 10) + 64; // region 3

    // stride = 8 (SIB *8), only region 1 is young
    let mut r8 = [TYPE_OLD; 32];
    r8[4 + 8] = TYPE_EDEN;
    let y8 = G1OwnedYoung {
        regions: r8.as_ptr() as usize,
        count: 4,
        stride: 8,
        type_offset: 4,
        young_max: 1,
    };
    let (buf8, _, ef8) = build_post(&fx, Some(y8));
    assert!(ef8.windows(5).any(|w| w == [0x45, 0x0F, 0xB6, 0x9C, 0xCB]));
    assert_eq!(call(&buf8, young_holder, dst), 1);
    assert_eq!(call(&buf8, old_holder, dst), 2);

    // stride = 24 (non-power-of-two -> IMUL RCX, RCX, 24)
    let mut r24 = [TYPE_OLD; 96];
    r24[12 + 24] = TYPE_EDEN;
    let y24 = G1OwnedYoung {
        regions: r24.as_ptr() as usize,
        count: 4,
        stride: 24,
        type_offset: 12,
        young_max: 1,
    };
    let (buf24, _, ef24) = build_post(&fx, Some(y24));
    assert!(ef24.windows(3).any(|w| w == [0x48, 0x69, 0xC9]));
    assert_eq!(call(&buf24, young_holder, dst), 1);
    assert_eq!(call(&buf24, old_holder, dst), 2);
}

#[test]
fn opcost_w5_g1_flat_region_types_and_combined_edge_filter_execute() {
    use super::g1_young_and_edge_filter_from_offsets;
    let fx = fixture(0);
    let region_types: [AtomicU8; 4] = [
        AtomicU8::new(TYPE_EDEN),
        AtomicU8::new(TYPE_OLD),
        AtomicU8::new(TYPE_OLD),
        AtomicU8::new(TYPE_EDEN),
    ];
    let flat_young = G1OwnedYoung {
        regions: region_types.as_ptr() as usize,
        count: 4,
        stride: 1,
        type_offset: 0,
        young_max: 1,
    };
    let mut buf = crate::ExecutableBuffer::new(2048).expect("executable buffer");
    // Move (holder_off, value_off) from ABI arg0/arg1 into (RCX, R10).
    // If ARG0 == RCX (1) and ARG1 == RDX (2), move RDX -> R10 first.
    buf.emit(&mov(10, ARG1));
    if ARG0 != 1 {
        buf.emit(&mov(1, ARG0));
    }
    let at = buf.pos();
    let here = buf.as_ptr() as usize + at;
    let (bytes, skips, misses) =
        g1_young_and_edge_filter_from_offsets(&fx.g, Some(here), Some(flat_young));
    assert!(
        !bytes.windows(3).any(|w| w == [0x4D, 0x69, 0xDB]),
        "flat stride=1 region_types must emit no IMUL R11, R11, imm32 instruction"
    );
    buf.emit(&bytes);
    buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 1 ; RET (hit = 1)
    let skip_at = buf.pos();
    buf.emit(&[0x31, 0xC0, 0xC3]); // XOR EAX, EAX ; RET (young = 0)
    let miss_at = buf.pos();
    buf.emit(&[0xB8, 0x02, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 2 ; RET (miss = 2)
    let patch = |buf: &mut crate::ExecutableBuffer, field: usize, to: usize| {
        let rel = i32::try_from(to).expect("small") - i32::try_from(field + 4).expect("small");
        assert!(buf.try_patch_i32(field, rel).is_ok());
    };
    for s in skips {
        patch(&mut buf, at + s, skip_at);
    }
    for m in misses {
        patch(&mut buf, at + m, miss_at);
    }
    buf.finalize();
    // SAFETY: the buffer holds a complete function this test emitted for exactly this signature.
    let f: extern "C" fn(usize, usize) -> i64 = unsafe { std::mem::transmute(buf.as_ptr()) };

    // Region 0 is Eden -> young skip (0).
    assert_eq!(f(128, (2 << 10) + 64), 0);
    let epoch = 7u64;
    fx._words[0].store(epoch, Ordering::SeqCst);
    region_types[0].store(TYPE_OLD, Ordering::SeqCst);
    fx.tables.entries[2].store((epoch << 32) | (0 + 1), Ordering::SeqCst);
    fx.tables.cards[0].store(1, Ordering::SeqCst);
    fx.tables.starts[0].store(1, Ordering::SeqCst);
    assert_eq!(f(0, 2 << 10), 1, "old holder with dirty card, nonzero start, matching entry hits");
    fx.tables.cards[0].store(0, Ordering::SeqCst);
    assert_eq!(f(0, 2 << 10), 2, "clean card must miss");
    fx.tables.cards[0].store(1, Ordering::SeqCst);
    fx.tables.starts[0].store(0, Ordering::SeqCst);
    assert_eq!(f(0, 2 << 10), 2, "zero block-start must miss");
    fx.tables.starts[0].store(1, Ordering::SeqCst);
    fx._words[0].store(epoch + 1, Ordering::SeqCst);
    assert_eq!(f(0, 2 << 10), 2, "stale epoch must miss");
    assert_eq!(f(4 << 10, 2 << 10), 2, "oob holder must miss");
    assert_eq!(f(0, 4 << 10), 2, "oob value must miss");
}

#[test]
fn stride_one_dense_young_table_elides_imul_and_preserves_answers() {
    let fx = fixture(0);
    let types: Box<[u8; 4]> = Box::new([TYPE_EDEN, TYPE_OLD, 1, TYPE_OLD]);
    let young = G1OwnedYoung {
        regions: types.as_ptr() as usize,
        count: 4,
        stride: 1,
        type_offset: 0,
        young_max: 1,
    };
    let (buf, screen, _) = build(&fx, Some(young));
    assert!(
        !screen.windows(3).any(|w| w == [0x4D, 0x69, 0xDB]),
        "stride=1 young table must not emit IMUL R11, R11, imm32"
    );
    // Young-first ordering places CMP BYTE [RCX + R11], young_max ; JBE -> plain
    // BEFORE the XOR RCX, RAX same-region test.
    let young_cmp_at = screen
        .windows(7)
        .position(|w| w[..5] == [0x42, 0x80, 0x3C, 0x19, 1] && w[5..7] == [0x0F, 0x86])
        .expect("dense young-holder CMP BYTE [RCX+R11], 1 ; JBE -> plain");
    let xor_at = screen
        .windows(3)
        .position(|w| w == [0x48, 0x31, 0xC1])
        .expect("XOR RCX, RAX same-region fallback");
    assert!(
        young_cmp_at < xor_at,
        "young-holder dense check ({young_cmp_at}) must run before same-region XOR ({xor_at})"
    );
    assert_eq!(call(&buf, fx.base + 0x010, fx.base + 0x410), 0, "eden->old holder=young => plain");
    assert_eq!(call(&buf, fx.base + 0x810, fx.base + 0x010), 0, "survivor(1)->eden => plain");
    assert_eq!(call(&buf, fx.base + 0x410, fx.base + 0x010), 2, "old->eden => cross");
    assert_eq!(call(&buf, fx.base + 0x410, fx.base + 0x420), 0, "old->old same region => plain");
    assert_eq!(call(&buf, fx.base + 0x410, 0), 0, "null value => plain");
    assert_eq!(call(&buf, fx.base + 0x010, 0), 0, "eden->null => plain");
    assert_eq!(call(&buf, fx.base - 64, fx.base + 0x010), 2, "below-arena holder => miss");

    let plan = crate::x64::G1AastorePlan {
        pre: (&*fx.gate as *const AtomicU8) as usize,
        table: 0,
        post: 1,
    };
    let s_nonnull = g1_aastore_screen_with_young_opt(plan, &fx.g, 0, Some(young), true);
    assert!(
        !s_nonnull.bytes.windows(3).any(|w| w == [0x48, 0x85, 0xD2]),
        "known non-null value must skip TEST RDX, RDX"
    );
}

#[test]
fn aligned_same_region_helper_matches_expected_bytes_and_alignment() {
    let aligned = fixture(0);
    assert!(super::g1_arena_is_region_aligned(&aligned.g));
    let unaligned = fixture(512);
    assert!(!super::g1_arena_is_region_aligned(&unaligned.g));
    let mut code = Vec::new();
    super::g1_emit_aligned_same_region_check(&mut code, aligned.g.region_shift);
    assert_eq!(
        code,
        vec![
            0x48, 0x89, 0xD1, // MOV RCX, RDX
            0x48, 0x31, 0xC1, // XOR RCX, RAX
            0x48, 0xC1, 0xE9, aligned.g.region_shift, // SHR RCX, shift
        ]
    );
}

#[test]
fn g1_post_screen_bytes_uses_direct_byte_cmp_for_unit_stride() {
    let fx = fixture(0);
    let mut regions = Regions([TYPE_EDEN; 64]);
    regions.0[1] = TYPE_OLD;
    let young = G1OwnedYoung {
        regions: regions.0.as_ptr() as usize,
        count: 4,
        stride: 1,
        type_offset: 0,
        young_max: TYPE_EDEN,
    };
    let screen = super::g1_post_screen_bytes_with_young(&fx.g, Some(young), true);
    assert!(
        screen.bytes.windows(5).any(|w| w == [0x42, 0x80, 0x3C, 0x19, TYPE_EDEN]),
        "unit-stride G1 post screen must emit CMP BYTE [RCX + R11], young_max"
    );
    assert!(
        !screen.bytes.windows(3).any(|w| w == [0x45, 0x0F, 0xB6]),
        "unit-stride G1 post screen must not emit MOVZX R11D before CMP"
    );
}

#[test]
fn g1_post_screen_bytes_zero_arena_base_skips_neg_and_uses_mov_r11_rax() {
    let mut fx = fixture(0);
    fx.g.arena_base = 0;
    let mut regions = Regions([TYPE_EDEN; 64]);
    regions.0[1] = TYPE_OLD;
    let young = G1OwnedYoung {
        regions: regions.0.as_ptr() as usize,
        count: 4,
        stride: 1,
        type_offset: 0,
        young_max: TYPE_EDEN,
    };
    let screen = super::g1_post_screen_bytes_with_young(&fx.g, Some(young), true);
    assert!(
        screen.bytes.windows(3).any(|w| w == mov(11, 0)),
        "arena_base == 0 post screen must emit MOV R11, RAX"
    );
    assert!(
        !screen.bytes.windows(3).any(|w| w == [0x49, 0xF7, 0xDB]),
        "arena_base == 0 post screen must not emit NEG R11"
    );
}

#[test]
fn young_cached_post_screen_executes_populate_reuse_and_sentinel() {
    let fx = fixture(0);
    let mut regions = Regions([TYPE_EDEN; 64]);
    // Region 0 (offset 512 in 1 KiB region) -> Eden (0 <= 1); region 1 -> Old (2 > 1).
    // SAFETY: in bounds of the region table this test allocated and still owns.
    let reg1_type = unsafe { &mut *regions.0.as_mut_ptr().add(STRIDE + TYPE_OFFSET) };
    *reg1_type = TYPE_OLD;
    let young = young_of(&regions);
    let yp = super::g1_young_ptr_plan_with(&fx.g, Some(young)).expect("aligned plan");

    let run = |holder: usize, value: usize, populate: bool, preloaded_ptr: usize| -> i64 {
        let mut buf = crate::ExecutableBuffer::new(1024).expect("exec buf");
        buf.emit(&mov(0, ARG0)); // RAX = holder
        buf.emit(&mov(2, ARG1)); // RDX = value
        if !populate {
            buf.emit(&[0x49, 0xBB]); // MOV R11, imm64
            buf.emit(&(preloaded_ptr as u64).to_le_bytes());
        }
        let scr_at = buf.pos();
        let s = super::g1_post_screen_bytes_young_cached(&fx.g, yp, false, populate);
        buf.emit(&s.bytes);
        let done_at = buf.pos();
        buf.emit(&[0x31, 0xC0, 0xC3]); // XOR EAX, EAX ; RET -> 0 (skip)
        let cross_at = buf.pos();
        buf.emit(&[0xB8, 0x01, 0x00, 0x00, 0x00, 0xC3]); // MOV EAX, 1 ; RET -> 1 (cross)
        for d in s.done {
            let rel = i32::try_from(done_at).unwrap() - i32::try_from(scr_at + d + 4).unwrap();
            assert!(buf.try_patch_i32(scr_at + d, rel).is_ok());
        }
        for c in s.cross {
            let rel = i32::try_from(cross_at).unwrap() - i32::try_from(scr_at + c + 4).unwrap();
            assert!(buf.try_patch_i32(scr_at + c, rel).is_ok());
        }
        buf.finalize();
        call(&buf, holder, value)
    };

    let base = fx.base;
    let young_holder = base + 128; // region 0
    let old_holder = base + 1024 + 128; // region 1
    let cross_val = base + 2048 + 64; // region 2
    let same_old_val = base + 1024 + 64; // region 1

    // Populate path:
    assert_eq!(run(young_holder, cross_val, true, 0), 0, "young holder skips");
    assert_eq!(run(old_holder, 0, true, 0), 0, "old holder null value skips");
    assert_eq!(run(old_holder, same_old_val, true, 0), 0, "old holder same region skips");
    assert_eq!(run(old_holder, cross_val, true, 0), 1, "old holder cross region hits slow");
    assert_eq!(run(base - 64, cross_val, true, 0), 1, "out-of-arena holder uses sentinel -> cross");
    assert_eq!(run(base - 64, base - 32, true, 0), 0, "out-of-arena same region skips");

    // Reuse path (R11 preloaded with region pointer or sentinel):
    let young_ptr = regions.0.as_ptr() as usize + TYPE_OFFSET;
    let old_ptr = regions.0.as_ptr() as usize + STRIDE + TYPE_OFFSET;
    let sent_ptr = (&super::G1_OLD_SENTINEL as *const u8) as usize;
    assert_eq!(run(young_holder, cross_val, false, young_ptr), 0);
    assert_eq!(run(old_holder, 0, false, old_ptr), 0);
    assert_eq!(run(old_holder, same_old_val, false, old_ptr), 0);
    assert_eq!(run(old_holder, cross_val, false, old_ptr), 1);
    assert_eq!(run(base - 64, cross_val, false, sent_ptr), 1);
}
