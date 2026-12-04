// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments, clippy::ptr_arg)]
pub(super) fn compile_osr_arm64(
    shared: &SharedVm,
    class_id: ClassId,
    class_name: &String,
    method_name: &String,
    method_descriptor: &String,
    inputs: &CompileInputs<OsrBytecode>,
    entry_pc: usize,
    class_name_arc: &Arc<str>,
    method_name_arc: &Arc<str>,
    descriptor_arc: &Arc<str>,
    method_name_check: &str,
    osr_decision_started: Option<std::time::Instant>,
) -> Option<Arc<crate::jit::CompiledMethod>> {
    let code: &[u8] = &inputs.get().code;
    let code_len = code.len().saturating_sub(2);
    let max_locals = inputs.get().max_locals;

    if jit_verdicts(shared).is_osr_entry_rejected(
        class_id,
        class_name,
        method_name,
        method_descriptor,
        entry_pc,
    ) {
        return None;
    }

    let (is_static, max_stack, exception_table_empty, raw_exception_table) = shared
        .classes
        .class_manager
        .read()
        .get_class(class_id)
        .and_then(|class| {
            class
                .methods
                .iter()
                .find(|m| {
                    &*m.name == method_name_check && &*m.descriptor == method_descriptor.as_str()
                })
                .map(|m| {
                    let (ms, empty, raw_et) = m
                        .attributes
                        .iter()
                        .find_map(|a| match a.as_decoded() {
                            Some(cratonvm_reader::attribute::Attribute::Code(ca)) => {
                                let raw_et: Vec<(u16, u16, u16, u16)> = ca
                                    .exception_table
                                    .iter()
                                    .map(|e| (e.start_pc, e.end_pc, e.handler_pc, e.catch_type))
                                    .collect();
                                Some((ca.max_stack as usize, ca.exception_table.is_empty(), raw_et))
                            }
                            _ => None,
                        })
                        .unwrap_or((16, true, Vec::new()));
                    (m.is_static(), ms, empty, raw_et)
                })
        })
        .unwrap_or((false, 16, true, Vec::new()));

    let helpers = crate::jit::helpers::build_helpers_for(shared);
    let direct_helpers = crate::jit::helpers::direct_helper_table_for(shared);
    let cp = CpResolvers {
        shared,
        class_id,
        substituted_owners: SubstitutedOwners::default(),
        method_name: method_name.as_str(),
        method_descriptor: method_descriptor.as_str(),
        code,
        ldc2w_trace: None,
        invoke_operands: Default::default(),
        first_calls_seen: Default::default(),
        deferred_fields_seen: Default::default(),
    };
    let field_memo_rows = JitFieldSiteMemo::default();
    let field_memo = Some(&field_memo_rows);
    let cp_class_name = |cp_idx: u16| cp.class_name(cp_idx);
    let cp_field = |cp_idx: u16| cp.instance_field(field_memo, cp_idx);
    let cp_static_field = |cp_idx: u16| cp.static_field(field_memo, cp_idx);
    let cp_field_volatile = |cp_idx: u16| cp.field_is_volatile(field_memo, cp_idx);
    let cp_field_deferred = |cp_idx: u16| cp.deferred_field_tag(cp_idx);
    let cp_ldc = |cp_idx: u16| cp.ldc(cp_idx);
    let cp_ldc2w = |cp_idx: u16| cp.ldc2w(cp_idx);
    let cp_new = |cp_idx: u16| cp.new_site(cp_idx);
    let cp_invoke = |cp_idx: u16| cp.invoke(cp_idx);
    let cp_invokespecial = |cp_idx: u16, op: u8| cp.invokespecial_owner(cp_idx, op);

    let arm64_inputs = cratonvm_jit::Arm64CompileInputs {
        class_name: class_name.as_str(),
        method_name: method_name.as_str(),
        method_descriptor: method_descriptor.as_str(),
        declaring_class_id: class_id.as_u32(),
        code,
        max_locals,
        max_stack,
        is_static,
        exception_table_empty,
        local_handler_table: cratonvm_jit::resolve_arm64_local_handlers(
            raw_exception_table.into_iter(),
            Some(&cp_class_name),
        ),
        helpers: &helpers,
        direct_helpers: &direct_helpers,
        cp_class_name_resolver: Some(&cp_class_name),
        cp_field_resolver: Some(&cp_field),
        cp_static_field_resolver: Some(&cp_static_field),
        cp_field_volatile_resolver: Some(&cp_field_volatile),
        cp_field_deferred_resolver: Some(&cp_field_deferred),
        cp_ldc_resolver: Some(&cp_ldc),
        cp_ldc2w_resolver: Some(&cp_ldc2w),
        cp_new_resolver: Some(&cp_new),
        cp_invoke_resolver: Some(&cp_invoke),
        cp_invokespecial_owner_resolver: Some(&cp_invokespecial),
        class_is_final_resolver: None,
    };

    osr_stage("backend");
    let mut backend_attempted = false;
    let Some(mut cm) = cratonvm_jit::compile_arm64_parts(&arm64_inputs, &mut backend_attempted)
    else {
        osr_stage("backend-refused");
        cratonvm_jit::metrics::record_osr_event("osr_compile_declined");
        cratonvm_jit::emit_direct_door_jit_decision(
            class_name,
            method_name,
            method_descriptor,
            cratonvm_jit::compile_gate::CompileDoor::Osr,
            cratonvm_jfr::jit_decision::CompileOutcome::Refused,
            "arm64-backend-refused",
            None,
            code_len,
            osr_decision_started,
        );
        if backend_attempted {
            jit_verdicts(shared).mark_bail_listed(
                class_id,
                class_name,
                method_name,
                method_descriptor,
            );
        }
        return None;
    };

    cm.compiled_via_osr = true;
    cm.method_label = format!("{class_name}.{method_name}");
    stamp_compilation_epoch(
        shared,
        class_name_arc,
        method_name_arc,
        descriptor_arc,
        &mut cm,
    );
    let published_entry = cm.entry_ptr() as usize;
    let mut jit_cache = shared.jit.jit_cache.write();
    jit_cache.put_osr(
        class_name_arc.clone(),
        method_name_arc.clone(),
        descriptor_arc.clone(),
        class_id,
        cm,
    );
    let published = jit_cache
        .get_osr(class_name_arc, method_name_arc, descriptor_arc, class_id)
        .filter(|c| c.entry_ptr() as usize == published_entry);

    if published.is_some() {
        cratonvm_jit::emit_direct_door_jit_decision(
            class_name,
            method_name,
            method_descriptor,
            cratonvm_jit::compile_gate::CompileDoor::Osr,
            cratonvm_jfr::jit_decision::CompileOutcome::SinglePass,
            "compiled",
            None,
            code_len,
            osr_decision_started,
        );
    }
    published
}

