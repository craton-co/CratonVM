// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// The member body for a nested `MethodHandle.invokeExact` / `invoke` call
/// whose handle the IR builder folds from the constant-handle table
/// (`ConstFoldTables::const_mh_invoke_infos`): among the instance members of
/// the rows with the call's descriptor, the one body that resolves for the
/// exact class of the call's first argument (the member's receiver). The
/// plan is a candidate: the builder splices it only where its own fold at
/// this call names that member, the receiver is proven that class and the
/// body cannot raise (`IrBuilder::folded_member_splice_admitted`); anywhere
/// else the call stays. `(body, receiver class)`, or `None`.
pub(super) fn folded_handle_member_row(
    shared: &SharedVm,
    target: &cratonvm_jit::InlineInvokeTarget,
    operand_classes: &[Option<u32>],
    nest_depth: usize,
    direct_bind: Option<InlineDirectBind<'_>>,
) -> Option<(cratonvm_jit::InlineSite, u32)> {
    if target.class_name != "java/lang/invoke/MethodHandle"
        || !matches!(target.method_name.as_str(), "invokeExact" | "invoke")
    {
        return None;
    }
    let note = |why: &str| {
        if crate::runtime::env_cache::dbg_jitc() {
            eprintln!(
                "[cratonvm-jitc] nest-mh-member {}{} depth={} -> {why}",
                target.method_name,
                target.descriptor,
                nest_depth + 1
            );
        }
    };
    // Slot 0 is the handle.
    let Some(receiver) = operand_classes.get(1).copied().flatten().filter(|&c| c != 0) else {
        note("refused: receiver class unknown");
        return None;
    };
    let members = {
        let folds = shared.jit.bridge.const_folds.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows = Vec::new();
        for ((_, descriptor), fold) in &folds.const_mh_invoke_infos {
            if *descriptor != target.descriptor || fold.info_ptr == 0 {
                continue;
            }
            // SAFETY: a fold row's `info_ptr` is an interned `JitInvokeInfo`
            // the VM keeps alive for the process (`ConstMhFold`).
            let info = unsafe { &*(fold.info_ptr as *const cratonvm_jit::JitInvokeInfo) };
            let row = (info.declaring_class_id, info.invoke_kind, info.class_name, info.method_name, info.descriptor);
            if info.declaring_class_id != 0 && matches!(info.invoke_kind, 0 | 2) && !rows.contains(&row) {
                rows.push(row);
            }
        }
        rows
    };
    let mut found = None;
    for (class_id, kind, class, name, desc) in members.iter().copied() {
        // The bound handle has already resolved its member. Querying the
        // spliced accessor's loader cannot name application classes.
        let owner = ClassId::new(class_id);
        if jit_known_class(shared, &shared.classes.class_manager.read(), class, owner) != Some(owner) {
            continue;
        }
        cratonvm_jit::ir::set_splice_arg_classes(vec![Some(receiver)]);
        let site = resolve_inline_site_from(
            shared,
            owner,
            Some(ClassId::new(receiver)),
            class,
            name,
            desc,
            nest_depth + 1,
            direct_bind,
            true,
            None,
            false,
        )
        .filter(|s| !s.callee_is_static && s.callee_code_len <= cratonvm_jit::MAX_INLINE_SIZE_COLD);
        if let Some(mut site) = site {
            if found.is_some() {
                note("refused: two members resolve for the receiver class");
                return None;
            }
            site.folded_handle_member = Some((class_id, kind));
            found = Some((site, (class, name, desc)));
        }
    }
    let Some((site, member)) = found else {
        note(&format!("refused: none of {} fold rows resolves for class {receiver}", members.len()));
        return None;
    };
    note(&format!("{}.{}{} for class {receiver} (spliced through the fold)", member.0, member.1, member.2));
    Some((site, receiver))
}

pub(super) fn sp_splice_emits_current_thread_inline(
    ir_mode: bool,
    invoke_kind: u8,
    class: &str,
    name: &str,
    descriptor: &str,
) -> bool {
    !ir_mode
        && cratonvm_jit::x64::spliced_current_thread_site(invoke_kind, class, name, descriptor)
}

pub(super) fn sp_splice_emits_byte_array_view_inline(
    ir_mode: bool,
    invoke_kind: u8,
    class: &str,
    name: &str,
    descriptor: &str,
) -> bool {
    !ir_mode
        && (cratonvm_jit::x64::spliced_byte_array_view_site(invoke_kind, class, name, descriptor)
            || cratonvm_jit::x64::spliced_count_positives_site(
                invoke_kind,
                class,
                name,
                descriptor,
            ))
}

pub(super) fn has_callsite_byte_array_or_ascii_prefix(
    ir_mode: bool,
    is_cp_route: bool,
    callee_class: &str,
    callee_method: &str,
    callee_desc: &str,
) -> bool {
    is_cp_route
        && (cratonvm_jit::ir_lower::byte_array_view_site_shape_parts(
            callee_class,
            callee_method,
            callee_desc,
        )
        .is_some()
            || matches!(
                cratonvm_jit::x64::sp_count_positives_site_shape(
                    callee_class,
                    callee_method,
                    callee_desc,
                ),
                Some(false)
            )
            || (!ir_mode
                && cratonvm_jit::x64::sp_count_positives_site_shape(
                    callee_class,
                    callee_method,
                    callee_desc,
                )
                .is_some()))
}

pub(super) fn callee_pruned_branch_rows(
    shared: &SharedVm,
    declaring_class_id: u32,
    callee_method: &str,
    callee_desc: &str,
    code: &[u8],
    code_len: usize,
    frozen: bool,
    always: bool,
) -> Vec<usize> {
    if declaring_class_id == 0 {
        return Vec::new();
    }
    let Some(profile) = shared
        .jit
        .profile_store
        .get_profile(&crate::jit::profile::MethodKey {
            class_id: declaring_class_id,
            method_name: callee_method.into(),
            descriptor: callee_desc.into(),
        })
    else {
        return Vec::new();
    };
    if always {
        cratonvm_jit::splice_always_taken_pcs_frozen(&profile, code, code_len, frozen)
    } else {
        cratonvm_jit::splice_never_taken_pcs_frozen(&profile, code, code_len, frozen)
    }
}

pub(super) fn callee_pruned_switch_edges(
    shared: &SharedVm,
    declaring_class_id: u32,
    callee_method: &str,
    callee_desc: &str,
    code: &[u8],
    code_len: usize,
    frozen: bool,
) -> Vec<(usize, usize)> {
    super::super::switch_profile::merged_callee_pruned_switch_edges(
        shared,
        declaring_class_id,
        callee_method,
        callee_desc,
        code,
        code_len,
        frozen,
    )
}

pub(super) fn try_resolve_bounds_catch_leaf(
    scoped_accessor: bool,
    live_handler_rows: &[(usize, usize, usize, u16)],
    pool: &cratonvm_reader::constant_pool::ConstantPool,
    code: &[u8],
    code_len: usize,
) -> Option<(usize, i64)> {
    if scoped_accessor || live_handler_rows.len() != 1 {
        return None;
    }
    let (start, end, handler, catch_type) = live_handler_rows[0];
    if catch_type == 0
        || !matches!(
            pool.get_class_name(catch_type),
            Some(
                "java/lang/ArrayIndexOutOfBoundsException"
                    | "java/lang/IndexOutOfBoundsException"
            )
        )
    {
        return None;
    }
    cratonvm_jit::ir::bounds_catch_leaf_plan(code, code_len, start, end, handler)
        .map(|plan| (plan.load_pc, plan.fallback_const))
}

pub(super) fn build_receiver_profile_and_cold_arms(
    ir_mode: bool,
    shared: &SharedVm,
    declaring_id: ClassId,
    callee_class: &str,
    callee_method: &str,
    callee_desc: &str,
    nest_depth: usize,
    seed_rows: bool,
    cold_blind_dispatch_weight_enabled: bool,
    padded: &[u8],
    code_len: usize,
    dead_invoke_targets: Vec<(usize, cratonvm_jit::InlineInvokeTarget)>,
    invoke_targets: &mut Vec<(usize, cratonvm_jit::InlineInvokeTarget)>,
    entry_hot_rows: Vec<(usize, cratonvm_jit::profile::ReceiverCounts)>,
) -> (Vec<(usize, cratonvm_jit::profile::ReceiverCounts)>, Vec<(usize, usize, u16)>) {
    // JIT round 19 proposal wave 4 (lane megaosr4, MEGAOSR19-2): the callee's
    // own receiver profile at each of its virtual / interface sites, for the
    // optimizing planner to seed the inline cache a splice leaves there.
    // Optimizing tier only (the single-pass splice lowers a surviving call to
    // dispatch, with no cache to seed), and only under the switch.
    // JIT round 20 (lane splice): also the planner's nested hot cap's
    // evidence (`cratonvm_jit::ir_nested_guarded_body_cap`), which must read
    // the same rows the nested resolution above admitted its bodies by.
    if !dead_invoke_targets.is_empty() {
        if crate::runtime::env_cache::dbg_jitc() {
            eprintln!(
                "[cratonvm-jitc] splice-dead-rows {} in {callee_class}.{callee_method}{callee_desc} \
                 depth={nest_depth} pcs={:?}",
                dead_invoke_targets.len(),
                dead_invoke_targets.iter().map(|(pc, _)| *pc).collect::<Vec<_>>(),
            );
        }
        invoke_targets.extend(dead_invoke_targets);
    }
    let mut callee_receiver_profile = if seed_rows {
        callee_receiver_profile_rows(
            shared,
            declaring_id.as_u32(),
            callee_method,
            callee_desc,
            invoke_targets,
        )
    } else {
        Vec::new()
    };
    // Round rx27 wave 7 (lane chain): the chain entry's artifact rows, where
    // the interpreted profile had none, so the planner's link rule
    // (`chain_row_admitted_in`) reads the row this resolution admitted by.
    if ir_mode && !entry_hot_rows.is_empty() {
        for (pc, row) in entry_hot_rows {
            if !callee_receiver_profile.iter().any(|(p, _)| *p == pc) {
                callee_receiver_profile.push((pc, row));
            }
        }
        callee_receiver_profile.sort_unstable_by_key(|&(pc, _)| pc);
    }
    // JIT round 23 wave 8 (lane W8-L2, CF-W8-3;
    // `CRATONVM_JIT_IR_EVIDENCE_COLD_ARM_WEIGHT`): the callee's rarely taken
    // arms, for the acceptance gate's pricing only. Optimizing tier only.
    let callee_cold_arm_ranges = if ir_mode && cold_blind_dispatch_weight_enabled {
        callee_cold_arm_rows(shared, declaring_id.as_u32(), callee_method, callee_desc, padded, code_len)
    } else {
        Vec::new()
    };
    (callee_receiver_profile, callee_cold_arm_ranges)
}
