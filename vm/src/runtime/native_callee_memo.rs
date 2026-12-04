// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! The resolved-handle form of a native->Java callback.
//!
//! # The question this answers
//!
//! `NativeContext::invoke_virtual(receiver, "someMethod", "()V", &[])` is how a
//! registered native calls back into Java, and ~2 500 stubs use it. Every one
//! of those calls resolves the callee BY NAME, on every call:
//!
//!  * `NativeContextImpl::invoke_virtual` takes the class-manager read lock and
//!    `to_string()`s the receiver's class name — a lock and a heap allocation;
//!  * `invoke_or_native` hashes the `(class, method, descriptor)` triple
//!    against the native slot table (`find_with_kind`), and on a miss runs the
//!    cold descriptor-quirk rewrite;
//!  * it then takes the class-manager read lock twice more (the JVMTI-redefine
//!    probe, which itself runs `find_method_recursive`, and the receiver /
//!    `class_store` lookup at the tail);
//!  * `invoke_on_class_shared_inner` resolves the method by name AGAIN,
//!    `to_string()`s the class name AGAIN, and walks a long `check_override`
//!    chain before reaching `interpreter::execute`.
//!
//! `completablefuture-composition-is-20x-and-5-percent-compiled-CLOSED-20260902.md`
//! §3 measured exactly ONE instance of this. `CompletableFuture.complete`'s
//! `postComplete()` callback produced 100 008 missed registry lookups in 40 000
//! chains — 76 % of every missed lookup on the workload — and routing that one
//! call through `invoke_virtual_bytecode_only` was **1.154x of the whole
//! benchmark**. That fix works because a human knows `postComplete` is
//! bytecode. This module is the general form: the VM DISCOVERS it, once, per
//! `(receiver class, method, descriptor)`.
//!
//! # Why a witness, and not a classifier
//!
//! The obvious implementation is a predicate — "is this triple plain
//! bytecode?" — evaluated ahead of the dispatch. It is also unimplementable:
//! `invoke_or_native` and `invoke_on_class_shared_inner` between them carry
//! more than thirty special arms (signature-polymorphic names, dynamic and
//! annotation proxies, the `ClassLoader` bridges, the Spring Boot loader
//! classes, the `SyntheticStub`/real-bytecode yield, the JVMTI-redefine shadow
//! drop, the FFM interface overrides, …), and a predicate that has to agree
//! with all of them is a second copy of the resolver that will drift from the
//! first. `AGENTS.md` names that shape directly: "do not add another
//! hard-coded class-name allow-list. Several already exist, in disagreeing
//! copies."
//!
//! So nothing here predicts. [`arm`] marks the dispatch as a candidate,
//! [`note_plain_bytecode_tail`] fires at the ONE site that is the ordinary
//! tail — the `interpreter::execute` call at the bottom of
//! `invoke_on_class_shared_inner` — and a memo is filled only if the dispatch
//! actually arrived there. Every special arm returns before it, so every
//! special arm is refused by construction, including ones added later that
//! this file has never heard of.
//!
//! # What invalidates a memo
//!
//! The fast path replays `interpreter::execute(declaring_class_id, name, desc)`,
//! so a memo is wrong exactly when the ordinary tail would no longer be
//! reached, or would be reached with a different declaring class. Every input
//! to that decision is covered:
//!
//! | input | guard |
//! |---|---|
//! | a native registered for the triple after the fill | `NativeMethodRegistry::generation()` |
//! | a second loader defining the receiver's class name | the VM's class store's `class_definition_epoch` (its `StoreEpochs` slot; process-wide before wave 21) |
//! | a synthetic stub promoted to real bytecode in place | `class_origin_epoch()` |
//! | an agent redefining a class in place | `class_redefinition_count()` (until wave 18: refused outright once [`any_class_redefined`](crate::classloading::any_class_redefined); `SURVIVES_REDEFINITION`) |
//! | the receiver being a different class | the `ClassId` is part of the key |
//! | a second VM in the same process | `SharedVm::vm_identity` (never reused) is part of the key |
//!
//! Under `CRATONVM_NATIVE_CALLBACK_MEMO_EDGE_EPOCH` (default off; interpreter
//! round i4 wave 94, lane L7), only `class_origin_in_place_epoch()` is retained
//! from the class-store epochs. A callback is keyed by the exact receiver
//! `ClassId`: adding a class, or defining the same name in another loader,
//! cannot change that receiver's method hierarchy or dispatch. In-place
//! changes remain covered by the origin and redefinition generations. The
//! global name, hierarchy and resolution epochs can move during unrelated
//! class loads, so they are deliberately not part of this receiver-specific
//! stamp.
//!
//! `ClassId`s are dense and never reused, and lambda-proxy ids come from a
//! reserved high range (`LAMBDA_PROXY_ID_BASE`), so an id that was an ordinary
//! class when the memo was filled cannot become a proxy afterwards.
//!
//! # Why the table is thread-local
//!
//! Natives run on the mutator thread that entered them, so a per-thread table
//! needs no synchronisation at all — which matters, because the thing being
//! removed IS lock traffic. A shared table would reintroduce, on the same hot
//! path, the contention the memo exists to delete. The cost is that each
//! thread warms its own entries; on any workload where this matters that is a
//! handful of fills against millions of hits.
//!
//! # Why the key is verified by CONTENT
//!
//! The slot index is computed from the receiver id and a few bytes of the two
//! names — cheap, and deliberately NOT a hash of all three strings, which is
//! the cost being removed. The entry then compares the full `method_name` and
//! `descriptor`. Pointer identity would be cheaper still and is not sound: a
//! caller may pass a `&String` whose buffer was freed and reallocated at the
//! same address with the same length, and a wrong hit here runs a method on
//! the wrong declaring class. `native_id.rs`'s module header records the
//! `class_manager` defect of exactly that shape ("Round 4 audit fix (CRIT)");
//! this module does not repeat it.
//!
//! # Switch
//!
//! `CRATONVM_NATIVE_CALLBACK_MEMO=0` disables it, so the mechanism can be
//! priced in ONE binary. `CRATONVM_DBG_CALLBACK_MEMO=1` prints the engagement
//! census at exit — probes, hits, fills and the distinct triples memoised.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::classloading::ClassId;

/// Direct-mapped slots per thread. 256 short entries is ~16 KiB of `Box<str>`
/// in the worst case and covers every distinct callback triple any workload
/// measured here produces; a collision evicts, which degrades to the
/// pre-memo behaviour rather than to a wrong answer.
const SLOTS: usize = 256;

/// Kill switch (interpreter round i1 wave 18, lane L4). `true`: a redefinition
/// retires the memo through [`Stamp`]'s `redefinitions`. `false`: the
/// historical latch — `NativeContextImpl::invoke_virtual` neither consults nor
/// fills the memo for the rest of the process after the first redefinition of
/// any class.
pub(crate) const SURVIVES_REDEFINITION: bool = true;

/// The revalidation stamp. See the table in the module header: every entry is
/// one thing that can make a filled memo describe a dispatch that would no
/// longer happen.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    /// `NativeMethodRegistry::generation()` — a new native slot was appended.
    native_generation: u32,
    /// The VM's class store's `class_definition_epoch` (its `StoreEpochs`
    /// slot) — some name now resolves to another id. The store's own copy,
    /// so another VM's class definitions do not retire this VM's entries
    /// (interpreter round i1 wave 21, lane L5); every fill and probe of an
    /// entry reads it for the VM that `vm` below names.
    ///
    /// Under `CRATONVM_NATIVE_CALLBACK_MEMO_EDGE_EPOCH`
    /// (`VmConfig::native_callback_memo_edge_epoch`; interpreter round i4
    /// wave 94, lane L7) this is zero. A new class or another loader's mapping
    /// for the same name cannot change dispatch for the exact receiver
    /// `ClassId` in the key.
    class_definition: u64,
    /// `class_origin_epoch()` — some class's provenance changed in place.
    /// (It also moves on every definition: the define paths install a new
    /// class's provenance through the same counter.) Under
    /// `CRATONVM_NATIVE_CALLBACK_MEMO_EDGE_EPOCH`:
    /// `class_origin_in_place_epoch()`, which does not.
    class_origin: u64,
    /// Kept in the stamp layout for the conservative default arm. The
    /// receiver-specific edge-epoch arm leaves this at zero: a new class
    /// cannot rewrite an already-defined receiver's superclass or interfaces,
    /// and in-place redefinition is covered separately.
    hierarchy_edges: u64,
    /// The VM resolution epoch covers global name-resolution caches, not
    /// dispatch from this exact receiver `ClassId`; it is zero in both arms.
    resolution: u64,
    /// The `SharedVm` this memo was taken against (`SharedVm::vm_identity`). A
    /// test binary that builds two VMs on one thread must not redeem the first
    /// one's `ClassId`s against the second's class store. Not the `SharedVm`
    /// ADDRESS: a VM dropped and the next one built in the same place (the
    /// next unit test on a harness thread, numbering its classes from 0 again)
    /// shared it, and redeemed the first VM's answers.
    vm: usize,
    /// `class_redefinition_count()` — a class was redefined in place. A
    /// redefinition only ever makes a registered native YIELD to bytecode (the
    /// redefine-shadow suppression is monotone per class, and a memo only
    /// ever records a bytecode tail), so an answer stays right across one;
    /// that is also what covers a fill whose dispatch straddled a
    /// redefinition (the stamp is taken at the fill). The stamp retires the
    /// entries filled before it regardless (interpreter round i1 wave 18,
    /// lane L4).
    redefinitions: u64,
}

struct Entry {
    receiver_class: u32,
    /// `Some(first-argument key)` for a STATIC entry ([`fill_static`]):
    /// `receiver_class` is then the OWNER class. Never redeemed by [`lookup`].
    /// For a `NativeContext::invoke` entry ([`fill_invoke`]) the first
    /// argument's key, with `receiver_class` 0.
    static_key: Option<u32>,
    /// `Some(the named class)` for a `NativeContext::invoke` entry
    /// ([`fill_invoke`]), compared in full; redeemed only by
    /// [`lookup_invoke`], which redeems nothing else.
    invoke_class: Option<Box<str>>,
    /// Owned copies, compared in full on every probe — see the module header.
    method_name: Box<str>,
    descriptor: Box<str>,
    stamp: Stamp,
    /// The class whose bytecode the ordinary tail actually ran.
    declaring_class: u32,
}

/// What [`arm`] recorded about the dispatch in flight, and what the tail wrote
/// back into it.
#[derive(Clone, Copy)]
enum Witness {
    /// No dispatch in flight is a fill candidate.
    Idle,
    /// A candidate is in flight. The three fields identify it so that a
    /// NESTED arrival at the tail — a `<clinit>` driven by
    /// `ensure_class_initialized_shared`, say — cannot claim this witness.
    Armed {
        receiver_class: u32,
        /// `Some(first-argument key)` for a STATIC candidate ([`arm_static`]):
        /// `receiver_class` is then the OWNER class, and only
        /// [`note_plain_static_tail`] may claim the witness.
        static_key: Option<u32>,
        name_ptr: usize,
        name_len: usize,
        desc_ptr: usize,
        desc_len: usize,
        /// [`NATIVE_DEPTH`] when the candidate was armed. The candidate's own
        /// tail is reached at the same depth — no registered native runs
        /// between `invoke_or_native` and the ordinary tail — so a tail
        /// arriving deeper is a nested callback's, however identical its
        /// receiver and string literals are.
        native_depth: u32,
        /// The Java frame depth (`thread.frames.len()`) when the candidate was
        /// armed. Nothing between the arm and the candidate's own tail leaves a
        /// frame pushed, so a tail reached from inside Java code that ran in
        /// between (a `<clinit>`, a callback body the dispatch ran, the
        /// interpreter's exotic-invoke fallback) arrives deeper — even when no
        /// native separates it from the arm and it passes the same interned
        /// name `Arc`s the outer call did.
        frame_depth: usize,
    },
    /// A `NativeContext::invoke` candidate ([`arm_invoke`]): the call named
    /// `owner` and its first argument's key is `first_key`. Claimed by the
    /// instance tail when the tail's receiver class is `first_key`, and by the
    /// static tail for this owner and key ([`note_plain_bytecode_tail`],
    /// [`note_plain_static_tail`]); the other fields as in `Armed`.
    ArmedInvoke {
        owner: u32,
        first_key: u32,
        name_ptr: usize,
        name_len: usize,
        desc_ptr: usize,
        desc_len: usize,
        native_depth: u32,
        frame_depth: usize,
    },
    /// The candidate reached the ordinary tail, on this declaring class.
    Reached { declaring_class: u32 },
}

thread_local! {
    static TABLE: RefCell<Vec<Option<Entry>>> = RefCell::new(Vec::new());
    static WITNESS: Cell<Witness> = const { Cell::new(Witness::Idle) };
    /// How many registered natives are running on this thread right now —
    /// maintained by [`enter_native`] around `safe_native_call`'s funnel.
    static NATIVE_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// One registered native running on this thread; see [`enter_native`].
pub struct NativeFrameGuard(());

impl Drop for NativeFrameGuard {
    #[inline]
    fn drop(&mut self) {
        NATIVE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Count a registered native as running until the guard drops. Called from
/// the one native-dispatch funnel (`vm_exec::safe_native_call_impl`).
///
/// The count is what lets [`note_plain_bytecode_tail`] tell the armed
/// dispatch's own tail from a NESTED one with the same receiver and the same
/// string literals: a special arm that answers the outer call with a native,
/// whose body calls back on the same receiver by a route that does not arm
/// its own witness (`invoke_on_class_shared` straight from a native), used to
/// reach the ordinary tail and claim the outer candidate — filling a memo for
/// a dispatch that never ran bytecode. That callback runs one native deeper.
#[inline]
#[must_use = "the depth is decremented when the guard drops"]
pub fn enter_native() -> NativeFrameGuard {
    NATIVE_DEPTH.with(|d| d.set(d.get().wrapping_add(1)));
    NativeFrameGuard(())
}

/// Would a virtual thread that yields now discard a Rust frame's post-call
/// work? (Interpreter round i1 wave 26, lane L4; page
/// `docs/feature-designs/real-jdk-mode.md`.)
///
/// A continuation is the thread's Java frames and nothing else: a yield
/// unwinds every Rust frame between the yielding native and the carrier, and
/// the remount runs the Java frames only. So a native that re-entered Java --
/// `MethodHandle.invoke` / `invokeExact`, a reflection native, anything that
/// reaches Java through `NativeContext::invoke_*` -- and is below the yielding
/// native on this stack would lose whatever it does after the call (the
/// method-handle natives' return conversion: a `void` target answered no
/// value into a frame promised an `Object`). HotSpot pins such a continuation:
/// the virtual thread blocks its carrier instead of unmounting.
///
/// The yielding native itself is one registered native ([`NATIVE_DEPTH`] 1,
/// counted by the funnel it was called through); a second one is a native
/// that re-entered Java. A mount starts at depth 0 (both mount paths --
/// `vm_exec::resume_virtual_continuation` on a carrier and a virtual thread's
/// first run on its spawned OS thread -- are Rust, not a native), so the
/// depth needs no per-mount baseline. Two counts kept in
/// `cratonvm_native_api::continuation_pin` refine it: a pin held by a
/// non-native Rust door with post-call work of its own ([`pin_continuation`])
/// pins, and a method-handle native that declared itself TRANSPARENT for its
/// nested call (its only post-call work is handing a reference back
/// unchanged; HotSpot has no native frame there) is not counted. Read by the
/// yield decisions (`vt_park_for`, `vt_sleep_for`, `vt_wait_on_key`,
/// `vt_pin_count`); never on a per-call path.
pub fn continuation_pinned_by_native() -> bool {
    use cratonvm_native_api::continuation_pin;
    NATIVE_DEPTH
        .with(Cell::get)
        .saturating_sub(continuation_pin::transparent_natives())
        > 1
        || continuation_pin::pins() > 0
}

/// [`continuation_pinned_by_native`] for a yield that no native issues -- a
/// contended `monitorenter` unmounting (`CRATONVM_VTHREAD_MONITOR_UNMOUNT`,
/// interpreter round i4 wave 87, lane L6): ANY counted native on this stack
/// pins, as does a pin held by a Rust door.
pub fn continuation_has_native_frame() -> bool {
    use cratonvm_native_api::continuation_pin;
    NATIVE_DEPTH
        .with(Cell::get)
        .saturating_sub(continuation_pin::transparent_natives())
        > 0
        || continuation_pin::pins() > 0
}

/// Pin this thread's continuation until the guard drops: a virtual thread
/// that parks or sleeps meanwhile blocks its carrier instead of unmounting
/// ([`continuation_pinned_by_native`]). For a Rust door that runs Java in a
/// nested call and still has work to do when it returns -- the lambda door's
/// constructor reference, whose `<init>` returns `void` while the door owes
/// its caller the new object. The guard drops on every exit, a yield's
/// unwinding included.
#[inline]
pub fn pin_continuation() -> cratonvm_native_api::continuation_pin::PinGuard {
    cratonvm_native_api::continuation_pin::pin()
}

/// This OS thread's native-frame state, set aside for a JDK continuation slice
/// run on its CARRIER's own OS thread and put back by [`Self::restore`]
/// (interpreter round i6 wave 130, lane L6, `CRATONVM_VTHREAD_SLICE_ON_CARRIER`;
/// `jdk_continuation::CarrierSliceScope`).
///
/// [`continuation_pinned_by_native`] assumes "a mount starts at depth 0". A
/// runner's does; a slice on the carrier starts inside the carrier's own
/// `Continuation.enterSpecial` native, so [`NATIVE_DEPTH`] read 1 there and
/// every park (`wait0` / `park` -> depth 2) and every contended `monitorenter`
/// (any depth > 0) of the slice pinned: the battery's DIFFs and hangs of
/// wave 121. The witnesses go aside too: an armed carrier witness compares
/// [`NATIVE_DEPTH`] and the frame depth, both of which a slice tail can match
/// once the depth reads 0 again; and a slice that yields past an `arm` with no
/// `disarm` must not leave its witness behind for the carrier.
pub(crate) struct SliceNativeBase {
    native_depth: u32,
    witness: Witness,
    poly_witness: PolyWitness,
}

impl SliceNativeBase {
    /// Zero the native depth and idle both witnesses; the carrier's values
    /// are kept for [`Self::restore`].
    pub(crate) fn enter() -> Self {
        Self {
            native_depth: NATIVE_DEPTH.with(|d| d.replace(0)),
            witness: WITNESS.with(|w| w.replace(Witness::Idle)),
            poly_witness: POLY_WITNESS.with(|w| w.replace(PolyWitness::Idle)),
        }
    }

    /// Put the carrier's values back (the slice's own guards are all dropped
    /// by now: it returned, threw, or yielded through them).
    pub(crate) fn restore(self) {
        NATIVE_DEPTH.with(|d| d.set(self.native_depth));
        WITNESS.with(|w| w.set(self.witness));
        POLY_WITNESS.with(|w| w.set(self.poly_witness));
    }
}

/// Engagement counters. Indices are [`PROBE`], [`HIT`], [`FILL`], [`EVICT`].
static COUNTS: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
const PROBE: usize = 0;
const HIT: usize = 1;
const FILL: usize = 2;
const EVICT: usize = 3;

#[inline]
fn bump(kind: usize) {
    if crate::runtime::interp_census::callback_memo_enabled() {
        COUNTS[kind].fetch_add(1, Ordering::Relaxed);
    }
}

/// Slot index. Cheap on purpose: the receiver id, the two lengths and four
/// sampled bytes. Hashing all three strings is the cost this module removes,
/// and `completablefuture-composition-is-20x-and-5-percent-compiled-CLOSED-20260902.md`
/// §3 already priced "shave the hash instead of removing it" at 0.995x.
#[inline]
fn slot(receiver_class: u32, method_name: &str, descriptor: &str) -> usize {
    let n = method_name.as_bytes();
    let d = descriptor.as_bytes();
    let mut h = (receiver_class as usize).wrapping_mul(0x9E37_79B9);
    h ^= n.len().wrapping_shl(3) ^ d.len().wrapping_shl(11);
    if let Some(b) = n.first() {
        h ^= (*b as usize) << 5;
    }
    if let Some(b) = n.last() {
        h ^= (*b as usize) << 13;
    }
    if let Some(b) = d.last() {
        h ^= (*b as usize) << 19;
    }
    (h ^ (h >> 9)) & (SLOTS - 1)
}

#[inline]
fn stamp(shared: &crate::vm::SharedVm) -> Stamp {
    let epochs = cratonvm_classloading::store_epochs(shared.jit.class_layout_domain);
    if shared.config.native_callback_memo_edge_epoch {
        // See `Stamp::class_definition` (interpreter round i4 wave 94, lane
        // L7; `i92-L7-selection-and-callback-memos-need-a-hierarchy-edge-epoch`).
        return Stamp {
            native_generation: shared.natives.native_methods.generation(),
            class_definition: 0,
            class_origin: epochs.class_origin_in_place_epoch(),
            hierarchy_edges: 0,
            resolution: 0,
            vm: shared.vm_identity,
            redefinitions: crate::classloading::class_redefinition_count(),
        };
    }
    Stamp {
        native_generation: shared.natives.native_methods.generation(),
        class_definition: epochs.class_definition_epoch(),
        class_origin: cratonvm_classloading::class_origin_epoch(),
        hierarchy_edges: 0,
        resolution: 0,
        vm: shared.vm_identity,
        redefinitions: crate::classloading::class_redefinition_count(),
    }
}

/// The memoised declaring class for this callback, if one is valid.
///
/// A `Some` answer means: the last time this exact `(VM, receiver class,
/// method, descriptor)` was dispatched through `NativeContextImpl::invoke_virtual`
/// it reached the ordinary bytecode tail on this declaring class, and nothing
/// that could change that has happened since.
#[inline]
pub fn lookup(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
    method_name: &str,
    descriptor: &str,
) -> Option<ClassId> {
    bump(PROBE);
    let receiver_class = receiver_class.as_u32();
    let want = stamp(shared);
    let idx = slot(receiver_class, method_name, descriptor);
    let hit = TABLE.with(|t| {
        let table = t.borrow();
        let entry = table.get(idx)?.as_ref()?;
        (entry.receiver_class == receiver_class
            && entry.static_key.is_none()
            && entry.invoke_class.is_none()
            && entry.stamp == want
            && &*entry.method_name == method_name
            && &*entry.descriptor == descriptor)
            .then_some(entry.declaring_class)
    })?;
    bump(HIT);
    Some(ClassId::new(hit))
}

/// Mark the dispatch about to run as a fill candidate, returning the previous
/// witness for the caller to restore.
///
/// Saved and restored rather than simply overwritten because the dispatch can
/// re-enter: a class initialiser, a lambda body, or a nested native callback
/// runs between this call and the tail. The restore is what keeps the outer
/// candidate alive across them.
///
/// `frame_depth` is the calling thread's `frames.len()`; the tail must report
/// the same depth to claim the witness (see `Witness::Armed::frame_depth`).
#[inline]
#[must_use = "the previous witness must be restored by `disarm`"]
pub fn arm(
    receiver_class: ClassId,
    method_name: &str,
    descriptor: &str,
    frame_depth: usize,
) -> WitnessSave {
    let previous = WITNESS.with(|w| {
        w.replace(Witness::Armed {
            receiver_class: receiver_class.as_u32(),
            static_key: None,
            name_ptr: method_name.as_ptr() as usize,
            name_len: method_name.len(),
            desc_ptr: descriptor.as_ptr() as usize,
            desc_len: descriptor.len(),
            native_depth: NATIVE_DEPTH.with(Cell::get),
            frame_depth,
        })
    });
    WitnessSave(previous)
}

/// The witness [`arm`] displaced. Opaque so it cannot be forged.
pub struct WitnessSave(Witness);

/// Restore the displaced witness and report whether the armed dispatch reached
/// the ordinary tail.
#[inline]
pub fn disarm(save: WitnessSave) -> Option<ClassId> {
    let outcome = WITNESS.with(|w| w.replace(save.0));
    match outcome {
        Witness::Reached { declaring_class } => Some(ClassId::new(declaring_class)),
        _ => None,
    }
}

/// Called from the ONE ordinary-tail site — the `interpreter::execute` at the
/// bottom of `invoke_on_class_shared_inner`, reached only when no override,
/// no proxy and no special arm applied.
///
/// `is_plain` is the tail's own two facts about the callee: it is neither
/// `ACC_NATIVE` nor `ACC_SYNCHRONIZED`. A synchronized callee's monitor is
/// taken by that function's `_sync_guard`, which the fast path does not have,
/// so those are never memoised.
///
/// The identity check is why a nested arrival cannot steal the witness: a
/// `<clinit>` driven from inside this dispatch reaches the same tail with a
/// different name, and a nested native callback armed its own witness before
/// getting here.
///
/// # The receiver is part of the identity
///
/// The name and descriptor are compared BY ADDRESS, and a native's string
/// literals are deduplicated: `native_hs_equals` calls `other.size()` and the
/// `size` native it lands on calls `backing.size()`, with the SAME `"size"` /
/// `"()I"` constants at the SAME addresses. When that inner call reaches the
/// tail by a route that does not arm its own witness, it matched the OUTER
/// candidate's strings and claimed it, and the outer dispatch filled
/// `(LinkedHashSet, size, ()I) -> HashMap` -- a memo that then ran
/// `HashMap.size` bytecode on a one-slot `LinkedHashSet` for every later call
/// (`zgc real: field index OOB index=4 num_slots=1`), so a `HashSet`'s
/// `equals` answered false. MEASURED 2026-09-18 under `--real-jdk`
/// (`ProfilesTests.sensibleEquals`, and a two-line reproducer: a class whose
/// `equals` is `o instanceof PP that && ex.equals(that.ex)` over two
/// `LinkedHashSet`s answers true the first time and false ever after). The
/// tail's receiver has to be the armed dispatch's receiver, so `receiver_class`
/// is the class of the tail's own receiver (`None` for a static callee or a
/// null receiver, which never matches).
///
/// # So is the Java frame depth
///
/// `frame_depth` is the tail thread's `frames.len()`. The native depth above
/// separates a nested callback made from inside a native; it cannot separate
/// one made from inside JAVA code that the dispatch ran on the same native
/// level — a `<clinit>`, a body a special arm executed, whose own invoke
/// reaches this tail through the interpreter's exotic fallback with the same
/// receiver class and, since method names are shared `Arc<str>`s, possibly the
/// same name and descriptor addresses. That arrival is at least one frame
/// deeper than the arm; the candidate's own tail is at the arm's depth.
#[inline]
pub fn note_plain_bytecode_tail(
    declaring_class: ClassId,
    receiver_class: Option<ClassId>,
    method_name: &str,
    descriptor: &str,
    is_plain: bool,
    frame_depth: usize,
) {
    if !is_plain {
        return;
    }
    WITNESS.with(|w| {
        let (armed_receiver, name_ptr, name_len, desc_ptr, desc_len, native_depth, armed_depth) =
            match w.get() {
                Witness::Armed {
                    receiver_class,
                    static_key: None,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                } => (
                    receiver_class,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                ),
                // A `NativeContext::invoke` candidate whose first argument is
                // the tail's receiver.
                Witness::ArmedInvoke {
                    first_key,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                    ..
                } if first_key != STATIC_FIRST_NOT_AN_OBJECT => (
                    first_key,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                ),
                _ => return,
            };
        if native_depth == NATIVE_DEPTH.with(Cell::get)
            && armed_depth == frame_depth
            && receiver_class.map(ClassId::as_u32) == Some(armed_receiver)
            && name_ptr == method_name.as_ptr() as usize
            && name_len == method_name.len()
            && desc_ptr == descriptor.as_ptr() as usize
            && desc_len == descriptor.len()
        {
            w.set(Witness::Reached {
                declaring_class: declaring_class.as_u32(),
            });
        }
    });
}

/// Record a verified outcome. Only ever called with a `declaring_class` that
/// [`disarm`] reported, i.e. one the resolver actually reached.
pub fn fill(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
    method_name: &str,
    descriptor: &str,
    declaring_class: ClassId,
) {
    let receiver_class = receiver_class.as_u32();
    let idx = slot(receiver_class, method_name, descriptor);
    let entry = Entry {
        receiver_class,
        static_key: None,
        invoke_class: None,
        method_name: method_name.into(),
        descriptor: descriptor.into(),
        stamp: stamp(shared),
        declaring_class: declaring_class.as_u32(),
    };
    TABLE.with(|t| {
        let mut table = t.borrow_mut();
        if table.is_empty() {
            table.resize_with(SLOTS, || None);
        }
        if table[idx].is_some() {
            bump(EVICT);
        }
        table[idx] = Some(entry);
    });
    bump(FILL);
}

/// A static candidate's first argument when it is not an object (a primitive,
/// `null`, or no argument at all).
pub const STATIC_FIRST_NOT_AN_OBJECT: u32 = u32::MAX;

/// The first-argument half of a STATIC key, or `None` when the call may not be
/// memoised (round 13 wave 11, lane callcost5; the static half of this memo,
/// served to a settled `REF_invokeStatic` handle by
/// `vm_exec::invoke_static_settling`). `invoke_on_class_shared_inner`'s
/// argument-keyed arms all read `args[0]`, so its class is part of the key; an
/// ARRAY there carries its component's class id (the `KC26 array.clone()`
/// aliasing) and a LAMBDA PROXY is offered to `try_lambda_dispatch` whatever
/// the callee, so both decline.
pub fn static_first_arg_key(
    shared: &crate::vm::SharedVm,
    args: &[cratonvm_types::Value],
) -> Option<u32> {
    match args.first() {
        Some(cratonvm_types::Value::Object(Some(o))) => {
            let cid = if shared.config.static_memo_key_validate_once {
                static_first_object_class_validated_once(&shared.mem.heap, *o)?
            } else {
                if shared.mem.heap.kind_of(*o) == cratonvm_types::ObjectKind::Array {
                    return None;
                }
                shared.mem.heap.class_id_of(*o)
            };
            if shared.classes.is_lambda_proxy_class(cid) {
                return None;
            }
            Some(cid.as_u32())
        }
        _ => Some(STATIC_FIRST_NOT_AN_OBJECT),
    }
}

/// j27 wave 8 (lane W8UPC; `VmConfig::static_memo_key_validate_once`,
/// `CRATONVM_NATIVE_CALLBACK_MEMO_STATIC_KEY_VALIDATE_ONCE`, opt-in): the
/// first argument's class for [`static_first_arg_key`] after ONE conservative
/// header validation (`is_object_start`), read through the `_validated` twins,
/// as `opcodes::validated_receiver_header` reads a receiver. The default arm's
/// `kind_of` and `class_id_of` each walk the validator (region bounds, commit
/// map, header screens, start bitmap) -- the larger part of the 105 samples
/// this key cost per FFM up-call
/// (`docs/feature-designs/native-dispatch-architecture.md`). `None` for an
/// array (as the default arm) and for an address the validator refuses: the
/// call is then not memoised and the by-name tail reports it, where the
/// default arm keyed it under class 0 after reporting it twice. `ObjectRef`
/// already requires an allocated-object pointer; the conservative heap check
/// does not prove arbitrary interior addresses are object starts.
#[inline]
fn static_first_object_class_validated_once(
    heap: &crate::memory::VmHeap,
    obj: cratonvm_types::ObjectRef,
) -> Option<ClassId> {
    if !heap.is_object_start(obj.as_ptr() as usize) {
        return None;
    }
    if heap.kind_of_validated(obj) == cratonvm_types::ObjectKind::Array {
        return None;
    }
    Some(heap.class_id_of_validated(obj))
}

#[inline]
fn static_slot(owner: u32, first_key: u32, method_name: &str, descriptor: &str) -> usize {
    slot(
        owner ^ first_key.rotate_left(16) ^ 0x5A5A_0000,
        method_name,
        descriptor,
    )
}

/// [`arm`] for a STATIC callee dispatched on `owner` (the class
/// `invoke_on_class_shared` is handed), `first_key` from
/// [`static_first_arg_key`].
#[inline]
#[must_use = "the previous witness must be restored by `disarm`"]
pub fn arm_static(
    owner: ClassId,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
    frame_depth: usize,
) -> WitnessSave {
    let previous = WITNESS.with(|w| {
        w.replace(Witness::Armed {
            receiver_class: owner.as_u32(),
            static_key: Some(first_key),
            name_ptr: method_name.as_ptr() as usize,
            name_len: method_name.len(),
            desc_ptr: descriptor.as_ptr() as usize,
            desc_len: descriptor.len(),
            native_depth: NATIVE_DEPTH.with(Cell::get),
            frame_depth,
        })
    });
    WitnessSave(previous)
}

/// [`note_plain_bytecode_tail`] for a STATIC callee: claims only a static
/// candidate armed for this owner, this first-argument key, these strings (by
/// address), at this native and frame depth.
#[inline]
pub fn note_plain_static_tail(
    declaring_class: ClassId,
    owner: ClassId,
    first_key: Option<u32>,
    method_name: &str,
    descriptor: &str,
    is_plain: bool,
    frame_depth: usize,
) {
    note_plain_static_tail_lazy(
        declaring_class,
        owner,
        || first_key,
        method_name,
        descriptor,
        is_plain,
        frame_depth,
    );
}

/// Evaluate a static key only after the witness's owner, names and depths
/// match. Ordinary unarmed by-name calls never inspect an argument header.
#[inline]
pub fn note_plain_static_tail_lazy(
    declaring_class: ClassId,
    owner: ClassId,
    first_key: impl FnOnce() -> Option<u32>,
    method_name: &str,
    descriptor: &str,
    is_plain: bool,
    frame_depth: usize,
) {
    if !is_plain {
        return;
    }
    WITNESS.with(|w| {
        let (armed_owner, armed_key, name_ptr, name_len, desc_ptr, desc_len, native_depth, armed_depth) =
            match w.get() {
                Witness::Armed {
                    receiver_class,
                    static_key: Some(armed_key),
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                } => (
                    receiver_class,
                    armed_key,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                ),
                // A `NativeContext::invoke` candidate naming this owner.
                Witness::ArmedInvoke {
                    owner,
                    first_key,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                } => (
                    owner,
                    first_key,
                    name_ptr,
                    name_len,
                    desc_ptr,
                    desc_len,
                    native_depth,
                    frame_depth,
                ),
                _ => return,
            };
        if native_depth == NATIVE_DEPTH.with(Cell::get)
            && armed_depth == frame_depth
            && armed_owner == owner.as_u32()
            && name_ptr == method_name.as_ptr() as usize
            && name_len == method_name.len()
            && desc_ptr == descriptor.as_ptr() as usize
            && desc_len == descriptor.len()
            && first_key() == Some(armed_key)
        {
            w.set(Witness::Reached {
                declaring_class: declaring_class.as_u32(),
            });
        }
    });
}

/// [`lookup`] for a STATIC key.
#[inline]
pub fn lookup_static(
    shared: &crate::vm::SharedVm,
    owner: ClassId,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
) -> Option<ClassId> {
    bump(PROBE);
    let owner = owner.as_u32();
    let want = stamp(shared);
    let idx = static_slot(owner, first_key, method_name, descriptor);
    let hit = TABLE.with(|t| {
        let table = t.borrow();
        let entry = table.get(idx)?.as_ref()?;
        (entry.receiver_class == owner
            && entry.static_key == Some(first_key)
            && entry.invoke_class.is_none()
            && entry.stamp == want
            && &*entry.method_name == method_name
            && &*entry.descriptor == descriptor)
            .then_some(entry.declaring_class)
    })?;
    bump(HIT);
    Some(ClassId::new(hit))
}

/// [`fill`] for a STATIC key.
pub fn fill_static(
    shared: &crate::vm::SharedVm,
    owner: ClassId,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
    declaring_class: ClassId,
) {
    let owner = owner.as_u32();
    let idx = static_slot(owner, first_key, method_name, descriptor);
    let entry = Entry {
        receiver_class: owner,
        static_key: Some(first_key),
        invoke_class: None,
        method_name: method_name.into(),
        descriptor: descriptor.into(),
        stamp: stamp(shared),
        declaring_class: declaring_class.as_u32(),
    };
    TABLE.with(|t| {
        let mut table = t.borrow_mut();
        if table.is_empty() {
            table.resize_with(SLOTS, || None);
        }
        if table[idx].is_some() {
            bump(EVICT);
        }
        table[idx] = Some(entry);
    });
    bump(FILL);
}

// ---------------------------------------------------------------------------
// The `NativeContext::invoke` half (the stack-walker residual-costs page,
// item 1; `VmConfig::native_invoke_memo`, `CRATONVM_NATIVE_INVOKE_MEMO`)
// ---------------------------------------------------------------------------
//
// `NativeContext::invoke(class_name, method, descriptor, args)` -- a native
// calling a Java method on a NAMED class, static or instance (the stack
// walker's `doStackWalk`, and every other native that calls into Java this
// way) -- resolved the class by name and walked the whole of
// `invoke_on_class_shared_inner` on every call: ~7 % of a `StackWalker` walk
// that consumes nothing. The same witness discipline: [`arm_invoke`] marks
// the call, either tail claims it ([`note_plain_bytecode_tail`] when the
// tail's receiver is the first argument's class, [`note_plain_static_tail`]
// for this owner and first-argument key), and [`fill_invoke`] records the
// declaring class the tail ran. The key is the class NAME the native passed
// (compared in full; the door resolves a name to the same class until the
// stamp's definition epoch moves), the first argument's key
// ([`static_first_arg_key`]: `invoke_on_class_shared_inner`'s
// argument-keyed arms all read `args[0]`; an array or a lambda proxy there
// is not memoised), and the two strings. Its entries are redeemed by
// [`lookup_invoke`] only, and it redeems nothing else.

#[inline]
fn invoke_slot(class_name: &str, first_key: u32, method_name: &str, descriptor: &str) -> usize {
    let c = class_name.as_bytes();
    let mut h = (c.len() as u32).rotate_left(7) ^ 0xA5A5_0000;
    if let Some(b) = c.last() {
        h ^= u32::from(*b) << 20;
    }
    if let Some(b) = c.get(c.len().saturating_sub(5)) {
        h ^= u32::from(*b) << 12;
    }
    slot(h ^ first_key.rotate_left(16), method_name, descriptor)
}

/// The declaring class a `NativeContext::invoke` of `class_name.method_name
/// descriptor` with this first-argument key last ran through the ordinary
/// tail, if nothing has happened since that could change it.
#[inline]
pub fn lookup_invoke(
    shared: &crate::vm::SharedVm,
    class_name: &str,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
) -> Option<ClassId> {
    bump(PROBE);
    let want = stamp(shared);
    let idx = invoke_slot(class_name, first_key, method_name, descriptor);
    let hit = TABLE.with(|t| {
        let table = t.borrow();
        let entry = table.get(idx)?.as_ref()?;
        (entry.static_key == Some(first_key)
            && entry.invoke_class.as_deref() == Some(class_name)
            && entry.stamp == want
            && &*entry.method_name == method_name
            && &*entry.descriptor == descriptor)
            .then_some(entry.declaring_class)
    })?;
    bump(HIT);
    Some(ClassId::new(hit))
}

/// [`arm`] for a `NativeContext::invoke` of a method on `owner` (the class
/// the name resolved to), `first_key` from [`static_first_arg_key`].
#[inline]
#[must_use = "the previous witness must be restored by `disarm`"]
pub fn arm_invoke(
    owner: ClassId,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
    frame_depth: usize,
) -> WitnessSave {
    let previous = WITNESS.with(|w| {
        w.replace(Witness::ArmedInvoke {
            owner: owner.as_u32(),
            first_key,
            name_ptr: method_name.as_ptr() as usize,
            name_len: method_name.len(),
            desc_ptr: descriptor.as_ptr() as usize,
            desc_len: descriptor.len(),
            native_depth: NATIVE_DEPTH.with(Cell::get),
            frame_depth,
        })
    });
    WitnessSave(previous)
}

/// [`fill`] for a `NativeContext::invoke` key.
pub fn fill_invoke(
    shared: &crate::vm::SharedVm,
    class_name: &str,
    first_key: u32,
    method_name: &str,
    descriptor: &str,
    declaring_class: ClassId,
) {
    let idx = invoke_slot(class_name, first_key, method_name, descriptor);
    let entry = Entry {
        receiver_class: 0,
        static_key: Some(first_key),
        invoke_class: Some(class_name.into()),
        method_name: method_name.into(),
        descriptor: descriptor.into(),
        stamp: stamp(shared),
        declaring_class: declaring_class.as_u32(),
    };
    TABLE.with(|t| {
        let mut table = t.borrow_mut();
        if table.is_empty() {
            table.resize_with(SLOTS, || None);
        }
        if table[idx].is_some() {
            bump(EVICT);
        }
        table[idx] = Some(entry);
    });
    bump(FILL);
}

// ---------------------------------------------------------------------------
// The signature-polymorphic MethodHandle memo (SBR wave 6, lane dispatch)
// ---------------------------------------------------------------------------
//
// `MethodHandle.invokeExact` / `invoke` reach their native through the ONE arm
// of `invoke_on_class_shared_inner` that runs after the whole ordinary
// resolution has FAILED (no method with the call site's concrete descriptor
// exists), and only after `invoke_or_native_impl`'s by-name cascade. Measured
// on a field getter handle already linked in the native (SbrW6DispatchBench
// `mhInst`, 2.1 us): `NativeMethodRegistry::find` + `find_with_kind_and_id` +
// `resolve_id_with_descriptor_quirks` + `slot_index_for_key` + `memcmp` were
// ~25% of the door, `invoke_or_native_impl` and `find_method_recursive` ~8%,
// and the call-site descriptor was copied into a fresh `String` twice.
//
// The memo is the same WITNESS discipline as the callee memo above, for a
// different outcome: a dispatch is a candidate when `invoke_or_native_impl` is
// entered for a MethodHandle poly name, and an entry is filled only when that
// dispatch actually ran the registered `MethodHandle` bridge through the
// signature-polymorphic arm ([`note_poly_native`], at the arm's
// `safe_native_call`). Every other arm, including ones added later, leaves the
// witness idle and fills nothing. An entry is keyed by the RECEIVER's class id
// (so the DowncallHandle / other-species decisions, which are functions of the
// receiver class, are part of the key), the dispatch class name and the two
// strings, compared by content; it carries the same revalidation stamp as the
// callee memo (a native registered, a class defined or redefined, a provenance
// changed, the VM). A hit replays exactly the arm's body: publish the
// call-site descriptor, run the bridge, unbox against the descriptor.
//
// `CRATONVM_POLY_MEMO=0` restores the full walk.

/// Direct-mapped slots per thread. A program has a handful of distinct
/// `(receiver species, name, descriptor)` polymorphic call shapes.
const POLY_SLOTS: usize = 256;

struct PolyEntry {
    receiver_class: u32,
    class_name: Box<str>,
    method_name: Box<str>,
    descriptor: Box<str>,
    stamp: Stamp,
    callback: cratonvm_native_api::NativeCallback,
}

#[derive(Clone, Copy)]
enum PolyWitness {
    Idle,
    Armed {
        receiver_class: u32,
        name_ptr: usize,
        desc_ptr: usize,
        native_depth: u32,
        frame_depth: usize,
    },
    Reached(cratonvm_native_api::NativeCallback),}

thread_local! {
    static POLY_TABLE: RefCell<Vec<Option<PolyEntry>>> = const { RefCell::new(Vec::new()) };
    static POLY_WITNESS: Cell<PolyWitness> = const { Cell::new(PolyWitness::Idle) };
}

static POLY_COUNTS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// `CRATONVM_POLY_MEMO` (default on): `0`/`off`/`false` disables the memo.
pub(crate) fn poly_memo_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| true)
}

/// Slot of a polymorphic dispatch. Unlike [`slot`] this hashes every byte: the
/// call shapes of one program differ in the descriptor's middle (`(I)I` against
/// `(J)J`) and in the receiver species, which four sampled bytes alias, and an
/// aliasing pair evicts each other on every call. The strings are short.
#[inline]
fn poly_slot(receiver_class: u32, method_name: &str, descriptor: &str) -> usize {
    use std::hash::Hasher;
    let mut h = rustc_hash::FxHasher::default();
    h.write_u32(receiver_class);
    h.write(method_name.as_bytes());
    h.write(descriptor.as_bytes());
    ((h.finish() >> 24) as usize) & (POLY_SLOTS - 1)
}

/// The memoised bridge for this polymorphic dispatch, if one is valid.
#[inline]
pub(crate) fn poly_lookup(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
) -> Option<cratonvm_native_api::NativeCallback> {
    let receiver_class = receiver_class.as_u32();
    let idx = poly_slot(receiver_class, method_name, descriptor);
    let hit = POLY_TABLE.with(|t| {
        let table = t.borrow();
        let entry = table.get(idx)?.as_ref()?;
        (entry.receiver_class == receiver_class
            && &*entry.method_name == method_name
            && &*entry.descriptor == descriptor
            && &*entry.class_name == class_name
            && entry.stamp == stamp(shared))
        .then_some(entry.callback)
    });
    if crate::runtime::interp_census::callback_memo_enabled() {
        POLY_COUNTS[0].fetch_add(1, Ordering::Relaxed);
        if hit.is_some() {
            POLY_COUNTS[1].fetch_add(1, Ordering::Relaxed);
        }
    }
    hit
}

/// The witness [`poly_arm`] displaced. Opaque so it cannot be forged.
pub(crate) struct PolySave(PolyWitness);

/// Mark the polymorphic dispatch about to run as a fill candidate.
#[inline]
#[must_use = "the previous witness must be restored by `poly_disarm`"]
pub(crate) fn poly_arm(
    receiver_class: ClassId,
    method_name: &str,
    descriptor: &str,
    frame_depth: usize,
) -> PolySave {
    PolySave(POLY_WITNESS.with(|w| {
        w.replace(PolyWitness::Armed {
            receiver_class: receiver_class.as_u32(),
            name_ptr: method_name.as_ptr() as usize,
            desc_ptr: descriptor.as_ptr() as usize,
            native_depth: NATIVE_DEPTH.with(Cell::get),
            frame_depth,
        })
    }))
}

/// Restore the displaced witness; the bridge the armed dispatch ran, if it ran one.
#[inline]
pub(crate) fn poly_disarm(save: PolySave) -> Option<cratonvm_native_api::NativeCallback> {
    match POLY_WITNESS.with(|w| w.replace(save.0)) {
        PolyWitness::Reached(callback) => Some(callback),
        _ => None,
    }
}

/// Called by the signature-polymorphic arm just before it runs `callback` for
/// a MethodHandle receiver. Claims the armed witness only for the armed
/// dispatch itself: same strings by address, same native depth and Java frame
/// depth, and `receiver_class` is the receiver of that dispatch.
#[inline]
pub(crate) fn note_poly_native(
    callback: cratonvm_native_api::NativeCallback,
    receiver_class: Option<ClassId>,
    method_name: &str,
    descriptor: &str,
    frame_depth: usize,
) {
    POLY_WITNESS.with(|w| {
        if let PolyWitness::Armed {
            receiver_class: armed_receiver,
            name_ptr,
            desc_ptr,
            native_depth,
            frame_depth: armed_frame_depth,
        } = w.get()
        {
            if native_depth == NATIVE_DEPTH.with(Cell::get)
                && armed_frame_depth == frame_depth
                && receiver_class.map(ClassId::as_u32) == Some(armed_receiver)
                && name_ptr == method_name.as_ptr() as usize
                && desc_ptr == descriptor.as_ptr() as usize
            {
                w.set(PolyWitness::Reached(callback));
            }
        }
    });
}

/// Record a verified outcome (only ever called with what [`poly_disarm`] returned).
pub(crate) fn poly_fill(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
    class_name: &str,
    method_name: &str,
    descriptor: &str,
    callback: cratonvm_native_api::NativeCallback,
) {
    let receiver_class = receiver_class.as_u32();
    let idx = poly_slot(receiver_class, method_name, descriptor);
    let entry = PolyEntry {
        receiver_class,
        class_name: class_name.into(),
        method_name: method_name.into(),
        descriptor: descriptor.into(),
        stamp: stamp(shared),
        callback,
    };
    POLY_TABLE.with(|t| {
        let mut table = t.borrow_mut();
        if table.is_empty() {
            table.resize_with(POLY_SLOTS, || None);
        }
        table[idx] = Some(entry);
    });
    if crate::runtime::interp_census::callback_memo_enabled() {
        POLY_COUNTS[2].fetch_add(1, Ordering::Relaxed);
    }
}

/// `[probes, hits, fills]` of the polymorphic memo, for the exit census.
pub fn poly_census() -> [u64; 3] {
    [
        POLY_COUNTS[0].load(Ordering::Relaxed),
        POLY_COUNTS[1].load(Ordering::Relaxed),
        POLY_COUNTS[2].load(Ordering::Relaxed),
    ]
}

/// `[probes, hits, fills, evictions]`, for the exit census.
pub fn census() -> [u64; 4] {
    [
        COUNTS[PROBE].load(Ordering::Relaxed),
        COUNTS[HIT].load(Ordering::Relaxed),
        COUNTS[FILL].load(Ordering::Relaxed),
        COUNTS[EVICT].load(Ordering::Relaxed),
    ]
}

const LOAD_CLASS_BASE_SLOTS: usize = 64;

#[derive(Clone, Copy)]
struct LoadClassBaseSlot {
    vm: usize,
    receiver_class: u32,
    class_origin_in_place: u64,
    hierarchy_edges: u64,
    redefinitions: u64,
    use_base_native: bool,
}

thread_local! {
    static LOAD_CLASS_BASE_TABLE: Cell<[Option<LoadClassBaseSlot>; LOAD_CLASS_BASE_SLOTS]> =
        const { Cell::new([None; LOAD_CLASS_BASE_SLOTS]) };
}

#[inline]
pub(crate) fn load_class_base_stamp(shared: &crate::vm::SharedVm) -> (u64, u64, u64) {
    let epochs = cratonvm_classloading::store_epochs(shared.jit.class_layout_domain);
    (
        epochs.class_origin_in_place_epoch(),
        epochs.hierarchy_edge_epoch(),
        crate::classloading::class_redefinition_count(),
    )
}

#[inline]
fn load_class_base_slot(vm: usize, receiver_class: u32) -> usize {
    let h = receiver_class.wrapping_mul(0x9E37_79B9) ^ (vm as u32);
    ((h ^ (h >> 8)) as usize) & (LOAD_CLASS_BASE_SLOTS - 1)
}

/// Cached `load_class_uses_base_native` decision for `(vm, receiver_class)`.
///
/// Stamped with `(class_origin_in_place_epoch, hierarchy_edge_epoch, class_redefinition_count)`
/// so defining new classes does not evict existing loaders' decisions, while any
/// in-place provenance change, hierarchy re-parenting, or redefinition invalidates them.
#[inline]
pub(crate) fn lookup_load_class_uses_base_native(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
) -> Option<bool> {
    let receiver_class = receiver_class.as_u32();
    let idx = load_class_base_slot(shared.vm_identity, receiver_class);
    let (origin, edges, redefs) = load_class_base_stamp(shared);
    LOAD_CLASS_BASE_TABLE.with(|t| {
        let table = t.get();
        let slot = table[idx]?;
        (slot.vm == shared.vm_identity
            && slot.receiver_class == receiver_class
            && slot.class_origin_in_place == origin
            && slot.hierarchy_edges == edges
            && slot.redefinitions == redefs)
            .then_some(slot.use_base_native)
    })
}

/// Record the `load_class_uses_base_native` decision for `(vm, receiver_class)`
/// if `stamp_before` still holds after releasing the class-manager lock.
#[inline]
pub(crate) fn fill_load_class_uses_base_native(
    shared: &crate::vm::SharedVm,
    receiver_class: ClassId,
    stamp_before: (u64, u64, u64),
    use_base_native: bool,
) {
    if load_class_base_stamp(shared) != stamp_before {
        return;
    }
    let receiver_class = receiver_class.as_u32();
    let idx = load_class_base_slot(shared.vm_identity, receiver_class);
    let (class_origin_in_place, hierarchy_edges, redefinitions) = stamp_before;
    LOAD_CLASS_BASE_TABLE.with(|t| {
        let mut table = t.get();
        table[idx] = Some(LoadClassBaseSlot {
            vm: shared.vm_identity,
            receiver_class,
            class_origin_in_place,
            hierarchy_edges,
            redefinitions,
            use_base_native,
        });
        t.set(table);
    });
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod j27_w8upc_static_key_validate_once_tests;
