# Benchmarking CratonVM

Performance depends on the workload, hardware, JDK, collector, execution policy,
and build profile. Public result claims require checksum parity and measurements
from the same source revision; stored investigation results are local artifacts.

## CPU benchmarks

`tools/bench/CratonBench.java` contains the arithmetic, Fibonacci, sieve, matrix,
binary-tree, HashMap, and string/regex workloads. The maintained runner builds
and compares the supported suites with HotSpot:

```sh
cargo build --release -p cratonvm-cli
python tools/bench/run-published-ci.py --help
python -m unittest tools/bench/test_published_ci.py
```

Use the [benchmark methodology](docs/benchmarking/methodology.md) and
[reliability gate](docs/benchmarking/reliability-gate.md). Record compiler,
CPU, JDK, flags, checksums, repeated samples, and variation with the results.
Compare the foundational `--real-jdk` policy and the `--compatible` optimization
layer separately. A microbenchmark result does not establish framework throughput.

### CPU measurement environment


The main CPU matrix was measured on the dedicated Contabo Linux benchmark host with the following specification:
- **Processor**: AMD EPYC 9V45 96-Core Processor (Zen 4 architecture, family 26, model 2, stepping 1), 8 vCPUs assigned, SMT enabled (2 threads/core, 4 physical cores)
- **Caches**: L1d 192 KiB (4 instances), L1i 128 KiB (4 instances), L2 4 MiB (4 instances), L3 32 MiB shared
- **Host OS & Kernel**: Ubuntu 24.04.1 LTS, Linux kernel `7.0.0-1014-contabo #14~24.04.1-Ubuntu SMP PREEMPT x86_64`
- **Reference JDK**: OpenJDK JDK 25 LTS (Temurin-25.0.4+7, build 25.0.4+7-LTS, C2 HotSpot Server VM)
- **CratonVM**: Release build tested under compatible mode (`--compatible`)

### Methodology

- **Isolated Processes**: Every measurement runs in a fresh, isolated process invocation per benchmark phase and iteration to eliminate heap pollution, code cache bias, and GC state leakage.
- **Interleaved Execution**: Runs are strictly interleaved across VM configurations (`cvm_zgc` → `cvm_g1` → `hs_zgc` → `hs_g1`) to ensure transient host conditions affect all configurations symmetrically.
- **Garbage Collectors Tested**:
  1. **ZGC**: Low-latency ZGC (`-XX:+UseZGC`)
  2. **G1**: Multi-threaded balanced throughput/latency collector (`-XX:+UseG1GC`)
- **Memory Flags**: Fresh process per measurement with `-Xmx16g` for large heap allocations and `-Xmx8g` baseline.
- **100% Checksum Verification**: Output checksums are printed and strictly verified against HotSpot across every run and every size parameter. Zero mismatches permitted.
- **Metric**:
  $$\text{Ratio (best for CratonVM)} = \min\left(\frac{\text{CVM ZGC}}{\text{HotSpot ZGC}}, \frac{\text{CVM G1}}{\text{HotSpot G1}}\right)$$
  (Values $< 1.0\times$ indicate CratonVM is faster than HotSpot).

### CPU benchmark results

#### 1. Arithmetic

Long integer arithmetic loop exercising arithmetic operations, shifts, and remainder calculation (`sum += i * 3 - i / 2 + i % 7`).

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:----------|---:|---:|---:|---:|---:|
| **100M**  | 234 ms | 171 ms | 243 ms | 168 ms | 1.37x |
| **1B**    | 2,410 ms | 1,536 ms | 2,406 ms | 1,549 ms | 1.55x |
| **10B**   | 24,045 ms | 15,273 ms | 23,571 ms | 16,550 ms | 1.42x |

#### 2. Fibonacci

Recursive Fibonacci calculation (`fib(n) = fib(n-1) + fib(n-2)`) testing method prologue/epilogue overhead, fast guarded recursive call dispatch, and call frame management.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **40** | 23 ms | 469 ms | 23 ms | 480 ms | **0.05x** |
| **44** | 23 ms | 3,239 ms | 23 ms | 3,243 ms | **0.01x** |
| **48** | 28 ms | 22,223 ms | 26 ms | 22,153 ms | **0.00x** |

#### 3. Sieve

Sieve of Eratosthenes prime generation across multiple repetitions over dynamically allocated `boolean[]` heaps, testing bounds-check elimination and array store performance.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **50K × 10K** | 972 ms | 1,564 ms | 920 ms | 1,639 ms | **0.56x** |
| **100K × 20K** | 4,116 ms | 6,411 ms | 4,104 ms | 6,612 ms | **0.62x** |
| **100K × 60K** | 12,211 ms | 18,600 ms | 12,725 ms | 18,920 ms | **0.66x** |

#### 4. Matrix

Square matrix integer multiplication with allocation and triple-nested loops ($O(N^3)$), testing vectorisation, cache locality, and nested loop lowering.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **720x720** | 667 ms | 618 ms | 677 ms | 601 ms | 1.08x |
| **1280x1280** | 9,001 ms | 12,721 ms | 10,109 ms | 8,532 ms | **0.71x** |
| **2560x2560** | 163,509 ms | 198,877 ms | 257,808 ms | 179,363 ms | **0.82x** |

#### 5. Binary Trees

Classic binary trees allocation, traversal, and deallocation benchmark testing high-rate object allocation, GC young generation collection, and pointer chasing.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **16** | 327 ms | 367 ms | 374 ms | 150 ms | **0.89x** |
| **18** | 1,554 ms | 1,434 ms | 1,744 ms | 584 ms | 1.08x |
| **20** | 7,918 ms | 4,838 ms | 6,971 ms | 2,551 ms | 1.64x |
| **22** | 34,324 ms | 18,620 ms | 35,627 ms | 10,035 ms | 1.84x |
| **24** | 164,915 ms | 72,440 ms | 163,734 ms | 45,157 ms | 2.28x |

#### 6. HashMap

Heavy insertion and retrieval workload on standard `java.util.HashMap` (`put` and `get`), testing object hashing, table resizing, reference manipulation, and boxed key access.

| Iteration | CVM + ZGC | HotSpot + ZGC |  CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:----------|----------:|--------------:|----------:|-------------:|--------------------------:|
| **1M**    |    235 ms |        120 ms |    265 ms |       117 ms |                     1.96x |
| **5M**    |    749 ms |        487 ms |    856 ms |       595 ms |                     1.44x |
| **10M**   |  1,313 ms |        969 ms |  1,499 ms |     1,070 ms |                     1.35x |
| **50M**   |  8,910 ms |      7,361 ms |  7,092 ms |     5,354 ms |                     1.21x |
| **100M**  | 23,232 ms |     15,336 ms | 35,051 ms |     9,603 ms |                     1.51x |

#### 7. String / Regex

Pattern compilation and regex matching using `java.util.regex.Pattern` and `Matcher.find()`, testing string slice extraction, capture group allocations, and standard library bridge interactions.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **1M** | 677 ms | 155 ms | 674 ms | 141 ms | 4.37x |
| **5M** | 2,360 ms | 644 ms | 3,111 ms | 480 ms | 3.67x |
| **10M** | 11,402 ms | 2,073 ms | 11,075 ms | 950 ms | 5.50x |
| **50M** | 22,070 ms | 4,684 ms | 28,213 ms | 4,438 ms | 4.71x |
| **100M** | 54,113 ms | 9,414 ms | 51,843 ms | 8,477 ms | 5.75x |

The CPU tables above use foundational `--real-jdk` execution on Intel Xeon
Cascadelake (8 vCPUs, AVX-512) and OpenJDK 25.0.5 (`-Xmx16g`, `CRATONVM_BOOT_IMAGE=off`,
`tools/bench/run-published-ci.py --suite cpu --reps 1`). All runs match the expected
checksum.

### Experimental matrix and flat-map results

`CratonBench matrix-tiled` uses a 64-square tiled integer multiplication loop.
`HashMapSimd` compares a flat integer-key map using scalar probing and an explicit
512-bit JDK Vector API species. The original matrix and `java.util.HashMap`
workloads remain the controls. Hardware SIMD execution requires AVX-512.

Tile calibration on the Intel Xeon Cascadelake AVX-512 host (`calibration-tile-*`, milliseconds):

| Tile | HotSpot 25 | CratonVM compatible |
|---|---:|---:|
| 16 | 3,405 | 1,221 |
| 32 | 2,675 | 611 |
| 64 | 2,514 | 368 |

The fixed tile is 64, which won in both runtimes.

#### Matrix (Tiled)

Tiled $64 \times 64$ square integer matrix multiplication loop with AVX-512 vectorization.

| Iteration | CVM + ZGC | HotSpot + ZGC | CVM + G1 | HotSpot + G1 | Ratio (best for CratonVM) |
|:---|---:|---:|---:|---:|---:|
| **720x720** | 80 ms | 506 ms | 81 ms | 533 ms | **0.15x** |
| **960x960** | 159 ms | 958 ms | 164 ms | 992 ms | **0.17x** |
| **1280x1280** | 380 ms | 2,286 ms | 388 ms | 2,307 ms | **0.17x** |
| **1920x1920** | 1,214 ms | 7,508 ms | 1,240 ms | 7,706 ms | **0.16x** |
| **2560x2560** | 5,959 ms | 32,147 ms | 3,035 ms | 17,847 ms | **0.17x** |
These experimental variants
do not replace or re-anchor the original CPU benchmark tables.

Five-round runtime comparison on `64.177.43.150` (milliseconds; medians;
identical Java sources, G1, 2 GiB heap):

| Kernel | HotSpot 25 | CratonVM real-jdk | CratonVM compatible |
|---|---:|---:|---:|
| Matrix, original | 2671 | 2561 | 2565 |
| Matrix, 64 tile | 1117 | 293 | 293 |
| `java.util.HashMap` control | 157 | 113 | 104 |
| Flat map, scalar | 78 | 122 | 119 |
| Flat map, AVX-512 SIMD | 219 | 21914 | 21631 |

The tiled matrix is faster than the original loop in each runtime. The flat
SIMD map preserves its checksum but is about 182 times slower than the scalar
flat map in Compatible mode. It remains an experimental workload and does not
replace `java.util.HashMap` or establish a general SIMD-map speedup.

### Reflective calls and method handles

The table reports ns/op on a shared Linux x86-64 host (Intel Xeon Cascade Lake, 8 vCPUs)
using a CratonVM release build with 16 codegen units and LTO disabled.
The reference is HotSpot 25.0.5.1. Each cell is the range of the final
three-sample medians from interleaved runs. CratonVM has three runs per mode
and collector. HotSpot has six runs per collector, three in each mode's
comparison group. `ProxySplit` and `MiProbe` checksums match HotSpot. The
separate `FrozenRowsBench facts` run verifies its Java-visible results.

| Probe | Real-JDK G1 | Real-JDK ZGC | Compatible G1 | Compatible ZGC | HotSpot G1 | HotSpot ZGC |
|---|---:|---:|---:|---:|---:|---:|
| ProxySplit `invoke` (lambda receiver) | 7.0–7.1 | 9.5–17.3 | 6.8–6.9 | 9.3–16.9 | 7.6–8.0 | 10.2–12.7 |
| ProxySplit `invcls` (class receiver) | 6.8–11.9 | 9.6–17.1 | 6.7–6.9 | 9.5–15.9 | 7.6–7.8 | 10.3–16.9 |
| ProxySplit `invacc` (access checks overridden) | 2.3–2.4 | 2.4–3.9 | 2.3–3.6 | 2.3–3.6 | 4.5–6.7 | 9.3–14.6 |
| `MiProbe` (class receiver) | 6.9–7.1 | 8.6–9.0 | 6.9–7.1 | 8.7–14.0 | 5.7–6.9 | 12.7–13.9 |
| ProxySplit `mhc` (constant converting method handle) | 1.2–1.3 | 1.2–2.5 | 0.3 | 0.3–0.4 | 0.3 | 0.3–0.5 |
| ProxySplit `mhv` (method handle in a local) | 7.8–8.5 | 8.3–14.6 | 7.0–7.2 | 6.5–7.2 | 14.4–14.6 | 26.9–44.8 |
| ProxySplit `mhvs` (method handle read by a helper) | 1.5 | 1.5–3.0 | 1.1–1.2 | 1.1–1.2 | 13.8–14.6 | 28.4–30.5 |
| ProxySplit `prefl` (reflective proxy handler) | 11.2–20.1 | 11.6–21.1 | 11.7–11.9 | 13.2–23.0 | 4.7–7.0 | 12.1–13.0 |
| FrozenRowsBench `proxy` (archived workload) | 11.2–11.5 | 11.5–12.2 | 11.6–11.8 | 13.7–14.0 | 2.4–2.5 | 3.0–3.1 |

Compile `tools/probes/ProxySplit.java` and `tools/probes/MiProbe.java` with JDK 25.
Use `ProxySplit <row> 40 20000` and `MiProbe 3000000`, and select G1 or ZGC with
`-XX:+UseG1GC` or `-XX:+UseZGC`. The archived `FrozenRowsBench.java` is available
from the parent of `f4a96dc1d3` and uses `FrozenRowsBench proxy 3 0.5`.
Use `-XX:-OmitStackTraceInFastThrow` when comparing `R21ReflectInvoke` exception
messages. See the [JIT behavior](docs/feature-designs/jit-ir-optimizations.md#reflective-calls-and-method-handles).

## Cold start and framework workloads

Cold-start measurements include process launch, VM boot, class loading, `main`,
and exit. The comparison uses seven interleaved fresh-process rounds on a shared
Linux x86-64 host with 16 vCPUs and 60 GiB RAM. Host load is 37–48, so wall times
include substantial scheduling contention; instruction counts are the more stable
comparison. CratonVM uses a release build with LTO off. The reference runtimes
are HotSpot 25 with its default CDS archive and GraalVM 25.0.4 in JVM/native-image
modes. Restored rows use `CRATONVM_BOOT_IMAGE=auto` and an image for each command
line and execution policy.

### Launching Hello

| Configuration         | Wall min | Wall median | Instructions | CPU (task-clock) | Max RSS | vs HotSpot |
|-----------------------|---|---|---|---|---|---|
| graalvm25-native      | 43 ms | 82 ms | 2.0M | 6 ms | 18 MiB | SAME |
| hotspot25             | 166 ms | 250 ms | 71M | 55 ms | 44 MiB | — |
| cvm-real-jdk-restored | 191 ms | 270 ms | 59M | 84 ms | 157 MiB | SAME |
| cvm-compatible-restored | 195 ms | 332 ms | 59M | 83 ms | 152 MiB | SAME |
| graalvm25-jvm         | 349 ms | 595 ms | 528M | 259 ms | 124 MiB | SAME |
| cvm-compatible        | 580 ms | 1,097 ms | 986M | 419 ms | 179 MiB | SAME |
| cvm-real-jdk          | 589 ms | 1,266 ms | 2,475M | 859 ms | 196 MiB | SAME |

### Instructions across JDK startup workloads

The following values are median user-mode instructions in millions.

| Program | graalvm25-native | hotspot25 | cvm-compatible-restored | cvm-real-jdk-restored | graalvm25-jvm | cvm-compatible | cvm-real-jdk |
|---|---|---|---|---|---|---|---|
| Hello | 2.0 | 71 | 59 | 59 | 528 | 986 | 2,475 |
| P5Zip | 2.4 | 408 | 826 | 1,583 | 882 | 1,707 | 3,420 |
| P5Math | 2.1 | 213 | 65 | 64 | 705 | 1,000 | 2,583 |
| P5Exc | 2.1 (DIFF) | 112 | 77 | 75 | 534 | 1,006 | 2,606 |
| P5Regex | 6.5 | 352 | 2,361 | 3,394 | 895 | 3,261 | 5,298 |
| P5Nio | 2.5 | 378 | 2,499 | 3,970 | 829 | 3,243 | 5,272 |
| P5Misc | 6.7 (DIFF) | 1,089 | 11,855 | 13,603 | 1,827 | 12,031 | 14,731 |

| Program | What it exercises |
|---|---|
| `Hello` | prints one line |
| `P5Zip` | zip and CRC |
| `P5Math` | `Math`/`StrictMath`/`BigDecimal` |
| `P5Exc` | exception messages, including helpful NPE text |
| `P5Regex` | regex and streams |
| `P5Nio` | NIO files and buffers |
| `P5Misc` | formatting, dates, URI/UUID/Base64, serialization |

`SAME` means stdout, stderr, and exit status match HotSpot on every measured run.
CratonVM cold and restored runs, and GraalVM JVM runs, match the HotSpot controls.
The native-image `DIFF` rows have Java-visible differences: `P5Exc` adds a
native-image-specific `ClassNotFoundException` message, and `P5Misc` fails
`ArrayList` deserialization without a registered serialization configuration.
Native-image is a separate binary built for each program, rather than JVM launch.

Use the [cold-start harness](docs/benchmarking/cold-start/README.md) to compile
these programs, compare their outputs, and measure cold/captured/restored runs.
[Application performance](performance.md) contains the framework and enterprise
workload tables. Their maintained runner is
`tools/bench/apps/run-apps-benches-interleaved.sh`; external framework checkouts
are supplied by the operator under ignored `apps/` directories.

## GPU benchmarks

GPU offload is opt-in (`--gpu`) and operates on authentic OpenJDK class libraries
under foundational `--real-jdk` execution. Unlike frameworks requiring proprietary
APIs or annotations, CratonVM transparently analyzes eligible static array methods,
lowers them to PTX, manages host-pinned DMA memory, and executes them via native
driver streams. Unsupported methods safely fall back to CPU execution without
semantic divergence.

See [GPU CI](docs/gpu/ci.md), the [GPU reference](docs/gpu/README.md), and
`tools/bench/bench-gpu/run-gpu-comparison.sh` for checksum-checked comparisons.
CPU fallback must be reported separately from device execution.

### Empirical comparison: CratonVM GPU vs. TornadoVM 8.2.0 CUDA

Measured on an **NVIDIA L40S** (45 GiB VRAM, Ada Lovelace, Driver `595.91.07`, CUDA `13.2`, Ubuntu 22.04.5) under **JDK 25.0.5.1** and **[TornadoVM](https://github.com/beehive-lab/TornadoVM) 8.2.0** (`cuda` backend, `-Xmx60g -Dtornado.device.memory=40GB`, `N = 2²⁴`, warm best-of-5, full H2D+kernel+D2H round-trip):

> TornadoVM 8.2.0's `--backend ptx` reports `TornadoBackendNotFound: TornadoVM has no backend 0 (backends: 0)` / `TornadoBailoutRuntimeException` on this setup; TornadoVM 8.2.0's active NVIDIA backend is `cuda`.

| Kernel                                             | TornadoVM 8.2 CUDA | CratonVM GPU | vs TornadoVM 8.2 | Checksums |
|----------------------------------------------------|--------------------|--------------|------------------|-----------|
| Integer div-chain (48 divs/elem)                   | 8 ms               | **3 ms**     | **2.67x faster** | Match (`246467335469`) |
| Integer div-chain (192 divs/elem)                  | 10 ms              | **4 ms**     | **2.50x faster** | Match (`247150389485`) |
| Double div-chain (64 divs/elem)                    | 31 ms              | **20 ms**    | **1.55x faster** | Match (`5.977539541919451E7`) |
| 128 multiply-adds/elem (data-dependent multiplier) | 8 ms               | **3 ms**     | **2.67x faster** | Match (`-2050798668070082`) |
| Dot-product reduction (int·int → long, folded)     | 5 ms*              | **<1 ms** (`0 ms`) | **>5x faster** | Match (`-58730497593000`) |
| Dot-product reduction (long·long → long, x300/elem)| 11 ms              | **<1 ms** (`0 ms`) | **>11x faster** | Match (`17598279228000`) |
| Ray tracer kernel, 1080p (`1920×1080`, 2.07M px)   | 0.696 ms (0.885 mean) | **0.405 ms** (0.415 mean) | **1.72x faster** | CV `5462181685950`; TV8 differs (`5462178198801`) |
| Ray tracer kernel, 8K UHD (`7680×4320`, 33.18M px) | 6.851 ms (7.024 mean) | **5.960 ms** (5.974 mean) | **1.15x faster** | CV `87319822645950`; TV8 differs (`87319819158801`) |

*\*On TornadoVM 8.2.0 CUDA, the single-statement folded `int·int → long` reduction (`TornadoDotBenchFold`) succeeds in `5 ms`, while the 300-statement unrolled `TornadoDotBench` still fails with `TornadoBailoutRuntimeException`.*

#### Compute-heavy kernel (`GpuCompute.heavy`, 128 multiply-adds/elem)

Arithmetic: 128 data-dependent steps ($x = x \cdot m + 12345$, with dynamic runtime
multiplier $m = b[i]$ preventing C2 constant folding). Warm best-of-5 (`GpuComputeWarm` /
`TornadoGpuCompute`) plus 1-shot cold launch (`GpuCompute`), scaled up to $N = 2^{30}$ (`12 GiB` across `a`, `b`, `out`).

| Dataset Size $N$           | TornadoVM 8.2 CUDA (Warm) | CratonVM GPU (Cold Launch) | CratonVM GPU (Warm Launch) | Speedup vs TornadoVM (CratonVM Warm) | Checksum Agreement |
|:---------------------------|:-------------------------:|:--------------------------:|:--------------------------:|:------------------------------------:|:-------------------|
| **$2^{20}$ (1,048,576)**   | 1 ms                      | 30 ms                      | **<1 ms** (`0 ms`)         | **>1.0x**                            | Match (`-128786017498022`) |
| **$2^{22}$ (4,194,304)**   | 2 ms                      | 15 ms                      | **<1 ms** (`0 ms`)         | **>2.0x**                            | Match (`-514700258626850`) |
| **$2^{24}$ (16,777,216)**  | 8 ms                      | 25 ms                      | **3 ms**                   | **2.67x**                            | Match (`-2050798668070082`) |
| **$2^{26}$ (67,108,864)**  | 31 ms                     | 102 ms                     | **12 ms**                  | **2.58x**                            | Match (`-8073050055711620`) |
| **$2^{28}$ (268,435,456)** | 126 ms                    | 473 ms                     | **48 ms**                  | **2.63x**                            | Match (`-30213752286551639`) |
| **$2^{29}$ (536,870,912)** | 252 ms                    | 911 ms                     | **91 ms**                  | **2.77x**                            | Match (`-54884760738488758`) |
| **$2^{30}$ (1,073,741,824)** | 504 ms                  | 4,741 ms                   | **182 ms**                 | **2.77x**                            | Match (`-87597937371144412`) |

*Cold launch includes runtime bytecode analysis, JIT lowering to PTX, initial driver device allocation, and host pin caching.*

#### Memory-bound kernel (`VectorAdd`, $c[i] = a[i] + b[i]$, 10 iterations)

| Dataset Size $N$ | TornadoVM 8.2 CUDA (Mean) | Correctness Verification |
| :--- | :---: | :---: |
| **$2^{20}$ (1,048,576)** | 0.465 ms | `OK` |
| **$2^{22}$ (4,194,304)** | 0.914 ms | `OK` |
| **$2^{24}$ (16,777,216)** | 3.188 ms | `OK` |
| **$2^{26}$ (67,108,864)** | 11.732 ms | `OK` |

#### 40 GB+ GPU GC Churn (`96 rounds × 512 MiB = 48 GiB` cumulative)

Each round allocates fresh `int[67_108_864]` `in` and `out` arrays (`512 MiB` per round, **48 GiB cumulative**), runs `out[i] = in[i] * 3 + 7` on the GPU, folds `out[0] + out[n/2] + out[n-1]` into a checksum, and drops the references:

| Runtime | Result | Peak VRAM / Notes |
|---|---|---|
| **CratonVM GPU** | **Completed all 96 rounds in 87,804 ms** (`CHECKSUM=31680`) | `collections=4`, `dropped=172`, `retained=8`, peak VRAM = **18.0 GiB** (`19,327,353,088 B`), exit VRAM = 5.0 GiB |
| **TornadoVM 8.2 CUDA** (`-Dtornado.device.memory=40GB`) | **OOM** | `uk.ac.manchester.tornado.api.exceptions.TornadoOutOfMemoryException: Unable to allocate 268435472 bytes of memory` |


