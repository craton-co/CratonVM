# Garbage Collector Tuning Guide

Audience: developers tuning CratonVM heap behaviour for a specific workload
— Quarkus boot, JFR-recorded benchmarks, low-latency request handlers,
long-running daemons, or test fixtures with tight budget envelopes.

Source: [`gc/src/`](../gc/src/) — **61 files** (43 top-level, 17 under
`gc/src/zgc/`, 1 under `gc/src/old_gen/`), **~264 k LOC**.
Re-derive rather than trusting it: `find gc/src -name '*.rs' | wc -l` and
`… | xargs cat | wc -l`. The figure has been wrong on this page several
times, which is why the command is written out here rather than the figure
alone.
The collector
dispatches through the `VmHeap` enum
([`gc/src/vm_heap.rs`](../gc/src/vm_heap/mod.rs)); each backend is a separate
module.

> **Current Status.** Every flag, default and constant on this page
> is verified against `types/src/flags.rs`, `vm/src/config.rs`, `gc/src/zgc.rs`,
> `gc/src/gen_heap.rs`, `gc/src/g1.rs` and `types/tests/doc_numeric_claims.rs`.
> Key collector characteristics:
> - `-Xms` is honoured on all three backends (see "Heap totals");
> - 8-byte object headers;
> - `Runtime.totalMemory` / `freeMemory` and the GC MXBeans match HotSpot;
> - `-XX:+UseG1GC` default region sizing, heap boundaries and survivor sizing match HotSpot 25;
> - ZGC parallel marking is default ON;
> - All GC switches are registered in `types/src/flag_groups.rs` under `CRATONVM_GC`.
> - Switches named below that are not listed in `types/tests/flag-surface.txt` were retired when the flag surface was reduced: their default behaviour is permanent and setting them does nothing. Their table rows are gone; the prose that still names one describes that fixed default.

## Choosing a backend

CratonVM ships three collector backends, selected via `VmConfig::gc_algorithm`
([`vm/src/config.rs`](../vm/src/config.rs)):

> **ZGC is the default collector, not Generational.** If you pin nothing,
> this is what you run. Two things follow.
>
> **(1) Budget some extra heap, but not for the reason this block used to
> give.** Until it opened *"A non-compacting collector needs more
> headroom than a compacting one"* — which contradicted the very next block on
> this page, and the FAQ row below it, both of which say compaction has been
> **on by default **. ZGC here compacts. What is true is
> narrower: **a cycle may decline to compact** (the cost gate, the per-cycle
> JIT coverage proof, or `CRATONVM_ZGC_RELOCATE=0`), and a run of declined
> cycles fragments like a non-moving collector until one is admitted. How much
> headroom that wants is a property of the workload's allocation shapes rather
> than a fixed multiple, and **every OOM shape found so far under ZGC has
> turned out to be a fixable allocator defect** — a trigger asking about live
> bytes when the binding constraint was allocatable space; a TLAB reservation
> sized flat regardless of thread count — rather than an inherent cost. If
> something throws `OutOfMemoryError` under ZGC, raise `-Xmx` to get moving,
> check `moved=` on `[GC] zgc-relocate:` to see whether the cycles were
> declining — and file it.
> **(2) The escape hatch is `-XX:+UseGenerationalGC`**, available in every
> build including `--no-default-features`. `-XX:-UseZGC` does the same thing.
>
> ZGC was promoted on measured suite behaviour: across every suite with a
> per-collector sweep, it is at parity with or ahead of Generational on PASS
> count, ties or leads on HANG, and is the only backend that has never
> crashed. Read that as "roughly comparable, slightly ahead," not as a wide
> margin — the gap narrows or closes depending on which suite and run you
> look at.

> The small-object end of the arena is **compacted** at the end of a
> collection by default; `CRATONVM_GC=-zgc-relocate` restores the non-moving
> sweep byte for byte, which makes it a usable bisect for anything that looks
> like a stale-reference or relocation defect.
>
> **Parallel marking is on by default.** Unset
> `CRATONVM_ZGC_PARMARK` means `auto`: HotSpot ZGC's pause-worker ergonomic
> (60 % of the CPUs rounded up, capped at 2 % of the heap in 2 MiB pages, so a
> small heap still marks serially), or `-XX:ParallelGCThreads=<n>` when given
> (`1` = serial). Measured on the host (z2b rows, `Zr2CcParmarkShapes` and
> `Zr1MkParmarkCost`): about **2.5x lower mark pause and 2x lower wall for
> +15-20 % CPU**. `CRATONVM_ZGC_PARMARK=0` (or `CRATONVM_GC=-zgc-parmark`)
> restores the serial loop. (It was off from on a +31 % / +153 %
> pause measurement of the engine of that time, before claim-on-push, the
> persistent pool, the inline driver and the idle spill.)
>
> **What to watch.** Compaction is the configuration in which a ZGC cycle
> returns a **non-empty pointer map**, so every consumer of one runs for this
> collector: JIT frame maps, monitor tables, external root providers, native
> side tables. Those consumers are collector-agnostic and already run for the
> generational moving-young path, but "runs for another collector" is not
> "has run for this one". **A crash, a stale-reference warning or a
> silently-wrong result that disappears under `CRATONVM_GC=-zgc-relocate` is
> that class of bug**, and the flag is the bisect.

### Is it a relocation defect? The Generational bisect

The Generational backend's equivalent of `CRATONVM_GC=-zgc-relocate` is
**`CRATONVM_GC=-moving-young`** (alias `CRATONVM_NO_MOVING_YOUNG=1`). It turns
the young generation back into an in-place mark-sweep, and because the old-gen
collection that can compact (`GenerationalHeap::major_gc`) is called only from
the moving young path (`collect_garbage_inner`), it stops the old generation
compacting too. On a default run nothing in the heap then relocates. (On the
moving path the old generation compacts in two cases: always under
`CRATONVM_OLDGEN_COMPACT=1` / `CRATONVM_GC=oldgen-compact`, off by default
; and, **default ON**, for the one collection
after an old-gen allocation was refused for want of a contiguous block,
`CRATONVM_GC_OLD_OOM_COMPACT`, `=0` off. The non-moving path compacts only
under the opt-in `CRATONVM_GC_OLD_PINNED_COMPACT`, so leave that unset while
bisecting.) A crash, a stale-reference warning or a silently-wrong result
that disappears under it is a relocation defect; one that survives is not.

> **`-moving-young` is NOT a clean no-relocation lever on ZGC, and the name does
> not say so.** ZGC reads the same `gc_quiescence::moving_young_enabled` as
> one term of its relocation refusal — deliberately, because the whole
> rewritable-root contract its refusal chain leans on is maintained only while
> moving-young is on. But that term, like three of its five neighbours, is
> applied *only on a cycle with a live compiled frame*. So with
> `CRATONVM_NO_MOVING_YOUNG=1` a ZGC run **still compacts on every JIT-cold
> cycle** and refuses on every JIT-warm one, which is not "nothing in the heap
> relocates" and is not a bisect. Measured: `--nojit` plus
> `CRATONVM_ZGC_RELOCATE_UNDER_PROVEN_JIT=0` gives `compaction_cycles=1` with
> the term firing and stopping nothing.
>
> On ZGC use **`CRATONVM_GC=-zgc-relocate`** (alias `CRATONVM_ZGC_RELOCATE=0`),
> which has no such gate. `[GC] zgc-relocation-refusal-term:` counts the
> verdicts and `[GC] zgc-relocation-skip-reason:` counts the ones that stopped a
> slide, so the gap between them is the population this warning is about. See
> the "Which collector a token binds" section of `docs/flag-tokens.md`.

```
CRATONVM_NO_MOVING_YOUNG=1 cratonvm -XX:+UseGenerationalGC -Xmx256m \
 --verbose:gc -cp <classes> <Main>
```

**Confirm the lever engaged before you believe either answer.** Every line must
read `kind=non-moving`, and the shutdown census must read
`[GC] decision histogram: moving=0 non_moving=N skipped=0`. (`skipped=` is the
count of cycles that refused to run at all — neither collector — and it is a
third term, not a slice of `non_moving`; a non-zero one is a separate finding,
not a diversion.) Do **not** look for
`[GC] moving_young:` — that line is printed only on Generational and only when
moving-young is enabled (`VmHeap::print_gc_summary`), so it is absent by design
on exactly this run.

> **If you ran this bisect , re-run it.** The flag did not work
> on a process with no live compiled frame: the term that diverts the cycle
> required a live JIT frame *as well as* the gate being off, so a short repro,
> a unit-test-shaped reproduction — anything that had not tiered up — moved on
> every collection with the flag set. Measured at `d6d5cd262`: 1512 of 1512
> cycles `kind=moving`, `reason=moving-no-jit-frames-live`, on a run whose own
> decision record said `moving_young_requested=false`. **Any "not a relocation
> defect" conclusion drawn from that lever on a JIT-cold workload is void.**
> .)

Two things it is *not*. It is not a throughput setting — giving up compaction
in both generations costs fragmentation headroom, which is the whole
`[moving-young] fallback` trade. And it is not the lever for "why is my young
generation not compacting?": that question is answered by the `divert_non_moving`
table in [`docs/GC.md`](GC.md), and on a JIT-warm workload the dominant term is
`unrewritable_conservative_jit_roots`, whose only lever is
`CRATONVM_GC=-peer-pin-divert`.

### What is actually shipping, in one place

If another page contradicts this block, that page is stale — the reason this
block exists is that a default collector documented as an opt-in experiment
leaves an operator unable to tell what they are running.

| Question | Answer | Where it is decided |
|---|---|---|
| Which collector runs if I set nothing? | **ZGC** | `VmConfig::default`, `vm/src/config.rs` |
| Is the `zgc` Cargo feature on? | **Yes, by default** — it gates the `GcAlgorithm::Zgc` variant, so the default could not be `Zgc` without it | `gc/Cargo.toml`, `vm/Cargo.toml`, `vm-cli/Cargo.toml` (`^default = `) |
| How do I get a build with no ZGC? | `--no-default-features` (name `mimalloc` back if you still want it on non-Windows targets). Generational becomes the default there and `-XX:+UseZGC` warns and falls back | `vm-cli/Cargo.toml` |
| How do I switch collector at runtime? | `-XX:+UseGenerationalGC` (or `-XX:-UseZGC`); `-XX:+UseG1GC` for G1. Available in every build | `parse_gc_algorithm`, `vm/src/config.rs` |
| Does ZGC move objects? | **Yes, by default — and each cycle decides again.** After the sweep, a stop-the-world slide compacts the small-object end of the arena and returns a **non-empty** `PointerMap`; `CRATONVM_ZGC_RELOCATE=0` (`off`/`false`/`no`) restores the non-moving behaviour byte for byte, so an A/B is a re-run and not a rebuild. The closing pause only PLANS the relocation; the copies run after the release, driven by the colored load barrier's slow path and a drain (`CRATONVM_ZGC_CONCURRENT_RELOCATE`, default on with the concurrent profile; `=0` restores the in-pause slide). It is non-generational unless `CRATONVM_ZGC_GENERATIONAL=1`, and a generational heap, a narrow-oop heap, a heap wider than 4 TiB and a second VM in one process keep the in-pause slide. **"Default-on" is not "it happened":** `relocate_stw_admitted` re-decides per collection and may decline — on the per-cycle JIT coverage proof (`CRATONVM_ZGC_RELOCATE_UNDER_PROVEN_JIT=0` restores the older blanket refusal: compact only when no compiled frame is live) or on the cost gate, which declines a low slide whose selected garbage is under 1/32 of the low region's live bytes (`CRATONVM_ZGC_RELOCATE_COST_GATE=0`; default-on). Check `moved=` on `[GC] zgc-relocate:` before concluding a cycle compacted; `live=0 moved=0` is a refusal. | `ZgcRealHeap::relocation_requested_by_default` and `::relocate_stw_admitted`, `gc/src/zgc.rs` |
| Does ZGC have TLABs? | **Yes, both (default-on).** The VM-thread buffer (`CRATONVM_ZGC_JIT_TLAB`, `=0` turns it off) makes `VmHeap::refill_tlab` hand the VM thread's own buffer a chunk, so the interpreter's `new` and the JIT's inline bump both hit (bintrees ~6x faster than the helper path; see `ZGC_VM_TLAB_DEFAULT_ON`); the backend keeps its own buffer under that for the helper and native paths (`CRATONVM_ZGC_TLAB=0`, which switches both off — they carve from one source). Engagement: `vm_tlab_refills` on the `[GC] zgc-features:` line. **Chunk sizing counts the VM-thread buffer ** (`CRATONVM_ZGC_VM_TLAB_SHARE=0` restores the old arithmetic): the one sizing entry point divides a sixteenth of the arena by the buffers claiming one, and that divisor used to count only the backend's own cells — so once the VM buffer became default-on and carried nearly all allocation without registering a cell, **every thread was sized as if it were alone**. That is the Tomcat `TestNonBlockingAPI` defect verbatim: ~4 000 threads × 512 KiB is the whole heap, 1.99 GB of it on the free list in pieces, and a 2 MB `char[]` with nowhere to go. Below ~256 buffers the 512 KiB clamp decides and the divisor is inert, so on a small thread count the switch changes nothing measurable | `gc/src/zgc/vm_tlab.rs`, `ZArenaTlabRegistry::chunk_bytes_now`, `ZgcRealHeap::alloc_raw_tlab` |
| Is it concurrent, generational or compacting? | **Concurrent: DEFAULT ON (`CRATONVM_ZGC_CONCURRENT=0` kills the whole profile).** Every collection trigger opens a concurrent mark (`CRATONVM_ZGC_CONC_EVERY_TRIGGER`): the strong closure is traced by a worker pool while every mutator runs, under the SATB pre-write barrier; the pause replays the SATB ingress and re-scans the roots, and the sweep, the reference round and the relocation copies run after the release (the profile's pieces, below). An explicit `CRATONVM_ZGC_CONC_START` still decides (`=0` is the stop-the-world kill; a percentage or `auto` selects the occupancy-window mode). SATB keeps floating garbage across a cycle, so a heap runs more, cheaper cycles than the stop-the-world arm. **Compacting: YES, on by default** (`CRATONVM_ZGC_RELOCATE=0` is the kill switch). **Generational: OPT-IN (`CRATONVM_ZGC_GENERATIONAL=1`).** Every collection between two whole-heap ones is a young cycle: the old generation is pre-marked and never traced, and the remembered set supplies the old-to-young roots. The split is by **object** age, not page age | the concurrent+generational plan |
| How do I tell whether a collection marked concurrently? | `--verbose:gc`'s **`mark=`** field on each `[GC] zgc-real:` line — `concurrent`, `stw-parallel` or `stw-serial`. At shutdown, `[GC] zgc-concurrent:` gives `cycles_started` / `cycles_completed` / `black_allocations` / `satb_replayed` / `concurrent_phase_ms`. **`cycles_started=0` means the run says nothing about concurrent marking**, which is a different fact from concurrent marking not helping | `ZgcRealHeap::collect_garbage`, `VmHeap::print_gc_summary` |
| When does a concurrent cycle open? | When allocation crosses `CRATONVM_ZGC_CONC_START`% of the collection threshold (default `0`, i.e. never). `=60` is the value the measurement was taken at and the one to opt in with. **`CRATONVM_ZGC_CONC_START=auto`** is a third setting, not a boolean: it seeds the window at 60 and then lets `refresh_adaptive_conc_start` move it from each cycle's own measurements, which is the answer to "a fixed percentage is why concurrent marking loses on *total* pause while winning 38-58% per cycle". **By default a `System.gc`-driven workload never opens one** — a forced collection collects now — so a benchmark built out of `System.gc` calls measures the stop-the-world path. Under `CRATONVM_ZGC_SYSTEM_GC_CONCURRENT=1` (on in the concurrent profile, `CRATONVM_GC=zgc-concurrent` / `CRATONVM_ZGC_CONCURRENT=1`) a `System.gc`, `jcmd GC.run`, JVMTI `ForceGarbageCollection` or class-metadata request opens a whole concurrent cycle of its own and waits for it, as HotSpot 25's ZGC does (all four doors) | `ZgcRealHeap::should_start_concurrent_mark`, `conc_start_percent_setting` |
| Do young cycles actually happen? | `CRATONVM_ZGC_GEN_NURSERY_PERCENT` (default 10, `0` disables it) adds a nursery-size clause to `needs_gc`, so a young cycle can fire on its own rather than only when a whole-heap collection would have. `[GC] zgc-nursery-trigger:`'s **`fired=`** is the engagement counter — a **separate line** from `[GC] zgc-nursery:`, which carries `sweep_skipped` / `floor` / `old_live_bytes` and no trigger count at all: **zero on a generational run means every collection still came from the whole-heap predicate**. The clause bypasses `gc_rearm` deliberately (that floor is a quarter of remaining headroom and would make it unreachable); it cannot storm because the watermark resets on every collection | `ZgcRealHeap::needs_gc` |
| Is the young cycle's SWEEP actually bounded? | `--verbose:gc`'s `gen=young/N **swept=A/B**` field: `A` is the registered objects the sweep walked, `B` the whole registry. `A == B` means the nursery floor never moved and the sweep is O(registry) — the state the first Phase G measurement was in. At shutdown, `[GC] zgc-nursery:` gives `sweep_skipped` / `floor` / `old_live_bytes`; **`sweep_skipped=0` with `young_cycles>0` is the inert state**. The floor is the arena cursor the last WHOLE-HEAP collection ended on, so a young cycle sweeps only what the bump cursor served since then — an object the free list placed below the floor waits for a major (over-retention, never unsoundness) | `ZgcRealHeap::gen_young_floor` |
| How do I tell whether a collection was a young one? | `--verbose:gc`'s **`gen=`** field on each `[GC] zgc-real:` line: `young/N` (a minor, where `N` is the objects it retained **without tracing** — the work it did not do), `major/+N` (whole-heap, `N` objects promoted) or `off`. At shutdown, `[GC] zgc-generational:` gives `enabled` / `young_cycles` / `minors_since_major` / `old_retained` / `remembered_roots` / `promotions` / `recards_after_relocation`, printed unconditionally so a run that never engaged says so rather than printing nothing. **`young_cycles>0` with `old_retained=0` means the run did full-heap work under a generational name** — which is the vacuous green a "generational is on" claim would otherwise rest on | `ZgcRealHeap::collect_garbage`, `VmHeap::print_gc_summary` |
| When is a collection forced to be whole-heap? | **Six cases**, and each is a refusal rather than a policy: the mark set came from a **concurrent** cycle (it *is* the whole-heap closure and cannot be scoped after the fact); the collection was driven by **hard allocation failure** (`hard_alloc_failure` — a young cycle retains the whole old generation unexamined, so it is the wrong tool for "the heap is full"; **`headroom_low` is deliberately *not* one of these**, and the code says so in as many words); a previous young cycle **reclaimed nothing** (`gen_force_major_next` — an escalation latch, and the reason a generational run can show a major it did not ask for); the `CRATONVM_ZGC_GEN_MINORS_PER_MAJOR` ceiling (default 8) has been reached; **nothing has been promoted yet** (`has_old_objects`), in which case a young cycle would be a full one anyway; or the **young page set is incomplete** (`young_pages_are_complete` — an allocation that landed off the page grid, which fails closed, because an unrecorded page is retained until a major and therefore forever if majors are rare). Check `young_cycles` before concluding anything. **This row named four cases and listed `headroom_low` among them **, which sent an operator chasing `young_cycles=0` on a small heap to a knob that has nothing to do with it | `ZgcRealHeap::collect_garbage`, the `force_major` / `young_cycle` pair in PHASE G |
| What does a sweep do per dead object? | It zeroes the object's first `HEADER_SIZE` (16) bytes only (`CRATONVM_ZGC_SWEEP_HEADER_ZERO=0` restores a full-body memset, which is redundant with the memset `alloc_raw` already does on every handout) and hands over one free-list span per **run** of adjacent dead objects rather than one span per object (`CRATONVM_ZGC_SWEEP_DEAD_RUNS=0` restores the per-object calls, each of which then needs sorting in `coalesce_free_list`). **Both apply to every cycle**, and the saving is on the whole-heap one: a young cycle's sweep is 6.3 ms of a 112 ms pause where a whole-heap cycle's is 170 ms of 265 ms, because it walks 13.0M dead objects against a young cycle's 137k. They were scoped to young cycles when they landed — a mid-gauntlet caution that has since expired — and the restriction pointed the change away from the cost. Engagement on `[GC] zgc-sweep-cost:`: **`zero_bytes_skipped=0` with collections having run means the first is on and inert, and `dead_runs == dead_objects` means the second is**. The flags were `CRATONVM_ZGC_GEN_*` before the scoping was removed; **the old names are dead and set silently to nothing** | `ZgcRealHeap::collect_garbage`'s `ZSweepCfg`, `zgc_sweep_header_zero` / `zgc_sweep_dead_runs` |
| Is it safe to stop zeroing a dead object's body? | Yes, and the reason is that the header is the whole of the property. The sweep zeroed to stop "a later scan seeing a stale header". Since the 8-byte header every object starts with one header word (class id and mark word) and is at least `MIN_OBJECT_SIZE` (16) bytes; arrays and legacy instances carry a second shape/aux word, a compact instance has its first field there. Zeroing the first 16 bytes therefore clears the whole header of every object, and the result -- class id 0, a mark word with no `COMPACT` flag, shape 0 -- is the same `class_id=0, num_slots=0` corpse a reader of a vacated span always saw. `ARRAY_DATA_OFFSET == HEADER_SIZE`, so an array's length is still in the shape word, not a body prefix. The body is only reachable **through** that header: field reads size the object from its shape or its class's compact layout, extent walks from `alloc_size(header)`, membership from the registry the sweep just removed the base from. And reuse was never the reason -- `alloc_raw` and `tlab_refill` memset unconditionally | `ObjectHeader`, `ZgcRealHeap::alloc_raw` |
| Should I turn generational on? | **No, not for CPU ** On `Zr1GnGenShape 64 400 200000 5 8 64` at `-Xmx1g` generational cost **12.6 s** CPU against the default's **6.3 s** (10.8 s with the young slide refused); HotSpot's generational ZGC ran 0 minors and 3 majors there. By the allocation volume (an estimate pending the z2 host rows) the mode runs ~36 cycles where the default runs ~5-6, and its minor-count ceiling still schedules as many whole-heap cycles as the default -- see `zgc-zr1gn-proposal-generational-direction.md` (internal proposals). Defaults INSIDE the mode since z2/g2: old-start bitmap ON (`CRATONVM_ZGC_GEN_OLD_BITMAP=0` restores the header walk; since z3/rv3 a young cycle the bitmap cannot serve runs whole-heap instead of falling back, `CRATONVM_ZGC_GEN_BITMAP_FALLBACK_MAJOR=0` restores the fallback), young slide OFF (`CRATONVM_ZGC_GEN_YOUNG_RELOCATE=1`), young complement sweep ON since(`CRATONVM_ZGC_GEN_YOUNG_COMPLEMENT=0`), nursery census OFF (`CRATONVM_ZGC_NURSERY_CENSUS=1`), JIT inline start-bit store open (`CRATONVM_ZGC_GEN_INLINE_ANNOUNCE=0`); opt-in: `CRATONVM_ZGC_GEN_MAJOR_PROMOTED_PERCENT=<p>`, `CRATONVM_ZGC_GEN_ELEMENT_CARDS=1`. `[GC] zgc-gen-cost:` (with `--verbose:gc`) splits the collector time by cycle kind. The earlier measurement follows. On the shape it is for — 800k retained objects, 48M allocated, an old-to-young store per round — it is **neutral at the default promotion age (+2.5% to +4% total pause) and clearly worse at age 1 (+46% to +55%, reclaim 75.7% → 63.7%)**, with wall clock flat. The split works (4.8M objects skipped per young cycle, every old-to-young edge intact) and does not pay, because `sweep` is 182 ms of a 309 ms pause and walks every registered object whatever the split says. A real young space, reclaimed by resetting a cursor, is what would change that. If you try it anyway: `CRATONVM_ZGC_GEN_PROMOTION_AGE` (default 3, clamped to `1..=15` because the header field is 4 bits) decides how many collections an object must survive; a lower value promotes sooner, so young cycles skip more and old garbage accumulates faster. Measure with `gen=` and `old_retained`, and note that **a lower promotion age is not a stronger version of the same knob** — age 1 promoted 11.7M objects, filling old with garbage no young cycle examines | the plan's §3 |
| Should I turn concurrent marking off? | It is on by default. Turn it off (`CRATONVM_ZGC_CONCURRENT=0`) for a workload with a single mutator thread, a tiny live set and no pause budget, where the stop-the-world cycle is cheaper; measure your own workload with `--verbose:gc` and compare `mark=concurrent` cycles against `CRATONVM_ZGC_CONCURRENT=0`. `-XX:ConcGCThreads=<n>` (/mt; wins over the env knob) or `CRATONVM_ZGC_CONC_WORKERS` (an explicit value is clamped to `1..=32`) is the second knob; the default is HotSpot ZGC's ergonomic, 25 % of the CPUs rounded up (12.5 % with `-XX:-UseDynamicNumberOfGCThreads`), capped at 2 % of the heap in 2 MiB pages (`CRATONVM_ZGC_GC_THREAD_FLAGS=0` restores the old `cores/4`, floor 1, cap 4) — 1 worker measured best on a single-threaded probe, 2 on an 8-thread one. Deliberately a different knob from the stop-the-world mark pool: that one wants every core because nothing else is running, this one is stealing cycles from the mutators beside it. `-XX:ParallelGCThreads=<n>`  sizes ZGC's stop-the-world pools that are on (the parallel mark when `CRATONVM_ZGC_PARMARK` selects it, the compaction passes, the parallel sweep when `CRATONVM_ZGC_PARSWEEP` turns it on); `1` makes them all serial | the plan's §2b |
| Why did a collection run? | `[GC] zgc-trigger:` carries four reason tallies plus `hard_alloc_refusals` — `stress` (`CRATONVM_DBG_GC_STRESS`), `live_bytes_threshold` (75% of `-Xmx`), `headroom_low` (the arena cannot serve a `zgc_headroom_margin` request) and `alloc_budget` (`CRATONVM_ZGC_ALLOC_TRIGGER`, percent of capacity allocated since the last cycle, **default 0 = off** — the implicit floor a pause target used to supply was withdrawn , see the flag notes below). They are not exclusive: a cycle can be charged to the threshold *and* to headroom, which is the whole question when two arms differ in collection **count**. They count collections (not raw polls of `needs_gc`) — so comparisons reflect completed collection cycles. | `ZgcRealHeap::needs_gc`, `ZgcCounters::trigger_seen` |
| Can I measure the reference-slot mix? | `CRATONVM_ZGC_CENSUS=1` turns on the sweep-time walk that answers "what fraction of live reference slots are legacy 16-byte cells?", and `CRATONVM_ZGC_CENSUS_ACCESS=1` adds the per-access arm (and implies the first). The summary prints when the heap is dropped, and only if the census was enabled. **It was unreachable ** — `ZSlotCensus::enable` had no caller outside its own tests, so `is_enabled` was `false` for the life of every process and a 2 900-line instrument had never run. Read `legacy_share` off the **`last_walk`** block, not the cumulative `walk` one: the cumulative figure is lifetime-weighted and reads high on legacy. A `VERDICT=no_data` row is the instrument saying so, and is a different fact from "no legacy slots" | `ZSlotCensus::enable_from_env`, `gc/src/zgc/census.rs` |
| What does it cost me? | Headroom, and less of it than this row used to claim. It said "**not** compacting means free memory can be plentiful and still too broken up to serve one large array" — written when the slide was off. The slide is on, so the steady state is defragmented; what remains is that **a cycle may decline to compact** (the cost gate, the JIT coverage proof, `CRATONVM_ZGC_RELOCATE=0`), and that a declined cycle leaves exactly the fragmentation the sentence describes, with `headroom_low` as the symptom and an aborting `alloc_object` as the endgame. The large-object end is compacted separately (`CRATONVM_ZGC_HIGH_COMPACTION=0` is its kill switch) and reserves `capacity / 8` | the sizing notes below; `[GC] zgc-relocate:`'s `moved=` |

| Backend | Module | Status | Best for |
|---|---|---|---|
| **ZGC** (default) | [`gc/src/zgc.rs`](../gc-zgc/src/zgc/mod.rs) | Default, and still **not a real ZGC** | Most workloads, on the suite evidence above. Compacting by default, concurrent marking and generational mode opt-in, one arena. Still not OpenJDK ZGC: it marks under a **pre-write** barrier (snapshot-at-the-beginning), not under ZGC's load barrier, so it is conservative about objects that die mid-cycle, and relocation is stop-the-world. Fewest hangs and zero crashes across the Tomcat suite. See the maturity assessment for what is and is not built, and the plan to close it. |
| **Generational** | [`gc/src/gen_heap.rs`](../gc-gen/src/gen_heap/mod.rs) | Production; the escape hatch (`-XX:+UseGenerationalGC`) | Tight heap budgets, and anything that regressed on the flip. Young copying + old free-list + write barriers + card table. Carries the `[moving-young] fallback` throughput problem the flip exists to escape — and note that on a JIT-warm workload the young half is in practice **not** a copying collector at all, because a live compiled frame diverts the cycle to the non-moving sweep; see the `divert_non_moving` table in [`docs/GC.md`](GC.md). Both the young mark and the young evacuation are parallel when they do run. |
| **G1** (Garbage-First) | [`gc/src/g1.rs`](../gc-g1/src/g1/mod.rs) | Production, opt-in (`-XX:+UseG1GC`) | Workloads that need COMPACTION more than they need short pauses: a live set small relative to the heap, fragmenting allocation shapes, and a large old generation. Region-based, evacuating, mixed young/old collections, a real SATB concurrent-mark cycle, and a **parallel evacuator that is on by default** (`CRATONVM_G1_PARALLEL_EVAC=0` is the bisect). Evacuation is stop-the-world; marking is not. Its structural limit is that the per-pause reference fix-up walk is O(live heap) rather than O(collection set) — see [`docs/GC.md`](GC.md) for the measured phase split. |

Trade-offs at a glance:

- **Generational** has the simplest configuration surface and the tightest
 minor-GC pause envelope. On a VM-built heap each young semi-space is
 **`-Xmx / 4`** (`GenerationalHeap::with_capacity` in
 [`gc/src/gen_heap.rs`](../gc-gen/src/gen_heap/mod.rs)), so 64 MiB at the 256 MiB
 library default but 1 GiB under the launcher's ergonomic 4 GiB heap;
 `-Xmn` / `-XX:NewRatio` resize it (see "Young generation size" below).
 `DEFAULT_YOUNG_SEMI_SIZE` (64 MiB) is used only by the argument-less
 `GenerationalHeap::new`, not by the VM.
- **G1** breaks the heap into regions and selects collection sets per pause
 target. It pays a per-store remembered-set cost (~10 ns) but amortises
 full-heap compaction. Use it when the old generation is large and
 reclamation latency matters more than minor-GC throughput. The region size
 is an **ergonomic, not a constant**: `g1_ergonomic_region_size`
 (`gc/src/vm_heap.rs`) targets ~2048 regions at any heap size, so it is 1 MiB
 up to a 2 GiB heap and then 2/4/8/16/32 MiB, clamped to
 `[256 KiB, 32 MiB]`. That bound matters because almost every per-pause cost
 in the collector is linear in the REGION COUNT and the remembered set's
 worst case is quadratic in it. `-XX:G1HeapRegionSize=<bytes>` overrides it
 (rounded up to a power of two, then clamped to the same range).
- **ZGC** is **not** stub-only. `ZgcRealHeap` (`gc/src/zgc.rs`) is a real
 memory-backed collector — `Arena` storage, real `ObjectHeader`s, real
 reference processing — and `-XX:+UseZGC` really selects it
 (`GcAlgorithm::Zgc` → `GcBackend::Zgc` → `VmHeap::Zgc`). What it is *not* is
 ZGC: it is stop-the-world, whole-heap by default and non-generational unless
 opted in. It **is** compacting by default — see the row above; "not a real
 ZGC" is a statement about the pause and the barrier, never about the motion.
 It *does* have TLABs — thread-private chunks carved from the
 arena, default-on, kill switch `CRATONVM_ZGC_TLAB=0` or
 `CRATONVM_GC=-zgc-tlab`. The chunk is **not** a fixed size: it is a
 sixteenth of the arena divided by the buffers actually claiming one — the
 VM-thread buffer included, — and clamped up to 512 KiB,
 because a fixed chunk times a large thread count would be the whole heap. The
 colored-pointer / `ZPage` code above it in the same file is **mostly, but no
 longer entirely**, a metadata-only simulation: `forwarding::ZRelocationSet::select`
 is a real production consumer — it ranks the slide's pages by descending
 garbage ratio — while the load-barrier layer is still unreached, no
 `ZGoodMask` is ever constructed by a running heap, and `ZgcRealHeap` stores
 plain machine pointers whose liveness lives in the header's `GC_FLAG_MARKED`
 bit rather than in a pointer's metadata bits. Do not guess at this:
 `scripts/zgc-submodule-adoption.sh` prints the current production reference
 count per submodule and `types/tests/zgc-submodule-adoption.txt` is the
 recorded answer a test holds it to, precisely because a hand-written version
 of this sentence has been wrong twice. Across every suite with a
 per-collector sweep, ZGC's PASS/HANG/CRASH counts sit at parity with or
 ahead of Generational's — see the "What is actually shipping" table above
 for the honest current comparison rather than any one suite's headline
 count. The path to a real ZGC is
 [`docs/feature-designs/zgc-production-implementation-plan.md`](feature-designs/zgc-production-implementation-plan.md);
 see the maturity assessment
 for what is and is not built.
- **ZGC's arena has two ends, and the split is operator-visible.** Small
 objects and TLAB chunks bump upward from the bottom; anything too big for a
 TLAB to serve (>= 64 KiB, i.e. `ZGC_TLAB_MAX_CHUNK / 8`) bumps *downward*
 from the top, with its own free list and a floor of `capacity / 8` reserved
 for it. The reason is the regime the split was designed for and still has to
 survive: **a cycle that does not compact** (the cost gate declines it, the
 JIT coverage proof refuses it, or `CRATONVM_ZGC_RELOCATE=0`). There, the
 largest request the arena can serve is the largest gap between two survivors —
 and one long-lived object inside a thread's private chunk caps every hole in
 the heap at one chunk. The split is what keeps a large array's supply
 independent of that. (This paragraph read "this collector does not compact by
 default" , **five weeks** after the default moved — compaction
 has been on by default since ****
 (`ZgcRealHeap::relocation_requested_by_default` in `gc/src/zgc.rs`), pinned by
 `compaction_is_on_by_default_and_zero_is_the_kill_switch`. It said "three
 months" , which was itself a drifted number in a sentence
 about drift.) The split's *reason* survives the flip, its premise does not. The large end has its own
 compactor, `CRATONVM_ZGC_HIGH_COMPACTION` (default on, `=0` is the kill
 switch), distinct from the low slide's `CRATONVM_ZGC_RELOCATE`. The practical consequence for sizing is that a
 workload dominated by large buffers is served from a region bounded below by
 `-Xmx / 8`, and one that allocates no large objects at all gives that region
 up again (the floor is a preference the small-object end may overrun rather
 than fail).
- The `zgc` feature is **on by default**, because the default `GcAlgorithm` is
 `Zgc` and that variant is `#[cfg(feature = "zgc")]`. A
 `--no-default-features` build has no ZGC at all and falls back to
 Generational; `-XX:+UseZGC` there warns and falls back too.

### ZGC switches

A flag that exists and is undocumented is the same defect class as a documented
flag that does nothing. The full generated
inventory is [`docs/config/flag-inventory.md`](config/flag-inventory.md) and the
token spellings are in [`docs/flag-tokens.md`](flag-tokens.md); what follows is
only what moved, with the reason, because a default that changes how often the
default collector runs is not a detail.

| Flag | Default | What it does, and why |
|---|---|---|
| `CRATONVM_ZGC_CENSUS` | **OFF** | Turns on the sweep-time reference-slot walk. See the census row above. |
| `CRATONVM_ZGC_CENSUS_ACCESS` | **OFF** | Adds the per-access arm, and implies `CRATONVM_ZGC_CENSUS` — asking for the dynamic composition and silently getting nothing because a second variable was unset is the same "enabled and inert" trap the gate exists to make visible. |
| `CRATONVM_ZGC_PAUSE_GCINFO_NO_USAGE` | **on** (`=0` kill) | A `ZGC Major Pauses` / `ZGC Minor Pauses` `GcInfo` (`getLastGcInfo`, the `end of GC pause` notification) carries all-zero pool usages before and after, as HotSpot 25's pause tracer records none (`Zs2ObBeanSurface`: `gcinfo_usage_before=zero`). The cycle beans keep the real figures. `=0`: the pause records carry the collection's real usage, as before. |
| `CRATONVM_ZGC_POOL_PEAK_AT_GC` | **on** (`=0` kill) | `ZGC Young Generation` / `ZGC Old Generation` `getPeakUsage` also takes the pools' usage at both edges of every collection, as HotSpot's ZGC cycle tracer records it (a query-time sample alone missed the pre-collection peak). `resetPeakUsage` resets it. `=0`: query-time peaks only. |
| `CRATONVM_ZGC_HOTSPOT_POOL_INIT` | **on** (`=0` kill) | `ZGC Young Generation`'s `MemoryUsage.getInit` is `MinHeapSize` (8M by default, `-Xms` when given) and `ZGC Old Generation`'s 0, as HotSpot 25's `ZServiceability` builds them. `=0`: young 0, old the startup commit. |
| `CRATONVM_ZGC_JMX_METASPACE_POOL` | **on** (`=0` kill) | On ZGC the non-heap `Metaspace` `MemoryPoolMXBean` (measured class metadata; `init` 0, `committed` = `used`, `max` `-XX:MaxMetaspaceSize` or -1; usage threshold supported, collection threshold not, `getCollectionUsage` null) is listed before the heap pools, its plain `Metaspace Manager` before the collectors (left out of `getGarbageCollectorMXBeans`), and every `GcInfo` carries a `Metaspace` key (cycle beans: the figure at each edge; pause beans: zeros). The edges sample only once a program has been handed the pool beans, and walk the class store only when the loaded-class census moved (never inside the pause). this switch keeps the `GcInfo` edge samples, and lists its own `Metaspace`-only pool (`committed` = `used`) only under that row's kill. `=0`: no edge samples (a cycle `GcInfo`'s `Metaspace` entry is the pool's usage at delivery). |
| `CRATONVM_ZGC_JMX_HOTSPOT_NON_HEAP_POOLS` | **on** (`=0` kill) | ZGC lists HotSpot 25's five non-heap `MemoryPoolMXBean`s (`CodeHeap 'non-nmethods'`, `CodeHeap 'profiled nmethods'`, `CodeHeap 'non-profiled nmethods'`, `Metaspace`, `Compressed Class Space`) and the plain `CodeCacheManager` / `Metaspace Manager` with/ i33/ms's figures, as every other backend does, so each pool bean and `getNonHeapMemoryUsage` (their sum) agree. A pause `GcInfo` carries a zero entry for all five; a cycle `GcInfo`'s `Compressed Class Space` entry (and its `Metaspace` `committed`) comes from the same edge walk as its `Metaspace` entry. `=0`:'s `Metaspace`-only list and `Metaspace Manager`, and its `committed` = `used` on the pool bean and the `GcInfo` entries (: the t1 cut kept the edge walk's committed under the kill). |
| `CRATONVM_ZGC_CODE_HEAP_INIT_HOTSPOT` | **on** (`=0` kill) | With the row above on, ZGC's three `CodeHeap '...'` pools each report HotSpot 25's `init` of 2555904 (`InitialCodeCacheSize`, 2496K, committed per heap at start), so `MemoryMXBean.getNonHeapMemoryUsage.getInit` is HotSpot's 7667712 instead of 2 MiB; the non-heap threshold samples carry the same `init`. G1 / Generational keep's figures. `=0`: 2 MiB on the non-profiled heap, 0 on the other two. |
| `CRATONVM_ZGC_GCINFO_CODE_HEAP_EDGES` | **on** (`=0` kill) | With `CRATONVM_ZGC_JMX_HOTSPOT_NON_HEAP_POOLS` on, a ZGC cycle `GcInfo` (`getLastGcInfo`, the cycle notifications) carries the three `CodeHeap '...'` entries sampled at the collection's two edges (the JIT's mapped code, one relaxed load per edge), as HotSpot 25 samples every pool at `gc_begin` / `gc_end`; they were rendered from the usage at delivery, so before == after and code installed after the collection was counted. Pause `GcInfo`s keep their zero entries. G1 / Generational unchanged. `=0`: rendered at delivery. |
| `CRATONVM_ZGC_METASPACE_FIRST_CYCLES` | **on** (`=0` kill) | A ZGC cycle `GcInfo` recorded before the `Metaspace` pool was first handed out keeps the class-store size at its edges (one length read, no walk) and gains the measured `Metaspace` key -- the class metadata of exactly the classes defined by then, one walk of that prefix of the class store -- when a `GcInfoBuilder` first names the pool (`MemoryImpl.getMemoryPools0`, or the first notification drain). `=0`: such a record keeps no key and reads the JMM's undefined usage (`init = max = -1`); HotSpot always has the figure. |
| `CRATONVM_ZGC_METASPACE_THRESHOLD` | **on** (`=0` kill) | A `Metaspace` usage threshold is checked when it is set and at the end of every collection (HotSpot 25: the same two points, not on class loading), so its sensor fires `MEMORY_THRESHOLD_EXCEEDED` and counts. The set-time crossing is delivered at the next drain point (see the next row; HotSpot's Service Thread delivers it at once). this switch adds the every-collection-end check against the edge sample. `=0`: only's checks (the sensor still fires). |
| `CRATONVM_ZGC_THRESHOLD_SET_DRAIN` | **on** (`=0` kill) | On ZGC a usage-threshold crossing that `setUsageThreshold` finds (any pool) raises the drain hint and  asks the delivery thread at once, so the notification is delivered without waiting for a collection or for the setting thread to allocate (: also for a non-heap pool such as `Metaspace`, whose set takes's arm since the dev merge). `=0`: it waits for a drain door (the next collection, or the 16 KiB occupancy poll of an allocating thread). |
| `CRATONVM_ZGC_METASPACE_PEAK_AT_GC` | **on** (`=0` kill) | The `Metaspace` pool's collection-edge samples are its peaks (`getPeakUsage` keeps the figure a collection saw after the classes are unloaded), and `resetPeakUsage` resets that peak. Also off with `CRATONVM_ZGC_POOL_PEAK_AT_GC=0`. `=0`: a query-time peak. |
| `CRATONVM_ZGC_GEN_FULL_REQUEST_MAJOR` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: a full request (`System.gc`, `jcmd GC.run`) makes the collection whole-heap (`Major Collection (System.gc)`), as HotSpot 25's generational ZGC does. Before, a heap with an old generation ran a YOUNG cycle for it: dead old objects survived it, their weak references stayed set and `-Xlog:gc` printed `Minor Collection`. Engagement: `majors_by_request=` on `[GC] zgc-gen-cost:`. |
| `CRATONVM_ZGC_GEN_YOUNG_SKIP_REFERENCES` | **on** (`=0` kill) | default ON , `Zt7CcYoungFinalize` 8192 10) answer HotSpot 25.0.3's young window `kept=true` / `finalized=false` only with it on (`=0`: `kept=false`).* Only with `CRATONVM_ZGC_GENERATIONAL=1`. A collection the heap predicts young (`ZgcRealHeap::arm_young_refs_strong`: the inputs of `collect_garbage`'s young-cycle test, read before the VM's pre-collection reference pass) treats references as strong, as HotSpot 25's minor does: the pass nulls and condemns nothing, so every marker traces the referents, a young referent survives and nothing is cleared or enqueued; a dead young finalizable object is kept (with its closure) for the next major instead of being resurrected for `finalize`. Never armed while a clear-all-soft rule is pending. A wrong prediction is sound either way (an armed cycle that runs whole-heap clears its referents one major later). Engagement on `[GC] zgc-gen-cost:`: `young_refs_strong_cycles=`, `young_refs_mispredicted=`, `young_fin_deferred=`. Page `zgc-zt3gn-young-cycles-process-references-and-finalizers-FIXED.md`; row `Zt3GnYoungRefs` / `Zt7CcYoungFinalize`. |
| `CRATONVM_ZGC_GEN_YOUNG_PREDICT_EXACT` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1` and the opt-in major rule `CRATONVM_ZGC_GEN_MAJOR_PROMOTED_PERCENT` (the headroom rule it also covered was retired in); changes nothing without it. The young-cycle prediction behind `CRATONVM_ZGC_GEN_YOUNG_SKIP_REFERENCES` evaluates that rule exactly (the function `collect_garbage` calls, without its counters) instead of predicting a major whenever it is set, so their young cycles keep young referents and defer young finalizers as HotSpot 25's minor does. `=0` restores t7/cc's fail-closed prediction (every collection under such a rule unarmed: `young_refs_strong_cycles=0`). Row `Zt3GnYoungRefs 8192 10` with `CRATONVM_ZGC_GEN_MAJOR_PROMOTED_PERCENT` set (its t9 row named the headroom rule, retired in). |
| `CRATONVM_ZGC_GEN_MAJOR_RULE_CAUSES` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`, on a heap with an old generation: a collection whose HotSpot cause is `Warmup` or `Proactive` (HotSpot 25's major-only director rules) runs whole-heap. Before, the cycle kind ignored the cause, so a warm-up step after a `System.gc` (which tenures every survivor) ran young and `-Xlog:gc` printed `Minor Collection (Warmup)`, a line HotSpot does not print. The young-cycle prediction (`CRATONVM_ZGC_GEN_YOUNG_SKIP_REFERENCES`) sees the same rule. Engagement: `majors_by_rule_cause=` on `[GC] zgc-gen-cost:`. |
| `CRATONVM_ZGC_GEN_YOUNG_COMPLEMENT` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: a young cycle sweeps its nursery as the complement of its live set (a start bit with no mark bit is garbage: an address and a header store, never a header read) instead of one object at a time. t12 rows on `Zr1GnGenShape 64 400 200000 5 8 64`: CPU median 0.965x of `=0` over five interleaved pairs (max 0.976x), `zr1gn-check:` SAME as HotSpot, sweep per minor 2.5x / 7.8x / 3.5x lower. Engagement: `complement_sweeps=` (= `minor_cycles`), `complement_refusals=` and `complement_last_refusal=` on `[GC] zgc-gen-cost:`. |
| `CRATONVM_ZGC_GEN_HIGH_YOUNG_LIVE` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: a whole-heap cycle leaves its YOUNG survivors in the large-object region (allocations of 64 KiB or more) out of the old live figure, because the young cycles after it visit and count them (they lie above every young floor). They were counted twice, then a third time once promoted, until the next major: a heap of large arrays read up to twice its live set, so the live-bytes trigger fired early and the near-full soft clear saw a full heap. |
| `CRATONVM_ZGC_GEN_FLOOR_ARM_HIGH_OLD_LIVE` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1` and young cycles on the floor-bounded sweep (`CRATONVM_ZGC_GEN_OLD_BITMAP=0` or `CRATONVM_ZGC_GEN_YOUNG_AGED_SWEEP=0`): a whole-heap cycle leaves its OLD survivors in the large-object region out of the old live figure as well, because the floor arm's young cycles sweep every base above the floor and count them themselves. They were counted twice until the next major (GN-18. No effect on the default generational arms (bitmap and aged sweep on). |
| `CRATONVM_ZGC_GEN_SYSTEM_GC_TENURES` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: the whole-heap cycle a `System.gc` door runs (with `CRATONVM_GC_SYSTEM_GC_TENURES_ALL`, default on, read on the collecting thread) ages every survivor straight to the promotion age (card + old-start bit, as an ordinary promotion), as HotSpot's full collection tenures live young data; the survivors used to stay young and were traced by up to `promotion_age - 1` more young cycles (GN-5). Engagement: `system_gc_tenures=` on `[GC] zgc-gen-cost:`. |
| `CRATONVM_ZGC_GEN_JIT_PROMOTION_FLOOR` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: the JIT reference-store plan publishes `promotion_age << 4` as its young floor, so a compiled reference store into any young receiver (age below the promotion age) skips the barrier helper, exactly the helper's own age test; it published age 0, so receivers of age `1..promotion_age-1` paid a call per store once the heap had an old generation (GN-7). Lowered before a lower promotion age, raised after a higher one. Deciding row: E-put of the generational proposal (`Zr1GnGenShape S1`, JIT on, CPU and `SP_REF_STORE_*` helper counts). |
| `CRATONVM_ZGC_GEN_YOUNG_POOL_LIVE` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1` and an old generation: the `ZGC Young Generation` pool counts the young survivors of the last collection (the live figure minus the last major's old live set and the promotions since) plus what was allocated since; the old pool the rest. It read 0 right after every minor while HotSpot's young pool holds the survivor pages (GN-11). Needs `CRATONVM_ZGC_YOUNG_POOL_SINCE_CYCLE` (default on). |
| `CRATONVM_ZGC_WARMUP_EXPLICIT_DOOR` | **on** (`=0` kill) | ZGC: a collection run for a `System.gc` / `jcmd GC.run` request (read on the collecting thread) clears the warm-up bit a poll may have raised, so it is neither a warm-up step (`warmup_cycles_done`) nor director warmth; HotSpot counts only `Warmup`-cause cycles. The next poll raises the bit again if the step is still due. Allocation-failure collections still count (zt1tp item 7). Deciding rows: Q6 of `t3-tp-report.md`, `Zs1TpWarmupSteps sysgc`. |
| `CRATONVM_ZGC_GEN_ESCALATE_WEAK_MINOR` | **off** (`=1` opt-in) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: a young cycle that freed under an eighth of the nursery budget (`CRATONVM_ZGC_GEN_NURSERY_PERCENT`) forces the next cycle to a major; off, only a young cycle that freed NOTHING escalates (zr's rule), so near full a minor that frees a few KiB repeats until an allocation fails. Whatever the switch, `[GC] zgc-gen-cost:` counts `weak_minors=` (young cycles that freed under 1 % of the capacity), `weak_minor_max_run=` (the longest run of them in a row; a major ends a run) and `weak_minor_escalations=`. Deciding rows: R1/R2 of the generational proposal -- flip only if `weak_minor_max_run` exceeds a few with the switch off and the switch lowers CPU. The same line's new `minor_stream_us=` / `major_stream_us=` (GN-10) book the mark-bit clear and the young pre-mark inside `*_mark_us`; `minor_sweep_walk_us=`  is the young-aged walk's time over 64 KiB grains that held no non-old base, inside `minor_sweep_us` (`major_sweep_walk_us` is 0: a whole-heap sweep has no such walk). The grain summary that skipped those grains (GN-10's opt-in young summary) was retired: walk + pre-mark + stream were 12 % of the R1/R2 minor pause, under its 25 % bar. |
| `CRATONVM_ZGC_GEN_EMPTY_MINOR_NEEDS_PROMOTION` | **on** (`=0` kill) | Only with `CRATONVM_ZGC_GENERATIONAL=1`: a young cycle that freed nothing forces the next collection to a major (zr's escalation) only when something was promoted since the last major beyond that major's own promotions, when the cycle examined no live young object, or on the floor-bounded sweep arm. HotSpot 25's generational director has no such rule (a minor is followed by a major only by its `rule_major_*` rules or an allocation stall for old), so a program that fills the heap with live data after a `System.gc` runs minors there; here the first empty minor of the fill forced `Major Collection (Allocation Rate)` (t12 defect 3, `Zt12Gn4SoftFree minor`: CVM `majors=1` on 8 of 8 attempts, HotSpot `majors=0`). Engagement: `empty_minor_escalations_skipped=` on `[GC] zgc-gen-cost:`. `=0`: every empty minor escalates, as before. |
| `CRATONVM_ZGC_GEN_NURSERY_AFTER_WARMUP` | **on** (`=0` kill) | md`).* Only with `CRATONVM_ZGC_GENERATIONAL=1` and the warm-up rule on (`CRATONVM_ZGC_WARMUP`): the nursery clause (`CRATONVM_ZGC_GEN_NURSERY_PERCENT`) waits until the three `Warmup` cycles have run, as HotSpot 25's director runs its warm-up majors at 10 / 20 / 30 % of the soft maximum before any allocation-rate cycle. Its budget (a tenth of the heap of new allocation) fired before the 20 % step, and with nothing old yet that cycle was whole-heap: `Zt16Gn6JmxYoungPool` read `Warmup`, two `Major Collection (Allocation Rate)`, `Warmup`, then the minor, where HotSpot reads three `Warmup` majors and the minor (and the extra majors tenured half of the probe's young survivor set). Engagement: `nursery_warmup_held=` on `[GC] zgc-nursery-trigger:` (collection intervals held). `=0`: the nursery clause fires from the first collection on, as before.
| `CRATONVM_ZGC_TIMER_NOT_WARMUP` | **on** (`=0` kill) | ZGC: a cycle the director tick's `Timer` rule asked for (`-XX:ZCollectionInterval`) clears the warm-up bit an allocation poll may have raised before the tick's request landed, so it is neither a warm-up step (`warmup_cycles_done`) nor director warmth; HotSpot counts only `Warmup`-cause cycles and the cycle reports `Timer`. The next poll raises the bit again if the step is still due (`zgc-zt7tg-*` item 3). Only reachable with `-XX:ZCollectionInterval` on a heap that allocates. |
| `CRATONVM_ZGC_TICK_WITHDRAW_OWN_BIT` | **on** (`=0` kill) | ZGC: a director tick request whose pause lost to another thread's withdraws its cause bit only while the bit is its own (the request charged it and no collection completed since). `Proactive` is also the bit an allocation poll's director charges, so the t7 withdrawal could clear a poll's `Proactive` for the NEXT collection (`zgc-zt8x5-*` item 8). Reachable only with the opt-in `CRATONVM_ZGC_DIRECTOR_IDLE_TICK=1`; for `Timer` (no other writer) nothing changes. |
| `CRATONVM_ZGC_TICK_STOP_ABORTS` | **on** (`=0` kill) | ZGC: a director tick collection reads the director stop (`stop_zgc_director_tick`, which the launcher takes before each `gc,exit` summary) before each of its attempts and again between its request and its pause. After the stop no attempt starts, and a request that charged its own `Timer` / `Proactive` cause bit takes it back, so the bit labels no later collection (`t10-x7-report.md` R1: the t9 job retried up to three times without reading the stop). A pause already running finishes. Reachable only with `-XX:ZCollectionInterval` or the opt-in idle tick. `=0`: the t9 tick job. |
| `CRATONVM_ZGC_COLLECTION_INTERVAL_ONLY` | **on** (`=0` kill) | ZGC: honour `-XX:+ZCollectionIntervalOnly` (HotSpot 25: only the timer rule starts a cycle). `needs_gc` answers no to every allocation-polled clause (warm-up, threshold, headroom, allocation budget, nursery, the director's rules) and the idle proactive tick stands down, so a cycle starts only from the `Timer` tick or an allocation that fails (`Allocation Stall`). Local 25.0.3 `-Xmx256m` churn: 34 `Allocation Stall` cycles and no `Warmup`; with `-XX:ZCollectionInterval=1` also `Timer` cycles. Inert without the flag. The VM's occupancy-classified forced doors still collect (`zgc-zt10tg3-*`). `=0`: the flag is parsed and ignored. |
| `CRATONVM_ZGC_TIMER_SKIPS_STALL_CYCLES` | **on** (`=0` kill) | ZGC: an allocation stall's collection (the collecting thread marked by its forced site, `gc_quiescence::with_allocation_stall_door`) does not restart the `Timer` rule's clock (`ZTimer::note_cycle_end_as`). HotSpot 25 runs a stall's collection as a minor, and its major timer reads the old generation's last cycle, so with `-XX:ZCollectionInterval=1` a churn that stalls several times a second still gets a `Timer` cycle each second (local 25.0.3, `-XX:+ZCollectionIntervalOnly`: causes `[Allocation Stall, Timer]`); here every stall restarted the clock and no `Timer` cycle came (row TG3-O4). Only reachable with `-XX:ZCollectionInterval`. `=0`: every whole-heap cycle restarts the clock. |
| `CRATONVM_ZGC_INTERVAL_ONLY_OCCUPANCY_DOORS_STALL` | **on** (`=0` kill) | ZGC, only with `-XX:+ZCollectionIntervalOnly` (under `CRATONVM_ZGC_COLLECTION_INTERVAL_ONLY`). A collection at one of the VM's occupancy-classified forced doors (the native-boundary pressure door after a refused allocation, the refill gate's wedge breaker) is an allocation stall: cause `Allocation Stall`, the `Timer` clock left alone. HotSpot's director starts only `Timer` cycles there; these doors were labelled `Allocation Rate` (no rule is ever pending under the flag), so `--compatible`, whose natives allocate behind the pressure door, printed a rule cause (row `tg6_i1_c` `rule-cause=true`, HotSpot `false`). `=0`: `Allocation Rate`, as t14. |
| `CRATONVM_ZGC_TICK_WITHDRAW_KEEPS_POLL_PROACTIVE` | **on** (`=0` kill) | * ZGC, with the director tick. An allocation poll whose director asks for `Proactive` while the bit is already set (the tick's request charged it) marks a co-claim for that pending collection; the tick's withdrawals (at the director stop, `withdraw_tick_cycle_on_stop`, and after a lost pause, `withdraw_tick_cycle_if_answered`) then spend the tick's claim but leave the bit, which is the poll's cause too. `=0`: the withdrawal drops it, as t20. |
| `CRATONVM_ZGC_UNLOAD_CLASS_NAME_MEMO` | on (`=0` kill) | ZGC only: the class-unload transaction (`unload_dead_class_metadata`) drops the `Class.getName` memo rows (`CRATONVM_CLASS_GET_NAME_MEMO`) of the classes it removed and releases their JNI global roots. Each row is an `Object[2]` holding the mirror's name String and the interned binary name, and the JDK's `postDefineClass` -> `getPackageName` -> `getName` fills one for every class `defineClass` defines, so every unloaded class used to leave 1 `Object[]` + 2 Strings live for good (`Zt7ClClassNames`: 143 B/define, HotSpot 0). Not Java-visible (an unloaded class id is never named again). Read per unload transaction that removed classes. Generational and G1 unchanged. |
| `CRATONVM_PERF_ATTACH_FOREIGN` | **on** (`=0` kill) | Every collector: `jdk.internal.perf.Perf.attach0(<pid>)` for ANOTHER VM's id maps that VM's published perf data read-only (Unix: `<tmp>/hsperfdata_<user>/<pid>`, a regular file; Windows: the named mapping `hsperfdata_<user>_<pid>`, sized by its backing file), as HotSpot's `PerfMemory::attach` does for a foreign id; jvmstat's local monitoring (`MonitoredHost.getMonitoredVm`, and with it `VirtualMachine.list`'s display names) reads other VMs through it. The mapping is recorded per VM and unmapped by `Perf.detach` (the cleaner `Perf.attach` registers); this VM's own view is never unmapped. Only this user's VMs. No such VM: the zero-capacity buffer, as before (HotSpot throws there; that difference is `zgc-zt10pl2-*`). `=0`: the zero-capacity buffer for every foreign id. Probe `Zt10Pl2ForeignAttach`. |
| `CRATONVM_PERF_DATA_IN_MEMORY_FALLBACK` | **on** (`=0` kill) | default ON ).* Every collector: when the perf-data file cannot be published (an unsafe or unwritable `hsperfdata` directory), keep the image in process memory (`create_in_memory_for_vm`) so `Perf.attach(0)`, the in-process `sun.management` counters and the sampler still work, as HotSpot 25's `PerfMemory::create_memory_region` reverts to non-shared memory (`create_standard_memory`) on POSIX and Windows. A name another VM of this process already published (a CratonVM-only case: a process hosting many VMs) gets no image unless `=1`. |
| `CRATONVM_PERF_ATTACH_MISSING_THROWS` | **on** (`=0` kill) | rows `pl4_fa_missing` / `_missingC`).* Every collector: `jdk.internal.perf.Perf.attach0(<id>)` for an id with no perf data at all (no secure `hsperfdata_<user>` directory of this user, or no regular non-empty `<id>` file in it) throws HotSpot's `IllegalArgumentException` (`Could not map vmid to user name` on Windows, `... user Name` elsewhere, as `PerfMemory::attach`) instead of answering a zero-capacity buffer. Data that exists but cannot be mapped still answers the zero-capacity buffer. Needs `CRATONVM_PERF_ATTACH_FOREIGN`. `=0`: the zero-capacity buffer, as before. |
| `CRATONVM_PERF_HRT_QPC_FREQUENCY` | **on** (`=0` kill) | * Windows only, every collector, both modes: `sun.os.hrt.frequency` and `jdk.internal.perf.Perf.highResFrequency` are the performance counter's frequency (`QueryPerformanceFrequency`, HotSpot's `os::elapsed_frequency` there: 10000000), and every tick counter (`sun.os.hrt.ticks`, `sun.gc.collector.<n>.time` / `lastEntryTime` / `lastExitTime`, `sun.rt.safepointTime` / `safepointSyncTime` / `applicationTime`, `sun.threads.vmOperationTime`, `sun.cls.time` and the class-trace timers, `java.ci.totalTime`, `sun.ci.standardTime` / `osrTime`) and `Perf.highResCounter` are scaled from the VM's nanoseconds to it (`cratonvm_types::perf_ticks`; exact at 10 MHz). Elsewhere the unit stays nanoseconds, HotSpot's there. Rows `pl10_hrt_*` (`Zt21Pl10PerfValues hrt`). `=0`: 1000000000 on every OS, as before. |
| `CRATONVM_ZGC_DEFINE_MIRROR_RESERVED_EVERY_DEFINER` | **on** (`=0` kill) | ZGC only (with `CRATONVM_ZGC_DEFINE_MIRROR_RESERVED` on): the other definers reserve the mirror before the define too -- `ClassLoader.defineClass0` (`Lookup.defineClass` / `defineHiddenClass`), the `--compatible` `ClassLoader.defineClass` / `defineClassN` backend / `Unsafe.defineClass` / `defineAnonymousClass` / `URLClassLoader` local define / `Lookup.defineClass` / `defineHiddenClass[WithClassData]` bodies, and the service loader's embedded-jar define; the protection domain is re-read across the reservation. A spent ladder is `OutOfMemoryError: Java heap space` with nothing defined. |
| `-XX:AllocatePrefetchStyle`, `-XX:AllocatePrefetchLines`, `-XX:AllocateInstancePrefetchLines`, `-XX:AllocatePrefetchDistance`, `-XX:AllocatePrefetchStepSize` | accepted, **no effect** | HotSpot C2's TLAB-allocation prefetch knobs. The launcher accepts them silently (as HotSpot accepts a valid value) and nothing reads them; the JIT's own allocation prefetch is the opt-in `CRATONVM_JIT_ZGC_ALLOC_PREFETCH` family. A malformed or out-of-range value is not refused (HotSpot refuses it). See . |
| `CRATONVM_ZGC_RELOCATE_SIZE_TABLE` | **on** (`=0` kill) | The ZGC slide reads each low-region survivor's header once, in the page census (`logical_pages`), and keeps its size plus a "no reference slots" bit in a side table aligned with the live set (4 bytes per survivor, freed with the slide). The partition takes sizes from it, and the post-slide reference rewrite and `live_ceiling` screen serve a primitive array without reading its header; an object with reference slots still re-reads its post-slide header (the walkability screen). Engagement: `table_skipped=` on the `CRATONVM_DBG_ZGC_REWRITE=1` line. |
| `CRATONVM_ZGC_SWEEP_SIZE_HINTS` | **on** (`=0` kill; needs `CRATONVM_ZGC_RELOCATE_SIZE_TABLE`) | When a slide is expected, the ZGC bitmap sweep records each low-region survivor's size cell (base + 4-byte cell, ~12 bytes per survivor, freed with the slide) and the slide's page census takes it instead of reading the header a second time. A hint is used only for the exact base it names, so an arm that records nothing costs a header read, never a wrong size. Engagement: `census_hinted=` on the `CRATONVM_DBG_ZGC_REWRITE=1` line. |
| `CRATONVM_ZGC_SLIDE_PIN_BY_BASE` | **on** (`=0` kill) | The low slide's pin screen also drops the page of the OBJECT a pin lies in (an interior pin on page k+1 into an object based on page k used to let the object move), and the high slide honours a pin one past an object's end, the rule `resolve_interior_for_pin` already applies. Engagement: `pins_by_base=` on `[GC] zgc-relocate:`. |
| `CRATONVM_ZGC_RELOCATION_SET_BOOKS_FINAL` | **on** (`=0` kill) | The relocation-set telemetry (JFR `jdk.ZRelocationSet`, `targeted_pages=`, the pressure tier's selected live bytes) books the set the slide relocates, after the pin screen, the selective cycle gate and the cost gate; a declined cycle books `relocate=0`. `=0` books the selector's answer as before. |
| `CRATONVM_ZGC_TARGET_EXEMPTION_AFTER_PINS` | **on** (`=0` kill) | The cost gate and the selective empty-set decline exempt a targeted cycle (`CRATONVM_ZGC_TARGETED_COMPACTION`, deleted byso no production cycle is targeted and this switch is inert) only while a targeted page survived the pin screen. `targets_pin_dropped=` counts the cycles it changed. |
| `CRATONVM_ZGC_SWEEP_SKIP_DEAD_HEADERS` | **on** /zb (`=0` kill) | The ZGC bitmap sweep no longer zeroes the 16-byte header of each dead low-region object (one read-for-ownership miss per dead object; HotSpot writes no dead object either). The free spans are computed from survivors only, every reader of arena bytes is registry or free-list gated, and every hand-out zeroes what it hands out, so no answer changes. With the store gone the dead side of the pass is a popcount per bitmap word, and the region step (`CRATONVM_ZGC_SWEEP_LIVE_PROPORTIONAL`) skips 32 KiB blocks with no survivor. z5a: -20 % on `Zr3JaRefArrayAlloc 1 10 64 prim 400`. Set `=0` on a run hunting a stale reference: the zeroed header is what the "Stale pointer detected" fallbacks and `reclaim_guard`'s `ClassId(0)` gate read. Engagement: `dead_headers_skipped=` on `[GC] zgc-alloc-sweep:`; set explicitly, `--verbose:gc` also prints `[GC] zgc-sweep-skip-dead-headers:` per cycle. |
| `CRATONVM_JMOD_LAZY_INDEX` | **on** (`=0` kill) | Not a GC switch; listed here with the round's boot-footprint rows.* A JMOD on the boot class path is indexed from its ZIP central directory alone, and an entry's local header is read only when that entry is served (`classloading/src/jmod_index.rs`). `zip::ZipArchive::new` (zip 2.4.2) reads every entry's local header at open, which faults in about one page per entry of a mapped JMOD: about 47 MB of a Hello world's working set on a JDK that ships `jmods/` (70 files). Answers are the same as the `ZipArchive` path's: names, class index, and the bytes of every entry (a unit test compares both arms on every entry of every JDK 25 JMOD). A JMOD the index does not model (ZIP64, encryption, a method other than stored/deflated, a non-ASCII name, a ZIP64/AES/Unicode-path extra field, a prefixed archive) keeps the `ZipArchive` path. |
| `CRATONVM_JAR_LAZY_INDEX` | **on** (`=0` kill) | Not a GC switch; listed with the boot-footprint rows.* A plain class-path jar is opened from its ZIP central directory alone, with the same index as `CRATONVM_JMOD_LAZY_INDEX` (`classloading/src/jmod_index.rs`), and an entry's local header is read only when that entry is served. `zip::ZipArchive::new` reads every entry's local header at open, one page per entry of a mapped jar: a class path of 30 jars (363 MB, 90 000 entries) had 523 MB of working set after a one-resource read from each, 143 MB with the index (Windows, `JarProbe`, output SAME, CPU equal or lower). Class and resource bytes, existence, listing and the multi-release version set answer from the index; signed-jar verification and the nested-archive rows build the `ZipArchive` on first use. A fat jar, and a jar the index does not model (ZIP64, encryption, a non-ASCII name, a prefixed archive), keep the old open. |
| `CRATONVM_CLASS_CODE_COMPACT` | **on** (`=0` kill) | Not a GC switch; listed with the round's per-class footprint rows.* At define, every byte view a decoded member attribute holds into the class file (each method's `Code` bytecode, the `StackMapTable` and unknown attributes nested in it, unknown member attributes) is copied into one compact per-class buffer (`compact_member_attribute_views`, `classloading/src/class_manager.rs`), so the class's metadata stops pinning the whole class file: ~0.56 KB kept instead of ~4.1 KB for a java.base class. The bytes are the same; only the buffer behind each view changes. Skipped for a class file backed by an external mapping (a stored JAR entry). The saving shows when the class-bytes cache does not hold the file either (`CRATONVM_BOOT_CLASS_BYTES_REFETCH`, or past the cache's 16 MiB FIFO cap). |
| `CRATONVM_BOOT_CLASS_BYTES_REFETCH` | **on** (`=0` kill) | Not a GC switch.* A class the boot loader defines from its own class path (the runtime image, a JMOD, `-Xbootclasspath/a`) keeps no copy of its class file in the class-bytes cache; its define-time fingerprint stays. Every reader of a defined class's file (`retransformClasses` / JFR retransform bases, the redefine `ClassFileLoadHook`'s old bytes, `Class.getAnnotatedSuperclass`, a defined class's own `.class` resource, the CDS dump, the debugger's `SourceDebugExtension`) now asks `ClassManager::defined_class_bytes`: the cache, else a re-read through the delegation chain that answers only when the bytes match the fingerprint. HotSpot keeps no class file for these classes either (`InstanceKlass::_cached_class_file` is for a retransformable agent's classes). With `CRATONVM_CLASS_CODE_COMPACT`, ~3.5 KB per boot class; positive control: `ClassManager::class_bytes_refetch_released`. Page: as above. |
| `CRATONVM_JIMAGE_PACKAGE_INDEX` | **on** (`=0` kill) | Not a GC switch; every collector.* A `lib/modules` jimage on the class path is indexed by package (~900 entries, a module number each) instead of by class (~27 000 `String` pairs, ~5 MB written at every boot); a class is confirmed by the image's own perfect-hash lookup. An image with a package in two modules keeps the per-class map. `=0`: the per-class map for every image, as before. |
| `CRATONVM_JIMAGE_DIRECT_MAP` | **on** (`=0` kill) | Not a GC switch.* `jdk.internal.jimage.NativeImageBuffer.getNativeMap` answers a direct `ByteBuffer` (`DirectByteBuffer(long, long)`, the JNI constructor) over a read-only mapping of `lib/modules`, made once per path for the life of the process, as HotSpot answers its libjimage mapping. The `=0` arm copies the whole ~145 MiB image into a Java `byte[]` held for the life of the VM: a live huge array on the Java heap, and a `jrt:/` mount under `-Xmx` below ~160 MB threw `OutOfMemoryError` where HotSpot runs. A mapping that fails falls back to the copy. |
| `CRATONVM_MIMALLOC_ARENA_MAX_OBJECT_KB` | **64** (default ON; `=0` / `off` keeps mimalloc's own 2 GiB cap; any other number is the cap in KiB) | Linux launcher only. A pre-`main` hook (`.init_array.00100`) installs a default for mimalloc's `arena_max_object_size`, so only its 64 KiB small pages are carved from the eager, huge-page-advised arena; the 512 KiB medium pages, 4 MiB large pages and singleton blocks get their own OS mapping, which costs only the 4 KiB pages they touch and goes back on free. Those pages are per thread and per size class and mostly empty at boot, so on the arena each one held whole 2 MiB huge pages. Host rows (8 interleaved rounds): Hello -87 MB, 3000 classes -91, JIT -78, churn -75, GC-heavy -71 against the old default, at +5..7k faults (lazy commit: +18k) and CPU within -8..+3 %; `=2048` (medium pages on the arena too) saves 55-73 MB. An explicit `MIMALLOC_ARENA_MAX_OBJECT_SIZE` wins (mimalloc reads it in BYTES unless it carries a unit). `CRATONVM_GC_STATS` prints `arena_max_object=<default\|env\|off> arena_max_object_kb=` on the `[cratonvm] mimalloc:` line. |
| `CRATONVM_MIMALLOC_LAZY_ARENA_COMMIT` | off (opt-in `=1`, or `force`) | Five interleaved host rounds put its CPU at 0.95 s against 0.79 s eager on `Zr7RsBoot classes 3000` (+20 %) and 0.53 against 0.51 on boot. `MIMALLOC_ALLOW_THP=0` on the eager arm cost the same, so both the CPU (about 35k extra 4 KiB first-touch faults) and the ~90 MB RSS saving are the huge pages'. That is over the 1.05x bar for a default; the RSS side is now `CRATONVM_MIMALLOC_SPARSE_BLOCK_MMAP`'s job. With the switch set, the `cratonvm` launcher on Linux/macOS (the only binary that installs mimalloc) defaults mimalloc's `arena_eager_commit` to `0` from a pre-`main` constructor. With mimalloc's own default (`2`, eager on an overcommit OS) the first 1 GiB arena is committed up front and so `madvise(MADV_HUGEPAGE)`d by mimalloc, and on a THP=`madvise` host every touched 2 MiB of the allocator became a huge page: 141 MB of a 209 MB Hello world. An explicit `MIMALLOC_ARENA_EAGER_COMMIT` still wins, under any spelling mimalloc accepts (it matches case-insensitively and takes the legacy `MIMALLOC_EAGER_REGION_COMMIT`; /rv8 the hook no longer forces one it did not spell itself, `=force` restores that); environment only (it is read before `main`). The `CRATONVM_GC_STATS` summary prints `[cratonvm] mimalloc: lazy_arena_commit=<default|env|late|off|not-run> arena_eager_commit=<n>`. |
| `CRATONVM_MIMALLOC_SPARSE_BLOCK_MMAP` | `boot` since FP-SPARSE-BOOT-FLIP (`=0` kills; wider opt-ins `=1` / `zeroed`, or `=all` for plain allocs too; threshold `CRATONVM_MIMALLOC_SPARSE_BLOCK_MIN_KB`, default 1024, floor 64) | Linux launcher only: the global allocator is mimalloc behind a thin wrapper. With the switch, every `alloc_zeroed` of at least the threshold (alignment up to a page) is served from its own anonymous `mmap`, advised `MADV_NOHUGEPAGE`, instead of mimalloc's arena, which the eager default commits and `madvise(MADV_HUGEPAGE)`s (a big zeroed block written sparsely then faults in every 2 MiB it touches, and a reused arena block is memset in full). The mapping is zero-filled lazily in 4 KiB pages, `realloc` is `mremap` (no copy), a shrink below the threshold moves back into mimalloc, and `dealloc` is `munmap`; a block's owner is decided by mimalloc's own page map (`mi_is_in_heap_region`), never by the mode. The wider modes stay opt-in because they reach every collector's and every crate's big zeroed blocks; the ZGC bitmaps have their own default-ON lever, `CRATONVM_ZGC_SIDE_TABLE_NO_THP`. Environment only (latched at the first allocator call); `libcratonvm` / `cratonvm-embed` use their host's allocator. `CRATONVM_GC_STATS` prints `[cratonvm] mimalloc-sparse-blocks: mode=<off|zeroed|all|not-installed> min_kb= big_allocs= big_zeroed_allocs= big_zeroed_kb= big_live_kb= big_live_peak_kb= mapped= mapped_live_kb= mapped_peak_kb= remaps= map_failed=`; the `big_*` counters run in every mode, so the default arm already says how much of the arena big blocks held. Note: the mapping modes read as `off` on a mimalloc v2 backend (`mi_version < 300`): v2's `mi_is_in_heap_region` stops at 48 TiB, so the ownership-by-address rule could unmap a mimalloc segment placed above it. |
| `CRATONVM_MIMALLOC_SPARSE_BLOCK_MMAP=boot` (budget `CRATONVM_MIMALLOC_SPARSE_BLOCK_BOOT_COUNT`, default 64; `0` maps nothing) | **default ON** since FP-SPARSE-BOOT-FLIP (`=0` kill) | Mode `zeroed` with a budget: only the first N big zeroed blocks of the process get their own `MADV_NOHUGEPAGE` mapping (the boot's long-lived tables: shadow stacks, the class-id side tables, jimage-sized maps); later ones, the per-cycle scratch that made mode `1` cost +5 % CPU on a GC-heavy row (zr xmt), stay in mimalloc. The budget is latched at the first allocator call, a freed block does not return it, and  a mapping the kernel refuses gives it back. `[cratonvm] mimalloc-sparse-blocks:` adds `boot_budget_left=` / `boot_declined=`. |
| `CRATONVM_TIER_C2_STANDBY` (`_DEPTH`, default 4, floor 1; `_SCALE`, opt-in) | off (opt-in `1`/`on`) | Every C2 compile worker but the first is spawned parked before its first allocation (a parked thread owns no mimalloc pages; the zs s6a `TIER_C2_THREADS=1` row put three C2 threads' pages at 7-13 MB of boot RSS) and is promoted for good when an enqueue leaves `_DEPTH` requests on the C2 lane; under `_SCALE` the k-th promotion waits for `_DEPTH x` the live workers (with `_DEPTH=2`, the shape of HotSpot's `UseDynamicNumberOfCompilerThreads`). Shutdown and a restart release parked workers. Collector-independent. `[jit] c2-standby: depth= scale= started= promoted=` under `CRATONVM_DBG_RSS_BY_MAPPING`. Not host-measured yet: rows in thereport. |
| `CRATONVM_JIMAGE_SKIP_DIRECTORY_RECORDS` | **on** (`=0` kill) | A `lib/modules` runtime image on the class path leaves its `/packages/<package>/<module>` and `/modules` directory records out of the resource index (`resource_to_modules`) and the module list: libjimage's package table and `jrt:/`'s directories are not resources, and `packages` / `modules` are not modules. Before, `find_resource("java.lang/java.base")` read the `/packages` record, so any VM resource door that falls back to the class path could answer a name HotSpot answers `null`. Saves ~2 300 index entries (~0.45 MB) a boot; the `jrt:` file system reads the image directly and is unaffected. Every collector. Probe `Zt2FpJimageDirRecords`. `=0`: indexed as before. |
| `-XX:SoftMaxHeapSize=<size>` | `-Xmx` | ZGC only, as on HotSpot: the size the warm-up rule (10/20/30% of it) and the `CRATONVM_ZGC_RATE_TRIGGER` rules aim under; printed as `Soft Max Capacity:` in `-Xlog:gc+init`. Clamped to `-Xmx`. A goal, not a limit. The legacy 75% live-bytes threshold still reads `-Xmx`. |
| `CRATONVM_ZGC_GEN_JMX_YOUNG_BELOW_FLOOR` | **on** in the mode (`=0` kill) | default ON since: with it CVM answers `young_holds_survivors=true` deterministically (t20 `gn7_JY_1j` / `_1jc`, t21 `pl10_JY_1jc`), HotSpot 25 answered `true` in 5 of its 9 runs of `Zt16Gn6JmxYoungPool` (its own answer depends on whether its tenuring promoted the held set), the kill `false`; the same rule as `CRATONVM_ZGC_GEN_JMX_MAJOR_YOUNG` after a major.* Only with `CRATONVM_ZGC_GENERATIONAL=1`: while the last collection was a young cycle on the young-aged sweep, the JMX `ZGC Old Generation` pool leaves out the young survivors below the floor that cycle measured (they count in `ZGC Young Generation`, as after HotSpot 25's minor); the next major lowers it. `=0`: they count old (the t6 `CRATONVM_ZGC_GEN_YOUNG_POOL_LIVE` figure). |
| `CRATONVM_ZGC_GEN_JMX_MAJOR_YOUNG` | **on** (`=0` kill) | * Only with `CRATONVM_ZGC_GENERATIONAL=1`: while the last collection was a whole-heap cycle, the JMX `ZGC Old Generation` pool leaves out the survivors that cycle's sweep left young by age below the large-object region (`ZSweepShard::gen_young_low_bytes`); they count in `ZGC Young Generation`. HotSpot 25's major runs a young collection that tenures by age, so after a `Warmup` / `Proactive` / rule major its young pool keeps them; only its `System.gc` pre-clean promotes every survivor (here too: that sweep ages them all to the promotion age, so the figure is 0). Before this, the old live figure held them and the young pool read ~0. Also applies before anything was promoted. A young cycle resets the figure (its below-floor survivors are `CRATONVM_ZGC_GEN_JMX_YOUNG_BELOW_FLOOR`'s). Rows `pl10_JM_*` (`Zt16Gn6JmxYoungPool 100 8 major`). `=0`: they count old, as before. |
| `CRATONVM_ZGC_COLOR_FLIP` | **on** (follows `CRATONVM_ZGC_CONCURRENT_RELOCATE`; `=0` kills it; acts only under `CRATONVM_ZGC_LOAD_BARRIER=colored`) | The ZGC color flip: a concurrent cycle (`CRATONVM_ZGC_CONC_START` / `CRATONVM_ZGC_CONCURRENT=1`) makes its mark bit (`Marked0` / `Marked1`, alternating) the good color at the mark-start pause and `Remapped` again at the closing pause, so the first load of each colored slot per phase takes the barrier's slow path (marks the target while marking, self-heals the slot with one CAS). Both JIT tiers test a loaded reference element against the heap's bad-mask cell and call `jit_aaload` on a bad word instead of the pinned inline decode (: an inline compact reference field load likewise, calling `jit_getfield`;: in spliced single-pass bodies too) (`CRATONVM_ZGC_INLINE_LOAD_BARRIER=0` still sends every element load to the helper). SATB stays on and relocation stays stop-the-world, so output must not change. The census line (`CRATONVM_DBG_ZGC_LOAD_BARRIER=1`) carries `lb_color_flip= lb_flips_mark= lb_flips_remap=`; compiled engagement shows as `zgc-color-flip-aaload` lines under `CRATONVM_DBG_JITC=1`. referent` keep-alive (`Reference.get` interpreted, compiled, native or through a handle / reflection / `Unsafe` slot-0 read, JNI `GetObjectField` of the referent) marks the referent through the load barrier's mark step instead of the SATB pre-barrier; census key `lb_referent_keep_alive=`. Without the flip it is the SATB pre-barrier as before. |
| `CRATONVM_ZGC_REGION_RELOCATE` | **on** (follows `CRATONVM_ZGC_CONCURRENT_RELOCATE`; `=0` kills it) | The low slide's evacuating arm (as `CRATONVM_ZGC_SLIDE_EVACUATE=1`, which it implies, with the same gate: a cycle after an allocation failure, on a pressure tier or without tail headroom slides instead) copies its survivors through a per-region relocation cycle: one forwarding table per selected region sized from its exact survivor count, regions claimed in address order, copy-then-install into the to-space window, each region sealed. Same copies and destinations as the evacuating loop. the `PointerMap` still reads the pairs. Under `-verbose:gc` one `[GC] zgc-rreloc:` line per drain (`rreloc_regions= rreloc_objects= rreloc_bytes= rreloc_stays= rreloc_halted= rreloc_alloc_stops= rreloc_refusals= rreloc_xcheck_bad= rreloc_cycles= rreloc_fallbacks=`; `rreloc_xcheck_bad` must stay 0). Unset or `=0`: today's slide, byte for byte. |
| `CRATONVM_ZGC_REMAP_IN_MARK` | **on** (follows `CRATONVM_ZGC_CONCURRENT_RELOCATE`; `=0` kills it) | Acts with `CRATONVM_ZGC_REGION_QUARANTINE` (the kept cycle) under `CRATONVM_ZGC_LOAD_BARRIER=colored` with `CRATONVM_ZGC_COLOR_FLIP=1`, on a cycle that closed a concurrent mark. The slide no longer rewrites, in its pause, a colored compact field or reference-array element that still carries the closing mark's color and names an object the kept cycle moved: the load barrier forwards such a word through the kept cycle and heals it, the next mark's markers forward and heal every slot they visit (the referent hole of a `Reference` included, healed but not traced), and the SATB pre-barrier logs the forwarded value; the cycle is released at that mark's end as R3 releases it. HotSpot's ZGC has no rewrite pass: its next mark remaps what the load barrier did not. Legacy cells, roots, statics and the VM's side tables are still rewritten in the pause. Refused (every slot rewritten) without the flip, after a stop-the-world mark, and in generational mode. Census `[GC] zgc-remap-in-mark: rim_*` (`CRATONVM_GC_STATS=1`). |
| `CRATONVM_ZGC_CONC_CLOSE_FORGETS_PAUSE_BUDGET` | **on** (`=0` kill; acts only on a cycle whose sweep ran after the release, i.e. under `CRATONVM_ZGC_CONCURRENT_SWEEP`) | md)).* A ZGC cycle that was marked concurrently and swept after the release does not feed the pause-target loop (`CRATONVM_ZGC_PAUSE_TARGET_MS`): its pause walked neither the mark's nor the sweep's span, so the loop's model (pause proportional to the span walked) has nothing to learn from it, and the allocation budget a stop-the-world cycle sized is dropped (back to `CRATONVM_ZGC_ALLOC_TRIGGER`'s percentage form, off by default). Under the concurrent profile the closing pause carries the root scan, the SATB replay and the VM reference round, and the loop read each long one as "walk less": the t20 `zc1_A2_cm_Z` row ran 66 cycles, 61 of them allocation-budget triggers sized down to 11-20 MB, against 11 on the stop-the-world arm (`collection_ms` 48.6 s against 31.2 s). HotSpot 25's ZGC has no pause-length trigger. Engagement `cpb_forgets=` on `[GC] zgc-markcontinue:` (`CRATONVM_GC_STATS=1`). `=0`: the loop is fed as before. Read at heap construction. |
| `CRATONVM_ZGC_STALL_MARK_REACHES_JOINED_PAUSE` | **on** (`=0` kill) | ZGC, with `-XX:ZCollectionInterval`. The allocation-stall classification reaches the cycle that serves the stall, not only a pause the stalled thread runs itself: the stalled thread raises a heap-side pending bit before its pause request and the next cycle's end takes it, so a stall that lost the stop-the-world race and took part in another thread's pause leaves the `Timer` clock alone too (`CRATONVM_ZGC_TIMER_SKIPS_STALL_CYCLES`). `=0`: the collecting thread's mark only. |
| `CRATONVM_ZGC_GEN_MINOR_TIMER` | **on** (`=0` kill; acts only in ZGC's generational mode with `-XX:ZCollectionIntervalMinor=<seconds>`) | HotSpot 25's `rule_minor_timer`: the director tick runs a young collection with cause `Timer` (`-Xlog:gc` `Minor Collection (Timer)`) whenever `ZCollectionIntervalMinor` seconds passed since the last collection of any kind ended (HotSpot's young `time_since_last`), after the major rules (`-XX:ZCollectionInterval`'s `Timer`, the idle `Proactive`) as `make_minor_gc_decision` comes after `make_major_gc_decision`. The request does not force a major; before the first promotion the cycle is whole-heap (`Major Collection (Timer)`), as every cycle of the mode is. Off the mode (the default single-generation heap has no young collection) the flag arms nothing. `=0`: the flag is parsed and ignored, as before. Rows `gn5_zim_*`. |
| `CRATONVM_ZGC_SWEEP_SIZE_MEMO` | **on** (`=0` kill; acts only with `CRATONVM_ZGC_SWEEP_SIZE_HINTS`, on a non-generational heap, and on a sweep inside the pause) | And one rename, which is the other half of the same defect class:
`CRATONVM_ZGC_GEN_HEADER_ZERO` → **`CRATONVM_ZGC_SWEEP_HEADER_ZERO`** and
`CRATONVM_ZGC_GEN_DEAD_RUNS` → **`CRATONVM_ZGC_SWEEP_DEAD_RUNS`**, when the
optimisations stopped being scoped to young cycles. The `GEN_` names are read by
nothing; setting one is silently a no-op, and this page named them until
.

Two flags worth knowing because they decide how
often the default collector runs:

- `CRATONVM_ZGC_ALLOC_TRIGGER` — collect once this **percent of capacity** has
 been allocated since the last cycle. **Default 0, i.e. off.** It caps the span
 a pause has to walk at `budget + live` regardless of `-Xmx`, which is the fix
 for "pause work scales with the heap flag rather than with the garbage". A
 pause target used to supply an implicit 25% floor under it; **that floor was
 withdrawn , the day it shipped** — `org.h2.test.db.TestLargeBlob`
 went from 0 GC cycles and a PASS to 34 cycles and a SIGSEGV in libc, 3 runs of
 4, on one switch. The floor is a reproducer rather than the defect (without it
 that test never collects at all, so nothing exercised the
 `FileChannelImpl.implWrite` → `DirectByteBuffer` path), but a default that
 turns a passing test into a native crash does not ship while the underlying
 bug is open. Setting the percent explicitly still works and is unaffected.
- `CRATONVM_ZGC_PAUSE_TARGET_MS` — **default 200**; `0` turns the pause-target
 budget off. `-XX:MaxGCPauseMillis=<n>` no longer reaches it (`CRATONVM_ZGC_IGNORE_MAX_GC_PAUSE_MILLIS`, default on): HotSpot's ZGC ignores
 the flag, so it must not change how often this ZGC collects. With
 `CRATONVM_ZGC_IGNORE_MAX_GC_PAUSE_MILLIS=0` the flag sets the target and wins
 over the variable, as before. The feedback loop is blind to the first cycle, so that one still
 runs to the occupancy clause's 75%. **An intended difference from HotSpot** (closing
 `zgc-zt1tp-proposal-pause-target-stands-down-on-zgc.md`): HotSpot's ZGC has no pause
 target because its pauses are sub-millisecond; this collector's whole-heap stop-the-world pauses
 are not, so the 200 ms budget stays as a latency guard with no HotSpot twin. Once a pause
 overruns it, the budget's cycles print `Allocation Rate`, which a HotSpot run of the same
 program may not show. It is revisited with the director flip
 (`zgc-zs1tp-proposal-director-stw-model.md`); the rows that would retire it are in
  (T7). (The generated inventory renders
 `CRATONVM_ZGC_ALLOC_TRIGGER` as `default-on` because its row carries an
 off word; the code default is off, `zgc_alloc_trigger_percent`.)

### Targeted compaction (deleted)

`CRATONVM_ZGC_TARGETED_COMPACTION` (an allocation failure named the window the
next collection should empty, and pages in it bypassed the profitability
ranking) was deleted by: on every workload tried it engaged **zero**
times, because the windows that fail are in the large-object end, which has no
logical pages; the large-object compactor (`CRATONVM_ZGC_HIGH_COMPACTION`) is
the repair that engages. Its debug log `CRATONVM_DBG_ZGC_TARGET`, and the
opt-ins `CRATONVM_ZGC_JIT_BLANKET_REFUSAL` and
`CRATONVM_ZGC_UNREWRITABLE_PEER_REFUSES`, went in the same wave. The selector
still carries the policy fields (`ZRelocationPolicy::target_pages`,
`budget_exempts_targets` in `gc/src/zgc/forwarding.rs`) and `targeted_pages=` /
`targeted_overrun=` still print, always 0 / unchanged: nothing names a target
any more.

> **Registration, — the caveat here is discharged.** All
> new flags are declared in
> `types/src/flag_groups.rs` (`INVENTORY`, among the `zgc-*` rows marked
> `since: ""` or `""`), carry
> `CRATONVM_GC=<token>` spellings (`docs/flag-tokens.md`) and appear in
> [`docs/config/flag-inventory.md`](config/flag-inventory.md) with the correct
> opt-in/default-on rendering. The gap this block used to name
> 
> is **closed**, including the residue in which seven default-OFF booleans were
> declared with `off_word: Some("0")` and therefore rendered as *default-on*;
> that was fixed in commit `9a03106ff`.

## Sizing knobs

### Heap totals (`VmConfig`)

- `max_heap_size` — `-Xmx` equivalent. Sizes the entire managed heap; the
 backend partitions it into young/old (generational) or regions (G1). The
 **library** default (`VmConfig::default`, every embedding entry point) is
 256 MiB. The **`cratonvm` launcher** without `-Xmx` sizes it like a stock
 JDK instead: a quarter of physical RAM (of the cgroup limit, if smaller),
 capped at 4 GiB, floored at 256 MiB and never above the basis
 (`ergonomic_default_max_heap` / `clamp_ergonomic_heap`,
 `vm/src/runtime/container.rs`). `CRATONVM_DEFAULT_HEAP_MAX_MB` moves the
 cap, `CRATONVM_DEFAULT_HEAP_ERGONOMICS=0` restores the fixed 256 MiB, and
 `--verbose:gc` prints the size chosen. An embedded VM inside a cgroup that
 left the default in place gets a quarter of the cgroup limit, same cap and
 floor (`suggested_default_max_heap`); an uncontained embedder keeps 256 MiB.
- `initial_heap_size` — `-Xms` equivalent. Default 16 MiB. The bytes committed
 at startup, honoured on all three backends: G1 commits the
 prefix of its reservation, ZGC the prefix of its arena, Generational the
 request across its two young semi-spaces and, , whatever
 they cannot absorb as an old-generation prefix (the old generation reserves
 and commits on demand like the rest of the heap; before that it was
 committed whole at startup). The DEFAULT is why no diagnostic is
 raised from the heap constructor — 16 MiB arrives there on every run and is
 indistinguishable from an explicit flag, so only the launcher can tell the
 two apart.
 It is NOT the whole of `-Xms`: HotSpot's `-Xms` also sets `MinHeapSize`,
 which is `VmConfig::min_heap_size` here, and only vm-cli sets both. ZGC
 uncommits down to `min_heap_size` (`CRATONVM_ZGC_UNCOMMIT_TO_MIN_HEAP`), and
 when it is `None` that floor is HotSpot's ergonomic `min(8M, initial)`. An
 embedder (`VmConfig::default`, `libcratonvm`, `cratonvm-embed`) that wants
 the old "never uncommit below the startup commit" floor sets
 `min_heap_size = Some(initial_heap_size)` as well (from
 `zgc-zr4rv4-footprint-residuals-CLOSED.md` item 2).
- **What `Runtime.totalMemory` reports.** The heap's COMMITTED size
 (`VmHeap::committed_bytes`), on every backend — so a fresh
 `-Xms64m -Xmx512m` process reports about 64m, as on HotSpot, and
 `freeMemory` is that minus occupancy. Before that date Generational and
 ZGC reported their reservation (`-Xmx`), and a cache sized from
 `totalMemory` or `freeMemory` was sized against a heap that did not
 exist. **ZGC** preserves the startup committed-byte floor. It returns
 eligible unused granules at a collection safepoint, after forwarding records
 are retired, with `-XX:+ZUncommit` (default) and
 `-XX:ZUncommitDelay=<seconds>` (default 300). `-XX:-ZUncommit` disables
 every arena give-back path; `-XX:ZUncommitDelay=0` enables immediate
 give-back while retaining `-Xms`. The readable give-back policy retains
 committed mappings while returning resident pages, and obeys the same delay
 and enable switch. See
 .
 **Generational** can now fall too, but never below `-Xms`: since
 a stop-the-world old-gen collection decommits the old
 generation's free tail (`CRATONVM_GC_OLD_SHRINK`, default ON, `=0` off;
 after a concurrent cycle only with the opt-in
 `CRATONVM_GC_OLD_SHRINK_AFTER_CONCURRENT`).
 `Runtime.maxMemory` is `-Xmx` everywhere.
- **Object size: the 8-byte header** (`docs/architecture/compact-object-and-field-layout.md`). Every object starts
 with one 8-byte header word (class id and a 32-bit mark word). A **compact
 instance** has nothing else: its fields are packed at their natural widths
 from offset 8, and the object is rounded to 8 bytes with a 16-byte minimum
 (`MIN_OBJECT_SIZE`), so a node with two references and an int is 24 bytes
 instead of 32, as on HotSpot. **Arrays** keep the 16-byte header
 (`HEADER_SIZE`, `ARRAY_DATA_OFFSET`), so a large-array workload sees no
 change. **Legacy instances** — classes that are compatibility stubs, or
 inherit from one — keep the 16-byte header *and* 16-byte field cells, and
 are several times larger than their HotSpot counterparts. What this means
 for sizing: an instance-heavy live set is smaller than it was before
 , so a `-Xmx` tuned before that date has more headroom now, and
 `HeapUsedDelta`-style heap numbers are not comparable across the change.
 It is not a switch: `-XX:+UseCompactObjectHeaders` is accepted and only
 echoed back in the reported JVM flags (`VmConfig::use_compact_headers`);
 the layout is the same with or without it. Two side effects an operator may
 see: the identity hash of a compact instance has 20 significant bits, and a
 hashed compact instance inflates its monitor on the first `synchronized`.
- **`-XX:MaxMetaspaceSize=<size>`** (launcher, ; not a
 `VmConfig` field — the launcher installs it on the VM's class manager). A
 class defined from raw bytes that would push the charged class metadata
 past the limit triggers one full collection (class unloading returns dead
 loaders' charges) and, if it still does not fit, fails with
 `OutOfMemoryError: Metaspace`. That collection is not a `System.gc`
 (gc-common w7-g): the defining thread holds the class-loading lock, so it
 runs no finalizer, Cleaner or GC-notification drain there; the next GC door
 delivers them. The charge is the class-file size of every
 class not defined by the bootstrap loader, a deliberate under-estimate of
 HotSpot's metaspace use: a value that works on HotSpot is never hit
 earlier here. It is NOT the non-heap `used` JMX reports (a walk of
 everything the class store holds, every class included), and the non-heap
 `max` stays `-1`. Unset = unbounded. `-XX:MetaspaceSize` is accepted and
 ignored.
- **`-XX:+UseCompressedOops`** (alias `CRATONVM_COMPRESSED_OOPS=1`; opt-in,
 default off, Generational only — G1 and ZGC run 64-bit references and say
 so). Reference fields and array elements become 4 bytes against a window
 fixed from the heap's reserved spans at init (`HeapBased`, shift 3, base
 8 GiB below the lowest span). The width is **per process**, not per VM: in
 an embedding process the first VM decides it, and since gc-common w8-f a
 later VM that cannot run at that width — its heap outside the window, no
 flag, or an unaudited collector — is refused at creation rather than handed
 the window unchecked, while a later flag after a 64-bit VM falls back to
 64-bit references with a message (`compressed_oops::admit_heap`). Measured
 at 4.7 % of peak RSS here, not HotSpot's 20-30 %
 (`gc/src/compressed_oops.rs` module doc).

### Generational (`gc/src/gen_heap.rs`)

| Constant | Value | Rationale |
|---|---|---|
| young semi-space | **`-Xmx / 4`** each | What a VM-built heap actually uses (`GenerationalHeap::with_capacity`: half the heap for the from/to pair, half for the old generation). `-Xmn`, `-XX:NewSize`, `-XX:MaxNewSize` and `-XX:NewRatio` change the split (next section). Smaller young = more frequent minor GCs; larger young = longer copy latency but more time for objects to die. The constant `DEFAULT_YOUNG_SEMI_SIZE` (64 MiB) is only `GenerationalHeap::new`'s, for tests and embedders that build a heap with no budget. |
| `YOUNG_GC_THRESHOLD_PERCENT` | **50** | Minor GC fires when from-space utilisation crosses this percentage. **Not 75** — this row said 75 ; the constant (`gc/src/gen_heap.rs`) has read 50 since the moving young gen shipped, because to-space must be able to hold every survivor. Settable at runtime, unlike its neighbours in this table: `CRATONVM_GC=young-trigger-percent=<n>`, clamped to `1..=95`. Raising it collects less often and copies more survivors per cycle; which wins is a property of the workload's survival rate. **What it actually sets** is the INITIAL threshold and the CEILING of the pause-goal loop (`CRATONVM_GC_YOUNG_PAUSE_MS`, default 200), which then moves the live value; and with the goal OFF it does not reach non-moving cycles at all (those fire at the 90 % row below). `GenerationalHeap::young_trigger_census_line` (`[GC] young_trigger:`) reports the live threshold and every loop decision — see proposal #4 of [the round's design page](feature-designs/generative-gc-architecture.md) for the sweep protocol. |
| `NON_MOVING_YOUNG_GC_THRESHOLD_PERCENT` | 90 | The **second** young trigger, and this table did not mention it. The non-moving sweep reclaims dead spans in place and needs no Cheney headroom, so a cycle that is going to be non-moving is allowed to fill 90 % of the semi-space first. Not settable. A workload that diverts to the sweep every cycle (see `docs/GC.md`'s `divert_non_moving` table — a live JIT frame does this) is therefore running at the 90 % trigger, not the 50 % one, and its young occupancy curve looks nothing like this table implies. |
| `MAX_HEAP_EXPANSION_FACTOR` | 4 | Young from-space can grow up to 4× initial when minor GC reclaims < 25 % — **but only on a heap built by `with_sizes`** (explicit arena sizes, no budget: tests and embedders). The production constructor, `with_capacity` (and `-Xmn`'s `with_capacity_and_young`), passes the initial semi as the growth ceiling because the `-Xmx` budget leaves growth nothing to take, so on a VM-built heap this row is inert. **The young generation has no shrink path**; the old generation's committed size does shrink (`CRATONVM_GC_OLD_SHRINK`, see "Heap totals"). |
| old-gen triggers | concurrent cycle at an adaptive occupancy (45 % until measured, never below 20 %); stop-the-world collection at 75 % | **Concurrent-first, default ** (`OldGenPolicy::ConcurrentFirst`, `gc/src/concurrent_mark.rs`). A concurrent old-gen mark cycle opens at an initiating occupancy *below* the 75 % stop-the-world floor, predicted from the old-gen growth one cycle was measured to see (`ConcurrentStartPolicy`); `CRATONVM_GC_CONC_START_PERCENT=<n>` (`CRATONVM_GC=conc-start-percent=<n>`, clamped to 20–75) fixes it instead. While a cycle is open the stop-the-world old-gen collection inside a young pause **defers** to it, unless it was requested (`System.gc`), an old-gen allocation failed, or the generation is 90 % full. **Growth hysteresis is ON under this policy** (flipped ): above 75 %, a repeat stop-the-world collection waits until half of what the previous one left free — at least 1/16 of the generation — has been promoted since; a failed old-gen allocation always collects; `CRATONVM_GC_OLD_TRIGGER_HYSTERESIS=0` (`CRATONVM_GC=-old-trigger-hysteresis`) switches it off. `CRATONVM_GC_NO_CONCURRENT_FIRST=1` (`CRATONVM_GC=-concurrent-first`) restores the pre- legacy policy: one shared 75 % trigger, no deferral, hysteresis off unless set. `GenerationalHeap::old_gen_trigger_stats` counts `would_suppress` and `low_yield`, and `[GC] major_cadence:` splits the majors by cause. |
| `PROMOTION_AGE` | 3 | Survive this many minor GCs before being promoted to old gen. Lower (1–2) sends short-lived but slightly-tenured objects to old prematurely; higher (4–6) costs more copy work but keeps the old gen denser. **Settable ** through the HotSpot tenuring flags, which also switch on HotSpot-style *adaptive* tenuring for this VM's heap: `-XX:MaxTenuringThreshold=<0..15>` (ceiling, HotSpot default 15), `-XX:InitialTenuringThreshold=<0..15>`, `-XX:TargetSurvivorRatio=<0..100>` (default 50) and `-XX:+PrintTenuringDistribution` (prints the age table after every moving young collection). Any one of the three values engages it (`TenuringConfig`, `gc/src/gen_heap_tenuring.rs`); `CRATONVM_GC_ADAPTIVE_TENURING` engages it with HotSpot's defaults. A bad value is a `Warning:` and is ignored; under G1 or ZGC the flags print one `note:` and do nothing. Unset, the fixed age 3 applies, as before. |

The remaining constants have no setter; embedders who need
non-default sizing can construct `GenerationalHeap::with_capacity` (or
`with_sizes`) directly, then build the `VmHeap` around it. The defaults
are deliberate and cover the vast majority of workloads.

#### Young generation size: `-Xmn`, `-XX:NewSize`, `-XX:MaxNewSize`, `-XX:NewRatio`

The **Generational** collector honours HotSpot's four young
sizing flags (`gc/src/gen_young_sizing.rs`, `VmConfig::young_gen_sizing`).
Before that date all four were accepted and silently dropped, and the young
generation was always half of `-Xmx`.

HotSpot's young generation is eden plus two survivors; this collector's is the
from/to semi-space **pair**, so a young size is the pair and each semi-space
gets half of it. The old generation gets the rest of `-Xmx` — the pair plus the
old generation is always exactly `-Xmx`.

| Flag | Meaning here |
|---|---|
| none of the four | Default, unchanged: young pair = `-Xmx / 2` (each semi `-Xmx / 4`). |
| `-Xmn<size>` (also `-Xmn <size>`) | Young pair = `<size>`, exactly. Wins over the other three (a `Warning:` says so). |
| `-XX:NewRatio=<n>` | Young pair = `-Xmx / (n + 1)`. `NewRatio=1` is the default split. |
| `-XX:NewSize=<size>` | A **floor** on the NewRatio-derived (or default) pair. |
| `-XX:MaxNewSize=<size>` | A **ceiling** on it. `NewSize > MaxNewSize` raises the ceiling to `NewSize`, as HotSpot does. |

Why floor/ceiling rather than HotSpot's "start at `NewSize`, grow toward
`MaxNewSize`": this collector's young pair does not resize once built (under an
`-Xmx` budget the growth path has nothing to give — see `with_capacity`), so a
single size held between the two bounds is the honest reading.

**Clamps.** The old generation keeps at least 1 MiB (half the heap on a heap
under 2 MiB) and each semi-space is at least 1 KiB. Every clamp or override
prints one `Warning:` line at startup; `--verbose:gc` also prints the resolved
split (`[cratonvm] generational young generation: 256 MiB (-Xmn; 2 x 128 MiB
semi-spaces), old generation 768 MiB, heap 1024 MiB`).

**Other collectors.** G1 sizes its young generation from region counts and ZGC
has none; on either, passing any of the four prints one
`[cratonvm] note: … honoured by the Generational collector only` line and the
flags have no effect.

**What changes when you shrink the nursery.** The young trigger
(`YOUNG_GC_THRESHOLD_PERCENT` above) and the humongous threshold (half a semi,
capped at 256 MiB) both scale with the semi-space, so `-Xmn` smaller than the
default means more frequent minor collections AND more arrays allocated
straight into the old generation. The historical measurement against a smaller
initial semi on JIT-heavy workloads (a net regression, see `with_capacity`'s
doc) still applies: this is an operator's knob, not a recommended default.

#### Opt-in allocation experiments (default OFF)

| Variable | Effect |
|---|---|
| `CRATONVM_TLAB_FILLER_SKIP_ZERO=1` (`CRATONVM_GC=tlab-filler-skip-zero`) | Every backend: a Java thread's TLAB retire writes the tail filler's header but not the memset of its data area, which is still zero from the refill. A tail whose first word is not zero is zeroed as before. |
| `CRATONVM_TLAB_GATE_BUMP_FLOOR=1` (`CRATONVM_GC=tlab-gate-bump-floor`) | Generational only in effect: the compiled-code TLAB refill gate accepts a young bump tail smaller than the full request (down to the object being allocated) instead of spilling that allocation to the old generation. |
| `CRATONVM_TLAB_SHARE_SIZER=1` (`CRATONVM_GC=tlab-share-sizer`) | Default ON on the Generational heap since gcg g6/jn (`=0` kills it there); `=1` arms it on G1 and ZGC. HotSpot-shaped TLAB sizing: each thread asks for a fiftieth of its exponentially averaged bytes allocated per young pause (`TLABWasteTargetPercent` 1 %, `TLABAllocationWeight` 35 %), clamped to 8 KiB – 1 MiB, and a compiled allocation that misses with a tail bigger than `desired / 64` keeps the buffer and allocates outside it (the refill-waste limit). Replaces the ladder sizer when on (the ladder's two retired-buffer switches and the Generational pristine-chunk skip were removed in gce e2/o); read back on `[GC] tlab-sizer:`. Its protocol-A win on Generational (W1 610 → 63 minors) made it the Generational default for a moment in gen r5w4, **reverted** before merging: with the tail sink it hands out live memory . That page is fixed, and gcg g6/jn flipped the Generational default back on vg5 (3 interleaved pairs: park 82-88 -> 37 minors, correctness rows 5/5). |

All but the share sizer (Generational) are off until their A/B runs are taken; the protocols are in
 (the first two),
 (the next three)
and protocol A of 
(which measured the share sizer and the tail sink on the Generational heap;
the tail sink is in the next table now, the share sizer is the Generational default since gcg g6/jn). Every default lives in one place,
`cratonvm_types::flags::alloc_policy_defaults`: flipping an arm is that
constant (plus its row's `off_word` in `types/src/flag_groups.rs`, for the
generated flag docs).

#### Allocation kill switches (default ON)

One row below (`CRATONVM_SOFTREF_HOTSPOT_LRU`) is ON by default on the **Generational heap** (`-XX:+UseGenerationalGC`, gen r5w4, )
and, /rf, on **ZGC** (`SOFTREF_HOTSPOT_LRU_ZGC`): their default is per backend
(`alloc_policy_defaults::BackendDefault`) because its evidence was taken on
Generational alone (the share sizer used the same mechanism and was reverted). On G1 it stays off unless set to `1`; on every
backend an explicit `=0` / `=1` wins. Each constant in `types/src/flags.rs`
carries its evidence.

| Variable | Effect of `=0` |
|---|---|
| `CRATONVM_GEN_TLAB_TAIL_SINK=0` (`CRATONVM_GC=-gen-tlab-tail-sink`) | Generational (default ON since gen r5w2): buries a retiring TLAB's unused tail under an `int[]` filler again. ON, the tail goes back to the young from-space (the bump cursor retracts, or the tail joins the young free list) instead of being counted as occupied by the young trigger. Read back as the `young_tlab_tail_*` counters of `HeapStatsSnapshot`. |
| `CRATONVM_SOFTREF_HOTSPOT_LRU=0` (`CRATONVM_GC=-softref-hotspot-lru`) | **Generational and ZGC default ON** (gen r5w4; ZGC /rf, `SOFTREF_HOTSPOT_LRU_ZGC`; G1 default OFF): the SoftReference LRU policy goes back to the wall clock now and the free space measured before the collection. ON, it takes HotSpot's `LRUMaxHeapPolicy` inputs — the soft clock and the free heap as of the end of the previous collection — so a soft reference read since the last collection is never cleared by the policy. |
| `CRATONVM_GEN_XMS_USABLE_FIRST=0` (`CRATONVM_GC=-gen-xms-usable-first`) | Generational (default ON since gen r5w4): splits the `-Xms` startup commit evenly across the two semi-spaces again, so `Runtime.totalMemory` starts at about `-Xms / 2`. ON, it is split the way HotSpot Serial sizes its initial heap (one survivor of copy reserve in the to-space, the rest usable): a fresh `-Xms64m -Xmx512m` heap reports about 64m. |
| `CRATONVM_GEN_ZERO_ONCE=0` (`CRATONVM_GC=-gen-zero-once`) | Restores the memset of every young hand-out. ON, a TLAB chunk or slow-path object carved from the young bump tail is not zeroed again: the young wipe (or the OS, for a freshly committed page) is its one zeroing point. Free-list reuse is always zeroed. Read back as `gen_zero_skipped_bytes=` / `gen_zeroed_bytes=` on `[GC] gen-alloc:`; `gen_zero_repairs=` non-zero is a finding. |
| `CRATONVM_GEN_HUMONGOUS_ZERO_UNLOCKED=0` (`CRATONVM_GC=-gen-humongous-zero-unlocked`) | Zeroes a humongous array under the old-generation lock again. ON, a primitive humongous array (64 KiB or more) has its body zeroed after the lock is released; reference arrays always keep the locked memset. Read back as `gen_humongous_unlocked_zeroes=`. |

#### Old-generation switches

The `types/src/flag_groups.rs` rows carry the full reasoning; these are the
ones that change what the old generation does with memory.

| Variable | Default | Effect |
|---|---|---|
| `CRATONVM_GC_OLD_OOM_COMPACT` (`old-oom-compact`) | **ON** (`=0` off) | Compact a fragmented old generation for the one collection after an allocation was refused for want of a contiguous block, instead of throwing a false `OutOfMemoryError`. Moving path only; a cycle with conservative roots downgrades to the in-place sweep. |
| `CRATONVM_GC_OVERHEAD_PROGRESS` (`overhead-progress`) | **ON** (`=0` off) | The mutator-progress half of the GC-overhead limit, and the full collection before its error (see "GC overhead limit" below). |
| `CRATONVM_GC_OLD_FRAG_COMPACT` (`old-frag-compact`) | off | Proactive fragmentation-triggered compaction, before any allocation fails. |
| `CRATONVM_GC_OLD_PINNED_COMPACT` (`old-pinned-compact`) | off | Let the non-moving path answer a fragmentation request by compacting around the objects conservative roots pin. |
| `CRATONVM_GC_OLD_GIVE_BACK` (`old-give-back`) | off | Also return large free granules after an in-place sweep, not only the tail. |
| `CRATONVM_GC_OLD_SHRINK_AFTER_CONCURRENT` (`old-shrink-after-concurrent`) | off | Run the committed-size shrink after a concurrent cycle's sweep too. |
| `CRATONVM_GEN_CONC_SERVICE_THREAD` (`gen-conc-service-thread`) | off | Run the concurrent old-gen cycle on a service thread instead of on the mutator whose young pause found it due. |
| `CRATONVM_GC_OLD_COMPACT_FORWARD_INDEX` (`old-compact-forward-index`) | **ON** (`=0` off; WARNING flip gcj j3 close : pinned compaction 0.80x at -Xmx1g, 0.89x at 64m, CPU 0.95-0.98x, every row SAME on j3a) | The old-gen compactors (the full-GC slide and the pinned compaction) resolve each reference slot through a sorted, block-indexed survivor table instead of a hash map with one insert per survivor and one random probe per edge. Same heap after the compaction (unit-tested); `[gcphase] old-gen compact-forward-index: count=` under `CRATONVM_DBG_GCPHASE`. |
| `CRATONVM_GC_OLD_FREE_RATIO_GROWTH` (`old-free-ratio-growth`) | on (`=0` kills; ) | After an old-gen collection (a stop-the-world one, or a concurrent cycle's sweep at the next young pause with no cycle open), grow the old generation so `MinHeapFreeRatio` (default 40 %) of it is free, up to HotSpot Serial's old maximum (`2/3 · -Xmx`), as HotSpot's `TenuredGeneration::compute_new_size` does; the young trigger cedes the budget. Needs `CRATONVM_GC_OLD_BORROW_YOUNG` (default ON). Without it the generation grows only after a refused allocation. Inert on the default heap, whose old generation is built at HotSpot's `Xmx - Y` already (`CRATONVM_GEN_SERIAL_YOUNG_GEOMETRY`); it acts on the semi-space pair split (`CRATONVM_GEN_SERIAL_YOUNG_GEOMETRY=0`), where `Gcj1OgFreeRatioGrowthProbe 96 400 8 4` at `-Xmx256m` takes far fewer old collections with it. |

#### Old generation and full GC switches

| Variable | Default | Effect |
|---|---|---|
| `CRATONVM_GC_OLD_SHRINK_FACTOR` (`old-shrink-factor`) | off | The committed-size shrink after a stop-the-world old-gen collection releases 0, 10, 40, then 100 % of the excess over the `MaxHeapFreeRatio` target on consecutive shrinking collections (HotSpot's `ShrinkHeapInSteps` `_shrink_factor`), from the top of the committed span; a collection without excess resets it. Off: the whole excess is released unless the committed end advanced since the previous resize. Same `oldsz_shrinks` / `oldsz_shrunk_bytes` counters. |
| `CRATONVM_GC_OLD_MARK_PREFETCH` (`old-mark-prefetch`) | off | The stop-the-world old-gen mark (`old_gen_gc_inner`) moves entries off its LIFO worklist into an 8-entry ring, prefetching each header as it enters, and scans the oldest ring entry. Only the scan order changes; the same objects are marked. `[gcphase] old-gen mark-prefetched: count=` under `CRATONVM_DBG_GCPHASE`. Proposal `gcj-j1og-proposal-old-mark-stack-prefetch`. |
| `CRATONVM_GC_OLD_PAR_ADJUST` (`old-par-adjust`) | off | The full-GC sliding compaction's Phase 2 (every survivor's reference slots rewritten through the forwarding table) runs on scoped worker threads, one contiguous run of survivors each, joined before the slide. `1` / `on`: `min(cpus, 4)` workers; `n >= 2`: `n` (at most 16). Serial below 65 536 survivors. Same heap after the compaction (unit-tested over 2, 3 and 7 workers). `[gcphase] old-gen compact-par-adjust: count=1` under `CRATONVM_DBG_GCPHASE`. Proposal `gcj-j1og-proposal-parallel-full-gc-adjust-and-mark`, step 1. |

<!---->
#### Old generation compaction and major switches

| Variable | Default | Effect |
|---|---|---|
| `CRATONVM_GC_OLD_COMPACT_TRUST_MARK_VERIFY` (`old-compact-trust-mark-verify`) | off | *(debug)* A compaction handed a "closed, no escape" verdict runs Phase 0 anyway, uses its answer, and counts each disagreement (`[gcphase] old-gen compact-trust-mark-disagreement: count=`, an error log line). Must never fire. |
| `CRATONVM_GC_OLD_TRIGGER_SERIAL` (`old-trigger-serial`) | off | An unrequested major runs when the old generation's free space no longer holds the padded average promotion of a young cycle (HotSpot Serial's `promotion_attempt_is_safe`, `AdaptiveSizePolicyWeight=10`, `PromotedPadding=3`), or after a refused old-gen allocation, instead of at 75 % occupancy on every young cycle. The 75 % floor stays as a ceiling for a generation that cannot grow and whose free list is fragmented for the recent requests. Proposal `gcj-j1og-proposal-serial-shaped-major-trigger`. |
| `CRATONVM_GC_OLD_CAPACITY_SHRINK` (`old-capacity-shrink`) | on (`=0` kills; ) | After a stop-the-world collection, an old-gen capacity that grew into the reservation's headroom (`CRATONVM_GC_OLD_BORROW_YOUNG`, `CRATONVM_GC_OLD_FREE_RATIO_GROWTH`) comes back down to where the committed resize left the generation (never below the construction capacity or `MinHeapFreeRatio`; not within one collection of a growth), and the young trigger gets back the budget the growth ceded. Blocker B2 of `gcj-j2og2-free-ratio-growth-flip-blockers`. With `CRATONVM_GC_OLD_FREE_RATIO_GROWTH=1` at `-Xmx256m` a peak-then-fall churn takes 33 young collections instead of 46-47 (the baseline's 33; HotSpot 30). |

#### Young collection and TLAB switches

| Variable | Default | Effect |
|---|---|---|
| `CRATONVM_GC_PAR_EVAC_CARD_SEED` (`par-evac-card-seed`) | on (`=0` kills; ) | The parallel young copy forwards the dirty-card roots on its workers, each taking an equal slice, instead of on the driver before the pool opens. Ignored under `CRATONVM_GC_FULL_RSET_SCAN`. |

#### Young generation allocation and TLAB switches

| Variable | Default | Effect |
|---|---|---|

#### Young generation promotion and mirror switches

| Variable | Default | Effect |
|---|---|---|
| `CRATONVM_GEN_YOUNG_MIRROR_ROOT_WHEN_PROMOTABLE` (`gen-young-mirror-root-when-promotable`) | off (opt-in `=1`; back to opt-in : it keeps dead loaders from unloading on the conc-unload rows) | Generational: a root scan that publishes its precise-table counts (`CRATONVM_GEN_PRECISE_ROOT_PROMOTE`, default ON) roots a YOUNG user-loader class mirror from the class-mirror table instead of deferring it under `CRATONVM_GEN_YOUNG_MIRROR_DEFER`, so the scan no longer forces the in-place young sweep (term 3) to keep the deferral's promise: a JIT-warm young cycle can reach the pinned copy, and the mirror is promoted by the copy or by precise-root promotion in a sweep. `[GC] conc_y2o:` `young_mirrors_deferred=` stays 0 on such scans. `=0`: the young mirror is deferred and the cycle swept in place, as before. A dead young loader whose young mirror is its only keeper unloads after the mirror's promotion (HotSpot's young collection also roots every loader's mirrors). |
| `CRATONVM_GEN_YOUNG_MIRROR_DEFER_MOVING_FOLLOWS` (`gen-young-mirror-defer-moving-follows`) | off | Generational, with `CRATONVM_GEN_YOUNG_MIRROR_DEFER` on (the default): a root scan that deferred young user-loader class mirrors to their loaders no longer forces the in-place young sweep (term 3) to keep that promise; the moving young collection (the copy and the pinned in-place copy) follows the loaders' `mirror_pin` rows itself -- an old loader's always, a young loader's once the collection keeps it -- as the opt-in moving `System.gc` does. A dead young loader's young mirror is still reached by nothing and is reclaimed. JIT-warm young cycles can then reach the pinned copy (`[GC] decision histogram:` `moving-pinned-pages=`); `young_mirrors_deferred=` on `[GC] conc_y2o:` still counts the deferrals. |

#### Pinning and conservative roots

| Variable | Default | Effect |
|---|---|---|

#### Advanced pinning and root scans

| Variable | Default | Effect |
|---|---|---|

#### JNI switches

| Variable | Default | Effect |
|---|---|---|

`CRATONVM_JNI_IN_NATIVE_BAND_NARROW` and `CRATONVM_JNI_IN_NATIVE_PROVEN_DEPTH_CREDIT` are read once per VM
instead of once per JNI call. The narrowing is default ON ; the
credit is still opt-in.

#### JNI transitions and native frames

<!---->
| Variable | Default | Effect |
|---|---|---|

The NB refusal counters (; `dep_band_narrow_no_chain`, `..._truncated`, `..._jit_above`,
`..._spill_outside` on the same line) change no behaviour: they say why `CRATONVM_JNI_IN_NATIVE_BAND_NARROW`
keeps a band whole.

#### Generational observability and launcher

<!---- begin -->
| Variable | Default | Effect |
|---|---|---|
<!---- end -->

#### Generational observability and launcher metrics

<!---- begin -->
| Variable | Default | Effect |
|---|---|---|
<!---- end -->

#### String table switches

<!---->
| Variable | Default | Effect |
|---|---|---|

`CRATONVM_GC_STRING_TABLE_FUNNEL` (opt-in,) is unchanged as a switch; sinceits
young-entry list carries each listed String's current address (kept exact by every pause), so a young
pause no longer hashes every listed text (`gci-i47w-oa47`, the cost finding that kept it off).

#### JIT <-> GC barrier switches

<!---- begin -->
| Variable | Default | Effect |
|---|---|---|
<!---- end -->

### G1 (`gc/src/g1.rs`)

`G1CollectorConfig` is exposed publicly. Every row below is the value in
`G1CollectorConfig::default`; the `-XX:` column is the operator spelling
where one exists (`VmHeap::new_with_overrides`).

| Field | Default | `-XX:` | Effect |
|---|---|---|---|
| `heap_size` | 256 MiB | `-Xmx` | Total managed heap. |
| `initial_heap_size` | `0` = ergonomic | `-Xms` | Bytes committed up front. The ergonomic is a **sixteenth of the heap, floored at four regions**, so a short-lived process pays almost nothing for a large `-Xmx`. The prefix then grows on demand as regions are claimed; `CRATONVM_G1_RESERVE_HEAP=0` restores the pre-F-16 "commit everything at startup". |
| `region_size` | 1 MiB, **but see the ergonomic** | `-XX:G1HeapRegionSize` | Granularity for evacuation and remembered-set tracking. `VmHeap` overrides the default with `g1_ergonomic_region_size` = `max(heap / 2048, 1 MiB)` clamped to `[256 KiB, 32 MiB]`, so the region COUNT stays near 2048 at any heap size. Raising it reduces remembered-set overhead at the cost of more wasted bytes per part-full region — and raises the humongous threshold, which is `region_size / 2`. |
| `max_gc_pause_ms` | 200 | `-XX:MaxGCPauseMillis` | The pause goal (on ZGC the flag is ignored as on HotSpot, unless `CRATONVM_ZGC_IGNORE_MAX_GC_PAUSE_MILLIS=0`). It reaches **two** decisions: how many OLD regions a mixed collection set may take (`old_cset_copy_budget_ns` = the goal minus the rolling fix-up cost), and the adaptive young-region target (`update_young_target`). It does **not** move the marking threshold any more — see `ihop_percent`. |
| `ihop_percent` | **70** | `-XX:InitiatingHeapOccupancyPercent` (1–100) | Old-generation occupancy at which a concurrent mark cycle starts. A **ceiling** on the adaptive threshold, never a floor: `CRATONVM_G1_ADAPTIVE_IHOP=0` restores the old pause-time-driven model. Raised from HotSpot's 45 because the default heap is small; on a 16 GiB heap you want it back near 45. |
| `promotion_age` | 15 | — | The tenuring **ceiling**. ). `CRATONVM_G1_ADAPTIVE_TENURING=0` pins it at the configured value. |
| `gc_worker_threads` | `0` = ergonomic | `-XX:ParallelGCThreads` | **No longer a no-op.** Both `-XX:ParallelGCThreads=<n>` and `--XX:ParallelGCThreads <n>` reach G1 and ZGC; the last occurrence wins. G1 reports its applied count as `Parallel Workers:` under `-Xlog:gc+init`. G1 refuses zero and malformed HotSpot values before boot. The parallel evacuator is on by default; `0` derives the count from the machine (`ergonomic_gc_worker_threads`, HotSpot's taper), a non-zero value is an explicit request honoured even above the CPU count, and `CRATONVM_G1_WORKERS=<n>` overrides both. `=1` drains the parallel path serially, which is the lever that separates a concurrency race from a logic divergence. The generational young collector has its own worker policy (`CRATONVM_GC=par-threads=<n>`) and does not read this field at all. |
| `string_dedup_enabled` | false | `-XX:+UseStringDeduplication` | Off by default. The table is now remapped and purged by every collection path, so a caller is safe to add — but a HIT is a hash match, not an equality proof. |
| `mixed_gc_count_target` | 8 | — | Mixed-collection cycles armed after a mark cycle completes. |
| `old_cset_region_threshold_percent` | 10 | — | Cap on old regions per mixed GC, as a percent of the region count (minimum one region, so a tiny heap still makes progress). |
| `mixed_gc_live_threshold_percent` | 85 | `-XX:G1MixedGCLiveThresholdPercent` (1–100) | HotSpot's `G1MixedGCLiveThresholdPercent`. An Old region at or above this percent live is never a mixed candidate: evacuating it is nearly a full copy for almost no reclaim. |
| `heap_waste_percent` | 5 | `-XX:G1HeapWastePercent` (0–100) | HotSpot's `G1HeapWastePercent`. The mixed phase ends early once the garbage held by the remaining candidates is below this share of the heap — **unless the Free pool is tight**, in which case the floor is waived (a mixed pause is this collector's only full GC). |

Two sizing policies have no `G1CollectorConfig` field and are worth knowing
because they, not the fields above, decide when most pauses happen:

- **The free-fraction trigger.** `needs_gc` fires when the Free region
 fraction drops below 25 %. That percentage is itself adaptive: it is raised
 after a collection that hit evacuation failure, because the free pool at
 trigger time *is* the young evacuation's to-space. Its periodic free-region
 recount is scheduled by a per-mutator thread-local countdown, so the common
 allocation path does not perform a shared atomic RMW.
- **The adaptive young target** (*default ON**;
 `CRATONVM_G1_YOUNG_PAUSE_TARGET=0` restores the free-pool-only trigger).
 Bounds Eden+Survivor between 5 % and 60 % of the region count: tighten 20 %
 after a *productive* pause that overruns the goal, give 12.5 % back while
 pauses stay under half of it, and reset to the ceiling after an unproductive
 pause so it can never storm. It starts at the ceiling and a target at the
 ceiling is deliberately not a trigger, so it changes nothing until an
 overrun has actually been measured. `[GC] g1 young-sizing:` at exit reports
 where it ended up.

**Heap growth and shrink, stated plainly.** By default G1 grows its committed
prefix on demand up to `-Xmx` and never shrinks it except at the end of a
concurrent-mark cleanup, and only then if you ask (`CRATONVM_G1_UNCOMMIT=1`).
On a heap sized comfortably for its live set IHOP is never crossed, no mark
cycle runs, cleanup never runs — so in practice `-Xmx` is a one-way ratchet on
RSS.

**Adaptive heap sizing (`CRATONVM_G1_HEAP_RESIZE`, default ON , `=0` turns it off).** This is the resizing policy the paragraph
above says does not exist. It shipped opt-in and was flipped after its soak
:
without it a short allocation run under `-XX:+UseG1GC` never collected and
faulted in fresh pages up to the 16 GiB ergonomic maximum instead. It maintains a *soft
capacity* between `-Xms` and the `-Xmx` region grid and moves it from two
signals measured at every pause:

- **GC overhead** — pause time as a fraction of wall clock, smoothed 7/8. Above
 **5 %** the soft capacity grows by a fifth; below **1 %** it becomes eligible
 to shrink. The gap between the two thresholds is deliberate: a program
 collecting 3 % of the time is doing its job, not wasting memory.
- **Occupancy** — regions in use as a fraction of the soft capacity. At or
 above **70 %** it grows; below **40 %** it becomes eligible to shrink.

A shrink additionally requires **four consecutive** qualifying pauses, and aims
to leave occupancy at **60 %** — strictly inside the 40–70 % dead band, so it
cannot land the heap where the next pause would grow it straight back. Growth
has no such delay, because holding memory a program does not need is a cost and
collecting its heap twice as often as it needs is a worse one.

What the soft capacity *does*: it is the denominator of the free-fraction
trigger (so lowering it collects sooner and holds less; raising it collects
less often and holds more), and it is the floor for the trailing-Free-run
shrink, which now runs at the **end of every evacuation pause** rather than only
at cleanup. `-Xms` is an absolute floor in both roles. `Runtime.totalMemory`
reports the **committed prefix** (`VmHeap::committed_bytes` →
`G1Collector::committed_bytes`, i.e. `committed_len`), which follows the soft
capacity only as far as the shrink actually uncommits — this line said "reports
the soft capacity" , which is `heap_capacity`, a different
accessor. `Runtime.maxMemory` still reports `-Xmx`. (Today the committed
prefix reaches the whole reservation at the first parallel young pause, and the
trailing-Free-run shrink cannot hand it back while a Survivor region sits in the
top region — see "Heap totals" above.)

Every resize is logged at INFO as `[GC] g1 heap-resize: grow|shrink …`, appears
on every `[GC-STAT]` line as `heap_target_regions=` / `gc_overhead_ppm=` /
`heap_grows=` / `heap_shrinks=`, and is summarised at exit by
`[GC] g1 heap-resize:`. **Watch `heap_grows` and `heap_shrinks` together**: two
large, nearly equal counts mean the policy is oscillating, which is worse than
never shrinking at all.

**Pause-goal cost model (`CRATONVM_G1_PAUSE_COST_MODEL=1`, opt-in).** By default
`max_gc_pause_ms` bounds only the OLD half of a mixed collection set, and it
prices that half against the fix-up walk the PREVIOUS pause happened to pay.
With this on, the mixed-CSet budget also subtracts the young half's measured
copy cost (every Eden and Survivor region is in the collection set
unconditionally, so that copy is already committed), and each candidate old
region is charged for the additional fix-up walk it causes — its to-space
destination plus the remembered-set sources it pulls into the walk that no
already-selected candidate has paid for. Both terms are subtractions, so this
can only make a mixed collection set smaller; the selector still takes one
region unconditionally for forward progress.

**G1 kill switches you are most likely to want.** The complete list is in
[`docs/GC.md`](GC.md); these are the ones that change a sizing or placement
decision rather than a verification:

| Switch | Effect |
|---|---|
| `CRATONVM_G1_YOUNG_PAUSE_TARGET=0` | Switch off the adaptive young-region target described above (default ON). |
| `CRATONVM_G1_UNCOMMIT=1` | Opt in to returning trailing Free regions to the OS at cleanup. Never below `-Xms`. |
| `CRATONVM_G1_EDEN_STRIPES=<n>` | Pin the number of Eden stripes mutators allocate through (default: hardware parallelism, capped at an eighth of the region count). `=1` is the single global Eden. |

**Open G1 defects that change a tuning decision** (all collector-owned, all
re-checked against the code ):

- **The parallel evacuator is the default** and `CRATONVM_G1_PARALLEL_EVAC=0`
 is the bisect for a G1-only hang. The one hang that disappeared under it
 had a root cause and is fixed :
 a peer's unpublished forwarding claim was abandoned after a bounded wait.
 The first parallel young pause no longer commits the whole reservation
 (same date,
 .

### TLAB (Thread-Local Allocation Buffer)

Thread-local allocation lives in [`gc/src/tlab.rs`](../gc-core/src/tlab.rs).

| Constant | Value | Rationale |
|---|---|---|
| `DEFAULT_TLAB_SIZE` | 256 KiB | Raised from 64 KiB for allocation-storm workloads. |
| `MIN_TLAB_SIZE` | 8 KiB | Floor for the adaptive shrinker. |
| `MAX_TLAB_SIZE` | 1 MiB | Ceiling for the adaptive grower. |

The `TlabPressureTracker` doubles on fast-fill and halves on idle; the
JIT-friendly fast path reads cursor/end fields directly from the TLAB
struct. Larger TLABs reduce contention on the shared allocator at the cost
of internal fragmentation (every thread carries up to `MAX_TLAB_SIZE` of
unallocated reserve).

## `gpu-offload` interaction

When CratonVM is built with `--features gpu-offload`, GPU dispatches that
touch JVM heap memory hold a `Relocation::Forbidden` `CriticalToken`
([`cuda-bridge/src/critical.rs`](../cuda-bridge/src/critical.rs)), coordinated with
[`gc/src/vm_heap.rs`](../gc/src/vm_heap/mod.rs) (`gpu_coordination`). Before a
moving cycle proceeds:

- `CycleGuard` (`vm_heap.rs::before_collection`) drains active
 `Relocation::Forbidden` tokens across `cuda_bridge::critical::registry()` and
 `GPU_CRITICAL_COUNT` under a single shared `collector_wait_budget()` deadline.
- `VmHeap::gpu_relocation_forbidden` / `gpu_coordination::relocation_forbidden()`
 is the collector-facing predicate: when the bounded wait expires, moving
 collectors fall back to non-moving collection for that cycle instead of
 spinning indefinitely.
- `register_fallible_span_unpin_hook` prevents ZGC/G1 granule decommit or reset
 while a `HostRegionPinCache` span over that address range remains pinned.
- `ExternalGpuPressureTracker` tracks retained native GPU bytes and live wrapper
 counts (`GpuFuture` / `GpuArray`) across Generational, G1, and ZGC, triggering
 GC when soft VRAM quotas or per-wrapper retention ratios exceed configured
 bounds while applying post-cycle hysteresis so live wrappers do not cause
 collection storms.

`CriticalToken` is `RAII` and lease-bounded (with per-VM cleanup on VM teardown):
dropping it decrements the counter even on panic. Keeping GPU critical windows
bounded avoids forcing non-moving fallback cycles under allocation pressure.

> **`Heap` is not a collector you can select.** This section used to point at
> `Heap::collect_garbage` and `Heap::enter_gpu_critical`
> ([`gc/src/heap.rs`](../gc-core/src/heap.rs)) as if they were a production path.
> The semi-space `Heap` **struct** has no `GcBackend` variant, no `VmHeap` arm
> and no non-test constructor anywhere in the workspace — it is vestigial, and
> `vm/src/memory/roots.rs` says so in a comment of its own. The `heap` **module**
> is very much live: it owns `ObjectHeader`, `ObjectKind`, `ArrayElementType`,
> `HEADER_SIZE`, the descriptor coercion rules and several corruption probes
> that every backend uses. Read a reference to `gc/src/heap.rs` as a reference
> to the object model, not to a collector. Removing the struct is filed as
> `gengc-plumbing-vestigial-semispace-heap-RETIRED`
> rather than done unilaterally, because it still backs several of `gc.rs`'s and
> `collector.rs`'s trait-level doctests and examples.

### Explicit GC: `-XX:±DisableExplicitGC`, `-XX:±ExplicitGCInvokesConcurrent`

Per VM (`VmConfig::explicit_gc`), and both are off by default, as in HotSpot.
An explicit GC is `System.gc`, `Runtime.gc`, `MemoryMXBean.gc`, or the
`System.gc` inside `java.nio.Bits.reserveMemory`. `jcmd GC.run`, the
`-XX:MaxMetaspaceSize` refusal's collection (reported as `Metadata GC
Threshold`, `door=metadata`), VM-internal collections, and every
allocation-driven collection are not explicit GCs, and neither flag affects
them.

| Flag | Effect |
|---|---|
| `-XX:+DisableExplicitGC` | An explicit GC does nothing: no collection, no finalizer, cleaner or notification drain, and no `jdk.SystemGC` event. It wins over the flag below. With it, direct-buffer exhaustion surfaces as `OutOfMemoryError: Direct buffer memory` as it does on HotSpot, instead of being rescued by a forced collection. |
| `-XX:+ExplicitGCInvokesConcurrent` | Accepted. It collects exactly as the default does, on every backend. Only the `invokedConcurrent` field of JFR `jdk.SystemGC` changes. On HotSpot the flag replaces G1's stop-the-world full compaction with a young pause plus a marking cycle the caller waits to finish; CratonVM's G1 `System.gc` already works that way. HotSpot ignores the flag on Serial/Parallel (the Generational backend's model), and ZGC's `System.gc` is its whole-heap cycle either way. |

## Concurrent vs STW

**G1 is the exception to this section.** Its concurrent mark cycle is not
optional and not wired through the API below: it is SATB tri-colour marking
with a background worker, driven from `g1_concurrent_mark_cycle`
(`vm/src/runtime/interpreter/gc_and_alloc.rs`; STW initial mark -> concurrent
trace -> STW remark -> cleanup), and it is what arms mixed collections. G1's
*evacuation* is stop-the-world; its *marking* is not.

**Generational's young collections are stop-the-world; its old generation is
concurrent-first.** This section used to say the whole collector was
stop-the-world unless an embedder called `enable_concurrent_gc`. That has not
been true for some time: `SharedVm::new` (`vm/src/vm/vm_init.rs`) calls
`VmHeap::enable_concurrent_gc` on every VM, wiring the SATB queue and the
tri-colour mark state ([`gc/src/concurrent_mark.rs`](../gc-core/src/concurrent_mark.rs))
into the heap, and the default old-gen policy
(`OldGenPolicy::ConcurrentFirst`) opens a concurrent old-gen mark cycle below
the stop-the-world floor and makes the stop-the-world old-gen collection defer
to it (see the "old-gen triggers" row above). The cycle is an initial-mark
pause, a marking phase sliced into 32 Ki-object steps that release the old-gen
lock and poll for a safepoint between slices (`CRATONVM_GEN_CONC_MARK_SLICE`;
`CRATONVM_GC=-gen-conc-mark-slice` restores one lock hold), a remark pause and
a sweep. It runs on the mutator whose young pause found it due, unless
`CRATONVM_GEN_CONC_SERVICE_THREAD` moves it to a service thread.

The trade-off:

- **Stop-the-world old-gen collection** (`CRATONVM_GC=-concurrent-first`, the
 legacy policy): simpler, predictable. The old-gen part of a pause is
 proportional to the old live set.
- **Concurrent-first (default)**: two short STW pauses (initial-mark + remark)
 plus a marking interval during which mutators pay the SATB pre-store
 barrier (a log write per reference store while a cycle is open). Shorter
 pauses, more total work. The stop-the-world collection still runs when the
 cycle cannot keep up (90 % full), on an allocation failure and on
 `System.gc`.

## Finalizer and reference delivery

Every collection door QUEUES what it found dead the same way on all three
backends — `finalize` candidates on the VM's finalizer queue, cleaner actions
and `ReferenceQueue` enqueues on theirs. Who then RUNS that Java code is one
per-VM policy, `CRATONVM_FINALIZER_THREAD` (grouped spelling
`CRATONVM_GC=finalizer-thread`), latched at first use
(`vm/src/runtime/interpreter/gc_and_alloc.rs`, `FinalizerDelivery`):

| setting | `finalize` | cleaner actions, `ReferenceQueue` wake-ups, GC notifications | `System.gc` / `Runtime.runFinalization` |
|---|---|---|---|
| unset (default , `WhenLockHeld`) | inline on the thread that drains the queue, EXCEPT a thread holding a user-visible lock (a monitor, or an `AbstractOwnableSynchronizer` such as `ReentrantLock`) — that thread hands the queue to the per-VM daemon "Craton Finalizer", started on first such use (JLS §12.6: the finalizing thread holds no user-visible locks) | inline, as before | a lock-free caller drains inline; a lock-holding caller waits for the daemon (at most 2 s, and not at all once the daemon is seen blocked on a monitor the caller owns) and then returns, run or not — it never runs `finalize` itself |
| `=1` (or any value but the off words) | always handed to the daemon | always handed to the daemon | waits for the daemon (same bound); a lock-free caller whose wait times out drains inline |
| `=0` / `false` / `off` / `no` | inline everywhere (the pre- behaviour; for bisection) | inline | inline |

The unset row is per VM mode. Under `--real-jdk` (the launcher's default mode)
the daemon ALSO delivers `ReferenceQueue` wake-ups (started the first time a
collection links a `Reference` into a queue) and GC notifications, so no
`NotificationListener` ever runs on an application thread; once it exists, a
native `ReferenceQueue.remove` sleeps on the queue's `lock` (in slices of at
most 1 s) instead of polling. Cleaner actions stay inline in both modes.
`--compatible` is exactly the row above.

What changes for an application:

* **Default.** A program that never finalizes while holding a lock sees no
 difference from `=0`. One that does — typically a `synchronized` method
 that allocates, triggering a collection whose drain would have run a
 `finalize` re-entrantly INSIDE that critical section (monitors are
 re-entrant) — now gets the finalizer on the daemon instead. A
 `synchronized (L) { … System.gc; … }` block may therefore return from
 `System.gc` before the finalizers it queued have run; HotSpot never runs
 them on the caller either.
* **`=1`.** Finalizers, cleaners and queue wake-ups never run on an
 allocating mutator (HotSpot's shape: a `Finalizer` thread and a
 `ReferenceHandler`). The allocation doors run nothing; `System.gc` keeps
 its "finalizers have run when I return" ordering by waiting, bounded. Not
 the default yet
 (`common-w4d-proposal-full-reference-delivery-by-default-REJECTED`).
* The daemon is idle GC-blocked (never counted by a pause), holds only a weak
 handle to its VM, and is never waited for at exit.
* **`--real-jdk` .** With the setting unset, the
 `ReferenceQueue` wake-ups of every collection are handed to the daemon as
 under `=1` — the JDK's `ReferenceQueue.remove` waits on its lock, which
 no collector splice notifies — while `finalize` keeps the default rule
 above. `Reference.waitForReferenceProcessing` waits (bounded) for the
 daemon under `=1` and answers `false` otherwise. `--compatible` records no
 wake-ups and is unchanged.

`--compatible` output is identical to `=0` except where a finalizer used to
run under the caller's lock.

> **Known regression, .** On current `dev`, `--compatible` runs
> deliver **no** GC notifications to a `NotificationListener`
> (`GcNotificationThreadProbe` prints `notifications=0` on all three
> backends; `--real-jdk` is unaffected). It came in with the dev merge that
> brought the 8-byte header and is not bisected yet:
> .

<!---->
### Reference keep-alive and the watched set

| Variable | Default | Effect |
|---|---|---|

<!---->
### Finalizer seeds and String table hit grace

| Variable | Default | Effect |
|---|---|---|

<!---->
### Legacy-seed finalizer deferral and watched-set reuse

| Variable | Default | Effect |
|---|---|---|

## Diagnostics

> **Environment-variable spellings on this page were audited and corrected on
> .** Every `CRATONVM_*` knob is a **token in a grouped variable**
> (`cratonvm_types::flag_groups`): `CRATONVM_GC=zgc-relocate` enables,
> `CRATONVM_GC=-zgc-relocate` disables, a value goes after a second `=`
> (`CRATONVM_GC=par-threads=8`), and several tokens of one group are
> comma-separated in a **single** assignment. The old per-flag names still work
> and warn once at startup (`[cratonvm] N per-flag variable(s) set directly;
> the supported spelling is now: …`), silenced by `CRATONVM_DBG=-deprecations`.
> An unrecognised *token* is fatal; a misspelt *legacy variable* is silently
> ignored, which is how the two rows corrected in the ZGC table above went
> unnoticed. Per-row verdicts:

> **JFR GC events, .** Until then only ONE of the six VM
> collection doors emitted, with `gcId` the literal `1`, the name `"YoungGC"`,
> the cause always `"Allocation Failure"`, G1's tenuring threshold `15`, and a
> heap summary with `committed = used`, `max = 2 × used`
> (`gengc-plumbing-jfr-gc-events-are-constants-FIXED`).
> Every door now goes through `vm/src/runtime/interpreter/gc_events.rs`:
>
> | event type | emitted | fields |
> |---|---|---|
> | `jdk.GarbageCollection` | every collection, all three doors | `gcId` = the VM's collection ordinal; name `DefNew`/`SerialOld` (generational), `G1New`, `Z`; cause `Allocation Failure` or `System.gc` |
> | `jdk.YoungGarbageCollection` | generational young cycles, G1 pauses | tenuring threshold from `VmHeap::tenuring_threshold` (generational: 3; G1: its adaptive threshold — the literal `15` , gc-common w3-f) |
> | `jdk.OldGarbageCollection` | a generational cycle that reclaimed old gen | — |
> | `jdk.GCHeapSummary` | `Before GC` and `After GC`, every collection | whole-heap used, real committed, `-Xmx` max |
> | `jdk.GCPhasePause` | generational collections, while a recording runs | the collector's phase marks laid out consecutively from the pause start, plus an `other` row for the residual (gen r4w2/obs). G1 and ZGC: none yet; concurrent cycles emit nothing |
>
> Duration is the initiator's pause (roots + collection + reference processing
> + remap), measured from the moment the world is stopped. Concurrent mark
> cycles (ZGC concurrent mark, G1 marking) emit nothing yet.

`-Xlog:gc` (any rule whose tags include `gc` at `info` or finer) now prints one
HotSpot-shaped line per collection through the unified logger, e.g.
`GC(3) Pause Young (Allocation Failure) 24M->3M(96M) 2.345ms`. Until
 the logger was initialised and nothing ever logged to it.
`--verbose:gc` is unchanged: it still prints CratonVM's own
`[GC] generational: …` line, not the HotSpot format. Since it also
prints, on every backend, one `[GC] pause: gc=N door=… ttsp_us=… straggler=…
xt_pass_us=… xt_post_quota_us=… collect_us=… xt_passes=… xt_frozen=… …` line per
collection: `ttsp_us` is that pause's time-to-safepoint, `collect_us` the
collection itself; `straggler` the thread the pause waited for last. Remarks,
initial marks, stack-trace, heap-dump and loop-exit pauses print the same line with
`gc=-` and `work_us=`, so a slow pause in the exit aggregate can be
attributed to its kind; `xt_post_quota_us` the cross-thread take-over's work
between the two (large only when a peer was frozen in compiled code or a
blocked peer had JIT frames; a few microseconds of skip-span publishing
otherwise). The three add up to the pause, request to release. `xt_pass_us`
is the take-over passes' share of `ttsp_us` (part of it, not added to it), so
`ttsp_us - xt_pass_us` is the wait for threads that had to reach a poll. A pause that is slow
because one thread took long to reach a safepoint shows a large `ttsp_us` and
a normal `collect_us`; the exit `[GC] ttsp:` line is the run's aggregate
over every stop-the-world pause (non-collection pauses included), and its
`max_straggler=` names the thread the slowest pause waited for last (a
registry `ThreadId`; `none` when no participating thread was last — see
`docs/GC.md`). The pause line's `gc=N` is the `GC(N)` of the `-Xlog:gc` line
and the JFR `gcId`.

**GC overhead limit** (`UseGCOverheadLimit`'s counterpart,
`CRATONVM_GC_OVERHEAD_LIMIT=0` to disable). Once `GC_OVERHEAD_LIMIT_CYCLES`
(8) collections in a row were each unproductive *while the old generation
could not absorb 2 % of the heap either*, a failed allocation clears the soft
references, retries once and then throws `OutOfMemoryError` without the
last-ditch ladder (G1 and ZGC). On Generational that exit runs one
old-generation collection first, as Serial runs a full collection before
every error, so a program that dropped its data after an earlier
`OutOfMemoryError` gets the memory back; the error follows
that collection directly when it leaves the streak latched. A collection is
unproductive when it freed less than 2 % of the heap capacity, or — on
Generational only, — when the mutators allocated less than
2 % of the heap since the previous forced collection and the live set did not
fall by 2 % (a heap thrashing on TLAB filler frees a little every cycle while
the program makes no progress; `gc_cycle_is_unproductive`).
`CRATONVM_GC_OVERHEAD_PROGRESS=0` removes the progress test and restores the
retry after the old-generation collection. "In a row" counts only the collections run for
a FAILED allocation (the forced door): a productive forced collection resets
the streak, but the threshold-triggered young collections between two forced
ones neither reset nor advance it. That is a decision, not an oversight
 in the generational death spiral the
interleaved young collections are exactly the ones that look productive while
the old generation stays wedged. It also differs from HotSpot's criterion
(98 % of time in GC): it measures reclamation only, not time.

Start a recording with the standard `JFR.start` JMX command. Dump with
`JFR.dump`. The recording can be opened in JDK Mission Control or any
JFR-aware analyser. (`-Xlog:gc*=info:stdout:time,level,tags` is a **unified
logging** spec, parsed by `vm/src/runtime/unified_logging.rs`; it does not
start a JFR recording.)

For an in-process view:

- `--verbose:gc` prints a one-line summary per collection to stderr on all
 three backends (see [`docs/CONFIG.md`](CONFIG.md)). **On Generational this is
 true only **: before that the flag logged an affirmative and
 enabled nothing, so the run produced no per-collection output at all — the
 shutdown `[GC] …` census did still print. See
 `gengc-plumbing-verbose-gc-does-nothing-FIXED`.
- `GenerationalHeap::stats.snapshot` returns a `HeapStatsSnapshot`
 ([`gc/src/gen_heap.rs`](../gc-gen/src/gen_heap/mod.rs)): minor and major
 collection counts, bytes and objects copied and promoted, old-gen bytes
 freed, young and old allocation counts, and the zeroing and TLAB-tail
 counters of the allocation switches above. It has no pause histogram and no
 card-scan counts; pauses are on the `[GC] pause:` lines and the exit
 census.
- Allocation-rate spikes show up as a faster-growing `young_allocations` /
 `old_allocations` between two snapshots, and as a shorter interval between
 `[GC] pause:` lines.

In `release` builds, `tracing::debug!` and `tracing::trace!` calls compile out
(workspace `release_max_level_info` lint). **The production diagnostic channel
is `--verbose:gc` plus the `[GC] …` shutdown census, not JFR** — this paragraph
ended "the JFR path is your production diagnostic channel" ,
which is the opposite of what the boxed audit above establishes. Every `[GC]`
line is an unconditional `eprintln!` and survives a release build.

<!---- begin -->
### Safepoint and handshake switches

| Switch | Default | What it does |
|---|---|---|
<!---- end -->

<!---- begin -->
### Safepoint, handshake and SATB switches

| Switch | Default | What it does |
|---|---|---|
<!---- end -->

<!---- begin -->
### Runtime identity, pause request and SATB gate switches

| Switch | Default | What it does |
|---|---|---|
<!---- end -->

## Common symptoms and remedies

| Symptom | Likely cause | First thing to try |
|---|---|---|
| Long minor-GC pauses (50 ms+) | Young space too large, or too many surviving objects | Shrink the young generation (`-Xmn`, `-XX:NewRatio`) *or* lower `-XX:MaxTenuringThreshold` so survivors leave the young set sooner (Generational). |
| Frequent minor GCs (multiple per second) | Young space too small, or allocation storm | Grow the young generation (`-Xmn`, `-XX:NewRatio`). Confirm with the `young_allocations` rate. |
| Allocation stall / `OutOfMemoryError` under steady-state load | Old gen filling without reclaim | Switch to G1 (better old-gen compaction; not for a workload of large arrays near `-Xmx`, see "Open G1 defects"), or bump `max_heap_size`. Check for retention leaks via HPROF dump (`-XX:+HeapDumpOnOutOfMemoryError`). Under G1 specifically, read `[GC] g1 ihop:` at exit first: if `threshold` was never crossed, no concurrent mark cycle ran, so no mixed collection ran and the old generation was never reclaimed at all — lower `-XX:InitiatingHeapOccupancyPercent`. |
| Long pauses every Nth collection | A stop-the-world old-gen collection inside a young pause (Generational), because the concurrent cycle could not finish before the generation reached 90 %, an old-gen allocation failed, or the legacy policy is selected | Raise `-Xmx`; check `[GC] major_cadence:` for the cause; lower the concurrent start (`CRATONVM_GC=conc-start-percent=<n>`) so the cycle opens earlier. On G1, read `[GC] g1 ihop:` as in the row above. |
| Steady RSS growth over hours/days | Slow-burn retention leak, or a backend that does not give memory back | Generational decommits the old generation's free tail after each stop-the-world old-gen collection (default ON); G1 through the adaptive sizing policy (default ON; `CRATONVM_G1_HEAP_RESIZE=0` turns it off) or `CRATONVM_G1_UNCOMMIT=1`; ZGC every cycle. A VM-built Generational young generation never grows past its initial size, so it is not the cause. Otherwise HPROF dump and look for reference cycles outside collectable roots. |
| Throughput regression after enabling `gpu-offload` | GC deferred by a long-lived `SafepointToken` | Break GPU work into shorter kernels; observe the live-token count with `VmHeap::gpu_critical_count`. |
| Per-object `RemSet` overhead in G1 | Cross-region write storm | Raise `-XX:G1HeapRegionSize` (the ergonomic already picks 1 MiB below a 2 GiB heap) to reduce the number of distinct regions an old object can point into. Check `[g1-accessor] rset ... memo_hit_pct` under `CRATONVM_DBG=g1accessor` (legacy `CRATONVM_DBG_G1ACCESSOR=1`; this row said `CRATONVM_G1_DBG_ACCESSOR`, a name nothing reads, ) first: a high hit rate means the barrier's per-thread edge memo is already absorbing the storm and the region size is not the problem. |

## Further reading

- Where ZGC is going, in one ordered programme with the dependency edges
 between the four current proposals and the refutation criterion for each:
 .
 It also lists which claims in the two older ZGC plans are now out of date.
- Architecture overview: [`ARCHITECTURE.md`](../ARCHITECTURE.md).
- Per-module algorithm notes: every `gc/src/*.rs` file starts with a `//!`
 doc block (e.g. [`gc/src/g1.rs`](../gc-g1/src/g1/mod.rs),
 [`gc/src/concurrent_mark.rs`](../gc-core/src/concurrent_mark.rs),
 [`gc/src/satb.rs`](../gc-core/src/satb.rs)).
- Lock hierarchy (heap is L8): [`vm/src/runtime/lock_order.rs`](../vm/src/runtime/lock_order.rs).
- Embedding the VM from Rust: [`docs/EMBEDDING.md`](EMBEDDING.md).
- Profiling: [`docs/PROFILING.md`](PROFILING.md).
