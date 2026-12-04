# CratonVM Native Image Mode: Architecture Guideline & Step-by-Step Implementation Plan

- **Document ID:** `docs/feature-designs/native-image-mode.md`
- **Status:** Phase 0 implemented; Phases 1–3 implemented for application code on Linux x86-64, with a growing slice of real `java.base` (the JDK's own `String`, `StringBuilder`, number and floating-point formatting, `Class` objects, `java.util` collections, `java.util.regex`, enums, `Locale` and case conversion, array element types, `java.util.stream`, platform threads in parallel, virtual threads as continuations on several carriers, scoped values and structured concurrency, `BigInteger` and `Duration`, `java.util.concurrent` with its executors and `VarHandle`s, reflection, method handles and dynamic proxies over registered classes, classpath resources, files, sockets and charsets over system calls, annotations and generic signatures, services); Phase 4 exceptions, stack traces, platform and virtual threads, reflection, method handles, resources, dynamic proxies, structured concurrency, the tracing agent and library gaps that fail at run time implemented, Gson, a Netty HTTP server, an embedded Tomcat, H2, the PostgreSQL driver, Spring Framework, Spring Boot and Quarkus running, the rest of its framework exit gate proposed; Phase 7 code generation implemented, the rest of Phases 5–7 proposed
- **Target Runtime Baseline:** CratonVM (Rust 1.95+, Java SE 8–25, OpenJDK 25 Behavioral Parity)
- **Affected Subsystems:** `types`, `reader`, `classloading`, `native-api`, `jit-api`, `jit`, `jit-aarch64`, `jit-cuda`, `jit-hip`, `jit-opencl`, `gc-core`, `gc-zgc`, `gc`, `vm`, `libcratonvm`, `cratonvm-embed`, `vm-cli`, `tools/difftest`
- **New Workspace Crates:** `aot` (`cratonvm-aot`), `substrate` (`cratonvm-substrate`)

---

## 1. Executive Summary & Architectural Vision

CratonVM currently executes Java SE 8–25 bytecode via a tiered execution engine (fast/decoded interpreter → single-pass x86-64/AArch64 baseline JIT → sea-of-nodes optimizing IR compiler) backed by ZGC by default, authentic OpenJDK class libraries (`--jdk-only`), an optional compatible acceleration layer (`--compatible`), and automatic bytecode-to-GPU offload (`jit-cuda`, `jit-hip`, `jit-opencl`).

**Native Image Mode** introduces Ahead-of-Time (AOT) closed-world compilation to CratonVM (`cratonvm build-image`), transforming JVM bytecode—application JARs, dependencies, and reachable OpenJDK modules—into a **self-contained, zero-JDK native executable or shared library (`cdylib`/`staticlib`)**.

### Strategic Goals

1. **Sub-2ms Cold Start & Minimal RSS:** Bypass runtime `.class` parsing, bytecode verification, constant-pool resolution, and JIT warmup by baking pre-verified metadata, pre-compiled machine code, and a pre-initialized heap snapshot directly into OS-mapped binary sections (`.rodata` / copy-on-write `.data`).
2. **Smaller Footprint via Dead-Code Elimination:** Strip the bytecode interpreter (`vm/src/runtime/interpreter.rs`), JIT compilers (`cratonvm-jit`), and unreachable JDK classes/methods from the final binary, linking only a lean Rust runtime (`cratonvm-substrate`).
3. **OpenJDK 25 Behavioral Fidelity:** Treat authentic OpenJDK class libraries (`jimage` / `jmods`) as the authoritative closed-world input by default, preserving exact exception semantics, `StackWalker` frame fidelity, reflection contracts, and JNI interoperability.
4. **Industry-First Zero-Warmup Native GPU Offload:** Pre-analyze and pre-lower eligible Java array kernels into PTX, HIP C++, and OpenCL C artifacts at image-build time, embedding compiled GPU modules into a `.craton.gpu` binary section while preserving zero build-time GPU SDK requirements and dynamic runtime driver fallback.

---

## 2. Core Architectural Guidelines & Non-Negotiable Invariants

Every component built for Native Image Mode must adhere to seven structural invariants derived from CratonVM's existing architecture and documented engineering lessons:

### Guideline 1: Preserve the Workspace Dependency DAG Strictly

In CratonVM's 31-crate workspace, `cratonvm-classloading` and `cratonvm-native-api` are peers that must never depend on each other; `cratonvm-types` sits underneath both.

- **Rule:** Any execution-mode or image-build policy token (`ExecutionModel::DynamicVm | NativeImageBuild | NativeImageSubstrate`, `InitPolicy::BuildTime | RunTime | Rerun`) **must live in `types/src/compat.rs`** alongside `CompatibilityMode` and `ExecutionPolicy`.
- **Rule:** Local eligibility predicates remain next to their own types inside `native-api` and `classloading`. An image is built under a `CompatibilityMode` recorded in `.craton.header`, so the existing `NativeKind::allowed_in(mode)` and `ClassOrigin::allowed_in(mode)` are the image predicates; `ClassOrigin::AotPrecompiled` delegates to the build-time origin it wraps.
- **Rule:** Because Rust's unit of incremental compilation is the crate—not the file—and `vm` (~1.10M LoC), `native-builtins` (~1.06M LoC), and `jit` (~812k LoC) are already massive, AOT points-to analysis, heap snapshotting, and object emission **must live in a separate `cratonvm-aot` crate**, and the slim runtime entry must live in `cratonvm-substrate`.

### Guideline 2: Zero Hidden `CRATONVM_*` Dead-Flag Gates

CratonVM's architecture documentation warns against a recurring failure mode where capabilities land behind off-by-default `CRATONVM_*` environment variables and never execute on tested paths.

- **Rule:** Native Image configuration must be first-class in `VmConfig` (`vm/src/config.rs`) and CLI subcommands (`cratonvm build-image`), never gated behind undocumented `std::env::var` reads.
- **Rule:** Every runtime subsystem in `cratonvm-substrate` must expose machine-readable execution counters (mirroring `gc_metrics::collector_decision_report()` and `ref_load_census`) so CI gates assert that AOT code, image-heap mapping, and precompiled GPU kernels actually executed.

### Guideline 3: Authentic OpenJDK Bytecode Authority (`JdkOnly` First)

CratonVM defaults its launcher to `JdkMode::Real` + `CompatibilityMode::JdkOnly`.

- **Rule:** `cratonvm build-image` must ingest real OpenJDK `lib/modules` (`jimage`) or `jmods` by default. Every `Intrinsic` and `Bridge` native in `native-api` continues to route through the single policy-aware `resolve_dispatch` resolver.
- **Rule:** `--compatible` remains an explicit opt-in optimization flag during `build-image` for users wanting synthetic fast-path replacements where applicable, while `compatibility-stub` classes remain strictly zero in default `JdkOnly` native images.

### Guideline 4: 100% Precise AOT Stack Maps (Zero Heuristic Root Scanning)

In JIT mode, CratonVM has historically relied on fallback conservative/heuristic root checks (`conservative_roots::refresh_moving_young_coverage_for_collection()`) and interpreter frame PC masks (`Frame::live_locals_mask_here`) when proving moving-GC coverage.

- **Rule:** Native Image binaries contain **no interpreter frames** and **no conservative stack-scanning fallbacks**. Every call site, allocation slow path, and safepoint poll emitted by the AOT backend must record a **provably complete OOP map** (live reference registers + stack frame spill offsets) in `.craton.stackmaps`. Compaction in ZGC and Generational GC must run unconditionally without coverage-fallback diversions.

### Guideline 5: Deoptimization-Free Closed-World Codegen

In JIT mode, speculative guards and unlinked sites lower to `jit_uncommon_trap` (`vm/src/jit/helpers.rs`) and reconstruct interpreter frames via `deopt_resume.rs`.

- **Rule:** In pure Native Image Mode, **uncommon traps to an interpreter are forbidden**. Speculative profile assumptions are replaced by closed-world static proofs (points-to type sets). Checks that cannot be statically eliminated (e.g., polymorphic `checkcast`, array-store checks `aastore`, division by zero, explicit `NullPointerException`) must lower to direct, cold-block exception-throwing helpers carrying JEP 358 metadata.

### Guideline 6: Per-Isolate State (`SharedVm` Discipline, Zero Process Globals)

CratonVM explicitly tracks process-global state as an architectural hazard ("Problem 2: process global state") and enforces per-VM scoping so multiple VM instances can coexist in one OS process.

- **Rule:** Every AOT-compiled context method continues to use CratonVM's hidden first-argument `SharedVm` pointer convention (`CompiledMethod::needs_context`, pinned to a dedicated callee-saved register or ABI arg0). Writable image-heap segments (`.craton.heap.rw`) are instantiated per-Isolate via private copy-on-write memory mappings (`mmap` `MAP_PRIVATE` / `VirtualAlloc`), enabling sub-millisecond multi-tenant Isolate creation via `libcratonvm` and `cratonvm-embed`.

### Guideline 7: Physical Object Layout Parity (`CompactLayout` Invariance)

- **Rule:** Objects serialized into the build-time Image Heap **must** be byte-for-byte identical to runtime heap objects defined by `CompactLayout` (`types/src/heap_types.rs`, `types/src/field_layout.rs`): a 16-byte `ObjectHeader` (`class_id: u32`, `shape: u32`, `mark_word: u64`) followed by tagless aligned physical fields (`1/2/4/8` bytes) and `8`-byte (or `4`-byte compressed-oop) reference slots. Zero marshalling or deserialization is permitted on startup.

---

## 3. System Architecture & Crate Topology

### 3.1 Build-Time vs. Run-Time Pipeline

```mermaid
flowchart TD
    subgraph Inputs["Build Inputs"]
        APP["App JARs / Classpath / Modulepath"]
        JDK["Host OpenJDK (jimage / jmods)"]
        CFG["Reachability Metadata (JSON + Tracing Agent)"]
    end
    subgraph Builder["cratonvm build-image (cratonvm-aot)"]
        LOAD["Class & Module Loader (cratonvm-classloading + reader)"]
        PTA["Closed-World Points-To & Type-Flow Engine"]
        CLINIT["Build-Time <clinit> Sandbox (Host CratonVM Instance)"]
        SNAP["Image Heap Partitioner & Relocator (.ro / .rw)"]
        CPU_AOT["CPU AOT Lowering (Sea-of-Nodes IR -> object ELF/Mach-O/COFF)"]
        GPU_AOT["GPU AOT Lowering (jit-cuda / jit-hip / jit-opencl -> .craton.gpu)"]
    end
    subgraph Linker["System Linker Invocation (cc / lld / link.exe)"]
        OBJ["Compiled AOT Object Files (.o / .obj)"]
        IMG["Serialized Image Sections (.craton.meta, .heap, .stackmaps, .gpu)"]
        SUB["libsubstrate.a (cratonvm-substrate: GC + Threads + Natives + GPU Bridge)"]
        BIN["Standalone Native Executable / Shared Library"]
    end
    APP --> LOAD
    JDK --> LOAD
    CFG --> PTA
    LOAD --> PTA
    PTA --> CLINIT
    CLINIT --> SNAP
    PTA --> CPU_AOT
    PTA --> GPU_AOT
    CPU_AOT --> OBJ
    SNAP --> IMG
    GPU_AOT --> IMG
    OBJ --> BIN
    IMG --> BIN
    SUB --> BIN
```

### 3.2 Workspace Crate Additions & Dependency Flow

Two new crates join the workspace without introducing cycles into the existing 31-crate graph:

1. **`aot/` (`cratonvm-aot`):** Offline image builder library.
   - *Depends on:* `cratonvm-vm` (for build-time `<clinit>` sandbox execution), `cratonvm-classloading`, `cratonvm-jit`, `cratonvm-jit-aarch64`, `cratonvm-jit-api`, `cratonvm-reader`, `cratonvm-types`, `cratonvm-native-api`, `object` (pure-Rust ELF/Mach-O/PE emitter), and optionally `cratonvm-jit-cuda`, `cratonvm-jit-hip`, `cratonvm-jit-opencl`.
2. **`substrate/` (`cratonvm-substrate`):** Lean runtime library compiled as a `staticlib` and linked into target native executables.
   - *Depends on:* `cratonvm-types`, `cratonvm-gc-core`, `cratonvm-gc` (`zgc` default, `gen`/`g1` optional), `cratonvm-native-api`, `cratonvm-native-builtins` (essential bridges/intrinsics subset), `cratonvm-native-io`, `cratonvm-native-collections`, `cratonvm-jfr` (optional), and `cuda-bridge` (optional `--gpu`).
   - *Explicitly excludes:* `cratonvm-reader`, `cratonvm-jit`, `cratonvm-jit-aarch64`, `cratonvm-jit-cuda`, and the interpreter loop (unless built with `--features open-world-fallback`).

```text
Updated Top-Level Dependency Graph:
  vm-cli ──┬──> vm (Standard JIT/Interpreter Mode)
           └──> aot (cratonvm build-image Subcommand)
                 ├──> vm (Build-Time <clinit> Execution Sandbox)
                 ├──> jit / jit-aarch64 (Offline AOT Relocatable Codegen)
                 └──> jit-cuda / jit-hip / jit-opencl (Offline Kernel Compilation)
  [Target Native Binary]
     ├── AOT Machine Code (.text) + Image Sections (.craton.*)
     └── cratonvm-substrate (staticlib)
           └──> {gc, native-builtins, native-io, cuda-bridge, types, native-api}
                (Zero reader / verifier / interpreter / JIT compiler dependencies)
```

---

## 4. Deep-Dive Subsystem Specifications

### 4.1 Closed-World Points-To Analysis (PTA) & Reachability Engine (`cratonvm-aot`)

Under the closed-world assumption, all classes, methods, fields, and reflective targets that can ever execute at runtime are discovered during `build-image`.

1. **Root Seed Set:**
   - Application entry point (`public static void main(String[])`) or exported C-ABI `@CEntryPoint` / JNI entry points.
   - Essential VM bootstrap classes (`Object`, `Class`, `String`, `Thread`, `VirtualThread`, `Throwable`, `StackTraceElement`, `OutOfMemoryError`, `NullPointerException`, `System`, `Reference`/`Finalizer` queues).
   - Declarative reachability metadata (`META-INF/native-image/**/reachability-metadata.json` — full schema compatibility with standard GraalVM `reachability-metadata.json` so Spring Boot 4.x, Quarkus 3.x, Netty 4.x, and Hibernate 7.x work out of the box without Craton-proprietary configs).
2. **Context-Insensitive Type-Flow Fixed-Point (Fast Default) + Call-Site Sensitivity (Optional `-O3`):**
   - Operates directly over CratonVM's `QuickenedCode` (`reader/src/quickened.rs`) and `StackMapTable` / `vtype` lattice (`classloading/src/vtype.rs`).
   - Propagates concrete `BitSet<ClassId>` type sets across allocations (`new`, `newarray`, `anewarray`, `ldc`), local variables, static/instance fields, array elements, method parameters, and return values.
   - **Interleaved Reachability:** Virtual dispatch targets (`invokevirtual`, `invokeinterface`) are resolved lazily as new `ClassId`s flow into receiver variables:
     - **0 targets:** Unreachable dead branch (replaced with null-check trap).
     - **1 target (Monomorphic):** Statically devirtualized into a direct `CALL symbol` (eligible for aggressive cross-class IR inlining!).
     - **2–4 targets (Polymorphic):** Lowered to a static `class_id` switch/if-cascade with zero runtime MIC/PIC atomic slot updates.
     - **>4 targets (Megamorphic):** Lowered to a compact closed-world vtable/itable array indexed by dense `ClassId` (`display_table` + `vtable` stored in `.rodata`).
3. **Dynamic Bytecode Pre-Spinning:**
   - **`invokedynamic` & Lambdas:** Calls `LambdaMetafactory` (`vm/src/runtime/invokedynamic.rs`) and `StringConcatFactory` **at build time**, capturing the spun synthetic classes (`ClassOrigin::GeneratedLambda`) as ordinary static classes in the closed world.
   - **Dynamic Proxies & Reflection Accessors:** Pre-generates `java.lang.reflect.Proxy` classes (`ClassOrigin::GeneratedProxy`) and method-handle/reflection invocation stubs declared in reachability metadata.

### 4.2 Build-Time vs. Run-Time Class Initialization (`<clinit>`)

Class initialization is the single hardest compatibility boundary in Java AOT compilation. `cratonvm-aot` enforces a deterministic three-tier policy:

| Policy | Target Classes | Mechanism | Heap Validation Gate |
| :--- | :--- | :--- | :--- |
| **`BuildTime` (Safe Pure)** | `java.lang.*`, `java.util.*` (immutable/collections), `java.math.*`, enum constants, charset tables, annotation metadata, pure user classes (`--initialize-at-build-time=...`) | Executed inside an isolated host `SharedVm` sandbox during `build-image` with I/O and thread spawning confined via CratonVM's native capability security policy. | Heap scanner rejects reachable `Thread` (live OS threads), open `FileDescriptor`s (`native-api` FD table), live sockets, or host environment leaks (`System.getenv`). |
| **`RunTime` (Stateful / OS-Bound)** | `sun.nio.ch.*`, `java.net.*`, `java.security.SecureRandom`, TLS/SSL contexts, JDBC drivers, GPU device contexts, user classes (`--initialize-at-run-time=...`) | `<clinit>` is compiled as a standard AOT function. Static fields start zeroed in `.craton.heap.rw`. | Thread-safe once-flag in `.craton.clinit_state` (1 byte atomic fast-check + mutex slow path per `ClassId`, elided once proven dominating). |
| **`Rerun` (Resettable Caches)** | Classes caching transient random seeds or temp paths | Initialized at build time for constant folding during PTA, then reset and re-executed on startup before `main`. | Explicit field-reset descriptors emitted into `.craton.meta`. |

### 4.3 Image Heap Layout & ZGC Immortal Region Integration

CratonVM already implements a `Boot Image Snapshot` capability (`CRATONVM_BOOT_IMAGE`) and `CompactLayout`. Native Image Mode elevates this into zero-copy ELF/PE/Mach-O sections:

1. **Dense `ClassId` Sealing:**
   - All reachable classes ($0 \dots N-1$) are sorted topologically by inheritance depth so subtree range checks (`instanceof` / `checkcast` on non-interface classes) become a **single integer range comparison**: `sub.class_id - super.class_id <= super.max_subclass_delta`—faster than even `display_table` memory loads!
2. **Physical Partitioning:**
   - **`.craton.heap.ro` (Read-Only Immortal):** Interned `String` + backing `byte[]`, `java.lang.Class` mirrors, boxed primitive caches (`Integer.IntegerCache`), immutable `MethodType`s, constant arrays. `ObjectHeader::mark_word` has its identity hash pre-computed and an `IMMORTAL_PINNED` GC bit set. Mapped `PROT_READ` (`SHM`/page-cache shared across all container instances).
   - **`.craton.heap.rw` (Writable Static & Mutable Build-Time Objects):** Static field tables (`StaticFieldsBlock`) and mutable singletons created during build-time `<clinit>`. Mapped `PROT_READ | PROT_WRITE` (`MAP_PRIVATE` copy-on-write per Isolate).
3. **Relocation-Free Relative Heap Addressing or Relocation Bitmap:**
   - Under default 64-bit ZGC, internal references within `.craton.heap.*` are accompanied by a compact `.craton.heap.relocs` bitmap (1 bit per 8-byte aligned word). At Isolate startup (if ASLR slides the binary base from the preferred link address), a SIMD-accelerated pass adds `(actual_base - preferred_base)` and ORs the initial `Z_REMAPPED` good color bit (`Bit 46`) into `.craton.heap.rw` slots in `< 200 µs` per 10 MiB.
4. **GC Barrier & Collector Coordination (`cratonvm-gc` / `ZgcRealHeap`):**
   - `gc-core` registers `[image_heap_start, image_heap_end)` as the **Image Arena**.
   - **Never Relocated / Never Freed:** `ZgcRealHeap::relocate_stw` (`gc/src/zgc.rs`) and Generational/G1 collectors check `addr.wrapping_sub(image_heap_start) < image_heap_len` in 2 ALU instructions and skip marking/evacuating `.craton.heap.ro` objects entirely.
   - **Write Barrier & Remembered Set:** Any `putfield` / `putstatic` / `aastore` mutating `.craton.heap.rw` marks a dedicated **Image Heap Card Table** (`1 byte` per `512 B` of `.craton.heap.rw`). During GC pauses (Pause Mark Start in ZGC or Young GC in `gc-gen`), the collector scans *only* dirty `.craton.heap.rw` cards as roots pointing into dynamic runtime TLAB/Small/Medium/Large pages.

### 4.4 AOT Compiler Backend, Symbolic Relocations & Lowering (`cratonvm-jit` Extensions)

CratonVM currently maintains two x86-64 codegen paths (`jit/src/x64/` single-pass emitter and `jit/src/ir.rs` → `ir_lower.rs` sea-of-nodes IR) plus `jit-aarch64`, noted in internal docs as *"Problem 5: two x86-64 compilers, no portable backend"*. Native Image Mode resolves this cleanly for AOT without rewriting the entire compiler from scratch:

1. **Unified AOT Compilation Pipeline:**
   - **Tier-AOT Optimizing Path (Default for 99.8% of methods):** Uses the Sea-of-Nodes IR (`IrBuilder` → closed-world devirtualization & constant folding → `ir_optimize::optimize` → `ir_verify` → `ir_schedule` → `ir_lower` for x86-64 / `aarch64_backend` for AArch64).
   - Offline AOT compilation raises the online latency-oriented caps (`IR_MAX_BYTECODE_SIZE`: `8,000` → `64,000`; `IR_MAX_GRAPH_NODES`: `20,000` → `250,000`; `IR_MAX_INVOKES`: `64` → `2,048`) and forces `CRATONVM_C2_ACCEPT=always` semantics via `AotCompileOptions`.
   - **Deterministic Mega-Method Fallback:** Any pathological generated method exceeding 250k IR nodes falls back to `x64/bytecode_walk.rs` / AArch64 baseline emitter in AOT relocatable mode—guaranteeing 100% bytecode coverage with zero interpreter dependency.
2. **Symbolic Codegen Abstraction (`CodeSink` Trait in `jit-api`):**
   - Today, `jit/src/runtime_lowering.rs` and `ir_lower.rs` embed raw 64-bit runtime addresses (`JitRuntimeHelpers` function pointers, `ClassId` pointers, `mic_ptr`/`pic_ptr`) directly into `movabs reg, imm64; call reg` sequences.
   - Introduce `RelocTarget` in `cratonvm-jit-api`:

     ```rust
     pub enum RelocTarget {
         RuntimeHelper(HelperId),           // e.g., cvm_rt_alloc_instance, cvm_rt_throw_npe
         JavaMethod(MethodSymbolId),        // e.g., _ZN4java4lang6String6lengthEJv
         NativeBridge(NativeMethodId),      // Direct C-ABI bridge symbol
         ImageHeapObject(ImageObjectOffset),// RIP-relative address into .craton.heap.{ro,rw}
         ClinitGuard(ClassId),              // Offset into .craton.clinit_state
         VtableBase(ClassId),               // Offset into .craton.vtables
     }
     ```
   - In JIT mode, `JitCodeSink` resolves `RelocTarget` to immediate addresses as today. In AOT mode, `ObjectFileSink` (backed by the `object::write` crate) emits PC-relative instructions (`call rel32` / `lea reg, [rip + disp32]` on x86-64; `bl` / `adrp + add` on AArch64) with standard ELF/Mach-O/COFF relocations (`R_X86_64_PLT32`, `R_X86_64_PC32`, `R_AARCH64_CALL26`, `R_AARCH64_ADR_PREL_PG_HI21`).
   - *Throughput Bonus:* Eliminating `movabs r11, imm64; call r11` in favor of direct `call rel32` improves CPU branch-target-buffer (BTB) prediction and shrinks code size by 6–8 bytes per call site!

### 4.5 Precise Stack Maps, Unwind Tables & `StackWalker` Fidelity

1. **Zero-Cost Exception Handling & Native Unwinding:**
   - Each AOT object file emits OS-standard unwind metadata (`.eh_frame` / `.eh_frame_hdr` DWARF CFI on Linux/macOS; `.pdata` / `.xdata` `RUNTIME_FUNCTION` on Windows x64).
   - Java `athrow` and runtime exception helpers (`cvm_rt_throw`) walk frames using an indexed PC-range lookup table in `.craton.eh_table` (binary search over sorted `(start_pc_offset, end_pc_offset)` → `(handler_pc_offset, catch_class_id)`), restoring callee-saved registers and jumping directly to the matching Java `catch`/`finally` landing pad without `libunwind` C++ RTTI overhead.
2. **`.craton.stackmaps` for Exact GC Root Enumeration:**
   - Every safepoint instruction address (after `call` instructions and loop back-edge safepoint polls) maps via a compact sorted PC-offset table to a bit-packed descriptor:
     - `frame_size_words: u16`
     - `reg_oop_mask: u16` (16 GP registers)
     - `stack_oop_bitmap_offset: u32` (variable-length bitvector for frames > 64 slots)
   - During STW or concurrent stack scanning, `cratonvm-substrate` walks the thread's native stack via frame pointers / CFI deltas, looks up each return PC in `.craton.stackmaps` in $O(\log M)$ time, and visits every live `ObjectRef` slot (rewriting pointers in place during compaction).
3. **Byte-for-Byte `StackWalker` & `Throwable` Parity:**
   - Reuses CratonVM's inline-scope expansion logic (`vm/src/runtime/stackwalker.rs` and `jit/src/deopt.rs` inline scopes).
   - `.craton.frames` maps `(pc_offset)` → chain of `(ClassId, MethodNameStrOffset, SourceFileStrOffset, LineNumber / BCI)` so inlined AOT methods expand into full Java stack traces identical to HotSpot 25.

### 4.6 Native Methods (`NativeKind`), JNI Static Linking & Dynamic Config

1. **Direct Lowering of `NativeKind` (`native-api`):**
   - CratonVM tags every registered native as `Intrinsic` or `Bridge`.
   - In AOT mode, `Intrinsic` methods (`System.arraycopy`, `Math.*`, `Unsafe` atomics, `CRC32`, `Integer.valueOf`) are inlined directly in the Sea-of-Nodes IR.
   - `Bridge` methods (`FileInputStream.readBytes`, `SocketDispatcher`, thread park/unpark) compile to thin AOT marshalling wrappers that transition the `JvmThread` state (`RunningJava` → `InNative`, pinning stack handles via `NativeContext`), invoke the statically linked Rust function in `cratonvm-substrate` directly by symbol name, check pending exceptions, and transition back (`InNative` → `RunningJava` with safepoint poll).
2. **JNI Support (`jnilib` / `libcratonvm`):**
   - Supports both `dlopen` dynamic JNI libraries at runtime and **statically linked JNI libraries** (`JNI_OnLoad_<libname>` per JEP 178) so truly static (`musl` / distroless) single-binary deployments work seamlessly.
   - JNI reflective lookups (`GetMethodID`, `GetFieldID`, `FindClass`) consult a compact perfect-hash symbol table in `.craton.jni` populated from `jni-config.json` / `reachability-metadata.json`. Unregistered lookups throw `NoSuchMethodError` / `ClassNotFoundException` cleanly with an actionable diagnostic message pointing to the CratonVM Tracing Agent.

### 4.7 Ahead-of-Time GPU Kernel Offload Pipeline (`.craton.gpu`)

This subsystem turns CratonVM's marquee capability into a unique competitive advantage in Native Image deployments:

1. **Build-Time Kernel Lowering (`cratonvm build-image --gpu`):**
   - During `cratonvm-aot` compilation, every reachable static method (and `@GpuKernel` / `gpu4j` target) is passed through `jit-cuda::analyzer`.
   - Eligible pure array kernels are lowered **once at build time** into target-neutral Kernel IR (`kir`), and rendered into:
     - **NVIDIA PTX** (via `jit-cuda`)
     - **AMD HIP C++** (via `jit-hip`)
     - **OpenCL C 1.2/2.0** (via `jit-opencl`)
   - Simultaneously, **every GPU-eligible method is ALSO AOT-compiled to native CPU machine code** (with AVX2/AVX-512/NEON vectorization) in `.text`!
2. **Zero-SDK Runtime Execution & Instant Fail-Safe Fallback:**
   - The pre-rendered kernel strings/blobs and argument marshalling descriptors (array element widths, read/write direction, reduction kind, minimum work-size gate) are stored in `.craton.gpu`.
   - At runtime, `cratonvm-substrate` links `cuda-bridge` (which has zero build-time SDK dependencies and uses `libloading` / `cudarc` dynamically).
   - On first kernel call:
     - If `BackendApi::probe_device()` finds a CUDA, ROCm/HIP, or OpenCL driver, it loads the pre-baked `.craton.gpu` artifact directly into the driver (`cuModuleLoadData` / `clCreateProgramWithSource`), skipping all bytecode parsing and Kernel IR lowering, then executes via the 3-stream (`copy_h2d`, `compute`, `copy_d2h`) async pipeline with `Heap::enter_gpu_critical()` GC pinning.
     - If no GPU driver is present (`DeviceError::NoDriver`), or work size is below threshold, or the device sets `failure_flag` (e.g., OOB index), dispatch jumps directly to the **co-compiled CPU AOT machine code**—leaving zero partial state in the heap and incurring zero JIT fallback latency!

### 4.8 Binary Container Format & Typed Substrate Bootstrap

#### Custom Binary Sections Embedded in Host Executable (ELF / Mach-O / PE)

| Section Name | Permissions | Alignment | Contents |
| :--- | :--- | :--- | :--- |
| `.text` | `R-X` | 64 B | AOT-compiled Java methods + `cratonvm-substrate` Rust runtime + static JNI bridges |
| `.craton.header` | `R--` | 64 B | Magic (`CVMNIMG\0`), format version, build SHA-256, GC kind, flags, section directory |
| `.craton.meta` | `R--` | 16 B | Dense `ClassTable`, `CompactLayout` descriptors, `vtables`, `itables`, reflection/JNI metadata, UTF-8 string pool |
| `.craton.heap.ro` | `R--` | 4096 B | Pre-initialized immutable Java objects (`String`s, `Class` mirrors, constant arrays) |
| `.craton.heap.rw` | `RW-` (CoW) | 4096 B | Static field blocks & mutable build-time heap objects (cloned per Isolate) |
| `.craton.heap.relocs`| `R--` | 64 B | Compressed bitmap of reference slots inside `.craton.heap.*` requiring ASLR base delta + ZGC color bit |
| `.craton.clinit` | `RW-` (CoW) | 64 B | 1-byte atomic initialization state array indexed by `ClassId` for `RunTime` `<clinit>` classes |
| `.craton.stackmaps` | `R--` | 16 B | Sorted PC-offset → register/stack OOP bitmap descriptors for exact GC root scanning |
| `.craton.frames` | `R--` | 16 B | Sorted PC-offset → inline-expanded `(ClassId, Method, File, Line/BCI)` for `StackWalker` |
| `.craton.eh_table` | `R--` | 16 B | Sorted PC-offset exception range table → catch `ClassId` & landing-pad PC offset |
| `.craton.res` | `R--` | 16 B | Embedded classpath resources (`Class.getResourceAsStream`) indexed by FNV/SipHash |
| `.craton.gpu` | `R--` | 64 B | Pre-lowered PTX / HIP / OpenCL kernel payloads & launch metadata (omitted when `--gpu` off) |

#### Consuming Typestate Substrate Bootstrap (`substrate/src/bootstrap.rs`)

Mirroring `vm/src/vm/vm_init.rs`'s typestate pattern, startup enforces compile-time ordering in `< 2 ms`:

```rust
SubstrateBootstrap<Unmapped>
  ──(locate_sections & verify_header)──> SubstrateBootstrap<SectionsVerified>
  ──(clone_cow_rw_heap & apply_relocs_and_zgc_color)──> SubstrateBootstrap<ImageHeapReady>
  ──(init_gc_arena_and_image_card_table)──> SubstrateBootstrap<GcReady>
  ──(bind_native_context_and_main_thread)──> SubstrateBootstrap<IsolateReady>
```

Only `SubstrateBootstrap<IsolateReady>` exposes `.enter_main(args)` or returns an `IsolateHandle` to C/Rust embedders.

---

## 5. CLI, Tracing Agent & Embedding Surface

### 5.1 `cratonvm` CLI Subcommands (`vm-cli`)

```bash
# 1. Optional: Run application on standard CratonVM with the Native Image Tracing Agent
#    Hooks resolve_dispatch, Class.forName, MethodHandles, Proxy, JNI, and getResource
cratonvm --agent:native-image-config-output=META-INF/native-image/app \
         --jar target/my-service.jar --smoke-test
# 2. Build a standalone native binary (defaults to authentic Host OpenJDK --jdk-only policy)
cratonvm build-image \
         --jar target/my-service.jar \
         -o ./my-service \
         --gc zgc \
         -O2
# 3. Build a GPU-accelerated native binary (embeds pre-lowered PTX/HIP/OpenCL + CPU AOT fallback)
cratonvm build-image \
         --gpu \
         --gpu-targets ptx,hip,opencl \
         -cp "target/classes:lib/gpu4j-core.jar" \
         com.example.MatrixPipeline \
         -o ./matrix-pipeline
# 4. Build a C-ABI shared library with multi-tenant Isolate support
cratonvm build-image \
         --shared \
         -cp target/classes com.example.PluginEntry \
         -o ./libplugin.so
# 5. Audit Closed-World & JDK-Only Provenance (matches existing --jdk-only-report workflow)
cratonvm build-image \
         --jar app.jar \
         --dump-image-report image-audit.json \
         -o ./app
```

### 5.2 Multi-Isolate C-ABI (`libcratonvm` / `cratonvm-substrate`) & Rust Facade (`cratonvm-embed`)

Generated `--shared` images export standard GraalVM C-ABI Isolate symbols (`graal_create_isolate`, `graal_attach_thread`, `graal_tear_down_isolate`) alongside `craton_create_isolate` so existing C/C++/Rust FFI ecosystems (including Craton's own `pg_bolt` and `duckdb-bolt-extension` patterns) can spawn isolated Java heaps in microseconds and tear them down cleanly by unmapping a single Isolate arena.

---

## 6. Step-by-Step Implementation Plan

Each phase is structured to merge incrementally onto `main` without breaking existing `cargo test`, `cratonvm-difftest`, or JDK-only ratchet gates.

---

### Phase 0: Architectural Foundations, Policy Tokens & Crate Scaffolding

**Implemented.** What exists in the tree:

| Item | Location |
| :--- | :--- |
| `ExecutionModel`, `InitPolicy` (stable `as_str`/`parse` spellings) | `types/src/compat.rs` |
| `ClassOrigin::AotPrecompiled { original }`, `ClassOrigin::provenance()` | `classloading/src/class_origin.rs` |
| `HelperId` (index into `HELPER_FIELDS`), `RelocTarget`, `CodeSink`, `JitRuntimeHelpers::resolve` | `jit-api/src/reloc.rs` |
| `InMemoryJitSink` over `ExecutableBuffer` | `jit/src/code_sink.rs` |
| `.craton.header` format (`ImageHeader`, magic `CVMNIMG\0`, format version 1) | `substrate/src/image.rs` |
| `RecordingSink`, `symbol_of`, x86-64 ELF/COFF/Mach-O object writer | `aot/src/codegen.rs` |

Deviations from the plan below: the `SymbolId` type is `MethodSymbolId`; the
`object` crate is used with only the `write` feature set; JIT emitters still
call `emit_call_absolute` directly and move onto `CodeSink` in Phase 1.


**Objective:** Establish workspace boundaries, policy types, and symbolic relocation traits without altering existing JIT runtime behavior.

1. **Extend `cratonvm-types` (`types/src/compat.rs` & `types/src/flags.rs`):**
   - Add `ExecutionModel::{DynamicVm, NativeImageBuild, NativeImageSubstrate}` and `InitPolicy::{BuildTime, RunTime, Rerun}` in `types/src/compat.rs`.
   - Add `ClassOrigin::AotPrecompiled` metadata preservation in `cratonvm-classloading` (`classloading/src/class.rs`) while retaining original `BootImage` / `AppClasspath` provenance for `--dump-image-report`.
2. **Introduce Symbolic Relocation Seam in `cratonvm-jit-api` (`jit-api/src/reloc.rs`):**
   - Define `RelocTarget`, `SymbolId`, `HelperId` enum (enumerating every function currently in `JitRuntimeHelpers`), and the `CodeSink` trait.
   - Implement `InMemoryJitSink` wrapping the existing JIT buffer emitter so all existing JIT tests pass identically.
3. **Create New Workspace Member Crates (`Cargo.toml`, `deny.toml`):**
   - Scaffold `aot/` (`cratonvm-aot`) and `substrate/` (`cratonvm-substrate`).
   - Add license-compliant dependencies (`object` crate — Apache-2.0/MIT, matching `deny.toml` policy).
4. **Verification & Exit Gate:**
   - `cargo check --workspace --all-targets` and `cargo deny check` pass with zero new cyclic dependencies; `hot_files_have_no_production_panics` lint passes.

---

### Phase 1: Relocatable AOT Codegen Backend & Minimal Substrate (`HelloWorld` Milestone)

**Objective:** Compile static and simple object-oriented Java bytecode to native `.o` files (x86-64 first, then AArch64), link with `cratonvm-substrate`, and print `"Hello, World!"` with zero interpreter or JIT linked in.

**Implemented (HelloWorld milestone, Linux x86-64).**

```bash
cratonvm build-image [-cp <path>] [-o <file>] [--compatible] [--substrate <libcratonvm_substrate.a>] <main-class>
```

| Piece | Location |
| :--- | :--- |
| Closed-world method compiler (bytecode → x86-64 SysV through `CodeSink`) | `aot/src/compile.rs` |
| Classpath (directories, jars), `invokestatic` reachability, read-only heap, C `main` stub, `cc` link | `aot/src/builder.rs` |
| Native table (`NATIVES`, ids and link symbols) | `substrate/src/natives.rs` |
| `cvm_substrate_main` (header check), uncaught `ArithmeticException` | `substrate/src/runtime.rs` |
| CLI subcommand | `vm-cli/src/build_image.rs` |
| End-to-end gate against recorded HotSpot 25 output | `aot/tests/native_image.rs`, `aot/tests/fixtures/` |

Supported subset: static methods with `int`/`long`/reference parameters
(the first six in the SysV argument registers, the rest on the stack); `int`/`long` arithmetic, shifts and conversions with Java
overflow, `MIN / -1` and shift-mask semantics; locals, conditional and
unconditional branches, `lcmp`; `invokestatic` into classpath classes
(superclass resolution per JVMS 5.4.3.3); `int`/`long`/`String` constants;
`System.out`/`System.err` `print`/`println` of `String`, `int`, `long`,
`boolean`, `char`. Integer division by zero calls a cold
`cvm_rt_throw_arithmetic` helper (no uncommon trap) and reports HotSpot's
message and exit status 1.

Phase 2 (below) extends this subset to objects, arrays, statics and
`invokedynamic`.

Measured on the Linux x86-64 build host:

| Metric | Result |
| :--- | :--- |
| `Hello`, `Arith`, `DivZero` stdout / stderr / exit status vs HotSpot 25 | identical |
| Symbols from `cratonvm-reader`, `-jit`, `-vm`, `-classloading` in the image | 0 |
| `Hello` binary size (unstripped / stripped) | 5.3 MB / 950 KB |
| Dynamic dependencies | `libgcc_s`, `libm`, `libc` |
| `Hello` process start to exit, mean of 100 runs | 1.1 ms |

Deviations from the plan below: methods are compiled by a dedicated template
compiler in `cratonvm-aot`, not by the JIT's IR pipeline; the JIT's own helper
calls still bake absolute addresses; a `String` is a length-prefixed UTF-8
blob in `.craton.heap.ro` until the Phase 3 image heap; an uncaught exception
reports the throwing frame only (`.craton.frames`, Phase 4); no GC is linked
because no object can be allocated yet; AArch64 is not implemented.

1. **Implement `ObjectFileSink` (`aot/src/codegen/object_sink.rs`):**
   - Emit `.text`, `.rodata`, `.eh_frame` / `.pdata`, and `.craton.stackmaps` into standard ELF/Mach-O/COFF `.o` files via `object::write::Object`.
   - Partition compiled methods across $K$ parallel object-compilation shards (`rayon` worker pool) so 20,000+ reachable methods compile in parallel across all CPU cores and link via `lld`.
2. **Refactor `jit/src/ir_lower.rs`, `jit/src/runtime_lowering.rs`, and `jit/src/x64/` for AOT Mode:**
   - Route helper calls (`alloc_object`, `alloc_array`, `monitor_enter`, `monitor_exit`, `jit_aastore`) through `RelocTarget::RuntimeHelper(HelperId)` instead of raw `usize` addresses when `AotCompileOptions` is active.
   - Replace `jit_uncommon_trap` lowering in AOT mode with cold-block calls to deterministic exception helpers (`cvm_rt_throw_npe`, `cvm_rt_throw_cce`, `cvm_rt_throw_aioobe`, `cvm_rt_throw_div_zero`).
   - Raise IR node/invoke/allocation caps via `IrLimits::for_aot()`.
3. **Build Initial `cratonvm-substrate` (`substrate/src/`):**
   - Implement `cvm_substrate_main(argc, argv, &IMAGE_HEADER)`.
   - Wire `cratonvm-gc` (`ZgcRealHeap` default), `JvmThread` main-thread bootstrap, basic `NativeContext` implementation for `System.out` / `FileDescriptor` writes (`native-io`), and exact `.craton.stackmaps` root walker.
4. **Add `cratonvm build-image` CLI Plumbing (`vm-cli/src/build_image.rs`):**
   - Invoke `cratonvm-aot`, write `.o` artifacts + minimal `.craton.meta`, and invoke host linker (`cc` / `-fuse-ld=lld`) against `libcratonvm_substrate.a`.
5. **Verification & Exit Gate:**
   - `cratonvm build-image -cp . HelloWorld -o ./hello && ./hello` runs in `< 3 ms`, links zero symbols from `cratonvm-reader` or `cratonvm-jit` (verified by `nm` / `objdump` symbol gate in CI), and passes arithmetic/loop/Fibonacci differential benchmarks against HotSpot 25.

---

### Phase 2: Closed-World Points-To Analysis (PTA) & Devirtualization Engine

**Objective:** Scale from toy classes to real OpenJDK `java.base` class graphs with aggressive dead-code elimination and static devirtualization.

**Implemented for application classes, with a growing slice of `java.base`.**
The closed world is the classpath plus the `java.base` classes it reaches in
the build JDK (see "Real `java.base`" below); JDK code that needs what the
image does not model yet stops the build.

| Piece | Location |
| :--- | :--- |
| Rapid type analysis to a fixed point, lambda discovery, sealing (class ids, layouts, static slots) | `aot/src/world.rs` |
| Single instruction-length decoder for analysis and codegen | `aot/src/insn.rs` |
| Codegen for objects, dispatch, arrays, type tests, switches, statics, `invokedynamic` | `aot/src/compile.rs` |
| Object format (16-byte header, string objects), allocator, runtime helpers | `substrate/src/layout.rs`, `substrate/src/runtime.rs` |

How it works:

- **Reachability.** Methods are reached from `main` through `invokestatic`,
  `invokespecial` and lambda implementation handles; a virtual or interface
  call `owner.name desc` reaches the implementation selected (JVMS 5.4.6,
  including default methods) by every *instantiated* class that is a subtype
  of `owner`. Analysis repeats until no method or class is added.
- **Sealed class ids.** Every class gets a dense id in preorder of the class
  tree, so `instanceof`/`checkcast` against a class is `sub; cmp; jb` over the
  subtree range. Interface tests compare against the ids of instantiated
  implementors.
- **Shared dispatch.** A call site with up to three reachable targets chooses
  between them itself; a method with more has one function that jumps to the
  target for the receiver's class, which its call sites call.
- **Type tests.** A test against an interface with more than four instantiated
  classes looks the class id up in a bit table of that interface.
- **Devirtualization.** A call site with one reachable target is a direct
  call; with several, a binary search on the receiver's class id. Private
  methods, and methods of an object whose class is known, are direct.
- **`invokedynamic` at build time.** `StringConcatFactory` recipes become a
  plan (argument kinds plus recipe with constants inlined) for one runtime
  call. `LambdaMetafactory.metafactory` sites become classes with captured
  values as fields and a generated single abstract method that calls the
  static, virtual, interface, special or constructor implementation handle.
- **Class initialization.** Per class, a state byte in `.craton.clinit`; every
  `new`, static call and static field access outside the class's own
  hierarchy checks it and calls a generated init function (superclass first,
  then `<clinit>`). The main class is initialized before `main`.
- **Failures.** Null receivers, array bounds, casts, negative sizes and
  division by zero branch to cold blocks that print HotSpot's exact message.
  JEP 358 null-pointer text is computed at build time from operand-stack
  provenance: local names from `LocalVariableTable` (else `<localN>`,
  `<parameterN>`, `this`), field paths, `a[i]` / `a[...]`, and `the return
  value of "C.m(int, String)"`.

Supported subset: everything in Phase 1 plus classes, inheritance, abstract
classes, interfaces with default methods, constructors and `super` calls,
instance and static fields, `instanceof`/`checkcast` against classpath
classes, `String` and `Object`, `String`/`StringBuilder` methods and boxing
through the JDK's own code, `float` and `double`, `getClass` and class
constants, arrays of every primitive type and of references,
`tableswitch`/`lookupswitch`, the `dup`/`swap` family, string concatenation
and `print`/`println` of any value (objects through their own `toString`),
lambdas and method references including boxing and unboxing, records
(`toString`, `equals`, `hashCode`), the `java.util` collections, regular
expressions (`Pattern`, `Matcher`, `String.split`/`matches`/`replaceAll`,
Unicode property classes), enums (`values`, `valueOf`, `switch`, constant
bodies, `EnumMap`, `EnumSet`), `Locale` with locale-sensitive case
conversion, `String.intern`, `Object.clone`, multi-dimensional array
creation, `java.util.stream` (run sequentially, parallel streams included),
`Optional`, try-with-resources, and platform threads (Phase 4) with
`synchronized`, `wait`/`notify` and the `java.util.concurrent` locks,
latches, atomics and `ConcurrentHashMap`, reflection, method handles and dynamic
proxies over what reachability metadata registers, and the classpath
resources it selects (Phase 4). `main` receives the real
command-line arguments.

Not yet supported: lambda conversions that widen a primitive, a pattern
`switch` on a qualified enum constant, and `%t` conversions. In the application's own classes
(classpath directories) such a construct stops the build and is named; in the
JDK and in jars it throws when reached ("Library gaps" in Phase 4).

Supported but failing at run time with `UnsupportedOperationException`:
regular expressions using named characters (`\N{...}`) or
`Pattern.CANON_EQ`; case conversion under the Lithuanian rules (combining
classes); stable collections; `Unsafe.objectFieldOffset` with a computed
class or name; any method cut from images (below).

#### Real `java.base`

Classes come from, in order: the image class library (`aot/classlib`, see
Phase 4), the build JDK's runtime image (`lib/modules`, every module),
then the classpath. The build JDK is `--jdk <java-home>`, else `JAVA_HOME`,
else the JDK of the first `java` on `PATH`; with none, JDK calls stay
unresolved. "`java.base`" below stands for the JDK's classes generally.

| Piece | Location |
| :--- | :--- |
| Runtime-image class source, `--jdk`, JDK class set | `aot/src/world.rs`, `vm-cli/src/build_image.rs` |
| `System` substitute: `arraycopy` with HotSpot's checks and messages | `aot/classlib/java/lang/System.java`, `substrate/src/natives.rs` |
| One class id per primitive array type, array `clone()`, array type tests | `substrate/src/layout.rs`, `substrate/src/runtime.rs`, `aot/src/compile.rs` |
| The JDK's `String` layout, image-heap and runtime strings | `substrate/src/layout.rs`, `substrate/src/runtime.rs`, `aot/src/compile.rs` (`Heap`) |
| Class and method substitutes | `aot/classlib/`, `aot/classlib-stubs/`, `aot/src/classlib.rs` |
| Floating-point semantics shared by compiled code and the evaluator | `substrate/src/fp.rs` |
| `Class` objects and the class table | `aot/src/compile.rs` (`Heap::class_objects`), `substrate/src/unwind.rs` |
| Lambda boxing plan, record methods, reach paths | `aot/src/world.rs` (`Lambda::adaptations`, `Indy::Record`, `World::reach_path`), `aot/src/compile.rs` |

- **Initialization.** A static call into a `java.base` class does not trigger
  its initialization; its first static field access or `new` does, including
  accesses from the class's own methods. JDK initializers set only their own
  statics, so only the moment moves, and pure static methods such as most of
  `Math` and `Integer` never pull in their class's initializer.
- **Arrays.** Every array type has its own class id: primitive arrays and
  `Object[]` fixed ones, and every other reference-array type the image
  creates or tests (`String[]`, `int[][]`, through `anewarray`,
  `multianewarray`, class constants and type tests, plus `String[]` for
  `main`) one after the class tree; the image tables give the substrate
  that range, so the collector, `clone` and `arraycopy` know them as
  reference arrays. `Class` objects carry their element class and their
  array class, so `getComponentType`, `Array.newInstance`,
  `Arrays.copyOf` and `toArray(T[])` keep the array's type. Type tests are
  covariant as in Java (a `String[]` is an `Object[]` and a
  `CharSequence[]`; an `int[]` is not an `Object[]`; arrays are `Cloneable`
  and `Serializable`). `aastore` into anything but an `Object[]` runs a store
  check the builder generates from the array classes and throws
  `ArrayStoreException` with the value's class name, after the null and
  bounds checks as the JVM orders them; `System.arraycopy` between
  reference arrays of different types checks each element and reports
  HotSpot's element-type-mismatch message.
- **Floating point.** A `float` is its IEEE bits in an `int` slot, a
  `double` its bits in a `long` slot, so calls, fields, statics, arrays and
  the collector need nothing new. Compiled code does `+ - * /` and negation
  in SSE registers (scalar SSE is exact IEEE, as Java requires) and calls
  substrate helpers for remainders, conversions (saturating, NaN to 0) and
  comparisons; the build-time evaluator uses the same functions. Printing
  and string concatenation of `float` and `double` go through the JDK's own
  `Float.toString`/`Double.toString`, so the digits are HotSpot's.
  `Float.floatToRawIntBits` and its three siblings are the identity.
- **Stack traces.** JDK frames print as `java.base/` frames with the JDK's own
  source file and line, as on HotSpot.
- **Strings.** A string is the JDK's own `java.lang.String` with compact
  strings on: `value` holds Latin-1 bytes when every char fits and UTF-16
  otherwise, `coder` says which, `hash` is cached in place. The class is
  loaded from `java.base` and instantiated in every image with a JDK; it
  takes the substrate's fixed class id, and sealing checks that the JDK's
  field layout is the one the substrate expects. String constants are a
  `byte[]` plus a `String` in the image string heap (writable, since `hash`
  is cached on first use); the substrate's own strings (concatenation,
  command-line arguments, exception messages) are built the same way on the
  collected heap.
- **Substitutes.** Where a JDK class needs the VM's own setup, the image
  class library replaces it (looked up before `java.base`):
  - `java.lang.Object`: `equals`, an identity `hashCode` kept in the mark
    word, `toString`; arrays dispatch their `Object` methods to it.
  - `java.lang.Class`: one object per class id in the image heap, built by
    the builder (the class table the unwinder also reads names from), plus
    the primitive classes; `Object.getClass` and class constants return
    them. They answer `getName`, `toString`, `isInterface`, `isPrimitive`,
    `isArray`, `getComponentType`, `getSuperclass`, `getCanonicalName`,
    `descriptorString`, `isEnum`, `getEnumConstants` and
    `desiredAssertionStatus` (`false`, so `assert` is off as on HotSpot),
    and `getClassLoader` is null: an image has no class loaders. Enum
    constants come from a function the builder generates, from a `Class`
    object to that enum's compiled `values()`, so `Enum.valueOf`, `EnumMap`
    and `EnumSet` need no reflection.
  - `Object.clone` (shallow, `Cloneable` checked) and `String.intern` (a
    table seeded with the image's string constants, so an interned string
    is the literal, which `toUpperCase` relies on when it compares language
    codes by identity; other interned strings are collected once nothing else
    refers to them).
  - `jdk.internal.util.StaticProperty`: language `en` (HotSpot's default
    under the C locale), UTF-8 encodings, Linux x86-64.
  - `ReferencedKeySet` and `ReferencedKeyMap`, the JDK's soft-reference
    intern caches (`BaseLocale` and others): plain `HashMap`s, since images
    treat every reference as strong; the JDK's versions build their views
    with streams, which brought fork/join.
  - `java.io.PrintStream`: encodes each string at once, where the JDK's holds
    a `BufferedWriter` and an `OutputStreamWriter`, which would put the charset
    encoders into every image. `System.out`, `err` and `in` are ordinary
    objects (`setOut`, `setErr`, `setIn`) over system calls.
  - `jdk.internal.misc.CDS`: no class data sharing archive (the image heap
    plays that part), so archived statics are computed by their
    initializers, as on HotSpot without an archive.
  - `System` also answers `nanoTime` (monotonic), `currentTimeMillis`,
    `identityHashCode`, `lineSeparator` and the standard properties; an
    unset property is null, so JDK switches keep their defaults.
  - `Integer$IntegerCache`: the default −128…127 cache, built at build time.
  - `jdk.internal.misc.UnsafeConstants`: Linux x86-64 values.
  - `jdk.internal.misc.Unsafe`: array offsets over the image layout and the
    byte-to-long accessors, as substrate natives.

  Single methods can be substituted too, static or instance (an instance
  method's substitute is a static method taking the receiver first):
  `String.format` called by the JDK (the
  conversions its messages use, so `java.util.Formatter` is only in images of
  programs that format),
  `Preconditions.outOfBounds` (HotSpot's messages without `List.of`),
  `SharedSecrets.getJavaLangAccess` (a class-library `JavaLangAccess`
  implementing what reached code calls), `VM.isSystemDomainLoader` (no class
  loaders), `Array.newInstance`, `String`'s general charset paths
  (`decodeWithDecoder`, `encodeWithEncoder`: UTF-16 and UTF-32 without
  `java.nio` buffers), and
  `HashMap.comparableClassFor` (no generic signatures: only `String` keys
  are ordered by `compareTo` in a treeified bin), `Pattern`'s Unicode
  paths (`normalize` and `NFCCharProperty.match` for `CANON_EQ`, `N` for
  `\N{...}`), which otherwise put `java.text.Normalizer` and the ICU data
  into every image with a regular expression,
  `ConditionalSpecialCasing.isFinalCased` (the final-sigma rule, without
  `BreakIterator` and the locale providers), `sun.text.Normalizer`
  combining classes, `SecureRandom.getSeed` (reached only when
  `java.util.secureRandomSeed` is set) and
  `SecurityProperties.includedInExceptions` (no `java.security` file),
  `VM.getSavedProperty` (no `-D` options, so unset) and `Reference.refersTo0`
  (referents are never cleared). With
  them `Locale` costs about 250 `java.base` classes instead of about 1000.

  Methods can also be cut (`classlib::CUT`): a rule by package and
  method name compiles every matching method to a throw of
  `UnsupportedOperationException` naming the reason, without analyzing its
  body. Images run streams sequentially: `AbstractPipeline.isParallel`
  answers false and every parallel-evaluation method of `java.util.stream`
  (`evaluateParallel`, `opEvaluateParallel`, `opEvaluateParallelLazy`,
  `evaluateToNode`) is cut: a parallel stream runs sequentially, a valid
  execution of it, and fork/join and the platform logger stay
  out. `Nodes.flatten` and both `Tripwire.trip` are substituted for the
  same reason, and `SharedSecrets.getJavaUtilCollectionAccess` gets a
  class-library implementation (`Stream.toList`).

  Substitutes matter because the analysis is rapid type analysis: every
  virtual method of every instantiated class is reachable, so one general
  path (a formatter, a decoder, a class loader) pulls in hundreds of
  classes. With them, the fixtures reach about 100 classes each (`Colls`,
  with the collections, about 160 `java.base` classes). `World::reach_path` answers why a
  function is in the image, from it back to `main` or the virtual call
  that dispatched to it; it found every root these substitutes cut.
- **Exceptions.** `Throwable` keeps suppressed exceptions
  (`addSuppressed`, `getSuppressed`, try-with-resources) and prints them as
  HotSpot does: `Suppressed:` entries indented under their exception,
  before its cause, and a throwable seen twice as a circular reference.
- **Lambdas and records.** A lambda's generated method unboxes reference
  arguments into primitive parameters and boxes a primitive result into a
  reference return (and the reverse), as `LambdaMetafactory` does; one plan
  drives both the analysis and the code. A record's `toString`, `equals`
  and `hashCode` (`ObjectMethods.bootstrap`) are lowered at build time over
  its components, with `java.lang.runtime.ObjectMethods`' definitions:
  `Name[a=1, b=x]`, `31 * h + hash(c)` from 0, and component-wise equality
  (`compare` for floating point, `Objects.equals` for references).

Gate: `Jdk` (`Math`, `Integer`, `Long`, `Arrays.copyOf`/`fill`,
`System.arraycopy` including its overlap and error cases,
`Objects.requireNonNull`, a `Runnable` lambda, and an uncaught exception
thrown inside `java.base`) and `Strs` (Latin-1 and UTF-16 strings, `charAt`,
`substring`, `indexOf`, `equals`, `hashCode`, `compareTo`, `CharSequence`
dispatch, `StringBuilder` append, insert and reverse, `Integer`/`Long`
formatting and parsing, bounds exceptions with HotSpot's messages) and
`Floats` (arithmetic, remainders, infinities, NaN and signed zero, saturating
conversions, comparisons, `Math` methods, `float`/`double` fields, statics
and arrays, calls with more than six arguments, printing and concatenation,
the raw-bits methods, and `getClass`/class constants) and `Colls`
(`ArrayList`, `HashMap` with custom keys, `TreeMap`, `LinkedHashMap` with
`computeIfAbsent`, `HashSet` of records, `ArrayDeque`, `LinkedList`,
`List.of`/`Map.of` and their immutability, `Collections`, sorting with
comparator lambdas, `merge` with `Integer::sum`, boxing, iteration and
collection `toString`) and `Regex` (`split` with literal and regex
separators and limits, `matches`, `replaceAll`/`replaceFirst` with group
references and lazy quantifiers, named and numbered groups with `find`,
`start`/`end`, case-insensitive word boundaries with `appendReplacement`,
character classes and alternation, `lookingAt`, `quote`, and
`PatternSyntaxException` details, Unicode property classes) and `Enums`
(fields and constructors, constant-specific bodies, `values`/`valueOf` and
its error message, `switch`, `EnumMap`, `EnumSet` ranges and complements,
default-locale and `Locale.ROOT` case conversion including `ß` and final
sigma, `Locale` constants, `Character` classification,
`equalsIgnoreCase`/`compareToIgnoreCase`), `ArrayTypes` (array class
names, covariant `instanceof` and casts with their messages,
`ArrayStoreException` from `aastore` and `arraycopy`, `Arrays.copyOf`,
`toArray`, `Array.newInstance`, `clone`, multi-dimensional arrays) and
`Streams` (filter/map/sorted/distinct/limit pipelines, primitive streams
and averages, `iterate`, matching, `Optional`, `groupingBy`,
`partitioningBy`, `toMap`, `joining`, summary statistics, `flatMap`,
`toList`, a parallel stream, `peek` laziness, try-with-resources with a
suppressed exception, and reuse of a consumed stream) are identical to
HotSpot 25. `Strs` reaches about 100 classes; its image is 3.9 MB
stripped (`Hello`: 3.4 MB).

Limits that do not stop the build:

- Stack traces through a substituted JDK method lack the frames the JDK's
  own body would add (for example `Preconditions$1.apply` under a bounds
  exception).
- String constants go through UTF-8, so an unpaired surrogate in one becomes
  U+FFFD.
- `Array.newInstance` makes arrays only of types the image already has an
  array class for; another element type throws
  `UnsupportedOperationException`.
- A record's `toString` uses the binary name after its last `/` and `$` as
  the simple name.
- `System.nanoTime` counts from the first call rather than from boot; only
  differences are meaningful, as the specification says.
- The default locale is `en` whatever `LANG` says, until images read the
  environment at startup.
- The JDK's soft-reference caches are never released.
- `Class.getCanonicalName` reads nesting from the binary name (`$`), and
  `Enum.valueOf` rebuilds its name table on each call (image `Class`
  objects live outside the collected heap, so they cache nothing).
- The final-sigma rule ends a word where a letter or digit is not followed
  by one, which agrees with the JDK's word `BreakIterator` around Greek
  letters but not in every script.

Limits that do not stop the build: fields occupy one 8-byte slot each rather
than `CompactLayout`.

End-to-end gates (`aot/tests/native_image.rs`), each identical to HotSpot 25
in stdout, stderr and exit status: `Shapes` (inheritance, cascaded and
default-method dispatch, arrays, class-initialization order, concatenation,
five lambda forms), `NpeField`, `NpeCall`, `Bounds`, `Cast`, `NegSize`, plus
the Phase 1 fixtures.

Measured on the Linux x86-64 build host:

| Metric | Result |
| :--- | :--- |
| `Shapes` run with arguments `a b`, native image vs `java` | identical output |
| `Shapes` image size (unstripped) | 5.4 MB |
| `Shapes` process start to exit, mean of 100 runs | 1.0 ms |
| Same program on HotSpot 25 (`java -cp … Shapes`), mean of 10 runs | 100 ms |

1. **Implement Rapid Type Analysis (RTA) → Context-Insensitive Type-FlowPTA (`aot/src/analysis/`):**
   - `universe.rs`: Load classes on demand from `jimage` (`$JAVA_HOME/lib/modules`) and user JARs via `cratonvm-classloading`.
   - `typeflow.rs`: Build interprocedural value-flow graph over `QuickenedCode` + `vtype` verification frames. Compute fixed-point `BitSet<ClassId>` per node using sparse bit-vectors (`RoaringBitmap` / chunked `u64` words).
   - `callgraph.rs`: Prune unreachable classes, fields, and methods. Seal dense `ClassId`s ($0 \dots N-1$) in topological DFS preorder so subtree `instanceof` / `checkcast` compiles to `cmp + jbe`!
2. **Closed-World Virtual & Interface Dispatch Lowering:**
   - Replace dynamic MIC/PIC + hashed tail stubs (`jit/src/runtime_lowering.rs`) in AOT mode with:
     - Direct `CALL` + IR inlining for 1-target sites (feeding synthetic 100%-confidence profile data into `jit/src/ir_tier_inlining` / `pgo_inlining`).
     - Switch dispatch for 2–4 target sites.
     - Read-only `.craton.vtables` / `.craton.itables` lookup for $\ge 5$ target sites.
3. **Build-Time `invokedynamic` & Lambda Pre-Spinning (`aot/src/analysis/indy.rs`):**
   - Resolve `CONSTANT_InvokeDynamic` bootstrap methods (`LambdaMetafactory`, `StringConcatFactory`, `ObjectMethods` for Java 17+ `record` `equals`/`hashCode`/`toString` and Java 21+ `SwitchBootstraps` pattern matching) during PTA so lambdas, records, and pattern switches lower to static classes and direct calls.
4. **Verification & Exit Gate:**
   - Compile and pass Java 8–25 language test suites (lambdas, streams, records, sealed classes, pattern matching for `switch`) via `cratonvm-difftest` comparing `HotSpot 25` vs `CratonVM JIT` vs `CratonVM Native Image`.
   - `HelloWorld` against real OpenJDK `java.base` prunes >92% of `java.base` methods and produces a stripped binary `< 12 MiB`.

---

### Phase 3: Build-Time `<clinit>` Sandbox, Image Heap Snapshotting & ZGC Integration

**Objective:** Achieve `< 2 ms` startup by executing safe class initializers at build time and mapping serialized `CompactLayout` objects directly into memory.

**Implemented for application classes** on the Phase 2 object format: a
precise copying collector, build-time class initialization with a writable
image heap, and per-block elimination of initialization checks.

| Piece | Location |
| :--- | :--- |
| Typed frame slots, safepoint maps, inline bump allocation, init-check elimination | `aot/src/compile.rs` |
| Build-time initialization and the image-heap snapshot | `aot/src/clinit.rs` |
| Collector tables (frame maps, class layouts, reference statics, `ImageMeta`) | `aot/src/codegen.rs`, `aot/src/builder.rs` |
| Copying collector, table format, frame-anchoring allocation entries | `substrate/src/gc.rs` |

How it works:

- **Exact frames.** Each `(local index, kind)` pair a method uses gets its
  own frame slot, reference slots first and zeroed in the prologue, so a
  slot's kind never changes and no liveness or verifier merge is needed.
  Every call records a safepoint (return address and the `rbp` offsets of
  the reference locals and reference operand-stack values there) in
  `.craton.gc`. All compiled functions, including the entry and
  class-initialization thunks, keep a standard `rbp` frame.
- **Collector.** A Cheney semispace collector in the substrate. Compiled code
  allocates inline by bumping `cvm_heap_top` and calls the allocation helper
  only when the space is full. The allocation entries record the compiled
  caller's `rsp` and `rbp`, and the collector walks the `rbp` chain, looking
  each return address up in the safepoint table, until it reaches a frame
  that is not compiled code. Roots are those frame slots, the reference static
  fields and every reference field of the writable image heap. Image objects
  never move. After a collection the next semispace leaves at least the
  live data free, up to the maximum heap: `-Xmx`, or HotSpot's default of a
  quarter of the memory the process may use, its container's limit included
  (`substrate/src/process.rs`). Past it the allocation throws `OutOfMemoryError`.
- **Build-time initialization.** Every class with a `<clinit>` is evaluated
  at build time as a transaction (superclass first, then `<clinit>`, plus
  every class it triggers). A class keeps its build-time result only if its
  initialization does no I/O or other native call, throws nothing, stays
  within a step and call-depth budget, and reads or writes only its own
  statics and the objects its own `<clinit>` allocated. It may also read
  `final` statics of initialized classes, strings, array lengths and class
  identity. Under that rule, running it early is indistinguishable from
  running it at its run-time trigger, however late that comes. Any other
  initialization rolls back and stays lazy (`InitPolicy::RunTime`), and so do
  classes named by `--initialize-at-run-time=<class|package>,...`.
- **Image heap.** The snapshot is the static block plus everything reachable
  from it. String literals share the read-only heap with compiled `ldc`, so
  `==` against a literal holds. Computed strings get their own read-only
  object. Other objects go to `.craton.heap.rw` in the run-time object
  format. References inside the image are ordinary absolute relocations,
  which the system linker and loader resolve.
- **Initialization checks.** Build-time-initialized classes have no checks
  at all, and their `<clinit>` and init thunk are not compiled. For run-time
  classes, a check is emitted once per basic block per class (initialization
  never reverts) and repeated after every branch target.

Limits that do not stop the build:

- **No card table.** Every writable image object is scanned on each
  collection.
- **No generations.** A large long-lived set is copied on every collection.
- **One collecting thread.** Threads allocate in parallel from their own
  buffers, but one thread collects while the others stand still.
- **No collector flags** but `-Xmx`.
- **Strings stay read-only.** Build-time objects other than strings are never
  placed in `.craton.heap.ro`, even when deeply immutable.
- **No `Rerun` policy.** Classes are either initialized at build time or
  lazily at run time.

Divergences from the plan below, both while `java.base` is outside the
closed world:

- **No `SharedVm` sandbox or `HeapSanitizer`.** The evaluator interprets the
  supported subset directly against the sealed world. Its purity rule rejects
  file descriptors, sockets, threads and native state before they could reach
  the heap, because every native call stops the transaction.
- **Not on the VM's collectors.** The collector is the substrate's own, on
  the Phase 2 object format, not ZGC or `gc-gen` over `CompactLayout`.
  Moving to them comes with real JDK objects in the image heap. Likewise
  relocation uses ELF relocations, not a `.craton.heap.relocs` bitmap.

End-to-end gates (`aot/tests/native_image.rs`), identical to HotSpot 25:

- **`GcStress`:** references held in locals, across allocating calls on the
  operand stack, in statics, arrays and lambda captures; heap strings;
  cycles, under repeated collections.
- **`BinaryTrees`:** depth 14 by default.
- **`Init`:** which initializers run at build time; a run-time initializer
  printing at its trigger; initializers that read another class's mutable
  static or array seeing `main`'s earlier writes; literal and computed
  string identity; build-time objects pointing at 300,000 run-time objects
  across collections.

Measured on the Linux x86-64 build host (8 cores, load average 38–50 from
other builds, so wall times are inflated and spread; HotSpot measured
alongside, CPU time is user plus system):

| Metric | Native image | HotSpot 25 |
| :--- | :--- | :--- |
| `BinaryTrees` depth 20 output | identical | — |
| `BinaryTrees` depth 20, wall time and peak RSS (4 runs) | 71–140 s, 299 MB | 13–38 s, 1.2 GB; with `-Xmx512m -XX:+UseSerialGC` 18–26 s, 321 MB |
| `GcStress`, wall time and peak RSS | 3.1 s, 254 MB | 1.5 s, 231 MB |
| `Hello`, CPU time per run (mean of 100 native, 10 HotSpot runs) | 1.7 ms | 66 ms |
| `Init`, CPU time per run (includes its 300,000 allocations) | 9.8 ms | 181 ms |
| `Hello` image size (unstripped) | 5.5 MB | — |

These were measured before the optimizations under "Code generation" (Phase 7).

1. **Build-Time `<clinit>` Execution & Heap Sanitizer (`aot/src/clinit/`):**
   - Spin up a sandboxed `SharedVm` (`CompatibilityMode::JdkOnly` by default) with I/O confinement enabled.
   - Execute `BuildTime`-classified `<clinit>` methods and traverse all reachable static roots.
   - Implement `HeapSanitizer`: fail build with exact field-reference path trace if any reachable build-time object holds an open `FileDescriptor`, socket, active `Thread`, or native raw pointer not registered as relocatable.
2. **Image Heap Partitioner & `CompactLayout` Serializer (`aot/src/heap_writer.rs`):**
   - Partition reachable objects into `.craton.heap.ro` (deeply immutable) and `.craton.heap.rw` (mutable/static blocks).
   - Lay out every object using exact `CompactLayout` offsets and 16-byte `ObjectHeader` (`class_id` remapped to sealed AOT `ClassId`, identity hash pre-populated in `mark_word`).
   - Emit `.craton.heap.relocs` bitmap for pointer slots.
3. **ZGC & Generational GC Immortal Image Region (`gc-core/` & `gc-zgc/`):**
   - Register the mapped `[image_heap_start, image_heap_end)` span in `ZgcRealHeap` (`gc/src/zgc.rs`) and `gc-gen`.
   - Implement the `.craton.heap.rw` Image Card Table (512 B/card) and wire card-marking into AOT `putstatic` / `putfield` / `aastore` lowering when targeting non-TLAB addresses.
   - Emit runtime verification counters in `gc_metrics::collector_decision_report()` (`image_heap_ro_bytes`, `image_heap_rw_bytes`, `dirty_image_cards_scanned`, `moving_cycles_total` with `coverage_fallbacks == 0`).
4. **Run-Time `<clinit>` Barrier Elimination:**
   - Emit atomic `.craton.clinit` state checks before `invokestatic` / `getstatic` / `putstatic` / `new` on `RunTime`-initialized classes, and eliminate redundant checks within dominator trees in `jit/src/ir_optimize.rs`.
5. **Verification & Exit Gate:**
   - Cold-start benchmark (`ColdStartProbe`) boots to first line of `main` in `< 2.0 ms` on x86-64 and AArch64.
   - Stress-test `BinaryTrees` (depth 20) and cross-heap reference churn under `-Xmx512m` with `-XX:+UseZGC` and `-XX:+UseGenerationalGC`, asserting zero `coverage_fallbacks` and zero heap corruption.

---

### Phase 4: Native Unwinding, Exact `StackWalker`, Reflection, Resources & Tracing Agent

**Objective:** Unlock full-stack Java frameworks (Netty, Tomcat, Hibernate, Jackson, Spring Boot, Quarkus).

**Exceptions, stack traces, platform and virtual threads, structured
concurrency, reflection, method handles, resources, dynamic proxies and the
tracing agent implemented.** The framework exit gate remains proposed.

| Piece | Location |
| :--- | :--- |
| Exception class library (`Throwable` hierarchy, factories, uncaught handler) | `aot/classlib/java/lang/`, `aot/src/classlib.rs` |
| `athrow`, exception tables, cold-path factories, stack-limit check, frame rows | `aot/src/compile.rs`, `aot/src/codegen.rs` |
| Unwinder, trace capture, class-name and cast-message natives | `substrate/src/unwind.rs` |

How it works:

- **Class library.** `Throwable`, `Exception`, `RuntimeException`, `Error`
  and the exceptions the JVM itself raises (`NullPointerException`,
  `ArithmeticException`, `ArrayIndexOutOfBoundsException`,
  `ClassCastException`, `NegativeArraySizeException`, `ArrayStoreException`,
  `ExceptionInInitializerError`, `NoClassDefFoundError`,
  `StackOverflowError`, plus `IllegalArgumentException`,
  `IllegalStateException`, `UnsupportedOperationException`) are small Java
  substitutes compiled into the builder and looked up before the classpath.
  They carry `getMessage`, `getCause`, `initCause`, `toString`,
  `fillInStackTrace` and `printStackTrace` with HotSpot's output format,
  including `Caused by:` and `... n more`. Application exceptions extend them
  like any class.
- **Throwing.** `athrow` calls the substrate's unwinder, which walks the
  compiled frames (the Phase 3 `rbp` chain). Each call site's frame row now
  carries its function and bytecode index, and each function has a handler
  table lowered from its exception table in order. The first entry whose
  range covers the index and whose catch class range holds the exception's
  class id gets the frame: `rbp` and `rsp` are restored and the handler runs
  with the exception as its only operand. Compiled code keeps nothing else in
  callee-saved registers. Locals stay in their frame slots, so `finally`,
  rethrow, nested `try` and `synchronized` blocks all work.
- **Runtime exceptions.** The cold blocks for null, bounds, cast, division
  and negative-size checks call class-library factories that construct and
  throw the exception, so these are catchable. Messages are HotSpot's,
  including JEP 358 null-pointer text. Every function entry compares `rsp`
  against a limit (the stack size from `RLIMIT_STACK`, less 256 KiB kept for
  throwing) and throws `StackOverflowError` below it.
- **Class initialization failures.** The initialization thunk catches
  everything around `<clinit>`. It wraps a non-`Error` in
  `ExceptionInInitializerError`, marks the class failed, and rethrows. Later
  triggers throw `NoClassDefFoundError: Could not initialize class C`.
- **Stack traces.** A `Throwable` constructor captures the method and the line
  of the visible frames, innermost first; the text is made when it is asked for. It
  drops leading `Throwable` constructor and `fillInStackTrace` frames as
  HotSpot does, never shows thunk and class-library frames, and stops at
  HotSpot's 1024-frame default depth. The entry catches everything that
  leaves `main` and prints `Exception in thread "main"` plus the trace, then
  exits with status 1.

Limits that do not stop the build:

- **Uncaught `NoClassDefFoundError` lacks its cause.** HotSpot 25 also prints
  `Caused by: java.lang.ExceptionInInitializerError: Exception … [in thread
  "main"]`.
- **`Reflection.getCallerClass` names no caller**, and `StackWalker` no method
  types or bytecode indices.

End-to-end gates, identical to HotSpot 25 in stdout, stderr and exit status:

- **`Exc`:**
  - catch across frames, `finally` on both paths, catch order, rethrow
  - each runtime exception caught with its message
  - failed initialization followed by `NoClassDefFoundError`
  - `synchronized`, `initCause`, printed chains with `... n more`
  - a collection inside a `try`
  - an uncaught three-level chain
- **`Deep`:** three recovered stack overflows and a 1024-frame trace.
- **Earlier fixtures:** all still match through the new path. Their null,
  bounds, cast and negative-size failures are now thrown and reported by
  the class library.

Measured on the Linux x86-64 build host (load average 20–25 from other
builds; CPU time is user plus system):

| Metric | Native image | HotSpot 25 |
| :--- | :--- | :--- |
| `Exc`, CPU time per run (mean of 100 native, 10 HotSpot runs) | 6.4 ms | 157 ms |
| `Deep` (four overflows of an 8 MiB stack), CPU time per run (10 runs each) | 62 ms | 163 ms |
| `Hello`, CPU time per run (100 runs) | 1.5 ms | — |
| `Hello` image size, stripped (unstripped, mostly Rust debug info) | 1.9 MB (9.7 MB) | — |

#### Platform threads

| Piece | Location |
| :--- | :--- |
| Threads, safepoints, sleep, interrupt, park, class initialization | `substrate/src/threads.rs` |
| Monitors | `substrate/src/monitors.rs` |
| `Thread` substitute (names, join, daemons, uncaught handlers) | `aot/classlib/java/lang/Thread.java` |
| Safepoint polls, `synchronized` methods and blocks | `aot/src/compile.rs` |
| `Unsafe` compare-and-set, bitwise and park natives | `aot/classlib/jdk/internal/misc/Unsafe.java`, `substrate/src/natives.rs` |

How it works:

- **Parallel execution.** Every platform thread is an OS thread (8 MiB
  stack), and threads run Java code at the same time. Compiled code reaches
  its thread's context through `r15`: the frame anchor, the stack limit and
  the allocation buffer, from which objects are allocated inline.
- **Collection.** When the semispace is used up, the allocating thread sets a
  flag compiled code polls at method entry and loop headers, and waits until
  every other thread has stopped at a poll or is blocked. Both happen inside
  an anchored entry, so every thread's frames are walkable from its anchor;
  each thread's `Thread` object is a root too.
- **Monitors.** An uncontended monitor is only a compare-and-set of the
  object's mark word, above the identity hash. A second thread, a `wait` or
  deep recursion turns it into an entry of a table until no thread uses it. A
  thread that finds a monitor taken retries briefly, then parks, and a
  release wakes one. `synchronized` methods lock on entry and unlock on every
  return and on a catch-all handler, as javac does for blocks. `wait`,
  `notify`, `notifyAll` and `Thread.holdsLock` throw HotSpot's
  `IllegalMonitorStateException` text when the caller does not own the
  monitor.
- **Memory model.** x86-64 orders plain loads and stores as acquire and
  release do; volatile stores compile to an exchange, and `Unsafe`'s atomics
  are processor atomics.
- **Class initialization.** A thread that needs a class another thread is
  initializing waits for it (JVMS 5.5).
- **`Thread`.** A class-library substitute keeps HotSpot's names
  (`Thread-N`, `main`), ids, `join`, `sleep` and interrupt semantics
  (`sleep interrupted`, cleared status), daemon inheritance, the uncaught
  exception handlers and the default `Exception in thread "…"` report. The
  image exits once every non-daemon thread has ended.
- **`java.util.concurrent`.** `ReentrantLock`, `CountDownLatch`, the atomics
  and `ConcurrentHashMap` run from `java.base` bytecode over `Unsafe`'s
  compare-and-set, get-and-add, bitwise and park/unpark natives, plus the
  carrier thread-local accessors of `JavaLangAccess` (every image thread is
  its own carrier). Images keep no field metadata, so
  `Unsafe.objectFieldOffset(C.class, "f")` and
  `objectFieldOffset(C.class.getDeclaredField("f"))`, the forms `java.base`
  uses, compile to the field's offset; `ConcurrentHashMap`, `Random` and
  `ThreadLocalRandom` initialize at run time, as `NCPU` is the host's.

Limits that do not stop the build:

- **One lock for blocking.** Parking, waking and contended monitors share one
  mutex, so programs that mostly block and wake threads scale less than
  programs that compute.
- **One thread group.** `getThreadGroup` always answers `main`, which lists no
  threads; priorities are stored but not applied.
- **Soft references never clear.**

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Threads` (start and join, `synchronized` methods and blocks under four
contending workers, `wait`/`notifyAll` hand-off, atomics, `ReentrantLock`,
`ConcurrentHashMap.merge`, `CountDownLatch`, interrupting a sleeper,
`ThreadLocal.withInitial` per thread, an uncaught-exception handler,
`IllegalMonitorStateException`, `holdsLock`, and a daemon left sleeping at
exit) and `Parallel` (eight platform, then eight virtual threads allocating
through collections, counting under a monitor, atomically and in a
`ConcurrentHashMap`, and hashing shared objects; racing class initializations
that succeed and fail; volatile store ordering; and a spinning virtual thread
only another running one can release).

CPU time of the same allocating work in each of N threads (`Parallel bench`,
Linux x86-64, 8 virtual processors shared with other work); a flat column
means threads do not hold each other back:

| Threads | CPU time per platform thread | per virtual thread |
| ---: | ---: | ---: |
| 1 | 1.64 s | 1.61 s |
| 2 | 1.54 s | 1.53 s |
| 4 | 1.61 s | 1.68 s |
| 8 | 1.81 s | 1.83 s |

#### Tracing agent

| Piece | Location |
| :--- | :--- |
| Recorder, entry-point hooks, `reachability-metadata.json` writer | `vm/src/runtime/native_image_agent.rs` |
| Entry chokepoint hook | `vm/src/runtime/interpreter/jvmti_events.rs` |
| `-agentlib:native-image-agent=...` | `vm-cli/src/main_parts/arch_label.rs` |

```
cratonvm -agentlib:native-image-agent=config-output-dir=app/META-INF/native-image/traced -cp app Main
cratonvm build-image -cp app -o main Main
```

How it works:

- **What it records.** `Class.forName` and `ClassLoader.loadClass` (types),
  the `Class` member listings (`allDeclaredMethods` and the others) and
  single-member lookups with their parameter types,
  `Proxy.newProxyInstance` and `getProxyClass` (interface lists, in first-use
  order, which is how `build-image` numbers proxy classes),
  `MethodHandles.Lookup.find*` (methods by name, fields, var handles) and
  `ClassLoader.getResource`/`getResources` (resource names, as globs).
- **Where.** The interpreter's method-entry chokepoint checks a few JDK
  entry points (one relaxed load when the agent is off) and reads their
  arguments from the new frame. A use counts only when the code asking is
  the application's: the first caller below the entry point and its
  forwarding classes (`Class.getResourceAsStream` reaching
  `ClassLoader.getResource`) is not a JDK class, so start-up and JDK
  internals stay out. The JIT is off while the agent runs, so every call
  is interpreted.
- **Output.** `<dir>/reachability-metadata.json` is rewritten whenever
  something new is recorded, so an exit at any point loses nothing; it is
  the format `build-image` reads from `META-INF/native-image/`.

Limits that do not stop the build:

- **No conditions.** Entries apply unconditionally rather than under the
  asking class's `typeReached`.
- **No merging.** `config-merge-dir` writes like `config-output-dir`: the
  file reflects one run.
- **Method-handle lookups register every overload** of the name.
- **No JNI, serialization or `Unsafe` lookups.**

End-to-end gate (`vm-cli/tests/native_image_agent.rs`): the `Reflect`,
`Handles`, `Proxies` and `Resources` fixtures run on the VM with the agent
and without their hand-written metadata; images built from the traced
metadata alone print what HotSpot 25 prints.

#### Virtual threads, executors and `VarHandle`s

| Piece | Location |
| :--- | :--- |
| Virtual threads, `Thread.Builder`, blocked states | `aot/classlib/java/lang/Thread.java`, `aot/classlib/java/lang/CvmThreadBuilder.java`, `substrate/src/threads.rs` |
| Continuation stacks and the context switch | `substrate/src/stacks.rs` |
| Thread-per-task executor, thread container, `managedBlock` | `aot/classlib/java/util/concurrent/`, `aot/classlib/jdk/internal/vm/SharedThreadContainer.java` |
| `VarHandle` access lowering, caller-sensitive `lookup()`, field registration | `aot/src/classlib.rs` (`polymorphic`), `aot/src/compile.rs`, `aot/src/world.rs` (`var_handle_field`) |
| `VarHandle`, field handles | `aot/classlib/java/lang/invoke/VarHandle.java`, `aot/classlib/java/lang/invoke/CvmVarHandles.java` |

How it works:

- **Virtual threads.** `Thread.ofVirtual`, `ofPlatform`,
  `startVirtualThread` and the `Thread.Builder` API (fixed names or a
  prefix and counter, factories, uncaught-exception handlers, daemon and
  priority settings) create threads with HotSpot's properties: a virtual
  thread is a daemon, unnamed by default, at normal priority, and
  `isVirtual`. `LockSupport` parks a virtual thread through
  `JavaLangAccess` as it parks a platform thread.
- **Continuations.** On Linux x86-64 carrier OS threads, one per processor at
  most, run the virtual threads, switching between their stacks. Each stack is a 1 MiB slot
  of address space that costs only the pages it touches, and goes back to
  the kernel when its thread ends. A virtual thread that blocks (`sleep`,
  `join`, `wait`, a held monitor, `park`) parks and its carrier resumes
  another; none of these pins the carrier. An unpark, notify or
  interrupt wakes the thread it names, a released monitor wakes one thread
  entering it, and deadlines sit in a timer heap, so parked threads cost no
  scanning. Other targets run each virtual thread on an OS thread.
- **Thread states.** The substrate records why a thread gave up the lock,
  so `getState` answers `BLOCKED` (a monitor), `WAITING` and
  `TIMED_WAITING` as HotSpot does.
- **Executors.** `newVirtualThreadPerTaskExecutor` and
  `newThreadPerTaskExecutor` are a small thread-per-task executor (the
  JDK's registers threads in thread containers, which images do not have).
  `ThreadPoolExecutor` runs from `java.base` bytecode; its thread container
  only starts threads. `ForkJoinPool.managedBlock`, which `Condition.await`
  calls, blocks as outside a pool, so fork/join stays out of images.
- **`VarHandle`s.** Access modes (`get`, `set`, `compareAndSet`,
  `getAndAdd`, their memory-order variants, ...) are signature polymorphic
  and compile like `invokeExact`, to `VarHandle.cvmAccess` with boxed
  coordinates and values; every memory order is the strongest one and the
  fences are no-ops. `MethodHandles.lookup()` compiles to a lookup that
  knows its caller class, and a field a `findVarHandle` lookup names with
  constants (`MhUtil.findVarHandle`, `Lookup.findVarHandle`) is registered
  for reflection with its offset, as GraalVM folds such lookups. Instance
  fields are accessed through `Unsafe` at their offset, static fields
  through the reflective dispatcher. `FutureTask`, `AtomicReference` and the
  other `VarHandle` users of `java.util.concurrent` run unchanged.

This deviates from the plan below (item 4), which ports the VM's freezing
and thawing of stack chunks: a continuation here keeps its own stack and is
switched, not copied, so parking costs the same at any depth.

Limits that do not stop the build:

- **No time slicing between virtual threads.** As on HotSpot, a virtual thread
  that never blocks or yields keeps its carrier.
- **No guard pages.** Compiled code checks its stack limit at every method
  entry and leaves 256 KiB for the runtime; a virtual thread has the
  remaining 768 KiB for Java frames.
- **No carrier names.** A virtual thread's `toString` names no carrier.
- **Field, array and byte-array view handles.** No byte-buffer views, and no
  atomic updates of elements smaller than `int` or through views; updates of
  static fields are atomic with each other, not with plain stores.
- **`stackSize`** is accepted but not applied.

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Virtual` (builders and factories with names and counters, virtual-thread
properties, the `setDaemon(false)` message, 1000 concurrent virtual threads
with sleep, monitors and `ReentrantLock`, `LockSupport` parking observed
through `getState`, an interrupted sleep, an uncaught-exception handler,
the virtual-thread-per-task executor with 100 futures, and a fixed
platform pool's `invokeAll`) and `Continuations` (100,000 virtual threads
sleeping at once, 100,000 parked on a latch, a stack overflow caught in one,
two alternating through `Thread.yield`, 10,000 executor tasks and 10,000
threads contending for a monitor).

| `Continuations`, one run, same Linux x86-64 host | Image | HotSpot 25 |
| :--- | ---: | ---: |
| Wall time | 10.0 s | 3.2 s |
| CPU time | 9.2 s | 5.0 s |
| Peak resident memory | 453 MB | 338 MB |

Both ran while other work kept the host busy.
`Atomics` covers `VarHandle` updates of the small primitive field types.

#### Scoped values and structured concurrency

| Piece | Location |
| :--- | :--- |
| Bindings, scope stack, start in a container, exit | `aot/classlib/java/lang/Thread.java`, `aot/classlib/java/lang/CvmJavaLangAccess.java` |
| Thread containers | `aot/classlib/jdk/internal/vm/ThreadContainers.java` |
| Scope timeouts | `aot/classlib/java/util/concurrent/CvmStructured.java` |

How it works:

- **JDK bytecode.** `ScopedValue`, `ThreadFlock`, `StructuredTaskScope` and its
  joiners run from `java.base`. The image's `Thread` supplies what they keep in
  it: the scoped-value bindings a forked thread inherits, the cache, and the
  stack of open scopes, which a thread closes when it ends. So misuse
  (changed bindings, scopes closed out of order or left open) throws
  HotSpot's `StructureViolationException`.
- **Timeouts.** `withTimeout` sleeps in a virtual thread; the JDK schedules on
  the common fork/join pool, which images leave out.
- **Class initialization.** `Unsafe.ensureClassInitialized` of a constant class
  compiles to that class's initialization.
- **`BigInteger`.** `java.time.Duration` brings it in. Its Toom-Cook steps are
  fork/join tasks, so images multiply huge numbers with the JDK's Karatsuba
  algorithm, which gives the same result more slowly.

Limits that do not stop the build:

- **No thread-container registry.** It serves thread dumps, which images do
  not have.
- **`StructuredTaskScope` is a preview API** in JDK 25: compile with
  `--enable-preview`. The image needs no flag to run it.

End-to-end gates, identical to HotSpot 25 in stdout, stderr and exit status:
`Scoped` (binding, rebinding, unbound access, exceptions and a stack overflow
through a binding, 100 values at once, no inheritance by plain threads),
`Structured` (every joiner, failure, cancellation, timeout, nested scopes,
inherited bindings, each misuse, and 2,000 tasks in a recursive tree) and
`BigMath` (`BigInteger` at every multiplication size, `Duration`).

#### Reflection

| Piece | Location |
| :--- | :--- |
| Reachability metadata reader | `aot/src/metadata.rs` |
| Registrations, reflected types and members (`Reflection`) | `aot/src/world.rs` |
| Reflective dispatcher and directory | `aot/src/compile.rs` (`reflect`, `reflect_directory`) |
| `Class` lookups, `Field`, `Method`, `Constructor` | `aot/classlib/java/lang/Class.java`, `aot/classlib/java/lang/reflect/`, `aot/classlib/jdk/internal/reflect/CvmReflect.java` |

How it works:

- **Registration.** The builder reads every
  `META-INF/native-image/**/reachability-metadata.json` (its `reflection`
  array) and `reflect-config.json` on the classpath, from directories and
  jars. An entry names a type, the `allDeclared*`/`allPublic*` member
  groups and single `fields` and `methods` (`<init>` for constructors, with
  or without `parameterTypes`). It applies once its `condition.typeReached`
  class is in the closed world, and then reaches what reflection may run:
  static methods and constructors directly, instance methods as virtual
  calls, and the initializers of classes whose statics are registered. An
  unregistered type is simply not visible.
- **Dispatcher.** One compiled function serves every reflective operation
  by index: per reflected type its `Class` object (optionally initializing
  the class) and an exact instance test, and per member a get, set, call or
  allocation that unboxes its arguments, runs the bytecode's own access or
  call (`invokevirtual` unless static or private) and boxes the result.
  Its index 0 is a directory string listing the types (modifiers,
  interfaces) and members (flags, descriptors, checked exceptions), parsed
  once at run time.
- **Library.** `Class.forName` finds any reflected type and initializes it.
  `getDeclaredFields`, `getDeclaredMethods`, `getDeclaredConstructors`,
  their public and single-member forms, `getModifiers` (nested classes from
  `InnerClasses`), `getInterfaces`, `isInstance`, `isAssignableFrom` and
  `cast` answer from the directory. `Field`, `Method` and `Constructor` make
  HotSpot's checks before the dispatcher runs: receiver type and null,
  argument count, widening primitive conversions, final fields, and
  `InvocationTargetException` around whatever the call throws, with
  HotSpot's messages and `toString` forms.

Limits that do not stop the build:

- **No caller access checks.** Private members answer without
  `setAccessible`.
- **Registered members only.** The application's own classes list all their
  members, and their fields can be read and written, without metadata; calling a
  method or constructor needs it, and throws `UnsupportedOperationException`
  naming the metadata file otherwise. A library's or the JDK's class has the
  members its metadata registers, as on GraalVM.
- **No parameter annotations, parameter names or `getAnnotationsByType`.**

#### Method handles

| Piece | Location |
| :--- | :--- |
| `invokeExact`/`invoke` call-site lowering | `aot/src/compile.rs` (`polymorphic`), `aot/src/world.rs` (`reach_polymorphic`) |
| `MethodType`, `MethodHandle`, `MethodHandles`, handle kinds | `aot/classlib/java/lang/invoke/` |

How it works:

- **Call sites.** `invokeExact` and `invoke` are signature polymorphic: each
  call site has its own descriptor. The compiler boxes the arguments into an
  `Object[]` and calls `MethodHandle.cvmInvoke(args, descriptor, exact)`,
  then unboxes the result to the site's return type. The site's types get
  `Class` objects so the run-time checks can name them.
- **Types.** `cvmInvoke` compares the site's descriptor with the handle's
  type: `invokeExact` throws `WrongMethodTypeException` (`handle's method
  type … but found …`) on a mismatch, `invoke` adapts with `asType`, which
  applies the JDK's conversions (widening, boxing, unboxing, reference
  casts with `ClassCastException`) and refuses the rest (`cannot convert
  … to …`).
- **Lookups.** `findVirtual`, `findStatic`, `findConstructor`, the field
  getters and setters and `unreflect*` find members registered in
  reachability metadata, as reflection does, and return direct handles that
  run through the reflective dispatcher; exceptions pass through unwrapped.
  Missing members throw the JDK's `no such method: C.m(…)…/invokeVirtual`
  texts.
- **Combinators.** `bindTo`, `insertArguments`, `dropArguments`,
  `filterReturnValue`, `filterArguments`, `guardWithTest`, `constant`,
  `identity` and `invokeWithArguments` build adapting handles with the
  JDK's types and `toString`.

Limits that do not stop the build:

- **Every lookup has full access**, as a nestmate's would; there are no
  access checks.
- **No `findSpecial`, varargs collectors, spreaders or `MethodType`
  interning.**
- **Boxed calls.** Every handle call boxes its arguments; a non-exact call
  builds its adapter anew.

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Handles` (`MethodType` factories, transformations and descriptors;
constructor, virtual, static, private, field and unreflected handles;
`invokeExact`, `invoke` with widening, `invokeWithArguments`, the
combinators above, `asType` to a generic type; and the
`WrongMethodTypeException`, `ClassCastException`, `NoSuchMethodException`,
`IllegalAccessException` and `NoSuchFieldException` messages).

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Reflect` (`forName` with lazy initialization, declared fields, methods and
constructors with their `toString`, invocation with boxing and widening,
static, private and interface methods, field reads and writes including
`final` and static fields, `isInstance`/`isAssignableFrom`, and the
`NoSuchMethodException`, `NoSuchFieldException`, `ClassNotFoundException`,
`InvocationTargetException` and `IllegalArgumentException` messages).

#### Resources

| Piece | Location |
| :--- | :--- |
| Resource rules (globs, legacy patterns), classpath scan | `aot/src/metadata.rs` |
| Embedded resources and their dispatcher entries | `aot/src/world.rs` (`Reflection::resources`), `aot/src/compile.rs` |
| `ClassLoader`, application and platform loaders, `Class` lookups | `aot/classlib/java/lang/ClassLoader.java`, `aot/classlib/java/lang/CvmLoader.java`, `aot/classlib/java/lang/Class.java` |

How it works:

- **Selection.** A `resources` entry of `reachability-metadata.json` names a
  `glob` (`**` spans directories, `*` stays within a name); the older
  `resource-config.json` lists `includes` regular expressions. Each applies
  once its `typeReached` class is in the closed world. Every matching
  non-class file of the classpath (directories and jars, the first entry
  winning for a name) is embedded as a `byte[]` in the image heap and listed
  in the reflection directory.
- **Lookups.** `Class.getResourceAsStream` resolves a name against the
  class's package unless it starts with `/`, as HotSpot does. The
  application loader answers `getResourceAsStream` with a
  `ByteArrayInputStream` over the embedded bytes, or null.
  `ClassLoader.getSystemResourceAsStream` and the thread context loader
  reach the same loader.
- **Loaders.** Classpath classes report the application loader (`app`,
  parent `platform`) and JDK classes the boot loader (null), through a flag
  the builder sets in `Class.kind`. `loadClass` finds the types reflection
  knows. `ClassLoader` is a class-library substitute; user subclasses
  delegate to their parent and may override `findClass`.
- **Charsets.** The JDK's own charsets, with their decoders and encoders; only
  the lookup by name is substituted, since the JDK's brings its whole registry.

Limits that do not stop the build:

- **`resource:` URLs.** `getResource` answers one, as GraalVM does, and
  `getResources` at most one per name.
- **JDK resources** are in the image when the JDK's code names them with a
  constant.
- **No `defineClass`.** Loaders cannot create classes in a closed world.
- **Charsets.** `Charset.forName` finds only the nine standard charsets.

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Resources` (absolute and package-relative names, UTF-8 text, binary data
read with `read`, `skip`, `available` and `transferTo`, the application,
system, context and boot loaders, missing and leading-slash names,
`loadClass`, and `ClassNotFoundException`).

#### Dynamic proxies

| Piece | Location |
| :--- | :--- |
| Proxy registrations (`{"proxy": [...]}`, `proxy-config.json`) | `aot/src/metadata.rs` |
| Proxy class generation (class files) | `aot/src/proxy.rs`, `aot/src/world.rs` (`define_proxy`) |
| `Proxy`, proxy lookup and `Method` objects | `aot/classlib/java/lang/reflect/Proxy.java`, `aot/classlib/jdk/internal/reflect/CvmReflect.java` |

How it works:

- **Registration.** A `reflection` entry whose `type` is
  `{"proxy": [interfaces]}`, or a `proxy-config.json` entry, names an
  interface list; it applies once its `typeReached` class is in the closed
  world.
- **Generation.** For each list the builder writes a class file,
  `jdk/proxy1/$ProxyN` (numbered in registration order, as HotSpot numbers
  proxy classes in creation order), extending `java.lang.reflect.Proxy` and
  implementing the interfaces. Its bytecode is what the JDK's
  `ProxyGenerator` emits: each method boxes its arguments, calls
  `InvocationHandler.invoke` with the `Method` held in a static field, and
  checks and unboxes the result, so a null or mistyped result fails with
  HotSpot's `NullPointerException` and `ClassCastException` texts.
  `RuntimeException`, `Error` and the declared exceptions pass through;
  others are wrapped in `UndeclaredThrowableException`. The closed world
  loads the class like any classpath class.
- **Methods.** `Object`'s `hashCode`, `equals` and `toString` and every
  instance method of the interfaces and their superinterfaces (default
  methods included) are registered as reflective members; the static
  fields hold their `Method` objects.
- **Library.** `Proxy.newProxyInstance` finds the class generated for its
  interfaces and constructs it with the handler; `isProxyClass` and
  `getInvocationHandler` answer as HotSpot does.

Limits that do not stop the build:

- **Registered lists only, in order.** An unregistered interface list
  throws `UnsupportedOperationException`; proxy class names follow the
  registration order, so they match HotSpot's only when the program
  creates the proxies in that order.
- **No `InvocationHandler.invokeDefault`**, and the loader argument is
  ignored.

End-to-end gate, identical to HotSpot 25 in stdout, stderr and exit status:
`Proxies` (two interfaces, boxing and unboxing, a default method and
`Object` methods routed to the handler, proxy class names, modifiers,
interfaces and superclass, `isProxyClass`, `getInvocationHandler`, a
declared exception, and the null-result, wrong-result,
`UndeclaredThrowableException`, runtime-exception and
`not a proxy instance` cases).

#### Library gaps, system services and frameworks

**Implemented.** A library brings code a program never runs, so what the
builder cannot compile there must not stop the build.

| Piece | Location |
| :--- | :--- |
| Run-time gaps | `aot/src/compile.rs` (`gap`, `missing_native`) |
| Native methods by name, files embedded from the JDK | `aot/src/classlib.rs` (`NATIVES`, `JDK_FILES`) |
| System calls; files, environment, sockets, `java.nio.file` | `aot/classlib`: `CvmSys`; `CvmIO`, `CvmEnv`, `CvmNet` and `CvmInet`, `CvmFs` |
| Annotations, generic signatures, nesting, services | `aot/src/describe.rs`, `aot/src/world.rs` (`describe`, `register_services`) |
| Pattern `switch` | `aot/src/proxy.rs` (`switch_bytes`) |

How it works:

- **Library gaps.** In the JDK and in jars, an instruction that cannot be
  compiled and a native method nothing implements become a throw of
  `UnsupportedOperationException` naming it; a class that is on no path throws
  `NoClassDefFoundError`. The application's own classes (classpath directories)
  still fail the build.
- **Natives in Java.** The natives of the JDK's file, socket, channel, process
  environment and shutdown classes are Java methods over raw Linux system calls;
  the JDK's own classes above them (`FileInputStream`, `Files`, `ServerSocket`,
  `Socket`, NIO channels and selectors) run unchanged. A call that can wait lets
  other threads collect garbage. A virtual thread waiting for a socket parks;
  one poller thread wakes it.
- **Services.** `ServiceLoader` finds what `META-INF/services` on the classpath
  names, registered when the service's class is in the image.
- **JDK files.** `java.security`, `tzdb.dat`, `net.properties` and
  `logging.properties` are embedded when a class that reads them is in the
  image; they open under the property `java.home`.
- **Annotations and generics.** Once a program reads annotations, the builder
  writes those of every type and member reflection knows and generates their
  proxy classes; generic signatures likewise, parsed by the JDK's own
  `sun.reflect.generics`, so type tokens work.
- **References.** The collector clears weak and phantom references to objects
  nothing else reaches and hands them to the JDK's own "Reference Handler"
  thread, which an image starts before `main` when the program makes a reference
  queue or a direct buffer. Queues, `WeakHashMap`, `Cleaner` and the release of
  direct buffers and unclosed files follow from the JDK's code.
- **Zip.** `Deflater`, `Inflater` and everything over them run stock zlib, so
  the compressed bytes are HotSpot's.
- **Native-image detection.** Frameworks that look for GraalVM's `ImageInfo` class
  or the property `org.graalvm.nativeimage.imagecode` find them, and take their
  native-image paths.
- **Security algorithms.** The JDK's providers name their algorithms' classes in
  constants; those of each kind a program asks for (`MessageDigest`,
  `Cipher`, `Signature`, `KeyStore` and so on) are registered.
- **TLS.** The JDK's own TLS 1.2 and 1.3, for sockets, HTTPS servers and clients. An
  image that uses the default trust store carries the build JDK's `cacerts`; the
  system property `javax.net.ssl.trustStore` names another at run time.
- **URLs.** Any URL of a JDK protocol can be named; `http`, `https` and `jar` ones
  can be opened when the program uses that protocol's connection class.
- **Locale data.** The JDK's English data (`DateFormat`, `NumberFormat`,
  `java.time` text, display names, currencies) is in images that use it.
- **Resource bundles.** A `bundle` entry of the metadata embeds its properties
  files; a bundle class is registered for reflection.
- **What code names by constants.** Atomic field updaters, `VarHandle` lookups,
  `Unsafe` offsets, and `Class.forName`, `getMethod`, `getConstructor` and
  `getDeclaredField` with constant arguments need no metadata
  (`aot/src/lookups.rs`), nor do JBoss Logging's generated classes and what
  Quarkus's recorded start-up steps name.
- **Listed members.** A type in `reachability-metadata.json` lists all its members;
  calling one needs an entry. Overrides of a listed method are listed too.
- **Every class** answers its interfaces and modifiers, and array classes the image
  has no arrays of are made when asked for.
- **Multi-release jars** contribute their classes for Java 25. Resources of one name
  in several jars are all there for `getResources`.
- **Options.** `-Dname=value` before the program's own arguments sets a system
  property and `-Xmx<size>` the maximum heap, as with GraalVM's images.
- **Management.** The runtime, memory and operating system beans answer for the
  process.
- **Optional dependencies.** A library class whose supertype is on no path is
  missing, as on a JVM.
- **End of the program.** Shutdown hooks run after `main` and the non-daemon
  threads, on `System.exit`, or on `SIGHUP`, `SIGINT` or `SIGTERM`.
- **Open files.** A program may open as many as the process's hard limit allows.

Limits that do not stop the build:

- **IPv4 only**, and no reverse lookup.
- **English only.** Other locales' data is not included, and `Formatter` writes
  numbers in English in every locale; log lines carry no date or method.
- **An MBean server without the JDK's own beans.**
- **No module layers or services of the JDK's own modules.**
- **Method handle loops** (`MethodHandles.loop` and its relatives) are missing.

End-to-end gates, identical to HotSpot 25 in stdout, stderr and exit status:
`Sys` (redirected streams, formatting, files through `java.io` and
`java.nio.file`, environment, properties, a service, message digests, a direct
buffer, `CompletableFuture`, a shutdown hook and an exit status), `Service` (waiting
and notifying, canonical paths, synchronous files, errors when memory runs out,
signals), `Http` (an
HTTP server with a virtual thread per connection, 50 concurrent clients),
`Annos`, `Patterns`, `Refs` (weak and phantom references, queues, cleaners,
direct buffers and files released by the collector), `Zips` (checksums, deflate
at several levels, gzip, dictionaries, zip files), `Dates` (dates, time zones,
calendars, number and message formats), `Crypto` (digests, MACs, AES, key
derivation, RSA and EC signatures, key agreement), and, with `CRATONVM_GSON_JAR` naming a Gson jar,
`GsonMain` (objects, records, enums, generic collections and type tokens both
ways, by reachability metadata) and, with `CRATONVM_NETTY_JARS` listing Netty
4.1's jars, `NettyMain` (an HTTP server on the NIO transport with content
compression, 40 clients and 2,000 requests, and a graceful shutdown) and, with
`CRATONVM_TOMCAT_JARS` listing embedded Tomcat 11's jars, `TomcatMain` (servlets, a
filter, cookies, sessions, asynchronous requests, compression, static files, error
pages and 1,800 concurrent requests) and, with `CRATONVM_H2_JAR` naming an H2 2.4 jar,
`H2Main` (queries, every column type, constraints and errors, transactions, a Java
function, an encrypted database file, eight concurrent connections), and, with
`CRATONVM_PG_JAR` naming a PostgreSQL JDBC 42.7 jar and `CRATONVM_PG_URL` a server that
speaks TLS, `PgMain` (every column type in text and binary, constraints and errors,
transactions, `COPY`, notifications, large objects, cancellation, serializable
transactions on eight connections). `Tls` covers both protocol versions, client
certificates, an untrusted peer, `HttpsServer`, `HttpsURLConnection` and `HttpClient`.
`Lookups` covers reflection by constants, `StackWalker`, and parameters, annotation
defaults, nested and sealed classes.

`aot/tests/frameworks` has an application each for Spring Framework (component
scanning, configuration proxies, events, SpEL, AOP, asynchronous and scheduled
methods), Spring Boot (a REST service on Tomcat with Jackson, configuration
properties, sessions and Logback) and Quarkus (a REST service on Vert.x with CDI,
Jackson and configuration). Its `prepare.sh` runs the framework's own ahead-of-time
build with jars from elsewhere; the gates build images of what it leaves in the
directory `CRATONVM_FRAMEWORKS_DIR` names.

| Whole run, startup included | Native image | HotSpot 25 |
|---|---|---|
| Spring Framework application | 0.2 s | 0.7 s |
| Spring Boot service, 515 requests | 0.8 s | 2.9 s |
| Quarkus service, 512 requests | 0.8 s | 2.4 s |

**Image size.** The frame table (`substrate/src/frames.rs`) stores call sites as
differences in blocks and shares equal reference lists and inline chains; a stack
trace's text is made from each method's parts when it is asked for. Failure paths
call one routine per kind of failure, jumps take their short form where they reach,
and images are linked without debug information. `Hello` is 1.0 MB, `Tls` 54 MB and
`PgMain` 56 MB with their symbols.

1. **Zero-Cost Exception Unwinding & `.craton.frames` (`substrate/src/unwind.rs`):**
   - Implement PC-table exception dispatch via `.craton.eh_table` and DWARF CFI / Windows SEH unwinding across mixed Java AOT ↔ Rust Native ↔ C JNI frames.
   - Wire `Throwable.fillInStackTrace` and `java.lang.StackWalker` against `.craton.frames` (preserving inline-callee expansion byte-for-byte with `vm/src/runtime/stackwalker.rs`).
2. **Reflection, `MethodHandle`, Dynamic Proxy & Resource Metadata (`substrate/src/reflect.rs`):**
   - Ingest standard `META-INF/native-image/**/reachability-metadata.json` (`reflect-config.json`, `jni-config.json`, `resource-config.json`, `proxy-config.json`, `serialization-config.json`).
   - Embed matched classpath resources into `.craton.res` and wire `ClassLoader.getResource` / `getResourceAsStream` to zero-copy byte slices backed by `.craton.res`.
   - Generate AOT typed invoker stubs for registered reflective `Method::invoke` and `Constructor::newInstance` targets so reflective framework dispatch avoids boxing/interpreter overhead (directly addressing the framework proxy/reflection gap noted in `performance.md`).
3. **Native Image Tracing Agent (`vm/src/runtime/native_image_agent.rs`):**
   - Implemented (see "Tracing agent" above) at the interpreter's method-entry chokepoint rather than `resolve_dispatch`, which never sees arguments; JNI lookups remain proposed.
4. **Virtual Threads & Structured Concurrency Parity (`substrate/src/threads.rs`):**
   - Virtual threads are implemented as continuations (see "Virtual threads, executors and `VarHandle`s" above).
   - `ScopedValue` and `StructuredTaskScope` are implemented (see "Scoped values and structured concurrency" above).
5. **Verification & Exit Gate:**
   - Boot and pass integration test suites for **Netty 4.2**, **Tomcat 12.0**, **H2 2.4**, **PostgreSQL JDBC 42.7**, **Bouncy Castle 1.86**, **Quarkus 3.4**, and **Spring Boot 4.2** REST microservices compiled as standalone native binaries.

---

### Phase 5: Ahead-of-Time GPU Offload (`.craton.gpu`) & `gpu4j` Native Integration

**Objective:** Deliver zero-warmup GPU compute inside standalone native binaries across CUDA, ROCm/HIP, and OpenCL.

1. **Offline Kernel Compilation Pass (`aot/src/gpu_aot.rs`):**
   - Run `jit-cuda` (`analyzer.rs`, `loop_recog.rs`, `lowering.rs`), `jit-hip`, and `jit-opencl` across all reachable static methods and `gpu4j` kernels during `build-image --gpu`.
   - Serialize pre-rendered PTX, HIP C++, and OpenCL C modules plus argument/reduction descriptors into `.craton.gpu`.
   - Emit `--print-gpu-decisions` build-time report listing every kernel's eligibility verdict and lowering target.
2. **Substrate GPU Runtime Hydration (`substrate/src/gpu_runtime.rs`):**
   - Hydrate `OffloadCache` directly from `.craton.gpu` on Isolate init.
   - Wire AOT kernel call sites to a two-branch trampoline:
     - **Fast Path (GPU Active & Work $\ge$ Threshold):** Marshal primitive arrays (zero-copy DMA against ZGC/Image Arena via `Heap::enter_gpu_critical()` + `Heap::pin_ref`), launch pre-baked kernel via `cuda-bridge` (`cudarc` / `libloading` HIP / `libloading` OpenCL), check `failure_flag`, and return.
     - **Fallback Path (`NoDriver` / Sub-threshold / Device OOB Bailout):** Direct tail-call to the co-compiled CPU AOT SIMD version of the exact same method!
3. **Verification & Exit Gate:**
   - Run the full CratonVM GPU benchmark suite (Integer/Double div-chains, Dot-product reductions, 1080p/8K Ray Tracer, 48 GiB rolling GPU GC churn, and `gpu4j` fp32/fp16 GEMM) as standalone native binaries.
   - Verify exact checksum parity on: (a) NVIDIA CUDA host, (b) AMD HIP / OpenCL host, and (c) GPU-less CI container (proving clean zero-SDK CPU fallback without panics).

---

### Phase 6: AArch64 Parity, Cross-OS Packaging (`ELF` / `Mach-O` / `PE`), Isolates & Observability

**Objective:** Reach production multi-platform parity, multi-tenant embedding, and enterprise hardening.

1. **AArch64 AOT Backend Completion (`jit-aarch64` + `aot`):**
   - Wire `RelocTarget` (`R_AARCH64_CALL26`, `R_AARCH64_ADR_PREL_PG_HI21`, `R_AARCH64_ADD_ABS_LO12_NC`) and ARM64 `.eh_frame` / compact unwind emission in `jit-aarch64` for Linux `aarch64` and macOS Apple Silicon (`arm64`).
2. **Static `musl` & Shared-Library Multi-Isolate Mode (`--static`, `--shared`):**
   - Support `--libc musl` fully static linking for `FROM scratch` container images (`< 20 MiB` total image size).
   - Expose `craton_create_isolate` / `graal_create_isolate` C-ABI in `libcratonvm` and safe Rust `AotIsolate` handles in `cratonvm-embed`. Verify 1,000 concurrent Isolates creating, executing, and unmapping cleanly in one process with zero memory leaks (RSS flatline gate).
3. **Observability, JFR & Security Confinement (`cratonvm-jfr` + Hardening):**
   - Wire optional `--enable-monitoring=jfr` into `cratonvm-substrate` (`cratonvm-jfr`), emitting CPU sampling, allocation, and GC pause `.jfr` recordings using `.craton.frames` symbol tables.
   - Port CratonVM's opt-in I/O filesystem confinement and network egress policy (`docs/SECURITY_HARDENING.md`) directly into `SubstrateConfig`.
   - Emit DWARF `.debug_info` / `.debug_line` (`-g`) mapping AOT machine instructions back to `.java` source lines for `gdb`, `lldb`, and `perf` flamegraphs.
4. **Optional `--open-world-fallback` Hybrid Mode:**
   - Allow enterprise legacy apps with unbounded dynamic `ClassLoader.defineClass` to opt into linking the bytecode verifier + interpreter (`cratonvm-substrate --features open-world-fallback`), keeping 99% of startup/hot paths AOT-compiled while interpreting dynamically loaded plugin classes via AOT↔Interpreter call trampolines.
5. **Verification & Exit Gate:**
   - Full CI matrix green on `x86_64-unknown-linux-gnu`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-gnu`, `aarch64-apple-darwin`, and `x86_64-pc-windows-msvc`.

---

### Phase 7: Performance Tuning, Fuzzing & Release Readiness Ratchet

**Objective:** Close throughput gaps against HotSpot C2 / GraalVM Native Image and lock in permanent CI regression gates.

#### Code generation

**Implemented** in the closed-world compiler (`aot/src/compile.rs`). It does
not use the JIT's IR pipeline (section 4.4), which needs a running VM to
deoptimize into.

How it works:

- **Operands in registers.** A value is pushed on the machine stack only when a
  call or code that uses the stack needs it there. Until then it is a constant,
  a frame slot or a register. At a branch target the top value is in `rax`.
  Failure paths push what they need in their own cold blocks.
- **Loop variables in registers.** The four non-reference locals a method's
  loops use most live in callee-saved registers. Methods with exception
  handlers keep locals in the frame and save those registers for their callers,
  as a throw skips the frames in between.
- **Calls compiled in place.** A call with one target whose bytecode is short
  (70 bytes) and free of loops, handlers and monitors is compiled into its
  caller, constructors included. A safepoint there lists every Java frame it
  stands for, so stack traces stay exact.
- **Known receivers.** A new object's class is followed through locals, branches
  and calls compiled in place, so `for (T x : list)` over a local `ArrayList`
  runs without a virtual call.
- **Floating point.** Arithmetic, comparisons, conversions and `Math.sqrt` are
  processor instructions; a comparison and the branch on it are one.
- **Strings.** Concatenation measures its result and writes it straight into the
  heap.
- **Heap size.** Up to 256 MB, a collection leaves three quarters of the heap
  free instead of half.

Limits:

- **Floating-point values live in integer registers** between instructions, so
  chains of them cost extra moves.
- **No vectorization, loop unrolling or bounds-check removal.**
- **No profiles.** Calls with several reachable targets stay calls.

Best of 15 runs of each kernel of the `Kernels` fixture (`Kernels bench`) on a
Linux x86-64 host busy with other work:

| Kernel | Image | HotSpot 25 |
| :--- | ---: | ---: |
| `fib` (recursive calls) | 19.1 ms | 10.2 ms |
| `sieve` (boolean array) | 20.1 ms | 8.1 ms |
| `matrix` (double arrays) | 22.9 ms | 6.1 ms |
| `collatz` (long arithmetic) | 20.2 ms | 10.9 ms |
| `bodies` (double fields) | 14.8 ms | 5.1 ms |
| `dispatch` (interface calls) | 22.5 ms | 19.7 ms |
| `sort` (`Arrays.sort(int[])`, vectorized on HotSpot) | 54.4 ms | 5.1 ms |
| `maps` (`HashMap`) | 25.8 ms | 7.2 ms |
| `lists` (`ArrayList`) | 29.5 ms | 5.5 ms |
| `text` (`StringBuilder`, concatenation) | 15.7 ms | 2.9 ms |
| `trees` (allocation) | 9.9 ms | 4.1 ms |

End-to-end gates, identical to HotSpot 25 in stdout, stderr and exit status:
`Kernels` (the results of all kernels) and `Codegen` (operands that outlive
their local, values across branches, registers across exceptions, NaN
comparisons, saturating conversions, stack traces through calls compiled in
place, locals that change class in a loop, and concatenation).

1. **Profile-Guided AOT Optimization (`--pgo`):**
   - Reuse CratonVM's existing `jit/src/profile_store.rs` infrastructure!
   - `cratonvm build-image --pgo-instrument` (or collecting profiles via standard JIT runs using `profile_store.rs`) feeds branch probabilities, call-site receiver frequencies, and loop trip counts into `cratonvm build-image --pgo=default.cprof`, driving hot/cold basic-block splitting, aggressive `ir_tier_inlining`, and AVX2/AVX-512 loop vectorization.
2. **Fuzzing & Security Audit (`fuzz/` standalone workspace):**
   - Add `fuzz_image_header_and_relocs` and `fuzz_reachability_json` targets to the standalone `cratonvm-fuzz` workspace.
   - Audit every `unsafe` block added in `cratonvm-substrate` (section mapping, pointer relocation, stack-map root walking, Isolate teardown) per `SECURITY.md`.
3. **CI Ratchet & Documentation Sync:**
   - Add a mandatory `native-image-lane` CI workflow alongside the existing `jdk-only-lane`, enforcing:
     - Zero `compatibility-stub` leaks in default `JdkOnly` native images.
     - Zero heuristic GC root fallbacks (`coverage_fallbacks == 0`).
     - Binary size, cold-start latency (`< 2 ms`), peak RSS, and 4-way benchmark tracking (`HotSpot 25` vs `CratonVM JIT` vs `GraalVM Native Image` vs `CratonVM Native Image`).

---

## 7. Risk Register, CratonVM Pain-Point Mitigations & Verification Matrix

| Risk / Known CratonVM Architectural Hazard | Impact on Native Image Mode | Concrete Architectural Mitigation |
| :--- | :--- | :--- |
| **Heuristic JIT GC Root Scanning** (*"Problem 3: GC roots in compiled frames are found by heuristics"*) | Memory corruption or premature reclamation when moving GC (`ZGC` / `gc-gen`) relocates objects without an interpreter shadow frame. | `.craton.stackmaps` is mandatory at every AOT call/poll site; CI runs torture-GC mode (`collect_every_nth_alloc`) asserting `coverage_fallbacks == 0`. |
| **Process-Global State** (*"Problem 2: process global state"*) | Prevents multiple Native Image Isolates in one process and leaks host build-time state into target images. | Context pointer (`SharedVm` / `Isolate*`) passed explicitly; writable `.craton.heap.rw` & `.craton.clinit` mapped `MAP_PRIVATE` per Isolate; zero mutable Rust `static` globals in `cratonvm-substrate`. |
| **Scattered `CRATONVM_*` Env Vars** (*"Problem 1: flag surface carries behaviour"*, ~530 `std::env::var` sites) | Build-time host env vars accidentally alter AOT codegen, or substrate wastes startup microseconds calling `getenv` 500 times. | `SubstrateConfig` freezes deterministic defaults into `.craton.header` at build time; runtime parses only explicit `-Xmx` / `-XX:` CLI args passed to `cvm_substrate_main`. |
| **Dual x86-64 Compilers** (*"Problem 5: two x86-64 emitters and no portable backend"*) | Divergent ABI/lowering bugs between IR tier and single-pass emitter in AOT mode. | Both share `jit/src/runtime_lowering.rs` and emit through the single `CodeSink` + `RelocTarget` abstraction; Sea-of-Nodes IR handles >99.8% of AOT methods under raised offline limits. |
| **Build-Time `<clinit>` Host Contamination** | Baking host file descriptors, threads, paths, or `SecureRandom` seeds into `.craton.heap.rw` causes subtle production bugs or security vulnerabilities. | Build-time `<clinit>` runs inside CratonVM's capability-confined sandbox; `HeapSanitizer` rejects forbidden types (`Thread`, `FileDescriptor`, `Cleaner`, `Random` seeds) at build time. |
| **ZGC Colored-Pointer vs. Compressed Oops Conflict** | ZGC 64-bit colored pointers (`Bits 44..46`) cannot fit in 4-byte narrow OOPs. | Enforce mutual exclusion at `build-image` CLI validation (`--gc zgc` uses 8-byte colored pointers; `-XX:+UseCompressedOops` pairs with `--gc gen` or `--gc g1` for ultra-compact `< 64 GiB` heap microservices). |
| **Missing GPU Drivers on Deployment Target** | Binary built with `--gpu` crashes on CPU-only cloud nodes or CI runners. | Zero build-time/link-time GPU `.so`/`.dll` link dependencies; `cuda-bridge` probes drivers dynamically via `libloading` and falls back instantaneously to the co-compiled CPU AOT method. |

### Target Quantitative Acceptance Criteria (v1.0 Release Gate)

| Metric | Standard CratonVM (`--jdk-only`) | CratonVM Native Image Target | Verification Tool |
| :--- | :--- | :--- | :--- |
| **Cold Start (`HelloWorld`)** | ~35–80 ms (jimage boot) | **< 1.5 ms** | `hyperfine` cold-cache probe |
| **Cold Start (Spring Boot 4.2 REST)** | ~1.2–2.8 s | **< 35 ms** | First-HTTP-200 probe |
| **Idle RSS (`HelloWorld` / Microservice)** | ~45 MiB / ~220 MiB | **< 8 MiB / < 48 MiB** | `/usr/bin/time -v` (`MaxRSS`) |
| **Standalone Binary Size (`HelloWorld` stripped)**| Host JDK required (~300 MiB) | **< 12 MiB** (0 host dependencies) | `stat` + `ldd` |
| **Peak CPU Throughput (PGO AOT vs JIT)** | 1.00× baseline | **0.95× – 1.20×** (faster on call-heavy/framework code via devirtualization) | `BENCHMARK.md` suite |
| **GPU First-Kernel Launch Overhead** | Bytecode → PTX JIT latency | **< 0.2 ms** (pre-baked `.craton.gpu` module load) | `--gpu` cold-launch benchmark |
| **HotSpot 25 Differential Checksum Mismatches**| `0` | **`0`** | `cratonvm-difftest` |

