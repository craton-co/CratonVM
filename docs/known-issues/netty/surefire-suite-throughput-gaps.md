# Netty surefire suite: results match HotSpot, throughput does not

Measured 2026-11-30, results table 2026-12-04, on Linux x86_64 (8 cores), Netty 4.2.20.Final, modules
`common,buffer,transport,codec-base,codec-compression,codec-http`, run through
Maven Surefire 3.5.6 with the project's own configuration and
`-DtestJvm=<cratonvm wrapper>/bin/java` (the `<jvm>${testJvm}</jvm>` hook in
Netty's root `pom.xml`). HotSpot 25.0.5 is the reference.

Every module runs and skips the same tests as HotSpot in both modes, and no
assertion differs. Every remaining failure is a wall-clock `@Timeout` (or a timed
wait) that CratonVM misses because it is slower, mostly with the host loaded;
items 6 and 7 list them, items 1-5 are the throughput causes. HotSpot reports
0 failures and 0 errors in every module.

| module | HotSpot (run / skipped) | `--real-jdk` failures | `--compatible` failures |
|---|---|---|---|
| common | 1460 / 14 | 1 (item 7, `DefaultPromiseTest`) | 0 |
| buffer, default execution | 14030 / 2286 | 0 | 0 |
| buffer, `test-java24-native-access` | 14030 / 2286 | 1 (item 6, `JfrEventsTest`) | 1 (item 7, `SizeClassedChunkCacheTest`) |
| transport | 426 / 9 | 0 | 0 |
| codec-base | 360 / 0 | 0 | 0 |
| codec-compression | 597 / 0 | 0 | 0 |
| codec-http | 9126 / 0 | 0 | 0 |

Which timing tests miss varies from run to run; items 6 and 7 list all seen so far.

Before this record, every CratonVM fork also sat 30 s in `System.exit` and was
killed by surefire (`The exit has elapsed 30 seconds after System.exit(0)`):
stdout bytes after the last newline stayed in Rust's line buffer. Fixed in
`native-api/src/fd_table.rs`.

## 1. An exception crossing compiled frames costs ~150-400 ns

`HttpHeaderValidationUtilTest.headerNameValidationMustRejectAllNamesRejectedByOldAlgorithm`
(and its `Value` twin) loops 2^32 times, throwing a preallocated
`IllegalArgumentException` (overridden `fillInStackTrace`) from a static helper and
catching it in the test method. HotSpot: 43 s for the method. CratonVM: over an
hour; the HTTP module's surefire fork spent ~2 h in this class alone.

Microbenchmark (`ThrowLoop`: `validate(v)` calls `check(c)` four times, `check`
throws the preallocated exception for 1 in 8 inputs, caught in `main`), 20 M
iterations: HotSpot 76-110 ms, CratonVM ~1.9 s (~20x). A throw caught in the
same compiled method is fast (~6 ns, `ThrowLocal`); the cost is the crossing.

`perf` with `CRATONVM_JIT_PERF_MAP=1` on the test method: ~40% of samples are the
crossing helpers: `callee_table_verdict_hit` 10.5% (name compares:
`CRATONVM_JIT_CALLEE_VERDICT_IDENTITY` is default off), `jit_service_callee_deopt`
7%, `jit_local_handler_lookup` 5.7%, `callee_handler_template_hit` 3.5%,
`flush_class_identity_dispatch_memos` 2.2%, `callee_has_exception_table` 2.1%,
`jit_throw_exception` 2.1%.

## 2. `--compatible`: an OSR caller can keep a static call on the dispatch helper

`ThrowLoop` (`--real-jdk`) now runs in ~1.9 s; HotSpot runs it in 76-110 ms, and
the remaining gap is item 1. Under `--compatible`, about one run in eight still
takes ~7.3 s, against 1.9 s for the rest; with the host loaded, timings drift
higher. In those runs ~24% of samples are `jit_frame_chain_entry::push_entry_in`
and `jit_invoke_dispatch_body_inner`: `main`'s OSR body calls `validate(I)V`
through `call_compiled_entry_under_owner` instead of a direct `CALL`.

Sequence in a slow run (`CRATONVM_DBG=jitc`): `validate`'s first two C2 bodies
go not entrant right after publishing (the spliced `check` throw arm traps on
its first throw); the third (1298 bytes) publishes and fires a late-bind OSR
recompile of `main`. In that recompile `ir-direct-call MISSED
ThrowLoop.validate(I)V @pc=39`, `osr-splice-refused ... precise exception
frames and a body that can throw`, then `retire-cell @pc=39 -> validate`, and
the published OSR body keeps the helper call for the life of the loop. Fast
runs reach the same misses on earlier compiles; which OSR body wins decides
the mode. Same family as item 3.

## 3. Compiled `invokestatic` falling to the by-name tail under concurrency

`buffer` runs its `AbstractByteBufTest` subclasses concurrently
(`junit.jupiter.execution.parallel.mode.default = concurrent`). HotSpot runs the
module's slowest class in ~27 s inside the fork; `PooledBigEndianDirectByteBufTest`
standalone is 2 s on HotSpot and 27 s on CratonVM, and the concurrent fork is far
slower again. A `perf`/`gdb` sample of the fork: every busy ForkJoin worker is in
`jit_invoke_dispatch_body_inner` -> `invoke_static_or_native_prepared` (the
by-name static tail, `jit_invoke_dispatch_body.rs`) ->
`invoke_on_class_shared_inner` -> `closed_url_classloader_ids::defining_loader_for`.
Flat profile: `execute_with_entry_jit` 19.5%, `memcmp` 10.4%,
`defining_loader_for` 7%, `invoke_on_class_shared_inner` 6.8%,
`RawRwLock::lock_shared_slow` 5.9%. So these sites are refused by
`try_jit_static_bytecode_callee` and re-resolve their owner by name on every call,
contending on shared read locks.

The same profile also appears single-threaded, as a slow state a process can enter
and stay in. One `--real-jdk` `codec-compression` fork (2026-12-04) ran its
`*IntegrationTest` classes 5-10x slower than the previous run
(`SnappyJumboSizeIntegrationTest` 1943 s against 183 s; HotSpot 15 s) and still
passed. In the live process every sampled `try_jit_static_bytecode_callee` call was
for `HeapByteBufUtil.setByte([BII)V`, reached from `AbstractByteBuf.setByte`.

Short reproducer, probably the same state: `ZstdEncoderTest` alone under
`--real-jdk` takes 5-8 s or 10-34 s. 44 of 120 runs were over 10 s (two builds, 60
runs each, host shared with the suite), so compare many runs, not one.

## 4. `ResourceLeakDetectorTest.testConcurrentUsage` margin to its 60 s `@Timeout`

50 threads track and close 5 M `ResourceLeakDetector` leaks. HotSpot 3 s; both
CratonVM modes ~21 s standalone. With a second suite running on the same 8 cores
the `--compatible` fork crossed the 60 s timeout. Flat profile, no single owner:
throwable backtrace capture (`TraceRecord`), monitor inflation, ZGC field access,
`Reference.clear0` (`retire_cleared_reference` takes `ref_processor.lock()` when
the reference's allocation note has left the caller's 64-entry cancel window; the
test closes its 100 resources oldest-first).

## 5. `ByteBuffer.get()` on a heap buffer is an out-of-line `Unsafe` native call

`AbstractByteBufTest.testInternalNioBuffer` reads 64 M bytes through
`ByteBuffer.get()` with `assertEquals(byte, byte)` per byte. Standalone
(`BigEndianHeapByteBufTest#testInternalNioBuffer`): HotSpot 3.4 s, CratonVM 73-84 s.
Profile: `VmHeap::load_and_forward_inner` 9.2%, `safe_native_call_impl` 7.7%,
`VmHeap::kind_of` 5.1%, `try_lean_native_door` 5%, `ZObjectStarts::contains` 4.9%,
`direct_helper_tail_would_refuse` / `direct_helper_gate_refuses` 5.3%,
`native_unsafe_get_long_volatile` 2.2%: the `ScopedMemoryAccess` -> `Unsafe`
accessors behind `HeapByteBuffer.get` are refused by the direct helpers and run
as natives with a heap-object validation per access. In the `buffer` fork ten
classes reach this test at once (concurrent mode) and each spent >18 CPU-minutes
in it, so the module takes hours where HotSpot takes ~5 min.

## 6. `JfrEventsTest.adaptiveJfrChunkAllocation` misses its 10 s class `@Timeout`

The only test-level divergence in `buffer` under `--real-jdk` (both modes fail it
standalone too). The event IS delivered; it arrives late. Probe replicating the
test body with no timeout (`RecordingStream` + `AllocateChunkEvent`, then
`new AdaptiveByteBufAllocator(true, false).directBuffer(128).release()`):

| | stream started | allocated | event |
|---|---|---|---|
| HotSpot | 1.7 s | 2.7 s | 3.4 s |
| `--real-jdk` | 9.6 s | 17.8 s | 18.6 s |
| `--compatible` | 11.5 s | 17.3 s | 20.8 s |

Cold-start cost of `jdk.jfr` stream startup and of Netty's `PlatformDependent`
static initialisation; nothing is lost. The other nine `JfrEventsTest` methods
pass because they run after this warm-up.

## 7. Timing-margin tests in `common`

Each passes when given time; each has a wall-clock limit cratonvm reaches on a
busy host. Standalone, unloaded host unless noted:

| test | limit | HotSpot | `--real-jdk` | `--compatible` |
|---|---|---|---|---|
| `SingleThreadEventExecutorTest.testSuspendDoesNotRaceWithCancelledScheduledTask` (2000 thread start / suspend / join rounds) | 30 s | 11.7 s | 31 s (host loaded) | >30 s |
| `ResourceLeakDetectorTest.testConcurrentUsage` (item 4) | 60 s | 3 s | 21 s | 21 s; >60 s in the surefire fork |
| `ObjectCleanerTest.testCleanupContinuesDespiteThrowing` | 5 s | pass | pass (7 s class) | pass standalone; timed out in the surefire fork |
| `AutoScalingEventExecutorChooserFactoryTest.testScaleDown` / `testScaleUp` (50 ms monitor period, then a fixed 200 ms sleep before asserting the executor count) | 200 ms window | 17 s class, 3/3 pass | 18 s class, 3/3 pass; failed once in the surefire fork (load ~15) | 18 s class, 3/3 pass |
| `DefaultPromiseTest.testNoStackOverflowWithDefaultEventExecutorB` (chain of twice the measured recursion depth) | 2 s | 0.1-0.2 s | 0.6-1.4 s; failed once in the surefire fork (2026-12-04) | 0.6-0.9 s |

The same shape in `buffer` under `--compatible` (concurrent fork; each passes
standalone in both modes, e.g. `testThreadCacheDestroyedByThreadCleaner` 5.5-9.5 s
against HotSpot 6.9 s): `CompositeByteBufTest` subclasses'
`testDuplicateReadGatheringByteChannelMultipleThreads` (30 s) and
`testSliceBytesInArrayMultipleThreads`, and
`PooledByteBufAllocatorTest.testThreadCacheDestroyedByThreadCleaner` (20 s). The
fork is saturated by item 5 while they run.

`--real-jdk` hits the same `testDuplicate/SliceReadGatheringByteChannelMultipleThreads`
30 s limits: 4 of them in one surefire run (2026-12-03), none in the next; 32/32
standalone runs take about 1 s. The stall has not been caught in a thread dump, so
starvation by the saturated fork is the likely cause, not a proven one.

`SizeClassedChunkCacheTest.concurrentScansTerminateWhenNoCapacity` (30 s limit, 4
threads x 1000 polls over Mockito mocks) failed once under `--compatible`
(2026-12-03). Run side by side on the same loaded host, three runs each: HotSpot
2-3 s, `--real-jdk` 15-19 s, `--compatible` 13-37 s. It finishes when given time, so
it is slow mock calls, not the livelock the assertion message names. Not profiled.

With the host at load average 14-34 (other jobs), the `--compatible` HTTP fork
also failed `WebSocketHandshakeHandOverTest.testClientHandshakerForceClose` and
`HttpContentCompressorTest.testExecutorPreserveOrdering` (plus the class's
`LeakPresenceExtension` check that follows it); both classes pass standalone in
both modes (16-24 s against HotSpot's 6 s). Under the same load HotSpot itself
fails `DefaultChannelPipelineTest.testRemoveOfHandlerReplacedConcurrently`
(10 s limit), so that one is not a CratonVM divergence.

`DefaultPromiseTest` sizes its chain from a cold recursion: ~52,800 frames on
CratonVM's main thread against ~21,400 on HotSpot (59,000 once warm), because
CratonVM enters the compiled body sooner. That makes the chain 2.5x longer; the
rest of the gap is per-listener cost.

The first row is thread lifecycle latency (`Thread.start`, executor wake-up, `join`):
~15 ms per round against HotSpot's ~6 ms.

## Repro

Classpath: `mvn dependency:build-classpath -pl <module> -Dmdep.includeScope=test`
plus `target/test-classes:target/classes` and `junit-platform-launcher` 1.14.3; a
JUnit launcher main that selects a class or `class#method` and calls
`System.exit(0)`. Suite: `mvn test -pl <modules> -DtestJvm=<dir>/bin/java` where
`<dir>/bin/java` execs `cratonvm [--compatible] --java-home <jdk> "$@"` and
`<dir>/release` is copied from the JDK.
