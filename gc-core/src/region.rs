// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! G1-style region-based garbage collector.
//!
//! Divides the heap into equal-sized regions (default 1 MB) that can be
//! independently classified as Eden, Survivor, Old, or Free. Collection
//! is incremental: young-gen regions are collected frequently with short
//! STW pauses, while old-gen regions are collected in mixed GCs guided
//! by concurrent marking liveness data.
//!
//! Key ideas from G1:
//! - **Region classification:** each region has a type (Eden, Survivor, Old, Humongous, Free)
//! - **Remembered sets (RSet):** per-region card sets tracking incoming cross-region references
//! - **Collection set (CSet):** the subset of regions to evacuate in a given GC pause
//! - **Mixed GC:** after concurrent marking, collect some old regions alongside young regions
//! - **Humongous objects:** objects larger than half a region span contiguous regions

use std::collections::{HashMap, HashSet};

use rustc_hash::FxHashMap;

use crate::heap::{
    array_data_size, ArrayElementType, ObjectHeader, ObjectKind, ARRAY_DATA_OFFSET, HEADER_SIZE,
    SLOT_SIZE,
};
use crate::mark_bitmap::MarkBitmap;

// ---------------------------------------------------------------------------
// Region configuration
// ---------------------------------------------------------------------------

/// Default region size: 1 MB
pub const DEFAULT_REGION_SIZE: usize = 1024 * 1024;

/// Minimum region size: 256 KB
pub const MIN_REGION_SIZE: usize = 256 * 1024;

/// Objects larger than this fraction of region size are humongous.
const HUMONGOUS_THRESHOLD_FRACTION: usize = 2; // 1/2 of region size

// ---------------------------------------------------------------------------
// Region types
// ---------------------------------------------------------------------------

/// Classification of a heap region.
///
/// # W3-A — why this is `repr(u8)` with fixed discriminants
///
/// [`crate::g1::G1Region`] stores its classification in an `AtomicU8`, because
/// an evacuation worker retypes a freshly-claimed region while its peers are
/// reading the type of that same region through a raw base pointer (see the
/// `region_type` accessor pair on `G1Region` for the full argument). The
/// encoding therefore has to exist, and it has to live in exactly one place so
/// that no second, divergent copy can be written. `repr(u8)` plus the explicit
/// discriminants below is that one place: the values are part of the atomic's
/// contract, so they are spelled out rather than left to declaration order, and
/// changing one is a deliberate act rather than a side effect of inserting a
/// variant.
///
/// The discriminants are never persisted and never cross a process boundary —
/// they exist only for the duration of one heap — so the only invariant that
/// matters is that [`RegionType::from_u8`] round-trips every value
/// [`RegionType::to_u8`] can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RegionType {
    /// Newly allocated objects go here.
    Eden = 0,
    /// Survived one young GC — one more collection before promotion to Old.
    Survivor = 1,
    /// Long-lived objects.
    Old = 2,
    /// Start of a humongous allocation (object > region_size/2).
    HumongousStart = 3,
    /// Continuation of a humongous allocation.
    HumongousContinuation = 4,
    /// Available for allocation.
    Free = 5,
}

/// W3-A — how many times [`RegionType::from_u8`] was handed a byte that is not
/// a discriminant and returned the fail-safe [`RegionType::Old`] instead.
///
/// Expected to be ZERO, and structurally unreachable: the only writer of the
/// byte is `G1Region::set_region_type`, which takes a `RegionType` and calls
/// `to_u8`, and an `AtomicU8` cannot tear. It is a counter rather than a
/// `debug_assert!` because every reader of this value sits inside a GC pause on
/// an evacuation worker, and an assertion there aborts the VM from a
/// `g1-evac-N` thread — a strictly worse bug than the one it would report (see
/// `PARALLEL_EVAC_UNALIGNED_CANDIDATE`'s note in `g1.rs` for the same argument
/// applied to a `make_forwarded` assert that really did abort).
///
/// Printed by `collector_decision_report`'s `[GC] g1 mark-residue:` line, which
/// is what makes "a counter, so it can be read" true rather than aspirational.
pub static REGION_TYPE_DECODE_FAILSAFE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The value of [`REGION_TYPE_DECODE_FAILSAFE`].
pub fn region_type_decode_failsafes() -> usize {
    REGION_TYPE_DECODE_FAILSAFE.load(std::sync::atomic::Ordering::Relaxed)
}

impl RegionType {
    /// Every variant, in discriminant order.
    ///
    /// Kept beside [`Self::from_u8`] because the two have to agree, and used by
    /// the round-trip test below that checks they do.
    pub const ALL: [RegionType; 6] = [
        RegionType::Eden,
        RegionType::Survivor,
        RegionType::Old,
        RegionType::HumongousStart,
        RegionType::HumongousContinuation,
        RegionType::Free,
    ];

    /// This classification's stored byte.
    #[inline]
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// The classification a stored byte names.
    ///
    /// # What the fail-safe arm costs, measured
    ///
    /// The `fetch_add` is a side effect in the wildcard arm, and a side effect
    /// is what stops LLVM folding the decode into the caller's comparison. This
    /// is not a guess; it is the emitted x86-64 for
    /// `r.region_type() == RegionType::Free` with and without it:
    ///
    /// ```text
    ///   with the counter          without it              plain field (pre-W3-A)
    ///   movzbl 8(%rcx), %eax      movzbl 8(%rcx), %eax     cmpb $5, 8(%rcx)
    ///   cmpb   $6, %al            cmpb   $5, %al           sete %al
    ///   jb     .LBB0_2            sete   %al
    ///   cmpb   $5, %al
    ///   sete   %al
    /// ```
    ///
    /// So: **two instructions and one statically-predictable, never-taken
    /// branch per read**, on top of the one extra `movzbl` that the atomic
    /// itself costs (an atomic load cannot be folded into a `cmp`'s memory
    /// operand the way a plain field read can). That is the entire throughput
    /// price of W3-A on the read side, and it is paid at
    /// `classify_candidate_header_view`, which runs once per CSet-bound
    /// reference on the default young path.
    ///
    /// It is kept anyway, for two reasons. The counter has a READER —
    /// `collector_decision_report`'s `[GC] g1 mark-residue:` line — so the
    /// "prefer a counter to an assertion" argument is actually honoured rather
    /// than asserted. And five instructions against two is not a measurable
    /// difference on a screen that already does a shift, a bounds check, three
    /// tag validations and two header loads; the difference that WOULD have
    /// been measurable — an `Acquire` load instead of a plain one — turns out to
    /// be no difference at all on x86-64, where the two lower to the same
    /// `movzbl`. See `docs/feature-designs/concurrent-gc-maturation.md`.
    ///
    /// The COMPILE-time mistake this arm would otherwise be standing in for —
    /// a variant added to [`RegionType`] without an arm here — is caught by
    /// [`Self::every_variant_decodes`] instead, which is strictly better than
    /// catching it in production.
    ///
    /// # Why the fail-safe direction is `Old`
    ///
    /// `Free` is the dangerous answer: every screen in `g1.rs` treats a Free
    /// region as holding nothing, so a spurious `Free` makes
    /// `classify_candidate_header_view` return `HeaderVerdict::RegionFree` and
    /// the evacuator DROPS a live reference — the collector then frees the
    /// referent out from under a holder that still points at it. `Old` takes the
    /// `_` arm of that same match, which falls through to the base/cursor
    /// containment test and accepts the address if it is really there. A false
    /// accept is only the pre-screen behaviour; a false reject is a
    /// use-after-free. Same direction the rest of that file already chooses (see
    /// `candidate_header_is_plausible`'s note on `kept_unresolved_*`).
    #[inline]
    pub fn from_u8(raw: u8) -> Self {
        match raw {
            0 => RegionType::Eden,
            1 => RegionType::Survivor,
            2 => RegionType::Old,
            3 => RegionType::HumongousStart,
            4 => RegionType::HumongousContinuation,
            5 => RegionType::Free,
            _ => {
                REGION_TYPE_DECODE_FAILSAFE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                RegionType::Old
            }
        }
    }

    /// COMPILE-TIME TRIPWIRE for [`Self::from_u8`] and [`Self::ALL`].
    ///
    /// This match has no wildcard, so adding a variant to [`RegionType`] stops
    /// this file compiling (E0004, non-exhaustive patterns) until whoever added
    /// it comes here and reads the paragraph above. That is the check the
    /// discarded runtime counter was standing in for, moved to the only place
    /// it can be made total.
    ///
    /// It is never called on a hot path — `region_type_round_trip` below is its
    /// only caller — and it always returns `true`; the RETURN VALUE is not the
    /// point, the exhaustiveness of the match is.
    #[inline]
    pub const fn every_variant_decodes(self) -> bool {
        match self {
            RegionType::Eden
            | RegionType::Survivor
            | RegionType::Old
            | RegionType::HumongousStart
            | RegionType::HumongousContinuation
            | RegionType::Free => true,
        }
    }
}

#[cfg(test)]
mod region_type_codec_tests;
// ---------------------------------------------------------------------------
// Remembered set
// ---------------------------------------------------------------------------

/// G1AUD-5 (defect G1-8) — the generation stamp that means "never prune this
/// entry on age".
///
/// [`RememberedSet::add_reference`] — the generation-less entry point kept for
/// callers that have no collector generation to hand (the deprecated
/// [`RegionHeap`] prototype and the unit tests) — records this value. It is
/// strictly greater than any real generation, so the staleness test in
/// [`RememberedSet::retain_sources_in_generation`] never drops such an entry.
/// That is the fail-safe direction: an un-stamped entry over-retains (the
/// source is re-walked) instead of under-scanning (a live cross-region edge
/// dropped, i.e. a use-after-free).
pub const RSET_GENERATION_PINNED: u64 = u64::MAX;

/// Per-region remembered set: tracks which other regions hold references into this one.
///
/// Stored as a map from source region index to the *generation* in which the
/// most recent edge from that source was recorded. This is a simplified
/// hash-map RSet — production G1 uses a multi-level structure (sparse → fine →
/// coarse) for space efficiency.
///
/// Round-9 gc CRIT-8 (post_write_barrier_rset hot path): `sources` lives
/// behind a `parking_lot::Mutex` so that `add_reference` takes `&self`
/// and can be called from the per-thread cache fast path in
/// `G1Collector::post_write_barrier_rset` without re-acquiring the
/// heap-wide `regions` mutex. The Vec backing the G1 regions is created
/// once with all entries and never reallocated, so a cached `*const
/// G1Region` (and therefore `*const RememberedSet`) is stable for the
/// lifetime of the mutator phase.
///
/// **G1AUD-5 (defect G1-8) — why the value is a generation, not a bool.**
/// The set used to be a bare `FxHashSet<usize>` whose only pruning was
/// `cleanup`'s "is the source Free *right now*" pass. A source that was
/// recycled and then re-typed into a live region is not Free at cleanup time,
/// so its entry survived — and every later pause re-walked that region
/// *wholesale* on behalf of an edge whose holder no longer exists, resurrecting
/// the referents of objects that died a cycle ago ("undead" entries). Stamping
/// each entry with the collector's reclassification generation lets both the
/// scan side and `cleanup` ask the sharper question — "was this source recycled
/// *since* the edge was recorded?" — which is exactly the condition that makes
/// the entry dead.
#[derive(Debug, Default)]
pub struct RememberedSet {
    /// `source_region_index -> generation in which the edge was recorded`.
    ///
    /// The generation is `G1Collector::rset_cache_epoch`, which is bumped
    /// (Release, under the regions lock) at the start of every phase that can
    /// recycle or re-type a region. Comparing it against the source region's
    /// `recycled_in_generation` answers "has the source been reset since?".
    ///
    /// `parking_lot::Mutex` is uncontended-fast and lets the write
    /// barrier mutate via `&self`. The RSet for any given target
    /// region is only contended when many mutator threads
    /// simultaneously store cross-region refs whose target happens to
    /// land in that one region — a low-frequency case compared with
    /// per-thread same-region successive stores (handled by the
    /// caller's TLS pointer cache without touching this mutex at all).
    sources: parking_lot::Mutex<FxHashMap<usize, u64>>,
    /// COARSENED (audit §9 item 5): this rset gave up naming individual source
    /// regions because it exceeded [`rset_source_cap`], and now means "any
    /// region could hold an edge into me". The scan side must then treat every
    /// plausible source as a source.
    ///
    /// # What is and is not bounded here
    ///
    /// This rset is REGION-granular, not card-granular: an entry is a source
    /// region index, so one rset can never hold more entries than the heap has
    /// regions no matter how many stores a mutator makes. The audit item's
    /// "unbounded until the next cleanup" is therefore not quite the shape of
    /// the problem — a burst of cross-region stores into one region is bounded
    /// by `region_count` on its own.
    ///
    /// What is genuinely unbounded is the TOTAL, across the heap: every region
    /// may name every other, so the whole remembered set is O(regions^2). At
    /// the 256 MiB default (256 regions of 1 MiB) that ceiling is ~1 MiB of
    /// metadata and nobody would notice. At a 32 GiB heap it is 32768 regions,
    /// and the same ceiling is ~17 GiB — larger than the heap it describes.
    /// Coarsening is what turns that quadratic into O(regions * cap).
    ///
    /// Coarsening is one-way for the life of the region's contents: it clears
    /// on [`Self::clear`], which `G1Region::reset` calls when the region is
    /// recycled. Recovering precision without a reset would mean rebuilding the
    /// exact source set, and the module already refuses to expose that (see
    /// `retain_sources`) because a dropped live entry is a use-after-free.
    coarsened: std::sync::atomic::AtomicBool,
}

/// Maximum number of distinct source regions one remembered set will name
/// before coarsening (audit §9 item 5).
///
/// `CRATONVM_G1_RSET_SOURCE_CAP=<n>`; `0` disables coarsening entirely, which
/// restores the previous unbounded-in-total behaviour and is there for
/// bisecting a suspected coarsening regression, not for production.
///
/// The default is chosen for the shape of the cost, not from a measurement:
/// coarsening trades metadata for scan time (a coarsened target makes the next
/// pause walk every plausible source region wholesale), so it should be rare
/// enough never to fire on a heap whose region count is small — where the
/// quadratic ceiling is harmless anyway — and firm enough to matter on one
/// where it is not. 512 leaves the 256-region default heap unable to reach the
/// cap at all, and caps a 32768-region heap at ~256 MiB of rset instead of
/// ~17 GiB.
pub fn rset_source_cap() -> usize {
    use std::sync::OnceLock;
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(
        || match None::<String> {
            Some(v) => v.trim().parse::<usize>().unwrap_or(512),
            None => 512,
        },
    )
}

impl RememberedSet {
    /// Record that `source_region` has a reference into this region, without a
    /// generation stamp.
    ///
    /// The entry is stamped [`RSET_GENERATION_PINNED`] and is therefore never
    /// pruned on age. Collector paths should call
    /// [`Self::add_reference_in_generation`] instead; this remains for the
    /// deprecated [`RegionHeap`] prototype and for tests.
    pub fn add_reference(&self, source_region: usize) {
        self.add_reference_in_generation(source_region, RSET_GENERATION_PINNED);
    }

    /// G1AUD-5 — record that `source_region` has a reference into this region,
    /// stamped with the collector reclassification `generation` in which the
    /// store happened.
    ///
    /// Re-recording an existing source keeps the NEWER stamp: an edge written
    /// after the source was recycled is the live one, and the older stamp
    /// describes a holder that no longer exists.
    pub fn add_reference_in_generation(&self, source_region: usize, generation: u64) {
        self.add_reference_in_generation_within(source_region, generation, rset_source_cap());
    }

    /// [`Self::add_reference_in_generation`] with the coarsening cap as a
    /// PARAMETER rather than a process-global.
    ///
    /// Split out for the same reason the CSet verifier's budget was: the cap
    /// reader is a `OnceLock` over an environment variable, so a test cannot
    /// vary it without publishing process-global state to every other test in
    /// the binary — the exact hazard that produced this crate's
    /// narrow-oop-geometry flake. Tests drive a small cap through here; nothing
    /// else should.
    pub fn add_reference_in_generation_within(
        &self,
        source_region: usize,
        generation: u64,
        cap: usize,
    ) {
        use std::sync::atomic::Ordering;
        if self.coarsened.load(Ordering::Acquire) {
            // Already means "everything"; recording more would only cost
            // memory to say the same thing.
            return;
        }
        let mut guard = self.sources.lock();
        if self.coarsened.load(Ordering::Relaxed) {
            return;
        }
        // G1AUD-9: ONE hash lookup, not two. This is the write barrier's slow
        // path — the one the per-thread edge memo misses — and its dominant
        // outcome is a HIT on an edge already recorded, which the previous
        // `contains_key` + `entry` pair hashed and probed twice.
        let len = guard.len();
        let mut coarsen = false;
        match guard.entry(source_region) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let slot = e.get_mut();
                *slot = (*slot).max(generation);
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                if cap != 0 && len >= cap {
                    coarsen = true;
                } else {
                    e.insert(generation);
                }
            }
        }
        if coarsen {
            // Coarsen: drop the precise set and let the scan side fall back to
            // walking every plausible source. Correctness is preserved because
            // the fallback is a SUPERSET of what was recorded — the entries
            // being dropped are all still covered, just not named.
            guard.clear();
            guard.shrink_to_fit();
            self.coarsened.store(true, Ordering::Release);
            crate::gc_metrics::record_g1_rset_coarsened();
        }
    }

    /// Give up naming individual sources (the state a capped rset reaches on
    /// its own). For a copy of a coarsened rset onto a relocated region.
    pub fn coarsen(&self) {
        let mut guard = self.sources.lock();
        guard.clear();
        guard.shrink_to_fit();
        self.coarsened
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Has this rset given up naming individual sources? See the field docs.
    pub fn is_coarsened(&self) -> bool {
        self.coarsened.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Clear the remembered set, including any coarsening.
    ///
    /// Clearing the coarsened flag here is what makes coarsening recoverable at
    /// all: `G1Region::reset` zero-fills the region and calls this, so nothing
    /// that could have held an edge survives, and the region starts naming
    /// sources precisely again.
    pub fn clear(&self) {
        let mut guard = self.sources.lock();
        guard.clear();
        self.coarsened
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// G1MAT-4 — drop every recorded source region for which `keep` returns
    /// false.
    ///
    /// The G1 remembered set is *additive*: `add_reference` is called by the
    /// mutator post-write barrier and by the collector's Phase-4 edge rebuild,
    /// and the only thing that ever removes entries is [`Self::clear`] on the
    /// TARGET region's own `reset()`. A source region that is later recycled
    /// therefore stays named in every rset it ever wrote into, forever. The
    /// scan side already ignores `Free` sources
    /// (`G1Collector::scan_source_region_for_cset_refs` returns early), so
    /// stale entries are not a soundness problem — but they grow without
    /// bound, and every young/mixed pause pays a lookup (and, once the source
    /// is recycled into a live type again, a full wholesale region walk that
    /// can resurrect dead objects' referents).
    ///
    /// This gives the collector a way to prune entries it can PROVE are dead.
    /// It deliberately does not expose a "rebuild from scratch" primitive:
    /// turning the over-approximate rset into an exact one requires proving
    /// the Phase-4 walk never truncates (it `break`s on a corrupt header, a
    /// humongous filler, and a straddling object), and a dropped live entry
    /// there is a use-after-free.
    pub fn retain_sources<F: FnMut(usize) -> bool>(&self, mut keep: F) {
        let mut guard = self.sources.lock();
        guard.retain(|&s, _| keep(s));
        Self::shrink_if_slack(&mut guard);
    }

    /// G1AUD-5 (defect G1-8) — generation-aware variant of
    /// [`Self::retain_sources`]: `keep` receives the source region index AND
    /// the generation the edge was recorded in, so the caller can drop entries
    /// whose source has been recycled since.
    ///
    /// Dropping such an entry is sound for the same reason the Free-source
    /// prune is: `G1Region::reset` zero-fills the region and clears its own
    /// rset, so no object that could have held the edge survives. Any edge the
    /// re-typed region stores afterwards is re-recorded by the mutator
    /// post-write barrier (with the newer generation), and GC-internal edges
    /// are re-derived by the Phase-4 rebuild.
    pub fn retain_sources_in_generation<F: FnMut(usize, u64) -> bool>(&self, mut keep: F) {
        let mut guard = self.sources.lock();
        guard.retain(|&s, gen| keep(s, *gen));
        Self::shrink_if_slack(&mut guard);
    }

    /// LANE A — [`Self::retain_sources_in_generation`] and
    /// [`Self::sources_with_generations`] fused into ONE lock acquisition,
    /// returning the surviving source indices.
    ///
    /// # Why the fusion, and not just calling the two
    ///
    /// The scan side's shape is "snapshot every entry, decide which are dead,
    /// act on the live ones" and its criterion is the same one `cleanup`
    /// prunes with. Expressing that as `sources_with_generations()` followed by
    /// a later `retain_sources_in_generation` costs two acquisitions of this
    /// rset's mutex, two passes over the map, and — the part that actually
    /// shows up — an owned `Vec<(usize, u64)>` allocated per collection-set
    /// region per pause, of which only the `usize` half is ever used.
    ///
    /// The returned `Vec` is deliberately still owned: the caller
    /// (`G1Collector::live_rset_sources`) consults the REGION TABLE inside
    /// `keep`, and holding this mutex across the caller's own subsequent work
    /// would widen a lock the post-write barrier contends on.
    ///
    /// `keep` is called with `(source_region_index, recorded_generation)` and
    /// returns false for an entry to delete. A `false` here is a permanent
    /// judgement — see `G1Collector::lane_a_rset_prune_on_scan` for why the
    /// staleness test that drives it cannot un-fire.
    ///
    /// # WAVE 2 — this does not WRITE unless there is something to delete
    ///
    /// The wave-1 measurement that pushed `CRATONVM_G1_RSET_PRUNE_ON_SCAN` back
    /// to opt-in read as "the prune takes the write side of a lock the scan
    /// path only reads". There is no read side: `sources` is a plain
    /// `parking_lot::Mutex` and `sources_with_generations` takes it exclusively
    /// too. What the prune arm genuinely cost over the read arm was the
    /// WRITING — a `HashMap::retain` that dirties the table's control bytes and
    /// a `shrink_if_slack` that can reallocate and rehash — and it paid that on
    /// every scanned source whether or not a single entry was dead.
    ///
    /// The shape below removes exactly that. One pass over the map decides
    /// every entry and separates the dead ones; when none is dead — the
    /// overwhelmingly common case, because staleness is monotone and a source
    /// goes stale at most once in its life — the function returns having
    /// touched nothing but the two `Vec`s, and `dead` has not allocated at all
    /// (`Vec::new` does not). When some are dead they are removed by key, which
    /// is O(dead) rather than O(capacity).
    ///
    /// That makes the prune arm STRICTLY CHEAPER than the non-prune arm rather
    /// than strictly dearer: the non-prune arm calls
    /// [`Self::sources_with_generations`], which allocates a
    /// `Vec<(usize, u64)>` — twice the bytes, for a generation half the caller
    /// discards on the next line.
    ///
    /// "Gate the prune on a stale-fraction threshold" is what this is, with the
    /// threshold at its only defensible value. Any positive threshold means
    /// counting the stale entries first, and counting them is the whole pass;
    /// once the pass has run, deleting `n` entries costs `n` removals and
    /// declining to delete them costs the same pass again next pause, forever.
    /// So the threshold is "more than zero", and it is free to evaluate.
    pub fn retain_and_collect_sources<F: FnMut(usize, u64) -> bool>(
        &self,
        mut keep: F,
    ) -> Vec<usize> {
        let mut guard = self.sources.lock();
        let mut live = Vec::with_capacity(guard.len());
        // Not `with_capacity`: an empty `Vec` does not allocate, and "no entry
        // is stale" is the case this function is shaped around.
        let mut dead: Vec<usize> = Vec::new();
        for (&source, &generation) in guard.iter() {
            if keep(source, generation) {
                live.push(source);
            } else {
                dead.push(source);
            }
        }
        if dead.is_empty() {
            // Nothing to collect, so nothing is written. The map's control
            // bytes stay Shared in every core's cache and `shrink_if_slack` —
            // which reallocates and rehashes when it fires — is not consulted.
            return live;
        }
        for source in dead {
            guard.remove(&source);
        }
        Self::shrink_if_slack(&mut guard);
        live
    }

    /// Hand back the table an emptied-out remembered set is still holding.
    ///
    /// `HashMap::retain` never shrinks, so an Old region that accumulated
    /// thousands of sources over a mark cycle and then had nearly all of them
    /// pruned keeps the whole allocation for the life of the region — which,
    /// for an Old region, is until it is collected. That is the same "the total
    /// across the heap is what is unbounded" cost the coarsening cap exists to
    /// bound, arriving by a different door.
    ///
    /// The threshold is deliberately slack (a quarter full, and only above a
    /// floor where the allocation is worth reclaiming at all): `shrink_to_fit`
    /// reallocates and rehashes, and a set oscillating around the boundary
    /// would pay that on every pause.
    fn shrink_if_slack(guard: &mut FxHashMap<usize, u64>) {
        const SHRINK_FLOOR: usize = 64;
        if guard.capacity() >= SHRINK_FLOOR && guard.len() * 4 <= guard.capacity() {
            guard.shrink_to_fit();
        }
    }

    /// Is `source_region` named by this remembered set? O(1), and without the
    /// `Vec` [`Self::sources_with_generations`] allocates.
    ///
    /// A COARSENED rset answers `true` for every source, because that is what
    /// coarsening means — see the field docs. A caller that needs to tell
    /// "named precisely" from "named by coarsening" must ask
    /// [`Self::is_coarsened`] itself.
    pub fn names_source(&self, source_region: usize) -> bool {
        if self.coarsened.load(std::sync::atomic::Ordering::Acquire) {
            return true;
        }
        let guard = self.sources.lock();
        if self.coarsened.load(std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        guard.contains_key(&source_region)
    }

    /// Number of distinct source regions.
    pub fn source_count(&self) -> usize {
        self.sources.lock().len()
    }

    /// Snapshot the source region indices.
    ///
    /// Returns an owned `Vec` so the caller does not need to hold the
    /// internal mutex across iteration (and so the signature does not
    /// leak a `MutexGuard` lifetime).
    pub fn sources(&self) -> Vec<usize> {
        self.sources.lock().keys().copied().collect()
    }

    /// G1AUD-5 — snapshot of `(source_region_index, recorded_generation)`.
    ///
    /// The scan side uses this instead of [`Self::sources`] so it can skip a
    /// source that was recycled after the edge was recorded rather than walk it
    /// wholesale (defect G1-8, the "undead" entry).
    pub fn sources_with_generations(&self) -> Vec<(usize, u64)> {
        self.sources
            .lock()
            .iter()
            .map(|(&s, &gen)| (s, gen))
            .collect()
    }

    /// G1AUD-5 — the generation in which the newest edge from `source_region`
    /// was recorded, or `None` if this rset does not name that source.
    pub fn recorded_generation(&self, source_region: usize) -> Option<u64> {
        self.sources.lock().get(&source_region).copied()
    }
}

// ---------------------------------------------------------------------------
// Region descriptor
// ---------------------------------------------------------------------------

/// Metadata for a single heap region.
#[derive(Debug)]
pub struct Region {
    /// Region index (0-based).
    pub index: usize,
    /// Current type of this region.
    pub region_type: RegionType,
    /// Bump pointer: next free byte offset within this region.
    pub top: usize,
    /// Remembered set: incoming cross-region references.
    pub rset: RememberedSet,
    /// Number of live bytes (set during marking).
    pub live_bytes: usize,
    /// GC age: number of young GC cycles survived (for Survivor regions).
    pub age: u32,
}

impl Region {
    pub fn new(index: usize) -> Self {
        Self {
            index,
            region_type: RegionType::Free,
            top: 0,
            rset: RememberedSet::default(),
            live_bytes: 0,
            age: 0,
        }
    }

    /// Reset this region to Free state.
    fn reset(&mut self) {
        self.region_type = RegionType::Free;
        self.top = 0;
        self.rset.clear();
        self.live_bytes = 0;
        self.age = 0;
    }

    /// T5.5.4 — Estimate the CPU cost (nanoseconds) of evacuating this
    /// region during a G1 mixed GC.
    ///
    /// The evacuation work is dominated by copying live data to the
    /// destination region and updating references. On contemporary
    /// hardware copying roughly tracks 4 ns per live byte (≈250 MB/s
    /// effective, accounting for write-barrier overhead and reference
    /// rewriting per slot). That's the heuristic used here: no
    /// instrumentation feedback is available in-process, so the
    /// estimate is purely data-driven.
    ///
    /// Callers should treat the result as a relative ranking signal,
    /// not an absolute wall-clock prediction.
    pub fn estimated_evac_cost_ns(&self) -> u64 {
        const NS_PER_LIVE_BYTE: u64 = 4;
        (self.live_bytes as u64).saturating_mul(NS_PER_LIVE_BYTE)
    }

    /// T5.5.4 — Garbage bytes estimated for this region.
    ///
    /// Uses the bump pointer (`top`) as the upper-bound size of
    /// allocated data. `garbage = top - live_bytes`.
    pub fn garbage_bytes(&self) -> usize {
        self.top.saturating_sub(self.live_bytes)
    }
}

// ---------------------------------------------------------------------------
// G1-style region heap
// ---------------------------------------------------------------------------

/// G1-style region-based heap — UNUSED PROTOTYPE, do not wire up.
///
/// The heap is divided into `num_regions` equal-sized regions. Allocation
/// goes through a current allocation region (bump pointer). Collection
/// selects a collection set (CSet) and evacuates live objects.
///
/// G1CORE-11: this type has no production consumer (the real region-based
/// collector is `G1Collector` in `g1.rs`, reached through `VmHeap::G1`) and
/// its evacuation rewrites reference slots CONSERVATIVELY — any 8-byte word
/// that numerically equals a moved object's old address is rewritten, so an
/// integer field that happens to alias a heap address is silently corrupted.
/// It is kept only as reference material for its unit tests; it is not
/// re-exported from the crate root.
#[deprecated(
    note = "unused prototype with unsound conservative slot rewriting — use G1Collector (VmHeap::G1) instead"
)]
pub struct RegionHeap {
    /// Contiguous backing storage.
    data: Vec<u8>,
    /// Region size in bytes.
    region_size: usize,
    /// Total number of regions.
    num_regions: usize,
    /// Per-region metadata.
    regions: Vec<Region>,
    /// Current Eden allocation region index (None if none available).
    current_eden: Option<usize>,
    /// Total bytes allocated (across all regions).
    allocated_bytes: usize,
    /// Tenuring threshold: number of young GCs an object must survive.
    tenuring_threshold: u32,
    /// Mark bitmap for concurrent marking.
    pub bitmap: MarkBitmap,
}

#[allow(deprecated)] // G1CORE-11: the type itself is deprecated; its impl stays for the tests.
impl RegionHeap {
    /// Create a new region heap with the given total capacity and region size.
    pub fn new(total_capacity: usize, region_size: usize) -> Self {
        let region_size = region_size.max(MIN_REGION_SIZE);
        let num_regions = total_capacity / region_size;
        assert!(
            num_regions > 0,
            "capacity must accommodate at least one region"
        );

        let actual_capacity = num_regions * region_size;
        let data = vec![0u8; actual_capacity];
        let regions: Vec<Region> = (0..num_regions).map(Region::new).collect();

        let base_addr = data.as_ptr() as usize;
        let bitmap = MarkBitmap::new(base_addr, actual_capacity);

        Self {
            data,
            region_size,
            num_regions,
            regions,
            current_eden: None,
            allocated_bytes: 0,
            tenuring_threshold: 3,
            bitmap,
        }
    }

    /// Create with default region size.
    pub fn with_capacity(total_capacity: usize) -> Self {
        Self::new(total_capacity, DEFAULT_REGION_SIZE)
    }

    /// Get the base address of the backing storage.
    pub fn base_addr(&self) -> usize {
        self.data.as_ptr() as usize
    }

    /// Get the start address of a region.
    pub fn region_start(&self, region_index: usize) -> usize {
        self.base_addr() + region_index * self.region_size
    }

    /// Get the region index for an address.
    pub fn region_index_for(&self, addr: usize) -> Option<usize> {
        let base = self.base_addr();
        if addr < base {
            return None;
        }
        let offset = addr - base;
        let idx = offset / self.region_size;
        if idx < self.num_regions {
            Some(idx)
        } else {
            None
        }
    }

    /// Allocate an object in Eden.
    pub fn alloc_eden(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        // Humongous check
        if size > self.region_size / HUMONGOUS_THRESHOLD_FRACTION {
            return self.alloc_humongous(size, align);
        }

        // Try current Eden region
        if let Some(idx) = self.current_eden {
            if let Some(ptr) = self.bump_alloc_in(idx, size, align) {
                self.allocated_bytes += size;
                return Some(ptr);
            }
        }

        // Find a new Free region for Eden
        if let Some(idx) = self.find_free_region() {
            self.regions[idx].region_type = RegionType::Eden;
            self.current_eden = Some(idx);
            if let Some(ptr) = self.bump_alloc_in(idx, size, align) {
                self.allocated_bytes += size;
                return Some(ptr);
            }
        }

        None
    }

    /// Allocate a humongous object spanning multiple contiguous regions.
    fn alloc_humongous(&mut self, size: usize, align: usize) -> Option<*mut u8> {
        let regions_needed = size.div_ceil(self.region_size);

        // Find contiguous free regions
        let start = self.find_contiguous_free(regions_needed)?;

        // Mark them
        self.regions[start].region_type = RegionType::HumongousStart;
        for i in 1..regions_needed {
            self.regions[start + i].region_type = RegionType::HumongousContinuation;
        }

        let base = self.base_addr();
        let region_start_addr = base + start * self.region_size;
        let aligned_addr = (region_start_addr + align - 1) & !(align - 1);
        let ptr = aligned_addr as *mut u8;

        self.regions[start].top = size.min(self.region_size);
        for i in 1..regions_needed {
            let remaining = size - i * self.region_size;
            self.regions[start + i].top = remaining.min(self.region_size);
        }

        self.allocated_bytes += size;

        // Round-5 #14 — no per-allocation memset. Free regions are
        // already zeroed at two well-defined points:
        //   1. `RegionHeap::new()` — initial `vec![0u8; capacity]`.
        //   2. `evacuate()` — `write_bytes(.., 0, top)` on every region
        //      that returns to Free state at the end of a young/mixed GC.
        // Any byte handed out by an allocator path is therefore already
        // zero. The previous explicit `write_bytes` here was redundant
        // and costly for humongous objects (multi-MB zero pass twice).
        // Walkers skip `RegionType::HumongousContinuation` directly, preserving
        // payload intact across multi-region spans without synthetic fillers.

        Some(ptr)
    }

    /// Bump-allocate within a specific region.
    fn bump_alloc_in(&mut self, region_idx: usize, size: usize, align: usize) -> Option<*mut u8> {
        let region_start = self.region_start(region_idx);
        let current_addr = region_start + self.regions[region_idx].top;
        let aligned_addr = (current_addr + align - 1) & !(align - 1);
        let end = aligned_addr + size;
        let region_end = region_start + self.region_size;

        if end > region_end {
            return None;
        }

        self.regions[region_idx].top = end - region_start;
        let ptr = aligned_addr as *mut u8;
        // Round-5 #14 — no per-allocation memset. Region bytes are zero
        // at acquisition (see `alloc_humongous` for the full reasoning);
        // adding a per-bump zero on top of that was pure overhead. This
        // bump path is on the hot allocation critical section, so the
        // saved write back-pressure shows up immediately for short-lived
        // objects.
        Some(ptr)
    }

    /// Find the first free region.
    fn find_free_region(&self) -> Option<usize> {
        self.regions
            .iter()
            .position(|r| r.region_type == RegionType::Free)
    }

    /// Find `count` contiguous free regions.
    fn find_contiguous_free(&self, count: usize) -> Option<usize> {
        let mut run_start = 0;
        let mut run_len = 0;

        for i in 0..self.num_regions {
            if self.regions[i].region_type == RegionType::Free {
                if run_len == 0 {
                    run_start = i;
                }
                run_len += 1;
                if run_len >= count {
                    return Some(run_start);
                }
            } else {
                run_len = 0;
            }
        }
        None
    }

    /// Count regions by type.
    pub fn count_regions(&self, region_type: RegionType) -> usize {
        self.regions
            .iter()
            .filter(|r| r.region_type == region_type)
            .count()
    }

    /// Get the total number of regions.
    pub fn num_regions(&self) -> usize {
        self.num_regions
    }

    /// Get the region size.
    pub fn region_size(&self) -> usize {
        self.region_size
    }

    /// Total bytes allocated.
    pub fn allocated_bytes(&self) -> usize {
        self.allocated_bytes
    }

    /// Total heap capacity.
    pub fn capacity(&self) -> usize {
        self.data.len()
    }

    /// Check if an address is within the heap.
    pub fn contains(&self, addr: usize) -> bool {
        let base = self.base_addr();
        addr >= base && addr < base + self.data.len()
    }

    /// Get region metadata (read-only).
    pub fn region(&self, index: usize) -> &Region {
        &self.regions[index]
    }

    // -----------------------------------------------------------------------
    // Write barrier (cross-region reference tracking)
    // -----------------------------------------------------------------------

    /// Write barrier: track cross-region references.
    ///
    /// Called after storing a reference `target_addr` into an object in
    /// `source_addr`. If the reference crosses region boundaries, record it
    /// in the target region's remembered set.
    pub fn write_barrier(&mut self, source_addr: usize, target_addr: usize) {
        if let (Some(src_idx), Some(tgt_idx)) = (
            self.region_index_for(source_addr),
            self.region_index_for(target_addr),
        ) {
            if src_idx != tgt_idx {
                self.regions[tgt_idx].rset.add_reference(src_idx);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Young GC (evacuate Eden + Survivor regions)
    // -----------------------------------------------------------------------

    /// Select the collection set for a young GC.
    ///
    /// Returns indices of all Eden and Survivor regions.
    pub fn young_collection_set(&self) -> Vec<usize> {
        self.regions
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.region_type == RegionType::Eden || r.region_type == RegionType::Survivor
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Select the collection set for a mixed GC.
    ///
    /// Returns all young regions plus old regions sorted by garbage ratio
    /// (most garbage first), limited to `max_old_regions`.
    pub fn mixed_collection_set(&self, max_old_regions: usize) -> Vec<usize> {
        let mut cset = self.young_collection_set();

        // Sort old regions by garbage ratio (live_bytes ascending = most garbage first)
        let mut old_regions: Vec<(usize, usize)> = self
            .regions
            .iter()
            .enumerate()
            .filter(|(_, r)| r.region_type == RegionType::Old)
            .map(|(i, r)| (i, r.live_bytes))
            .collect();
        old_regions.sort_by_key(|(_, live)| *live);

        for (idx, _) in old_regions.into_iter().take(max_old_regions) {
            cset.push(idx);
        }

        cset
    }

    /// Evacuate live objects from the collection set.
    ///
    /// Walks objects in each CSet region, copies live objects to a Survivor or
    /// Old region, and returns a forwarding map (old_addr → new_addr).
    ///
    /// `roots` are updated in place. `is_live` is a closure that returns true
    /// if the object at the given address should be evacuated (e.g., marked in bitmap).
    /// For young GC, all objects in CSet are live if reachable from roots + RSets.
    pub fn evacuate<F>(
        &mut self,
        cset: &[usize],
        roots: &mut [usize],
        is_live: F,
    ) -> cratonvm_types::PointerMap
    where
        F: Fn(usize) -> bool,
    {
        let mut forwarding: cratonvm_types::PointerMap = cratonvm_types::PointerMap::default();
        let cset_set: HashSet<usize> = cset.iter().copied().collect();

        for &region_idx in cset {
            let region = &self.regions[region_idx];
            if region.top == 0 {
                continue;
            }
            let region_start = self.region_start(region_idx);
            let region_age = region.age;
            let was_old = region.region_type == RegionType::Old;
            let top = region.top;

            // Walk objects in this region
            let mut offset = 0usize;
            while offset < top {
                let obj_addr = region_start + offset;
                let header = unsafe { &*(obj_addr as *const ObjectHeader) };
                let obj_size = object_total_size(header);

                if obj_size < HEADER_SIZE || offset + obj_size > top {
                    break;
                }

                if is_live(obj_addr) {
                    // Decide destination: promote to Old if age >= threshold, else Survivor
                    let promote = was_old || region_age + 1 >= self.tenuring_threshold;
                    let dest_type = if promote {
                        RegionType::Old
                    } else {
                        RegionType::Survivor
                    };

                    if let Some(dest_ptr) = self.alloc_in_type_excluding(dest_type, obj_size, 8, &cset_set) {
                        let dest_addr = dest_ptr as usize;
                        // Round-5 #10 / round-7 #10: split the copy so the destination
                        // header is published with Release ordering AFTER the data
                        // area is in place. A concurrent scanner that observes the
                        // destination header during a bulk copy could otherwise see
                        // half-written payload data.
                        unsafe {
                            let word = cratonvm_types::HEADER_WORD_SIZE;
                            if obj_size > word {
                                std::ptr::copy_nonoverlapping(
                                    (obj_addr + word) as *const u8,
                                    dest_ptr.add(word),
                                    obj_size - word,
                                );
                            }
                            std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
                            // 2) Copy header fields: ObjectHeader is 16 bytes with
                            // class_id (ClassId) and mark_word (AtomicU32).
                            let src_hdr = obj_addr as *const ObjectHeader;
                            let dst_hdr = dest_ptr as *mut ObjectHeader;
                            (*dst_hdr).class_id = (*src_hdr).class_id;
                            let mark = (*src_hdr)
                                .mark_word
                                .load(std::sync::atomic::Ordering::Relaxed);
                            (*dst_hdr)
                                .mark_word
                                .store(mark, std::sync::atomic::Ordering::Relaxed);
                        }
                        forwarding.insert(obj_addr, dest_addr);
                    }
                    // If allocation fails (heap full), object is lost — in production
                    // this would trigger a full GC.
                }

                offset += obj_size;
            }
        }

        // Update roots
        for root in roots.iter_mut() {
            if let Some(&new_addr) = forwarding.get(root) {
                *root = new_addr;
            }
        }

        // Free evacuated regions
        for &region_idx in cset {
            if cset_set.contains(&region_idx) {
                let region_start = self.region_start(region_idx);
                let top = self.regions[region_idx].top;
                self.allocated_bytes = self.allocated_bytes.saturating_sub(top);
                // Zero the region
                unsafe {
                    std::ptr::write_bytes(region_start as *mut u8, 0, top);
                }
                self.regions[region_idx].reset();
            }
        }

        // Update current_eden if it was evacuated
        if let Some(eden) = self.current_eden {
            if cset_set.contains(&eden) {
                self.current_eden = None;
            }
        }

        forwarding
    }

    /// Allocate in a region of the given type, excluding specified regions (e.g. CSet).
    fn alloc_in_type_excluding(
        &mut self,
        target_type: RegionType,
        size: usize,
        align: usize,
        exclude: &HashSet<usize>,
    ) -> Option<*mut u8> {
        // Try existing regions of this type (excluding CSet regions)
        for i in 0..self.num_regions {
            if exclude.contains(&i) {
                continue;
            }
            if self.regions[i].region_type == target_type {
                if let Some(ptr) = self.bump_alloc_in(i, size, align) {
                    self.allocated_bytes += size;
                    return Some(ptr);
                }
            }
        }

        // Allocate a new free region (excluding CSet regions)
        for idx in 0..self.num_regions {
            if exclude.contains(&idx) {
                continue;
            }
            if self.regions[idx].region_type == RegionType::Free {
                self.regions[idx].region_type = target_type;
                if target_type == RegionType::Survivor {
                    self.regions[idx].age = 1;
                }
                if let Some(ptr) = self.bump_alloc_in(idx, size, align) {
                    self.allocated_bytes += size;
                    return Some(ptr);
                }
            }
        }

        None
    }

    /// Allocate in a region of the given type, finding or creating one.
    fn alloc_in_type(
        &mut self,
        target_type: RegionType,
        size: usize,
        align: usize,
    ) -> Option<*mut u8> {
        self.alloc_in_type_excluding(target_type, size, align, &HashSet::new())
    }

    // -----------------------------------------------------------------------
    // Concurrent marking support
    // -----------------------------------------------------------------------

    /// Mark all objects reachable from roots in the given regions.
    ///
    /// Returns the number of objects marked. Updates `live_bytes` on each region.
    pub fn mark_live_objects(&mut self, roots: &[usize]) -> usize {
        // gc-common w4-e: `&mut self` owns the bitmap, so the memset clear.
        self.bitmap.clear_exclusive();

        // Reset live bytes
        for r in &mut self.regions {
            r.live_bytes = 0;
        }

        let mut mark_stack: Vec<usize> = Vec::new();
        let mut marked = 0usize;

        // Mark roots
        for &root_addr in roots {
            if self.contains(root_addr) && self.bitmap.try_mark(root_addr) {
                mark_stack.push(root_addr);
                marked += 1;
            }
        }

        // Trace
        while let Some(obj_addr) = mark_stack.pop() {
            let header = unsafe { &*(obj_addr as *const ObjectHeader) };
            let obj_size = object_total_size(header);

            // Update region live bytes
            if let Some(ridx) = self.region_index_for(obj_addr) {
                self.regions[ridx].live_bytes += obj_size;
            }

            // Scan fields for references
            let refs = scan_object_refs(obj_addr, header);
            for ref_addr in refs {
                if self.contains(ref_addr) && self.bitmap.try_mark(ref_addr) {
                    mark_stack.push(ref_addr);
                    marked += 1;
                }
            }
        }

        marked
    }

    /// Returns true if enough regions are full to warrant a GC.
    pub fn needs_gc(&self, threshold_pct: u32) -> bool {
        let used_regions = self
            .regions
            .iter()
            .filter(|r| r.region_type != RegionType::Free)
            .count();
        let pct = (used_regions * 100) / self.num_regions.max(1);
        pct as u32 >= threshold_pct
    }

    /// Number of free regions remaining.
    pub fn free_region_count(&self) -> usize {
        self.count_regions(RegionType::Free)
    }

    /// Update Survivor region ages. Promote any that exceed threshold.
    pub fn age_survivor_regions(&mut self) {
        for r in &mut self.regions {
            if r.region_type == RegionType::Survivor {
                r.age += 1;
                if r.age >= self.tenuring_threshold {
                    r.region_type = RegionType::Old;
                }
            }
        }
    }

    /// Update interior references in all non-free regions using a forwarding map.
    pub fn update_references(&mut self, forwarding: &cratonvm_types::PointerMap) {
        if forwarding.is_empty() {
            return;
        }

        for region_idx in 0..self.num_regions {
            let rtype = self.regions[region_idx].region_type;
            if rtype == RegionType::Free || rtype == RegionType::HumongousContinuation {
                continue;
            }
            let region_start = self.region_start(region_idx);
            let top = self.regions[region_idx].top;

            if rtype == RegionType::HumongousStart {
                let obj_addr = region_start;
                let header = unsafe { &*(obj_addr as *const ObjectHeader) };
                let obj_size = object_total_size(header);
                if obj_size >= HEADER_SIZE {
                    update_object_refs(obj_addr, header, forwarding);
                }
                continue;
            }

            let mut offset = 0usize;
            while offset < top {
                let obj_addr = region_start + offset;
                let header = unsafe { &*(obj_addr as *const ObjectHeader) };
                let obj_size = object_total_size(header);

                if obj_size < HEADER_SIZE || offset + obj_size > top {
                    break;
                }

                // Update reference fields
                update_object_refs(obj_addr, header, forwarding);
                offset += obj_size;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Object helpers
// ---------------------------------------------------------------------------

/// Compute total object size from header.
///
/// Defensive corruption handling (gc-abort-cleanup, mirrors `gc.rs`): a corrupt /
/// implausible array header (e.g. a stale `array_length` so large that
/// `header + length * element_size` overflows `usize`) must NOT abort the whole
/// VM. This previously `.expect()`-panicked here, killing the process on a bad
/// header, whereas the non-moving sweep (`gen_heap.rs::gen_object_total_size`)
/// returns a `0` sentinel and lets its walker re-sync. Mirror that behavior: on
/// overflow, log a diagnostic and return `0`. `0 < HEADER_SIZE`, so every
/// caller's existing corruption guard treats it as a bad header and stops /
/// re-syncs the linear walk rather than advancing the cursor by 0 and spinning.
///
/// This does not mask genuine bugs silently — the corruption is logged — but it
/// converts a hard process abort into a recoverable / fail-safe path.
fn object_total_size(header: &ObjectHeader) -> usize {
    if header.kind() == ObjectKind::Array {
        match array_data_size(header.array_length() as usize, header.element_type()) {
            Ok(data) => ARRAY_DATA_OFFSET + data,
            Err(_) => {
                // Implausible array header — treat as corrupt. Return 0 so the
                // caller's `total_size < HEADER_SIZE` guard fires (matching the
                // non-moving sweep's re-sync contract) instead of panicking.
                tracing::warn!(
                    "region: implausible array_length {} (element_type={:?}) in object header — \
                     treating as corrupt; caller will skip/stop the walk",
                    header.array_length(),
                    header.element_type(),
                );
                0
            }
        }
    } else {
        // object_body_size() honours the per-object GC_FLAG_COMPACT bit: a
        // compact-layout instance stores its true body size (ref fields = 8B,
        // primitive fields = 16B, packed by declared field, NOT a uniform
        // num_slots*SLOT_SIZE) in the header's array_length. Using the plain
        // num_slots*SLOT_SIZE legacy formula unconditionally here OVER-sizes
        // every compact object (up to 8 bytes wasted per reference field),
        // which corrupted evacuation: evacuate_object()/its equivalent below
        // used this inflated size both to reserve destination space AND as
        // the copy_nonoverlapping() length, desyncing every subsequent
        // object's stride through the region from its actual body size.
        // Root-caused via the JavaPoet LineWrapper NPE
        // (CRATONVM-SPRING-GENUINE-BUGLIST): LineWrapper
        // mixes ref/primitive fields with its LAST field (nextFlush, a ref)
        // landing at a compact byte offset the legacy formula never accounted
        // for. Mirrors the already-correct gen_heap.rs::gen_object_total_size.
        crate::object_instance_size(header)
    }
}

/// Scan an object's reference fields, returning addresses of referenced objects.
fn scan_object_refs(obj_addr: usize, header: &ObjectHeader) -> Vec<usize> {
    let mut refs = Vec::new();
    let data_start = obj_addr + HEADER_SIZE;

    if header.kind() == ObjectKind::Array {
        if header.element_type() == ArrayElementType::Reference {
            let len = header.array_length() as usize;
            for i in 0..len {
                let slot_addr = data_start + i * 8;
                let ptr = unsafe { *(slot_addr as *const usize) };
                if ptr != 0 {
                    refs.push(ptr);
                }
            }
        }
    } else {
        let num_slots = header.num_slots() as usize;
        for i in 0..num_slots {
            let slot_addr = data_start + i * SLOT_SIZE;
            // Check if slot looks like a heap pointer (non-zero, aligned)
            // In practice, Value tags would be checked, but for GC scanning
            // we look at the raw bytes as potential references.
            let raw = unsafe { *(slot_addr as *const u64) };
            // Value::Object(Some(ref)) stores the pointer in the Value enum.
            // We use a simple heuristic: if the value has a reference tag,
            // extract the pointer. For simplicity, treat any aligned non-zero
            // value as a potential reference and let the bitmap filter.
            if raw != 0 && raw % 8 == 0 {
                refs.push(raw as usize);
            }
        }
    }

    refs
}

/// Update reference fields in an object using the forwarding map.
fn update_object_refs(
    obj_addr: usize,
    header: &ObjectHeader,
    forwarding: &cratonvm_types::PointerMap,
) {
    let data_start = obj_addr + HEADER_SIZE;

    if header.kind() == ObjectKind::Array {
        if header.element_type() == ArrayElementType::Reference {
            let len = header.array_length() as usize;
            for i in 0..len {
                let slot_addr = data_start + i * 8;
                let ptr = unsafe { *(slot_addr as *const usize) };
                if let Some(&new_ptr) = forwarding.get(&ptr) {
                    unsafe {
                        *(slot_addr as *mut usize) = new_ptr;
                    }
                }
            }
        }
    } else {
        let num_slots = header.num_slots() as usize;
        for i in 0..num_slots {
            let slot_addr = data_start + i * SLOT_SIZE;
            let raw = unsafe { *(slot_addr as *const usize) };
            if let Some(&new_ptr) = forwarding.get(&raw) {
                unsafe {
                    *(slot_addr as *mut usize) = new_ptr;
                }
            }
        }
    }
}

#[allow(deprecated)] // G1CORE-11
impl std::fmt::Debug for RegionHeap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegionHeap")
            .field("num_regions", &self.num_regions)
            .field("region_size", &self.region_size)
            .field("allocated_bytes", &self.allocated_bytes)
            .field("eden", &self.count_regions(RegionType::Eden))
            .field("survivor", &self.count_regions(RegionType::Survivor))
            .field("old", &self.count_regions(RegionType::Old))
            .field("free", &self.count_regions(RegionType::Free))
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(deprecated)] // G1CORE-11: tests exercise the deprecated prototype on purpose.
mod tests;

/// g1sz: `sources`, concatenated, as a sorted [`cratonvm_types::PointerMap`]
/// (the last pair of a repeated key kept, as `insert` in order would), built in
/// parallel by
/// collection-set region: count each chunk's pairs per region, scatter them
/// into one vector in region order (keys are object addresses, so region
/// order is key order), sort and deduplicate each region's run (a stable sort,
/// so a repeated key's pairs keep their input order), then close the gaps.
///
/// `run(jobs, job)` runs `job(i)` once for every `i` in `0..jobs`, on as many
/// threads as it likes. A key outside `[arena_base, arena_base + (regions <<
/// shift))` -- which no forward of a pause has -- falls back to the serial
/// [`cratonvm_types::PointerMap::from_pairs_sorted`], as does a small map.
///
/// g1ep3: several SOURCES, read where they lie, and the map's bucket index
/// filled on `run` too ([`cratonvm_types::PointerMap::from_sorted_unique_par`]).
/// The young pause used to append every worker's forward list to the
/// driver's first and the in-place compaction to flatten its plan chunks
/// into one vector: one serial copy of every pair (79-149 ms and 194-219 ms
/// of `G1epKeepRounds 10 -Xmx1g`), plus the serial index fill (215-228 ms).
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
pub fn sorted_pointer_map_by_region(
    sources: &[&[(usize, usize)]],
    arena_base: usize,
    region_shift: u32,
    regions: usize,
    threads: usize,
    run: &dyn Fn(usize, &(dyn Fn(usize) + Sync)),
    pool: Option<&Arc<cratonvm_types::pointer_map::SortedBufferPool>>,
) -> cratonvm_types::PointerMap {
    const SERIAL_BELOW: usize = 4096;
    let n: usize = sources.iter().map(|s| s.len()).sum();
    let threads = threads.max(1);
    if n < SERIAL_BELOW || threads == 1 || regions == 0 {
        return cratonvm_types::PointerMap::from_pairs_sorted(sources.concat());
    }
    let arena_end = arena_base.saturating_add(regions << region_shift);
    // The chunks, in source order: each source cut into pieces of at most
    // `n / threads` pairs.
    let per = n.div_ceil(threads);
    let parts: Vec<&[(usize, usize)]> = sources.iter().flat_map(|s| s.chunks(per)).collect();
    let chunks = parts.len();
    let region_of = |k: usize| (k - arena_base) >> region_shift;
    // Pass 1: per-chunk counts, `counts[c * regions + r]`, plus active region bounds.
    let counts: Vec<AtomicUsize> = (0..chunks * regions).map(|_| AtomicUsize::new(0)).collect();
    let outside = AtomicBool::new(false);
    let global_min_r = AtomicUsize::new(regions);
    let global_max_r = AtomicUsize::new(0);
    run(chunks, &|c| {
        let mut local = vec![0usize; regions];
        let mut lmin = regions;
        let mut lmax = 0usize;
        for &(k, _) in parts[c] {
            if k < arena_base || k >= arena_end {
                outside.store(true, Ordering::Relaxed);
                return;
            }
            let r = region_of(k);
            local[r] += 1;
            lmin = lmin.min(r);
            lmax = lmax.max(r);
        }
        if lmin <= lmax {
            global_min_r.fetch_min(lmin, Ordering::Relaxed);
            global_max_r.fetch_max(lmax, Ordering::Relaxed);
            for r in lmin..=lmax {
                let v = local[r];
                if v != 0 {
                    counts[c * regions + r].store(v, Ordering::Relaxed);
                }
            }
        }
    });
    if outside.load(Ordering::Relaxed) {
        return cratonvm_types::PointerMap::from_pairs_sorted(sources.concat());
    }
    // Region-major offsets over `min_r..=max_r`: region `r`'s run starts after
    // every earlier region's pairs, and chunk `c`'s share of it after earlier chunks'.
    let min_r = global_min_r.load(Ordering::Relaxed);
    let max_r = global_max_r.load(Ordering::Relaxed);
    let mut offsets = vec![0usize; chunks * regions];
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    if min_r <= max_r && max_r < regions {
        for r in min_r..=max_r {
            let start = at;
            for c in 0..chunks {
                offsets[c * regions + r] = at;
                at += counts[c * regions + r].load(Ordering::Relaxed);
            }
            if at > start {
                runs.push((start, at));
            }
        }
    }
    debug_assert_eq!(at, n);
    const SUB_SPLIT_MIN: usize = 16_384;
    const SUB_BITS: u32 = 6;
    const SUB: usize = 1 << SUB_BITS;
    let large_count = runs
        .iter()
        .filter(|&&(s, e)| e - s >= SUB_SPLIT_MIN)
        .count();
    let has_large = threads > 1 && region_shift >= SUB_BITS && large_count > 0;
    let mut out: Vec<(usize, usize)> =
        pool.map_or_else(|| Vec::with_capacity(n), |p| p.take_pairs(n));
    struct OutPtr(*mut (usize, usize));
    // SAFETY: workers access disjoint index ranges of one allocation.
    unsafe impl Sync for OutPtr {}

    if !has_large {
        // Pass 2: scatter into `out`, then sort/dedup each region run in place.
        let base = OutPtr(out.as_mut_ptr());
        run(chunks, &|c| {
            let base = &base;
            let mut next: Vec<usize> = offsets[c * regions..(c + 1) * regions].to_vec();
            for &(k, v) in parts[c] {
                let r = region_of(k);
                unsafe { base.0.add(next[r]).write((k, v)) };
                next[r] += 1;
            }
        });
        unsafe { out.set_len(n) };
        let kept: Vec<AtomicUsize> = runs.iter().map(|_| AtomicUsize::new(0)).collect();
        let base = OutPtr(out.as_mut_ptr());
        let next_run = AtomicUsize::new(0);
        let worker_count = threads.min(runs.len()).max(1);
        run(worker_count, &|_| {
            let base = &base;
            let mut scratch: Vec<(usize, usize)> = Vec::new();
            loop {
                let j = next_run.fetch_add(1, Ordering::Relaxed);
                if j >= runs.len() {
                    break;
                }
                let (start, end) = runs[j];
                let len = end - start;
                let run_slice =
                    unsafe { std::slice::from_raw_parts_mut(base.0.add(start), len) };
                if len >= 256 && region_shift >= 8 {
                    scratch.clear();
                    scratch.extend_from_slice(run_slice);
                    let w = top_split_sort_and_dedup_into(
                        &mut scratch,
                        run_slice,
                        arena_base,
                        region_shift,
                    );
                    kept[j].store(w, Ordering::Relaxed);
                } else {
                    run_slice.sort_by_key(|&(k, _)| k);
                    let mut w = 0usize;
                    for i in 0..run_slice.len() {
                        if w > 0 && run_slice[w - 1].0 == run_slice[i].0 {
                            run_slice[w - 1].1 = run_slice[i].1;
                        } else {
                            run_slice[w] = run_slice[i];
                            w += 1;
                        }
                    }
                    kept[j].store(w, Ordering::Relaxed);
                }
            }
        });
        let mut w = 0usize;
        for (j, &(start, _)) in runs.iter().enumerate() {
            let len = kept[j].load(Ordering::Relaxed);
            if w != start {
                out.copy_within(start..start + len, w);
            }
            w += len;
        }
        out.truncate(w);
        return cratonvm_types::PointerMap::from_sorted_unique_par_in(out, threads, run, pool);
    }

    let sub_shift = region_shift - SUB_BITS;
    struct SortTask {
        in_scratch: bool,
        src_start: usize,
        src_end: usize,
        out_write_base: usize,
    }
    struct LargeRunInfo {
        scratch_start: usize,
    }
    let mut run_to_large = vec![usize::MAX; runs.len()];
    let mut large_infos: Vec<LargeRunInfo> = Vec::with_capacity(large_count);
    let mut large_total = 0usize;
    for (j, &(start, end)) in runs.iter().enumerate() {
        let len = end - start;
        if len >= SUB_SPLIT_MIN {
            run_to_large[j] = large_infos.len();
            large_infos.push(LargeRunInfo {
                scratch_start: large_total,
            });
            large_total += len;
        }
    }

    let base = OutPtr(out.as_mut_ptr());
    let mut tasks: Vec<SortTask> = Vec::with_capacity(runs.len() + large_infos.len() * SUB);
    let mut scratch: Vec<(usize, usize)> =
        pool.map_or_else(|| Vec::with_capacity(large_total), |p| p.take_pairs(large_total));
    let scratch_base = OutPtr(scratch.as_mut_ptr());

    if large_infos.len() <= 256 && chunks <= 64 {
        // Fused Pass 2+S1 over `parts[c]`: scatter only small runs into `out`, and
        // count `(large_idx, sub_bucket)` directly without writing/re-reading large runs in `out`.
        let mut region_to_large = vec![usize::MAX; regions];
        if min_r <= max_r && max_r < regions {
            let mut r_idx = 0usize;
            for r in min_r..=max_r {
                let cnt: usize = (0..chunks).map(|c| counts[c * regions + r].load(Ordering::Relaxed)).sum();
                if cnt > 0 {
                    region_to_large[r] = run_to_large[r_idx];
                    r_idx += 1;
                }
            }
            debug_assert_eq!(r_idx, runs.len());
        }
        let s1_stride = large_infos.len() * SUB;
        let s1_counts: Vec<AtomicUsize> =
            (0..chunks * s1_stride).map(|_| AtomicUsize::new(0)).collect();
        run(chunks, &|c| {
            let base = &base;
            let mut next: Vec<usize> = offsets[c * regions..(c + 1) * regions].to_vec();
            let mut local = vec![0usize; s1_stride];
            for &(k, v) in parts[c] {
                let r = region_of(k);
                let li = region_to_large[r];
                if li == usize::MAX {
                    unsafe { base.0.add(next[r]).write((k, v)) };
                    next[r] += 1;
                } else {
                    let b = ((k - arena_base) >> sub_shift) & (SUB - 1);
                    local[li * SUB + b] += 1;
                }
            }
            for (idx, &cnt) in local.iter().enumerate() {
                if cnt != 0 {
                    s1_counts[c * s1_stride + idx].store(cnt, Ordering::Relaxed);
                }
            }
        });
        let mut sub_offsets = vec![0usize; chunks * s1_stride];
        let mut scratch_cursor = 0usize;
        for (j, &(start, end)) in runs.iter().enumerate() {
            let li = run_to_large[j];
            if li == usize::MAX {
                tasks.push(SortTask {
                    in_scratch: false,
                    src_start: start,
                    src_end: end,
                    out_write_base: start,
                });
                continue;
            }
            let scratch_run_start = scratch_cursor;
            debug_assert_eq!(scratch_run_start, large_infos[li].scratch_start);
            for b in 0..SUB {
                let sb_start = scratch_cursor;
                for c in 0..chunks {
                    let idx = li * SUB + b;
                    sub_offsets[c * s1_stride + idx] = scratch_cursor;
                    scratch_cursor += s1_counts[c * s1_stride + idx].load(Ordering::Relaxed);
                }
                if scratch_cursor > sb_start {
                    tasks.push(SortTask {
                        in_scratch: true,
                        src_start: sb_start,
                        src_end: scratch_cursor,
                        out_write_base: start + (sb_start - scratch_run_start),
                    });
                }
            }
        }
        debug_assert_eq!(scratch_cursor, large_total);
        // Pass S2: scatter large pairs directly from `parts[c]` into `scratch`.
        run(chunks, &|c| {
            let scratch_base = &scratch_base;
            let mut next: Vec<usize> = sub_offsets[c * s1_stride..(c + 1) * s1_stride].to_vec();
            let r2l_ptr = region_to_large.as_ptr();
            let r2l_len = region_to_large.len();
            let next_ptr = next.as_mut_ptr();
            let next_len = next.len();
            for &(k, v) in parts[c] {
                let r = region_of(k);
                debug_assert!(r < r2l_len);
                let li = unsafe { *r2l_ptr.add(r) };
                if li != usize::MAX {
                    let b = ((k - arena_base) >> sub_shift) & (SUB - 1);
                    let idx = li * SUB + b;
                    debug_assert!(idx < next_len);
                    unsafe {
                        let pos = *next_ptr.add(idx);
                        scratch_base.0.add(pos).write((k, v));
                        *next_ptr.add(idx) = pos + 1;
                    }
                }
            }
        });
        unsafe { scratch.set_len(large_total) };
    } else {
        // Fallback for > 256 large regions: scatter all into `out`, then sub-split large runs.
        run(chunks, &|c| {
            let base = &base;
            let mut next: Vec<usize> = offsets[c * regions..(c + 1) * regions].to_vec();
            for &(k, v) in parts[c] {
                let r = region_of(k);
                unsafe { base.0.add(next[r]).write((k, v)) };
                next[r] += 1;
            }
        });
        struct SubChunk {
            large_idx: usize,
            out_start: usize,
            out_end: usize,
        }
        let mut sub_chunks: Vec<SubChunk> = Vec::new();
        for (j, &(start, end)) in runs.iter().enumerate() {
            let li = run_to_large[j];
            if li != usize::MAX {
                let mut pos = start;
                while pos < end {
                    let c_end = (pos + SUB_SPLIT_MIN).min(end);
                    sub_chunks.push(SubChunk {
                        large_idx: li,
                        out_start: pos,
                        out_end: c_end,
                    });
                    pos = c_end;
                }
            }
        }
        let c_len = sub_chunks.len();
        let s1_counts: Vec<AtomicUsize> = (0..c_len * SUB).map(|_| AtomicUsize::new(0)).collect();
        run(c_len, &|c| {
            let base = &base;
            let sc = &sub_chunks[c];
            let mut local = [0usize; SUB];
            let slice = unsafe {
                std::slice::from_raw_parts(base.0.add(sc.out_start), sc.out_end - sc.out_start)
            };
            for &(k, _) in slice {
                let b = ((k - arena_base) >> sub_shift) & (SUB - 1);
                local[b] += 1;
            }
            for (b, &v) in local.iter().enumerate() {
                if v != 0 {
                    s1_counts[c * SUB + b].store(v, Ordering::Relaxed);
                }
            }
        });
        let mut sub_offsets = vec![0usize; c_len * SUB];
        let mut chunk_indices_for_large: Vec<Vec<usize>> = vec![Vec::new(); large_infos.len()];
        for (c, sc) in sub_chunks.iter().enumerate() {
            chunk_indices_for_large[sc.large_idx].push(c);
        }
        let mut scratch_cursor = 0usize;
        for (j, &(start, end)) in runs.iter().enumerate() {
            let li = run_to_large[j];
            if li == usize::MAX {
                tasks.push(SortTask {
                    in_scratch: false,
                    src_start: start,
                    src_end: end,
                    out_write_base: start,
                });
                continue;
            }
            let scratch_run_start = scratch_cursor;
            for b in 0..SUB {
                let sb_start = scratch_cursor;
                for &c in &chunk_indices_for_large[li] {
                    sub_offsets[c * SUB + b] = scratch_cursor;
                    scratch_cursor += s1_counts[c * SUB + b].load(Ordering::Relaxed);
                }
                if scratch_cursor > sb_start {
                    tasks.push(SortTask {
                        in_scratch: true,
                        src_start: sb_start,
                        src_end: scratch_cursor,
                        out_write_base: start + (sb_start - scratch_run_start),
                    });
                }
            }
        }
        debug_assert_eq!(scratch_cursor, large_total);
        run(c_len, &|c| {
            let base = &base;
            let scratch_base = &scratch_base;
            let sc = &sub_chunks[c];
            let mut next = [0usize; SUB];
            next.copy_from_slice(&sub_offsets[c * SUB..(c + 1) * SUB]);
            let slice = unsafe {
                std::slice::from_raw_parts(base.0.add(sc.out_start), sc.out_end - sc.out_start)
            };
            for &(k, v) in slice {
                let b = ((k - arena_base) >> sub_shift) & (SUB - 1);
                unsafe { scratch_base.0.add(next[b]).write((k, v)) };
                next[b] += 1;
            }
        });
        unsafe { scratch.set_len(large_total) };
    }

    let kept: Vec<AtomicUsize> = tasks.iter().map(|_| AtomicUsize::new(0)).collect();
    run(tasks.len(), &|t_idx| {
        let base = &base;
        let scratch_base = &scratch_base;
        let t = &tasks[t_idx];
        let len = t.src_end - t.src_start;
        if !t.in_scratch {
            let slice = unsafe { std::slice::from_raw_parts_mut(base.0.add(t.src_start), len) };
            slice.sort_by_key(|&(k, _)| k);
            let mut w = 0usize;
            for i in 0..slice.len() {
                if w > 0 && slice[w - 1].0 == slice[i].0 {
                    slice[w - 1].1 = slice[i].1;
                } else {
                    slice[w] = slice[i];
                    w += 1;
                }
            }
            kept[t_idx].store(w, Ordering::Relaxed);
        } else {
            let slice =
                unsafe { std::slice::from_raw_parts_mut(scratch_base.0.add(t.src_start), len) };
            let out_dst =
                unsafe { std::slice::from_raw_parts_mut(base.0.add(t.out_write_base), len) };
            let w = if len >= 256 {
                top_split_sort_and_dedup_into(slice, out_dst, arena_base, sub_shift)
            } else {
                slice.sort_by_key(|&(k, _)| k);
                dedup_pairs_copy(slice, out_dst)
            };
            kept[t_idx].store(w, Ordering::Relaxed);
        }
    });

    // Pass 4: close gaps in `out` cleanly via raw copy, then set exact initialized len `w`.
    let mut w = 0usize;
    for (t_idx, t) in tasks.iter().enumerate() {
        let len = kept[t_idx].load(Ordering::Relaxed);
        if w != t.out_write_base && len > 0 {
            unsafe {
                std::ptr::copy(base.0.add(t.out_write_base), base.0.add(w), len);
            }
        }
        w += len;
    }
    unsafe { out.set_len(w) };
    if let Some(p) = pool {
        p.give_pairs(scratch);
    }
    cratonvm_types::PointerMap::from_sorted_unique_par_in(out, threads, run, pool)
}

#[inline]
fn dedup_pairs_copy(src: &[(usize, usize)], dst: &mut [(usize, usize)]) -> usize {
    let mut w = 0usize;
    for &(k, v) in src {
        if w > 0 && dst[w - 1].0 == k {
            dst[w - 1].1 = v;
        } else {
            dst[w] = (k, v);
            w += 1;
        }
    }
    w
}

/// 2-pass Top-Split + in-L1 sort & deduplication: splits `src` into 256 small
/// L1-sized buckets in `dst` using the top 8 differing bits below `max_bits`, then
/// stably sorts and compacts each bucket in place inside `dst`.
fn top_split_sort_and_dedup_into(
    src: &mut [(usize, usize)],
    dst: &mut [(usize, usize)],
    arena_base: usize,
    max_bits: u32,
) -> usize {
    const TOP: usize = 256;
    let len = src.len();
    assert!(dst.len() >= len);
    let top_shift = max_bits.saturating_sub(8);
    let mut hist = [0usize; TOP];
    for &(k, _) in src.iter() {
        let b = ((k - arena_base) >> top_shift) & (TOP - 1);
        // SAFETY: `b` is masked to `0..TOP`.
        unsafe { *hist.get_unchecked_mut(b) += 1 };
    }
    if hist.iter().any(|&c| c == len) {
        src.sort_by_key(|&(k, _)| k);
        return dedup_pairs_copy(src, dst);
    }
    let mut starts = [0usize; TOP];
    let mut next = [0usize; TOP];
    let mut acc = 0usize;
    for b in 0..TOP {
        starts[b] = acc;
        next[b] = acc;
        acc += hist[b];
    }
    let dst_ptr = dst.as_mut_ptr();
    for &(k, v) in src.iter() {
        let b = ((k - arena_base) >> top_shift) & (TOP - 1);
        // SAFETY: `b < TOP`, prefix-sum counts match `len`, and `dst.len() >= len`.
        unsafe {
            let slot = next.get_unchecked_mut(b);
            dst_ptr.add(*slot).write((k, v));
            *slot += 1;
        }
    }
    let mut w = 0usize;
    for b in 0..TOP {
        let s = starts[b];
        let e = next[b];
        if s == e {
            continue;
        }
        unsafe { dst.get_unchecked_mut(s..e) }.sort_by_key(|&(k, _)| k);
        for i in s..e {
            // SAFETY: `i in s..e <= len <= dst.len()` and `w <= i` holds per iteration.
            unsafe {
                let pair = *dst_ptr.add(i);
                if w > 0 && (*dst_ptr.add(w - 1)).0 == pair.0 {
                    (*dst_ptr.add(w - 1)).1 = pair.1;
                } else {
                    dst_ptr.add(w).write(pair);
                    w += 1;
                }
            }
        }
    }
    w
}

