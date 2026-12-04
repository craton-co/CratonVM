// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! JIT round 21, lane vhcae (VHCAE21-1; page
//! `docs/feature-designs/jit-barrier-lowering.md`):
//! the compiled G1 post barrier's EDGE FILTER.
//!
//! Under G1 a compiled cross-region reference store calls
//! `jit_g1_post_write_barrier` after the store: the single-pass tier's F-08
//! arm (`x64::Compiler::emit_g1_post_write_barrier_regs`, every `putfield` /
//! `aastore` site it serves) and the optimizing tier's gated `putfield`
//! (`Lowerer::emit_g1_ir_ref_putfield`) and G1 `aastore`
//! (`Lowerer::emit_g1_ir_aastore`). In the steady state that call does
//! nothing: the source card is already dirty, its block offset is already low
//! enough, and the `(source region, destination region)` edge is already in
//! the destination's remembered set -- the barrier's per-thread memos answer
//! "hit" and return. The call itself (boundary note, heap lookup, two region
//! lookups, the thread-local reads) is what an old holder taking fresh values
//! pays over the Generational arm.
//!
//! The collector now keeps a per-collector, JIT-addressable copy of the memo's
//! claim (`cratonvm_gc::g1::G1JitEdgeFilter`: per destination region, the last
//! source region recorded in the current reclassification epoch, plus a
//! mirror of that epoch), and this module emits the READ-ONLY test that skips
//! the call when all three facts already hold:
//!
//! 1. both addresses lie in the collector's regions (`addr - base <
//!    region_count << region_shift`) -- anything else is the call's business;
//! 2. the holder's card is dirty and its block offset is at or below the
//!    holder's offset in the card -- exactly the state
//!    `G1CardTable::dirty_addr_at_object_start` would leave, so its stores
//!    would be no-ops (a card is cleaned only inside a pause, and this
//!    sequence holds no safepoint);
//! 3. `entries[dst] == epoch_mirror << 32 | (src + 1)` -- the edge was
//!    recorded in the current epoch, the per-thread memo's own soundness rule
//!    (an rset is a set; only a recycle/retype phase, which bumps the epoch
//!    first, clears or prunes it).
//!
//! Every miss is the unchanged barrier call, which re-records the entry. So
//! the filter can only ever skip a call that would have done nothing.
//!
//! `CRATONVM_JIT_G1_EDGE_FILTER` (**default ON**, `=0` keeps every
//! cross-region store on its call, as before). Per VM: the filter's address
//! comes from this VM's collector through the well-known resolver
//! ([`crate::ir_lower::WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG`]); no process
//! table is read for it.

use crate::ir_lower::{vh_const_ask, vh_const_query, WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG};

/// Word indices of `cratonvm_gc::g1::G1JitEdgeFilter` (pinned there by
/// `offset_of!` asserts). Word 0 is the epoch mirror, read at run time; words
/// 1..=10 are baked at compile time.
const W_ARENA_BASE: usize = 1;
const W_REGIONS_LEN: usize = 2;
const W_REGION_SHIFT: usize = 3;
const W_CARDS_BASE: usize = 4;
const W_STARTS_BASE: usize = 5;
const W_ENTRIES: usize = 6;
const W_REGION_COUNT: usize = 7;
const W_CARD_SHIFT: usize = 8;
const W_BLOCK_GRAIN_SHIFT: usize = 9;
const W_CARD_DIRTY: usize = 10;
/// Words 0..=10.
const W_COUNT: usize = 11;

/// `CRATONVM_JIT_G1_EDGE_FILTER` (JIT round 21, lane vhcae, VHCAE21-1;
/// **default ON**, `=0` keeps every compiled cross-region G1 store on its
/// `jit_g1_post_write_barrier` call). Read per site.
pub fn g1_edge_filter_enabled() -> bool {
    true
}

/// The filter's geometry as one compile bakes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct G1EdgeFilterGeom {
    /// The filter's address: the epoch mirror is its word 0.
    pub(crate) filter: usize,
    pub(crate) arena_base: usize,
    pub(crate) regions_len: usize,
    pub(crate) region_shift: u8,
    pub(crate) cards_base: usize,
    pub(crate) starts_base: usize,
    pub(crate) entries: usize,
    pub(crate) card_shift: u8,
    pub(crate) block_grain_shift: u8,
    pub(crate) card_dirty: u8,
}

impl G1EdgeFilterGeom {
    /// The geometry the words describe, `None` for anything this emitter
    /// cannot express or would express wrongly.
    pub(crate) fn from_words(filter: usize, w: &[usize; W_COUNT]) -> Option<Self> {
        let region_shift = u8::try_from(w[W_REGION_SHIFT]).ok()?;
        let card_shift = u8::try_from(w[W_CARD_SHIFT]).ok()?;
        let block_grain_shift = u8::try_from(w[W_BLOCK_GRAIN_SHIFT]).ok()?;
        let card_dirty = u8::try_from(w[W_CARD_DIRTY]).ok()?;
        let region_count = w[W_REGION_COUNT];
        // The card shift is baked into every other card emitter from
        // `cratonvm_types::CARD_SHIFT`; a collector describing another one is
        // refused rather than trusted.
        if filter == 0
            || w[W_ARENA_BASE] == 0
            || w[W_CARDS_BASE] == 0
            || w[W_STARTS_BASE] == 0
            || w[W_ENTRIES] == 0
            || card_dirty == 0
            || u32::from(card_shift) != cratonvm_types::CARD_SHIFT
            || card_shift >= 31
            || block_grain_shift >= card_shift
            || region_shift < card_shift
            || region_shift >= 48
            || region_count == 0
            // `src + 1` must stay below bit 32 (the epoch's half of the key).
            || region_count >= (1 << 31)
            || w[W_REGIONS_LEN] != region_count << region_shift
        {
            return None;
        }
        Some(Self {
            filter,
            arena_base: w[W_ARENA_BASE],
            regions_len: w[W_REGIONS_LEN],
            region_shift,
            cards_base: w[W_CARDS_BASE],
            starts_base: w[W_STARTS_BASE],
            entries: w[W_ENTRIES],
            card_shift,
            block_grain_shift,
            card_dirty,
        })
    }
}

/// This VM's edge filter, or `None` (switch off, not G1, no resolver, or a
/// geometry [`G1EdgeFilterGeom::from_words`] refuses).
pub(crate) fn g1_edge_filter_geom(helpers: &crate::DirectHelperTable) -> Option<G1EdgeFilterGeom> {
    if !g1_edge_filter_enabled() {
        return None;
    }
    let addr = vh_const_ask(
        helpers,
        vh_const_query(WELL_KNOWN_VH_CONST_G1_EDGE_FILTER_TAG, 0, 0),
    );
    let addr = usize::try_from(addr)
        .ok()
        .filter(|&a| a != 0 && a % std::mem::align_of::<u64>() == 0)?;
    let mut w = [0usize; W_COUNT];
    for (i, word) in w.iter_mut().enumerate().skip(1) {
        // SAFETY: the VM answers with the address of the collector's boxed
        // `G1JitEdgeFilter`, `#[repr(C)]` with at least `W_COUNT` leading
        // word-sized fields, alive for the VM's whole life. Words 1..=10 are
        // written once, before the address is handed out, and never again;
        // word 0 (written concurrently) is not read here.
        *word = unsafe { (addr as *const usize).add(i).read() };
    }
    G1EdgeFilterGeom::from_words(addr, &w)
}

/// `0F 8x rel32` with a zero operand; returns the operand's offset.
fn jcc(b: &mut Vec<u8>, cc: u8) -> usize {
    b.extend_from_slice(&[0x0F, cc]);
    let at = b.len();
    b.extend_from_slice(&[0, 0, 0, 0]);
    at
}

/// `E9 rel32` with a zero operand; returns the operand's offset.
fn jmp(b: &mut Vec<u8>) -> usize {
    b.push(0xE9);
    let at = b.len();
    b.extend_from_slice(&[0, 0, 0, 0]);
    at
}

/// `MOV R11, imm64`.
fn mov_r11(b: &mut Vec<u8>, imm: usize) {
    b.extend_from_slice(&[0x49, 0xBB]);
    b.extend_from_slice(&(imm as u64).to_le_bytes()); // Cast: an address
}

fn patch_rel32(b: &mut [u8], at: usize, target: usize) {
    let rel = i32::try_from(target).expect("small") - i32::try_from(at + 4).expect("small");
    b[at..at + 4].copy_from_slice(&rel.to_le_bytes());
}

fn rip_disp32(here: usize, len: usize, target: usize) -> Option<i32> {
    let next = (here as i128).checked_add(len as i128)?;
    i32::try_from((target as i128) - next).ok()
}

/// What [`g1_aastore_screen_with_geom`] emitted: the bytes, the decline and
/// cross-region rel32 fields, whether `R10` holds `holder - arena_base`
/// on the cross edge (then [`g1_edge_filter_hit_bytes_from_offsets`] or
/// [`g1_edge_filter_hit_bytes_from_offsets_in_regions`] applies; otherwise
/// [`g1_edge_filter_hit_bytes_rip`]), and whether every path reaching `cross`
/// already proved `holder - arena_base < g.regions_len`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct G1AastoreScreen {
    pub(crate) bytes: Vec<u8>,
    pub(crate) decline: Vec<usize>,
    pub(crate) cross: Vec<usize>,
    pub(crate) holder_in_r10: bool,
    pub(crate) holder_proven_in_regions: bool,
}

/// THIS collector's `JIT_G1_YOUNG` table, baked: the region array, its count
/// and the type-byte geometry. Only for a table OWNED by the collector the
/// edge filter describes (its `W_BASE` is `g.arena_base`, with the same shift
/// and region count): that collector publishes both tables
/// (`G1Collector::new`), its region array never moves or resizes, and while
/// it lives no other collector can take the claim (a second one only poisons
/// the shift to `0` and leaves the words). Code compiled for this VM never
/// outlives its collector, so the run-time `CMP [table + 24], shift; JNE`
/// liveness test of the shared encoder (`x64::g1_young_holder_skip_bytes`)
/// and its loads of the array and the count have nothing left to catch here.
/// A table owned by ANOTHER collector is refused: its regions are not the
/// ones this VM's arena offsets index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct G1OwnedYoung {
    pub(crate) regions: usize,
    pub(crate) count: i32,
    pub(crate) stride: i32,
    pub(crate) type_offset: i32,
    pub(crate) young_max: u8,
}

impl G1OwnedYoung {
    /// The baked table, from the words of `JIT_G1_YOUNG` (index layout
    /// `cratonvm_types::jit_g1_young::W_*`), or `None` unless they describe
    /// `g`'s own collector with geometry the encoder can use (`young_max`
    /// below `0x80`: it is compared as a sign-extended imm8).
    pub(crate) fn from_table(g: &G1EdgeFilterGeom, w: &[usize; 8]) -> Option<Self> {
        use cratonvm_types::jit_g1_young::{
            W_BASE, W_COUNT as Y_COUNT, W_REGIONS, W_SHIFT, W_STRIDE, W_TYPE_OFFSET, W_YOUNG_MAX,
        };
        let count = w[Y_COUNT];
        if w[W_SHIFT] != usize::from(g.region_shift)
            || w[W_BASE] != g.arena_base
            || w[W_REGIONS] == 0
            || count == 0
            || count.checked_mul(1usize << g.region_shift) != Some(g.regions_len)
            || w[W_STRIDE] == 0
            || w[W_TYPE_OFFSET] >= w[W_STRIDE]
            || w[W_YOUNG_MAX] >= 0x80
        {
            return None;
        }
        Some(Self {
            regions: w[W_REGIONS],
            count: i32::try_from(count).ok()?,
            stride: i32::try_from(w[W_STRIDE]).ok()?,
            type_offset: i32::try_from(w[W_TYPE_OFFSET]).ok()?,
            young_max: u8::try_from(w[W_YOUNG_MAX]).ok()?,
        })
    }
}

/// [`G1OwnedYoung`] for `g`, read from the live table at compile time: the
/// shift (the liveness word, stored last by the publisher) first, then the
/// rest. `None` under `CRATONVM_JIT_G1_INLINE_YOUNG_FILTER=0` or with no
/// published table (both answered by the shared reader).
pub(crate) fn g1_owned_young(g: &G1EdgeFilterGeom) -> Option<G1OwnedYoung> {
    crate::x64::g1_young_holder_skip_bytes(11, None, 1)?;
    let t = &cratonvm_types::jit_g1_young::JIT_G1_YOUNG.words;
    let shift = cratonvm_types::jit_g1_young::W_SHIFT;
    let mut w = [0usize; 8];
    w[shift] = t[shift].load(std::sync::atomic::Ordering::Acquire);
    for (i, word) in w.iter_mut().enumerate().filter(|(i, _)| *i != shift) {
        *word = t[i].load(std::sync::atomic::Ordering::Acquire);
    }
    G1OwnedYoung::from_table(g, &w)
}

/// Whether `g.arena_base` is aligned to `1 << g.region_shift`, so `(h ^ v) >> s == 0`
/// matches `((h - base) ^ (v - base)) >> s == 0`.
pub(crate) fn g1_arena_is_region_aligned(g: &G1EdgeFilterGeom) -> bool {
    (g.region_shift as u32) < usize::BITS && (g.arena_base & ((1usize << g.region_shift) - 1)) == 0
}

/// Emit `MOV RCX, RDX; XOR RCX, RAX; SHR RCX, region_shift` (sets ZF iff `(RAX ^ RDX) >> s == 0`).
pub(crate) fn g1_emit_aligned_same_region_check(buf: &mut Vec<u8>, region_shift: u8) {
    buf.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
    buf.extend_from_slice(&[0x48, 0x31, 0xC1]); // XOR RCX, RAX
    buf.extend_from_slice(&[0x48, 0xC1, 0xE9, region_shift]); // SHR RCX, region_shift
}

/// Combined G1 `aastore` screen using baked [`G1EdgeFilterGeom`].
///
/// Entry: `RAX = holder` (non-null), `RDX = value`. Clobbers `RCX, R10, R11`
/// and flags; `RAX` and `RDX` survive on every exit. Falling off the end is
/// the barrier-free store (null value, same region, young holder).
///
/// ```text
///   cmp byte [pre], 0 ; jne decline
///   test rdx, rdx ; jz plain
///   mov rcx, rdx ; xor rcx, rax ; shr rcx, region_shift ; jz plain
///   mov r11, arena_base ; mov r10, rax ; sub r10, r11      ; R10 = holder offset
///   mov r11, r10 ; shr r11, region_shift ; cmp r11, count ; jae cross
///   imul r11, r11, stride ; mov rcx, regions
///   movzx r11d, byte [r11 + rcx + type_offset] ; cmp r11d, young_max ; ja cross
/// plain:
/// ```
///
/// The same-region test needs no `arena_base` when the base is
/// region-aligned: `(h - b) >> s == (h >> s) - (b >> s)` (mod `2^(64-s)`)
/// for every `h`, so `((h - b) ^ (v - b)) >> s == 0` exactly when
/// `(h ^ v) >> s == 0` -- in or out of the arena, the decision the offset
/// form made. An unaligned base keeps the offset form. The young-holder test
/// is [`G1OwnedYoung`]'s (no young test without one: the cross edge is taken
/// directly). When a young table is present, a holder outside the arena fails
/// its index bound to `decline` (`jit_aastore`) so every path reaching `cross`
/// already proved `holder - arena_base < regions_len`.
pub(crate) fn g1_aastore_screen_with_geom(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
) -> G1AastoreScreen {
    g1_aastore_screen_with_geom_opts(plan, g, here, false, false)
}

/// [`g1_aastore_screen_with_geom`] with known non-null `value` eliding `TEST RDX, RDX`.
pub(crate) fn g1_aastore_screen_with_geom_for_value(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    value_non_null: bool,
) -> G1AastoreScreen {
    g1_aastore_screen_with_geom_opts(plan, g, here, value_non_null, false)
}

/// [`g1_aastore_screen_with_geom`] with compile-time value nullness facts:
/// `value_known_non_null` omits `TEST RDX, RDX; JZ plain`; `value_known_null`
/// emits only the SATB pre-gate check.
pub(crate) fn g1_aastore_screen_with_geom_opts(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    value_known_non_null: bool,
    value_known_null: bool,
) -> G1AastoreScreen {
    g1_aastore_screen_with_young_opts(
        plan,
        g,
        here,
        g1_owned_young(g),
        value_known_non_null,
        value_known_null,
    )
}

/// Post-write-only G1 `aastore` screen result: `plain` edges jump to `done`
/// (null, same-region, or young holder), while fallthrough is `cross`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct G1AastorePostScreen {
    pub(crate) bytes: Vec<u8>,
    pub(crate) plain: Vec<usize>,
    pub(crate) holder_in_r10: bool,
}

/// [`g1_aastore_screen_with_geom`] with the young table given (tests).
pub(crate) fn g1_aastore_screen_with_young(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    young: Option<G1OwnedYoung>,
) -> G1AastoreScreen {
    g1_aastore_screen_with_young_opts(plan, g, here, young, false, false)
}

/// Post-write-only twin of [`g1_aastore_screen_with_geom`] (SATB pre-gate and
/// element store already ran): `plain` jumps to `done`, cross falls through.
/// The young-holder check runs on miss inside [`g1_edge_filter_hit_bytes_rip`] /
/// [`g1_edge_filter_hit_bytes_from_offsets`] so repeated old-to-old stores skip
/// the region-table lookup.
pub(crate) fn g1_aastore_post_screen_with_geom(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
) -> G1AastorePostScreen {
    let (screen, plain) = g1_aastore_screen_with_young_impl(plan, g, here, None, true, false, false);
    G1AastorePostScreen {
        bytes: screen.bytes,
        plain,
        holder_in_r10: screen.holder_in_r10,
    }
}

/// Inner implementation for [`g1_aastore_screen_with_geom`] and tests.
pub(crate) fn g1_aastore_screen_with_young_opt(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    young: Option<G1OwnedYoung>,
    value_non_null: bool,
) -> G1AastoreScreen {
    g1_aastore_screen_with_young_opts(plan, g, here, young, value_non_null, false)
}

/// [`g1_aastore_screen_with_young`] with compile-time value nullness facts.
pub(crate) fn g1_aastore_screen_with_young_opts(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    young: Option<G1OwnedYoung>,
    value_known_non_null: bool,
    value_known_null: bool,
) -> G1AastoreScreen {
    let (screen, _) = g1_aastore_screen_with_young_impl(
        plan,
        g,
        here,
        young,
        false,
        value_known_non_null,
        value_known_null,
    );
    screen
}

/// `post_only` skips the SATB pre-gate and turns the cross edge into a
/// fallthrough (the nullness facts are only honoured when `!post_only`).
fn g1_aastore_screen_with_young_impl(
    plan: crate::x64::G1AastorePlan,
    g: &G1EdgeFilterGeom,
    here: usize,
    young: Option<G1OwnedYoung>,
    post_only: bool,
    value_known_non_null: bool,
    value_known_null: bool,
) -> (G1AastoreScreen, Vec<usize>) {
    let mut b: Vec<u8> = Vec::with_capacity(128);
    let mut decline: Vec<usize> = Vec::new();
    let mut cross: Vec<usize> = Vec::new();
    if !post_only {
        if let Some(disp) = rip_disp32(here + b.len(), 7, plan.pre) {
            b.extend_from_slice(&[0x80, 0x3D]); // CMP BYTE [RIP + disp32], 0
            b.extend_from_slice(&disp.to_le_bytes());
            b.push(0x00);
        } else {
            mov_r11(&mut b, plan.pre);
            b.extend_from_slice(&[0x41, 0x80, 0x3B, 0x00]); // CMP BYTE [R11], 0
        }
        decline.push(jcc(&mut b, 0x85)); // JNE -> decline
    }
    if value_known_null && !post_only {
        return (
            G1AastoreScreen {
                bytes: b,
                decline,
                cross,
                holder_in_r10: false,
                holder_proven_in_regions: false,
            },
            Vec::new(),
        );
    }
    let mut plain = Vec::new();
    let aligned = g1_arena_is_region_aligned(g);
    let holder_in_r10 = young.is_some() || !aligned;
    let holder_proven_in_regions;
    if let Some(y) = young
        .filter(|y| !post_only && y.stride == 1 && y.type_offset == 0)
    {
        // Check dense young-holder table first: in young-allocating loops most
        // stores target a freshly allocated young array whose elements live in
        // another young region, so testing the holder's region byte once skips
        // null, same-region, and cross-region checks on the hot path.
        mov_r11(&mut b, g.arena_base);
        b.extend_from_slice(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
        b.extend_from_slice(&[0x4D, 0x29, 0xDA]); // SUB R10, R11 (holder - base)
        b.extend_from_slice(&[0x4D, 0x89, 0xD3]); // MOV R11, R10
        b.extend_from_slice(&[0x49, 0xC1, 0xEB, g.region_shift]); // SHR R11, region_shift
        b.extend_from_slice(&[0x49, 0x81, 0xFB]); // CMP R11, imm32 (region count)
        b.extend_from_slice(&y.count.to_le_bytes());
        let non_young = jcc(&mut b, 0x83); // JAE -> non_young (outside regions)
        b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (dense u8 region_types)
        b.extend_from_slice(&(y.regions as u64).to_le_bytes()); // Cast: an address
        // CMP BYTE [RCX + R11], imm8 (REX.X 80 /7 SIB=[RCX+R11])
        b.extend_from_slice(&[0x42, 0x80, 0x3C, 0x19, y.young_max]);
        plain.push(jcc(&mut b, 0x86)); // JBE -> plain (young holder)
        let non_young_at = b.len();
        patch_rel32(&mut b, non_young, non_young_at);
        if !value_known_non_null {
            b.extend_from_slice(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
            plain.push(jcc(&mut b, 0x84)); // JZ -> plain
        }
        if aligned {
            g1_emit_aligned_same_region_check(&mut b, g.region_shift);
        } else {
            mov_r11(&mut b, g.arena_base);
            b.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
            b.extend_from_slice(&[0x4C, 0x29, 0xD9]); // SUB RCX, R11 (value - base)
            b.extend_from_slice(&[0x4C, 0x31, 0xD1]); // XOR RCX, R10
            b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
        }
        cross.push(jcc(&mut b, 0x85)); // JNZ -> cross
        holder_proven_in_regions = false;
    } else {
        if !value_known_non_null || post_only {
            b.extend_from_slice(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
            plain.push(jcc(&mut b, 0x84)); // JZ -> plain
        }
        if aligned {
            g1_emit_aligned_same_region_check(&mut b, g.region_shift);
            if young.is_some() || post_only {
                plain.push(jcc(&mut b, 0x84)); // JZ -> plain
            }
            if young.is_some() {
                mov_r11(&mut b, g.arena_base);
                b.extend_from_slice(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
                b.extend_from_slice(&[0x4D, 0x29, 0xDA]); // SUB R10, R11 (holder - base)
            }
        } else {
            mov_r11(&mut b, g.arena_base);
            b.extend_from_slice(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
            b.extend_from_slice(&[0x4D, 0x29, 0xDA]); // SUB R10, R11 (holder - base)
            b.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
            b.extend_from_slice(&[0x4C, 0x29, 0xD9]); // SUB RCX, R11 (value - base)
            b.extend_from_slice(&[0x4C, 0x31, 0xD1]); // XOR RCX, R10
            b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
            if young.is_some() || post_only {
                plain.push(jcc(&mut b, 0x84)); // JZ -> plain
            }
        }
        holder_proven_in_regions = match young {
            Some(y) => {
                b.extend_from_slice(&[0x4D, 0x89, 0xD3]); // MOV R11, R10
                b.extend_from_slice(&[0x49, 0xC1, 0xEB, g.region_shift]); // SHR R11, region_shift
                b.extend_from_slice(&[0x49, 0x81, 0xFB]); // CMP R11, imm32 (region count)
                b.extend_from_slice(&y.count.to_le_bytes());
                decline.push(jcc(&mut b, 0x83)); // JAE -> decline (outside the regions)
                if y.stride == 1 && y.type_offset == 0 {
                    b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
                    b.extend_from_slice(&(y.regions as u64).to_le_bytes()); // Cast: an address
                    b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x1C, 0x0B]); // MOVZX R11D, byte [R11 + RCX]
                } else {
                    let sib_scale = match y.stride {
                        1 => Some(0x19u8),
                        2 => Some(0x59u8),
                        4 => Some(0x99u8),
                        8 => Some(0xD9u8),
                        _ => None,
                    };
                    if sib_scale.is_none() {
                        if y.stride > 8 && (y.stride as u32).is_power_of_two() {
                            b.extend_from_slice(&[0x49, 0xC1, 0xE3, y.stride.trailing_zeros() as u8]); // SHL R11, imm8
                        } else {
                            b.extend_from_slice(&[0x4D, 0x69, 0xDB]); // IMUL R11, R11, imm32 (stride)
                            b.extend_from_slice(&y.stride.to_le_bytes());
                        }
                    }
                    b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
                    b.extend_from_slice(&(y.regions as u64).to_le_bytes()); // Cast: an address
                    if let Some(sib) = sib_scale {
                        // MOVZX R11D, byte [RCX + R11*scale + disp32]
                        b.extend_from_slice(&[0x46, 0x0F, 0xB6, 0x9C, sib]);
                    } else {
                        // MOVZX R11D, byte [R11 + RCX + disp32]
                        b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x9C, 0x0B]);
                    }
                    b.extend_from_slice(&y.type_offset.to_le_bytes());
                }
                b.extend_from_slice(&[0x41, 0x83, 0xFB, y.young_max]); // CMP R11D, imm8
                cross.push(jcc(&mut b, 0x87)); // JA -> cross (not young; holder in regions)
                if post_only {
                    plain.push(jmp(&mut b)); // JMP -> done (young holder)
                }
                true
            }
            None => {
                if !post_only {
                    cross.push(jcc(&mut b, 0x85)); // JNZ -> cross
                }
                false
            }
        };
    }
    let end = b.len();
    if post_only {
        for c in cross.drain(..) {
            patch_rel32(&mut b, c, end);
        }
        return (
            G1AastoreScreen {
                bytes: b,
                decline,
                cross: Vec::new(),
                holder_in_r10,
                holder_proven_in_regions,
            },
            plain,
        );
    }
    for p in plain {
        patch_rel32(&mut b, p, end);
    }
    (
        G1AastoreScreen {
            bytes: b,
            decline,
            cross,
            holder_in_r10,
            holder_proven_in_regions,
        },
        Vec::new(),
    )
}

/// The filter's bytes, for `RAX = holder` (an object start, non-null) and
/// `RDX = value`, after the caller's same-region / null screens sent the store
/// to its barrier. Writes `RAX, RCX, RDX, R10, R11` and the flags; reads
/// memory only.
pub(crate) fn g1_edge_filter_hit_bytes(g: &G1EdgeFilterGeom) -> (Vec<u8>, Vec<usize>) {
    g1_edge_filter_hit_bytes_impl(g, None, false, None, false)
}

/// [`g1_edge_filter_hit_bytes`] with the RIP-relative epoch-mirror load when
/// `here` is in reach: the cross edge of a screen that left `R10` unset, plus
/// a young-holder fallback on filter miss when published.
pub(crate) fn g1_edge_filter_hit_bytes_rip(
    g: &G1EdgeFilterGeom,
    here: usize,
) -> (Vec<u8>, Vec<usize>) {
    g1_edge_filter_hit_bytes_impl(g, Some(here), false, g1_owned_young(g), false)
}

/// [`g1_edge_filter_hit_bytes_rip`] when the inline fast-path screen already
/// proved the holder is not young, skipping the redundant second young check.
/// Returns `(bytes, misses, preserves_r10)`.
pub(crate) fn g1_edge_filter_hit_bytes_rip_old_proven(
    g: &G1EdgeFilterGeom,
    here: usize,
) -> (Vec<u8>, Vec<usize>, bool) {
    let (bytes, misses) = g1_edge_filter_hit_bytes_impl(g, Some(here), false, None, false);
    let preserves_r10 = (g.card_shift - g.block_grain_shift) <= 8;
    (bytes, misses, preserves_r10)
}

/// Offset-preserving twin of [`g1_edge_filter_hit_bytes`]: `R10` already holds
/// `holder - g.arena_base` from [`g1_aastore_screen_with_geom`], `RAX` the
/// holder and `RDX` the value, so `value - base` is `RDX - RAX + R10` with no
/// second `MOV R11, arena_base`; `here` enables RIP-relative epoch-mirror load
/// when in reach, plus a young-holder fallback on filter miss when published.
pub(crate) fn g1_edge_filter_hit_bytes_from_offsets(
    g: &G1EdgeFilterGeom,
    here: usize,
) -> (Vec<u8>, Vec<usize>) {
    g1_edge_filter_hit_bytes_impl(g, Some(here), true, g1_owned_young(g), false)
}

#[cfg(test)]
pub(crate) fn g1_edge_filter_hit_bytes_post_with_young(
    g: &G1EdgeFilterGeom,
    here: Option<usize>,
    holder_in_r10: bool,
    young: Option<G1OwnedYoung>,
) -> (Vec<u8>, Vec<usize>) {
    g1_edge_filter_hit_bytes_impl(g, here, holder_in_r10, young, false)
}

/// [`g1_edge_filter_hit_bytes_from_offsets`] when the screen already proved
/// `holder - g.arena_base < g.regions_len`, so only `value - g.arena_base` is
/// bounds-checked.
pub(crate) fn g1_edge_filter_hit_bytes_from_offsets_in_regions(
    g: &G1EdgeFilterGeom,
    here: usize,
) -> (Vec<u8>, Vec<usize>) {
    g1_edge_filter_hit_bytes_impl(g, Some(here), true, g1_owned_young(g), true)
}

fn g1_edge_filter_hit_bytes_impl(
    g: &G1EdgeFilterGeom,
    here: Option<usize>,
    holder_in_r10: bool,
    young: Option<G1OwnedYoung>,
    holder_proven_in_regions: bool,
) -> (Vec<u8>, Vec<usize>) {
    let mut b: Vec<u8> = Vec::with_capacity(160);
    let mut raw_misses: Vec<usize> = Vec::new();
    let mut card_misses: Vec<usize> = Vec::new();
    let mut src_misses: Vec<usize> = Vec::new();
    // RCX = holder - base, RDX = value - base.
    if holder_in_r10 {
        b.extend_from_slice(&[0x48, 0x29, 0xC2]); // SUB RDX, RAX (value - holder)
        b.extend_from_slice(&[0x4C, 0x01, 0xD2]); // ADD RDX, R10 (value - base)
        b.extend_from_slice(&[0x4C, 0x89, 0xD1]); // MOV RCX, R10
    } else {
        mov_r11(&mut b, g.arena_base);
        b.extend_from_slice(&[0x48, 0x89, 0xC1]); // MOV RCX, RAX
        b.extend_from_slice(&[0x4C, 0x29, 0xD9]); // SUB RCX, R11
        b.extend_from_slice(&[0x4C, 0x29, 0xDA]); // SUB RDX, R11
    }
    // Both inside the regions (unsigned: below the base wraps high). When the
    // screen already proved `holder` inside the regions, only `value` (`RDX`)
    // needs the range check; otherwise for a power-of-two span `(h | v) < L`
    // covers both in one compare.
    if holder_proven_in_regions {
        if let Ok(len32) = i32::try_from(g.regions_len) {
            b.extend_from_slice(&[0x48, 0x81, 0xFA]); // CMP RDX, imm32
            b.extend_from_slice(&len32.to_le_bytes());
            raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
        } else if g.regions_len.is_power_of_two() {
            let log2 = u8::try_from(g.regions_len.trailing_zeros()).unwrap_or(63);
            b.extend_from_slice(&[0x48, 0x89, 0xD0]); // MOV RAX, RDX
            b.extend_from_slice(&[0x48, 0xC1, 0xE8, log2]); // SHR RAX, log2
            raw_misses.push(jcc(&mut b, 0x85)); // JNZ -> miss
        } else {
            mov_r11(&mut b, g.regions_len);
            b.extend_from_slice(&[0x4C, 0x39, 0xDA]); // CMP RDX, R11
            raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
        }
    } else if g.regions_len.is_power_of_two() {
        b.extend_from_slice(&[0x48, 0x89, 0xC8]); // MOV RAX, RCX
        b.extend_from_slice(&[0x48, 0x09, 0xD0]); // OR RAX, RDX
        if let Ok(len32) = i32::try_from(g.regions_len) {
            b.extend_from_slice(&[0x48, 0x3D]); // CMP RAX, imm32
            b.extend_from_slice(&len32.to_le_bytes());
            raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
        } else {
            let log2 = u8::try_from(g.regions_len.trailing_zeros()).unwrap_or(63);
            b.extend_from_slice(&[0x48, 0xC1, 0xE8, log2]); // SHR RAX, log2
            raw_misses.push(jcc(&mut b, 0x85)); // JNZ -> miss
        }
    } else if let Ok(len32) = i32::try_from(g.regions_len) {
        b.extend_from_slice(&[0x48, 0x81, 0xF9]); // CMP RCX, imm32
        b.extend_from_slice(&len32.to_le_bytes());
        raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
        b.extend_from_slice(&[0x48, 0x81, 0xFA]); // CMP RDX, imm32
        b.extend_from_slice(&len32.to_le_bytes());
        raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
    } else {
        mov_r11(&mut b, g.regions_len);
        b.extend_from_slice(&[0x4C, 0x39, 0xD9]); // CMP RCX, R11
        raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
        b.extend_from_slice(&[0x4C, 0x39, 0xDA]); // CMP RDX, R11
        raw_misses.push(jcc(&mut b, 0x83)); // JAE -> miss
    }
    // EAX = the holder's block offset in its card (grain units), RCX = card.
    let card_mask: u32 = (1u32 << g.card_shift) - 1;
    b.extend_from_slice(&[0x89, 0xC8]); // MOV EAX, ECX
    b.push(0x25); // AND EAX, imm32
    b.extend_from_slice(&card_mask.to_le_bytes());
    b.extend_from_slice(&[0xC1, 0xE8, g.block_grain_shift]); // SHR EAX, grain
    b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.card_shift]); // SHR RCX, card_shift
                                                            // The card must already be dirty.
    mov_r11(&mut b, g.cards_base);
    let mut r11_base = g.cards_base;
    b.extend_from_slice(&[0x41, 0x80, 0x3C, 0x0B, g.card_dirty]); // CMP byte [R11+RCX], dirty
    card_misses.push(jcc(&mut b, 0x85)); // JNE -> miss
                                         // Its block offset must already be at or below the holder's (preserve RDX).
    // When grain fits in a byte (AL), compare [R11 + RCX (+ disp32)] against
    // AL directly so R10 is never clobbered. Reuse R11 = cards_base when in disp32.
    let byte_grain = (g.card_shift - g.block_grain_shift) <= 8;
    if let Ok(disp) = i32::try_from(g.starts_base as i128 - g.cards_base as i128) {
        if byte_grain {
            if disp == 0 {
                b.extend_from_slice(&[0x41, 0x38, 0x04, 0x0B]); // CMP byte [R11+RCX], AL
            } else {
                b.extend_from_slice(&[0x41, 0x38, 0x84, 0x0B]); // CMP byte [R11+RCX+disp32], AL
                b.extend_from_slice(&disp.to_le_bytes());
            }
        } else {
            if disp == 0 {
                b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x14, 0x0B]); // MOVZX R10D, byte [R11+RCX]
            } else {
                b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x94, 0x0B]); // MOVZX R10D, byte [R11+RCX+disp32]
                b.extend_from_slice(&disp.to_le_bytes());
            }
            b.extend_from_slice(&[0x41, 0x39, 0xC2]); // CMP R10D, EAX
        }
    } else {
        mov_r11(&mut b, g.starts_base);
        r11_base = g.starts_base;
        if byte_grain {
            b.extend_from_slice(&[0x41, 0x38, 0x04, 0x0B]); // CMP byte [R11+RCX], AL
        } else {
            b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x14, 0x0B]); // MOVZX R10D, byte [R11+RCX]
            b.extend_from_slice(&[0x41, 0x39, 0xC2]); // CMP R10D, EAX
        }
    }
    card_misses.push(jcc(&mut b, 0x87)); // JA -> miss (the barrier lowers it)
                                         // RDX = destination region, RCX = source region.
    b.extend_from_slice(&[0x48, 0xC1, 0xEA, g.region_shift]); // SHR RDX, region_shift
    let to_region = g.region_shift - g.card_shift;
    if to_region != 0 {
        b.extend_from_slice(&[0x48, 0xC1, 0xE9, to_region]); // SHR RCX, imm8
    }
    // RAX = epoch << 32 | (src + 1), the collector's `G1JitEdgeFilter::key`.
    if let Some(disp) = here.and_then(|h| rip_disp32(h + b.len(), 7, g.filter)) {
        b.extend_from_slice(&[0x48, 0x8B, 0x05]); // MOV RAX, [RIP + disp32]
        b.extend_from_slice(&disp.to_le_bytes());
    } else {
        b.extend_from_slice(&[0x48, 0xB8]); // MOV RAX, imm64
        b.extend_from_slice(&(g.filter as u64).to_le_bytes());
        b.extend_from_slice(&[0x48, 0x8B, 0x00]); // MOV RAX, [RAX] (the epoch mirror)
    }
    b.extend_from_slice(&[0x48, 0xC1, 0xE0, 0x20]); // SHL RAX, 32
    b.extend_from_slice(&[0x48, 0x8D, 0x44, 0x08, 0x01]); // LEA RAX, [RAX+RCX+1]
    if let Ok(entries_disp) = i32::try_from((g.entries as i128) - (r11_base as i128)) {
        // CMP RAX, qword [R11+RDX*8+entries_disp]
        b.extend_from_slice(&[0x49, 0x3B, 0x84, 0xD3]);
        b.extend_from_slice(&entries_disp.to_le_bytes());
    } else {
        mov_r11(&mut b, g.entries);
        b.extend_from_slice(&[0x49, 0x3B, 0x04, 0xD3]); // CMP RAX, [R11+RDX*8]
    }
    src_misses.push(jcc(&mut b, 0x85)); // JNE -> miss
    let mut miss: Vec<usize> = Vec::new();
    if let Some(y) = young {
        let hit_done = jmp(&mut b); // JMP -> end (filter hit)
        let mut young_entries: Vec<usize> = Vec::new();
        if !raw_misses.is_empty() {
            let raw_here = b.len();
            for m in raw_misses {
                patch_rel32(&mut b, m, raw_here);
            }
            b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
            if !card_misses.is_empty() && to_region != 0 {
                young_entries.push(jmp(&mut b));
            }
        }
        if !card_misses.is_empty() {
            let card_here = b.len();
            for m in card_misses {
                patch_rel32(&mut b, m, card_here);
            }
            if to_region != 0 {
                b.extend_from_slice(&[0x48, 0xC1, 0xE9, to_region]); // SHR RCX, to_region
            }
        }
        let young_here = b.len();
        for m in src_misses.into_iter().chain(young_entries) {
            patch_rel32(&mut b, m, young_here);
        }
        // Young-holder check runs only on edge-filter miss (`RCX = src_region`).
        b.extend_from_slice(&[0x48, 0x81, 0xF9]); // CMP RCX, imm32 (region count)
        b.extend_from_slice(&y.count.to_le_bytes());
        miss.push(jcc(&mut b, 0x83)); // JAE -> miss
        let sib_scale = match y.stride {
            1 => Some(0x0Bu8),
            2 => Some(0x4Bu8),
            4 => Some(0x8Bu8),
            8 => Some(0xCBu8),
            _ => None,
        };
        if sib_scale.is_none() {
            if y.stride > 8 && (y.stride as u32).is_power_of_two() {
                b.extend_from_slice(&[0x48, 0xC1, 0xE1, y.stride.trailing_zeros() as u8]); // SHL RCX, imm8
            } else {
                b.extend_from_slice(&[0x48, 0x69, 0xC9]); // IMUL RCX, RCX, imm32
                b.extend_from_slice(&y.stride.to_le_bytes());
            }
        }
        mov_r11(&mut b, y.regions);
        if let Some(sib) = sib_scale {
            // MOVZX R11D, byte [R11 + RCX*scale + disp32]
            b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x9C, sib]);
        } else {
            // MOVZX R11D, byte [R11 + RCX + disp32]
            b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x9C, 0x0B]);
        }
        b.extend_from_slice(&y.type_offset.to_le_bytes());
        b.extend_from_slice(&[0x41, 0x83, 0xFB, y.young_max]); // CMP R11D, imm8
        miss.push(jcc(&mut b, 0x87)); // JA -> miss (not young)
        let end = b.len();
        patch_rel32(&mut b, hit_done, end);
    } else {
        miss.extend(raw_misses);
        miss.extend(card_misses);
        miss.extend(src_misses);
    }
    (b, miss)
}

/// Emit `x32 = *(u8*)(*(usize*)(t + 0) + x * stride + type_offset)`, eliding
/// `IMUL` when `stride == 1` and `[x]` disp32 when `type_offset == 0`.
pub(crate) fn emit_g1_young_byte_load(
    b: &mut Vec<u8>,
    x: u8,
    t: u8,
    stride: i32,
    type_offset: i32,
) {
    let rex = |w: bool, r: u8, b_reg: u8| {
        0x40 | (u8::from(w) << 3) | (u8::from(r >= 8) << 2) | u8::from(b_reg >= 8)
    };
    let modrm = |m: u8, r: u8, rm: u8| (m << 6) | ((r & 7) << 3) | (rm & 7);
    if stride != 1 {
        b.extend_from_slice(&[rex(true, x, x), 0x69, modrm(3, x, x)]);
        b.extend_from_slice(&stride.to_le_bytes());
    }
    b.extend_from_slice(&[rex(true, x, t), 0x03, modrm(1, x, t), 0]); // ADD x, [t + 0]
    if x >= 8 {
        b.push(rex(false, x, x));
    }
    if stride == 1 && type_offset == 0 && (x & 7) != 4 {
        if (x & 7) != 5 {
            b.extend_from_slice(&[0x0F, 0xB6, modrm(0, x, x)]);
        } else {
            b.extend_from_slice(&[0x0F, 0xB6, modrm(1, x, x), 0]);
        }
    } else {
        b.extend_from_slice(&[0x0F, 0xB6, modrm(2, x, x)]);
        b.extend_from_slice(&type_offset.to_le_bytes());
    }
}

/// Combined young-holder skip + edge-filter hit check for `DeferredPutfieldTail::G1`,
/// consuming `RCX = holder - arena_base` and `R10 = value - arena_base`.
/// Clobbers `RCX, RDX, R8, R9, R10, R11`; preserves `RAX`.
/// Returns `(bytes, young_skips, misses)`.
pub(crate) fn g1_young_and_edge_filter_from_offsets(
    g: &G1EdgeFilterGeom,
    here: Option<usize>,
    young_override: Option<G1OwnedYoung>,
) -> (Vec<u8>, Vec<usize>, Vec<usize>) {
    let mut b: Vec<u8> = Vec::with_capacity(160);
    let mut skips: Vec<usize> = Vec::new();
    let mut miss: Vec<usize> = Vec::new();
    // Bounds check RCX (holder_off) and R10 (val_off) < regions_len.
    if let Ok(len32) = i32::try_from(g.regions_len) {
        b.extend_from_slice(&[0x48, 0x81, 0xF9]); // CMP RCX, imm32
        b.extend_from_slice(&len32.to_le_bytes());
        miss.push(jcc(&mut b, 0x83));
        b.extend_from_slice(&[0x49, 0x81, 0xFA]); // CMP R10, imm32
        b.extend_from_slice(&len32.to_le_bytes());
        miss.push(jcc(&mut b, 0x83));
    } else {
        mov_r11(&mut b, g.regions_len);
        b.extend_from_slice(&[0x4C, 0x39, 0xD9]); // CMP RCX, R11
        miss.push(jcc(&mut b, 0x83));
        b.extend_from_slice(&[0x4D, 0x39, 0xDA]); // CMP R10, R11
        miss.push(jcc(&mut b, 0x83));
    }
    // R8 = src_idx = RCX >> region_shift (reused by both young test and edge key).
    b.extend_from_slice(&[0x49, 0x89, 0xC8]); // MOV R8, RCX
    b.extend_from_slice(&[0x49, 0xC1, 0xE8, g.region_shift]); // SHR R8, region_shift
    let young = young_override.or_else(|| g1_owned_young(g));
    if let Some(y) = young {
        b.extend_from_slice(&[0x49, 0x81, 0xF8]); // CMP R8, imm32
        b.extend_from_slice(&y.count.to_le_bytes());
        let not_young = jcc(&mut b, 0x83); // JAE not_young
        if y.stride == 1 && y.type_offset == 0 {
            b.extend_from_slice(&[0x49, 0xB9]); // MOV R9, imm64 (regions)
            b.extend_from_slice(&(y.regions as u64).to_le_bytes());
            b.extend_from_slice(&[0x47, 0x0F, 0xB6, 0x0C, 0x01]); // MOVZX R9D, byte [R9 + R8]
        } else {
            b.extend_from_slice(&[0x4D, 0x89, 0xC1]); // MOV R9, R8
            b.extend_from_slice(&[0x4D, 0x69, 0xC9]); // IMUL R9, R9, stride
            b.extend_from_slice(&y.stride.to_le_bytes());
            mov_r11(&mut b, y.regions);
            b.extend_from_slice(&[0x47, 0x0F, 0xB6, 0x8C, 0x19]); // MOVZX R9D, byte [R9 + R11 + disp32]
            b.extend_from_slice(&y.type_offset.to_le_bytes());
        }
        b.extend_from_slice(&[0x41, 0x83, 0xF9, y.young_max]); // CMP R9D, imm8
        skips.push(jcc(&mut b, 0x86)); // JBE young_skip
        let after_young = b.len();
        patch_rel32(&mut b, not_young, after_young);
    }
    // RDX = dst_idx = R10 >> region_shift.
    b.extend_from_slice(&[0x4C, 0x89, 0xD2]); // MOV RDX, R10
    b.extend_from_slice(&[0x48, 0xC1, 0xEA, g.region_shift]); // SHR RDX, region_shift
    if let Some(disp) = here.and_then(|h| rip_disp32(h + b.len(), 7, g.filter)) {
        b.extend_from_slice(&[0x44, 0x8B, 0x0D]); // MOV R9D, [RIP + disp32]
        b.extend_from_slice(&disp.to_le_bytes());
    } else {
        b.extend_from_slice(&[0x49, 0xB9]); // MOV R9, imm64
        b.extend_from_slice(&(g.filter as u64).to_le_bytes());
        b.extend_from_slice(&[0x45, 0x8B, 0x09]); // MOV R9D, [R9]
    }
    b.extend_from_slice(&[0x49, 0xC1, 0xE1, 32]); // SHL R9, 32
    b.extend_from_slice(&[0x4D, 0x8D, 0x58, 0x01]); // LEA R11, [R8 + 1]
    b.extend_from_slice(&[0x4D, 0x09, 0xD9]); // OR R9, R11
    mov_r11(&mut b, g.entries);
    b.extend_from_slice(&[0x4D, 0x39, 0x0C, 0xD3]); // CMP [R11 + RDX*8], R9
    miss.push(jcc(&mut b, 0x85)); // JNE miss
    // Card dirty test: cards_base[RCX >> card_shift] == card_dirty.
    b.extend_from_slice(&[0x49, 0x89, 0xC8]); // MOV R8, RCX
    b.extend_from_slice(&[0x49, 0xC1, 0xE8, g.card_shift]); // SHR R8, card_shift
    b.extend_from_slice(&[0x49, 0xB9]); // MOV R9, imm64
    b.extend_from_slice(&(g.cards_base as u64).to_le_bytes());
    b.extend_from_slice(&[0x43, 0x80, 0x3C, 0x01, g.card_dirty]); // CMP byte [R9 + R8], card_dirty
    miss.push(jcc(&mut b, 0x85)); // JNE miss
    // Block-start table test: starts_base[RCX >> block_grain_shift] != 0.
    b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.block_grain_shift]); // SHR RCX, block_grain_shift
    b.extend_from_slice(&[0x49, 0xB9]); // MOV R9, imm64
    b.extend_from_slice(&(g.starts_base as u64).to_le_bytes());
    b.extend_from_slice(&[0x41, 0x80, 0x3C, 0x09, 0]); // CMP byte [R9 + RCX], 0
    miss.push(jcc(&mut b, 0x84)); // JE miss
    (b, skips, miss)
}

/// Post-barrier screen for G1 inline reference stores (`putRef` & `aastore`):
/// `test rdx` (unless `skip_null_check`), same-region XOR (`(rax ^ rdx) >> region_shift`
/// when `arena_base` is region-aligned), and optional inline young-holder `region_type`
/// screen. Entry: `RAX = holder`, `RDX = value`. Clobbers `RCX, R10, R11`, flags;
/// preserves `RAX` and `RDX` on all paths (`done` and `cross`).
pub(crate) struct G1PostScreen {
    pub(crate) bytes: Vec<u8>,
    pub(crate) done: Vec<usize>,
    pub(crate) cross: Vec<usize>,
}

pub(crate) static G1_OLD_SENTINEL: u8 = u8::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct G1YoungPtrPlan {
    pub(crate) arena_base: usize,
    pub(crate) region_shift: u8,
    pub(crate) count: i32,
    pub(crate) regions: usize,
    pub(crate) stride: i32,
    pub(crate) type_offset: i32,
    pub(crate) young_max: u8,
}

pub(crate) fn g1_young_ptr_plan(g: &G1EdgeFilterGeom) -> Option<G1YoungPtrPlan> {
    g1_young_ptr_plan_with(g, g1_owned_young(g))
}

pub(crate) fn g1_young_ptr_plan_with(
    g: &G1EdgeFilterGeom,
    young: Option<G1OwnedYoung>,
) -> Option<G1YoungPtrPlan> {
    if g.arena_base & ((1usize << g.region_shift) - 1) != 0 {
        return None;
    }
    let y = young?;
    (y.young_max < G1_OLD_SENTINEL).then_some(G1YoungPtrPlan {
        arena_base: g.arena_base,
        region_shift: g.region_shift,
        count: y.count,
        regions: y.regions,
        stride: y.stride,
        type_offset: y.type_offset,
        young_max: y.young_max,
    })
}

/// Compute `R11` = `&regions[region_idx(RAX)]` (or `&G1_OLD_SENTINEL` if outside arena).
/// Entry: `RAX = holder`. Clobbers `RCX, R10, R11`, flags; preserves `RAX` and `RDX`.
pub(crate) fn g1_young_ptr_r11_bytes(plan: G1YoungPtrPlan) -> Vec<u8> {
    let mut b: Vec<u8> = Vec::with_capacity(64);
    if plan.arena_base == 0 {
        b.extend_from_slice(&[0x49, 0x89, 0xC3]); // MOV R11, RAX
    } else {
        mov_r11(&mut b, plan.arena_base.wrapping_neg());
        b.extend_from_slice(&[0x49, 0x01, 0xC3]); // ADD R11, RAX
    }
    b.extend_from_slice(&[0x49, 0xC1, 0xEB, plan.region_shift]); // SHR R11, region_shift
    b.extend_from_slice(&[0x49, 0x81, 0xFB]); // CMP R11, imm32 (count)
    b.extend_from_slice(&plan.count.to_le_bytes());
    let out_of_arena = jcc(&mut b, 0x83); // JAE out_of_arena
    if plan.stride == 1 && plan.type_offset == 0 {
        b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
        b.extend_from_slice(&(plan.regions as u64).to_le_bytes());
        b.extend_from_slice(&[0x49, 0x01, 0xCB]); // ADD R11, RCX
    } else {
        b.extend_from_slice(&[0x4D, 0x69, 0xDB]); // IMUL R11, R11, stride
        b.extend_from_slice(&plan.stride.to_le_bytes());
        b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
        b.extend_from_slice(&(plan.regions as u64).to_le_bytes());
        b.extend_from_slice(&[0x4D, 0x8D, 0x9C, 0x0B]); // LEA R11, [R11 + RCX + disp32]
        b.extend_from_slice(&plan.type_offset.to_le_bytes());
    }
    b.extend_from_slice(&[0xEB, 10]); // JMP +10 over mov_r11(&G1_OLD_SENTINEL)
    let oob_pos = b.len();
    patch_rel32(&mut b, out_of_arena, oob_pos);
    mov_r11(&mut b, (&G1_OLD_SENTINEL as *const u8) as usize);
    b
}

pub(crate) fn g1_post_screen_bytes_young_cached(
    g: &G1EdgeFilterGeom,
    plan: G1YoungPtrPlan,
    skip_null_check: bool,
    populate_r11: bool,
) -> G1PostScreen {
    let mut b: Vec<u8> = Vec::with_capacity(96);
    if populate_r11 {
        b.extend_from_slice(&g1_young_ptr_r11_bytes(plan));
    }
    let mut done: Vec<usize> = Vec::new();
    let mut cross: Vec<usize> = Vec::new();
    // Test cached region_type pointer BEFORE null / same-region skips so young holders
    // exit in 2 instructions without computing the region XOR.
    b.extend_from_slice(&[0x41, 0x80, 0x3B, plan.young_max]); // CMP BYTE [R11], young_max
    done.push(jcc(&mut b, 0x86)); // JBE -> done
    if !skip_null_check {
        b.extend_from_slice(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
        done.push(jcc(&mut b, 0x84)); // JZ -> done
    }
    b.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
    b.extend_from_slice(&[0x48, 0x31, 0xC1]); // XOR RCX, RAX
    b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
    cross.push(jcc(&mut b, 0x85)); // JNZ -> cross (falls through to done on same region)
    G1PostScreen {
        bytes: b,
        done,
        cross,
    }
}

pub(crate) fn g1_post_screen_bytes(g: &G1EdgeFilterGeom, skip_null_check: bool) -> G1PostScreen {
    g1_post_screen_bytes_with_young(g, g1_owned_young(g), skip_null_check)
}

pub(crate) fn g1_post_screen_bytes_with_young(
    g: &G1EdgeFilterGeom,
    young: Option<G1OwnedYoung>,
    skip_null_check: bool,
) -> G1PostScreen {
    let mut b: Vec<u8> = Vec::with_capacity(96);
    let mut done: Vec<usize> = Vec::new();
    let mut cross: Vec<usize> = Vec::new();
    if !skip_null_check {
        b.extend_from_slice(&[0x48, 0x85, 0xD2]); // TEST RDX, RDX
        done.push(jcc(&mut b, 0x84)); // JZ -> done
    }
    let aligned = g.arena_base & ((1usize << g.region_shift) - 1) == 0;
    if aligned {
        b.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
        b.extend_from_slice(&[0x48, 0x31, 0xC1]); // XOR RCX, RAX
        b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
    } else {
        mov_r11(&mut b, g.arena_base);
        b.extend_from_slice(&[0x49, 0x89, 0xC2]); // MOV R10, RAX
        b.extend_from_slice(&[0x4D, 0x29, 0xDA]); // SUB R10, R11
        b.extend_from_slice(&[0x48, 0x89, 0xD1]); // MOV RCX, RDX
        b.extend_from_slice(&[0x4C, 0x29, 0xD9]); // SUB RCX, R11
        b.extend_from_slice(&[0x4C, 0x31, 0xD1]); // XOR RCX, R10
        b.extend_from_slice(&[0x48, 0xC1, 0xE9, g.region_shift]); // SHR RCX, region_shift
    }
    if let Some(y) = young {
        done.push(jcc(&mut b, 0x84)); // JZ -> same region: done
        if aligned {
            if g.arena_base == 0 {
                b.extend_from_slice(&[0x49, 0x89, 0xC3]); // MOV R11, RAX
            } else {
                mov_r11(&mut b, g.arena_base.wrapping_neg());
                b.extend_from_slice(&[0x49, 0x01, 0xC3]); // ADD R11, RAX
            }
        } else {
            b.extend_from_slice(&[0x4D, 0x89, 0xD3]); // MOV R11, R10
        }
        b.extend_from_slice(&[0x49, 0xC1, 0xEB, g.region_shift]); // SHR R11, region_shift
        b.extend_from_slice(&[0x49, 0x81, 0xFB]); // CMP R11, imm32 (count)
        b.extend_from_slice(&y.count.to_le_bytes());
        cross.push(jcc(&mut b, 0x83)); // JAE -> cross (outside arena)
        if y.stride == 1 && y.type_offset == 0 {
            b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
            b.extend_from_slice(&(y.regions as u64).to_le_bytes());
            // CMP BYTE [RCX + R11], y.young_max (REX.X for R11 index).
            b.extend_from_slice(&[0x42, 0x80, 0x3C, 0x19, y.young_max]);
        } else {
            b.extend_from_slice(&[0x4D, 0x69, 0xDB]); // IMUL R11, R11, stride
            b.extend_from_slice(&y.stride.to_le_bytes());
            b.extend_from_slice(&[0x48, 0xB9]); // MOV RCX, imm64 (regions)
            b.extend_from_slice(&(y.regions as u64).to_le_bytes());
            b.extend_from_slice(&[0x45, 0x0F, 0xB6, 0x9C, 0x0B]); // MOVZX R11D, byte [R11 + RCX + disp32]
            b.extend_from_slice(&y.type_offset.to_le_bytes());
            b.extend_from_slice(&[0x41, 0x83, 0xFB, y.young_max]); // CMP R11D, young_max
        }
        cross.push(jcc(&mut b, 0x87)); // JA -> cross (old holder)
    } else {
        cross.push(jcc(&mut b, 0x85)); // JNZ -> cross
    }
    G1PostScreen {
        bytes: b,
        done,
        cross,
    }
}

/// Executed bytes against a fake collector layout: 1 KiB regions, 512-byte
/// cards, a 4 KiB arena (4 regions, 8 cards).
#[cfg(all(test, target_arch = "x86_64"))]
mod jr21_vhcae_g1_edge_filter_tests;

#[cfg(all(test, target_arch = "x86_64"))]
mod w6_g1_aastore_screen_geom_tests;
