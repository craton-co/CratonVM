// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

// --- the `ExecutableBuffer` constructor ------------------------------------

impl crate::ExecutableBuffer {
    /// Allocate a buffer out of `arena` instead of out of its own OS mapping.
    ///
    /// Identical to [`crate::ExecutableBuffer::new`] in every externally
    /// visible respect except two, both stated here because the repository has
    /// a history of comments that drifted from their code:
    ///
    /// * **Capacity may be larger than asked for.** The buffer's capacity is
    ///   the block's PAGE-ROUNDED size, so a request for 5000 bytes yields a
    ///   buffer of 8192 (at 4 KiB pages). Codegen may use all of it. A method
    ///   that would have set `overflowed` a few hundred bytes past a tight
    ///   estimate therefore compiles here and does not there — a real
    ///   behavioural difference, acceptable only because the arena is
    ///   default-off and because the direction is permissive.
    /// * **`Drop` returns the block to the arena, not to the OS.** That happens
    ///   through [`free_executable`]'s address dispatch rather than through a
    ///   field on the buffer, because this change may not edit
    ///   `jit/src/lib.rs`.
    ///
    /// Everything else is deliberately the same call sequence as `new`:
    /// `COMMITTED_JIT_CODE_BYTES` is bumped by the capacity (so the code-cache
    /// cap sees arena bytes exactly as it sees mapped bytes) and the range is
    /// registered with `jit_code_regions` (so `validate_code_ptr` accepts
    /// pointers into it). Both use the SAME capacity `Drop` will later
    /// deregister and subtract, which is the property that keeps the accounting
    /// balanced.
    ///
    /// With `CRATONVM_JIT_CODE_ARENA` unset this delegates straight to `new`
    /// and the arena is never touched.
    pub fn new_in(arena: &JitArenaHandle, capacity: usize) -> Option<Self> {
        if !jit_code_arena_enabled() {
            return Self::new(capacity);
        }
        // The not-entrant tail rides on top of the request, as in `new`
        // (interpreter round i1 wave 22, lane L6): the block is at least
        // `capacity + NOT_ENTRANT_TAIL_RESERVE`, and the buffer's emit capacity
        // is the rounded block minus the tail.
        let request = capacity.checked_add(crate::NOT_ENTRANT_TAIL_RESERVE)?;
        let block = {
            let mut guard = arena.lock().unwrap_or_else(|e| e.into_inner());
            let Some(block) = guard.alloc(request) else {
                // Counted as OS_REFUSED, not NO_EXTENT_LARGE_ENOUGH, and that
                // is deliberate. [`JitCodeArena::alloc`]'s own contract says
                // its `None` means "size zero, rounding overflow, or the OS
                // refused even a standalone mapping — exactly the cases in
                // which `alloc_executable` would also answer `None`". The
                // arena never refuses for want of a free extent: when the free
                // lists and every region's bump room miss, it maps a new
                // region and then falls back to a standalone mapping. Labelling
                // this NO_EXTENT_LARGE_ENOUGH would put fragmentation's name on
                // an out-of-memory event and send an operator to
                // `external_fragmentation` for a condition that figure cannot
                // explain. See the doc on
                // `crate::code_alloc_failure::NO_EXTENT_LARGE_ENOUGH`.
                //
                // The lock is released first: the ledger is three relaxed
                // `fetch_add`s and has no business inside the arena's critical
                // section, which every compile thread contends for.
                drop(guard);
                crate::note_jit_code_alloc_failure(capacity, crate::code_alloc_failure::OS_REFUSED);
                return None;
            };
            // Must happen under the same lock as the allocation: a concurrent
            // free of a block in a region this allocation just created would
            // otherwise find no span and reach `platform_free` with an interior
            // address.
            publish_arena_spans(&guard, arena);
            block
        };
        let ptr = block.as_ptr();
        // The page-rounded size, not the request: `finalize` will call
        // `make_executable(ptr, mapped)`, and the W^X argument requires that
        // range to be exactly this block's pages. Codegen may use all of it
        // but the not-entrant tail.
        let mapped = block.size();
        let capacity = mapped.saturating_sub(crate::NOT_ENTRANT_TAIL_RESERVE);
        crate::COMMITTED_JIT_CODE_BYTES.fetch_add(capacity, std::sync::atomic::Ordering::Relaxed);
        // Poison recovered, as at every other use of this lock: skipping the
        // registration after an unrelated panic would make every
        // `validate_code_ptr` into this buffer fail.
        crate::note_code_mapping(ptr as usize, mapped);
        crate::jit_code_regions()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .register(ptr, mapped);
        Some(Self {
            ptr,
            len: 0,
            capacity,
            mapped,
            // An arena block is never coloured (JIT r23 wave 8): its code
            // starts at the block, and the block is the whole mapping.
            lead: 0,
            os_len: mapped,
            charged: capacity,
            overflowed: false,
            codegen_failed: None,
            wanted: 0,
            published: false,
            entered_unpublished: std::sync::atomic::AtomicBool::new(false),
            tag: "untagged",
            call_census: None,
        })
    }
}
