// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// [`estimate_max_stack`], with the stack effect of each RESOLVED invoke taken
/// from its call site: `invoke_effect(pc)` answers `Some((values_popped,
/// pushes_result))` for an `invoke{virtual,special,static,interface}` at `pc`
/// whose `JitInvokeInfo` is known, `None` otherwise (the bare `+1` stays).
///
/// Round 11 wave 2: without the pop, `aload_0; invokevirtual foo()V` repeated
/// 50 times estimated ~104 words against a verified `max_stack` of 1, and the
/// driver took the MAX of the two, so invoke-heavy straight-line methods
/// carried hundreds of bytes of spill region they never touched (page
/// `r11-x64gen-max-stack-estimate-inflates-frames`). The model is this tier's
/// one-entry-per-value stack, the same count `num_jit_args` is in, so the pop is
/// exact; everything else the estimator over-counts (dup2 as two entries, the
/// `+4` margin) is kept as slack.
pub(in super::super) fn estimate_max_stack_with_invokes(
    code: &[u8],
    code_len: usize,
    invoke_effect: impl Fn(usize) -> Option<(usize, bool)>,
) -> usize {
    let code_len = code_len.min(code.len());
    let mut max_depth = 0usize;
    let mut depth = 0usize;
    let mut pc = 0;
    while pc < code_len {
        let op = code[pc];
        match op {
            // Push operations (aconst_null, load const/local/ref, bipush, sipush → +1)
            0x01..=0x14 | 0x15..=0x19 | 0x1a..=0x2d => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // Pop operations (binary ops pop 2, push 1 → net -1)
            0x60..=0x71 | 0x78..=0x83 | 0x94..=0x98 => {
                depth = depth.saturating_sub(1);
            }
            // Store ops pop 1 (i/l/f/d/astore, i/l/f/d/astore_N)
            0x36..=0x4e => {
                depth = depth.saturating_sub(1);
            }
            // Array load: pop 2 (array, index), push 1 → net -1
            0x2e..=0x35 => {
                depth = depth.saturating_sub(1);
            }
            // Array store: pop 3 (array, index, value) → net -3
            0x4f..=0x56 => {
                depth = depth.saturating_sub(3);
            }
            // getstatic: push 1 (value) → net +1
            0xb2 => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // putstatic: pop 1 (value) → net -1
            0xb3 => {
                depth = depth.saturating_sub(1);
            }
            // getfield: pop 1 (objectref), push 1 (value) → net 0
            0xb4 => {}
            // putfield: pop 2 (objectref, value) → net -2
            0xb5 => {
                depth = depth.saturating_sub(2);
            }
            // newarray: pop 1 (count), push 1 (ref) → net 0
            0xbc => {}
            // new: push 1 object ref (no pop) → +1
            0xbb => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // anewarray: pop 1 (count), push 1 (ref) → net 0
            0xbd => {}
            // arraylength: pop 1 (ref), push 1 (int) → net 0
            0xbe => {}
            // Return pops 1 (ireturn, lreturn, freturn, dreturn, areturn)
            0xac..=0xb0 => {
                depth = 0;
            }
            // void return
            0xb1 => {
                depth = 0;
            }
            // Unary ops (neg, conversions): pop 1, push 1 → net 0
            0x74..=0x77 | 0x85..=0x93 => {}
            // Branch pops (ifXX pop 1, if_icmpXX pop 2, if_acmpXX pop 2)
            0x99..=0x9e => {
                depth = depth.saturating_sub(1);
            }
            0x9f..=0xa6 => {
                depth = depth.saturating_sub(2);
            }
            // ifnull/ifnonnull pop 1
            0xc6 | 0xc7 => {
                depth = depth.saturating_sub(1);
            }
            // checkcast: pop 1, push 1 → net 0
            0xc0 => {}
            // instanceof: pop 1, push 1 → net 0
            0xc1 => {}
            // Pop
            0x57 => {
                depth = depth.saturating_sub(1);
            }
            // Pop2
            0x58 => {
                depth = depth.saturating_sub(2);
            }
            // Dup: +1
            0x59 => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // dup_x1 / dup_x2 add one copy of the top operand.
            0x5a | 0x5b => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // dup2* can add two category-1 slots; category-2 values are still
            // one slot in this x64 operand-stack model.
            0x5c..=0x5e => {
                depth += 2;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // Swap: 0
            0x5f => {}
            // iinc: 0
            0x84 => {}
            // goto: 0
            0xa7 => {
                depth = 0;
            }
            // jsr pushes a returnAddress in legacy bytecode.
            0xa8 => {
                depth += 1;
                if depth > max_depth {
                    max_depth = depth;
                }
            }
            // invokestatic/invokevirtual/invokespecial/invokeinterface: pop the
            // resolved site's arguments and push its result; an unresolved site
            // conservatively pushes 1 and pops nothing.
            0xb6..=0xb9 => match invoke_effect(pc) {
                Some((popped, pushes_result)) => {
                    depth = depth.saturating_sub(popped);
                    if pushes_result {
                        depth += 1;
                        if depth > max_depth {
                            max_depth = depth;
                        }
                    }
                }
                None => {
                    depth += 1;
                    if depth > max_depth {
                        max_depth = depth;
                    }
                }
            },
            // multianewarray: pops ndims, pushes 1 → net -(ndims-1)
            0xc5 => {
                let ndims = code.get(pc + 3).copied().unwrap_or(2) as usize; // Cast: address arithmetic
                depth = depth.saturating_sub(ndims.saturating_sub(1));
            }
            _ => {}
        }
        // Advance PC via the canonical length table. The ad-hoc copy this
        // replaces was missing `ldc` (0x12) and treated tableswitch/
        // lookupswitch as 1-byte, so the walk stepped through operand bytes
        // (incl. switch pad/offset tables) as phantom opcodes; a phantom
        // return zeroed `depth` and could UNDER-estimate the frame's operand
        // stack (the CM-FASTMATH length-table desync family).
        let len = bytecode_analysis::step(code, pc);
        if len == 0 {
            break;
        }
        pc += len;
    }
    // Add safety margin (conservative for invoke stack effects not tracked above)
    max_depth + 4
}
