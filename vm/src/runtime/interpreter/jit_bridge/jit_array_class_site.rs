// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Non-loading synthesis of array `CONSTANT_Class` entries at JIT compile, OSR,
//! and splice-preparation doors.
//!
//! Array classes (`[B`, `[Ljava/lang/String;`, `[[Lp/X;`) have no `.class` file
//! (JVMS §5.3.3): the VM creates their `Class` metadata on first reference,
//! while `newarray` / `anewarray` allocate array instances from the element
//! type alone without registering the array descriptor in `loaded_classes`.
//! Without on-demand synthesis here, `resolve_jit_new_site` sees `None` in
//! `loaded_classes` and returns `Deferred`, which omits the site's row in
//! `IrBuilder` (`instanceof_info` / `checkcast_info` / `anewarray_info`) and
//! bails or traps optimizing-tier compilation and inlining.

use std::sync::Arc;

use cratonvm_types::{ClassId, ClassLoaderId};

use super::*;

/// Determine `(array_descriptor, defining_loader)` if `cp_idx` in `holder_cid`
/// names an array `CONSTANT_Class` that is not yet in `loaded_classes` AND can
/// be synthesized purely from already-loaded metadata without invoking any
/// classloader or loading any `.class` file.
fn array_synthesis_plan_in(
    shared: &SharedVm,
    cm: &crate::classloading::ClassManager,
    holder_cid: ClassId,
    cp_idx: u16,
) -> Option<(String, ClassLoaderId)> {
    let holder = cm.get_class(holder_cid)?;
    let name = holder.constant_pool.get_class_name(cp_idx)?;
    if !name.starts_with('[') {
        return None;
    }
    let dims = name.bytes().take_while(|&b| b == b'[').count();
    if dims == 0 || dims > 255 {
        return None;
    }
    if cm
        .loaded_class_under_exact_key("java/lang/Object", ClassLoaderId::Bootstrap)
        .is_none()
    {
        return None;
    }
    let leaf = &name[dims..];
    match leaf.as_bytes().first().copied()? {
        b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' if leaf.len() == 1 => {
            if cm
                .loaded_class_under_exact_key(name, ClassLoaderId::Bootstrap)
                .is_some()
            {
                return None;
            }
            Some((name.to_string(), ClassLoaderId::Bootstrap))
        }
        b'L' if leaf.ends_with(';') && leaf.len() >= 3 => {
            let component = &leaf[1..leaf.len() - 1];
            if component.is_empty() || component.starts_with('[') {
                return None;
            }
            // Enforce every compile-time class-constant rule on the leaf element
            // (`loader_initiated_answer` for `java/*` in user loaders, global-name
            // transparency, package sealing, hidden classes, and JVMS §5.4.4 access)
            // WITHOUT loading anything.
            let element_id = jit_known_class_constant_at(shared, cm, component, holder_cid, None)?;
            let element_loader = cm.get_loader_id(element_id)?;
            let array_storage_loader = match element_loader {
                l @ ClassLoaderId::UserDefined(_) => l,
                _ => ClassLoaderId::Bootstrap,
            };
            if cm
                .loaded_class_under_exact_key(name, array_storage_loader)
                .is_some()
            {
                return None;
            }
            // Guarantee `synthesize_array_class_for_loader` hits the in-memory
            // lookup for `component` in `element_loader` and never falls through
            // to `load_class`.
            if cm.find_class_by_name_for_loader(component, element_loader) != Some(element_id) {
                return None;
            }
            Some((name.to_string(), element_loader))
        }
        _ => None,
    }
}

/// Synthesize the array `Class` at `(holder_cid, cp_idx)` if its leaf component
/// is primitive or already resolved and accessible from `holder_cid`.
pub(in crate::runtime::interpreter::jit_bridge) fn try_synthesize_jit_array_class_at(
    shared: &SharedVm,
    holder_cid: ClassId,
    cp_idx: u16,
) -> bool {
    let plan = {
        let cm = shared.classes.class_manager.read();
        array_synthesis_plan_in(shared, &cm, holder_cid, cp_idx)
    };
    let Some((name, array_loader)) = plan else {
        return false;
    };
    shared
        .classes
        .class_manager_write_settling()
        .load_array_class_for_loader(&name, array_loader)
        .is_ok()
}

/// Pre-synthesize any array `CONSTANT_Class` targets referenced by OSR
/// `checkcast` / `instanceof` sites before `compile_osr_body` takes its
/// `class_manager.read()` guard.
pub(in crate::runtime::interpreter::jit_bridge) fn prime_osr_array_typechecks(
    shared: &SharedVm,
    holder_cid: ClassId,
    typecheck_ops: &[(usize, u16)],
) {
    if typecheck_ops.is_empty() {
        return;
    }
    let plans: Vec<(String, ClassLoaderId)> = {
        let cm = shared.classes.class_manager.read();
        typecheck_ops
            .iter()
            .filter_map(|&(_, cp_idx)| array_synthesis_plan_in(shared, &cm, holder_cid, cp_idx))
            .collect()
    };
    if !plans.is_empty() {
        let mut cm = shared.classes.class_manager_write_settling();
        for (name, loader) in plans {
            let _ = cm.load_array_class_for_loader(&name, loader);
        }
    }
}

/// Complete deferred `anewarray` and `checkcast`/`instanceof` sites of a
/// spliced callee after `resolve_inline_site_from` drops its `cm` read guard.
#[allow(clippy::too_many_arguments)]
pub(in crate::runtime::interpreter::jit_bridge) fn finish_splice_deferred_sites(
    shared: &SharedVm,
    declaring_id: ClassId,
    callee_class: &str,
    callee_method: &str,
    callee_desc: &str,
    nest_depth: usize,
    code_bytes: &[u8],
    code_len: usize,
    method_code_len: usize,
    cold_unloaded_admitted: bool,
    unprofiled_nonnull_enabled: bool,
    deferred_anewarrays: Vec<(usize, u16)>,
    cold_unloaded_typechecks: Vec<(usize, u16, String, bool)>,
    deferred_dead_typechecks: Vec<(usize, u16, String, bool)>,
    ir_anewarray_info: &mut Vec<(usize, u32)>,
    ir_typecheck_info: &mut Vec<(usize, u32, String, bool)>,
    ir_typecheck_final: &mut Vec<usize>,
) -> Result<(), String> {
    for (apc, cp_idx) in deferred_anewarrays {
        if !try_synthesize_jit_array_class_at(shared, declaring_id, cp_idx) {
            return Err("ir-splice-anewarray-unresolved".to_string());
        }
        let resolved = {
            let cm = shared.classes.class_manager.read();
            resolve_jit_new_site(shared, &cm, declaring_id, cp_idx)
        };
        match resolved {
            Some(cratonvm_jit::JitNewSite::Resolved { class_id, .. }) => {
                ir_anewarray_info.push((apc, class_id));
            }
            _ => return Err("ir-splice-anewarray-unresolved".to_string()),
        }
    }

    for (tpc, cp_idx, name, is_checkcast) in deferred_dead_typechecks {
        if try_synthesize_jit_array_class_at(shared, declaring_id, cp_idx) {
            let cm = shared.classes.class_manager.read();
            if let Some(cratonvm_jit::JitNewSite::Resolved {
                class_id: target_id,
                ..
            }) = resolve_jit_new_site(shared, &cm, declaring_id, cp_idx)
            {
                if target_id != 0 {
                    if jit_class_is_final_for_typecheck_in(shared, &cm, target_id) {
                        ir_typecheck_final.push(tpc);
                    }
                    ir_typecheck_info.push((tpc, target_id, name, is_checkcast));
                }
            }
        }
    }

    if cold_unloaded_typechecks.is_empty() {
        return Ok(());
    }

    let mut remaining_cold: Vec<(usize, String, bool)> = Vec::new();
    for (tpc, cp_idx, name, is_checkcast) in cold_unloaded_typechecks {
        if name.starts_with('[') && try_synthesize_jit_array_class_at(shared, declaring_id, cp_idx)
        {
            let resolved = {
                let cm = shared.classes.class_manager.read();
                resolve_jit_new_site(shared, &cm, declaring_id, cp_idx).map(|site| {
                    let is_final = match site {
                        cratonvm_jit::JitNewSite::Resolved { class_id, .. } if class_id != 0 => {
                            jit_class_is_final_for_typecheck_in(shared, &cm, class_id)
                        }
                        _ => false,
                    };
                    (site, is_final)
                })
            };
            if let Some((
                cratonvm_jit::JitNewSite::Resolved {
                    class_id: target_id,
                    ..
                },
                is_final,
            )) = resolved
            {
                if target_id != 0 {
                    if is_final {
                        ir_typecheck_final.push(tpc);
                    }
                    ir_typecheck_info.push((tpc, target_id, name, is_checkcast));
                    continue;
                }
            }
        }
        if !cold_unloaded_admitted {
            return Err("ir-splice-typecheck-target-not-loaded".to_string());
        }
        remaining_cold.push((tpc, name, is_checkcast));
    }

    if remaining_cold.is_empty() {
        return Ok(());
    }

    let profile_key = crate::jit::profile::MethodKey {
        class_id: declaring_id.as_u32(),
        method_name: Arc::from(callee_method),
        descriptor: Arc::from(callee_desc),
    };
    let profile = shared.jit.profile_store.get_profile(&profile_key);
    for (tpc, name, is_checkcast) in remaining_cold {
        let cold = profile.as_ref().is_some_and(|p| {
            cratonvm_jit::ir::splice_typecheck_arm_unexecuted(
                code_bytes,
                code_len,
                method_code_len,
                tpc,
                p,
            )
        });
        let nonnull = !cold
            && unprofiled_nonnull_enabled
            && cratonvm_jit::ir::typecheck_operand_nonnull_by_test(code_bytes, code_len, tpc);
        if !cold && !nonnull {
            return Err(format!(
                "ir-splice-typecheck-target-not-loaded (callee pc {tpc}: no profile proves its arm cold{})",
                if profile.is_none() { "; no profile" } else { "" }
            ));
        }
        if nonnull && crate::runtime::env_cache::dbg_jitc() {
            eprintln!(
                "[cratonvm-jitc] splice-unprofiled-nonnull-typecheck {callee_class}.{callee_method}{callee_desc} \
                 at callee_pc={tpc} depth={nest_depth}"
            );
        }
        ir_typecheck_info.push((tpc, cratonvm_jit::UNLOADED_SPLICE_CLASS_ID, name, is_checkcast));
    }
    Ok(())
}
