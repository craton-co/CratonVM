// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Allocation, type checks and monitors: `new`, `newarray`, `anewarray`, `multianewarray`, `checkcast`, `instanceof`, `monitorenter` and `monitorexit` in the single-pass backend's bytecode walk.
//!
//! Split out of `Compiler::compile_bytecode` (`bytecode_walk.rs`), which keeps
//! the walk loop and one dispatch `match` that routes each opcode to its
//! family (`jit-god-functions-and-request-side-channels-FIXED-20260912.md`).
//! The arms are the walk's own, moved unchanged except for how they leave the
//! walk: `continue` became `return WalkStep::Next(pc)` and `return x` became
//! `return WalkStep::Return(x)`.

use super::bytecode_walk::*;
use super::*;

impl Compiler {
    /// The allocation of a resolved `new`: the inline TLAB bump or the
    /// `new_object` helper, its safepoint and its OOM check. Leaves RAX = the
    /// object and pushes nothing — the `new` arm pushes it, and
    /// [`Self::materialize_sunk_alloc`] stores it into a sunk `new`'s slots.
    pub(super) fn emit_resolved_new_alloc(
        &mut self,
        class_id_raw: u32,
        num_fields: usize,
        needs_post_alloc_init: bool,
        has_finalizer: bool,
    ) {
        // HIGH-6 JIT audit (object_allocation/1000 3-5x gap):
        // emit an inline TLAB bump-pointer fast path when the
        // helper table is fully wired AND the class is small
        // enough to bump in a single LEA disp32 (< 256 bytes
        // total, which covers HashMap.Node, ArrayList$Itr,
        // and ~99% of common allocation sites). Larger
        // objects and the test-helper path (no `get_current_thread`
        // wired) fall through to the unconditional helper call.
        //
        // The inline path bumps `thread.tlab.cursor`, writes
        // `class_id` at obj_ptr+0, then tail-calls
        // `jit_post_tlab_init` to finish header + primitive
        // defaults + finalizer registration. The bump itself
        // is ~6 instructions; HotSpot achieves ~5-7. The
        // remaining work (hash mint, num_slots write, class-
        // metadata RwLock for primitive defaults) is in the
        // post-init helper — kept out of inline because
        // synthesising it would require per-field descriptor
        // plumbing that isn't currently in `new_info`.
        // gcf f2/p (`GenR4W6AllocRateProbe`'s battery rows `tail_sink`,
        // `tail_sink_off`, `w1_allocrate_2` time out at 300 s): `needs_post_alloc_init`
        // is the LEGACY shape's question -- a `long`/`float`/`double` field's
        // typed zero is a 16-byte `Value` cell with a non-zero tag, which a
        // zeroed body does not hold, so the class keeps `jit_post_tlab_init`
        // and is not inline-eligible at all (`helper_is_noop`). A class that
        // allocates COMPACT here (`compact_tlab_total_size`, the predicate
        // `emit_inline_tlab_new` itself bakes, behind the same layout-replace
        // guard) stores those fields tagless (`write_compact_field`), and their
        // typed zero IS zero bytes: the inline bump's zeroed body is already
        // correct. Keeping the flag cost every compiled `new` of such a class a
        // full `jit_new_object` call -- `new Node(long, int, int[])` in that
        // probe, 6 005 631 helper allocations (`TLAB object shapes:
        // compact=6005631`) for 6 M `new`s on a pre-built binary, ~1.3 us per
        // iteration against HotSpot's 26 ns on the same box. Only a class that
        // has no finalizer is affected, so the `(true, true)` row an
        // UNINITIALISED class reports (`jit_new_site_flags`) is never changed
        // (`<clinit>` stays the helper's). `CRATONVM_JIT_COMPACT_NEW_ZERO_PRIM=0`
        // restores the legacy flag.
        let needs_post_alloc_init = needs_post_alloc_init
            && !(!has_finalizer
                && super::objects::compact_new_zero_prim_enabled()
                && cratonvm_types::compact_tlab_total_size(class_id_raw, num_fields).is_some());
        let total_size = HEADER_SIZE + num_fields * SLOT_SIZE;
        // `total_size` here is the legacy upper bound used only
        // for the <=256 inline-eligibility gate; the compact body
        // is smaller, so a legacy fit implies a compact fit.
        // `emit_inline_tlab_new` computes the real compact size +
        // writes array_length/GC_FLAG_COMPACT inline.
        // The pure inline path publishes a complete canonical
        // header before advancing the TLAB cursor and cannot
        // call into GC. Enable that safe subset by default.
        // Body clearing makes int-family typed zeroes safe in
        // the pure inline path. Sites requiring non-zero Value
        // tags (long/float/double) or finalizer registration
        // retain the helper path unless explicitly opted in.
        //
        // (Restored 2026-07-14: merge 96a1d0c2 resolved this
        // region to the pre-0ee32e122 opt-in gate — reverting
        // "Optimize Binary Trees allocation and recursion" and
        // regressing bt18 1.9s→6.0s. The old "not yet safe
        // with the precise moving young collector" rationale
        // belonged to the pre-redesign inline path; the
        // current one completes the header before the cursor
        // advance, which is what made default-on safe.)
        // Whether the post-init helper would have anything to
        // do: this is the INLINE-ELIGIBILITY question, and it
        // is about the class alone.
        let helper_is_noop = !needs_post_alloc_init && !has_finalizer;
        // Whether we may actually drop the call. A collector
        // whose sweep is driven by an allocation-base registry
        // rather than by walking the chunk (ZGC) has to be told
        // about every object, and this helper is the only place
        // an inline allocation can tell it -- an unannounced
        // object is not an object to `is_object_address`, and
        // its first use as a receiver decodes as `null`. So the
        // call stays, and only the bump is inlined.
        let skip_helper = helper_is_noop && !cratonvm_types::jit_tlab_registration_required();
        let can_inline = !false
                // The opt-in may widen past `helper_is_noop`, but never to
                // `(true, true)`: that is the only row an UNINITIALISED class
                // reports, and inlining it would skip `<clinit>`
                // (r11w3-lower-single-pass-enable-inline-new-skips-clinit).
                && (helper_is_noop
                    || (false && !(needs_post_alloc_init && has_finalizer)))
                && self.helpers.get_current_thread != 0
                && self.helpers.tlab_post_init != 0
                && self.helpers.new_object != 0
                && total_size <= 256
                && self.needs_heap; // need vm_ptr in heap_local slot

        // Round-8 wave-3: defensive callee-saved spill
        // before the `new` safepoint (both inline TLAB
        // and slow-path helper can reach GC via
        // jit_post_tlab_init / new_object).
        //
        // ...but only the paths that CALL one of those can. With
        // `skip_helper` the inline arm emits no call at all
        // between here and the merge point, so no collector can
        // observe this frame on it, and the blind full-GPR half
        // of the spill is dead there. Ask for it to be sunk onto
        // the allocation's slow-path edges instead; the request
        // degrades to the full spill if the safepoint emitter
        // cannot honour it. `inline_tlab_new_enabled()` is part
        // of the condition because its opt-out turns the inline
        // arm back into a bare `new_object` call.
        //
        // zt t11/ca3 (`CRATONVM_JIT_ZGC_ALLOC_SPILL_SINK`, opt-in): on ZGC a
        // post-init no-op class takes the announce arm, whose inline start-bit
        // store makes no call either; with the switch its refusals call the
        // announce helper on their own out-of-line edge, which first stores
        // the withheld registers (`emit_inline_tlab_new_with`; zt t12/ca4), so
        // the fast path has no call. Its fast path also writes RCX, RDX, R8
        // and R9, which the safepoint keeps (`ZGC_ALLOC_FAST_PATH_CLOBBERS`).
        let sink_post_init = super::objects::tlab_post_init_mode(
            skip_helper,
            helper_is_noop,
            self.helpers.zgc_note_tlab_object,
        );
        let zgc_announce_sink = can_inline
            && sink_post_init == super::objects::TlabPostInit::ZgcAnnounce
            && super::objects::zgc_alloc_spill_sink_site_ok();
        self.sink_alloc_blind_spill = alloc_spill_sink_enabled()
            && can_inline
            && (skip_helper || zgc_announce_sink)
            && inline_tlab_new_enabled()
            && (self.jit_thread_slot_off != 0 || jit_thread_tls_disp() != 0);
        self.sink_alloc_zgc_announce = self.sink_alloc_blind_spill && zgc_announce_sink;
        if self.sink_alloc_blind_spill {
            self.emit_pre_safepoint_spill_args_published(true, true);
        } else {
            self.emit_pre_safepoint_spill();
        }
        if can_inline {
            // CRIT-2 — when neither primitive-init nor
            // finalizer registration is required, skip
            // the `jit_post_tlab_init` helper and write
            // identity_hash/num_slots inline. Most JDK
            // micro-objects (HashMap.Node, ArrayList$Itr,
            // Iterator chains, all-reference field
            // bearers) hit this fast path. The
            // resolution of these flags currently
            // requires extending `cp_new_resolver` (see
            // the `new_info` doc in `jit/src/lib.rs`),
            // so the conservative default `(true,true)`
            // keeps the helper call in place for now.
            // Under ZGC (`skip_helper` false only because the
            // collector must be told) a no-op class takes the thin
            // announce helper when the VM wired one; anything else
            // keeps `tlab_post_init`. Round 9 wave 4.
            let post_init = super::objects::tlab_post_init_mode(
                skip_helper,
                helper_is_noop,
                self.helpers.zgc_note_tlab_object,
            );
            // zt t10/ca2 (`CRATONVM_ZGC_JIT_POST_INIT_REGISTER_FIRST`,
            // opt-in): on ZGC a `Helper` class registers before the commit.
            let post_init = super::objects::tlab_post_init_register_first_of(
                post_init,
                cratonvm_types::jit_tlab_registration_required(),
                self.helpers.zgc_note_tlab_object,
                super::objects::zgc_post_init_register_first_enabled(),
            );
            self.emit_inline_tlab_new(class_id_raw, num_fields, post_init);
        } else {
            // Slow path: full helper-call dispatch. Used when
            //   - the helper table is partial (tests),
            //   - the object exceeds 256 bytes (rare —
            //     HotSpot also bails on these),
            //   - or the method's prologue did not stash
            //     `vm_ptr` in a frame slot.
            crate::runtime_lowering::emit_new_object_stub(
                &mut self.buf,
                self.heap_local_offset,
                self.helpers.new_object,
                class_id_raw,
                num_fields,
                self.helpers.frame_record,
            );
            self.emit_identity_after_shared_stub();
        }
        // The withheld half of the blind spill must have been
        // emitted by now — the only consumer is the arm above.
        // Fail the compile closed rather than ship a safepoint
        // whose spill is missing the withheld registers (eleven,
        // or seven at a ZGC announce site): an unspilled
        // register-resident oop is a reclaimed live object, and
        // the cost of bailing is one interpreted method.
        if self.deferred_alloc_blind_spill {
            self.deferred_alloc_blind_spill = false;
            // zt t12/x9: and its ZGC clobber-set acknowledgement.
            self.deferred_alloc_zgc_announce = false;
            self.fail("singlepass-codegen/alloc-spill-sink-unconsumed");
        }
        // T1.1.a — `new` is a GC-triggering safepoint.
        // Emit an oop map for the slots that were live
        // BEFORE the call (the return value hasn't
        // been pushed yet, so the stack state here
        // reflects the surviving operands). Both arms
        // (inline and slow) may trigger GC: the inline
        // path's post-init helper can grow the
        // finalizer queue and the slow path obviously
        // can young-GC.
        // Unless the slow edge already emitted it at its call, together with
        // the shadow reload it pairs with (the fast path published nothing).
        if !std::mem::take(&mut self.alloc_safepoint_on_slow_edge) {
            self.emit_oop_map_for_safepoint();
        }
        if std::mem::take(&mut self.deferred_alloc_shadow_push) {
            self.fail("singlepass-codegen/alloc-shadow-push-unconsumed");
        }
        // Heap-exhaustion guard: both the inline-TLAB slow path
        // and the slow-path helper return the 0/null sentinel on
        // OOM (jit_new_object -> jit_alloc_oom). Bail before the
        // null is pushed and dereferenced by a following
        // getfield/putfield. (Scalar-replaced `new` never reaches
        // here, so its dummy-zero push is unaffected.)
        self.emit_post_alloc_oom_check();
    }

    // ── Allocation sinking ─────────────────────────────────────────────
    //
    // javac compiles `new C(a(), b())` as `new C; dup; <a()>; <b()>;
    // invokespecial C.<init>`, so the object exists — and is a live reference
    // every call in between must publish to the collector — for the whole time
    // its arguments are being computed. Nothing can observe it in that window:
    // an uninitialized object can only be moved around the operand stack and
    // handed to its `<init>` (JVMS §4.10.1.9). So the allocation can happen at
    // the `invokespecial` instead, which is where the object is first used.
    //
    // `new; dup` pushes two zeroed, unmarked placeholder slots and records a
    // `PendingAllocSink`. Before each later instruction, the walk asks
    // `alloc_sink_may_pass`; the first instruction that is not a plain push,
    // `int` arithmetic, or this method's own recursive call — or that would
    // consume a placeholder, or joins control flow, or sits in a try range —
    // gets `materialize_sunk_alloc` first, which allocates exactly as `new`
    // would have and stores the object into both slots. In `new C(a(), b())`
    // that is the `invokespecial`.
    //
    // A frame state captured while the allocation is pending (the recursive
    // call's deopt snapshot) describes the placeholders as a virtual object
    // with default fields and a second reference to it, so a resume
    // materializes the same uninitialized object the interpreter's `new`
    // would have made. Only classes whose allocation needs no typed-zero
    // initialization and no finalizer registration are sunk.
    //
    // The two things this changes are unobservable to a Java program: which
    // calls see the half-built object as a live root, and the order of an
    // `OutOfMemoryError` relative to the argument calls' side effects (a
    // `VirtualMachineError`, which JVMS §6.3 lets the VM raise at any point).
    // `CRATONVM_JIT_ALLOC_SINK=0` turns it off.

    /// Start a sunk allocation at the `new` at `pc`, if its shape allows.
    /// Returns `true` when it did — the caller then continues after the `dup`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_sink_alloc(
        &mut self,
        code: &[u8],
        pc: usize,
        branch_targets: &[bool],
        class_id_raw: u32,
        num_fields: usize,
        needs_post_alloc_init: bool,
        has_finalizer: bool,
    ) -> bool {
        if !super::licm::alloc_sink_enabled()
            || self.pending_alloc_sink.is_some()
            || needs_post_alloc_init
            || has_finalizer
            || self.precise_exception_frames
            || code.get(pc + 3) != Some(&0x59)
            || branch_targets.get(pc + 3).is_none_or(|&t| t)
            || self.pc_is_protected(pc)
            || self.pc_is_protected(pc + 3)
            || !self.alloc_sink_passes_a_call(code, pc + 4, branch_targets)
        {
            return false;
        }
        let idx = self.stack.len();
        self.emit_xor_reg_self(RAX);
        for _ in 0..2 {
            match self.push_stack() {
                Some(StackSlot::Frame(off)) => self.emit_store_local(off, RAX),
                _ => {
                    self.fail("singlepass-codegen/alloc-sink-placeholder");
                    return true;
                }
            }
        }
        // The skipped `dup` starts where the placeholders end.
        self.pc_to_native[pc + 3] = self.buf.pos() as i32; // Cast: x86-64 immediate encoding
        self.pending_alloc_sink = Some(PendingAllocSink {
            new_pc: pc,
            idx,
            class_id_raw,
            num_fields,
        });
        true
    }

    /// Could the unrowed `invokestatic` at `pc` start an adapter run the
    /// `invokestatic` arm folds into `jit_lambda_int_to_double`
    /// (`lambda_int_to_double_proven` and the run's opcode bytes)? Such a site
    /// is not this method's own recursive call, whatever its missing rows
    /// suggest, so a sunk allocation must not be carried past it. The
    /// structural form of what was an `org/elasticsearch/tdigest/` method-label
    /// screen (interpreter round i1 wave 10); a superset of the runs the arm
    /// actually folds, which only ever stops the sinking earlier.
    fn lambda_int_to_double_run_may_start(&self, code: &[u8], pc: usize) -> bool {
        self.lambda_int_to_double_proven
            && code.get(pc + 3) == Some(&0xb9)
            && code.get(pc + 8) == Some(&0xc0)
            && code.get(pc + 11) == Some(&0xb6)
    }

    /// May the instruction at `pc` run while a sunk allocation is pending?
    /// `true` only for an instruction that can neither observe nor consume
    /// the placeholders and captures no frame state except through
    /// `build_frame_state_at`, which describes them.
    pub(super) fn alloc_sink_may_pass(
        &self,
        code: &[u8],
        pc: usize,
        branch_targets: &[bool],
    ) -> bool {
        let Some(p) = self.pending_alloc_sink else {
            return true;
        };
        if branch_targets.get(pc).is_none_or(|&t| t) || self.pc_is_protected(pc) {
            return false;
        }
        // Entries at `floor` and above are the argument values; an
        // instruction may pop only those.
        let floor = p.idx + 2;
        let len = self.stack.len();
        match code[pc] {
            // aconst_null, iconst_*, bipush, sipush, iload, aload, iload_n, aload_n.
            0x01..=0x08 | 0x10 | 0x11 | 0x15 | 0x19 | 0x1a..=0x1d | 0x2a..=0x2d => true,
            // iinc: no stack effect.
            0x84 => true,
            // ineg.
            0x74 => len > floor,
            // iadd isub imul ishl ishr iushr iand ior ixor.
            0x60 | 0x64 | 0x68 | 0x78 | 0x7a | 0x7c | 0x7e | 0x80 | 0x82 => len >= floor + 2,
            // This method's own recursive call: the arm `walk_invokestatic`
            // takes with no invoke info, no direct-call row and no splice. Its
            // deopt snapshot goes through `build_frame_state_at`. A door's
            // self-call MARKER row (t1 wave 3, lane X) is not a routing row.
            0xb8 => {
                !self.invoke_info_idx.contains_key(&pc)
                    && !self.has_routing_direct_row(pc)
                    && !self.inline_sites.contains_key(&pc)
                    && !self.lambda_int_to_double_run_may_start(code, pc)
                    && len >= floor + self.num_params
            }
            _ => false,
        }
    }

    /// Would sinking the `new` whose `dup` ends at `from` carry it past a
    /// recursive call? The opcodes [`Self::alloc_sink_may_pass`] admits, read
    /// ahead without the stack-depth half of that test (which only ever makes
    /// the real walk stop earlier). With no call to pass, sinking would only
    /// add the placeholders' stores — `new C()`, `new C(null, null)`.
    fn alloc_sink_passes_a_call(&self, code: &[u8], from: usize, branch_targets: &[bool]) -> bool {
        let mut pc = from;
        while let Some(&op) = code.get(pc) {
            if branch_targets.get(pc).is_none_or(|&t| t) || self.pc_is_protected(pc) {
                return false;
            }
            match op {
                0x01..=0x08
                | 0x10
                | 0x11
                | 0x15
                | 0x19
                | 0x1a..=0x1d
                | 0x2a..=0x2d
                | 0x84
                | 0x74
                | 0x60
                | 0x64
                | 0x68
                | 0x78
                | 0x7a
                | 0x7c
                | 0x7e
                | 0x80
                | 0x82 => {}
                0xb8 => {
                    return !self.invoke_info_idx.contains_key(&pc)
                        && !self.has_routing_direct_row(pc)
                        && !self.inline_sites.contains_key(&pc)
                        && !self.lambda_int_to_double_run_may_start(code, pc)
                }
                _ => return false,
            }
            let Some(len) = crate::bytecode_analysis::insn_len(code, pc) else {
                return false;
            };
            pc += len;
        }
        false
    }

    /// Allocate a pending sunk `new` here and store it into both of its
    /// operand-stack slots. A no-op when nothing is pending.
    pub(super) fn materialize_sunk_alloc(&mut self) -> bool {
        let Some(p) = self.pending_alloc_sink.take() else {
            return true;
        };
        self.flush_scratch_registers();
        // An allocation failure is the `new`'s, not this instruction's.
        let at = self.dbg_last_pc;
        self.dbg_last_pc = p.new_pc;
        self.emit_resolved_new_alloc(p.class_id_raw, p.num_fields, false, false);
        self.dbg_last_pc = at;
        for i in [p.idx, p.idx + 1] {
            match self.stack.get(i).copied() {
                Some(StackSlot::Frame(off)) => {
                    self.emit_store_local(off, RAX);
                    self.stack_oop_marks[i] = true;
                }
                _ => {
                    self.fail("singlepass-codegen/alloc-sink-slot-moved");
                    return false;
                }
            }
        }
        true
    }

    /// Is operand-stack entry `i` a sunk allocation's placeholder right now?
    /// `Some(true)` for the `new` result, `Some(false)` for its `dup`.
    pub(super) fn sunk_alloc_placeholder(&self, i: usize) -> Option<(bool, PendingAllocSink)> {
        let p = self.pending_alloc_sink?;
        if i == p.idx {
            Some((true, p))
        } else if i == p.idx + 1 {
            Some((false, p))
        } else {
            None
        }
    }

    /// Lower one bytecode of this family at `pc`. The result is the pc the walk
    /// continues at, or the value `compile_bytecode` returns.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn walk_object(
        &mut self,
        code: &[u8],
        code_len: usize,
        op: u8,
        mut pc: usize,
        _dead: &mut bool,
        branch_targets: &[bool],
    ) -> WalkStep {
        match op {
            // newarray — allocate a new primitive array
            0xbc => {
                self.flush_scratch_registers();
                let atype = code[pc + 1] as i32; // Widening: always safe
                let count_slot = self.pop_stack();
                // Round-8 wave-3: defensive callee-saved spill
                // before any GC-triggering CALL.
                //
                // Emitted BEFORE the fast path, not between it and the
                // helper, because both arms merge into one oop map below
                // and the spill has to cover the edge that calls. The
                // inline arm never calls, so it pays stores it does not
                // need — the `new` arm's `sink_alloc_blind_spill` is the
                // machinery for withholding them, and wiring an array-
                // shaped request into it is a separate change from giving
                // arrays a bump at all.
                self.emit_pre_safepoint_spill_before_helper_call();
                // The inline TLAB bump, with `helpers.newarray` as its own
                // slow path. Declines (and emits nothing) for a shape it
                // cannot serve, leaving the unconditional call below.
                //
                // `ArrayElementType`'s discriminants ARE the JVM `atype`
                // values (`Boolean = 4` … `Long = 11`), which is what makes
                // `array_element_type_from_tag` the decode here; an
                // unrecognised tag yields `None` and keeps the call, the
                // same outcome `jit_newarray`'s own `_ => return 0` arm has.
                // Cast: an `atype` is one bytecode operand byte.
                let inlined = cratonvm_types::array_element_type_from_tag(atype as u8)
                    .map(|elem| self.emit_inline_tlab_newarray(elem, atype, None, count_slot))
                    .unwrap_or(false);
                if !inlined {
                    // Load heap pointer → ARG_REGS[0]
                    self.emit_load_vm_context(ARG_REGS[0]);
                    // atype immediate → ARG_REGS[1]
                    self.emit_mov_imm32_sx(ARG_REGS[1], atype);
                    // count → ARG_REGS[2]
                    self.load_slot_to_reg(ARG_REGS[2], count_slot);
                    cratonvm_jit_api::assert_helper_call_shape!(
                        "newarray",
                        int_args = 3,
                        returns_value = true
                    );
                    self.emit_call_absolute(self.helpers.newarray);
                    super::inlining::record_inline_frame_row(self.buf.pos(), self.cur_bc_pc);
                }
                // T1.1.a — `newarray` is a GC-triggering safepoint.
                self.emit_oop_map_for_safepoint();
                // Heap-exhaustion guard: a null result means OOM (the helper
                // stashed an OutOfMemoryError). Bail before the null is pushed
                // and dereferenced by a following `arraylength`/store.
                self.emit_post_alloc_oom_check();
                self.push_from_rax();
                // A primitive array header is still an object reference.
                self.mark_top_as_oop();
                pc += 2;
            }

            // new — allocate a new Java object (heap allocation via helper)
            // Scalar replacement: if the object doesn't escape, store fields
            // in the JIT frame instead of heap-allocating.
            0xbb => {
                if let Some(sr_obj) = self.scalar_replaced.get(&pc).cloned() {
                    // Scalar-replaced: zero-initialize field slots in the frame
                    self.emit_xor_reg_self(RAX);
                    for i in 0..sr_obj.num_fields {
                        let field_off = sr_obj.field_base_offset + (i as i32) * (SLOT_SIZE as i32); // Cast: x86-64 immediate encoding
                        self.emit_store_local(field_off, RAX);
                        self.emit_store_local(field_off + 8, RAX);
                    }
                    // Push a dummy zero "object reference" — never dereferenced
                    self.push_from_rax();
                    pc += 3;
                } else {
                    self.flush_scratch_registers();
                    // MED-4 / Fix 3 — O(1) pc-indexed lookup.
                    let resolved = self.new_info_idx.get(&pc).map(|&i| self.new_info[i]);
                    let (_, class_id_raw, num_fields, needs_post_alloc_init, has_finalizer) =
                        match resolved {
                            Some(info) => info,
                            None => {
                                // Not compile-time resolvable: the target
                                // class was not loaded when this method was
                                // compiled (the cold `throw new
                                // SomeException(...)` shape). Emit the
                                // CP-indexed helper, which resolves +
                                // initialises + allocates at run time, the
                                // way the interpreter's 0xbb handler does.
                                // No compile-time class knowledge exists
                                // here, so neither the inline TLAB bump nor
                                // scalar replacement applies — this site is
                                // always the helper call, which is exactly
                                // right for a branch that is (by hypothesis)
                                // cold.
                                let Some(&i) = self.new_deferred_idx.get(&pc) else {
                                    return WalkStep::Return(false);
                                };
                                let (_, holder_class_id, cp_idx) = self.new_deferred_info[i];
                                if self.helpers.new_object_cp == 0 || !self.needs_heap {
                                    return WalkStep::Return(false);
                                }
                                // Interpreter round i1 wave 44, lane L2: a
                                // withdrawn body leaves before the helper, at
                                // this `new` (`emit_cp_helper_exit_site`).
                                self.emit_cp_helper_exit_site(
                                    pc,
                                    branch_targets.get(pc).copied().unwrap_or(true),
                                );
                                self.emit_pre_safepoint_spill();
                                crate::runtime_lowering::emit_new_object_cp_stub(
                                    &mut self.buf,
                                    self.heap_local_offset,
                                    self.helpers.new_object_cp,
                                    holder_class_id,
                                    cp_idx,
                                    self.helpers.frame_record,
                                );
                                self.emit_identity_after_shared_stub();
                                // Same post-call contract as the resolved
                                // arm below: GC-triggering safepoint, then
                                // the 0/null sentinel guard (the helper
                                // reports a failed class resolution,
                                // `<clinit>` failure or OOM by stashing a
                                // pending exception and returning 0).
                                self.emit_oop_map_for_safepoint();
                                self.emit_post_alloc_oom_check();
                                self.push_from_rax();
                                self.mark_top_as_oop();
                                pc += 3;
                                return WalkStep::Next(pc);
                            }
                        };

                    // Allocation sinking: allocate at the constructor call
                    // instead. See `materialize_sunk_alloc`.
                    if self.try_sink_alloc(
                        code,
                        pc,
                        branch_targets,
                        class_id_raw,
                        num_fields,
                        needs_post_alloc_init,
                        has_finalizer,
                    ) {
                        pc += 4;
                        return WalkStep::Next(pc);
                    }
                    self.emit_resolved_new_alloc(
                        class_id_raw,
                        num_fields,
                        needs_post_alloc_init,
                        has_finalizer,
                    );
                    self.push_from_rax();
                    // The result is an object reference.
                    self.mark_top_as_oop();
                    pc += 3;
                }
            }

            // anewarray — allocate a new reference array via helper
            0xbd => {
                self.flush_scratch_registers();
                // MED-4 / Fix 3 — O(1) pc-indexed lookup.
                let resolved = self
                    .anewarray_info_idx
                    .get(&pc)
                    .map(|&i| self.anewarray_info[i]);
                let (_, component_class_id_raw) = match resolved {
                    Some(info) => info,
                    None => {
                        // Component class not loaded at compile time — the
                        // `anewarray` sibling of the deferred `new` arm
                        // above. Emit the CP-indexed helper, which resolves
                        // the component class at run time and then does
                        // exactly what `jit_anewarray_object` does.
                        let Some(&i) = self.anewarray_deferred_idx.get(&pc) else {
                            return WalkStep::Return(false); // genuinely unresolvable — bail
                        };
                        let (_, holder_class_id, cp_idx) = self.anewarray_deferred_info[i];
                        if self.helpers.anewarray_object_cp == 0 || !self.needs_heap {
                            return WalkStep::Return(false);
                        }
                        // Interpreter round i1 wave 44, lane L2: a withdrawn
                        // body leaves before the helper, at this `anewarray`,
                        // its length still on the stack
                        // (`emit_cp_helper_exit_site`).
                        self.emit_cp_helper_exit_site(
                            pc,
                            branch_targets.get(pc).copied().unwrap_or(true),
                        );
                        let count_slot = self.pop_stack();
                        // jit_anewarray_object_cp(vm, holder_class_id, cp_idx, length)
                        self.emit_load_vm_context(ARG_REGS[0]);
                        // The holder with the code's constant-pool stamp
                        // (`crate::cp_holder_word`; interpreter round i1 wave
                        // 20, lane L1).
                        let holder_word = crate::cp_holder_word(holder_class_id) as i64; // Cast: the packed word as an imm64 bit pattern
                        self.emit_mov_imm64(ARG_REGS[1], holder_word);
                        self.emit_mov_imm32_sx(ARG_REGS[2], cp_idx as i32); // Cast: x86-64 immediate encoding
                        self.load_slot_to_reg(ARG_REGS[3], count_slot);
                        self.emit_pre_safepoint_spill_before_helper_call();
                        cratonvm_jit_api::assert_helper_call_shape!(
                            "anewarray_object_cp",
                            int_args = 4,
                            returns_value = true
                        );
                        self.emit_call_absolute(self.helpers.anewarray_object_cp);
                        // Resolution can run a user `ClassLoader.loadClass`,
                        // i.e. arbitrary Java on this thread — republish the
                        // frame afterwards exactly as `emit_new_object_stub`
                        // does for the `new` side.
                        crate::runtime_lowering::emit_post_call_frame_republish(
                            &mut self.buf,
                            self.helpers.frame_record,
                        );
                        self.emit_identity_after_shared_stub();
                        self.emit_oop_map_for_safepoint();
                        self.emit_post_alloc_oom_check();
                        self.push_from_rax();
                        self.mark_top_as_oop();
                        pc += 3;
                        return WalkStep::Next(pc);
                    }
                };
                let count_slot = self.pop_stack();
                // zr z3/ja: on ZGC the inline TLAB bump for a reference array,
                // `helpers.anewarray_object` as its own slow path
                // (`CRATONVM_JIT_INLINE_TLAB_ANEWARRAY`, default ON, `=0`
                // kills it). The spill comes first, as in the `newarray` arm
                // above: both arms merge into the one oop map below. On every
                // other collector the arm is not offered and this site emits
                // exactly the bytes it did before.
                let zgc_ref_arm = cratonvm_types::jit_tlab_registration_required();
                let inlined = zgc_ref_arm && {
                    self.emit_pre_safepoint_spill_before_helper_call();
                    self.emit_inline_tlab_newarray(
                        cratonvm_types::ArrayElementType::Reference,
                        0,
                        Some(component_class_id_raw),
                        count_slot,
                    )
                };
                if !inlined {
                    // jit_anewarray_object(heap, component_class_id_raw, length) → i64 array ptr
                    self.emit_load_vm_context(ARG_REGS[0]);
                    self.emit_mov_imm32_sx(ARG_REGS[1], component_class_id_raw as i32); // Cast: x86-64 immediate encoding
                    self.load_slot_to_reg(ARG_REGS[2], count_slot);
                    // Round-8 wave-3: defensive callee-saved spill
                    // before any GC-triggering CALL. On ZGC it was already
                    // emitted ahead of the (declined) inline arm.
                    if !zgc_ref_arm {
                        self.emit_pre_safepoint_spill_before_helper_call();
                    }
                    cratonvm_jit_api::assert_helper_call_shape!(
                        "anewarray_object",
                        int_args = 3,
                        returns_value = true
                    );
                    self.emit_call_absolute(self.helpers.anewarray_object);
                }
                // T1.1.a — `anewarray` is a GC-triggering safepoint.
                self.emit_oop_map_for_safepoint();
                // Heap-exhaustion / negative-length guard: jit_anewarray_object
                // returns the 0/null sentinel on OOM (-> jit_alloc_oom) or on
                // a negative length (-> jit_negative_array_size). Bail before
                // the null is pushed and dereferenced.
                self.emit_post_alloc_oom_check();
                self.push_from_rax();
                // The result is a reference array — an object reference.
                self.mark_top_as_oop();
                pc += 3;
            }

            // checkcast (0xc0) — type check (pass-through or exception)
            0xc0 => {
                self.flush_scratch_registers();
                // Look up resolved typecheck info for this PC
                // MED-4 / Fix 3 — O(1) pc-indexed lookup.
                let (_, name_ptr, name_len) = self
                    .typecheck_info_idx
                    .get(&pc)
                    .map(|&i| self.typecheck_info[i])
                    .unwrap_or((pc, std::ptr::null(), 0));
                // A site with no resolved target cannot be compiled
                // correctly: `jit_checkcast` has no class to test against
                // and answers with a silent null, which turns an object
                // into `null` instead of passing it or throwing. Stay
                // interpreted. The height is unchanged (pop one, push one),
                // so the model stays plausible until the post-loop check.
                if name_ptr.is_null() || name_len == 0 {
                    self.fail("singlepass-codegen/checkcast-unresolved-site");
                    pc += 3;
                    return WalkStep::Next(pc);
                }

                self.emit_checkcast_site(pc, name_ptr, name_len);
                pc += 3;
            }

            // instanceof (0xc1) — type check (returns 0 or 1)
            0xc1 => {
                self.flush_scratch_registers();
                // Look up resolved typecheck info for this PC
                // MED-4 / Fix 3 — O(1) pc-indexed lookup.
                let (_, name_ptr, name_len) = self
                    .typecheck_info_idx
                    .get(&pc)
                    .map(|&i| self.typecheck_info[i])
                    .unwrap_or((pc, std::ptr::null(), 0));
                // Same as `checkcast`: with no resolved target the helper
                // answers `false` for every object, a wrong answer rather
                // than a missing one. Stay interpreted.
                if name_ptr.is_null() || name_len == 0 {
                    self.fail("singlepass-codegen/instanceof-unresolved-site");
                    pc += 3;
                    return WalkStep::Next(pc);
                }

                if let Some(step) = self.try_fused_instanceof_branch(
                    code,
                    code_len,
                    pc,
                    branch_targets,
                    name_ptr,
                    name_len,
                ) {
                    return step;
                }
                self.emit_instanceof_site(pc, name_ptr, name_len);
                pc += 3;
            }

            // multianewarray — allocate a multi-dimensional array, any arity
            0xc5 => {
                self.flush_scratch_registers();
                let _cp_hi = code[pc + 1];
                let _cp_lo = code[pc + 2];
                let ndims = code[pc + 3] as usize; // Widening: always safe
                                                   // `jit_scan` admits 1..=MAX_JIT_MULTIANEWARRAY_DIMS and
                                                   // refuses everything else, but a `debug_assert!` is no guard
                                                   // in a release build: a site that reached here with a
                                                   // different arity would pop the wrong number of counts and
                                                   // leave the stack model out of step (round 9 wave 6,
                                                   // x64misc6). The two gates move together on purpose — this
                                                   // one is the one that must not be wrong.
                if ndims == 0
                    || ndims > crate::x64::bytecode_compat::MAX_JIT_MULTIANEWARRAY_DIMS
                    || self.stack.len() < ndims
                {
                    self.fail("singlepass-codegen/multianewarray-arity");
                    return WalkStep::Return(false);
                }

                // The packed `(holder_class_id | cp_idx << 32)` site
                // descriptor for this pc. The helper resolves the array
                // class from it at run time, loader-faithfully, through the
                // same `interpreter::multianewarray_alloc` the interpreter
                // uses — so both tiers stamp the same component classes
                // into the allocated levels.
                //
                // This used to be a bare leaf element-type code, which
                // carried no class at all; the helper then allocated every
                // level with `ClassId(0)` and a compiled `new String[a][b]`
                // came back as `[Ljava.lang.Object;`. A site with no entry
                // cannot be compiled correctly at all now (there is no
                // "default" array class), so bail rather than emit a call
                // that would allocate the wrong type.
                let Some(&(_, site)) = self.multianewarray_info.iter().find(|(p, _)| *p == pc)
                else {
                    return WalkStep::Return(false);
                };

                // Interpreter round i1 wave 44, lane L2: a withdrawn body
                // leaves before the helper, at this `multianewarray`, its
                // dimensions still on the stack (`emit_cp_helper_exit_site`).
                // Before the spill below, which only copies registers out.
                self.emit_cp_helper_exit_site(pc, branch_targets.get(pc).copied().unwrap_or(true));

                // Round-8 wave-3: defensive callee-saved spill before any
                // GC-triggering CALL.
                //
                // TAKEN FIRST, before the dimension buffer below, which is
                // the opposite of every other helper call site here. The
                // spill flushes register-resident operand-stack entries, and
                // a flush RESERVES spill words from the cursor: with the
                // dimensions already popped the cursor has rewound over their
                // frame homes, so a flush can hand one of those homes to some
                // other stack entry and overwrite a dimension before it is
                // read. Spilling while the dimensions are still ON the model
                // stack makes that unrepresentable — the cursor is above
                // every one of them — and nothing between here and the CALL
                // reserves anything more.
                //
                // Staging the arguments after the spill rather than before is
                // safe for the same reason it is at every other site: the
                // blind spill only READS registers into frame words, so an oop
                // live in ARG_REGS or RAX has already been copied out by the
                // time this arm overwrites them with dimension counts and a
                // frame address, none of which is an oop.
                self.emit_pre_safepoint_spill_before_helper_call();

                // Pin the dimensions into frame scratch words for the helper
                // to read. `next_spill_offset` is above every live operand's
                // home while they are still on the model stack, so the buffer
                // cannot alias a dimension it has not copied yet.
                let dims_base = self.next_spill_offset;
                if !self.spill_range_fits(dims_base, ndims) {
                    self.fail("singlepass-codegen/multianewarray-dims-spill-exhausted");
                    return WalkStep::Return(false);
                }
                // Frame slots are `[RBP - offset]`, so a HIGHER offset is a
                // LOWER address: the helper reads `dims_ptr[0..ndims]` upward
                // from the deepest word. `dims_last` is that word, and the
                // outermost dimension lands there.
                //
                // Cast: `ndims <= MAX_JIT_MULTIANEWARRAY_DIMS`, and
                // `spill_range_fits` has already proved the whole range is
                // inside the reserve.
                let dims_last = dims_base + 8 * (ndims as i32 - 1);
                let depth = self.stack.len();
                for i in 0..ndims {
                    // Outermost first: the innermost dimension is on TOP of
                    // the operand stack (JVMS §multianewarray pushes them in
                    // source order), so index `i` counts down from the top.
                    let slot = self.stack[depth - ndims + i];
                    self.load_slot_to_reg(RAX, slot);
                    self.emit_store_local(dims_last - 8 * (i as i32), RAX);
                }
                // Now drop them from the model. No code: every one has been
                // copied into the buffer above.
                for _ in 0..ndims {
                    let _ = self.pop_stack();
                }

                // Call jit_multianewarray_n(heap_ptr, site, ndims, dims_ptr)
                self.emit_load_vm_context(ARG_REGS[0]);
                self.emit_mov_imm64(ARG_REGS[1], site);
                // Cast: `ndims` is a byte from the bytecode stream.
                self.emit_mov_imm32_sx(ARG_REGS[2], ndims as i32);
                self.emit_lea_frame_slot(ARG_REGS[3], dims_last);
                cratonvm_jit_api::assert_helper_call_shape!(
                    "multianewarray_n",
                    int_args = 4,
                    returns_value = true
                );
                self.emit_call_absolute(self.helpers.multianewarray_n);
                // Resolution can run a user `ClassLoader.loadClass`, i.e.
                // arbitrary Java on this thread — republish the frame
                // afterwards exactly as the `new`/`anewarray` CP-indexed
                // arms do.
                crate::runtime_lowering::emit_post_call_frame_republish(
                    &mut self.buf,
                    self.helpers.frame_record,
                );
                self.emit_identity_after_shared_stub();
                // T1.1.2 — multianewarray is a GC-triggering safepoint.
                self.emit_oop_map_for_safepoint();
                // Negative dimension / OOM / failed resolution all come back
                // as the 0/null sentinel with a pending exception; bail into
                // the method's exception table instead of pushing the null
                // and dereferencing it.
                self.emit_post_alloc_oom_check();
                self.push_from_rax();
                // The result is a reference array.
                self.mark_top_as_oop();
                pc += 4;
            }

            // monitorenter / monitorexit: exact lock elision followed by
            // the direct thin-lock runtime stub for every live receiver.
            0xC2 | 0xC3 => {
                if self.sr_monitor_scalar_ops.contains(&pc) {
                    // Proven scalar receiver: lock cannot be observed or
                    // contended. Phase C records its depth for deopt relock.
                    let _ = self.pop_stack();
                    pc += 1;
                    return WalkStep::Next(pc);
                }

                // The old "any scalar replacement in this method" test
                // could elide a lock on an unrelated escaping receiver.
                // Only the exact per-PC proof above may remove the lock.
                if !self.emit_monitor_on_stack_top(op == 0xC2, pc) {
                    return WalkStep::Return(false);
                }
                pc += 1;
            }
            _ => {
                // `compile_bytecode` routed an opcode here that this family
                // does not lower: a dispatch table bug, refused rather than
                // emitted.
                self.fail("singlepass-codegen/walk-family-misdispatch");
                return WalkStep::Return(false);
            }
        }
        WalkStep::Next(pc)
    }

    /// The `monitorenter` (`enter`) / `monitorexit` lowering on the object at
    /// the top of the simulated operand stack, which it pops: the inline
    /// thin-lock fast path, else the helper with its safepoint, oop map and
    /// exception check. Answers `false` when the site cannot be lowered (the
    /// walk then refuses the method, as the arm always did).
    ///
    /// Split out of the `0xC2 | 0xC3` arm unchanged (round 11 wave 12, lane
    /// `calls`), so the single-pass twin of the caller-held synchronized direct
    /// CALL (`x64/op_invoke.rs`, page
    /// `r11w12-calls-single-pass-sync-direct-patch-FIXED-20260924`) takes and releases
    /// the callee's monitor with the one sequence every `monitorenter` uses.
    /// `pc` is only named in the census line.
    pub(super) fn emit_monitor_on_stack_top(&mut self, enter: bool, pc: usize) -> bool {
        self.emit_monitor_on_stack_top_with(enter, pc, false)
    }

    /// [`Self::emit_monitor_on_stack_top`] for an object the caller proves is
    /// never null (`receiver_non_null`): a self-locking body's release at a
    /// `*return` (`frames.rs` `emit_self_lock_release_at_return`), whose
    /// inline sequence then has no null test (round 13 wave 12, lane monitor3,
    /// `CRATONVM_JIT_SELF_LOCK_TRIM`). The helper sequence is unchanged.
    pub(super) fn emit_monitor_on_stack_top_with(
        &mut self,
        enter: bool,
        pc: usize,
        receiver_non_null: bool,
    ) -> bool {
        let op: u8 = if enter { 0xC2 } else { 0xC3 };
        let helper = if op == 0xC2 {
            self.direct_helpers.monitor_enter
        } else {
            self.direct_helpers.monitor_exit
        };
        if helper == 0 || !self.needs_heap {
            return false;
        }
        // Keep the receiver on the abstract stack while publishing
        // safepoint roots; moving GC can then rewrite its shadow
        // home during a contended enter. Pop only after the push.
        self.flush_scratch_registers();

        // Give the receiver a FRAME home BEFORE the safepoint bound is
        // taken, not after it.
        //
        // `emit_monitor_stub` reads its object operand out of a frame
        // slot (`emit_load_frame` into `ENTRY_ABI_REGS[1]`), so a
        // register-resident receiver has to be copied into one
        // somewhere. Until now that copy was made AFTER
        // `emit_pre_safepoint_spill()`, in the `match` on the popped
        // slot — and that is one reservation too late.
        // `emit_pre_safepoint_spill_impl` sets
        // `pending_live_frame_hi = self.next_spill_offset`, so a word
        // handed out afterwards sits ABOVE the live-frame bound this
        // safepoint publishes.
        //
        // Above that bound is not merely "unmapped". It is positively
        // claimed dead: `conservative_roots::spill_slot_is_dead_above_cursor`
        // drops such a word from the root set (it FREES, it does not
        // over-retain), and `band_slot_is_verifiable` excuses it from
        // shadow publication on the same claim. So the receiver's copy
        // was in neither the conservative scan nor the precise map.
        //
        // It was benign, because the receiver has been popped and
        // nothing reads that word back after the call. But that is a
        // property of today's code rather than a guarantee — the IR
        // tier already stores the helper's answer back into the
        // receiver's home slot (`ir_lower.rs`; see `emit_monitor_stub`'s
        // doc for why the store is enter-only and why it is kept), and
        // the day anyone mirrors that here the store would land in a
        // word the collector believes is dead.
        //
        // Reserving before the spill closes both halves at once:
        //
        //  * the word is below `pending_live_frame_hi`, so the
        //    conservative band scan covers it instead of excluding it;
        //  * retargeting the abstract-stack entry to `StackSlot::Frame`
        //    while it is STILL ON THE STACK makes
        //    `collect_live_oop_homes` publish `ShadowHome::Frame(off)`
        //    — a home the moving collector rewrites in place, and the
        //    one the stub actually loads from — rather than
        //    `ShadowHome::Reg`, whose post-call reload writes back into
        //    a register this sequence never reads again.
        //
        // The cost is at most one spill word, on the path that was
        // going to reserve it eight lines later anyway.
        let Some(receiver) = self.stack.last().copied() else {
            self.fail("singlepass-codegen/monitor-receiver-stack-underflow");
            return false;
        };
        match receiver {
            StackSlot::Frame(_) => {}
            StackSlot::CalleeSaved(reg) | StackSlot::Scratch(reg) => {
                let Some(offset) = self.reserve_spill_slots(1, SpillReason::HelperArgs) else {
                    return false;
                };
                self.emit_store_local(offset, reg);
                let top = self.stack.len() - 1;
                self.stack[top] = StackSlot::Frame(offset);
            }
            // A monitor receiver is a reference; an XMM home means the
            // stack model and the verifier disagree. Refuse, as before.
            StackSlot::Xmm(_) => return false,
        }

        // The uncontended case inline: one CAS on the mark word and
        // the owner-written lock-stack push/pop, with everything
        // below as its slow path. Placed BEFORE the safepoint spill
        // and joined AFTER the exception check, so the fast path
        // skips the spill and its paired post-call half as a unit:
        // the shadow push and its reload/pop, the register-local
        // stores and their reload, the sp-id store. None of those
        // changes the operand-stack model (the spill's own
        // `flush_scratch_registers` is a no-op after the one above),
        // and a path that makes no call needs none of them. See
        // `emit_inline_thin_lock`.
        let thin_lock = match self.stack.last().copied() {
            Some(StackSlot::Frame(recv_off)) => {
                self.emit_inline_thin_lock(op == 0xC2, recv_off, receiver_non_null)
            }
            _ => Err("receiver-not-frame-homed"),
        };
        // Compile-time half of the monitor census (the run-time half is
        // the counters `emit_inline_thin_lock` bumps under the same
        // flag): which sites got the inline path at all, and why not.
        if crate::x64::dbg_jitc_enabled() {
            let thread_source =
                if self.jit_thread_slot_off != 0 && self.helpers.get_current_thread != 0 {
                    "frame-slot"
                } else {
                    "tls-mirror"
                };
            match thin_lock {
                Ok(_) => eprintln!(
                    "[cratonvm-jitc] monitor-inline {} pc={pc} {} inline=yes thread={thread_source}",
                    self.method_key,
                    if op == 0xC2 { "monitorenter" } else { "monitorexit" },
                ),
                Err(why) => eprintln!(
                    "[cratonvm-jitc] monitor-inline {} pc={pc} {} inline=no reason={why}",
                    self.method_key,
                    if op == 0xC2 { "monitorenter" } else { "monitorexit" },
                ),
            }
        }
        let thin_lock_done = thin_lock.ok();

        self.emit_pre_safepoint_spill();
        let recv_slot = self.pop_stack();
        // Unreachable by construction: `flush_scratch_registers()` above
        // retargets every `Scratch`/`Xmm` entry, and the block just
        // above retargets whatever is left. Stated as a refusal rather
        // than a `match` arm that quietly reserves a word, because a
        // late reservation here is exactly the defect this sequence was
        // rewritten to remove — a future edit that reintroduces a
        // register-resident receiver at this point fails the compile
        // (and falls back to the interpreter) instead of silently
        // spilling above the live-frame bound again.
        let StackSlot::Frame(recv_offset) = recv_slot else {
            self.fail("singlepass-codegen/monitor-receiver-not-frame-homed");
            return false;
        };
        crate::runtime_lowering::emit_monitor_stub(
            &mut self.buf,
            self.heap_local_offset,
            recv_offset,
            helper,
            self.helpers.frame_record,
        );
        self.emit_identity_after_shared_stub();
        self.emitted_monitor_call = true;
        self.emit_oop_map_for_safepoint();
        self.emit_post_invoke_exception_check(b'V');
        if let Some(done) = thin_lock_done {
            self.patch_rel32_to_here(done);
        }
        true
    }

    /// Inline uncontended `monitorenter` (`enter`) / `monitorexit` for the
    /// receiver in `[rbp - recv_off]`: the single-pass tier's call into the
    /// ONE emitter both tiers share,
    /// `crate::runtime_lowering::emit_inline_thin_lock` (its doc is the
    /// contract: the 32-bit mark word, the lease-slot owner bits, the exact
    /// lease-count bookkeeping, the lock-stack push/pop, and since round 11
    /// wave 17 the inflated-monitor arm). This tier's own
    /// hand-encoded copy of the sequence was retired in round 11 wave 15, when
    /// the 8-byte object header made both copies wrong at once
    /// (`r11-jit-inline-thin-lock-predates-the-8-byte-header-FIXED-20260925`): two encodings
    /// of one contract is one too many to port.
    ///
    /// The thread comes from the prologue-cached frame slot when this method
    /// has one (also written by the OSR trampoline and the self-call inherit
    /// path), else from the `JIT_THREAD` TLS mirror. No helper CALL: a call
    /// would clobber what the slow path's spill is about to publish.
    ///
    /// Returns the `JMP done` patch site, or `Err(reason)` having emitted
    /// nothing; the reason is what the `CRATONVM_DBG_JITC` census prints.
    /// Under `CRATONVM_DBG_JITC` (read at compile time) the site also bumps
    /// the thread's `JitMonitorBlock` census counters.
    ///
    /// `receiver_non_null` (round 13 wave 12): a self-locking body's own
    /// monitor, emitted through `runtime_lowering::emit_inline_self_lock`.
    fn emit_inline_thin_lock(
        &mut self,
        enter: bool,
        recv_off: i32,
        receiver_non_null: bool,
    ) -> Result<usize, &'static str> {
        use crate::runtime_lowering::ThinLockThread;
        if !crate::runtime_lowering::INLINE_THIN_LOCK_MATCHES_THE_HEADER {
            return Err("predates-8-byte-header");
        }
        if recv_off <= 0 {
            return Err("receiver-not-frame-homed");
        }
        if !crate::runtime_lowering::inline_thin_lock_enabled() {
            return Err("monitor-fastpath-off");
        }
        let thread = if self.jit_thread_slot_off != 0 && self.helpers.get_current_thread != 0 {
            ThinLockThread::Frame(self.jit_thread_slot_off)
        } else {
            // A TEB/TCB displacement the startup probe validated as a disp32;
            // one that does not fit is "no mirror".
            ThinLockThread::Tls(u32::try_from(jit_thread_tls_disp()).unwrap_or(0))
        };
        let block = self.helpers.monitor_block_offset_in_thread;
        let census = crate::x64::dbg_jitc_enabled();
        if receiver_non_null {
            crate::runtime_lowering::emit_inline_self_lock(
                &mut self.buf,
                enter,
                recv_off,
                block,
                thread,
                census,
            )
        } else {
            crate::runtime_lowering::emit_inline_thin_lock(
                &mut self.buf,
                enter,
                recv_off,
                block,
                thread,
                census,
            )
        }
    }

    /// JIT r21 tcp21 (`CRATONVM_JIT_SP_TYPECHECK_ROW_FIRST`, TCPERF21-4): the
    /// type-check row arm ([`crate::typecheck_rows::sp_row_first_arm`]) of an
    /// inline `instanceof` / `checkcast` whose operand is a non-null PLAIN
    /// object in RAX, or `None` (switch off, no rows in this VM, a target no
    /// row answers, or a class id that does not sit at offset 0 of the object,
    /// which the row bytes assume). `miss_latch` as the arm's: `Some(0)` for a
    /// boot-package site, `None` for hits only. Asks the VM for the rows only
    /// when the switch is on.
    fn sp_row_first_arm_for(
        &self,
        interface: bool,
        depth: u32,
        target: u32,
        miss_latch: Option<usize>,
    ) -> Option<crate::typecheck_rows::RowArm> {
        if !crate::typecheck_rows::sp_typecheck_row_first_enabled()
            || self.helpers.class_id_offset_in_obj != 0
        {
            return None;
        }
        let rows = crate::ir_lower::typecheck_rows_base_for(&self.direct_helpers);
        crate::typecheck_rows::sp_row_first_arm(rows, interface, depth, target, miss_latch)
    }

    /// The `checkcast` of the site `name_ptr`/`name_len` (an interned, resolved
    /// target) on the operand-stack top: the inline class-id guards, then the
    /// helper. Shared by the top-level arm and a spliced body's, so the two emit
    /// the same code; `pc` only labels diagnostics.
    pub(super) fn emit_checkcast_site(&mut self, pc: usize, name_ptr: *const u8, name_len: usize) {
        // ---- inline class-id fast path (see `checkcast_inline_enabled`) ----
        //
        // The target `ClassId` needs NO new plumbing: the main
        // compile door already resolves it and interns the site's
        // name under that identity, precisely so the runtime helper
        // can compare ids instead of re-resolving a name, and
        // `typecheck_target_for_site` is the public read of that
        // table. The id and the name pointer baked into the helper
        // call below are therefore the SAME pair — they cannot
        // disagree about which class this site means.
        //
        // A `ClassId` is per-VM and that table is process-wide, but
        // `intern_typecheck_target` keys its intern on the id, so
        // two VMs resolving one name differently get two DISTINCT
        // pointers and two distinct rows. The `JitCache` is a
        // per-VM field (`vm_init`), so a body only ever runs in the
        // VM whose compile baked the immediate.
        //
        // The doors that do not intern (OSR, eager first-call) get
        // `None` here and keep the unconditional call. That is a
        // real coverage gap and it is COUNTED rather than assumed —
        // see `CHECKCAST_INLINE_NO_TARGET_ID`.
        //
        // r10-earelock: the null test that used to wrap this call was
        // dead — the arm returns above (`checkcast-unresolved-site`)
        // for a null `name_ptr`, so the `else` was the only reachable
        // branch. Worse than dead: the `instanceof` arm below is
        // deliberately "exactly the preconditions of the `checkcast`
        // arm above, read the same way" and calls it bare, so the two
        // arms disagreed in print about whether a null site pointer
        // can reach here. It cannot. Read, not executed.
        let target_class_id = crate::typecheck_target_for_site(name_ptr).filter(|&id| id != 0);

        // Read BEFORE the pop: `stack_oop_marks` is parallel to
        // `stack`, so the operand's mark is the last one only while
        // the operand is still on it. Same three clauses, read the
        // same way, as the compact inline `getfield` arm above —
        // whose fast path raw-dereferences these same references at
        // a FIELD offset behind a bare null test, which is why
        // reading the class id at offset 0 asks nothing new of them.
        let trusted_have_key = !self.method_key.is_empty();
        let trusted_marks_exact = self.stack_oop_marks_exact;
        let trusted_top_is_oop = self.stack_oop_marks.last().copied().unwrap_or(false);
        let operand_is_trusted_oop = trusted_have_key && trusted_marks_exact && trusted_top_is_oop;

        let obj_slot = self.pop_stack();

        // The 1-D primitive-array variant. It needs NO class id —
        // it proves its answer from the header's kind/element tags —
        // which is the whole point, because a primitive array's
        // class id is 0 and could never have matched.
        // SAFETY: `name_ptr`/`name_len` are an `intern_typecheck_target`
        // pair, leaked for the life of the process.
        let prim_array_tag = unsafe { crate::typecheck_site_name(name_ptr, name_len) }
            .and_then(cratonvm_types::primitive_array_kind_tags_byte)
            .filter(|_| checkcast_inline_enabled() && operand_is_trusted_oop);
        let inline_target = target_class_id.filter(|_| {
            checkcast_inline_enabled() && operand_is_trusted_oop && prim_array_tag.is_none()
        });
        if checkcast_inline_enabled() {
            use std::sync::atomic::Ordering::Relaxed;
            // Name the refusal per CAUSE. "Not inlined" is a
            // verdict; these two are the reasons, and they want
            // opposite fixes.
            if prim_array_tag.is_some() {
                crate::CHECKCAST_INLINE_SITES_PRIM_ARRAY.fetch_add(1, Relaxed);
            } else if inline_target.is_some() {
                crate::CHECKCAST_INLINE_SITES.fetch_add(1, Relaxed);
            } else if target_class_id.is_none() {
                crate::CHECKCAST_INLINE_NO_TARGET_ID.fetch_add(1, Relaxed);
            } else {
                crate::CHECKCAST_INLINE_UNTRUSTED.fetch_add(1, Relaxed);
            }
            if inline_target.is_none() && prim_array_tag.is_none() && false {
                eprintln!(
                    "[checkcast-inline] pc={pc} REFUSED target_id={target_class_id:?} have_key={trusted_have_key} marks_exact={trusted_marks_exact} top_is_oop={trusted_top_is_oop} method={}",
                    self.method_key,
                );
            }
        }
        let mut hit_patches: Vec<usize> = Vec::new();
        if let Some(tag) = prim_array_tag {
            // ONE comparison settles a 1-D primitive array: the
            // KIND_TAGS byte is `kind | (element_type << 2)` with
            // bits 6..7 reserved zero, so `byte[]` is exactly 0x21
            // and nothing else is. No null test is needed BEFORE it
            // — but the load would fault on null, so it still comes
            // first.
            self.load_slot_to_reg(RAX, obj_slot);
            // r11 x64gen: null joins the HIT edge, not the helper. A
            // null cast succeeds with the null it was given (JVMS
            // §checkcast) and RAX already holds it, so the helper
            // call, its blind spill and its oop map bought nothing
            // for `(byte[]) m.get(k)` returning null.
            let null_ok = self.emit_trusted_oop_receiver_check();
            hit_patches.extend(null_ok);
            self.buf.emit(&[
                0x80,
                0x78,
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                tag,
            ]);
            hit_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → done
        } else if let Some(target_class_id) = inline_target {
            self.load_slot_to_reg(RAX, obj_slot);
            // Null is a LEGAL cast whose result is the null itself,
            // so it joins the hit edge (see the r11 note below).
            // `emit_trusted_oop_receiver_check` is that bare
            // `TEST/JZ`, shared with the `getfield` arm.
            // ARRAY RECEIVERS MUST NOT REACH THE COMPARE.
            // `regression-suite` `RJitArrayTypecheck` caught this
            // version of the fix before it left the branch, and the
            // vector it caught it with is the one written for
            // BUG-JIT-ARRAY-INSTANCEOF-20260726 — the same defect,
            // reintroduced by the same reasoning.
            //
            // An array's header does NOT hold its own class id: a
            // reference array holds its COMPONENT's, and a primitive
            // array holds 0 (it has no class entry at all). So
            // `checkcast java/lang/String` on a `String[]` receiver
            // finds `String`'s id in the header, matches the baked
            // target, and accepts a cast that must throw. That is
            // exactly why the runtime helper screens its own
            // recorded-id shortcut with `!recv_is_array` and answers
            // arrays from `array_descriptor_of` instead.
            //
            // One instruction settles it: a plain object's KIND_TAGS
            // byte is zero — `ObjectKind::Object` and
            // `ArrayElementType::Reference` are both 0, pinned by
            // `const _: () = assert!` in `heap_types.rs` precisely so
            // JIT guards may do this. Arrays take the helper, which
            // is authoritative for them.
            //
            // r11 x64gen: that null used to take the helper here as
            // well. It now takes the hit edge, exactly as in the
            // primitive-array arm above: RAX == 0 IS the cast's
            // result, and the helper would only have handed it back.
            let null_ok = self.emit_trusted_oop_receiver_check();
            hit_patches.extend(null_ok);
            let mut slow: Vec<usize> = Vec::new();
            // JIT r21 wave 2 (lane typecheck, TYPECHECK21-3b): an array
            // receiver of a `[LT;` cast proven from its component.
            self.sp_emit_typecheck_array_arm(
                name_ptr,
                name_len,
                target_class_id,
                &mut hit_patches,
                &mut slow,
                pc,
                "checkcast",
                None,
            );
            // TEST BYTE [RAX+KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK (F6 /0 ib: kind bits only)
            // ModRM 0x40 = mod01 disp8 /0 rm=RAX.
            self.buf.emit(&[
                0xF6,
                0x40,
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                cratonvm_types::KIND_TAG_BYTE_MASK,
            ]);
            slow.push(self.emit_jcc_rel32_patch(0x85)); // JNE → helper
                                                        // CMP DWORD [RAX+class_id_off], target_class_id.
                                                        // 81 /7 id with ModRM 0xB8 = mod10 (disp32) /7 rm=RAX —
                                                        // the disp32 twin of the `0x81, 0x78` (disp8) form the
                                                        // guarded-virtual inline arm emits.
            let cid_off = self.helpers.class_id_offset_in_obj as i32; // Cast: x86-64 disp32
            let cid_off_bytes = cid_off.to_le_bytes();
            let target_bytes = target_class_id.to_le_bytes();
            self.buf.emit(&[0x81, 0xB8]);
            self.buf.emit(&cid_off_bytes);
            self.buf.emit(&target_bytes);
            // Equal ⇒ the receiver IS the target class ⇒ the cast
            // succeeds and its result is the reference we already
            // hold, which is exactly what the helper would return.
            hit_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → done
                                                               // A SUBCLASS (or implementor) of the target, proven from
                                                               // the VM's supers display -- the optimizing tier's
                                                               // display arm, byte for byte (`typecheck_display_hit_bytes`).
                                                               // Only a hit is answered; a miss takes the helper, whose
                                                               // `true` is wider than the hierarchy. See
                                                               // `sp_checkcast_display_arm_enabled`.
            if let Some(display) = sp_checkcast_display_arm_enabled()
                .then(|| crate::ir_lower::vh_const_display(&self.direct_helpers, target_class_id))
                .flatten()
            {
                // JIT r21 tcp21 (`CRATONVM_JIT_SP_TYPECHECK_ROW_FIRST`,
                // TCPERF21-4): the receiver's type-check row first, hit only
                // (a cast answers no miss inline: the helper throws).
                if let Some(arm) = self.sp_row_first_arm_for(
                    display.interface,
                    display.depth,
                    target_class_id,
                    None,
                ) {
                    let at = self.buf.pos();
                    self.buf.emit(&arm.bytes);
                    hit_patches.extend(arm.hit.into_iter().map(|e| at + e));
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[cratonvm-jitc] sp checkcast row-first arm: {} pc={pc} target={target_class_id} interface={} depth={}",
                            self.method_key, display.interface, display.depth
                        );
                    }
                }
                // MOV ECX, DWORD [RAX + class_id_off] (8B /r, ModRM
                // 0x88 = mod10 disp32, reg=ECX, rm=RAX): the class id
                // the display test expects in RCX, zero-extended.
                self.buf.emit(&[0x8B, 0x88]);
                self.buf.emit(&cid_off_bytes);
                let (bytes, edges) =
                    crate::ir_lower::typecheck_display_hit_bytes(display, target_class_id);
                let at = self.buf.pos();
                self.buf.emit(&bytes);
                slow.extend(edges.into_iter().map(|e| at + e));
                // Fell through: a subtype. RAX still holds the
                // receiver (the display test writes RCX, R11 and the
                // flags only).
                hit_patches.push(self.emit_jmp_rel32_patch()); // JMP → done
                if crate::x64::dbg_jitc_enabled() {
                    eprintln!(
                        "[cratonvm-jitc] sp checkcast display arm: {} pc={pc} target={target_class_id} interface={} depth={}",
                        self.method_key, display.interface, display.depth
                    );
                }
            }
            for p in slow.drain(..) {
                self.patch_rel32_to_here(p);
            }
        }

        // Call jit_checkcast(vm_ptr, obj_ptr, class_name_ptr, class_name_len) → obj_ptr
        self.emit_load_vm_context(ARG_REGS[0]); // vm_ptr
        self.load_slot_to_reg(ARG_REGS[1], obj_slot); // obj_ptr
        self.emit_mov_imm64(ARG_REGS[2], name_ptr as i64); // class_name_ptr // Cast: JIT ABI convention
        let (cc_helper, cc_arg3) =
            match target_class_id.filter(|&c| c != 0 && self.helpers.checkcast_with_target != 0) {
                Some(c) => (
                    self.helpers.checkcast_with_target,
                    (((c as u64) << 32) | (name_len as u64)) as i64,
                ),
                None => (self.helpers.checkcast, name_len as i64),
            };
        self.emit_mov_imm64(ARG_REGS[3], cc_arg3); // class_name_len | (target_id << 32)
                                                   // Round-8 wave-3: defensive callee-saved spill
                                                   // before any GC-triggering CALL.
        self.emit_pre_safepoint_spill();
        // `class_name_ptr` is a `*const u8` in the alias and is loaded
        // here as a full 64-bit immediate; the macro counts it as one
        // integer argument register, which is what this site writes.
        cratonvm_jit_api::assert_helper_call_shape!(
            "checkcast",
            int_args = 4,
            returns_value = true
        );
        self.emit_call_absolute(cc_helper);
        // j27 SPREVIEW: inside a splice, the row that keeps the callee's frame
        // in a stack walk taken in the helper (the `ClassCastException`'s
        // trace). Records nothing at the top level.
        super::inlining::record_inline_frame_row(self.buf.pos(), self.cur_bc_pc);
        // T1.1.2 — checkcast may resolve the target class
        // on demand (first access) which allocates a
        // `java/lang/Class` mirror. That's a GC-triggering
        // safepoint — emit the oop map before pushing.
        self.emit_oop_map_for_safepoint();
        // Residual-6 companion fix: a definitively-failed cast now
        // stashes a ClassCastException and returns the i64::MIN
        // sentinel (see `jit_checkcast`) instead of a silent null.
        // Route the sentinel through the shared exception stub like
        // every other fallible helper; `emitted_checkcast_throw`
        // forces `has_dispatch` so the helper has the JIT_THREAD
        // TLS it needs to construct the CCE and the entry path
        // drains the pending exception.
        self.emit_post_invoke_exception_check(b'L');
        self.emitted_checkcast_throw = true;
        // Join. The fast path jumps here with the receiver still in
        // RAX — the same value the helper returns on a hit — having
        // skipped the blind spill, the safepoint's oop map and the
        // exception check, none of which a path that makes no call
        // and cannot throw is owed.
        for p in hit_patches {
            self.patch_rel32_to_here(p);
        }
        // Result (obj_ptr or 0 for null) is in RAX — push onto stack
        self.push_from_rax();
        // checkcast returns the same reference (or null).
        self.mark_top_as_oop();
    }

    /// `instanceof` at `pc` immediately followed by `ifeq` (`0x99`) or `ifne`
    /// (`0x9a`) at `pc + 3` jumping forward, lowered without materializing `0`/`1`
    /// on the operand stack.
    fn try_fused_instanceof_branch(
        &mut self,
        code: &[u8],
        code_len: usize,
        pc: usize,
        branch_targets: &[bool],
        name_ptr: *const u8,
        name_len: usize,
    ) -> Option<WalkStep> {
        let if_pc = pc + 3;
        if if_pc + 2 >= code_len || if_pc + 2 >= code.len() {
            return None;
        }
        let jump_if_true = match code[if_pc] {
            0x99 => false, // ifeq: branch when 0
            0x9a => true,  // ifne: branch when != 0
            _ => return None,
        };
        if branch_targets.get(if_pc).copied().unwrap_or(true)
            || self.stack.is_empty()
            || self.deopt_eager_bci == Some(if_pc)
            || self.osr_exit_test_trigger_bci == Some(if_pc)
        {
            return None;
        }
        let offset = i16::from_be_bytes([code[if_pc + 1], code[if_pc + 2]]) as isize;
        let Some(target_pc) = if_pc.checked_add_signed(offset) else {
            return Some(WalkStep::Return(false));
        };
        if target_pc <= if_pc {
            return None;
        }
        if let Some(slot) = self.pc_to_native.get_mut(if_pc) {
            *slot = self.buf.pos() as i32; // Cast: x86-64 immediate encoding
        }
        // Canonicalize live operands below the receiver before popping it so
        // inline jumps to `target_pc` match the merge layout.
        if self.stack.len() > 1 {
            self.canonicalize_stack();
        }
        let patches = self.emit_instanceof_site_inner(
            pc,
            name_ptr,
            name_len,
            Some((if_pc, target_pc, jump_if_true, true)),
        );
        self.forward_patches.extend(patches);
        self.record_branch_target_depth(target_pc);
        self.reset_spills();
        Some(WalkStep::Next(if_pc + 3))
    }

    /// The `instanceof` twin of [`Self::emit_checkcast_site`]: pops the operand
    /// and pushes `0` or `1`.
    pub(super) fn emit_instanceof_site(&mut self, pc: usize, name_ptr: *const u8, name_len: usize) {
        self.emit_instanceof_site_inner(pc, name_ptr, name_len, None);
    }

    pub(super) fn emit_instanceof_site_inner(
        &mut self,
        pc: usize,
        name_ptr: *const u8,
        name_len: usize,
        fused_branch: Option<(usize, usize, bool, bool)>,
    ) -> Vec<(usize, usize)> {
        // ---- inline fast path: checkcast's guards, instanceof's answers ----
        //
        // Exactly the preconditions of the `checkcast` arm above,
        // read the same way and for the same reasons (see the long
        // comments there): the target id comes from the site's
        // interned name, the operand must be a trusted oop, and the
        // whole thing sits under `checkcast_inline_enabled`. Only
        // the ANSWERS differ, and instanceof has more of them to
        // give without a call:
        //
        // * null — `instanceof` is 0 for null (JVMS §6.5), so null
        //   needs no helper at all. (checkcast sends null to the
        //   helper only because it has no second null path.)
        // * a plain object whose header class id IS the target — 1.
        //   Arrays are screened out by the `KIND_TAGS == 0` compare
        //   first: an array header carries its component's id (or
        //   0), BUG-JIT-ARRAY-INSTANCEOF-20260726.
        // * a 1-D primitive array whose KIND_TAGS byte is the
        //   target's — 1. Primitive array types have no subtypes.
        // * anything else — the helper, emitted unchanged below.
        //
        // The two call-free answers are stubs placed AFTER the
        // helper call, so the call sequence is emitted in the same
        // linear position (and byte-for-byte the same) as before,
        // and the stubs are compiled against the post-call state,
        // in which RAX is the result on every edge into the join.
        //
        // r10-producers: this arm now HAS a census, and the sentence
        // that used to sit here ("No counter and no debug flag of its
        // own: the checkcast counters describe checkcast, and this arm
        // adds no state") is deleted rather than softened, because it
        // was the justification for the hole. It was defensible while
        // neither arm's numbers reached anyone. It stopped being
        // defensible once `tiered.rs` turned out to PRINT the checkcast
        // five as `[cratonvm] JIT checkcast inline sites:`, because the
        // asymmetry became visible: an operator got a cause-by-cause
        // account of one type check and nothing at all about its twin,
        // in a shape that reads as a checkcast-only feature rather than
        // as a missing instrument. See
        // `docs/feature-designs/jit-ir-optimizations.md`.
        //
        // The census is written at the bottom of the decision, at
        // EMISSION and not in the predicate (review #80), which is the
        // rule the checkcast four already follow.
        let target_class_id = crate::typecheck_target_for_site(name_ptr).filter(|&id| id != 0);
        // Read BEFORE the pop, as in the checkcast arm.
        let operand_is_trusted_oop = !self.method_key.is_empty()
            && self.stack_oop_marks_exact
            && self.stack_oop_marks.last().copied().unwrap_or(false);

        let obj_slot = self.pop_stack();

        // SAFETY: `name_ptr`/`name_len` are an `intern_typecheck_target`
        // pair, leaked for the life of the process.
        let site_name = unsafe { crate::typecheck_site_name(name_ptr, name_len) };
        let is_boot = crate::ir_lower::typecheck_site_is_boot_package(site_name);
        let prim_array_tag = site_name
            .and_then(cratonvm_types::primitive_array_kind_tags_byte)
            .filter(|_| checkcast_inline_enabled() && operand_is_trusted_oop);
        let inline_target = target_class_id.filter(|_| {
            checkcast_inline_enabled() && operand_is_trusted_oop && prim_array_tag.is_none()
        });
        // A definite MISS for a `final` boot-class target (r9w3,
        // `perf-negative-typechecks-take-the-full-hierarchy-walk`).
        // Default on since r9w5, behind a run-time latch test; opt out
        // with `=0`. See `instanceof_final_miss_enabled`.
        // r9w8 (arraylist8): or a final USER class -- a site whose
        // compile door proved its resolved target `ACC_FINAL` and not an
        // interface (`crate::intern_typecheck_target_with_finality`).
        // The latch and id-range screens below are the same for both:
        // the helper's non-hierarchy admissions do not depend on which
        // final class the target is.
        // SAFETY: as above — an `intern_typecheck_target` pair.
        let final_miss_target = inline_target.is_some()
            && instanceof_final_miss_enabled()
            && (unsafe { crate::typecheck_site_name(name_ptr, name_len) }
                .is_some_and(instanceof_miss_is_final_boot_class)
                || crate::typecheck_target_is_final_class(name_ptr));
        // The site census, structured exactly as the `checkcast` arm's
        // is a hundred lines above: inside the same
        // `checkcast_inline_enabled()` gate, one bucket per site, named
        // per CAUSE rather than as a single "not inlined" total.
        //
        // The `if`/`else if` chain is the checkcast arm's, in the same
        // order, so the two lines of output are comparable term by term.
        // `final_miss` is the one addition and is deliberately NOT part
        // of the chain: it is a SUBSET of the class-id bucket (the same
        // site, extended with the definite-miss stub), and making it
        // exclusive would have made `class_id` mean "inline sites that
        // did not get the extension", which is not a quantity anyone
        // asked for. It is bumped separately, and it is bumped on
        // `final_miss_target` — which already implies
        // `inline_target.is_some()` — rather than on
        // `instanceof_final_miss_enabled()`, because the FLAG being on
        // is not the substitution happening: engagement is decided by
        // `instanceof_miss_is_final_boot_class`'s nine-name list or by
        // the compile door having proved the target `final`, and it is
        // exactly that predicate's hit rate that nothing could measure.
        //
        // `final_miss_target` IS the emission condition, not a proxy for
        // it, which is what keeps this consistent with review #80's
        // count-at-emission rule: it implies `inline_target.is_some()`,
        // and `inline_target` is itself filtered on
        // `prim_array_tag.is_none()`, so the `else if let Some(..) =
        // inline_target` arm below is always the one taken and its
        // `if final_miss_target` always emits. There is no path on which
        // this counter moves and the stub is not written.
        if checkcast_inline_enabled() {
            if prim_array_tag.is_some() {
                crate::note_instanceof_inline_prim_array_site();
            } else if inline_target.is_some() {
                crate::note_instanceof_inline_class_id_site();
            } else if target_class_id.is_none() {
                crate::note_instanceof_refused_no_target_id();
            } else {
                crate::note_instanceof_refused_untrusted();
            }
            if final_miss_target {
                crate::note_instanceof_inline_final_miss_site();
            }
        }
        // Round rx27 (lane compile, `CRATONVM_JIT_SP_INSTANCEOF_PROXY_WAYS`):
        // this site's lambda-proxy cell, shared by every site of this body
        // that names the same interned target (see
        // [`sp_instanceof_proxy_ways_enabled`]).
        let sp_proxy_cell = match inline_target {
            Some(_) if sp_instanceof_proxy_ways_enabled() => {
                Some(self.sp_proxy_cell_for(name_ptr as usize))
            }
            _ => None,
        };
        let sp_proxy_two_hit_ways = crate::ir_lower::ir_proxy_two_hit_ways_enabled();
        // `0` stubs: a null receiver, and (r9w3) the definite misses.
        let mut null_patches: Vec<usize> = Vec::new();
        let mut true_patches: Vec<usize> = Vec::new();
        if prim_array_tag.is_some() || inline_target.is_some() {
            self.load_slot_to_reg(RAX, obj_slot);
            // TEST RAX, RAX ; JZ → the `0` stub.
            null_patches = self.emit_trusted_oop_receiver_check();
            let mut slow: Vec<usize> = Vec::new();
            if let Some(tag) = prim_array_tag {
                // CMP BYTE [RAX+KIND_TAGS_BYTE_OFFSET], tag ; JE → `1`.
                self.buf.emit(&[
                    0x80,
                    0x78,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                    tag,
                ]);
                true_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → `1`
                                                                    // r9w3 (x64obj3): a PLAIN object (KIND_TAGS == 0,
                                                                    // `ObjectKind::Object`) is never a primitive array,
                                                                    // so its answer is `0` without the helper. Only the
                                                                    // exact zero byte is answered: an array of any kind
                                                                    // (including a header without an element tag, which
                                                                    // the helper handles best-effort) still asks.
                self.buf.emit(&[
                    0xF6,
                    0x40,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                    cratonvm_types::KIND_TAG_BYTE_MASK,
                ]);
                null_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → `0`
            } else if let Some(target_class_id) = inline_target {
                // JIT r21 wave 2 (lane typecheck, TYPECHECK21-3b): an
                // array receiver of a `[LT;` target is `1` when its
                // component is proven a `T`; a non-proof asks the helper.
                self.sp_emit_typecheck_array_arm(
                    name_ptr,
                    name_len,
                    target_class_id,
                    &mut true_patches,
                    &mut slow,
                    pc,
                    "instanceof",
                    Some(&mut null_patches),
                );
                // TEST BYTE [RAX+KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK (F6 /0 ib: kind bits only) ; JNE → helper.
                self.buf.emit(&[
                    0xF6,
                    0x40,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                    cratonvm_types::KIND_TAG_BYTE_MASK,
                ]);
                slow.push(self.emit_jcc_rel32_patch(0x85)); // JNE → helper
                                                            // CMP DWORD [RAX+class_id_off], target_class_id ;
                                                            // JE → `1`. Same `81 B8 disp32 imm32` form as checkcast.
                let cid_off = self.helpers.class_id_offset_in_obj as i32; // Cast: x86-64 disp32
                self.buf.emit(&[0x81, 0xB8]);
                self.buf.emit(&cid_off.to_le_bytes());
                self.buf.emit(&target_class_id.to_le_bytes());
                true_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → `1`
                                                                    // Round rx27 (lane compile,
                                                                    // `CRATONVM_JIT_SP_INSTANCEOF_PROXY_WAYS`): a lambda-proxy
                                                                    // receiver (a negative i32 id) is answered from the site's
                                                                    // proxy ways -- a hit way `1`, the miss way `0` behind the
                                                                    // duplicate-name latch -- and any other proxy goes to the
                                                                    // helper (no arm below answers that range). A hierarchy id
                                                                    // skips the arm. R11 holds no operand slot here (see the
                                                                    // final-miss arm below).
                                                                    // CMP DWORD [RAX+cid_off], 0 ; JGE past ; per hit way:
                                                                    // MOV R11, cell ; MOV R11D, [R11+d] ; CMP [RAX+cid_off], R11D ;
                                                                    // JE `1` ; the miss way the same with JNE helper ;
                                                                    // MOV R11, &latch ; CMP BYTE [R11], 0 ; JNE helper ; JMP `0`.
                if let Some(cell) = sp_proxy_cell {
                    self.buf.emit(&[0x83, 0xB8]);
                    self.buf.emit(&cid_off.to_le_bytes());
                    self.buf.emit_byte(0x00);
                    let hierarchy = self.emit_jcc_rel32_patch(0x8D); // JGE past
                    let hit_ways: &[u8] = if sp_proxy_two_hit_ways {
                        &[
                            crate::ir_lower::PROXY_WAY_HIT_DISP,
                            crate::ir_lower::PROXY_WAY_HIT2_DISP,
                        ]
                    } else {
                        &[crate::ir_lower::PROXY_WAY_HIT_DISP]
                    };
                    for &disp in hit_ways {
                        self.emit_mov_imm64(R11, cell as i64); // Cast: JIT ABI convention
                        self.buf.emit(&[0x45, 0x8B, 0x5B, disp]); // MOV R11D, [R11+disp8]
                        self.buf.emit(&[0x44, 0x39, 0x98]); // CMP [RAX+disp32], R11D
                        self.buf.emit(&cid_off.to_le_bytes());
                        true_patches.push(self.emit_jcc_rel32_patch(0x84)); // JE → `1`
                    }
                    self.emit_mov_imm64(R11, cell as i64); // Cast: JIT ABI convention
                    self.buf
                        .emit(&[0x45, 0x8B, 0x5B, crate::ir_lower::PROXY_WAY_MISS_DISP]);
                    self.buf.emit(&[0x44, 0x39, 0x98]);
                    self.buf.emit(&cid_off.to_le_bytes());
                    slow.push(self.emit_jcc_rel32_patch(0x85)); // JNE → helper
                    if !is_boot {
                        let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
                        self.emit_mov_imm64(R11, latch as i64); // Cast: JIT ABI convention
                        self.emit_cmp_mem8_imm8(R11, 0, 0);
                        slow.push(self.emit_jcc_rel32_patch(0x85)); // JNE → helper
                    }
                    null_patches.push(self.emit_jmp_rel32_patch()); // → `0`
                    self.patch_rel32_to_here(hierarchy);
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[cratonvm-jitc] sp instanceof proxy ways: {} pc={pc} target={target_class_id} \
                             cell={cell:#x} hit_ways={}",
                            self.method_key,
                            hit_ways.len()
                        );
                    }
                }
                if final_miss_target {
                    // r9w3 (x64obj3): the target is one of the
                    // `final` boot classes of
                    // [`instanceof_miss_is_final_boot_class`], so a
                    // plain object of any OTHER class is not an
                    // instance. The helper's non-hierarchy admissions
                    // (lambda proxies, the autobox wrapper) live at
                    // class ids >= 0x8000_0000; those, read as a
                    // negative i32, still take the helper:
                    // CMP DWORD [RAX+class_id_off], 0 ; JL → helper.
                    self.buf.emit(&[0x83, 0xB8]);
                    self.buf.emit(&cid_off.to_le_bytes());
                    self.buf.emit_byte(0x00);
                    slow.push(self.emit_jcc_rel32_patch(0x8C)); // JL → helper
                                                                // r9w5 (typecheck5): the one admission left is the
                                                                // helper's by-NAME loader-duplication fallback — a
                                                                // receiver whose class is ALSO named the target
                                                                // under another id. That needs a name bound to two
                                                                // live ids, which raises the process's
                                                                // duplicate-class-name latch before any instance
                                                                // of the second class exists
                                                                // (`cratonvm_types::duplicate_class_name_seen_addr`).
                                                                // Tested at RUN time, so a duplicate defined after
                                                                // this compile still sends the miss to the helper:
                                                                // MOV R11, &latch ; CMP BYTE [R11], 0 ; JNE → helper.
                                                                // R11 holds no operand slot (slots live in the
                                                                // frame, R8/R9 or R12-R15) and the helper call
                                                                // below clobbers it anyway.
                    if !is_boot {
                        let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
                        self.emit_mov_imm64(R11, latch as i64); // Cast: JIT ABI convention
                        self.emit_cmp_mem8_imm8(R11, 0, 0);
                        slow.push(self.emit_jcc_rel32_patch(0x85)); // JNE → helper
                    }
                    // JIT r21 wave 1 (lane typecheck,
                    // `CRATONVM_JIT_INSTANCEOF_FINAL_MISS_VERDICT`,
                    // default ON): and the receiver display's
                    // hierarchy-only verdict, so an instance-admitted
                    // receiver (an `Unmodifiable*` stamp displaying as a
                    // final JDK class) asks the helper. No display
                    // cell: the miss is not answered inline.
                    let verdict_cell = if crate::ir_lower::instanceof_final_miss_verdict_enabled() {
                        Some(crate::ir_lower::typecheck_display_cell(
                            &self.direct_helpers,
                        ))
                    } else {
                        None
                    };
                    match verdict_cell {
                        Some(Some(cell)) => {
                            // MOV ECX, DWORD [RAX + class_id_off].
                            self.buf.emit(&[0x8B, 0x88]);
                            self.buf.emit(&cid_off.to_le_bytes());
                            let (bytes, edges) =
                                crate::ir_lower::typecheck_receiver_verdict_bytes(cell);
                            let at = self.buf.pos();
                            self.buf.emit(&bytes);
                            slow.extend(edges.into_iter().map(|e| at + e));
                            null_patches.push(self.emit_jmp_rel32_patch()); // → `0`
                        }
                        Some(None) => slow.push(self.emit_jmp_rel32_patch()), // → helper
                        None => null_patches.push(self.emit_jmp_rel32_patch()), // → `0`
                    }
                } else if let Some(display) = sp_instanceof_display_arm_enabled()
                    .then(|| {
                        crate::ir_lower::vh_const_display(&self.direct_helpers, target_class_id)
                    })
                    .flatten()
                {
                    // JIT r21 wave 1 (lane typecheck,
                    // `CRATONVM_JIT_SP_INSTANCEOF_DISPLAY_ARM`): the
                    // optimizing tier's `Op::InstanceOf` display arm,
                    // byte for byte, for the single-pass bodies the
                    // acceptance gate keeps (a typecheck kernel with no
                    // other transform carries no evidence, so its
                    // baseline body is the one that runs). A subclass
                    // or implementor is `1`; with the miss arm
                    // (`CRATONVM_JIT_TYPECHECK_DISPLAY_MISS` and a
                    // target no `synthetic_implements` rule names) a
                    // hierarchy-only non-subtype is `0`; every other
                    // outcome (no display, a lambda-proxy id, a
                    // verdict-0 receiver, the duplicate-name latch)
                    // asks the helper, unchanged.
                    //
                    // MOV ECX, DWORD [RAX + class_id_off] (8B /r, ModRM
                    // 0x88): the class id the display bytes expect in
                    // RCX, zero-extended. They write RCX, R11 and the
                    // flags; RAX keeps the receiver. RCX holds no
                    // operand slot here (the `checkcast` arm above
                    // writes it the same way after the same flush).
                    // (The `MOV ECX` itself is emitted below, after the
                    // row-first arm, which loads its own copy.)
                    // SAFETY: an `intern_typecheck_target` pair, as above.
                    let site_name = unsafe { crate::typecheck_site_name(name_ptr, name_len) };
                    // t1 w8 RL-TC: the IR arm's target screen, with
                    // `CRATONVM_JIT_TYPECHECK_DISPLAY_MISS_ANY_TARGET`
                    // (JIT round 21, lane typecheck) relaxing it the
                    // same way in both tiers.
                    let answer_miss =
                        crate::ir_lower::typecheck_display_miss_admits_target(site_name);
                    // JIT r21 tcp21 (`CRATONVM_JIT_SP_TYPECHECK_ROW_FIRST`,
                    // TCPERF21-4): the receiver's type-check row first -- the
                    // optimizing tier's status-first arm, hit and (behind the
                    // same miss screen as the display arm below) miss. Anything
                    // it does not answer falls through to the display arm.
                    let row_miss_latch = answer_miss.then_some(if is_boot {
                        0
                    } else {
                        cratonvm_types::duplicate_class_name_seen_for_addr(site_name)
                    });
                    if let Some(arm) = self.sp_row_first_arm_for(
                        display.interface,
                        display.depth,
                        target_class_id,
                        row_miss_latch,
                    ) {
                        let at = self.buf.pos();
                        self.buf.emit(&arm.bytes);
                        true_patches.extend(arm.hit.into_iter().map(|e| at + e));
                        null_patches.extend(arm.miss.into_iter().map(|e| at + e));
                        if crate::x64::dbg_jitc_enabled() {
                            eprintln!(
                                "[cratonvm-jitc] sp instanceof row-first arm: {} pc={pc} target={target_class_id} interface={} depth={} miss={}",
                                self.method_key,
                                display.interface,
                                display.depth,
                                if answer_miss { "answered" } else { "DECLINED" }
                            );
                        }
                    }
                    self.buf.emit(&[0x8B, 0x88]);
                    self.buf.emit(&cid_off.to_le_bytes());
                    if answer_miss {
                        let latch = if is_boot {
                            0
                        } else {
                            cratonvm_types::duplicate_class_name_seen_for_addr(site_name)
                        };
                        let (bytes, edges, hit, miss) =
                            crate::ir_lower::typecheck_display_answer_bytes(
                                display,
                                target_class_id,
                                latch,
                            );
                        let at = self.buf.pos();
                        self.buf.emit(&bytes);
                        slow.extend(edges.into_iter().map(|e| at + e));
                        true_patches.push(at + hit);
                        null_patches.push(at + miss);
                    } else {
                        let (bytes, edges) =
                            crate::ir_lower::typecheck_display_hit_bytes(display, target_class_id);
                        let at = self.buf.pos();
                        self.buf.emit(&bytes);
                        slow.extend(edges.into_iter().map(|e| at + e));
                        // Fell through: a subtype.
                        true_patches.push(self.emit_jmp_rel32_patch()); // → `1`
                    }
                    if crate::x64::dbg_jitc_enabled() {
                        eprintln!(
                            "[cratonvm-jitc] sp instanceof display arm: {} pc={pc} target={target_class_id} interface={} depth={} miss={}",
                            self.method_key,
                            display.interface,
                            display.depth,
                            if answer_miss { "answered" } else { "DECLINED" }
                        );
                    }
                }
            }
            // Fall-through and every JNE: the helper.
            for p in slow {
                self.patch_rel32_to_here(p);
            }
        }

        // Call jit_instanceof(vm_ptr, obj_ptr, class_name_ptr, class_name_len) → 0/1
        self.emit_load_vm_context(ARG_REGS[0]); // vm_ptr
        self.load_slot_to_reg(ARG_REGS[1], obj_slot); // obj_ptr
        self.emit_mov_imm64(ARG_REGS[2], name_ptr as i64); // class_name_ptr // Cast: JIT ABI convention
        let (io_helper, io_arg3) =
            match target_class_id.filter(|&c| c != 0 && self.helpers.instanceof_with_target != 0) {
                Some(c) => (
                    self.helpers.instanceof_with_target,
                    (((c as u64) << 32) | (name_len as u64)) as i64,
                ),
                None => (self.helpers.instanceof_check, name_len as i64),
            };
        self.emit_mov_imm64(ARG_REGS[3], io_arg3); // class_name_len | (target_id << 32)
                                                   // Round rx27 (`CRATONVM_JIT_SP_INSTANCEOF_PROXY_WAYS`): the
                                                   // receiver's class id (0 for an array) is kept across the call in a
                                                   // fresh non-reference operand word (the carrier), because the popped
                                                   // receiver slot is no root after the call and the helper may move
                                                   // it. The id never changes for an object, so the fill after the call
                                                   // needs no reference. ARG_REGS[1] (RSI / RDX) holds the receiver,
                                                   // non-null on every edge into the call when the arm exists.
        let sp_proxy_carrier = match sp_proxy_cell {
            Some(_) => match self.push_stack() {
                Some(StackSlot::Frame(off)) => Some(off),
                Some(_) => {
                    self.pop_stack();
                    None
                }
                None => None,
            },
            None => None,
        };
        if let Some(carrier) = sp_proxy_carrier {
            let cid_off = self.helpers.class_id_offset_in_obj as i32; // Cast: x86-64 disp32
            let recv = ARG_REGS[1];
            debug_assert!(recv < 8 && recv != 4 && recv != 5);
            self.buf.emit(&[0x45, 0x31, 0xDB]); // XOR R11D, R11D
                                                // TEST BYTE [recv+KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK
            self.buf.emit(&[
                0xF6,
                0x40 | recv,
                cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                cratonvm_types::KIND_TAG_BYTE_MASK,
            ]);
            self.buf.emit(&[0x75, 0x07]); // JNZ over the 7-byte load: an array keeps 0
            self.buf.emit(&[0x44, 0x8B, 0x98 | recv]); // MOV R11D, [recv+disp32]
            self.buf.emit(&cid_off.to_le_bytes());
            self.emit_store_local(carrier, R11);
        }
        // Round-8 wave-3: defensive callee-saved spill
        // before any GC-triggering CALL.
        self.emit_pre_safepoint_spill();
        // The `checkcast` shape exactly — same four arguments, same
        // name-bytes pointer. Asserted separately so "the same as the
        // one above" stops being a comment.
        cratonvm_jit_api::assert_helper_call_shape!(
            "instanceof_check",
            int_args = 4,
            returns_value = true
        );
        self.emit_call_absolute(io_helper);
        // j27 SPREVIEW: as after `jit_checkcast` (its resolution errors).
        super::inlining::record_inline_frame_row(self.buf.pos(), self.cur_bc_pc);
        self.emitted_instanceof_call = true;
        // T1.1.2 — instanceof may resolve the target class
        // on demand, allocating a Class mirror. Emit the
        // oop map even though the return value is a
        // primitive int.
        self.emit_oop_map_for_safepoint();
        // i11-L2: at a site its compile door could not bind, the
        // helper resolves the target through the holder's loader and
        // RAISES what the interpreter raises there — the
        // `IllegalAccessError` of an inaccessible class (JVMS §5.4.4)
        // or the resolution error of a missing one (§6.5) — as a
        // pending exception and the `i64::MIN` sentinel, exactly as
        // `jit_checkcast` does. `0`/`1` never collide with it. Only
        // the helper path is checked: the inline stubs cannot raise.
        // `emitted_instanceof_call` already forces the
        // dispatch-aware entry the throwable needs.
        // Round rx27: the carrier leaves the simulated stack BEFORE the
        // exception check, so a frame snapshot the check files describes the
        // stack exactly as without the arm. Nothing emitted from here to the
        // fill below writes the carrier's word on the normal path.
        if sp_proxy_carrier.is_some() {
            self.pop_stack();
        }
        self.emit_post_invoke_exception_check(b'I');
        // Round rx27 (`CRATONVM_JIT_SP_INSTANCEOF_PROXY_WAYS`): the helper's
        // answer for a plain lambda-proxy receiver becomes the matching way
        // (a hit way for `1`, as `crate::ir_lower::proxy_hit_way_fill_bytes`
        // does it; the miss way for `0`), exactly the optimizing tier's fill.
        // MOV R11, [carrier] ; TEST R11D, R11D ; JNS keep ; TEST EAX, EAX ;
        // JZ miss ; MOV RAX, cell ; fill ; MOV EAX, 1 ; JMP keep ;
        // miss: MOV RAX, cell ; MOV [RAX+4], R11D ; XOR EAX, EAX ; keep:
        if let (Some(cell), Some(carrier)) = (sp_proxy_cell, sp_proxy_carrier) {
            self.emit_load_local(R11, carrier);
            self.buf.emit(&[0x45, 0x85, 0xDB]); // TEST R11D, R11D
            let not_proxy = self.emit_jcc_rel32_patch(0x89); // JNS → keep
            self.buf.emit(&[0x85, 0xC0]); // TEST EAX, EAX
            let to_miss = self.emit_jcc_rel32_patch(0x84); // JZ → miss
            self.emit_mov_imm64(RAX, cell as i64); // Cast: JIT ABI convention
            self.buf.emit(&crate::ir_lower::proxy_hit_way_fill_bytes(
                false,
                sp_proxy_two_hit_ways,
            ));
            self.emit_mov_imm32_sx(RAX, 1);
            let written = self.emit_jmp_rel32_patch();
            self.patch_rel32_to_here(to_miss);
            self.emit_mov_imm64(RAX, cell as i64); // Cast: JIT ABI convention
            self.buf
                .emit(&[0x44, 0x89, 0x58, crate::ir_lower::PROXY_WAY_MISS_DISP]); // MOV [RAX+4], R11D
            self.emit_xor_reg_self(RAX);
            self.patch_rel32_to_here(not_proxy);
            self.patch_rel32_to_here(written);
        }
        if let Some((if_pc, target_pc, jump_if_true, use_branch_hints)) = fused_branch {
            let mut out_patches = Vec::new();
            self.emit_test_r32_r32(RAX);
            let cc = if jump_if_true { 0x85 } else { 0x84 };
            self.emit_c1_branch_profile(if_pc, cc);
            if use_branch_hints {
                if let Some(&is_taken) = self.branch_hints.get(&if_pc) {
                    self.buf.emit_byte(if is_taken { 0x3E } else { 0x2E });
                }
            }
            let helper_patch = self.emit_jcc_rel32_patch(cc);
            out_patches.push((helper_patch, target_pc));

            let (taken_patches, fall_patches) = if jump_if_true {
                (true_patches, null_patches)
            } else {
                (null_patches, true_patches)
            };
            if self.c1_branch_cells(if_pc).is_some() {
                if !taken_patches.is_empty() {
                    let past_taken = self.emit_jmp_rel32_patch();
                    for p in taken_patches {
                        self.patch_rel32_to_here(p);
                    }
                    self.emit_c1_branch_profile_known(if_pc, true);
                    let jmp_target = self.emit_jmp_rel32_patch();
                    out_patches.push((jmp_target, target_pc));
                    self.patch_rel32_to_here(past_taken);
                }
                if !fall_patches.is_empty() {
                    let past_fall = self.emit_jmp_rel32_patch();
                    for p in fall_patches {
                        self.patch_rel32_to_here(p);
                    }
                    self.emit_c1_branch_profile_known(if_pc, false);
                    self.patch_rel32_to_here(past_fall);
                }
            } else {
                for p in taken_patches {
                    out_patches.push((p, target_pc));
                }
                for p in fall_patches {
                    self.patch_rel32_to_here(p);
                }
            }
            return out_patches;
        }
        if !null_patches.is_empty() || !true_patches.is_empty() {
            // Helper result in RAX: skip the two stubs.
            let past_helper = self.emit_jmp_rel32_patch();
            let mut join: Vec<usize> = vec![past_helper];
            if !null_patches.is_empty() {
                for p in null_patches {
                    self.patch_rel32_to_here(p);
                }
                // XOR EAX, EAX — null is not an instance of anything.
                self.emit_xor_reg_self(RAX);
                if !true_patches.is_empty() {
                    join.push(self.emit_jmp_rel32_patch());
                }
            }
            if !true_patches.is_empty() {
                for p in true_patches {
                    self.patch_rel32_to_here(p);
                }
                // MOV RAX, 1 — the receiver is exactly the target.
                self.emit_mov_imm32_sx(RAX, 1);
            }
            for p in join {
                self.patch_rel32_to_here(p);
            }
        }
        // Result (0 or 1) is in RAX — push onto stack
        self.push_from_rax();
        Vec::new()
    }
}

/// `CRATONVM_JIT_SP_INSTANCEOF_PROXY_WAYS` (round rx27, lane compile; perf,
/// **opt-in** `=1`): the single-pass `instanceof` arm gets the optimizing
/// tier's lambda-proxy ways (`crate::ir_lower::ir_instanceof_proxy_ways_enabled`,
/// with `CRATONVM_JIT_IR_PROXY_TWO_HIT_WAYS` read the same way): a proxy
/// receiver (class id `>= 0x8000_0000`) in a hit way is `1` inline, in the miss
/// way `0` inline while the duplicate-name latch is down, and any other proxy
/// calls `jit_instanceof`, whose answer fills the way. The cell is a
/// `crate::TypecheckSeenCell` the body owns (`Compiler::sp_proxy_cells`, moved
/// onto `CompiledMethod::_jit_typecheck_seen_cells` at finalize), one per
/// interned target per body. Sound for the optimizing tier's reasons: a proxy's
/// answer is a function of its call-site row and the resolved target, and a
/// miss is trusted only behind the latch. Page:
/// `docs/feature-designs/jit-ir-optimizations.md`.
/// Read per site at compile time.
pub(super) fn sp_instanceof_proxy_ways_enabled() -> bool {
    false
}

impl Compiler {
    /// The lambda-proxy cell of the interned target `name` in this body
    /// ([`sp_instanceof_proxy_ways_enabled`]): created on first use, owned by
    /// `sp_proxy_cells` until the artifact takes it.
    pub(super) fn sp_proxy_cell_for(&mut self, name: usize) -> usize {
        if let Some((_, cell)) = self.sp_proxy_cells.iter().find(|(n, _)| *n == name) {
            return cell.as_ptr() as usize;
        }
        let cell: Box<crate::TypecheckSeenCell> = Box::default();
        let addr = cell.as_ptr() as usize;
        self.sp_proxy_cells.push((name, cell));
        addr
    }
}

/// `CRATONVM_JIT_INSTANCEOF_FINAL_MISS` (token `instanceof-final-miss`) —
/// answer a compiled `instanceof` whose target is a `final` boot class
/// ([`instanceof_miss_is_final_boot_class`]) with an inline `0` for a plain
/// object of any other class, instead of calling `jit_instanceof`.
///
/// Default ON since round 9 wave 5 (`typecheck5`); `=0` (or `false`/`off`/
/// `no`) opts out. It was opt-in through waves 3-4 because the runtime helper
/// admits some receivers by NAME (its loader-duplication fallback): a
/// `String`/box instance stamped with a class id other than the one the site
/// resolved would have been answered wrongly here, in the silent direction.
/// That needs a binary name bound to two live `ClassId`s, and every path that
/// can make one raises `cratonvm_types`' duplicate-class-name latch before the
/// second class is published. The emitted miss now tests that latch at RUN
/// time (`CMP BYTE [latch], 0 ; JNE → helper`), so the one open route of
/// `instanceof-final-miss-needs-a-duplicate-name-latch-to-default-on` is closed
/// by construction rather than by the absence of a known instance.
///
/// Measured on `C2Loop dispatch 8` (wave-4 binary, rounds 4-7 of three
/// interleaved runs each): 181 ms mean off, 140 ms on (-23 %), identical
/// checksums, equal to HotSpot's.
///
/// Read per site at compile time, like `inline_primitive_putfield_enabled`.
pub(super) fn instanceof_final_miss_enabled() -> bool {
    true
}

/// Whether `x instanceof <name>` is exactly "`x`'s class IS `<name>`" for every
/// plain (non-array) object whose class id is a real, densely-assigned one.
///
/// Only `final` classes of `java/lang`, for three reasons that must all hold:
///
/// * `final` — no subclass can ever be loaded, so the hierarchy walk can add
///   nothing, now or later (redefinition cannot change modifiers or
///   supertypes either);
/// * `java/lang/*` — a non-bootstrap loader may not define a class in a
///   `java/` package (`class_manager`'s "Prohibited package name" guard), so
///   the helper's by-name loader-duplication fallback has no second class to
///   find. The guard has exempt define paths (`Unsafe.defineClass`'s
///   privileged define, `allow_redefine`), so this is backed at run time by
///   the duplicate-class-name latch the emitted code tests
///   (`cratonvm_types::duplicate_class_name_seen_addr`), which every such
///   path raises before the second class is published;
/// * none of these is an interface, and none is a target of the helper's
///   out-of-hierarchy admissions (`synthetic_implements`' table, annotation
///   and lambda proxies — all interface or `MemorySegment`-family targets).
///
/// The receiver-id half of the proof (lambda proxies and the autobox wrapper
/// sit at ids `>= 0x8000_0000`) is enforced by the emitted code, not here.
pub(super) fn instanceof_miss_is_final_boot_class(name: &str) -> bool {
    matches!(
        name,
        "java/lang/String"
            | "java/lang/Integer"
            | "java/lang/Long"
            | "java/lang/Short"
            | "java/lang/Byte"
            | "java/lang/Character"
            | "java/lang/Boolean"
            | "java/lang/Float"
            | "java/lang/Double"
    )
}

#[cfg(test)]
mod r9w3_instanceof_final_miss_tests;

/// `CRATONVM_JIT_SP_CHECKCAST_DISPLAY_ARM` (netty compression wall, 2026-10-14;
/// **default ON**, `=0` keeps the exact-class compare alone): the single-pass
/// tier's inline `checkcast` answers a SUBCLASS or implementor of the target
/// from the VM's supers display before calling `jit_checkcast`, as the
/// optimizing tier's `Op::CheckCast` has since JIT r20 wave 11
/// (`CRATONVM_JIT_TYPECHECK_DISPLAY_ARM`, which this also needs).
///
/// The casts it exists for are single-pass bodies on purpose: tiny accessors
/// whose optimizing body carries no evidence and is abandoned, so the baseline
/// body is the one that runs -- netty's covariant
/// `UnpooledSlicedByteBuf.unwrap()` (`(AbstractByteBuf) super.unwrap()` on an
/// `AdaptiveByteBuf`) under every sliced `getInt`, and the JDK's
/// `Buffer.session()` (`(AbstractMemorySegmentImpl) segment` on a
/// `NativeMemorySegmentImpl`) under every FFM-backed `ByteBuffer` access. Each
/// called the helper, whose heap-membership walk and memo scan were ~10 % of
/// `SnappyIntegrationTest#testHugeDecompress`. Read per site.
pub(crate) fn sp_checkcast_display_arm_enabled() -> bool {
    crate::ir_lower::typecheck_display_arm_enabled()
}

/// `CRATONVM_JIT_SP_INSTANCEOF_DISPLAY_ARM` (JIT r21 wave 1, lane typecheck;
/// **default ON** since 2026-10-27, `=0` kills): the single-pass tier's inline
/// `instanceof` answers a subclass or implementor of a non-final target from
/// the VM's supers display, and (with `CRATONVM_JIT_TYPECHECK_DISPLAY_MISS`) a
/// hierarchy-only miss, before calling `jit_instanceof` -- the optimizing
/// tier's `Op::InstanceOf` arm (`typecheck_display_answer_bytes`), which the
/// single-pass `instanceof` never had while its `checkcast` twin got the hit
/// arm (`sp_checkcast_display_arm_enabled`). Needs
/// `CRATONVM_JIT_TYPECHECK_DISPLAY_ARM`. Read per site.
///
/// Reviewed safe in r22 (T1) and left off for want of a row it moved. The row:
/// `jdk.nio.zipfs.ZipFileSystem.getFileAttributes` runs its single-pass body
/// (the optimizing tier refuses it), and its `inode instanceof Entry` misses on
/// every directory node, a plain `IndexNode`: 99.8 % of the 4.2 M
/// `jit_instanceof` calls of six `ZipFsFinalizerChurn` rounds. With the arm
/// the helper is not called.
pub(crate) fn sp_instanceof_display_arm_enabled() -> bool {
    crate::ir_lower::typecheck_display_arm_enabled()
}

/// `CRATONVM_JIT_SP_TYPECHECK_ARRAY_TARGETS` (JIT r21 wave 2, lane
/// typecheck, TYPECHECK21-3b; **default ON (flipped; `=0` kills)**): the single-pass
/// `instanceof` / `checkcast` against a one-dimensional reference array type
/// `[LT;` answer an array receiver whose component is `T` or a proven
/// subtype inline -- the IR's `CRATONVM_JIT_TYPECHECK_ARRAY_TARGETS` bytes
/// (`ir_lower::typecheck_array_hit_bytes`). Read per site.
pub(crate) fn sp_typecheck_array_targets_enabled() -> bool {
    // R22-AB-FLIP: default ON since the JIT r22 opt-in A/B (docs/feature-designs/jit-ir-optimizations.md); `=0` is the kill switch.
    true
}

impl Compiler {
    /// JIT r21 wave 2 (lane typecheck, TYPECHECK21-3b): the array-target arm
    /// in front of a single-pass type check's plain-object arms, with RAX = a
    /// non-null trusted receiver. A plain receiver skips it; an array is
    /// answered by `ir_lower::typecheck_array_hit_bytes` (hits appended to
    /// `hits`, declines to `slow`). With `zero` (an `instanceof`; tca21) a
    /// plain object or a primitive array is answered `0` here instead of
    /// skipping, and a reference array the hit bytes cannot prove asks the
    /// component's display miss (`ir_lower::typecheck_array_component_miss_bytes`:
    /// `0` appended to `zero`) before the helper. Emits nothing unless the switch is on,
    /// the site is a `[L...;` target with a component answer, and the class
    /// id sits at header offset 0 (the bytes read `[RAX]`). Writes RCX, R11
    /// and the flags; RAX is preserved. The caller has flushed the scratch
    /// registers, so neither holds an operand slot.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sp_emit_typecheck_array_arm(
        &mut self,
        name_ptr: *const u8,
        name_len: usize,
        target_class_id: u32,
        hits: &mut Vec<usize>,
        slow: &mut Vec<usize>,
        pc: usize,
        op: &str,
        zero: Option<&mut Vec<usize>>,
    ) {
        if !sp_typecheck_array_targets_enabled() || self.helpers.class_id_offset_in_obj != 0 {
            return;
        }
        // SAFETY: an `intern_typecheck_target` pair, leaked for the life of
        // the process.
        let site_name = unsafe { crate::typecheck_site_name(name_ptr, name_len) };
        let Some(plan) = crate::ir_lower::typecheck_array_plan_any_tier(
            &self.direct_helpers,
            site_name,
            target_class_id,
        ) else {
            return;
        };
        // tca21 (TCARRAY21-1 / -4): with `zero` (an `instanceof`) the IR arm's
        // miss guard runs first -- a plain object or a primitive array is
        // never a `T[]` -- and the hit arm's declines try the component's
        // display miss below. The guard rides `CRATONVM_JIT_TYPECHECK_ARRAY_ARM`
        // + `_ARRAY_MISS`, the component miss `CRATONVM_JIT_TYPECHECK_DISPLAY_MISS`.
        let mut zero = zero.filter(|_| crate::typecheck_rows::typecheck_array_miss_guard_enabled());
        let plain = match zero.as_deref_mut() {
            Some(zero) => {
                let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
                let guard = crate::typecheck_rows::typecheck_array_miss_guard_bytes(latch);
                let at = self.buf.pos();
                self.buf.emit(&guard.bytes);
                slow.extend(guard.slow.into_iter().map(|e| at + e));
                zero.extend(guard.zero.into_iter().map(|e| at + e));
                None
            }
            None => {
                // TEST BYTE [RAX+KIND_TAGS_BYTE_OFFSET], KIND_TAG_BYTE_MASK ; JE plain.
                self.buf.emit(&[
                    0xF6,
                    0x40,
                    cratonvm_types::KIND_TAGS_BYTE_OFFSET as u8, // Cast: x86-64 disp8
                    cratonvm_types::KIND_TAG_BYTE_MASK,
                ]);
                Some(self.emit_jcc_rel32_patch(0x84))
            }
        };
        let (bytes, edges, arm_hits) = crate::ir_lower::typecheck_array_hit_bytes(plan);
        let at = self.buf.pos();
        self.buf.emit(&bytes);
        hits.extend(arm_hits.into_iter().map(|h| at + h));
        match (zero, plan.display) {
            (Some(zero), Some(display))
                if !plan.object_component && crate::ir_lower::typecheck_display_miss_enabled() =>
            {
                // The declines land on the component's display answer: RAX is
                // a reference array here (the guard has run), so its header id
                // is the component's. Writes RCX, R11 and the flags.
                for e in edges {
                    self.patch_rel32_to_here(at + e);
                }
                let latch = cratonvm_types::duplicate_class_name_seen_for_addr(site_name);
                let (miss_bytes, miss_edges, miss_hit, miss_miss) =
                    crate::ir_lower::typecheck_array_component_miss_bytes(
                        display,
                        plan.component,
                        latch,
                    );
                let miss_at = self.buf.pos();
                self.buf.emit(&miss_bytes);
                slow.extend(miss_edges.into_iter().map(|e| miss_at + e));
                hits.push(miss_at + miss_hit);
                zero.push(miss_at + miss_miss);
            }
            _ => slow.extend(edges.into_iter().map(|e| at + e)),
        }
        if let Some(plain) = plain {
            self.patch_rel32_to_here(plain);
        }
        if crate::x64::dbg_jitc_enabled() {
            eprintln!(
                "[cratonvm-jitc] sp {op} array arm: {} pc={pc} target={target_class_id} component={} object={}",
                self.method_key, plan.component, plan.object_component
            );
        }
    }
}
