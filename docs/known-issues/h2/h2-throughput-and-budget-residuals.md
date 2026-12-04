# H2 — the census classes that still miss, or only just make, the 300 s cap or an in-test time budget (OPEN 2026-09-23)

**Recheck 2026-11-23:** On linux-x64 with OpenJDK 25.0.5.1 and a release build
of `dev`, all three `TestBtreeIndex` runs failed with null iterator errors.
HotSpot passed three runs in 2.52–2.59 s. The isolated ordered-scan probe
completed 500,499 rows per iteration, with warm file-backed iterations of
899–950 ms on CratonVM and 96–104 ms on HotSpot. Both execution modes also
failed the fixed-seed B-tree probe. `TestTransaction` and `TestBenchmark`
failed in the same recheck. A single index-creation reproduction passed, which
is insufficient to close the intermittent corruption.

**B-tree correctness root cause and recheck:** post-escape-analysis dead-code
cleanup cleared safepoint locals that named scalar-replaced allocations, even
when the scalar-replacement map still held the recipe needed by deoptimization.
The lowerer then resumed `IndexCursor.prepare` without its enhanced-for
iterator. A regression test reproduced the lost snapshot slot before the fix
and passes after cleanup preserves those mapped object IDs. The full
`TestBtreeIndex` now passes three fresh runs in both `--real-jdk` and
`--compatible` on the diagnostic build (`LTO=false`, 16 codegen units); these
correctness runs do not establish the requested ≤3× HotSpot throughput ratio.

**Post-merge WSL recheck (2026-11-24):** from the merged `dev` checkout in
`C:\craton\CVM` at `09661f74bb`, the optimized fat-LTO release passed three
fresh full-class runs in each CratonVM mode. Interleaved with three HotSpot
runs per mode, the `--real-jdk` median was 12.13 s versus 2.25 s HotSpot
(5.39×; ranges 11.48–12.53 s and 2.09–2.86 s). `--compatible` was 11.50 s
(5.18×; range 11.07–12.19 s). Both remain above the ≤3× target. These exact
merged-source results update `performance.md`.

**Merged `CVM` recheck (2026-11-25):** after fetching the latest `origin/dev`
and merging the nested polymorphic single-pass guard change into the main
`C:\craton\CVM` checkout, a fat-LTO release was built from that merged tree.
Six fresh full-class runs per arm all passed. Median wall times were 2.081 s
HotSpot (1.975–2.533 s), 12.687 s CratonVM `--real-jdk` (11.814–14.021 s,
6.10×), and 11.475 s `--compatible` (10.625–11.839 s, 5.52×). The randomized
test seeds produce visible run-to-run spread; both CratonVM modes still exceed
the 3× target.

**Post-push WSL2 recheck (2026-11-25):** rebuilt the pushed `dev` source at
`b7e7732073` with fat LTO and ran six fresh full-class processes per arm,
interleaving HotSpot / `--real-jdk` / `--compatible`; all 18 passed. The wall
time medians were 3.480 s HotSpot (2.770–4.030 s), 21.870 s CratonVM
`--real-jdk` (20.070–25.700 s, 6.28×), and 23.045 s `--compatible`
(18.220–28.110 s, 6.62×). Both modes remain above the ≤3× target.

**Latest-dev WSL2 recheck (2026-11-26):** built exact `dev` source
`ee6d407d87` with fat LTO. Six fresh full-class `TestBtreeIndex` processes per
arm passed, interleaved with HotSpot. Medians were 2.830 s HotSpot
(2.440–3.190 s), 17.660 s `--real-jdk` (15.450–18.860 s, 6.24×), and
15.720 s `--compatible` (14.960–17.520 s, 5.55×). The ≤3× target remains
open. Three fresh `TestBenchmark.testConcurrency()` runs passed all 33 rounds
with 128 readers. A full `TestBenchmark` run passed HotSpot in 149.58 s; the
CratonVM run was terminated at its 300 s timeout during the first SQL index
phase. Its shutdown log included `Chunk 166 not found`, so this timed run is
not counted as either a full pass or a reproduced MVStore defect.

**Post-Unsafe-prefix-guard WSL2 recheck (2026-11-26):** commit
`a8588c1b77` keeps nested spliced `Unsafe` primitive accesses on the ordinary
dispatch route. A 5,000-open ZIP probe and three fresh full-class
`TestFileSystem` runs passed in each CratonVM mode on the exact merged `CVM`
binary, with the working directory on Linux ext4. The full-class medians were
8.620 s HotSpot (8.380–10.880 s), 48.910 s `--real-jdk` (28.480–80.360 s,
5.67×), and 30.660 s `--compatible` (30.450–32.180 s, 3.56×). Six fresh
`TestBtreeIndex` runs per arm also passed: 2.895 s HotSpot (2.560–3.240 s),
16.595 s `--real-jdk` (14.330–20.620 s, 5.73×), and 17.845 s `--compatible`
(12.250–20.740 s, 6.16×). Both remain above the requested B-tree ≤3× target.

The full `TestBenchmark` is still not correct after its concurrency phase.
`--real-jdk` failed when `FileStore.readPageFromCache` cast a reclaimed `Page`;
the GC guard found a live `CacheLongKeyLIRS.Entry` still holding that stale
reference in field 0. The additional `in_published_snapshot=false` report is
not evidence of a missing stack root here: `checkcast` has popped its receiver
into a Rust local before reporting it. `--compatible` failed with a null page
in `PageReference.getPage` during index creation. The pre-guard binary also
failed the full sequence, with `Page.getNodeType()` resolved without a Code
attribute. An isolated million-row `testCreateIndex(true)` passed in HotSpot
(4.54 s), `--real-jdk` (44.25 s), and `--compatible` (52.77 s). The `--nojit`
full-class control exceeded 300 s during the concurrency phase. These results
leave a cross-phase cached-reference/JIT/GC correctness residual; they do not
implicate MVStore header size handling. `Chunk.estimateHeaderSize()` reserves
the current header plus 104 bytes for field growth and one newline;
`writeChunkHeader()` throws if completed metadata exceeds that reservation, and
`readChunkHeader()` scans for a newline within `MAX_HEADER_LENGTH` (1,024
bytes). This review found no reservation or read-cap defect.

At the older revision, the `-osr` isolation was inconclusive because both the runtime flag
reader and grouped minus-token mapping ignored the opt-out at that revision.
They have since been repaired. With the direct opt-out verified by the absence
of OSR bodies in the perf map, the B-tree probe still reproduced the null
iterator failure. The latest full-class B-tree runs no longer reproduce that
failure; the separate full `TestBenchmark` cached-reference failure remains
open.

Further diagnostic builds implicate compiler transformations that depend on
scalar-replacement deoptimization metadata, but do not establish a fix. With
those transformations suppressed, `TestBtreeIndex` passed three runs in
22.9–33.4 s; one of three compatible-mode fixed-seed runs and one of three
index-creation runs still failed. A separate index-creation failure reached
`Page.getNodeType` with a receiver whose class ID was zero, consistent with
object corruption. These diagnostic builds do not satisfy the requested 3×
HotSpot throughput gate or the correctness gates.

With an 8 GiB heap and GC logging, all three fixed-seed B-tree runs failed with
the null-iterator error before any collection was logged. Disabling IR scalar
replacement passed those fixed-seed runs three times; disabling boxed-value
folding or local character-array lowering separately did not. These controls
are diagnostic and do not establish the underlying defect.

The table below records the earlier census, superseded by the recheck above.

Further method-scoped escape-analysis controls found that suppressing scalar
replacement in both `IndexCursor.prepare` and
`Select.fireBeforeSelectTriggers` passes the fixed-seed B-tree probe 3/3;
suppressing it in either method alone does not. The index-creation reproduction
also passed 3/3 with a 16 GiB Serial GC heap. The method pair is a diagnostic
boundary, not yet a proven root cause or an accepted repair.

An instrumented eight-iteration ordered scan completed with the expected
500,499 rows each time. Its escape-analysis log showed one four-field object
candidate in `IndexCursor.prepare`, created through the `ArrayList.iterator()`
call. This is consistent with the iterator local that later becomes null, but
the captured candidate fields do not yet prove a bad deoptimization recipe.

| | |
|---|---|
| **Status** | OPEN (partially resolved). `org.h2.test.store.TestBenchmark` is **FIXED** and passes in both `--real-jdk` (2.77× HotSpot) and `--compatible` (3.03× HotSpot) on fat-LTO (`8eb83d5c4d`). `TestBtreeIndex` passes 6/6 per arm at 5.17× (`--real-jdk`) and 5.02× (`--compatible`) on Windows fat-LTO (5.73× / 6.16× on WSL2 `a8588c1b77`), remaining above the requested 3× target. `TestFileSystem` passes 3/3 per arm at 5.69× (`--real-jdk`) and 5.67× (`--compatible`) on Windows fat-LTO (5.67× / 3.56× on WSL2 `a8588c1b77`), also above 3×. `TestTransaction` passes 3/3 per mode on WSL2 `a8588c1b77`, but fails `testMergeUsing`'s 50 ms lock budget intermittently on Windows (`1/3` `--real-jdk`, `2/3` `--compatible`). `h2-four-day-recovery-work-log.md` has been retired to `docs/internal/`. |
| **Source** | The 2026-09-22 class-by-class census, resolved in `nonpassed-classbyclass-census-RESOLVED-20260923.md`. That census is historical context; the open gates in this record reflect the merged-tree probes below. |
| **Measured on** | (1) linux-x64 under WSL2 with test working directories on ext4, OpenJDK 25.0.5.1, fat-LTO release built from merged `C:\\craton\\CVM` `dev` at `a8588c1b77`, default collector, `--Xmx 1g`; (2) Windows x64 (`fix/h2-residuals` at `8eb83d5c4d`, merged `origin/dev`), OpenJDK 25.0.3.9, fat-LTO release (`--bin cratonvm`), `--Xmx 1g`. HotSpot controls ran interleaved on the same host. |

## `org.h2.test.db.TestTransaction` — a 50 ms lock budget

`TestAll` sets `lockTimeout = 50` ms. In `testMergeUsing`, two sessions MERGE
the same 50 rows, and the second waits for the first to commit. It passes only
if the first session's whole 50-row batch plus commit fits inside 50 ms.

| Full `TestTransaction` class (WSL2 `a8588c1b77`) | median wall time (range) | result |
|---|---:|---|
| HotSpot | 9.41 s (9.18–9.52 s) | 3/3 passed |
| CratonVM, `--real-jdk` | 14.13 s (14.05–15.87 s) | 3/3 passed |
| CratonVM, `--compatible` | 14.55 s (14.11–14.82 s) | 3/3 passed |

On Windows fat-LTO (`8eb83d5c4d`, 3 interleaved rounds, `--Xmx 1g`), `TestTransaction` passed 3/3 on HotSpot (`10.30 s`, range `9.92–10.38 s`), `1/3` on `--real-jdk` (`12.71 s` median, range `12.49–20.95 s`), and `2/3` on `--compatible` (`19.14 s` median, range `13.14–19.97 s`); all three failing runs hit `AssertionError: Expected: 100 actual: 50` at `TestTransaction.testMergeUsing:446` when the background connection lost the 50 ms `LOCK_TIMEOUT` race during startup/JIT warmup.

All nine full-class fresh processes passed on the exact merged `a8588c1b77`
binary. The standalone cold `MergeProbe` starts two competing sessions without
a startup latch; in six one-repetition processes per CratonVM mode, the worker
lost the initial lock race while the main session completed. The full test
class runs `testMergeUsing` after other transaction tests have warmed the VM,
so the isolated helper does not establish a current class-level 50 ms failure.
The earlier 5/6 isolated count is retained only as harness history, not as a
throughput residual.

## `org.h2.test.unit.TestFileSystem` — direct-buffer throughput

The nested Unsafe-prefix guard fixes the ZIP2 correctness failure. Three fresh
full-class runs passed in each CratonVM mode on the exact merged `a8588c1b77`
binary with WSL2 test working directories on ext4. Medians were 8.62 s HotSpot
(8.38–10.88 s), 48.91 s CratonVM `--real-jdk` (28.48–80.36 s, 5.67×), and
30.66 s `--compatible` (30.45–32.18 s, 3.56×). On Windows fat-LTO (`8eb83d5c4d`,
3 interleaved rounds, `--Xmx 1g`), all three runs per arm also passed: HotSpot
`15.54 s` (`15.07–15.61 s`), `--real-jdk` `88.46 s` (`85.23–97.88 s`, `5.69×`),
and `--compatible` `88.14 s` (`86.25–89.10 s`, `5.67×`). The class finishes
within the 300 s cap, but remains slow. The `testConcurrent` path compresses and
expands 64 KB pages through **direct** `ByteBuffer`s, one
`get()`/`put()` per byte.

Under `--real-jdk`, `ByteBuffer.allocateDirect` is real bytecode, so its
memory comes from `Unsafe.allocateMemory`: an arena **handle** (bit 62 set, see
`unsafe_natives_ext::unsafe_arena::ARENA_TAG`), not an OS pointer. Every byte
access is then a JIT → `Unsafe.getByte/putByte` native crossing plus an
`ArenaStore::locate` range lookup. `perf` on the probe below is 38 % native
dispatch (`safe_native_call_impl`, `forward_jit_reference_args`,
`try_jit_site_cached_native_dispatch`, `decode_dispatch_values_into_shaped`, `jit_invoke_virtual_mic_body`, `forward_jit_arg_at`)
and 12 % arena (`unsafe_arena_copy_out`/`_in`, `ArenaStore::locate`).

Six interleaved rounds of the isolated `NioMemProbe` after the Unsafe-prefix
guard measured these medians (ranges in parentheses):

| Prefix, 10,000 write+read ops | HotSpot | `--real-jdk` | `--compatible` |
|---|---:|---:|---:|
| `memFS:` | 39 ms (36–45) | 116 ms (84–135) | 103 ms (85–148) |
| `memLZF:` | 60 ms (53–68) | 102 ms (87–119) | 112 ms (75–116) |
| `nioMemFS:` | 28 ms (23–34) | 72 ms (66–88) | 96 ms (74–138) |
| `nioMemLZF:1:` | 1,119 ms (1,007–1,304) | 9,397 ms (4,226–10,960) | 10,416 ms (4,068–10,828) |
| `nioMemLZF:12:` | 1,088 ms (920–1,439) | 8,003 ms (4,305–8,991) | 8,430 ms (3,846–10,209) |
| `encrypt:0007:` | 30 ms (25–43) | 181 ms (159–251) | 170 ms (130–212) |
| `cache:encrypt:0007:` | 19 ms (15–24) | 56 ms (45–68) | 71 ms (58–100) |

The full-class pass therefore hides a substantial remaining compressed NIO
direct-buffer gap: about 8.4× `--real-jdk` and 9.5× `--compatible` on
`nioMemLZF:1:`. The ranges are wide, so these measurements locate a hot path
but are not a quiet-host performance gate.

This wall was already known before the census, measured per filesystem prefix
on 2026-08-07: `nioMemLZF:1:` 995 s against HotSpot 0.8 s, and
`encrypt:0007:` / `cache:encrypt:0007:` 261 s / 207 s against 1.3 s / 0.9 s.
The analysis and the two bounded projects that would close it are in the block
comment above `DbbElemFields` in `native-io/src/direct_buffer.rs`:

* stop bailing to bytecode on an out-of-range index, so the element natives
  can claim LEAF;
* a JIT intrinsic that lowers the element access inline. That cannot be
  emitted while `allocateDirect` memory is an arena handle, because inline
  code cannot do the locked map probe that resolves one.

The census's own FAIL on this class was a different, fixed defect (the shared
`Util$BufferCache`, D2 there). With it gone, the class runs into this wall
instead. The netty compression wall
(`compression-cluster-testhugedecompress-180s-throughput-wall-20260827.md`) has
the same one-crossing-per-element shape on heap buffers.

The older 2,400 s timeout predates the current passing full-class runs.

## `org.h2.test.synth.TestBtreeIndex` — flat throughput

HotSpot 2.5 s. `main` runs the test three times with `config.big`, which is
12 iterations of `testAddDelete` (999 ordered scans over a shrinking
1,000-row table, 500,499 rows read) plus a 1,000-insert string-key fuzz.
`BtreeProbe` isolates `testAddDelete`: historical single-iteration runs were
8 s on CratonVM against 0.15–0.6 s on HotSpot. A current one-repetition
diagnostic returned the expected 500,499 rows and measured 0.53 s HotSpot,
5.27 s `--real-jdk`, and 2.08 s `--compatible` for the scan/delete loop; setup
and teardown add more wall time. The latest six fresh full-class runs per arm on WSL2 (`a8588c1b77`) all pass,
with median throughput 5.73× HotSpot in `--real-jdk` and 6.16× in `--compatible`.
On Windows fat-LTO (`8eb83d5c4d`, 6 interleaved rounds, `--Xmx 1g`), all six
runs per arm passed with improved ratios: HotSpot `5.63 s` (`5.57–8.83 s`),
`--real-jdk` `29.10 s` (`28.25–33.35 s`, `5.17×`), and `--compatible` `28.24 s`
(`27.31–30.88 s`, `5.02×`). Profiles vary between parser preparation and
transaction commit; the isolated probe profile has no stable dominant method.
The previous size-cap and polymorphic-splice experiments did not improve the
paired medians. The ≤3× target remains open.

Part of the time was a discrete cliff, and it is gone. Each duplicate-key
insert in the fuzz builds an error message that quotes a key of up to 8,000
characters through H2's `StringUtils.quoteStringSQL`, and that was quadratic
until `String.codePointAt` stopped decoding the whole string per call (D7 in
the census page). The prior 192 s pass and 81 s full-suite pass predate the
latest WSL2 run. The current six-run recheck above passes; the remaining issue
is throughput, not correctness.

## `org.h2.test.store.TestBenchmark` — FIXED on `8eb83d5c4d`

On `8eb83d5c4d` (Windows x64 fat-LTO, `--Xmx 1g`), the full `TestBenchmark`
passes in both modes with zero stale-reference or null-page failures:

| Full `TestBenchmark` class (`8eb83d5c4d`) | wall time | ratio vs HS | result |
|---|---:|---:|---|
| HotSpot (OpenJDK 25.0.3.9) | 176.73 s | 1.00× | PASS |
| CratonVM, `--real-jdk` | 488.90 s | 2.77× | PASS |
| CratonVM, `--compatible` | 536.20 s | 3.03× | PASS |

The earlier `a8588c1b77` failure (stale `Page` reference in
`FileStore.readPageFromCache` after 11 collections in `--real-jdk`, null page
in `PageReference.getPage` in `--compatible`) is resolved alongside the ZGC
split `NewArray` length-staging fix (`9adda2fdc6`), inline prefix screening and
LIFO fresh-C1 queueing (`96c81a1f0a`, `edb60902bc`), and the merged `origin/dev`
opcost/GC updates (`ab6ce3d1f0`).

## `org.h2.test.store.TestMVStoreBenchmark` — MVMap put/remove throughput

The test runs up to five rounds of the same `put`/`get`/`remove` workload over
`MVMap`, `ConcurrentHashMap` and `ConcurrentSkipListMap`. It stops early once
`MVMap` is under 1.5× the skip-list time and then asserts `mv < tree * 2`.
HotSpot meets that in one round (about 1.3×).

The C2 bailout that kept `MVMap`'s compare path on the baseline tier is fixed
(`docs/internal/fixed-suite-bugs/h2/chained-final-instanceof-strengthen-broke-c2-mvstorebenchmark.md`).
Measured on an idle linux-x64 host on 2026-12-02 with `--Xmx 2g`:

| | class wall time | `MVMap` per round | `ConcurrentSkipListMap` per round | result |
|---|---:|---:|---:|---|
| HotSpot | 108 s | 17.0 s (loaded host) | 13.1 s (loaded host) | PASS |
| CratonVM, `--real-jdk` | 757 s | 32.5–34.1 s | 11.0–18.2 s | FAIL, `mv` ≈ 2.9× `tree` |
| CratonVM, `--compatible` | 661 s | 31.3–32.3 s | 10.2–10.7 s | FAIL, `mv` ≈ 3.1× `tree` |

The remaining `MVMap` time is in `put` and `remove`: a profile spreads it over
allocation, the `Object.clone` helpers that `Page.copy` uses, TLAB zeroing and
GC rather than any single compiled method. `DecisionMaker.decide` and
`MVMap.operate` are recompiled several times during the run.

## Lock-timeout budgets under load (`TestCachedQueryResults`)

`TestCachedQueryResults` takes a row lock with `FOR UPDATE WAIT 0.5` from many
tasks and expects every one to increment the counter. In a one-process run of
the whole suite on a loaded host (load average about 35), `--compatible` got
99,986 of 100,000 increments. The missing tasks logged
`Timeout trying to lock table "COUNTER"`, and no lost update was reported. The
class passes when run on its own in both modes. It is the same 50–500 ms lock
budget shape as `TestTransaction` above.

## Re-measuring

The archived probes are at
`docs/internal/repo-archive/tools/probes/{MergeProbe,NioMemProbe,BtreeProbe}.java`.
Each file's header gives its arguments, and each needs H2's `target/classes` on
the classpath. Run them on HotSpot and CratonVM with the same classpath. To run
a class alone:

```bash
cratonvm --java-home <jdk-25> --Xmx 1g -c <h2 classes:test-classes:deps> org.h2.test.unit.TestFileSystem
```
