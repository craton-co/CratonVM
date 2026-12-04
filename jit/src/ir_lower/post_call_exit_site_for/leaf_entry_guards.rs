// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

impl<'a> Lowerer<'a> {

    /// Round 12 wave 8 (lane callcost,
    /// `r12w8-callcost-dominated-self-call-samples-FIXED-20260927.md`): mark every
    /// direct self-call whose stack sample another direct self-call already
    /// answered on every path to it, so [`Self::emit_self_recursive_call`]
    /// emits no sample there.
    ///
    /// The sample is `MOVZX EAX, SP; CMP EAX, span; JA` plus the guard helper
    /// on its slow side, and it is a pure function of RSP: `span` is this
    /// body's constant, and the helper answers `sp > floor` against a floor
    /// fixed per thread (`jit_self_call_stack_guard`). RSP is the same at every
    /// self-call of one activation -- the prologue's `SUB RSP` is the only
    /// adjustment that outlives a node, and a self-call reserves no stack
    /// arguments. So when site `S1` dominates site `S2`, `S2`'s sample repeats
    /// the answer `S1` got in the same activation: pass (or a helper that
    /// returned 0) at `S1` is pass at `S2`, and a trip at `S1` left the frame
    /// through the call-exception stub, so `S2` is never reached. Within one
    /// block the earlier node dominates; across blocks the schedule's
    /// dominator relation answers (a site in an unreachable block is never
    /// executed, so eliding it is moot). The IR builds no handler blocks, so
    /// nothing re-enters the body between the two sites except the callee
    /// deopt service's resume at `S1`'s own `.keep`.
    ///
    /// Planned only for a loop-free block CFG, where no OSR entry can land
    /// past `S1`; `lower_inner_attempt` also refuses the compile if an OSR
    /// entry was emitted anyway, or if a planned site was not lowered through
    /// the self-call route (its sample would then be missing too). Kill
    /// switch: `CRATONVM_JIT_IR_SELF_CALL_SAMPLE_DOMINATED=0`, read per
    /// compile.
    pub(in crate::ir_lower) fn plan_self_call_sample_elision(&mut self) {
        if self.mir_mode != MirMode::Off || schedule_block_cfg_has_cycle(self.schedule) {
            return;
        }
        let mut sites: Vec<(usize, usize, NodeId)> = Vec::new();
        for (b, block) in self.schedule.blocks.iter().enumerate() {
            for (i, &n) in block.nodes.iter().enumerate() {
                if self
                    .graph
                    .nodes
                    .get(n as usize)
                    .is_some_and(Self::is_direct_self_call)
                {
                    sites.push((b, i, n));
                }
            }
        }
        if sites.len() < 2 {
            return;
        }
        let schedule: &Schedule = self.schedule;
        let mut dominated = vec![false; self.graph.nodes.len()];
        let mut any = false;
        for &(b2, i2, n2) in &sites {
            let covered = sites.iter().any(|&(b1, i1, n1)| {
                if n1 == n2 {
                    return false;
                }
                if b1 == b2 {
                    i1 < i2
                } else {
                    schedule.dom.is_reachable(b1) && schedule.dom.dominates(b1, b2)
                }
            });
            if covered {
                if let Some(cell) = dominated.get_mut(n2 as usize) {
                    *cell = true;
                    any = true;
                }
            }
        }
        if any {
            self.self_call_sample_dominated = dominated;
            self.self_call_sites_planned = sites.len();
        }
    }

    /// The incoming ABI register of `id` when it is an `int` parameter the
    /// prologue receives in a register (the same mapping
    /// [`Self::emit_prologue`] stores from: `ENTRY_ABI_REGS[base + idx]`).
    pub(in crate::ir_lower) fn entry_fast_int_param_reg(&self, id: NodeId) -> Option<u8> {
        let node = self.graph.nodes.get(id as usize)?;
        let Op::Param(idx) = node.op else {
            return None;
        };
        if node.ty != IrType::Int {
            return None;
        }
        let idx = usize::from(idx);
        let base = usize::from(self.needs_context);
        let reg_count = self
            .num_params
            .min(ENTRY_ABI_REGS.len().saturating_sub(base));
        if idx >= reg_count {
            return None;
        }
        ENTRY_ABI_REGS.get(base + idx).copied()
    }

    /// `id`'s value when it is an `int` constant that fits an `imm32`.
    pub(in crate::ir_lower) fn entry_fast_int_const(&self, id: NodeId) -> Option<i64> {
        let node = self.graph.nodes.get(id as usize)?;
        let Op::Const(k) = node.op else {
            return None;
        };
        if node.ty != IrType::Int || i32::try_from(k).is_err() {
            return None;
        }
        Some(k)
    }

    /// What block `block_idx` returns, when it is exactly "`return` an `int`
    /// parameter or constant" entered only from block 0: its one predecessor
    /// is the entry block, it has no successor, every data node in it is
    /// skippable, and its terminator is an `Op::Return` of such a value.
    ///
    /// The scheduler splits the entry `If`'s edges, so the return block is
    /// usually reached through an empty pass-through block (no nodes, no
    /// terminator, one successor); up to four such blocks are followed, each
    /// entered only from the block before it.
    ///
    /// Round 16 (lane codegen, CG16-1): the return block may also be a JOIN
    /// that ends the method -- javac's `return n < 2 ? n : f(n - 1) + f(n - 2);`
    /// meets its two arms at one `ireturn` of a phi. The path to it from block
    /// 0 is still pass-throughs only (at least one), and what it returns is
    /// read on THIS edge ([`Self::entry_fast_join_value`]). Every other node of
    /// the join is skipped under the same purity rule. Kill switch:
    /// `CRATONVM_JIT_IR_ENTRY_FAST_RETURN_PHI=0`.
    pub(in crate::ir_lower) fn entry_fast_return_value(
        &self,
        block_idx: usize,
    ) -> Option<EntryFastValue> {
        let mut pred = 0usize;
        let mut cur = block_idx;
        let mut hops = 0;
        let mut join_pred: Option<usize> = None;
        let block = loop {
            let block = self.schedule.blocks.get(cur)?;
            if block.predecessors.len() != 1 || block.predecessors.first() != Some(&pred) {
                // A join that returns, entered from `pred` (among others)
                // through at least one pass-through of this edge alone.
                if hops == 0
                    || !block.successors.is_empty()
                    || !block.predecessors.contains(&pred)
                    || !ir_entry_fast_return_phi_enabled()
                {
                    return None;
                }
                join_pred = Some(pred);
                break block;
            }
            if block.successors.is_empty() {
                break block;
            }
            if hops >= 4
                || block.terminator.is_some()
                || !block.nodes.is_empty()
                || block.successors.len() != 1
            {
                return None;
            }
            hops += 1;
            pred = cur;
            cur = *block.successors.first()?;
        };
        let term = self.graph.nodes.get(block.terminator? as usize)?;
        if term.op != Op::Return || term.inputs.len() != 2 {
            return None;
        }
        let mut val = *term.inputs.get(1)?;
        if val == NO_NODE {
            return None;
        }
        let skippable = block.nodes.iter().all(|&n| {
            self.graph
                .nodes
                .get(n as usize)
                .is_some_and(|x| entry_fast_return_may_skip(&x.op))
        });
        if !skippable {
            return None;
        }
        if let Some(p) = join_pred {
            val = self.entry_fast_join_value(cur, p, val)?;
        }
        if let Some(reg) = self.entry_fast_int_param_reg(val) {
            return Some(EntryFastValue::Reg(reg));
        }
        self.entry_fast_int_const(val).map(EntryFastValue::Imm)
    }

    /// The value the join block `join` returns when it is entered from
    /// `pred` (round 16, lane codegen, CG16-1): `val` itself when it is not a
    /// phi of the join's merge (a value defined above the join is the same on
    /// every edge), else the phi's input on the merge input `pred` feeds --
    /// the same edge-to-input mapping [`Self::gather_phi_copies`] copies from
    /// and [`Self::entry_fold_phi_edge`] evaluates. `None` when that edge
    /// feeds no merge input or more than one, or `val` is a phi of another
    /// merge.
    pub(in crate::ir_lower) fn entry_fast_join_value(
        &self,
        join: usize,
        pred: usize,
        val: NodeId,
    ) -> Option<NodeId> {
        let merge_ctrl = self.schedule.blocks.get(join)?.ctrl;
        let merge = self.graph.nodes.get(merge_ctrl as usize)?;
        if !matches!(merge.op, Op::Merge | Op::Region) {
            return None;
        }
        let node = self.graph.nodes.get(val as usize)?;
        if node.op != Op::Phi {
            return Some(val);
        }
        if node.inputs.first() != Some(&merge_ctrl) {
            return None;
        }
        let mut from_pred = merge
            .inputs
            .iter()
            .enumerate()
            .filter(|&(_, &ctrl_in)| self.block_of_ctrl(ctrl_in) == Some(pred))
            .map(|(k, _)| k);
        let k = from_pred.next()?;
        if from_pred.next().is_some() {
            return None;
        }
        let src = *node.inputs.get(k + 1)?;
        (src != NO_NODE).then_some(src)
    }

    /// Round 12 wave 8 (lane callcost,
    /// `r12w8-callcost-entry-fast-return-FIXED-20260927.md`): the shape
    /// [`Self::emit_entry_fast_return`] recognises, or `None`.
    ///
    /// Block 0 holds only skippable data nodes and ends in an `If` on
    /// `Cmp(cc, p, k)` (either operand order), `p` an `int` parameter that
    /// arrives in a register and `k` an `int` constant; one of the two edges
    /// is a block that only returns an `int` parameter (in a register) or an
    /// `int` constant. Every node the fast path skips is on the pure allowlist,
    /// so skipping it is unobservable; the compare it keeps is the same signed
    /// 32-bit `CMP` the `If` arm emits for two `int`s
    /// (`emit_fused_int_compare`), taken on the same edge (`successors[0]` is
    /// the true edge there and here).
    pub(in crate::ir_lower) fn plan_entry_fast_return(&self) -> Option<EntryFastReturn> {
        if self.poison_int_high_on || self.mir_mode != MirMode::Off {
            return None;
        }
        let entry = self.schedule.blocks.first()?;
        let term = self.graph.nodes.get(entry.terminator? as usize)?;
        if term.op != Op::If || entry.successors.len() != 2 {
            return None;
        }
        let cond = self.graph.nodes.get(*term.inputs.get(1)? as usize)?;
        let Op::Cmp(cc) = cond.op else {
            return None;
        };
        let a = *cond.inputs.first()?;
        let b = *cond.inputs.get(1)?;
        let (cmp_reg, k, cc, param) = match (
            self.entry_fast_int_param_reg(a),
            self.entry_fast_int_const(b),
        ) {
            (Some(reg), Some(k)) => (reg, k, cc, a),
            _ => match (
                self.entry_fast_int_const(a),
                self.entry_fast_int_param_reg(b),
            ) {
                (Some(k), Some(reg)) => (reg, k, cc.swapped(), b),
                _ => return None,
            },
        };
        let imm = i32::try_from(k).ok()?;
        let skippable = entry.nodes.iter().all(|&n| {
            self.graph
                .nodes
                .get(n as usize)
                .is_some_and(|x| entry_fast_return_may_skip(&x.op))
        });
        if !skippable {
            return None;
        }
        let true_block = *entry.successors.first()?;
        let false_block = *entry.successors.get(1)?;
        if true_block == false_block {
            return None;
        }
        let (value, ret_cc) = match self.entry_fast_return_value(true_block) {
            Some(v) => (v, cc),
            None => (self.entry_fast_return_value(false_block)?, cc.negate()),
        };
        Some(EntryFastReturn {
            cmp_reg,
            imm,
            ret_cc,
            value,
            param,
        })
    }

    /// Round 12 wave 8 (lane callcost): the entry fast return. Emitted right
    /// after the not-entrant pad, before the prologue:
    ///
    /// ```text
    ///   NOP5                      ; ENTRY_PATCH_PAD (offset 0, unchanged)
    ///   CMP  <p>32, imm           ; the entry block's compare, on the ABI register
    ///   Jcc  .fast_return         ; outlined after the body
    ///   PUSH RBP ; ...            ; the ordinary prologue and body
    ///   ...
    /// .fast_return:
    ///   MOV  RAX, <p> | imm       ; what the return block returns
    ///   RET
    /// ```
    ///
    /// For a base case (`fib`'s `if (n <= 1) return n;`, entered on about half
    /// of all its compiled activations) the call no longer builds a frame,
    /// saves the callee-saved file, stores the context and the parameter,
    /// zeroes the thread and safepoint-id words, publishes the frame record,
    /// polls, and restores it all: four instructions instead of about thirty.
    ///
    /// Why nothing observable is skipped:
    ///
    /// * the skipped nodes are pure ([`entry_fast_return_may_skip`]), and the
    ///   value returned is the full path's own: `Op::Return` loads the
    ///   parameter's prologue word, which is the whole incoming register;
    /// * no instruction on the fast path can reach a safepoint, a helper, a
    ///   trap or a deopt, so no stack walk, collection or frame-state reader
    ///   ever sees an activation without its frame; the frame record keeps
    ///   naming the caller, which is the frame that is really innermost;
    /// * only RAX and the flags are written: the callee-saved file and RSP are
    ///   the caller's, untouched;
    /// * the entry poll is skipped only on a path that makes no call and has
    ///   no loop, so every stop a thread can make is still preceded by a poll
    ///   within a bounded number of instructions;
    /// * offset 0 is still the pad, so a not-entrant patch still intercepts
    ///   every entry, a direct self-call included.
    ///
    /// Kill switch: `CRATONVM_JIT_IR_ENTRY_FAST_RETURN=0`, read per compile.
    /// JIT round 22 wave 12, lane runtime (`CRATONVM_JIT_IR_SWEEP_ENTRY_COUNTER`,
    /// behaviour, default ON, `=0` the old uncounted optimizing body; page
    /// `r22-w7-code-cache-sweep-phases-bistable-FIXED-20261020.md`): the single-pass
    /// tier's two-instruction entry counter (`x64::frames::emit_entry_invocation_counter`,
    /// the same `MOV R10, imm64; ADD qword [R10+0], 1`), in an optimizing body,
    /// right after the not-entrant pad (so every entry counts, a fast return
    /// included), and ONLY while the cold-body sweeper is armed
    /// (`CRATONVM_JIT_CODE_CACHE_SWEEP`, opt-in).
    ///
    /// Why: the sweeper's only usage signal is the entry count
    /// ([`crate::CompiledMethod::entry_count`]), and an optimizing body had no
    /// counter (`crate::entry_counter`'s "C2 bodies" note), so it read `0` at
    /// every sweep and was withdrawn as cold on the second sweep after it
    /// published -- the HOTTEST bodies, while they were being called (w12
    /// measurement: phase-3 bodies published, then demoted to the interpreter,
    /// `compiled bodies per phase now: [0,0,0,0]`). With the sweeper off
    /// nothing reads an optimizing body's count, so nothing is emitted and the
    /// body is byte-identical to before (the layout tests run unarmed).
    ///
    /// R10 at entry is dead under both ABIs (never an argument register) and
    /// is already the single-pass prologue's scratch for this counter.
    pub(in crate::ir_lower) fn emit_sweep_entry_counter(
        &mut self,
    ) -> Option<Box<crate::entry_counter::JitEntryCounter>> {
        if !crate::code_cache_sweep_enabled()
            || !crate::entry_counter::entry_counter_enabled_for_this_compile()
            || !crate::jit_code_cache_should_instrument_ir_for_sweep()
        {
            return None;
        }
        let counter = Box::new(crate::entry_counter::JitEntryCounter::new());
        // Cast: a heap address in the imm64 field, bit pattern reinterpreted.
        let addr = counter.count_addr() as u64;
        // MOV R10, imm64 (REX.W + REX.B, B8+r).
        self.buf.emit(&[0x49, 0xBA]);
        self.buf.emit(&addr.to_le_bytes());
        // ADD qword [R10 + disp8], imm8 (REX.W + REX.B, 83 /0, mod=01 rm=010).
        let disp = crate::entry_counter::JitEntryCounter::COUNT_OFFSET as u8; // Cast: the offset is 0 (asserted where it is defined)
        self.buf.emit(&[0x49, 0x83, 0x42, disp, 0x01]);
        Some(counter)
    }

    pub(in crate::ir_lower) fn emit_entry_fast_return(&mut self) {
        // Round 15 wave 1 (lane sync, SS8-2): a self-locking body never
        // returns without taking its monitor (the plan's own purity screen
        // refuses its entry block's `MonitorEnter` too; this says so).
        if self.self_lock.is_some() {
            return;
        }
        let Some(plan) = self.plan_entry_fast_return() else {
            return;
        };
        self.emit_cmp_reg_imm(plan.cmp_reg, plan.imm, false);
        self.buf.emit(&[0x0F, plan.ret_cc.x64_cc()]); // Jcc rel32 .fast_return
        let patch = self.buf.pos();
        self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
        self.entry_fast_return = Some((patch, plan.value));
        self.emit_entry_fold(&plan);
        // Round 14 wave 6 (lane callcost2, CE-1): the same answers, for the
        // direct self-calls of this body (`emit_self_call_answer`).
        if ir_self_call_answer_enabled() {
            self.self_call_answer = Some(SelfCallAnswer {
                param: plan.param,
                imm: plan.imm,
                ret_cc: plan.ret_cc,
                value: plan.value,
                fold: self
                    .entry_fold
                    .as_ref()
                    .map(|(_, fold)| (fold.lo, fold.values.clone())),
            });
        }
    }

    /// Round 14 wave 5 (lane callcost, proposal CC5-5 of
    /// `jit-r13-callcost5-proposals-RETIRED-20260929.md`): the call-free activations just past
    /// the entry fast return, folded away.
    ///
    /// CC5-5 asked to shrink-wrap the callee-saved saves of `fib`'s call-free
    /// activations (`n` in `{2, 3}` once two levels are spliced). Read against
    /// the spliced body that cannot pay: every call-free path joins a
    /// call-bearing one at a splice's result phi before the method's one
    /// return, so the shared epilogue owes the full save set on both, and a
    /// save sunk past the entry has to be re-inserted on the call-free edge
    /// into that phi -- which is the path it was meant to spare
    /// (`r12w8-callcost-fib-call-anatomy-FIXED-20261001.md`, "Round 14 wave 5").
    /// Such an activation is a pure function of its argument instead, so this
    /// evaluates the body at compile time for the next few arguments and
    /// answers them without a frame:
    ///
    /// ```text
    ///   CMP  <p>32, k ; J<cc> .fast_return   ; the entry fast return
    ///   CMP  <p>32, hi                       ; every argument < lo left above
    ///   JLE  .fold                           ; outlined after the body
    ///   PUSH RBP ; ...
    /// .fold:                                 ; lo <= p <= hi
    ///   MOV  RAX, r(hi)                      ; sign-extended, as `Op::Const`
    ///   MOV  R11, r(v) ; CMP <p>32, v ; CMOVE RAX, R11   ; each v < hi
    ///   RET
    /// ```
    ///
    /// Why nothing observable is skipped (the entry fast return's argument,
    /// extended from one block to a path):
    ///
    /// * the evaluation ([`Self::entry_fold_eval`]) walks the blocks the body
    ///   would run for that argument, from block 0 through each `If` and
    ///   phi edge to an `Op::Return`, and gives up at the first node that is
    ///   not pure ([`entry_fast_return_may_skip`]: no call, trap, store,
    ///   allocation or safepoint) or not evaluable, so a folded argument's
    ///   activation is exactly `int` arithmetic on it and constants, with
    ///   Java's wrapping and shift masking ([`entry_fold_int_op`]);
    /// * the body is loop-free (no back-edge poll is skipped, no OSR entry
    ///   exists), and it makes a direct self-call somewhere, so the frames
    ///   this removes are a recursion's;
    /// * the stub writes RAX, R11 (caller-saved on both ABIs, and never an
    ///   incoming argument register) and the flags; the callee-saved file and
    ///   RSP stay the caller's;
    /// * offset 0 is still the not-entrant pad;
    /// * an `int` result's high half is not read by any consumer (the
    ///   poison mode proves it, and the plan is off under it), so the
    ///   sign-extended immediate is the full path's value.
    ///
    /// The `JLE` is emitted with a zero `rel32` and patched when the stub is
    /// written; unpatched, it falls into the prologue, which is the full path.
    /// Kill switch: `CRATONVM_JIT_IR_ENTRY_FOLD=0`, read per compile. Census:
    /// `CRATONVM_DBG_IR_ENTRY_FOLD=1` prints one `[ir-entry-fold]` line per
    /// compile that plans an entry fast return: the folded range, or why none.
    pub(in crate::ir_lower) fn emit_entry_fold(&mut self, fast: &EntryFastReturn) {
        let census = false;
        let fold = match self.plan_entry_fold(fast) {
            Ok(fold) => fold,
            Err(why) => {
                if census {
                    eprintln!("[ir-entry-fold] declined: {why}");
                }
                return;
            }
        };
        let Some(hi) = i32::try_from(fold.values.len())
            .ok()
            .and_then(|len| fold.lo.checked_add(len - 1))
        else {
            return;
        };
        self.emit_cmp_reg_imm(fold.cmp_reg, hi, false);
        self.buf.emit(&[0x0F, CmpOp::Le.x64_cc()]); // JLE rel32 .fold
        let patch = self.buf.pos();
        self.buf.emit(&[0x00, 0x00, 0x00, 0x00]);
        if census {
            eprintln!(
                "[ir-entry-fold] folded n in [{}, {hi}] -> {:?} (stopped: {}; self-calls answered: {})",
                fold.lo, fold.values, fold.stop, fold.self_calls
            );
        }
        self.entry_fold = Some((patch, fold));
    }

    /// What [`Self::emit_entry_fold`] folds for the entry fast return `fast`,
    /// or why it folds nothing.
    pub(in crate::ir_lower) fn plan_entry_fold(
        &self,
        fast: &EntryFastReturn,
    ) -> Result<EntryFold, String> {
        if fast.cmp_reg == RAX || fast.cmp_reg == R11 {
            return Err("the argument arrives in a register the stub writes".to_string());
        }
        if !self.graph.nodes.iter().any(Self::is_direct_self_call) {
            return Err("no direct self-call".to_string());
        }
        if schedule_block_cfg_has_cycle(self.schedule) {
            return Err("the body has a loop".to_string());
        }
        // The arguments the fast return does NOT take, from the first one up:
        // `p <= imm` returns below `imm + 1`, `p < imm` below `imm`. Any other
        // condition leaves no contiguous range starting right past it.
        let lo = match fast.ret_cc {
            CmpOp::Le => fast.imm.checked_add(1),
            CmpOp::Lt => Some(fast.imm),
            _ => None,
        }
        .ok_or_else(|| format!("the fast return is taken on {:?}", fast.ret_cc))?;
        let param_idx = match self.graph.nodes.get(fast.param as usize).map(|n| &n.op) {
            Some(Op::Param(idx)) => *idx,
            _ => return Err("the compared value is not a parameter".to_string()),
        };
        let mut values: Vec<i32> = Vec::new();
        let mut stop = format!("the cap of {ENTRY_FOLD_MAX_VALUES} values");
        let mut calls = EntryFoldCalls {
            enabled: ir_entry_fold_self_calls_enabled(),
            memo: HashMap::new(),
            active: Vec::new(),
            activations: 0,
        };
        for i in 0..ENTRY_FOLD_MAX_VALUES {
            let Some(arg) = i32::try_from(i).ok().and_then(|i| lo.checked_add(i)) else {
                stop = "the int range".to_string();
                break;
            };
            // The folded argument itself is "in progress": a body that calls
            // itself with its own argument recurses forever and folds nothing.
            calls.active.clear();
            calls.active.push(arg);
            match self.entry_fold_eval(param_idx, arg, &mut calls) {
                Ok(r) => {
                    calls.memo.insert(arg, r);
                    values.push(r);
                }
                Err(why) => {
                    stop = format!("n={arg}: {why}");
                    break;
                }
            }
        }
        if values.is_empty() {
            return Err(stop);
        }
        let self_calls = calls.activations;
        Ok(EntryFold {
            cmp_reg: fast.cmp_reg,
            lo,
            values,
            stop,
            self_calls,
        })
    }

    /// The body's `int` result for argument `arg` of parameter `param_idx`,
    /// by walking the blocks it would run: block 0 first, each block's data
    /// nodes in schedule order, an `If` on its condition's value
    /// (`successors[0]` is the true edge), a phi edge as the parallel
    /// assignment [`Self::gather_phi_copies`] describes, and an `Op::Return`
    /// of a known `int` as the answer. `Err` names the first thing that is
    /// not a pure, evaluable step. Pure: reads the graph and the schedule.
    ///
    /// Round 14 wave 7 (lane callcost3): a direct self-call on the path is a
    /// step too, when its argument is known -- its value is this same
    /// evaluation for that argument ([`Self::entry_fold_self_call`]).
    pub(in crate::ir_lower) fn entry_fold_eval(
        &self,
        param_idx: u16,
        arg: i32,
        calls: &mut EntryFoldCalls,
    ) -> Result<i32, String> {
        let mut env: HashMap<NodeId, i32> = HashMap::new();
        let mut pred: Option<usize> = None;
        let mut cur = 0usize;
        for _ in 0..ENTRY_FOLD_MAX_STEPS {
            let block = self
                .schedule
                .blocks
                .get(cur)
                .ok_or_else(|| format!("block {cur} does not exist"))?;
            if let Some(p) = pred {
                self.entry_fold_phi_edge(p, cur, param_idx, arg, &mut env)?;
            }
            for &n in &block.nodes {
                let node = self
                    .graph
                    .nodes
                    .get(n as usize)
                    .ok_or_else(|| format!("n{n} does not exist"))?;
                if Self::is_direct_self_call(node) {
                    let v = self.entry_fold_self_call(node, param_idx, arg, &env, calls)?;
                    env.insert(n, v);
                    continue;
                }
                if let Some(v) = self.entry_fold_node(node, param_idx, arg, &env)? {
                    env.insert(n, v);
                }
            }
            let Some(term_id) = block.terminator else {
                match block.successors.as_slice() {
                    [next] => {
                        pred = Some(cur);
                        cur = *next;
                        continue;
                    }
                    _ => {
                        return Err(format!(
                            "block {cur} has no terminator and no single successor"
                        ))
                    }
                }
            };
            let term = self
                .graph
                .nodes
                .get(term_id as usize)
                .ok_or_else(|| format!("n{term_id} does not exist"))?;
            match term.op {
                Op::If => {
                    let cond = *term.inputs.get(1).ok_or("an If without a condition")?;
                    let taken = self
                        .entry_fold_condition(cond, param_idx, arg, &env)
                        .ok_or_else(|| format!("block {cur}'s condition n{cond} is not known"))?;
                    let next = match (block.successors.as_slice(), taken) {
                        ([t, _], true) => *t,
                        ([_, f], false) => *f,
                        _ => return Err(format!("block {cur}'s If has no two successors")),
                    };
                    pred = Some(cur);
                    cur = next;
                }
                Op::Return => {
                    if term.inputs.len() != 2 {
                        return Err("a return without exactly one value".to_string());
                    }
                    let val = *term.inputs.get(1).ok_or("a return without a value")?;
                    return self
                        .entry_fold_operand(val, param_idx, arg, &env)
                        .ok_or_else(|| format!("the returned n{val} is not a known int"));
                }
                ref other => return Err(format!("block {cur} ends in {other:?}")),
            }
        }
        Err(format!("more than {ENTRY_FOLD_MAX_STEPS} blocks"))
    }

    /// Round 14 wave 7 (lane callcost3): the value of the direct self-call
    /// `node` on the evaluated path, by evaluating this body for its argument
    /// (memoized in `calls`), or why it is not known.
    ///
    /// Why that is the call's result: a direct self-call enters this same
    /// body at offset 0 with the call's arguments, and the evaluation walks
    /// exactly the path the callee would run for them, under the same purity
    /// rule. So a folded activation whose path makes such calls is still a
    /// pure function of its argument: the frames it no longer builds are
    /// frameless in effect already (every node on every callee path is pure),
    /// and all it drops besides is what the entry fold's own argument drops
    /// (the entry poll of a loop-free body, the sampled stack check). The
    /// admission keeps the callee's inputs exactly known: the compared
    /// argument is a known `int`, and every other argument is the caller's
    /// own parameter in the same position, so the callee's unknowns are the
    /// caller's (and a path that reads one gives up, as it does here). An
    /// argument already being evaluated is a recursion that never returns at
    /// run time and gives up; so do a depth past [`ENTRY_FOLD_MAX_DEPTH`] and
    /// a compile past [`ENTRY_FOLD_MAX_ACTIVATIONS`] distinct arguments.
    ///
    /// Kill switch: `CRATONVM_JIT_IR_ENTRY_FOLD_SELF_CALLS=0`, read per
    /// compile (`plan_entry_fold`).
    pub(in crate::ir_lower) fn entry_fold_self_call(
        &self,
        node: &Node,
        param_idx: u16,
        arg: i32,
        env: &HashMap<NodeId, i32>,
        calls: &mut EntryFoldCalls,
    ) -> Result<i32, String> {
        if !calls.enabled {
            return Err("a direct self-call (CRATONVM_JIT_IR_ENTRY_FOLD_SELF_CALLS=0)".to_string());
        }
        if Self::direct_self_call_receiver(node).is_some() {
            return Err("a receiver-carrying direct self-call".to_string());
        }
        if node.ty != IrType::Int {
            return Err("a direct self-call without an int result".to_string());
        }
        let args = node.inputs.get(2..).unwrap_or(&[]);
        if args.len() != self.num_params {
            return Err(format!(
                "a self-call with {} arguments for {} parameters",
                args.len(),
                self.num_params
            ));
        }
        let mut next: Option<i32> = None;
        for (j, &a) in args.iter().enumerate() {
            if j == usize::from(param_idx) {
                next = self.entry_fold_operand(a, param_idx, arg, env);
                continue;
            }
            let same_param = matches!(
                self.graph.nodes.get(a as usize).map(|x| &x.op),
                Some(Op::Param(pj)) if usize::from(*pj) == j
            );
            if !same_param {
                return Err(format!(
                    "self-call argument {j} is not the caller's own parameter {j}"
                ));
            }
        }
        let next = next.ok_or("the self-call's compared argument is not a known int")?;
        if let Some(&v) = calls.memo.get(&next) {
            return Ok(v);
        }
        if calls.active.contains(&next) {
            return Err(format!(
                "f({next}) calls itself with an argument in progress"
            ));
        }
        if calls.active.len() >= ENTRY_FOLD_MAX_DEPTH {
            return Err(format!("self-calls nested past {ENTRY_FOLD_MAX_DEPTH}"));
        }
        if calls.activations >= ENTRY_FOLD_MAX_ACTIVATIONS {
            return Err(format!(
                "more than {ENTRY_FOLD_MAX_ACTIVATIONS} self-call arguments"
            ));
        }
        calls.activations += 1;
        calls.active.push(next);
        let result = self.entry_fold_eval(param_idx, next, calls);
        calls.active.pop();
        let v = result.map_err(|why| format!("self-call f({next}): {why}"))?;
        calls.memo.insert(next, v);
        Ok(v)
    }

    /// `id`'s value on the evaluated path, when it is known: an evaluated
    /// node, or an `int` constant that fits 32 bits, or the folded parameter.
    pub(in crate::ir_lower) fn entry_fold_operand(
        &self,
        id: NodeId,
        param_idx: u16,
        arg: i32,
        env: &HashMap<NodeId, i32>,
    ) -> Option<i32> {
        if let Some(&v) = env.get(&id) {
            return Some(v);
        }
        let node = self.graph.nodes.get(id as usize)?;
        if node.ty != IrType::Int {
            return None;
        }
        match node.op {
            Op::Const(k) => i32::try_from(k).ok(),
            Op::Param(idx) if idx == param_idx => Some(arg),
            _ => None,
        }
    }

    /// An `If` condition's truth: an evaluated value (the `TEST EAX, EAX`
    /// reading, non-zero), or an `Op::Cmp` of two known `int`s.
    pub(in crate::ir_lower) fn entry_fold_condition(
        &self,
        cond: NodeId,
        param_idx: u16,
        arg: i32,
        env: &HashMap<NodeId, i32>,
    ) -> Option<bool> {
        if let Some(v) = self.entry_fold_operand(cond, param_idx, arg, env) {
            return Some(v != 0);
        }
        let node = self.graph.nodes.get(cond as usize)?;
        self.entry_fold_node(node, param_idx, arg, env)
            .ok()
            .flatten()
            .map(|v| v != 0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ir_lower) struct EntryClassInitGuard {
    pub(in crate::ir_lower) state_addr: usize,
    pub(in crate::ir_lower) initialized: u8,
}

#[derive(Clone, Debug)]
pub(in crate::ir_lower) struct EntryGuardedLeafPlan {
    pub(in crate::ir_lower) guards: Vec<EntryClassInitGuard>,
    pub(in crate::ir_lower) reg_of: Vec<Option<u8>>,
    pub(in crate::ir_lower) fused_cmp: Vec<bool>,
    pub(in crate::ir_lower) param_nodes: Vec<(NodeId, u16)>,
    pub(in crate::ir_lower) block_phis: Vec<Vec<(usize, Vec<(NodeId, NodeId)>)>>,
}

impl<'a> Lowerer<'a> {
    /// Plan an entry-guarded frameless leaf fast path for loop-free, zero-call,
    /// non-self-locking methods (`!poison_int_high_on && mir_mode == Off`)
    /// whose only non-`node_is_leaf_frame_pure` nodes are entry-block
    /// `Op::ClassInitTest { state_addr, initialized }` (`state_addr != 0`)
    /// paired with `Op::Guard { bci: 0 }`, and whose live values all fit in the
    /// platform caller-saved GP register pool without spilling.
    pub(in crate::ir_lower) fn plan_entry_guarded_leaf(&self) -> Option<EntryGuardedLeafPlan> {
        if self.poison_int_high_on
            || self.mir_mode != MirMode::Off
            || self.self_lock.is_some()
            || self.entry_fast_return.is_some()
            || !self.osr_entries.is_empty()
            || self.schedule.blocks.is_empty()
        {
            return None;
        }
        let successors: Vec<Vec<usize>> = self
            .schedule
            .blocks
            .iter()
            .map(|b| b.successors.clone())
            .collect();
        if block_cfg_has_cycle(&successors) {
            return None;
        }
        for (b, blk) in self.schedule.blocks.iter().enumerate() {
            if blk.successors.iter().any(|&s| s <= b || s >= self.schedule.blocks.len()) {
                return None;
            }
        }
        if self.graph.nodes.iter().any(|n| op_dispatches_java(&n.op)) {
            return None;
        }
        let n_nodes = self.graph.nodes.len();
        for (id, n) in self.graph.nodes.iter().enumerate() {
            if node_is_leaf_frame_pure(self.graph, n) {
                continue;
            }
            match n.op {
                Op::ClassInitTest { state_addr, .. } if state_addr != 0 => {
                    if self.schedule.node_to_block.get(id).copied() != Some(0) {
                        return None;
                    }
                }
                Op::Guard { bci: 0 } => {
                    if self.schedule.node_to_block.get(id).copied() != Some(0) {
                        return None;
                    }
                    let cid = *n.inputs.get(1)?;
                    if self.schedule.node_to_block.get(cid as usize).copied() != Some(0) {
                        return None;
                    }
                    let cnode = self.graph.nodes.get(cid as usize)?;
                    if !matches!(cnode.op, Op::ClassInitTest { state_addr, .. } if state_addr != 0)
                    {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        for (uid, un) in self.graph.nodes.iter().enumerate() {
            for (k, &inp) in un.inputs.iter().enumerate() {
                if let Some(in_node) = self.graph.nodes.get(inp as usize) {
                    if matches!(in_node.op, Op::ClassInitTest { .. })
                        && (!matches!(un.op, Op::Guard { bci: 0 })
                            || k != 1
                            || self.schedule.node_to_block.get(uid).copied() != Some(0))
                    {
                        return None;
                    }
                }
            }
        }

        let mut guards: Vec<EntryClassInitGuard> = Vec::new();
        for &nid in &self.schedule.blocks[0].nodes {
            let n = self.graph.nodes.get(nid as usize)?;
            if matches!(n.op, Op::Guard { bci: 0 }) {
                let cid = *n.inputs.get(1)?;
                if let Op::ClassInitTest {
                    state_addr,
                    initialized,
                } = self.graph.nodes.get(cid as usize)?.op
                {
                    let g = EntryClassInitGuard {
                        state_addr,
                        initialized,
                    };
                    if !guards.contains(&g) {
                        guards.push(g);
                    }
                }
            }
        }
        if guards.is_empty() {
            return None;
        }

        let mut needs_rcx_rdx = false;
        let mut param_nodes: Vec<(NodeId, u16)> = Vec::new();
        let mut block_phis: Vec<Vec<(usize, Vec<(NodeId, NodeId)>)>> =
            vec![Vec::new(); self.schedule.blocks.len()];
        let mut user_counts = vec![0usize; n_nodes];
        for (b, blk) in self.schedule.blocks.iter().enumerate() {
            for &nid in &blk.nodes {
                let node = self.graph.nodes.get(nid as usize)?;
                if matches!(node.op, Op::ConstF(_) | Op::FCmp { .. }) {
                    return None;
                }
                if matches!(node.ty, IrType::Float | IrType::Double) {
                    return None;
                }
                match node.op {
                    Op::Div | Op::Rem => {
                        if node.inputs.len() < 2 {
                            return None;
                        }
                        needs_rcx_rdx = true;
                    }
                    Op::Shl | Op::Shr | Op::UShr => {
                        if node.inputs.len() < 2 {
                            return None;
                        }
                        let is_const = node
                            .inputs
                            .get(1)
                            .and_then(|&id| self.graph.nodes.get(id as usize))
                            .is_some_and(|c| matches!(c.op, Op::Const(_)));
                        if !is_const {
                            needs_rcx_rdx = true;
                        }
                    }
                    Op::Add
                    | Op::Sub
                    | Op::Mul
                    | Op::And
                    | Op::Or
                    | Op::Xor
                    | Op::Cmp(_)
                    | Op::LCmp => {
                        if node.inputs.len() < 2 {
                            return None;
                        }
                    }
                    Op::Neg | Op::I2L | Op::L2I | Op::I2B | Op::I2C | Op::I2S => {
                        if node.inputs.is_empty() {
                            return None;
                        }
                    }
                    Op::ScalarIntrinsic(
                        crate::ir::ScalarOp::MinI
                        | crate::ir::ScalarOp::MaxI
                        | crate::ir::ScalarOp::MinL
                        | crate::ir::ScalarOp::MaxL,
                    ) => {
                        if node.inputs.len() < 2 {
                            return None;
                        }
                        needs_rcx_rdx = true;
                    }
                    Op::ScalarIntrinsic(crate::ir::ScalarOp::AbsI | crate::ir::ScalarOp::AbsL) => {
                        if node.inputs.is_empty() {
                            return None;
                        }
                        needs_rcx_rdx = true;
                    }
                    Op::ScalarIntrinsic(_) => return None,
                    Op::Param(idx) => {
                        if usize::from(idx) >= self.num_params {
                            return None;
                        }
                        if !param_nodes.iter().any(|&(p, _)| p == nid) {
                            param_nodes.push((nid, idx));
                        }
                    }
                    _ => {}
                }
                if !matches!(
                    node.op,
                    Op::Start
                        | Op::Merge
                        | Op::Region
                        | Op::Proj(_)
                        | Op::Dead
                        | Op::Const(_)
                        | Op::ClassInitTest { .. }
                        | Op::Guard { .. }
                        | Op::Phi
                ) {
                    for &inp in &node.inputs {
                        if inp == NO_NODE {
                            continue;
                        }
                        let in_node = self.graph.nodes.get(inp as usize)?;
                        if matches!(in_node.op, Op::ConstF(_) | Op::FCmp { .. })
                            || matches!(in_node.ty, IrType::Float | IrType::Double)
                        {
                            return None;
                        }
                        if let Op::Param(idx) = in_node.op {
                            if usize::from(idx) >= self.num_params {
                                return None;
                            }
                            if !param_nodes.iter().any(|&(p, _)| p == inp) {
                                param_nodes.push((inp, idx));
                            }
                        }
                        if let Some(c) = user_counts.get_mut(inp as usize) {
                            *c += 1;
                        }
                    }
                }
            }
            let mut note_edge_input = |inp: NodeId| -> Option<()> {
                if inp == NO_NODE {
                    return Some(());
                }
                let in_node = self.graph.nodes.get(inp as usize)?;
                if matches!(in_node.op, Op::ConstF(_) | Op::FCmp { .. })
                    || matches!(in_node.ty, IrType::Float | IrType::Double)
                {
                    return None;
                }
                if let Op::Param(idx) = in_node.op {
                    if usize::from(idx) >= self.num_params {
                        return None;
                    }
                    if !param_nodes.iter().any(|&(p, _)| p == inp) {
                        param_nodes.push((inp, idx));
                    }
                }
                if let Some(c) = user_counts.get_mut(inp as usize) {
                    *c += 1;
                }
                Some(())
            };
            if let Some(tid) = blk.terminator {
                let term = self.graph.nodes.get(tid as usize)?;
                match term.op {
                    Op::If => {
                        if blk.successors.len() != 2 || term.inputs.len() < 2 {
                            return None;
                        }
                        note_edge_input(term.inputs[1])?;
                    }
                    Op::Return => {
                        if !blk.successors.is_empty() || term.inputs.len() > 2 {
                            return None;
                        }
                        if let Some(&v) = term.inputs.get(1) {
                            note_edge_input(v)?;
                        }
                    }
                    _ => return None,
                }
            } else if blk.successors.len() != 1 {
                return None;
            }

            let mut edge_list = Vec::with_capacity(blk.successors.len());
            for &succ in &blk.successors {
                let merge_ctrl = self.schedule.blocks[succ].ctrl;
                let merge = self.graph.nodes.get(merge_ctrl as usize)?;
                let mut pairs = Vec::new();
                if matches!(merge.op, Op::Merge | Op::Region) {
                    if let Some(phis) = self.phis_by_merge.get(&merge_ctrl) {
                        if !phis.is_empty() {
                            let mut from_pred = merge
                                .inputs
                                .iter()
                                .enumerate()
                                .filter(|&(_, &ctrl_in)| self.block_of_ctrl(ctrl_in) == Some(b))
                                .map(|(k, _)| k);
                            let k = from_pred.next()?;
                            if from_pred.next().is_some() {
                                return None;
                            }
                            for &phi in phis {
                                let pn = self.graph.nodes.get(phi as usize)?;
                                if matches!(pn.ty, IrType::Float | IrType::Double) {
                                    return None;
                                }
                                let src = *pn.inputs.get(k + 1)?;
                                if src == NO_NODE {
                                    return None;
                                }
                                note_edge_input(src)?;
                                pairs.push((phi, src));
                            }
                        }
                    }
                }
                edge_list.push((succ, pairs));
            }
            block_phis[b] = edge_list;
        }

        let mut fused_cmp = vec![false; n_nodes];
        for blk in &self.schedule.blocks {
            if let Some(tid) = blk.terminator {
                let term = &self.graph.nodes[tid as usize];
                if term.op == Op::If {
                    let cond = term.inputs[1];
                    if user_counts.get(cond as usize).copied() == Some(1) {
                        let cn = self.graph.nodes.get(cond as usize)?;
                        if matches!(cn.op, Op::Cmp(_))
                            && self.schedule.node_to_block.get(cond as usize).copied()
                                == self.schedule.node_to_block.get(tid as usize).copied()
                        {
                            fused_cmp[cond as usize] = true;
                        }
                    }
                }
            }
        }

        let mut def_pos: Vec<Option<usize>> = vec![None; n_nodes];
        let mut last_use: Vec<usize> = vec![0; n_nodes];
        let mut pos = 0usize;
        for &(pid, _) in &param_nodes {
            def_pos[pid as usize] = Some(0);
        }
        for (b, blk) in self.schedule.blocks.iter().enumerate() {
            pos += 1;
            let start_pos = pos;
            let merge_ctrl = blk.ctrl;
            if let Some(phis) = self.phis_by_merge.get(&merge_ctrl) {
                for &phi in phis {
                    def_pos[phi as usize] = Some(start_pos);
                }
            }
            for &nid in &blk.nodes {
                let node = &self.graph.nodes[nid as usize];
                if matches!(
                    node.op,
                    Op::Start
                        | Op::Merge
                        | Op::Region
                        | Op::Proj(_)
                        | Op::Dead
                        | Op::Const(_)
                        | Op::ClassInitTest { .. }
                        | Op::Guard { .. }
                        | Op::Param(_)
                        | Op::Phi
                ) || fused_cmp[nid as usize]
                {
                    continue;
                }
                pos += 1;
                def_pos[nid as usize] = Some(pos);
                for &inp in &node.inputs {
                    if inp != NO_NODE && !matches!(self.graph.nodes[inp as usize].op, Op::Const(_))
                    {
                        let d = def_pos.get(inp as usize).copied().flatten()?;
                        if d >= pos {
                            return None;
                        }
                        if let Some(lu) = last_use.get_mut(inp as usize) {
                            *lu = (*lu).max(pos);
                        }
                    }
                }
            }
            if let Some(tid) = blk.terminator {
                pos += 1;
                let term = &self.graph.nodes[tid as usize];
                match term.op {
                    Op::If => {
                        let cond = term.inputs[1];
                        if fused_cmp[cond as usize] {
                            let cn = &self.graph.nodes[cond as usize];
                            for &inp in &cn.inputs[..2] {
                                if !matches!(self.graph.nodes[inp as usize].op, Op::Const(_)) {
                                    let d = def_pos.get(inp as usize).copied().flatten()?;
                                    if d >= pos {
                                        return None;
                                    }
                                    if let Some(lu) = last_use.get_mut(inp as usize) {
                                        *lu = (*lu).max(pos);
                                    }
                                }
                            }
                        } else if !matches!(self.graph.nodes[cond as usize].op, Op::Const(_)) {
                            let d = def_pos.get(cond as usize).copied().flatten()?;
                            if d >= pos {
                                return None;
                            }
                            if let Some(lu) = last_use.get_mut(cond as usize) {
                                *lu = (*lu).max(pos);
                            }
                        }
                    }
                    Op::Return => {
                        if let Some(&v) = term.inputs.get(1) {
                            if v != NO_NODE
                                && !matches!(self.graph.nodes[v as usize].op, Op::Const(_))
                            {
                                let d = def_pos.get(v as usize).copied().flatten()?;
                                if d >= pos {
                                    return None;
                                }
                                if let Some(lu) = last_use.get_mut(v as usize) {
                                    *lu = (*lu).max(pos);
                                }
                            }
                        }
                    }
                    _ => return None,
                }
            }
            pos += 1;
            let edge_pos = pos;
            for (_, pairs) in &block_phis[b] {
                for &(_, src) in pairs {
                    if !matches!(self.graph.nodes[src as usize].op, Op::Const(_)) {
                        let d = def_pos.get(src as usize).copied().flatten()?;
                        if d >= edge_pos {
                            return None;
                        }
                        if let Some(lu) = last_use.get_mut(src as usize) {
                            *lu = (*lu).max(edge_pos);
                        }
                    }
                }
            }
        }

        #[cfg(target_os = "windows")]
        let pool: &[u8] = if needs_rcx_rdx {
            &[10, 8, 9]
        } else {
            &[10, 8, 9, 2, 1]
        };
        #[cfg(not(target_os = "windows"))]
        let pool: &[u8] = if needs_rcx_rdx {
            &[10, 8, 9, 7, 6]
        } else {
            &[10, 8, 9, 7, 6, 2, 1]
        };

        let mut intervals: Vec<(usize, usize, NodeId, Option<u8>)> = Vec::new();
        let base = usize::from(self.needs_context);
        let reg_count = self.num_params.min(ENTRY_ABI_REGS.len().saturating_sub(base));
        for id in 0..n_nodes {
            let Some(dp) = def_pos[id] else {
                continue;
            };
            let lu = last_use[id];
            if lu <= dp {
                continue;
            }
            let pref = match self.graph.nodes[id].op {
                Op::Param(idx) if usize::from(idx) < reg_count => {
                    ENTRY_ABI_REGS.get(base + usize::from(idx)).copied()
                }
                _ => None,
            };
            intervals.push((dp, lu, id as NodeId, pref));
        }
        intervals.sort_by_key(|&(dp, lu, id, _)| (dp, lu, id));

        let mut reg_of: Vec<Option<u8>> = vec![None; n_nodes];
        let mut active: Vec<(usize, u8)> = Vec::new();
        for (dp, lu, id, pref) in intervals {
            active.retain(|&(end, _)| end > dp);
            let is_free = |r: u8| !active.iter().any(|&(_, ar)| ar == r);
            let chosen = pref
                .filter(|&r| pool.contains(&r) && is_free(r))
                .or_else(|| pool.iter().copied().find(|&r| is_free(r)))?;
            reg_of[id as usize] = Some(chosen);
            active.push((lu, chosen));
        }

        Some(EntryGuardedLeafPlan {
            guards,
            reg_of,
            fused_cmp,
            param_nodes,
            block_phis,
        })
    }

    pub(in crate::ir_lower) fn emit_leaf_parallel_reg_moves(&mut self, mut moves: Vec<(u8, u8)>) {
        moves.retain(|&(d, s)| d != s);
        while !moves.is_empty() {
            if let Some(idx) = moves
                .iter()
                .position(|&(d, _)| !moves.iter().any(|&(_, s)| s == d))
            {
                let (d, s) = moves.swap_remove(idx);
                self.emit_mov_reg_reg64_raw(d, s);
                continue;
            }
            // Cycle: break using R11 scratch.
            let (d0, s0) = moves[0];
            self.emit_mov_reg_reg64_raw(R11, s0);
            let mut cur_dst = s0;
            loop {
                if let Some(pos) = moves.iter().position(|&(d, _)| d == cur_dst) {
                    let (d, s) = moves.swap_remove(pos);
                    if d == d0 && s == s0 {
                        self.emit_mov_reg_reg64_raw(d, R11);
                        break;
                    }
                    self.emit_mov_reg_reg64_raw(d, s);
                    cur_dst = s;
                } else {
                    self.emit_mov_reg_reg64_raw(d0, R11);
                    moves.swap_remove(0);
                    break;
                }
            }
        }
    }

    pub(in crate::ir_lower) fn emit_leaf_load_val(&mut self, reg_of: &[Option<u8>], dst: u8, id: NodeId) {
        if let Op::Const(c) = self.graph.nodes[id as usize].op {
            self.emit_mov_reg_imm_smart(dst, c);
        } else if let Some(r) = reg_of[id as usize] {
            self.emit_mov_reg_reg64_raw(dst, r);
        }
    }

    pub(in crate::ir_lower) fn emit_leaf_alu_acc_reg(&mut self, reg: u8, acc: u8, wide: bool) {
        let mut rex = 0x40u8;
        if wide {
            rex |= 0x08;
        }
        if reg >= 8 {
            rex |= 0x04;
        }
        if rex != 0x40 {
            self.buf.emit_byte(rex);
        }
        self.buf.emit(&[acc - 4, 0xC0 | ((reg & 7) << 3)]);
    }

    pub(in crate::ir_lower) fn emit_leaf_alu_acc_const(&mut self, acc: u8, c: i64, wide: bool) {
        let imm32 = if !wide {
            Some(c as i32)
        } else {
            i32::try_from(c).ok()
        };
        if let Some(imm) = imm32 {
            if wide {
                self.buf.emit_byte(0x48);
            }
            if let Ok(imm8) = i8::try_from(imm) {
                self.buf.emit(&[0x83, 0xC0 | (acc & 0x38), imm8 as u8]);
            } else {
                self.buf.emit_byte(acc);
                self.buf.emit(&imm.to_le_bytes());
            }
        } else {
            self.emit_mov_reg_imm64(R11, c as u64);
            self.emit_leaf_alu_acc_reg(R11, acc, true);
        }
    }

    pub(in crate::ir_lower) fn emit_leaf_cmp_operands(&mut self, reg_of: &[Option<u8>], a: NodeId, b: NodeId) {
        let wide = matches!(self.graph.nodes[a as usize].ty, IrType::Long | IrType::Ref)
            || matches!(self.graph.nodes[b as usize].ty, IrType::Long | IrType::Ref);
        self.emit_leaf_load_val(reg_of, RAX, a);
        match self.graph.nodes[b as usize].op {
            Op::Const(c) => {
                let imm32 = if !wide {
                    Some(c as i32)
                } else {
                    i32::try_from(c).ok()
                };
                if let Some(imm) = imm32 {
                    self.emit_cmp_reg_imm(RAX, imm, wide);
                } else {
                    self.emit_mov_reg_imm64(R11, c as u64);
                    self.emit_cmp_reg_reg(RAX, R11, true);
                }
            }
            _ => {
                if let Some(rb) = reg_of[b as usize] {
                    self.emit_cmp_reg_reg(RAX, rb, wide);
                }
            }
        }
    }

    pub(in crate::ir_lower) fn emit_leaf_phi_edge(
        &mut self,
        reg_of: &[Option<u8>],
        pairs: &[(NodeId, NodeId)],
    ) {
        let mut reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut const_moves: Vec<(u8, i64)> = Vec::new();
        for &(phi, src) in pairs {
            let Some(dst_reg) = reg_of[phi as usize] else {
                continue;
            };
            if let Op::Const(c) = self.graph.nodes[src as usize].op {
                const_moves.push((dst_reg, c));
            } else if let Some(src_reg) = reg_of[src as usize] {
                reg_moves.push((dst_reg, src_reg));
            }
        }
        self.emit_leaf_parallel_reg_moves(reg_moves);
        for (dst_reg, c) in const_moves {
            self.emit_mov_reg_imm_smart(dst_reg, c);
        }
    }

    /// Emit the entry-guarded frameless leaf fast path after `ENTRY_PATCH_PAD`
    /// (+ sweep counter) and BEFORE `emit_prologue` (`push rbp`). When the
    /// guard(s) match `[R11] == initialized`, falls straight into
    /// `.fast_leaf_body` (zero frame, zero `vmovdqu` clear, zero `fs:` stores);
    /// otherwise `JNE .framed_entry` branches to `emit_prologue` + full body.
    pub(in crate::ir_lower) fn emit_entry_guarded_leaf(&mut self) {
        let Some(plan) = self.plan_entry_guarded_leaf() else {
            return;
        };

        // 1. Entry ClassInitTest guard(s), keeping all ABI arg registers intact.
        let mut framed_patches: Vec<usize> = Vec::with_capacity(plan.guards.len());
        for guard in &plan.guards {
            self.buf.emit(&[0x49, 0xBB]); // MOVABS R11, state_addr
            self.buf.emit(&(guard.state_addr as u64).to_le_bytes());
            self.buf.emit(&[0x41, 0x80, 0x3B, guard.initialized]); // CMP BYTE PTR [R11], imm8
            self.buf.emit(&[0x0F, 0x85]); // JNE rel32 .framed_entry
            let patch = self.buf.pos();
            self.buf.emit(&[0; 4]);
            framed_patches.push(patch);
        }

        // 2. `.fast_leaf_body`: place register-passed parameters into assigned regs,
        // then load any stack-passed parameters off entry `[RSP + disp]`.
        let base = usize::from(self.needs_context);
        let reg_count = self.num_params.min(ENTRY_ABI_REGS.len().saturating_sub(base));
        let mut entry_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut entry_stack_loads: Vec<(u8, i32)> = Vec::new();
        for &(pid, idx) in &plan.param_nodes {
            let Some(dst) = plan.reg_of[pid as usize] else {
                continue;
            };
            let uidx = usize::from(idx);
            if uidx < reg_count {
                entry_reg_moves.push((dst, ENTRY_ABI_REGS[base + uidx]));
            } else {
                let disp = (STACK_ARG_BASE - 8) + ((uidx - reg_count) as i32) * 8;
                entry_stack_loads.push((dst, disp));
            }
        }
        self.emit_leaf_parallel_reg_moves(entry_reg_moves);
        for (dst, disp) in entry_stack_loads {
            let rex = 0x48u8 | if dst >= 8 { 0x04 } else { 0 };
            if let Ok(d8) = i8::try_from(disp) {
                self.buf
                    .emit(&[rex, 0x8B, 0x44 | ((dst & 7) << 3), 0x24, d8 as u8]);
            } else {
                self.buf.emit(&[rex, 0x8B, 0x84 | ((dst & 7) << 3), 0x24]);
                self.buf.emit(&disp.to_le_bytes());
            }
        }

        // 3. Emit each block in topological order, resolving forward block jumps.
        let nb = self.schedule.blocks.len();
        let mut block_offs = vec![0usize; nb];
        let mut fwd_jumps: Vec<(usize, usize)> = Vec::new();

        for b in 0..nb {
            block_offs[b] = self.buf.pos();
            let n_blk_nodes = self.schedule.blocks[b].nodes.len();
            for ni in 0..n_blk_nodes {
                let nid = self.schedule.blocks[b].nodes[ni];
                let Some(dst) = plan.reg_of[nid as usize] else {
                    continue;
                };
                let (op, ty, in0, in1) = {
                    let node = &self.graph.nodes[nid as usize];
                    (
                        node.op.clone(),
                        node.ty,
                        node.inputs.first().copied().unwrap_or(NO_NODE),
                        node.inputs.get(1).copied().unwrap_or(NO_NODE),
                    )
                };
                let wide = ty == IrType::Long;
                match op {
                    Op::Param(_) | Op::Phi => continue,
                    Op::Add | Op::Sub | Op::And | Op::Or | Op::Xor => {
                        let acc = match op {
                            Op::Add => 0x05,
                            Op::Or => 0x0D,
                            Op::And => 0x25,
                            Op::Sub => 0x2D,
                            Op::Xor => 0x35,
                            _ => continue,
                        };
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        if let Op::Const(c) = self.graph.nodes[in1 as usize].op {
                            self.emit_leaf_alu_acc_const(acc, c, wide);
                        } else if let Some(rb) = plan.reg_of[in1 as usize] {
                            self.emit_leaf_alu_acc_reg(rb, acc, wide);
                        }
                    }
                    Op::Mul => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        let rhs_op = self.graph.nodes[in1 as usize].op.clone();
                        match rhs_op {
                            Op::Const(c) if !wide || i32::try_from(c).is_ok() => {
                                if wide {
                                    self.buf.emit_byte(0x48);
                                }
                                self.buf.emit(&[0x69, 0xC0]);
                                self.buf.emit(&(c as i32).to_le_bytes());
                            }
                            Op::Const(c) => {
                                self.emit_mov_reg_imm64(R11, c as u64);
                                self.buf.emit(&[0x49, 0x0F, 0xAF, 0xC3]); // IMUL RAX, R11
                            }
                            _ => {
                                if let Some(rb) = plan.reg_of[in1 as usize] {
                                    let rex = if wide { 0x48 } else { 0x40 }
                                        | if rb >= 8 { 0x01 } else { 0 };
                                    if rex != 0x40 {
                                        self.buf.emit_byte(rex);
                                    }
                                    self.buf.emit(&[0x0F, 0xAF, 0xC0 | (rb & 7)]);
                                }
                            }
                        }
                    }
                    Op::Neg => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        if wide {
                            self.buf.emit_byte(0x48);
                        }
                        self.buf.emit(&[0xF7, 0xD8]);
                    }
                    Op::Shl | Op::Shr | Op::UShr => {
                        let modrm = match op {
                            Op::Shl => 0xE0,
                            Op::Shr => 0xF8,
                            Op::UShr => 0xE8,
                            _ => continue,
                        };
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        if let Op::Const(c) = self.graph.nodes[in1 as usize].op {
                            let count = (c as u32) & if wide { 63 } else { 31 };
                            if wide {
                                self.buf.emit_byte(0x48);
                            }
                            self.buf.emit(&[0xC1, modrm, count as u8]);
                        } else {
                            self.emit_leaf_load_val(&plan.reg_of, RCX, in1);
                            if wide {
                                self.buf.emit_byte(0x48);
                            }
                            self.buf.emit(&[0xD3, modrm]);
                        }
                    }
                    Op::Div | Op::Rem => {
                        let is_rem = matches!(op, Op::Rem);
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        if let Some(d) = self.reducible_const_divisor(ty, in1) {
                            self.emit_div_by_const(wide, d, is_rem);
                        } else if let Some(d) = const_int_divisor(self.graph, ty, in1) {
                            self.emit_mov_reg_imm_smart(RCX, d);
                            if wide {
                                self.buf.emit(&[0x48, 0x99, 0x48, 0xF7, 0xF9]); // CQO; IDIV RCX
                            } else {
                                self.buf.emit(&[0x99, 0xF7, 0xF9]); // CDQ; IDIV ECX
                            }
                            if is_rem {
                                self.emit_mov_reg_reg64_raw(RAX, RDX);
                            }
                        }
                    }
                    Op::Cmp(cc) => {
                        self.emit_leaf_cmp_operands(&plan.reg_of, in0, in1);
                        self.buf.emit(&[0x0F, cc.x64_cc() + 0x10, 0xC0]); // SETcc AL
                        self.buf.emit(&[0x0F, 0xB6, 0xC0]); // MOVZX EAX, AL
                    }
                    Op::LCmp => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        let rhs_op = self.graph.nodes[in1 as usize].op.clone();
                        if let Op::Const(c) = rhs_op {
                            if let Ok(imm) = i32::try_from(c) {
                                self.emit_cmp_reg_imm(RAX, imm, true);
                            } else {
                                self.emit_mov_reg_imm64(R11, c as u64);
                                self.emit_cmp_reg_reg(RAX, R11, true);
                            }
                        } else if let Some(rb) = plan.reg_of[in1 as usize] {
                            self.emit_cmp_reg_reg(RAX, rb, true);
                        }
                        self.buf.emit(&[0x0F, 0x9F, 0xC0]); // SETG AL
                        self.buf.emit(&[0x41, 0x0F, 0x9C, 0xC3]); // SETL R11B
                        self.buf.emit(&[0x0F, 0xB6, 0xC0]); // MOVZX EAX, AL
                        self.buf.emit(&[0x45, 0x0F, 0xB6, 0xDB]); // MOVZX R11D, R11B
                        self.buf.emit(&[0x44, 0x29, 0xD8]); // SUB EAX, R11D
                        self.buf.emit(&[0x48, 0x63, 0xC0]); // MOVSXD RAX, EAX
                    }
                    Op::I2L => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        self.buf.emit(&[0x48, 0x63, 0xC0]); // MOVSXD RAX, EAX
                    }
                    Op::L2I => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        self.buf.emit(&[0x89, 0xC0]); // MOV EAX, EAX
                    }
                    Op::I2B => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        self.buf.emit(&[0x0F, 0xBE, 0xC0]); // MOVSX EAX, AL
                    }
                    Op::I2C => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        self.buf.emit(&[0x0F, 0xB7, 0xC0]); // MOVZX EAX, AX
                    }
                    Op::I2S => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        self.buf.emit(&[0x0F, 0xBF, 0xC0]); // MOVSX EAX, AX
                    }
                    Op::ScalarIntrinsic(sop) => {
                        self.emit_leaf_load_val(&plan.reg_of, RAX, in0);
                        let w = matches!(
                            sop,
                            crate::ir::ScalarOp::MinL
                                | crate::ir::ScalarOp::MaxL
                                | crate::ir::ScalarOp::AbsL
                        );
                        match sop {
                            crate::ir::ScalarOp::MinI
                            | crate::ir::ScalarOp::MaxI
                            | crate::ir::ScalarOp::MinL
                            | crate::ir::ScalarOp::MaxL => {
                                self.emit_leaf_load_val(&plan.reg_of, RCX, in1);
                                if w {
                                    self.buf.emit(&[0x48, 0x39, 0xC8]); // CMP RAX, RCX
                                } else {
                                    self.buf.emit(&[0x39, 0xC8]); // CMP EAX, ECX
                                }
                                let cc = if matches!(
                                    sop,
                                    crate::ir::ScalarOp::MinI | crate::ir::ScalarOp::MinL
                                ) {
                                    0x4F // CMOVG
                                } else {
                                    0x4C // CMOVL
                                };
                                if w {
                                    self.buf.emit(&[0x48, 0x0F, cc, 0xC1]);
                                } else {
                                    self.buf.emit(&[0x0F, cc, 0xC1]);
                                }
                            }
                            crate::ir::ScalarOp::AbsI => {
                                self.buf.emit(&[0x89, 0xC2]); // MOV EDX, EAX
                                self.buf.emit(&[0xC1, 0xFA, 0x1F]); // SAR EDX, 31
                                self.buf.emit(&[0x31, 0xD0]); // XOR EAX, EDX
                                self.buf.emit(&[0x29, 0xD0]); // SUB EAX, EDX
                            }
                            crate::ir::ScalarOp::AbsL => {
                                self.buf.emit(&[0x48, 0x89, 0xC2]); // MOV RDX, RAX
                                self.buf.emit(&[0x48, 0xC1, 0xFA, 0x3F]); // SAR RDX, 63
                                self.buf.emit(&[0x48, 0x31, 0xD0]); // XOR RAX, RDX
                                self.buf.emit(&[0x48, 0x29, 0xD0]); // SUB RAX, RDX
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
                if dst != RAX {
                    self.emit_mov_reg_reg64_raw(dst, RAX);
                }
            }

            let term_id = self.schedule.blocks[b].terminator;
            match term_id {
                Some(tid) => {
                    let (term_op, term_in1) = {
                        let term = &self.graph.nodes[tid as usize];
                        (
                            term.op.clone(),
                            term.inputs.get(1).copied().unwrap_or(NO_NODE),
                        )
                    };
                    match term_op {
                        Op::Return => {
                            if term_in1 != NO_NODE {
                                self.emit_leaf_load_val(&plan.reg_of, RAX, term_in1);
                                if self.graph.nodes[term_in1 as usize].ty == IrType::Int {
                                    self.buf.emit(&[0x48, 0x63, 0xC0]); // MOVSXD RAX, EAX
                                }
                            } else {
                                self.buf.emit(&[0x31, 0xC0]); // XOR EAX, EAX
                            }
                            self.buf.emit_byte(0xC3); // RET
                        }
                        Op::If => {
                            let cond = term_in1;
                            let jcc = if plan.fused_cmp[cond as usize] {
                                let cn = &self.graph.nodes[cond as usize];
                                if let Op::Cmp(cc) = cn.op {
                                    let (ca, cb) = (cn.inputs[0], cn.inputs[1]);
                                    self.emit_leaf_cmp_operands(&plan.reg_of, ca, cb);
                                    cc.x64_cc()
                                } else {
                                    self.emit_leaf_load_val(&plan.reg_of, RAX, cond);
                                    self.buf.emit(&[0x85, 0xC0]); // TEST EAX, EAX
                                    0x85 // JNE
                                }
                            } else {
                                self.emit_leaf_load_val(&plan.reg_of, RAX, cond);
                                self.buf.emit(&[0x85, 0xC0]); // TEST EAX, EAX
                                0x85 // JNE
                            };
                            let (true_blk, true_phis) = &plan.block_phis[b][0];
                            let (false_blk, false_phis) = &plan.block_phis[b][1];
                            let (true_blk, false_blk) = (*true_blk, *false_blk);
                            match (true_phis.is_empty(), false_phis.is_empty()) {
                                (true, true) => {
                                    if true_blk == b + 1 {
                                        let p = self.emit_jcc_rel32(jcc ^ 1);
                                        fwd_jumps.push((p, false_blk));
                                    } else {
                                        let p = self.emit_jcc_rel32(jcc);
                                        fwd_jumps.push((p, true_blk));
                                        if false_blk != b + 1 {
                                            let j = self.emit_jmp_rel32();
                                            fwd_jumps.push((j, false_blk));
                                        }
                                    }
                                }
                                (true, false) => {
                                    let p = self.emit_jcc_rel32(jcc);
                                    fwd_jumps.push((p, true_blk));
                                    self.emit_leaf_phi_edge(&plan.reg_of, false_phis);
                                    if false_blk != b + 1 {
                                        let j = self.emit_jmp_rel32();
                                        fwd_jumps.push((j, false_blk));
                                    }
                                }
                                (false, true) => {
                                    let p = self.emit_jcc_rel32(jcc ^ 1);
                                    fwd_jumps.push((p, false_blk));
                                    self.emit_leaf_phi_edge(&plan.reg_of, true_phis);
                                    if true_blk != b + 1 {
                                        let j = self.emit_jmp_rel32();
                                        fwd_jumps.push((j, true_blk));
                                    }
                                }
                                (false, false) => {
                                    let false_arm = self.emit_jcc_rel32(jcc ^ 1);
                                    self.emit_leaf_phi_edge(&plan.reg_of, true_phis);
                                    let j_t = self.emit_jmp_rel32();
                                    fwd_jumps.push((j_t, true_blk));
                                    self.patch_rel32_to_here(false_arm);
                                    self.emit_leaf_phi_edge(&plan.reg_of, false_phis);
                                    if false_blk != b + 1 {
                                        let j_f = self.emit_jmp_rel32();
                                        fwd_jumps.push((j_f, false_blk));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                None => {
                    let (succ, phis) = &plan.block_phis[b][0];
                    self.emit_leaf_phi_edge(&plan.reg_of, phis);
                    if *succ != b + 1 {
                        let j = self.emit_jmp_rel32();
                        fwd_jumps.push((j, *succ));
                    }
                }
            }
        }

        for (patch, target_blk) in fwd_jumps {
            let rel = block_offs[target_blk] as i32 - (patch as i32 + 4);
            Self::patch_or_bail(&mut self.buf, patch, rel);
        }

        // 4. `.framed_entry` begins here (`emit_prologue` + full body).
        let framed_entry = self.buf.pos();
        for patch in framed_patches {
            let rel = framed_entry as i32 - (patch as i32 + 4);
            Self::patch_or_bail(&mut self.buf, patch, rel);
        }
    }
}
