# CratonVM

[![CI](https://github.com/craton-co/CVM/actions/workflows/ci.yml/badge.svg)](https://github.com/craton-co/CVM/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-GPL--2.0--only%20WITH%20Classpath--exception--2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](https://www.rust-lang.org/)

A Java Virtual Machine written in Rust, with a custom x86-64 JIT and an
opt-in automatic GPU fast path for a documented subset of Java kernels.

CratonVM is built from the ground up to execute authentic OpenJDK class libraries
directly, treating real JDK bytecode as authoritative. It boots directly against a host JDK
(`JAVA_HOME`, `CRATONVM_JAVA_HOME`, or `java` on `PATH`), and features an engineered
compatible optimization layer (`--compatible`) with native standard library
implementations for ultra-fast startup and standalone execution.

## Highlights

- **Custom x86-64 JIT** — tiered compilation (interpreter → C1 → C2), OSR,
  LICM, bounds-check elimination, AVX2 SIMD, precise stack maps. Experimental
  AArch64 backend.
- **Automatic GPU fast path** — supported pure static array kernels can run on
  NVIDIA GPUs (CUDA), AMD GPUs (HIP/ROCm), or OpenCL devices without API changes. Eligibility is intentionally narrow and
  unsupported shapes fall back to CPU (see below).
- **ZGC by default.** The default collector is a memory-backed ZGC (`-XX:+UseZGC`).
  It features thread-local allocation buffers (TLABs) that the JIT allocates from
  inline, parallel marking by default (`CRATONVM_ZGC_PARMARK`, `=0` disables), and
  parallel sliding compaction (kill switch `CRATONVM_ZGC_RELOCATE=0`).
  - Concurrent SATB marking is enabled by default. `CRATONVM_ZGC_CONCURRENT=0`
    disables the concurrent profile.
  - Concurrent relocation and its colored-reference load barrier are opt-in
    (`CRATONVM_ZGC_CONCURRENT_RELOCATE=1`). Generational ZGC is separately
    opt-in (`CRATONVM_ZGC_GENERATIONAL=1`).
  - `-XX:+UseGenerationalGC` selects the young/old collector with a Cheney
    moving young generation; a cycle that cannot prove complete root coverage
    falls back to a non-moving sweep.
  - Region-based G1 is experimental and opt-in (`-XX:+UseG1GC`).
  - See [docs/GC.md](docs/GC.md) and [ARCHITECTURE.md](ARCHITECTURE.md#memory-gc-crate).
- **Real frameworks run** — Spring, Spring Boot, Quarkus, Tomcat, Netty, Hibernate,
  Hibernate Reactive, H2 Database, Postgres driver boot and pass large test suites.
- **Rust implementation** — Rust removes many ambient memory hazards, but the
  VM, JIT, GC, FFI, I/O, AWT, CUDA, and JFR contain reviewed and still-being-
  audited `unsafe` regions. See [SECURITY.md](SECURITY.md).
- **JNI & embedding** — JNI Invocation API, a stable C-ABI library
  (`libcratonvm`), and a Rust facade (`cratonvm-embed`).
- **Observability & hardening** — Java Flight Recorder, bytecode
  verification, opt-in I/O confinement and network egress policy
  ([docs/SECURITY_HARDENING.md](docs/SECURITY_HARDENING.md)).

## Performance

CPU, vs HotSpot JDK 25 C2 — same flags both sides, checksum-verified against
HotSpot on every run (zero mismatches):

| Benchmark               | JDK 25 C2 | CratonVM  | Ratio     | Growth        |
|------------------------|-----------|-----------|-----------|---------------|
| Arithmetic (2B ops)    | 3,117 ms  | 4,820 ms  | 1.55x     | linear        |
| Fibonacci(44)          | 3,226 ms  | 24 ms     | **0.01x** | linear        |
| Sieve (100K × 20K)     | 6,613 ms  | 4,251 ms  | **0.64x** | linear        |
| Matrix 1280×1280       | 11,162 ms | 10,652 ms | **0.95x** | linear        |
| Matrix Tiled 1280×1280 | 2,286 ms  | 380 ms    | **0.17x** | linear        |
| Binary Trees (depth 20)| 4,838 ms  | 7,918 ms  | 1.64x     | non-monotonic |
| HashMap (50M put/get)  | 7,361 ms  | 8,910 ms  | 1.21x     | linear        |
| String/Regex (10M)     | 2,073 ms  | 11,402 ms | 5.50x     | linear        |

Full per-size timings, collector comparisons, and measurement conditions are in
[BENCHMARK.md](BENCHMARK.md).

> [!NOTE]
> Real-world enterprise applications show an observed **1.5x–7x** performance gap compared to HotSpot, 
reflecting full-stack framework overhead (dynamic proxy dispatch, class hierarchy scanning, reflection, 
and multi-threaded storage engines). Detailed workload comparisons are in [performance.md](performance.md).


GPU offload, vs [TornadoVM](https://github.com/beehive-lab/TornadoVM) 8.2.0
(`cuda` backend, NVIDIA L40S 45 GiB, CUDA 13.2, N = 2²⁴, warm best-of-5, full H2D+kernel+D2H round-trip):

| Kernel                                             | TornadoVM 8.2 CUDA | CratonVM GPU | vs TornadoVM 8.2 | Checksums               |
|----------------------------------------------------|--------------------|--------------|------------------|-------------------------|
| Integer div-chain (48 divs/elem)                   | 8 ms               | **3 ms**     | **2.67x**        | Both match HotSpot      |
| Double div-chain (64 divs/elem)                    | 31 ms              | **20 ms**    | **1.55x**        | Both match HotSpot      |
| 128 multiply-adds/elem (data-dependent multiplier) | 8 ms               | **3 ms**     | **2.67x**        | Both match HotSpot      |
| Dot-product reduction (int·int → long, folded)     | 5 ms*              | **<1 ms** (`0 ms`) | **>5x**    | Both match HotSpot      |
| Dot-product reduction (long·long → long, x300/elem)| 11 ms              | **<1 ms** (`0 ms`) | **>11x**   | Both match HotSpot      |
| Integer div-chain (192 divs/elem)                  | 10 ms              | **4 ms**     | **2.50x**        | Both match HotSpot      |
| Ray tracer kernel, 1080p (`1920×1080`, 2.07M px)   | 0.696 ms           | **0.405 ms** | **1.72x**        | CV exact; TV8 differs   |
| Ray tracer kernel, 8K UHD (`7680×4320`, 33.2M px)  | 6.851 ms           | **5.960 ms** | **1.15x**        | CV exact; TV8 differs   |
| 48 GiB rolling GPU GC churn (96 × 512 MiB)         | OOM (`40GB` cap)   | **87,804 ms**| **No OOM**       | Match (`18.0 GiB` peak) |

*\*TornadoVM 8.2 CUDA compiles the single-statement folded `int·int → long` reduction (`5 ms`), while the 300-statement unrolled `TornadoDotBench` still fails with `TornadoBailoutRuntimeException`.*


Unlike TornadoVM, the supported automatic path needs no `@Parallel`
annotations or TaskGraph API — within a deliberately narrow eligibility
subset, not a general promise that arbitrary Java runs on the GPU. Full
results, extra sizes, and methodology:
[BENCHMARK.md](BENCHMARK.md) and [docs/gpu/README.md](docs/gpu/README.md).

## What to build on

Boots, runs, and passes large real-world test suites:

- **Spring 7.1 / Spring Boot 4.2 / Quarkus 3.4**
- **Tomcat 12.0 / Netty 4.2**
- **Hibernate ORM 7.4 / Hibernate Reactive 5.0**
- **H2 DB 2.4 / PostgreSQL driver 42.7**
- **Apache Spark 4.3**
- **Apache Lucene 10.6.0**
- **Apache Commons Math 4.0**
- **Bouncy Castle Java 1.86**


## Java Version Support

| Version | Key features |
|---------|--------------|
| Java 8  | Full language support, lambdas, streams |
| Java 11 | Nest-based access control |
| Java 17 | Records, sealed classes |
| Java 21 | Pattern matching for switch, virtual threads, sequenced collections |
| Java 25 | Stream gatherers, scoped values, structured concurrency |

## Quick Start

Build (Rust 1.95+):

```bash
cargo build --release -p cratonvm-cli
```

Compile and run a class:

```bash
javac HelloWorld.java
./target/release/cratonvm -cp . HelloWorld
```

Run a JAR:

```bash
./target/release/cratonvm --jar app.jar
```

Bigger heap, G1 collector, program arguments:

```bash
./target/release/cratonvm -Xmx4g -XX:+UseG1GC -cp "classes:lib/util.jar" com.example.Main arg1 arg2
```

## Command-Line Reference

```
cratonvm [OPTIONS] <CLASS_NAME> [ARGS]...
cratonvm [OPTIONS] -jar <FILE.jar> [ARGS]...
cratonvm [OPTIONS] -m <MODULE>[/<CLASS_NAME>] [ARGS]...
```

| Option | Description |
|--------|-------------|
| `-c`, `-cp`, `-classpath`, `--class-path`, `--classpath <PATH>` | Directories and JARs to search. Separator: `:` (Unix) / `;` (Windows). |
| `-jar <FILE>`, `--jar <FILE>` | Execute a JAR (main class from `META-INF/MANIFEST.MF`; classpath from the JAR and its manifest `Class-Path`). |
| `-m`, `--module <MODULE>[/<CLASS>]` | Resolve and execute the main class of a modular application. |
| `-p`, `--module-path <PATH>` | Module search path for modular JARs or exploded modules. |
| `-Xms<SIZE>`, `--Xms <SIZE>` | Initial heap commit size (e.g. `16m`, `512m`). Supported across all collectors; reserves `-Xmx` and commits initial heap. |
| `-Xmx<SIZE>`, `--Xmx <SIZE>` | Maximum heap size (`256m`, `1g`, `8g`). Default: 1/4 of physical RAM, or of the container memory limit, clamped to 256 MB..4 GB. The cap is `CRATONVM_DEFAULT_HEAP_MAX_MB`; `CRATONVM_DEFAULT_HEAP_ERGONOMICS=0` restores a fixed 256 MB. |
| `-Xss<SIZE>`, `--Xss <SIZE>` | Default thread stack size (`2m`, `64m`). Expands carrier stack if larger than 8 MB default. |
| `-XX:+UseZGC` | Use ZGC (memory-backed, STW/concurrent marking, compacting; **default collector**). |
| `-XX:+UseG1GC` | Use the region-based G1 collector (experimental; ZGC is the default). |
| `-XX:+UseGenerationalGC` | Use the generational (young/old, Cheney young gen) collector instead of ZGC. |
| `-D<name>=<value>` | Set a Java system property. |
| `-verbose:class`, `--verbose:class` | Class-loading trace to stderr. |
| `-verbose:gc`, `--verbose:gc` | GC activity to stderr. |
| `--nojit`, `-Xint` | Interpreter only (diagnosis / safety fallback). |
| `--noverify`, `-noverify`, `--Xverify <MODE>` | Bytecode verification policy (`none` / `remote` / `all`). |
| `--java-home <PATH>` | Boot from a specific JDK's `java.base`. |
| `--synthetic-jdk` | Force the built-in Rust standard library (~5,200 stubs) even when a JDK is detected. Implies `--compatible`. Requires `synthetic-jdk` feature. |
| `--real-jdk` | Strict mode: authentic OpenJDK class bytes are authoritative. **This is the launcher default**; the flag states it explicitly. Conflicts with `--compatible` and `--synthetic-jdk`. (Alias: `--real-jdk`). |
| `--fast-boot`, `--compatible` | Fast-boot compatible mode: real JDK class library with fast-boot optimizations (synthetic acceleration bridges, lazy core bootstrap) for sub-second cold starts. |
| `--Xbootclasspath <PATH>` | Override the bootstrap classpath (advanced). Append with `-Xbootclasspath/a:<PATH>`. |
| `--diff-hotspot` | Run differentially against a reference JDK and report the first divergence in stdout / stderr / exit status. |
| `--real-jdk-report <FILE>` | Write Real-JDK policy violation and counter census to JSON (alias: `--real-jdk-report`). |
| `--dump-class-origins <FILE>` | Write class-origin census JSON (provenance of every loaded class). |
| `-V`, `--version`, `-version` | Print product version and execution mode. |
| `-h`, `-help`, `--help` | Print standard JDK launcher help text. |
| `--cratonvm-help` | Print CratonVM-specific options, execution modes, and diagnostic flags. |

Every command above is verified against the current binary. `--gpu` and the
other GPU options require a GPU-enabled build (`--features gpu-driver` for NVIDIA CUDA,
`--features gpu-driver-hip` for AMD HIP/ROCm, or `--features gpu-driver-opencl` for OpenCL) — see
[docs/gpu/README.md](docs/gpu/README.md).

## Foundational JDK Execution and Compatible Acceleration Layer

By foundation, CratonVM is architected to load and execute authentic OpenJDK
class libraries directly (`java.base` and core modules) — real JDK class bytes
are authoritative. In this standard mode (the default), no class is fabricated
without genuine bytecode, and the runtime executes standard OpenJDK bytecode faithfully.

The compatible mode (`--compatible`, alias `--fast-boot`) was engineered specifically as an
optimization layer to trigger fast cold-start loading and specialized throughput
execution paths, providing high-performance synthetic acceleration bridges.
Synthetic stubs exist to accelerate cold start and bypass complex initialization
paths in compatible mode, while foundational execution runs real bytecode.

Every embedding entry point (`VmConfig::default`, `libcratonvm`, `cratonvm-embed`) defaults
to compatible mode deliberately, providing immediate cold-start and throughput acceleration
to host applications without requiring CLI flags.

You can select the operating mode depending on your application needs:

```bash
./target/release/cratonvm -cp . MyApp                       # default: direct OpenJDK execution (Real-JDK mode)
./target/release/cratonvm --compatible -cp . MyApp          # compatibility and startup optimization layer
./target/release/cratonvm --real-jdk-report report.json -cp . MyApp # Real-JDK violation and counter report
./target/release/cratonvm --dump-class-origins origins.json -cp . MyApp # class-origin census
```

The report works in either mode: under `--compatible` it provides a census of what
strict direct execution would handle differently.

Details: [docs/feature-designs/real-jdk-mode.md](docs/feature-designs/real-jdk-mode.md) (operator
guide); the rest of the Real-JDK docset is indexed from
[docs/README.md](docs/README.md#what-is---real-jdk-mode).

## Limitations

- **AWT/Swing** are headless (no on-screen rendering); JavaFX is out of tree.
- **Reflection and JNI** cover the common paths; some edge cases
  (C-varargs JNI forms, full foreign-thread attach) are partial.
- **Cryptography** is best-effort and not constant-time everywhere — see
  [docs/CRYPTO_STATUS.md](docs/CRYPTO_STATUS.md).

## Documentation

- [Complete manual](docs/book/src/SUMMARY.md) — installation, use,
  compatibility, security, performance, operations, embedding, architecture,
  contributing, and reference
- [Documentation index](docs/README.md) — map of maintained standalone and
  manual references
- [ARCHITECTURE.md](ARCHITECTURE.md) — crate layout and subsystem design
- [BENCHMARK.md](BENCHMARK.md) — benchmark methodology and full results
- [Performance tuning](docs/book/src/performance/tuning.md) — measurement-first
  tuning workflow
- [Deployment and operations](docs/book/src/operations/deployment.md) —
  packaging, sizing, security boundaries, rollout, and rollback
- [Incident response](docs/book/src/operations/incident-response.md) —
  crash/hang/OOM/wrong-result diagnostic runbook
- [Runtime lifecycle](docs/book/src/internals/runtime-lifecycle.md) and
  [runtime contracts](docs/book/src/internals/runtime-contracts.md)
- [docs/GC.md](docs/GC.md) — collectors, barriers, heap layout
- [docs/JIT_OPTIMIZATION.md](docs/JIT_OPTIMIZATION.md) — the JIT optimization journey
- [docs/gpu/README.md](docs/gpu/README.md) — GPU offload reference
- [docs/EMBEDDING.md](docs/EMBEDDING.md) — embedding CratonVM in your application
- [docs/SECURITY_HARDENING.md](docs/SECURITY_HARDENING.md) — sandboxing and hardening
- [docs/CONFIG.md](docs/CONFIG.md) — configuration reference
- [docs/feature-designs/real-jdk-mode.md](docs/feature-designs/real-jdk-mode.md) — `--real-jdk`
  operator guide and design contract; the rest of the Real-JDK docset is indexed from
  [docs/README.md](docs/README.md)

## Building & Testing

```bash
cargo build --release          # full workspace
cargo test --workspace         # unit + integration tests
bash regression-suite/run.sh   # fast HotSpot-differential regression suite
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Architectural orientation lives in
[ARCHITECTURE.md](ARCHITECTURE.md); required merge signals are defined by
[release readiness](docs/RELEASE_READINESS.md) and the CI workflows.

## License

- **Core CratonVM:** `GPL-2.0-only WITH Classpath-exception-2.0` — see [LICENSE](LICENSE).
- **CratonVM GPU Offload Engine** (`cuda-bridge`, `jit-cuda`, `jit-hip`, `jit-opencl`, `jit-vulkan`):
  **Business Source License 1.1 (`BUSL-1.1`)** — see [LICENSE-BSL-1.1](LICENSE-BSL-1.1).
  - **Free Community Tier:** unlimited non-production use (local dev, CI/CD, staging, benchmarking, evaluation), unlimited academic/research/personal use, and free production use for organizations under \$2M annual revenue capped at 1 GPU total across the entire organization.
  - **Commercial License Required:** production use by organizations with \$2M+ annual revenue, any organization running more than 1 GPU total across all CratonVM instances/pods/Spark workers, or deployments requiring multi-GPU NVLink scheduling, deterministic low-latency VRAM GC tuning, GPU profiling, signed CVE-patched binaries, or 24/7 SLA.
  - **Change Date:** converts to `GPL-2.0-only WITH Classpath-exception-2.0` 4 years after each release version.
- **`gpu4j`** (standalone Java GPU annotations/API): `Apache-2.0` (free forever).

CratonVM is an independent VM maintained by [Craton Software Company](https://craton.com.ar). See
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and
[TRADEMARKS.md](TRADEMARKS.md).
