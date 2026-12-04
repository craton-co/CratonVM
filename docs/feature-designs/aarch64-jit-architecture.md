# AArch64 JIT architecture

**Status:** Binding architecture contract for all AArch64 JIT work. A change
that contradicts a rule here amends this page in the same change, with the
measurement or argument that justifies it. "The x64 backend does it this way"
is not such an argument.

**Scope:** everything that emits, publishes, walks or patches AArch64 machine
code: `jit-aarch64/` (encoder), `jit/src/aarch64_backend/` (tier 1), the
AArch64 machine layer for the optimizing tier, the AArch64 arms of
`jit/src/platform.rs` and `jit/src/exec_memory.rs`, and the VM-side doors that
reach them (`vm/src/runtime/interpreter/jit_bridge.rs`, `vm/src/jit/helpers.rs`).

Related: [backend boundaries](two-backends-decision.md),
[machine level and isel](jit-machine-level-and-instruction-selection.md),
[precise maps](precise-jit-maps-default.md),
[helper ABI](../jit/helper-abi.md),
[code-cache lifecycle](../jit/code-cache-lifecycle.md),
[safepoint polls](../architecture/jit-safepoint-polls.md),
and the [AArch64 parity census](../jit/aarch64-parity.md).

Both `--real-jdk` and `--compatible` must produce HotSpot 25's Java-visible
behaviour on AArch64 exactly as on x86-64. Nothing in this page is
mode-specific.

---

## 1. The five decisions everything else follows from

1. **One machine layer, two front ends.** Tier 1 (the bytecode walk) and the
   optimizing tier (the IR graph) share one AArch64 macro-assembler, one frame
   layout, one call emitter, one stub library and one metadata writer. Neither
   front end owns an encoder, a frame layout, or a private copy of any of
   these.
2. **Optimizations live above the machine layer.** LICM, BCE, null-check
   elimination, escape analysis, inlining, unrolling and vectorization are
   target-neutral passes over the IR graph. No optimization is implemented
   inside `aarch64_backend/` or the AArch64 isel. Tier 1 never gains an
   optimization pass.
3. **Registers are authoritative.** A value allocated to a register lives
   there. There is no frame home that is written at every definition "just in
   case". Metadata (oop maps, deopt state) describes where values actually are.
4. **No live code is patched, except single-word verified-entry withdrawal.**
   Everything compiled code reads that can change during normal execution
   (inline caches, call targets, resolution state, profile counters) is a data
   cell — including Tier-2 statically bound `direct_calls`, which load their
   target from a dedicated 8-byte-aligned literal-pool data word (`LDR X16, #lit;
   BLR X16`) so `patch_direct_call_sites_to` and `rebind_stale_call_site` update
   superseded callee entries atomically via `AtomicU64` without modifying
   instruction words, recording each call site's immutable `passes_context` ABI on
   `DirectCallPatchSite` so multi-hop retargeting resolves `forward_entry_for`
   against the caller site rather than the displaced intermediate artifact. The sole permitted post-publication code modification is the
   architecturally legal concurrent single-instruction replacement (ARM ARM
   B2.2.5) of the verified method-entry `NOP` (`0xD503_201F` at offset `0`)
   with `B #imm26` to the per-buffer not-entrant / supersede-redirect tail stub
   (`jit/src/not_entrant.rs`), followed by OS I-cache invalidation before RX
   restoration, so profile de-specialization, tier-up replacement, and JVMTI
   redefinition redirect previously baked direct callers without per-call
   indirection. Two limits follow. (a) The withdrawal becomes visible to other
   cores eventually, not instantly; a caller already past the entry runs the old
   body to its next safepoint. (b) Flipping a page RX→RW under running threads
   would fault them, so `platform::make_code_patchable` keeps `PROT_EXEC` set
   across the single-body patch window (`PROT_READ | PROT_WRITE | PROT_EXEC` on
   Unix, `PAGE_EXECUTE_READWRITE` on Windows, per-thread `MAP_JIT`
   `JitWriteScope` on macOS), flushes D/I-cache over the newly written tail stub
   before storing `B #imm26` at offset `0`, and immediately restores RX via
   `make_executable` (§9.1); platforms whose security policy denies RWX fail
   safe with `NotEntrantRefusal::Protect`, leaving the body entered.
5. **Every safepoint-capable call clobbers every allocatable register.**
   At a Java call, a GC-capable helper call or a monitor slow path, live values
   are in frame slots and the oop map names only frame slots. Register-named
   map entries exist only for the poll stub's save area (§6.3).

Each decision is a fix for a recorded failure; §2 is the ledger.

---

## 2. Lessons that are now rules

### 2.1 From CratonVM's x86-64 backends

| Failure on x86-64 | Rule on AArch64 |
|---|---|
| Two emitters (`x64/` single-pass and `ir_lower`) with separate encoders and value models drifted; the IR tier's analyses were given back by its emitter, and a growing veto list (`single_pass_only_lowering_for`) recorded each shape where C1 beat C2. | Decision 1. A per-shape "this tier must not take this method" list is forbidden on AArch64. A shape the optimizing tier lowers worse is an isel bug, fixed in the isel. |
| Optimizations were written inside the x64 backend (`x64/licm.rs`, `x64/bce.rs`, `x64/escape_analysis.rs`, `x64/inlining.rs`) and are unusable by any other target. | Decision 2. AArch64 reuses the IR passes; it does not port the x64 ones. |
| `ir_lower` homed every SSA value to a frame slot and used registers as a write-through read cache; the result emitted fewer instructions but more memory traffic than the baseline. | Decision 3. |
| References in callee-saved registers of a caller frame were invisible to a deep safepoint (the GC-root-coverage-under-JIT family, A1–A4). | Decision 5. |
| Frame state recorded at every bci; deopt metadata ran at ~8× the code size and pinned stores. | Frame state only at deopt points: calls, uncommon traps, polls, allocation slow paths (§8). |
| Every `getfield`/`putfield` had a *returning* helper slow path, so any value cached in a register was invalid after nearly every heap access. | Optimizing-tier field, barrier and type-check slow paths are out-of-line stubs that preserve all registers and never safepoint (§6.5). A returning, GC-capable helper in the hot path of tier-2 code is a design defect. |
| Hand-written argument setup at each helper call site; Win64 vs System V divergence; `i64::MIN` sentinel ambiguous for `long`/`double` (`dispatch_threw` round trip). | One call emitter driven by the typed helper signature (§5.4). The `i64::MIN` return is only a "look at the thread" hint (§5.4); the pending exception itself is always read from the thread, never inferred from the value. |
| Throw-site bci stamped at run time; stubs shared across bcis stamped the wrong one and routed to the wrong handler. | Throw-site identity comes from a PC→scope table keyed by the return/trap PC (§8.1). Any transitional stamp is emitted only by the shared call emitter from the site descriptor. |
| "The maps are published" was not "the maps can be read": frame base unpublished, frame size `0`, oracle armed on the wrong switch. | Every artifact passes a frame-walk self-check before publication in debug and CI builds (§11). |
| `cfg!(not(target_arch = "x86_64")) { return None; }` doors in VM code; the OSR door failed as "transient" and retried forever, making JIT-on slower than JIT-off. | No architecture `cfg!` in VM-side doors. Doors call the `Backend` capability API; an unsupported capability is a *permanent*, classified refusal (§10). |
| Scaled-unsigned encoder used for a negative offset (silent store 64 KiB above FP); `BRK` emitted while reporting success; `int` held zero-extended. | The macro-assembler is total and fallible (§4). Value-width invariants are checked by the MIR verifier (§4.3). |
| Barrier encodings checked against a document that had the same typo as the test. | Encoder golden vectors come from an external assembler, never from prose (§11). |
| Process globals for compatibility and JIT state. | Per-VM state through the thread register (§3). No new process global. |

### 2.2 From HotSpot's AArch64 ports (JEP 237, JEP 388, JEP 391)

| HotSpot experience | Rule on AArch64 |
|---|---|
| C1 and C2 used different volatile mappings (`DMB`-based vs `LDAR`/`STLR`); code from the two tiers mixed in one program lost sequential consistency (JDK-8179954). | One JMM mapping (§7), used by tier 1, tier 2, stubs **and Rust helpers**. Helpers implementing Java volatile semantics use `SeqCst` atomics: loads and stores lower to `LDAR`/`STLR`, and read-modify-writes to `CASAL` with LSE. Without LSE a `SeqCst` RMW is an `LDAXR`/`STLXR` loop with no trailing `DMB ISH`, so the JIT side is the stronger of the two; that is safe. "Relaxed store plus fences" in a helper is forbidden. |
| Patching multi-instruction sequences in live code is not architecturally safe; the ARM ARM permits concurrent modification only between a few single instructions (`B`, `BL`, `NOP`, `BRK`, `ISB`, …). C1 on AArch64 deoptimizes instead of patching unresolved sites, and inline caches moved to data. | Decision 4. Unresolved sites compile to an uncommon trap, never a patch stub. |
| `B`/`BL` reach ±128 MiB; code caches above that need far branches and trampolines; `TBZ` (±32 KiB) and `B.cond`/`CBZ` (±1 MiB) overflow in large methods. | Code-cache segments are ≤ 128 MiB; cross-segment and helper calls go through registers (§9.2). The assembler relaxes short branches instead of refusing the method (§4.2). |
| `X18` is the platform register on macOS and Windows (TEB on Windows). | `X18` is never read or written by generated code, on any OS (§3). |
| macOS hardened runtime: `MAP_JIT` with per-thread write toggling; every VM path that wrote code had to be found and wrapped. | All code writes go through one scoped API (`platform::JitWriteScope`); no other path may write code memory. Code-adjacent data cells live outside `MAP_JIT` memory. |
| Return-address signing (PAC) on hardened platforms; stack walkers had to strip PAC bits. | Generated code does not sign `LR`. Every walker that reads a saved `LR` strips PAC bits (`XPACLRI` semantics) before using it, because the Rust frames it walks may sign theirs (§9.4). |
| `Thread.onSpinWait` as `YIELD` is a no-op on most cores; HotSpot uses `ISB`. | `onSpinWait` lowers to `ISB` by default, selectable per VM. |
| SVE register state is length-agnostic and costly to save at safepoints and in signal handlers. | Vectorization targets NEON (128-bit) first. No vector value is live across a safepoint. SVE needs its own amendment to this page. |
| Feature detection by reading ID registers is fragile on heterogeneous (big.LITTLE) systems. | CPU features come from the OS (hwcaps / `sysctl` / `IsProcessorFeaturePresent`), are frozen at VM start, and are recorded in each artifact (§9.5). |

Industry lesson outside HotSpot: an i-cache flush loop that caches one core's
`CTR_EL0` line size crashes on systems whose cores differ. Use the OS flush
(`__clear_cache`, `sys_icache_invalidate`, `FlushInstructionCache`); a
hand-written `DC CVAU`/`IC IVAU` loop must re-read the minimum line size.

---

## 3. Register model

| Register | Role | Notes |
|---|---|---|
| `X0`–`X7` | arguments / results, allocatable | AAPCS64 caller-saved |
| `X8` | allocatable | indirect-result register in AAPCS64; helpers never return large structs |
| `X9`–`X15` | allocatable | caller-saved |
| `X16`, `X17` (`IP0`, `IP1`) | macro-assembler scratch | clobbered by linker veneers; valid only inside one macro-instruction, never across a `BL`/`BLR` |
| `X18` | **reserved, never touched** | platform register (Windows TEB, macOS) |
| `X19`–`X26` | allocatable | callee-saved under AAPCS64; survive *leaf* helper calls only (decision 5) |
| `X27` | heap base, when the collector uses compressed or coloured references | reserved; callee-saved so helpers preserve it |
| `X28` | `JvmThread*` (thread register) | reserved; set by the entry stub, preserved by every helper because it is callee-saved |
| `X29` | frame pointer | always maintained (§6.1) |
| `X30` | link register | |
| `SP` | stack pointer | always 16-byte aligned |
| `V0`–`V7` | FP arguments / results, allocatable | |
| `V8`–`V15` | allocatable | only the low 64 bits (`D8`–`D15`) are callee-saved; a 128-bit value is caller-saved |
| `V16`–`V31` | allocatable | caller-saved |

Consequences:

- The VM pointer, the helper table, the safepoint poll word, TLAB cursor/end,
  the pending-exception word and the per-VM flag block are all reached as
  `[X28, #offset]`. Nothing is materialized with a four-instruction
  `MOVZ/MOVK` sequence per site, and no "context in `X0`" argument shift
  exists: the body compiled with and without a context has the same entry
  signature.
- A register description (`TargetRegs`) is the only place these roles are
  written. Shared code (the linear-scan allocator, liveness, parallel-copy
  resolution) is parameterized by it and names no physical register.
- `int` values are held **sign-extended** in an `X` register: every `int`
  producer ends in a W-form operation plus `SXTW` (or is a W-form load with
  sign extension). This matches the 8-byte helper-argument invariant and the
  x64 `MOVSXD` convention. The MIR verifier checks it.

---

## 4. The macro-assembler and encoder

### 4.1 Layering

```
jit-aarch64          pure encoders: one function per instruction form, no VM types
  └─ A64Masm         macro-assembler in jit/: immediates, addressing, branches,
                     calls, barriers, literal pools; the only emitter API
       ├─ tier 1     aarch64_backend/ (bytecode walk)
       └─ tier 2     AArch64 isel table over the shared LIR
```

Front ends call `A64Masm`, never raw encoders.

### 4.2 Rules

- **Total or fallible, never silent.** Every macro operation either emits a
  correct sequence for any operand (materializing through `IP0`/`IP1`) or
  returns an error that discards the method. Emitting `BRK`, `UDF` or a
  truncated immediate while reporting success is forbidden.
- **Addressing is chosen, not assumed.** A memory operand goes through one
  addressing selector: scaled unsigned `imm12`, unscaled signed `imm9`, or a
  materialized register offset, by offset sign, size and alignment. Front ends
  never pick an encoding form.
- **Branches relax.** Labels start with the short form; the assembler widens
  `TBZ`/`CBZ`/`B.cond` to an inverted short branch over a `B` when the target
  is out of range, iterating to a fixed point. "Displacement overflow → refuse
  the method" is a fallback, not the design.
- **Constants:** logical-immediate (bitmask) and `ADD`/`SUB imm12` forms first,
  then `MOVZ/MOVN/MOVK`, then a per-method literal pool read with
  `LDR (literal)`. Literal pools are placed so `LDR (literal)` (±1 MiB) always
  reaches.
- **Barriers are named by intent.** The assembler exposes
  `acquire_load`, `release_store`, `full_fence`, `store_store_fence`,
  `load_load_fence`, and the CAS family; §7 maps them to instructions in one
  table. Front ends never emit `DMB`/`DSB`/`ISB` by option value.

### 4.3 Verification inside the compiler

- A MIR verifier runs after isel and after allocation in debug and CI builds:
  operand widths, `int` sign-extension, no `X18` use, no `IP0`/`IP1` live across
  a call, `SP` alignment at every call, every safepoint has a map and every map
  slot is inside the frame.
- A disassembly self-check (debug builds): the emitted bytes of each method
  decode to the instruction list the assembler recorded.

---

## 5. Calling conventions

### 5.1 Interpreter → compiled and cross-tier interoperability

To allow Tier 1 (`aarch64_backend`), Tier 2 (`a64_ir_lower`), `CompiledMethod::try_call`
/ `try_call_with_context`, and `CompiledMethod::ir_osr_enter` to interoperate
seamlessly across `direct_calls` and data-cell inline caches (`JitMICSlot` /
`JitPICSlot`), compiled AArch64 bodies share CratonVM's uniform `CompiledMethod`
entry ABI:

1. Incoming parameters (and the hidden `SharedVm*` context word in `X0` when
   `needs_context` is set) arrive as 64-bit slots: words `0`–`7` in `X0`–`X7`
   and overflow words `8`–`15` (up to `TRY_CALL_MAX_WORDS = 16` total ABI words)
   on the caller's stack at `[FP + 16 + (idx - 8) * 8]` per AAPCS64 (`float`/`double`
   transmitted as IEEE-754 bit patterns and moved into `V` registers in the
   prologue), with words `8`–`15` (`TRY_CALL_MAX_WORDS = 16`) passed on the
   caller's stack at `[FP + 16 + (idx - 8) * 8]` for Tier-2 bodies (Tier-1
   continues to decline `> 8` incoming words); the return value is delivered in
   `X0` (`float`/`double` bit-cast).
2. Each compiled frame saves only the subset of `X19`–`X28` and `D8`–`D15` it
   actually uses (zero callee-save traffic in pure/leaf loops).
3. When the body accesses thread-local TLAB, stack-floor, or mirror state, the
   prologue saves `X28`, loads `JvmThread*` from the two-thread-proven static-TLS
   `JIT_THREAD` mirror (`MRS TPIDR_EL0` + displacement on Linux AArch64, falling
   back to `helpers.get_current_thread` when zero or unavailable), and pins
   `JvmThread*` in `X28` for the entire activation.
4. Optimizing OSR entry (`ir_osr_enter(ctx, locals_ptr) -> i64`) enters a
   per-header stub emitted in the same code buffer: it builds the identical
   frame, pins `X28` and `frame_record`, seeds live SSA values (and rematerializes
   hoisted preheader invariants) from `locals_ptr`, and jumps into the loop
   (entering the NEON vector pre-loop when one is planned).

### 5.2 Compiled → compiled (Java convention)

- Arguments in Java order in `X0`–`X7` (with `X0 = vm_ctx` when the target's
  `needs_context` tag is set, matching `JIT_IC_NEEDS_CONTEXT_TAG`).
- Live `IrType::Ref` values are spilled before every safepoint-capable call and
  reloaded after return (decision 5); live primitive values across calls reside
  in callee-saved registers (`X19`–`X26`, `D8`–`D15`; `X27` is the heap base, §3) or frame spill slots, while
  call-free regions allocate caller-saved registers (`X0`–`X12`, `D0`–`D7`,
  `D16`–`D29`) first with zero prologue/epilogue cost.
- Call sites are `BL` within a code segment (static or statically-bound instance
  `invoke_kind == 4` self-recursion to `self_inner_label`, null-checking non-`this`
  receivers and handing the kind-1 twin to `service_callee_deopt`) or `BLR`
  through a register loaded from a per-compile helper/callee address or an
  `LDAR`-guarded data cell (§4.1, §9.2).
- Lambda and method-reference inline-cache sites (`JitMICSlot`, `JitPICSlot`,
  `MegaDispatchTable`) install AArch64 adapter thunks emitted via `A64Masm`
  (`lambda_adapter::emit_a64_lambda_thunk`): unframed thunks (`<= 8` outgoing
  ABI words) unpack proxy captures and slide SAM arguments in `X0`–`X7` using
  `X9` + `IP0`/`IP1` before tail-jumping (`BR IP0`) with `FP`/`LR` untouched;
  over-budget thunks (`9`–`16` outgoing words) build a bounded reference-free
  AAPCS64 frame (`[FP, LR]` + `band`), spill stack words `8..N` to `[SP + 8*k]`,
  and call `BLR IP0`; receiver and bridge-cast guards branch on miss to an
  80-byte scratch stub that preserves `FP` and invokes `jit_invoke_virtual_mic`.
- Tier-1 (`Arm64Backend`) bodies increment per-method `JitEntryCounter` cells at
  entry and backward-branch targets so hot Tier-1 callers promote to Tier-2 (`C2`).

### 5.3 Compiled → helper (C convention)

- AAPCS64. At most **8** integer arguments, all in registers (`X0`–`X7`, or
  `D0`–`D1` for pure FP math helpers); a helper that needs more takes a pointer
  to an argument block in the fixed frame. No stack arguments, so
  Apple/Linux/Windows stack-argument differences cannot apply.
- No helper mixes integer and FP arguments (the existing helper-ABI
  invariant), so register assignment is positional on every OS.
- Helper addresses come from the per-VM `JitRuntimeHelpers` / `DirectHelperTable`
  handed to each compilation (`MOVZ`/`MOVK` or literal-pool load into `IP0`,
  then `BLR IP0`), with zero process-global mutable state.

### 5.4 Unified safepoint call emitters

Every helper and Java call is routed through `A64Lowerer`'s unified call helpers
(`emit_unconditional_call_with_oop_map`, `emit_indirect_call_reg_with_oop_map`,
`emit_self_bl_with_oop_map`, `emit_guarded_helper_call`). Each performs, in
order: spill per decision 5 (including caller-saved registers on cold helper
paths so fast paths keep the full register file), parallel-copy argument
marshalling, fixed-`SP` call, positive `[FP - off]` `OopMapEntry` and PC-scope
recording at the return address, `FP` frame-anchor republish (saving `X0` in a
fixed frame word so `SP` never moves inside the body), register reload, and
`i64::MIN` + `dispatch_threw()` / null-return exception routing compatible with
`JitRuntimeHelpers` v17. Outgoing `Ref` arguments staged in
`[FP - call_args_base_off ..]` for `service_callee_deopt` or helper dispatch
are merged into the call's `OopMapEntry` and zeroed (`STR XZR`) at the
post-call join on both fast-path (`direct_calls`, `JitCycleEdgeCell`, MIC/PIC)
and slow-dispatch arms so subsequent safepoints never observe stale unmapped
frame pointers. Direct self-recursion (`invoke_kind == 4`) covers both
static self-calls and statically bound instance self-calls (up to 8 incoming
GPR words including `vm_ctx`, emitting a `DeoptReason::NullCheck` guard when the
receiver is not proven non-null and servicing `service_callee_deopt` via the
site's `invoke_kind == 1` twin); overflow-arity self-calls and non-`VarHandle`
loop/memory call-site intrinsic callers remain in the IR pipeline as ordinary
calls rather than bailing to `aarch64_backend`.

---

## 6. Frames, GC and safepoints

### 6.1 Frame layout

```
higher addresses
  incoming stack arguments
  saved LR                      <- FP + 8
  saved FP                      <- FP          (AAPCS64 frame record)
  safepoint-id / scope word     <- FP - 8
  spill slots (fixed size, computed after allocation)
  outgoing stack-argument area
lower addresses                 <- SP (16-byte aligned, fixed after prologue)
```

- Every compiled frame has a frame record and `FP` is valid everywhere outside
  the first prologue instructions. Walkers, profilers, debuggers and the
  crash handler depend on it. As an explicit shrink-wrapping exception, a
  self-recursive body's internal entry (`self_inner_label`) may execute a
  safepoint-free, trap-free leaf or bounded leaf-subtree fast path prior to
  `STP FP, LR`: (a) returning a constant/parameter on null-checked compact
  field tests, (b) evaluating a proven affine binary-tree integer reduction up
  to depth 32 via a fixed 256-byte 16-byte-aligned pre-frame right-child
  scratch region (`SUB SP, SP, #256` ... `ADD SP, SP, #256`, with 1-level
  leaf-child lookahead and `PRFM PLDL1KEEP` right-child prefetch, gated on the
  cooperative safepoint flag at entry and restoring `SP` before `RET` or
  fallback), or (c) seeding `X8 = JvmThread*` on external-entry calls (`X8 == 0`)
  via an out-of-line 48-byte AAPCS64 mini-frame around leaf `get_current_thread`
  and bumping `[X8 + tlab_cursor]` once for a leaf or bounded constant-depth
  (`d <= k + 10`, up to 2,047 nodes, using 64-byte `DC ZVA` zero-RFO cache-line
  initialization when `DCZID_EL0` advertises 64-byte zeroing) level-order
  contiguous compact subtree before
  a single `DMB ISHST`; while in that prefix `FP` and `LR` remain the caller's
  valid frame record and return address (or the mini-frame's valid AAPCS64
  record during `get_current_thread`), and any guard, depth, or TLAB miss
  branches cleanly into the standard framed prologue before any Java call,
  trap, or safepoint can occur.
- `SP` does not move inside the framed body; dynamic stack use is forbidden.
- Prologue order: stack bang for every page the frame crosses, `STP FP, LR`,
  `MOV FP, SP`, `SUB SP`, publish frame anchor if required. Frames above the
  bang limit are refused, not under-banged.

### 6.2 Frame anchor

At every transition out of compiled code that the VM can observe (GC-capable
helper, Java call into the interpreter, poll slow path) the thread's
`TopFrameMirror` (`[X28, #jit_top_fp_slot_offset_in_thread]` ->
`#[repr(C)] TopFrameMirror { top_rbp, top_cm_id }`) holds the innermost
compiled `FP` and `compile_id` (written as a paired `STP FP, compile_id` in the
prologue and republished after nested calls). Walkers start from the anchor,
identify the innermost `CompiledMethod` directly from `top_cm_id` (falling back
to PC lookup when `0`), and follow the `[FP, FP + 8]` frame-record chain; they
never scan stack bands conservatively for compiled AArch64 frames.

### 6.3 Oop maps

- Keyed by return PC (calls) or poll PC. One map per safepoint; a method with
  an unmapped safepoint is not published.
- At calls (decision 5) entries name frame slots only.
- At polls the slow path is a shared stub that saves every allocatable
  register into a fixed save area; map entries may name registers, and the
  walker resolves them through that save area. This keeps loop back-edges free
  of spill code. Moving collectors rewrite the save area; the stub reloads
  from it.
- `OopMapEntry` gains a register bank to express this. It is a prerequisite of
  tier 2, not of tier 1 (tier 1 spills at polls today).

### 6.4 Safepoint polls

- Fast path, two instructions, touching only the scratch registers `IP0`/`IP1`
  (never an allocatable one, so the fast path adds no spill code). Today
  (`a64_ir_lower`): `LDRB` of the per-VM flag, then `CBZ`/`CBNZ` to the slow
  path; on mode-exit back-edge polls (`CompiledMethod::exit_poll_sites`),
  `LDRB W17, [X16]; CMP W17, #0; B.EQ .skip` so OSR profit exit and
  class-redefinition withdrawal can atomically rewrite `B.EQ` (`cond = 0`) to
  never-taken `B.VS` (`cond = 6`, preserving `imm19` for disarm) under
  `make_code_patchable` + i-cache invalidation. Target: `LDR W16, [X28, #poll_word]` then `CBNZ W16, poll_stub_N` (out
  of line, bound per site so the stub knows its PC). Entry poll after argument
  homing; back-edge poll at each loop header.
- Until the VM publishes a per-thread poll word, the thread structure holds
  the address of the per-VM flag and the fast path is one extra dependent
  load. Per-site `MOVZ/MOVK` materialization of the flag address is not
  allowed in new code.
- Polls are on by default on AArch64 once tier 1 meets its exit criteria;
  a loop compiled without a poll is never published.

### 6.5 Barriers and other slow paths

- GC barriers (SATB pre-write, card/remembered-set post-write, ZGC load
  barrier) are emitted inline as fast paths with out-of-line slow stubs.
- Slow stubs **save and restore every register they clobber** and **never
  safepoint**. From the allocator's view they are free. A slow path that must
  allocate or run Java is an uncommon trap instead.
- Reference stores are lowered from the collector's own barrier description
  (slot encoding, gates, skip masks from the helper table's `ref_store_*`
  constants), one lowering per collector, shared by both tiers.
- Do not rely on top-byte-ignore for reference colouring; Windows and macOS
  do not provide it.

### 6.6 Implicit null checks

Allowed only when the faulting access offset is below the guaranteed
unmapped range at address zero (one page unless the VM reserves more); larger
offsets get an explicit `CBZ`. The faulting PC must be registered in the
PC-scope table before publication; any fault at an unregistered PC is a
backend bug and reaches the crash reporter.

---

## 7. Java memory model mapping

One table, implemented once in `A64Masm` and used by every emitter and stub.

| Java operation | AArch64 |
|---|---|
| plain load / store (any width) | `LDR*` / `STR*` |
| volatile load | `LDAR` / `LDARB` / `LDARH` (ARMv8.3 `LDAPR` only by amendment) |
| volatile store | `STLR` / `STLRB` / `STLRH` |
| StoreLoad after volatile store | none: `STLR` → `LDAR` is RCsc. Required only where a volatile store is followed by a non-`LDAR` access the JMM orders (rare; `DMB ISH`) |
| CAS / getAndSet / getAndAdd (volatile) | LSE `CASAL` / `SWPAL` / `LDADDAL` when the CPU has LSE; otherwise `LDAXR`/`STLXR` loop **followed by `DMB ISH`** |
| weak CAS (`weakCompareAndSetPlain` etc.) | per its access mode; never stronger than needed, never weaker |
| `VarHandle` acquire / release / opaque | `LDAR` / `STLR` / plain single-copy-atomic access |
| fences (`fullFence`, `acquireFence`, `releaseFence`, `storeStoreFence`) | `DMB ISH`, `DMB ISHLD`, `DMB ISH`, `DMB ISHST` |
| object allocation, before the reference escapes | `DMB ISHST` after header and zeroing stores |
| constructor with `final` fields, before return | `DMB ISHST` (merged with the allocation fence when adjacent) |
| `monitorenter` fast path | `CASAL` / `LDAXR`+`STLXR`+`DMB ISH` on thin lock, thin recursion, and 2-way `LeaseBlock` inflated `Monitor::owner` (with bounded `YIELD` TTAS spin while `entry_waiters == 0`) |
| `monitorexit` fast path | `CASAL` / `LDAXR`+`STLXR`+`DMB ISH` on thin lock and thin recursion; `STLR XZR` + `DMB ISH` `SeqCst` release on inflated `Monitor::owner` before reading `entry_waiters` |
| reading a data cell published by another thread (IC, call target, resolution state) | `LDAR` on the guard word, or an address dependency from it; never two independent plain loads |
| `Reference.get` / `Reference.referent` / `Reference.refersTo0` inline read | `LDAR` (or `LDR` when non-volatile in steady state) + post-read `ref_store_pre_gate` check declining to runtime helper during concurrent marking / ZGC referent gate |
| `Thread.onSpinWait` | `ISB` |

Rules:

- Volatile and atomic accesses require natural alignment; the object layout
  guarantees it for fields. Misaligned `Unsafe` accesses go to a helper.
- `LDP`/`STP` are never assumed single-copy atomic for two references.
- Address dependency is a valid ordering argument only when the dependent
  address is computed from the loaded value without a branch or a speculative
  fold the optimizer could remove. The IR must not "optimize away" such a
  dependency; the guard load is an acquire when in doubt.
- Rust helpers that perform Java-visible ordered accesses use
  `Ordering::SeqCst` (or `Acquire`/`Release` for the matching access mode),
  never `Relaxed` with surrounding fences emitted by the caller.
- `Reference.referent` reads (`referent_load_pcs`, both spliced and own-body
  `Reference.get()`) resolve their compact displacement via `field_rows` or
  `DirectHelperTable` and emit `LDAR` followed by the post-read G1 SATB
  `ref_store_pre_gate` check (falling back to `jit_getfield` while marking or
  when ZGC read/resurrection gates are armed); 2-way `TypecheckSeenCell` caches
  publish seen runtime `ClassId`s (and 1-D reference-array `[LT;` component
  `ClassId`s) via `STLR W`.

---

## 8. Exceptions, deoptimization and speculation

### 8.1 PC→scope table

Each artifact carries a sorted table from return/trap PC to (inlining scope
chain, bci, deopt state id). It is the single source for: throw-site bci,
exception-handler search, stack traces, JVMTI locations and deopt. Throw stubs
are per site or share code but pass the site's PC; they never carry a bci of
their own.

### 8.2 Deopt state

- Recorded only at deopt points: calls, uncommon traps, polls, allocation
  slow paths. Not at every bci.
- Each entry names, per JVM local and stack slot: a constant, a frame slot, a
  register (polls only, via the save area), or a scalar-replaced object
  description. Interned and shared across sites.
- Uncommon traps are out-of-line stubs reached by a conditional branch; the
  trap PC keys the table. Deopt reconstructs interpreter frames from the
  table; it never patches the compiled body.

### 8.3 Local exception handlers

Handlers in the same body are labels. A throw whose handler is in this frame
branches to it with the exception in `X0` and the expression stack reset per
JVMS §2.10. Leaving compiled code per caught exception is a tier-1
transitional behaviour, not a tier-2 one.

---

## 9. Code cache, publication and platform

### 9.1 Allocation

- Segments of at most 128 MiB, reserved once; methods are slab-allocated
  inside them. No per-method `mmap`.
- Publication is batched: one protection change (Linux, Windows) or one write
  scope (macOS) per batch, not per method.
- W^X steady state: published code pages sit at RX (`MAP_JIT` execute mode on
  macOS). The sole narrow exception is the verified-entry withdrawal of
  decision 4 (`platform::make_code_patchable` under the code-cache mutation
  lock), which briefly adds write permission while keeping execute permission on
  that body's span so concurrent threads in the page never fault on RX→RW,
  flushes the tail stub (`DC CVAU` + `DSB ISH` + `IC IVAU` + `DSB ISH` + `ISB`)
  before storing `B #imm26` at `base`, and restores RX immediately via
  `make_executable` (whose TLB shootdown serializes remote instruction streams).
  Dual mapping (RW alias + RX view) remains permitted where strict OS policies
  disallow RWX and must keep the RW alias out of reach of generated code.

### 9.2 Calls and branches

- Within a segment: `BL`/`B` direct.
- Across segments, to helpers and to targets that change: `BLR` through a
  register loaded from a data cell or the helper table. Veneers are never
  emitted by hand.

### 9.3 Publication sequence

Writer: write bytes under `JitWriteScope` → OS i-cache flush → permission flip
(or close write scope) → bump the code-stream epoch → publish the entry
pointer with release semantics. Reader: acquire the entry pointer → `ISB` once
per thread per epoch (`validate_code_ptr`) → branch. The epoch must move after
the bytes exist and before the entry is observable.

### 9.4 Platform matrix

| | Linux | macOS | Windows |
|---|---|---|---|
| code memory | `mmap` RW → `mprotect` RX, batched | `MAP_JIT` + `pthread_jit_write_protect_np` via `JitWriteScope`; needs `allow-jit` entitlement | `VirtualAlloc` RW → `VirtualProtect` RX, batched |
| i-cache flush | `__clear_cache` | `sys_icache_invalidate` | `FlushInstructionCache` |
| `X18` | free in the ABI, still reserved here | reserved | TEB, reserved |
| unwind info for JIT code | not required; frame records suffice | not required; frame records suffice | register function tables (`RtlAddGrowableFunctionTable`) so SEH and debuggers can unwind through compiled frames |
| PAC / BTI | JIT pages are not mapped `PROT_BTI`; walkers strip PAC | walkers strip PAC | walkers strip PAC |
| fault → recovery | `SIGSEGV` handler, `pc` redirect | Mach/`SIGBUS`+`SIGSEGV`, `pc` redirect | vectored handler, `Pc` redirect |

### 9.5 CPU features

Detected from the OS at VM start (LSE, LSE2, RCpc `LDAPR`, CRC32, AES, SHA,
`DC ZVA` block size and its prohibit bit, FP16, dot product). Frozen per VM;
recorded in each artifact and in any persisted code cache entry, which is
rejected on mismatch. Baseline requirement: ARMv8.0-A with NEON. Every
feature-gated lowering has a baseline fallback that is tested.

---

## 10. Backend boundary and doors

- The VM sees a `Backend` capability API: compile entry, compile OSR, entry
  stub, OSR trampoline, poll stub, walker hooks, feature set. Doors in
  `jit_bridge.rs`/`interpreter.rs` call it; they contain no
  `cfg!(target_arch)` gate.
- A missing capability returns `Unsupported(reason)`, which is recorded once
  and never retried as transient. A refusal from a lowering is permanent for
  that method and tier and prints its reason under `CRATONVM_DBG_JITC`.
- **Two-tier IR progression (`is_a64_c1_body` → `is_c2_ir_body`).** On AArch64,
  `!optimize` (`CompilationTier::C1`) compiles own-body IR through
  `ir_optimize::optimize_c1_fast` (scalar/branch cleanup without loop unrolling,
  loop retirement, or strip-mining so C1 compile cost stays small and loop
  back-edge counters fire 1:1) and `a64_ir_lower` without bytecode splicing or
  iterative post-inlining escape analysis, stamping `is_a64_c1_body = true`
  (`used_ir_backend = true` for IR frame, oop-map, and deoptimization layout),
  recording the exact count of statically bound calls still reaching generic
  dispatch (`a64_c1_unbound_statics` so `ir_bound_site_ic`, cycle-cell, and
  thin-helper bindings never trigger duplicate C1 recompiles), arming
  `IcProfileSeedSite` on non-cold virtual sites so straight-line C1 delegators
  record receiver observations before C2 promotion, and arming
  `JitEntryCounter` invocation + loop-header back-edge trips at
  `self_entry_label`. Inline 1-D reference-array `aastore` fast paths accept
  `comp_cid == 0` (`new Object[n]`) directly and scan the element class's
  published `SupersDisplay` primary-superclass and interface tables before
  falling back to `jit_aastore`. When a C1 body crosses the C2 hotness
  threshold, `CompilationTier::C2` (`optimize = true`) recompiles with full
  transitive splicing and iterative escape analysis (`is_c2_ir_body() == true`)
  and redirects baked callers through the verified entry stub and bidirectional
  context-mismatch tail thunks (`emit_context_restaging_thunk_aarch64` /
  `emit_context_dropping_thunk_aarch64`).
- **OSR** (§10) publishes `osr_pc_to_native`, local locations and frame
  size from the same metadata writer as entry compiles. Entry is allowed only
  at loop headers with an empty expression stack. The trampoline carries the
  dead-local mask verbatim: seeding a dead local can clobber the live owner of
  a shared register.
- Flags are declared in `types/src/flags.rs`, read through `VmConfig`/the
  per-VM flag block, and named `CRATONVM_JIT_A64_*`. The backend selector stays
  `CRATONVM_JIT=arm64` until AArch64 is the default on AArch64 hosts.

---

## 11. Verification gates

A phase is done only when its gates pass. QEMU is trusted for encoding and
control flow, never for memory ordering, timing, errata or self-modifying code.

| Gate | What it proves | Where |
|---|---|---|
| Encoder golden vectors generated by an external assembler (`llvm-mc`), checked in with the generator command | every encoder form and every macro expansion | `jit-aarch64` tests, any host |
| MIR verifier + disassembly self-check on every compiled method | §4.3 invariants | debug and CI builds |
| Execution tests that compile, publish and call bodies | semantics, calls, stubs, polls | QEMU job (`aarch64-jit.yml`) |
| Native AArch64 CI: Linux (`ubuntu-24.04-arm` or equivalent), macOS (`macos-14`), Windows on ARM | the backend runs on hardware | required for any "runs" claim |
| Frame-walk self-check before publication + `CRATONVM_DBG_VERIFY_OOP_MAPS` on, under `GC_STRESS` | maps are readable, not just published | native CI |
| jcstress (JMM-relevant subset) and litmus tests for publication/IC cells | §7 and §9.3 on real weak hardware | native CI, multi-core |
| Differential harness (`docs/testing/jit-differential.md`) against HotSpot 25 AArch64, both modes | Java-visible equality | native CI |
| Stress modes: deopt-every-trap, poll-every-backedge, forced long branches, forced literal-pool spill | rarely-taken paths are exercised | CI |
| Op-cost rows (`instructions:u`) against HotSpot 25 on the same AArch64 host | performance claims | native perf host |

---

## 12. Delivery phases

Each phase leaves the tree shippable; AArch64 stays opt-in until phase 1
exits.

| Phase | Content | Exit criteria |
|---|---|---|
| **0. Foundations** | `TargetRegs`; `A64Masm` with addressing selector, branch relaxation and literal pools; thread register + entry stub; the single call emitter; frame anchor; PC→scope table; `Backend` capability API; remove the x86-only OSR and eager doors; tier 1 re-hosted on these without changing its lowerings. | tier-1 suite green on QEMU and on native Linux; no `cfg!(target_arch)` door left; oop-map oracle clean under `GC_STRESS`; OSR entries reached on a loop workload. |
| **1. Tier-1 parity** | data-cell inline caches, direct calls, inline TLAB with `DMB ISHST`, inline field access with known layout, type-check fast paths, monitor fast path (LSE / LL-SC), polls on by default, local exception handlers. | differential harness clean on Linux, macOS, Windows ARM; jcstress subset clean; tier-1 op-cost rows recorded against HotSpot. |
| **2. Optimizing tier** | target-neutral LIR from the scheduled IR graph; AArch64 isel table; shared linear scan on `TargetRegs`; register-bank oop maps and the poll save area; deopt state at deopt points; barrier fast paths with non-safepointing stubs. | no veto list; tier 2 not slower than tier 1 on any op-cost row; deopt stress clean; differential clean. |
| **3. Speculation and vectors** | speculative inlining with uncommon traps; IR vectorizer emitting NEON; intrinsics (string, `arraycopy`, CRC32, AES/SHA) gated on §9.5 features. | per-feature fallback tests; op-cost rows within the budget file's ceilings. |


**Phase 0 status on `dev`.** Each row names the evidence, so a reviewer can
check it.

| Item | State | Evidence / what is missing |
|---|---|---|
| `TargetRegs` | done | `jit/src/a64_masm/mod.rs`; tier 2 uses it, and tier 1 `Arm64EntryConvention::CALLEE_SAVED` (`aarch64_backend/arm64_register.rs`) restricts allocatable callee-saved GPRs to `X19`–`X26`, reserving `X27`/`X28`. |
| `A64Masm` (addressing, relaxation, literal pools) | done, both tiers | `a64_masm/tests.rs`; tier 1 encodes through it (next row). |
| Thread register + entry stub | tier 2 only | `X28` pinned in `a64_ir_lower`. |
| Single call emitter | done per tier | Tier 2: `emit_*_call_with_oop_map` in `a64_ir_lower/mod.rs`. Tier 1: `Arm64CodeBuffer::emit_call_ip0`, held to one site by `jit/tests/aarch64_backend_one_call_emitter_ratchet.rs`. The two are not yet one emitter. |
| Frame anchor | tier 1 and 2 | Both tiers write paired `TopFrameMirror { top_rbp, top_cm_id }` (`STP`) in the prologue and republish after nested calls (`helpers.frame_record` on tier 1, `[X28, #jit_top_fp_slot_offset_in_thread]` on tier 2). |
| PC→scope table | tier 2 only | Tier 2 publishes `deopt_points` sorted by native offset. Tier 1 still stamps the throw bci at run time (`emit_stamp_throw_bci`), the failure §2.1 records. **Not replaced in this change, deliberately:** tier-1 bodies return the `i64::MIN` sentinel and the *interpreter's* JIT-return drain (VM side, shared with x64) then routes the pending exception by bci after the compiled frame is gone. A table lookup needs the throwing PC at that point, so the sentinel edge would have to record a PC (or the drain would have to walk the frame), and the drain would change for both tiers. That is unverifiable without native or QEMU execution of throwing methods with handlers. Next step: tier-1 throw stubs pass their own return PC (`ADR`) to a drain that resolves it through a tier-1 `pc_to_bci` table, then `emit_stamp_throw_bci` is deleted. |
| `Backend` capability API | minimal | `cratonvm_jit::BACKEND_CAPS`. Refusals are not yet recorded once or printed under `CRATONVM_DBG_JITC`. |
| No x86-only OSR / eager door | done | OSR: `arch_supports_optimizing_osr`; doors: `vm/tests/jit_doors_no_arch_cfg_ratchet.rs` holds the door files at zero `cfg!(target_arch)`. |
| Tier 1 re-hosted on `A64Masm` | done on x86 host; **bytes unexecuted** | `emit_machine_code_inner` (`aarch64_backend/to_fpreg.rs`) builds an `A64Masm`: labels, branches (now relaxed, see `emit_machine_code_relaxes_out_of_range_conditional_branch`), switches, literal pool, pseudo-op offsets (`PcMarker`), loads/stores and immediates through the addressing selector, ordered accesses and fences by intent, and the machine verifier at `finish`. Plain ALU/FP forms still come from `Aarch64Emitter` via `A64Masm::emit_encoded`. Behaviour changes: a far access with IP0 as base or value is encoded through IP1 (was refused); an out-of-range `STP` offset becomes two stores; a 3-4 halfword `MovImm` is an `LDR` from the pool after the code; `Brk` and any `X18` word refuse the method. 273 `a64_`/`aarch64_backend` tests pass on the x86 host; the emitted bytes have not been run on AArch64. `finish` is given no oop maps and a zero frame size, so the verifier's map-slot check is not yet applied to tier 1. |
| Tier-1 suite green on QEMU and native Linux | **open** | QEMU job exists; the native job was extended but has not run. |
| Oop-map oracle clean under `GC_STRESS` | **open** | Needs a native AArch64 run. |
| OSR entries reached on a loop workload | **open** | Needs a native AArch64 run. |

---

## 13. Checklist for every AArch64 change

- [ ] No new emitter, frame layout, call sequence or metadata writer outside
      the shared machine layer (decision 1).
- [ ] No optimization added under `aarch64_backend/` or the AArch64 isel
      (decision 2).
- [ ] No code patched after publication; new mutable state is a data cell read
      with acquire or address dependency (decision 4).
- [ ] Every new call goes through the call emitter with the correct safepoint
      class (decision 5, §5.4).
- [ ] Every ordered access uses a §7 mapping by name; any Rust helper on the
      other side uses the matching atomic ordering.
- [ ] No `X18`; no `IP0`/`IP1` across a call; `SP` 16-aligned at calls.
- [ ] No `cfg!(target_arch)` in VM doors; refusals are permanent and named.
- [ ] No process global; flags declared and read per VM.
- [ ] Encoder changes carry external-assembler golden vectors.
- [ ] Claims about memory ordering, performance or "runs" cite native
      hardware results, not QEMU.
