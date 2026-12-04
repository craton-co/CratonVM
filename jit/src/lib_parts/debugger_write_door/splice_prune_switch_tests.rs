// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::{
    ir_prune_rare_arm_enabled, ir_splice_never_taken_enabled, splice_always_taken_pcs_frozen,
    splice_never_taken_pcs,
};

#[test]
fn splice_pruning_switches_honor_their_default_on_kill_words() {
    cratonvm_types::flags::with_thread_overrides(
        &[
            ("CRATONVM_JIT_IR_SPLICE_NEVER_TAKEN", None),
            ("CRATONVM_JIT_IR_PRUNE_RARE_ARM", None),
        ],
        || {
            assert!(ir_splice_never_taken_enabled());
            assert!(ir_prune_rare_arm_enabled());
        },
    );
    cratonvm_types::flags::with_thread_overrides(
        &[
            ("CRATONVM_JIT_IR_SPLICE_NEVER_TAKEN", Some("0")),
            ("CRATONVM_JIT_IR_PRUNE_RARE_ARM", Some("off")),
        ],
        || {
            assert!(!ir_splice_never_taken_enabled());
            assert!(!ir_prune_rare_arm_enabled());
        },
    );
}

#[test]
fn spliced_profile_pruning_keeps_multi_return_bodies_intact() {
    use crate::profile::{BranchCounts, MethodProfile};

    const MULTI_RETURN: [u8; 8] = [0x1a, 0x99, 0, 5, 0x01, 0xb0, 0x01, 0xb0];
    const SINGLE_RETURN: [u8; 9] = [0x1a, 0x99, 0, 6, 0x01, 0xa7, 0, 3, 0xb0];
    let mut never_taken = MethodProfile::default();
    never_taken.branches.insert(
        1,
        BranchCounts {
            taken: 0,
            not_taken: 3000,
        },
    );
    let mut always_taken = MethodProfile::default();
    always_taken.branches.insert(
        1,
        BranchCounts {
            taken: 3000,
            not_taken: 0,
        },
    );

    cratonvm_types::flags::with_thread_overrides(
        &[
            ("CRATONVM_JIT_IR_SPLICE_NEVER_TAKEN", Some("1")),
            ("CRATONVM_JIT_IR_PRUNE_RARE_ARM", Some("1")),
        ],
        || {
            assert!(splice_never_taken_pcs(&never_taken, &MULTI_RETURN, MULTI_RETURN.len()).is_empty());
            assert!(splice_always_taken_pcs_frozen(&always_taken, &MULTI_RETURN, MULTI_RETURN.len(), false).is_empty());
            assert_eq!(splice_never_taken_pcs(&never_taken, &SINGLE_RETURN, SINGLE_RETURN.len()), [1]);
            assert_eq!(splice_always_taken_pcs_frozen(&always_taken, &SINGLE_RETURN, SINGLE_RETURN.len(), false), [1]);
        },
    );
}
