// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Precise copying collector (Cheney) for the image's dynamic heap, and the
//! tables the builder emits for it.
//!
//! Roots are exact, never guessed: reference slots of every compiled frame
//! (from the safepoint table, keyed by return address), reference static
//! fields, and reference fields of the writable image heap (objects created
//! by build-time class initialization; they never move). Image objects and
//! anything outside the current semispace are left untouched.
//!
//! Collection happens only inside the allocation helpers. Compiled code
//! enters them through trampolines that record the caller's `rsp` and `rbp`,
//! so the walk starts at the allocating Java frame and follows the `rbp`
//! chain until a return address has no safepoint row (the substrate's own
//! entry).
//!
//! Every thread allocates from its own buffer, a piece of the semispace:
//! compiled code bumps it inline and calls the allocation helper only when
//! it is used up. When the semispace is too, the thread stops the others
//! ([`threads::stop_world`]) and collects.
//!
//! shortcut: one thread collects while the others stand still; collect in
//! parallel when large heaps make the pauses matter.

use std::io::Write;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::frames;
use crate::layout::{
    array_shift, ARRAY_DATA_OFFSET, ARRAY_LEN_OFFSET, REF_ARRAY_ID, STRING_BYTES, STRING_ID,
    STRING_VALUE_OFFSET,
};
use crate::threads::{self, current};

/// Start of the image's compiled code; safepoint keys are offsets from it.
pub const TEXT: &str = "cvm_image_text";
/// The frame table ([`crate::frames`]), keyed by offsets from [`TEXT`].
pub const STACK_MAPS: &str = "cvm_stack_maps";
/// Handler table: key = function index, extra = the function's frame bytes,
/// list = `[text offset of the function]` then per exception-table entry, in
/// order, `[start bci, end bci, handler code offset, catch class id, span]`
/// (span `-1` catches everything).
pub const HANDLERS: &str = "cvm_handlers";
/// Class table: key = class id, extra = instance size, list = reference
/// field offsets, negated for a field that does not keep its object alive
/// (`Reference.referent`).
pub const CLASSES: &str = "cvm_class_table";
/// The static-field block.
pub const STATICS: &str = "cvm_image_statics";
/// One row (key 0) listing the offsets of reference static fields.
pub const STATIC_REFS: &str = "cvm_static_refs";
/// The writable image heap: build-time objects, back to back.
pub const OBJECTS: &str = "cvm_image_objects";
/// The read-only image heap (string objects, the class-name table).
pub const HEAP_RO: &str = "cvm_image_heap";
/// [`ImageMeta`]'s symbol pointer fields, in order; the class-name table
/// pointer and the image-object length follow them.
pub const META_POINTERS: [&str; 8] = [
    TEXT,
    STACK_MAPS,
    HANDLERS,
    CLASSES,
    STATICS,
    STATIC_REFS,
    OBJECTS,
    HEAP_RO,
];

/// What the collector needs from the image; laid out by the builder as the
/// [`META_POINTERS`] addresses followed by the image-object byte length.
#[repr(C)]
pub struct ImageMeta {
    pub text: *const u8,
    pub stack_maps: *const u8,
    pub handlers: *const u8,
    pub classes: *const u8,
    pub statics: *mut u8,
    pub static_refs: *const u8,
    pub objects: *mut u8,
    pub heap_ro: *const u8,
    /// `[u64 count][u64 offset per class id]`: each class's `Class`
    /// object (`layout::CLASS_*`), offsets from the table.
    pub class_table: *const u64,
    pub objects_len: u64,
    /// `[u64 count][u64 address per string]`: the image's string constants,
    /// which `String.intern` returns for equal strings (`runtime::intern`).
    pub literals: *const u64,
    /// Reference-array class ids `lo..hi` as `lo | hi << 32`
    /// (`layout::set_ref_array_ids`).
    pub ref_arrays: u64,
    /// Class id of `String[]`, for `main`'s arguments.
    pub string_array_id: u64,
    /// Address of the compiled `Thread.cvmRun(Thread)`, which a started
    /// thread runs (`threads`).
    pub thread_run: usize,
    /// Offset of `Thread.cvmId` (`threads`), 0 when the image has none.
    pub thread_id_offset: u64,
    /// Address of the compiled `CvmReference.start()`, 0 when nothing waits
    /// for cleared references.
    pub reference_handler: usize,
    /// Offset of `Reference.discovered`, which links the cleared ones.
    pub discovered_offset: u64,
    /// Address of the compiled `Shutdown.shutdown()`, 0 when the image has no
    /// shutdown hooks.
    pub shutdown: usize,
    /// Address of the compiled `CvmSignals.start()`, 0 as `shutdown`.
    pub signals: usize,
    /// Address of the compiled `OutOfMemoryError.cvmThrow()`.
    pub out_of_memory: usize,
}

/// One row of a keyed table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: u32,
    pub extra: u32,
    pub offsets: Vec<i32>,
}

/// `[u64 n]`, `n` rows of `[u32 key][u32 extra][u32 first][u32 len]` sorted
/// by key, then the `i32` offset pool, which rows can share.
pub fn encode_table(rows: &[Row]) -> Vec<u8> {
    let mut rows = rows.to_vec();
    rows.sort_by_key(|r| r.key);
    let mut out = (rows.len() as u64).to_le_bytes().to_vec();
    // Equal rows share their offsets.
    let mut at: std::collections::HashMap<&[i32], u32> = std::collections::HashMap::new();
    let mut pool: Vec<i32> = Vec::new();
    for r in &rows {
        // Casts: tables hold far fewer than u32::MAX offsets.
        let first = *at.entry(&r.offsets).or_insert_with(|| {
            pool.extend(&r.offsets);
            (pool.len() - r.offsets.len()) as u32
        });
        for w in [r.key, r.extra, first, r.offsets.len() as u32] {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out.extend(pool.iter().flat_map(|o| o.to_le_bytes()));
    out
}

/// A table written by [`encode_table`].
#[derive(Clone, Copy)]
pub(crate) struct Table(pub(crate) *const u8);

impl Table {
    /// `(extra, offsets)` of the row with `key`.
    ///
    /// # Safety
    /// `self.0` is null or an encoded table that outlives the result.
    pub(crate) unsafe fn find<'a>(self, key: u32) -> Option<(u32, &'a [i32])> {
        if self.0.is_null() {
            return None;
        }
        // SAFETY: caller contract; the encoder aligns rows to 4 and the
        // linker places the table 8-aligned.
        unsafe {
            let n = (self.0 as *const u64).read() as usize;
            let rows = std::slice::from_raw_parts(self.0.add(8) as *const [u32; 4], n);
            let i = rows.binary_search_by_key(&key, |r| r[0]).ok()?;
            let pool = self.0.add(8 + 16 * n) as *const i32;
            let [_, extra, first, len] = rows[i];
            Some((
                extra,
                std::slice::from_raw_parts(pool.add(first as usize), len as usize),
            ))
        }
    }
}

static META: AtomicPtr<ImageMeta> = AtomicPtr::new(std::ptr::null_mut());

/// The installed image tables, if any.
pub(crate) fn meta() -> Option<&'static ImageMeta> {
    // SAFETY: installed once from the image's own `.craton.meta` block.
    unsafe { META.load(Ordering::Relaxed).as_ref() }
}

/// One compiled frame: its call site and its `rbp`.
pub(crate) struct Frame {
    pub site: frames::Found,
    pub fp: usize,
}

/// Walk this thread's compiled frames from its last anchored entry outwards, stopping
/// at the first return address that is not a compiled call site.
///
/// # Safety
/// Called from inside an anchored helper, whose caller frames are intact.
pub(crate) unsafe fn walk_frames(meta: &ImageMeta, visit: impl FnMut(Frame) -> bool) {
    let c = &current().ctx;
    let (sp, fp) = (
        c.anchor_sp.load(Ordering::Relaxed),
        c.anchor_fp.load(Ordering::Relaxed),
    );
    // SAFETY: forwarded caller contract.
    unsafe { walk_frames_from(meta, sp, fp, visit) }
}

/// [`walk_frames`] from anchor `(sp, fp)`, another thread's saved one.
///
/// # Safety
/// `(sp, fp)` is the anchor of a thread blocked inside an anchored helper.
pub(crate) unsafe fn walk_frames_from(
    meta: &ImageMeta,
    sp: usize,
    fp: usize,
    mut visit: impl FnMut(Frame) -> bool,
) {
    if sp == 0 {
        return;
    }
    // SAFETY: caller contract; every compiled frame keeps the rbp chain.
    unsafe {
        let mut pc = (sp as *const usize).read();
        let mut fp = fp;
        while let Some(off) = pc.checked_sub(meta.text as usize) {
            // Cast: image text is far below 4 GiB.
            let Some(site) = frames::find(meta.stack_maps, off as u32) else {
                break;
            };
            if !visit(Frame { site, fp }) {
                break;
            }
            pc = (fp as *const usize).add(1).read();
            fp = (fp as *const usize).read();
        }
    }
}

/// Install the image's tables; called once before compiled code runs.
pub fn install(meta: *const ImageMeta) {
    META.store(meta as *mut ImageMeta, Ordering::Relaxed);
    // SAFETY: the image's own `.craton.meta` block, or null.
    if let Some(m) = unsafe { meta.as_ref() } {
        // Cast: the halves of the packed range.
        crate::layout::set_ref_array_ids(m.ref_arrays as u32, (m.ref_arrays >> 32) as u32);
    }
}

/// Address space: pages cost memory only once used.
const INITIAL_SPACE: usize = 16 << 20;
/// Up to this much, a space has three quarters free after a collection,
/// beyond it half.
const ROOMY: usize = 256 << 20;

/// Offset of `Reference.referent`, the class's first field (checked by the
/// builder).
pub const REFERENT_OFFSET: usize = 16;

/// The part of the semispace no thread's buffer has taken yet.
static TOP: AtomicUsize = AtomicUsize::new(0);
static END: AtomicUsize = AtomicUsize::new(0);
/// The most a thread's buffer takes at a time, unless one object needs more.
const MAX_BUFFER: usize = 64 << 10;
/// Collections so far ([`collections`]).
static COLLECTIONS: AtomicUsize = AtomicUsize::new(0);

/// How many collections there have been: a buffer lasts until the next.
pub(crate) fn collections() -> usize {
    COLLECTIONS.load(Ordering::Relaxed)
}

/// What a thread may still allocate to throw and report an `OutOfMemoryError`.
const SPARE: usize = 16 << 10;

/// The collector's bookkeeping besides the bump pointer.
struct Spaces {
    start: usize,
    /// Bytes allocated at `start`; objects go up to [`END`].
    len: usize,
    /// The least a semispace takes by now.
    next_cap: usize,
    /// The most objects may take ([`set_max_heap`]), 0 until known.
    max: usize,
    /// What both spaces of a collection should fit into.
    room: usize,
}

static SPACES: Mutex<Spaces> = Mutex::new(Spaces {
    start: 0,
    len: 0,
    next_cap: INITIAL_SPACE,
    max: 0,
    room: 0,
});

/// Serializes the tests that use the process-wide heap.
#[cfg(test)]
pub(crate) static TEST_HEAP: Mutex<()> = Mutex::new(());

/// HotSpot's default maximum heap where `memory` bytes are: a quarter, or up
/// to a half of little memory.
fn default_max_heap(memory: usize) -> usize {
    const SMALL: usize = 124 << 20;
    (memory / 4).max(SMALL).min(memory / 2)
}

/// `-Xmx`.
pub(crate) fn set_max_heap(bytes: usize) {
    spaces().max = bytes;
}

/// End the program: there is no memory for the runtime itself.
pub(crate) fn oom() -> ! {
    crate::runtime::die_uncaught(b"java.lang.OutOfMemoryError: Java heap space", None)
}

/// Throw `OutOfMemoryError` from the compiled code that asked for memory
/// through an anchored entry.
fn throw_oom() -> ! {
    let c = &current().ctx;
    let sp = c.anchor_sp.load(Ordering::Relaxed);
    let fp = c.anchor_fp.load(Ordering::Relaxed);
    match meta().map(|m| m.out_of_memory) {
        // SAFETY: the builder's method, which throws; the anchored frame waits
        // for the runtime to return.
        Some(entry) if entry != 0 && sp != 0 => unsafe {
            crate::unwind::cvm_enter_java(entry, sp, fp, c)
        },
        _ => oom(),
    }
}

/// An object with no layout: the heap is corrupt, so stop before the walk
/// misreads anything else.
fn corrupt(obj: *const u8) -> ! {
    // SAFETY: only reached with a pointer the walk was about to read.
    let id = unsafe { (obj as *const u32).read() };
    let _ = writeln!(
        std::io::stderr(),
        "cratonvm: heap corruption: object {obj:p} has unknown class id {id}"
    );
    std::process::abort()
}

fn space(len: usize) -> usize {
    let layout = std::alloc::Layout::from_size_align(len, 16).unwrap_or_else(|_| oom());
    // SAFETY: non-zero size, valid layout.
    let p = unsafe { std::alloc::alloc_zeroed(layout) };
    if p.is_null() {
        oom();
    }
    p as usize
}

fn free_space(start: usize, len: usize) {
    if start != 0 {
        // SAFETY: allocated by `space(len)`.
        unsafe {
            std::alloc::dealloc(
                start as *mut u8,
                std::alloc::Layout::from_size_align_unchecked(len, 16),
            )
        };
    }
}

/// Object size in bytes (8-rounded), header included.
///
/// # Safety
/// `obj` is a live object of the image's formats.
pub(crate) unsafe fn size_of(obj: *const u8, classes: Table) -> usize {
    // SAFETY: caller contract.
    unsafe {
        let id = (obj as *const u32).read();
        let bytes = if id == STRING_ID {
            STRING_BYTES
        } else if let Some(shift) = array_shift(id) {
            let len = (obj.add(ARRAY_LEN_OFFSET as usize) as *const u32).read() as usize;
            ARRAY_DATA_OFFSET as usize + (len << shift)
        } else {
            match classes.find(id) {
                Some((size, _)) => size as usize,
                None => corrupt(obj),
            }
        };
        bytes.next_multiple_of(8)
    }
}

/// Call `f` on every reference slot of `obj`.
///
/// # Safety
/// `obj` is a live object of the image's formats.
unsafe fn each_ref(
    obj: *mut u8,
    classes: Table,
    mut weak: impl FnMut(*mut usize),
    mut f: impl FnMut(*mut usize),
) {
    // SAFETY: caller contract.
    unsafe {
        let id = (obj as *const u32).read();
        if crate::layout::is_ref_array(id) {
            let len = (obj.add(ARRAY_LEN_OFFSET as usize) as *const u32).read() as usize;
            let data = obj.add(ARRAY_DATA_OFFSET as usize) as *mut usize;
            for i in 0..len {
                f(data.add(i));
            }
        } else if id == STRING_ID {
            // Built in, so the substrate's own strings need no class table.
            f(obj.add(STRING_VALUE_OFFSET) as *mut usize);
        } else if let Some((_, offsets)) = classes.find(id) {
            for &o in offsets {
                let slot = obj.offset(o.unsigned_abs() as isize) as *mut usize;
                if o < 0 {
                    weak(slot);
                } else {
                    f(slot);
                }
            }
        }
    }
}

/// The cleared references nothing has taken yet (`Reference`'s pending list),
/// linked through `Reference.discovered`.
static PENDING: AtomicUsize = AtomicUsize::new(0);
static PENDING_LOCK: Mutex<()> = Mutex::new(());
static PENDING_SET: std::sync::Condvar = std::sync::Condvar::new();

/// `Reference.getAndClearReferencePendingList()`.
#[no_mangle]
pub extern "C" fn cvm_rt_take_references() -> usize {
    PENDING.swap(0, Ordering::AcqRel)
}

/// `Reference.hasReferencePendingList()`.
#[no_mangle]
pub extern "C" fn cvm_rt_has_references() -> i64 {
    i64::from(PENDING.load(Ordering::Acquire) != 0)
}

/// `Reference.waitForReferencePendingList()` (an anchored entry).
pub extern "C" fn wait_references() {
    threads::outside(|| {
        let mut lock = PENDING_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        while PENDING.load(Ordering::Acquire) == 0 {
            lock = PENDING_SET.wait(lock).unwrap_or_else(|p| p.into_inner());
        }
    });
}

/// Wake the thread that waits for cleared references, if there are any.
fn announce_references() {
    if PENDING.load(Ordering::Acquire) != 0 {
        drop(PENDING_LOCK.lock().unwrap_or_else(|p| p.into_inner()));
        PENDING_SET.notify_all();
    }
}

/// `System.gc()` (an anchored entry).
pub extern "C" fn collect_for_program() {
    while !threads::stop_world() {}
    spaces().collect(0);
    threads::start_world();
    announce_references();
}

/// `Runtime`'s memory sizes: 0 the most the heap can take, 1 what it takes
/// now, 2 what is free of that.
#[no_mangle]
pub extern "C" fn cvm_rt_heap_size(which: i64) -> i64 {
    let mut spaces = spaces();
    let end = END.load(Ordering::Relaxed);
    let size = match which {
        0 => spaces.measured().max,
        1 => end - spaces.start,
        _ => end - TOP.load(Ordering::Relaxed),
    };
    i64::try_from(size).unwrap_or(i64::MAX)
}

struct Copier {
    from: (usize, usize),
    top: usize,
    classes: Table,
    /// Slots that do not keep what they refer to alive.
    weak: Vec<*mut usize>,
}

impl Copier {
    /// Where the object at `p` is now: 0 when it was not reached.
    ///
    /// # Safety
    /// `p` is a value read from a reference slot.
    unsafe fn reached(&self, p: usize) -> usize {
        if p < self.from.0 || p >= self.from.1 {
            return p;
        }
        // SAFETY: an object in from-space has a mark word.
        let mark = unsafe { (p as *const usize).add(1).read() };
        if mark & 1 == 1 {
            mark & !1
        } else {
            0
        }
    }

    /// Clear the references to objects nothing else reached and, when a
    /// program waits for them, put them on the pending list.
    ///
    /// # Safety
    /// Every reachable object has been copied.
    unsafe fn clear_weak(&mut self, meta: &ImageMeta) {
        for slot in std::mem::take(&mut self.weak) {
            // SAFETY: slots of live objects; `referent` is a reference's
            // first field, `discovered` another of its fields.
            unsafe {
                let old = slot.read();
                let now = self.reached(old);
                slot.write(now);
                if old != 0 && now == 0 && meta.reference_handler != 0 {
                    let reference = slot as usize - REFERENT_OFFSET;
                    let next = PENDING.swap(reference, Ordering::AcqRel);
                    ((reference + meta.discovered_offset as usize) as *mut usize).write(next);
                }
            }
        }
    }

    /// Forward the reference in `slot` into to-space.
    ///
    /// # Safety
    /// `slot` holds null, a non-heap value, or a live object reference.
    unsafe fn forward(&mut self, slot: *mut usize) {
        // SAFETY: caller contract; from-space objects are live and parseable.
        unsafe {
            let p = slot.read();
            if p < self.from.0 || p >= self.from.1 {
                return;
            }
            let mark = (p as *mut usize).add(1);
            if mark.read() & 1 == 1 {
                slot.write(mark.read() & !1);
                return;
            }
            let size = size_of(p as *const u8, self.classes);
            std::ptr::copy_nonoverlapping(p as *const u8, self.top as *mut u8, size);
            mark.write(self.top | 1);
            slot.write(self.top);
            self.top += size;
        }
    }
}

impl Spaces {
    /// With `max` and `room` known.
    fn measured(&mut self) -> &mut Self {
        if self.room == 0 {
            let memory = crate::process::memory();
            self.room = memory / 4 * 3;
            if self.max == 0 {
                self.max = default_max_heap(memory);
            }
        }
        self
    }

    /// What a semispace with `used` bytes in use should take.
    fn wanted(&self, used: usize) -> usize {
        let roomy = used.saturating_mul(4).min(ROOMY);
        let wanted = used.saturating_mul(2).max(roomy).max(self.next_cap);
        wanted.min(self.max)
    }

    /// Copy the live objects into a fresh semispace with room for `need`.
    /// False when that exceeds the maximum heap: there is room for [`SPARE`].
    fn collect(&mut self, need: usize) -> bool {
        let used = TOP.load(Ordering::Relaxed) - self.start;
        let most = used.saturating_add(need).min(self.measured().max);
        // Room for everything that may turn out to live, and no more: the
        // allocator reuses the pages of small spaces.
        let len = most.max(used).max(self.next_cap);
        let live = self.copy_into(len + SPARE);
        let now = live.saturating_add(need);
        let fits = now <= self.max;
        let cap = if fits {
            self.next_cap = self.wanted(now);
            // The next collection's copy needs memory too.
            let spared = self.room.saturating_sub(live);
            self.next_cap.min(spared.max(now + now / 8)).min(len)
        } else {
            live + SPARE
        };
        END.store(self.start + cap, Ordering::Relaxed);
        fits
    }

    /// Cheney copy of everything reachable into a new space of `len` bytes;
    /// the live byte count.
    fn copy_into(&mut self, len: usize) -> usize {
        let to = space(len);
        let from = (self.start, END.load(Ordering::Relaxed));
        let meta = META.load(Ordering::Relaxed);
        let mut c = Copier {
            from,
            top: to,
            weak: Vec::new(),
            classes: Table(if meta.is_null() {
                std::ptr::null()
            } else {
                // SAFETY: installed by the image entry and never freed.
                unsafe { (*meta).classes }
            }),
        };
        if from.0 != 0 && !meta.is_null() {
            // SAFETY: the image tables describe exactly the reference slots.
            unsafe { scan_roots(&*meta, &mut c) };
        }
        let mut scan = to;
        while scan < c.top {
            let obj = scan as *mut u8;
            let classes = c.classes;
            // SAFETY: to-space holds complete copies of live objects.
            unsafe {
                let mut weak = std::mem::take(&mut c.weak);
                each_ref(obj, classes, |s| weak.push(s), |s| c.forward(s));
                c.weak = weak;
                scan += size_of(obj, classes);
            }
        }
        if !meta.is_null() {
            // SAFETY: the scan is done.
            unsafe { c.clear_weak(&*meta) };
        }
        // SAFETY: the scan is done and the interned strings were objects.
        crate::runtime::keep_interned(|s| unsafe { c.reached(s) });
        free_space(from.0, self.len);
        self.start = to;
        self.len = len;
        COLLECTIONS.fetch_add(1, Ordering::Relaxed);
        threads::drop_buffers();
        TOP.store(c.top, Ordering::Relaxed);
        c.top - to
    }
}

/// Forward every root: reference statics, image-object fields, frames.
///
/// # Safety
/// `meta` describes this image; compiled frames follow the safepoint table.
unsafe fn scan_roots(meta: &ImageMeta, c: &mut Copier) {
    // SAFETY: caller contract throughout.
    unsafe {
        c.forward(PENDING.as_ptr());
        if let Some((_, offsets)) = Table(meta.static_refs).find(0) {
            for &o in offsets {
                c.forward(meta.statics.offset(o as isize) as *mut usize);
            }
        }
        // shortcut: every writable image object is scanned on each
        // collection; a card table over `.craton.heap.rw` would scan only
        // the written ones once images carry large mutable heaps.
        let mut at = meta.objects;
        let end = meta.objects.add(meta.objects_len as usize);
        while at < end {
            let classes = c.classes;
            let mut weak = std::mem::take(&mut c.weak);
            each_ref(at, classes, |s| weak.push(s), |s| c.forward(s));
            c.weak = weak;
            at = at.add(size_of(at, classes));
        }
        for root in threads::roots() {
            match root {
                threads::Root::Slot(slot) => c.forward(slot),
                threads::Root::Frames(sp, fp) => walk_frames_from(meta, sp, fp, |f| {
                    f.site
                        .each_ref(|o| c.forward((f.fp as *mut u8).offset(o) as *mut usize));
                    true
                }),
            }
        }
    }
}

fn spaces() -> std::sync::MutexGuard<'static, Spaces> {
    SPACES.lock().unwrap_or_else(|p| p.into_inner())
}

/// A zeroed allocation of `size` bytes; may collect.
pub(crate) fn alloc(size: usize) -> *mut u8 {
    reserve(size);
    bump(size)
}

/// Ensure `size` bytes can then be taken by [`bump`] with no collection, or
/// throw `OutOfMemoryError`.
pub(crate) fn reserve(size: usize) {
    let size = size.checked_next_multiple_of(8).unwrap_or(usize::MAX - 7);
    let c = &current().ctx;
    if c.end.load(Ordering::Relaxed) - c.top.load(Ordering::Relaxed) >= size {
        return;
    }
    while !refill(c, size) {
        if threads::stop_world() {
            let enough = spaces().collect(size);
            let fits = refill(c, if enough { size } else { SPARE });
            debug_assert!(fits, "the collection made room");
            threads::start_world();
            announce_references();
            if !enough {
                throw_oom();
            }
            return;
        }
    }
}

/// Give buffer `c` at least `size` free bytes from the semispace, or
/// nothing when it has too few left.
fn refill(c: &threads::Context, size: usize) -> bool {
    let mut top = TOP.load(Ordering::Relaxed);
    loop {
        let end = END.load(Ordering::Relaxed);
        // The semispace's start is unknown here; its free part is a fair
        // measure of how much one thread may take.
        let free = end - top;
        let take = size.max(MAX_BUFFER.min(free / 64 & !7));
        if take > free {
            return false;
        }
        match TOP.compare_exchange_weak(top, top + take, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => {
                // Next to the old buffer: keep what is left of that too.
                if c.end.load(Ordering::Relaxed) != top {
                    c.top.store(top, Ordering::Relaxed);
                }
                c.end.store(top + take, Ordering::Relaxed);
                return true;
            }
            Err(now) => top = now,
        }
    }
}

/// Take `size` bytes reserved by [`reserve`].
pub(crate) fn bump(size: usize) -> *mut u8 {
    let c = &current().ctx;
    let p = c.top.load(Ordering::Relaxed);
    let top = p + size.next_multiple_of(8);
    debug_assert!(top <= c.end.load(Ordering::Relaxed));
    c.top.store(top, Ordering::Relaxed);
    p as *mut u8
}

/// Force a collection (tests).
#[cfg(test)]
pub(crate) fn collect_now() {
    spaces().collect(0);
}

/// Bytes allocated in the current semispace (tests).
#[cfg(test)]
pub(crate) fn used() -> usize {
    TOP.load(Ordering::Relaxed) - spaces().start
}

/// Make `$name` an entry that records the compiled caller's `rsp`/`rbp` in
/// the thread's context, then tail-jumps to `$target`.
macro_rules! anchored_entries {
    ($($name:ident => $target:path),* $(,)?) => {
        #[cfg(target_arch = "x86_64")]
        std::arch::global_asm!(
            $(
                concat!(".globl ", stringify!($name)),
                concat!(stringify!($name), ":"),
                "mov qword ptr [r15 + {sp}], rsp",
                "mov qword ptr [r15 + {fp}], rbp",
                concat!("jmp {", stringify!($name), "}"),
            )*
            sp = const std::mem::offset_of!(threads::Context, anchor_sp),
            fp = const std::mem::offset_of!(threads::Context, anchor_fp),
            $($name = sym $target,)*
        );
    };
}

anchored_entries! {
    cvm_rt_new => crate::runtime::new_object,
    cvm_rt_new_array => crate::runtime::new_array,
    cvm_rt_concat => crate::runtime::concat,
    cvm_rt_clone_array => crate::runtime::clone_array,
    cvm_rt_clone_object => crate::runtime::clone_object,
    cvm_rt_new_multi_array => crate::runtime::new_multi_array,
    cvm_rt_throw => crate::unwind::throw,
    cvm_rt_backtrace => crate::unwind::backtrace,
    cvm_rt_cast_message => crate::unwind::cast_message,
    cvm_rt_poll => crate::threads::poll,
    cvm_rt_monitor_enter => crate::monitors::monitor_enter,
    cvm_rt_wait => crate::monitors::wait,
    cvm_rt_sleep => crate::threads::sleep,
    cvm_rt_yield => crate::threads::yield_now,
    cvm_rt_wait_references => crate::gc::wait_references,
    cvm_rt_gc => crate::gc::collect_for_program,
    cvm_rt_park => crate::threads::park,
    cvm_rt_clinit_begin => crate::threads::clinit_begin,
    cvm_rt_syscall_blocking => crate::natives::syscall_blocking,
    cvm_rt_lookup => crate::natives::lookup,
}

#[cfg(test)]
mod tests;
