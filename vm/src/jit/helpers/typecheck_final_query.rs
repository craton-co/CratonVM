// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Well-known JIT resolver queries for `final` component array classes and
//! `final` non-interface classes.

use super::{ClassId, SharedVm};
use cratonvm_jit::ir_lower as jl;

fn is_sound_final_target(cc: &crate::classloading::Class) -> bool {
    !cc.origin.is_compatibility_stub()
        && cc.is_final()
        && !cc.is_interface()
        && !cc.name.starts_with('[')
        && !cc.name.starts_with("java/util/ImmutableCollections$")
        && !cc.name.starts_with("java/util/Collections$")
}

pub(in crate::jit::helpers) fn answer(
    vm: &SharedVm,
    tag: i64,
    class_id: u32,
    field_index: u32,
) -> i64 {
    if vm.config.skip_verification {
        return 0;
    }
    if tag == jl::WELL_KNOWN_TYPECHECK_FINAL_COMPONENT_TAG {
        vm.classes
            .class_manager
            .try_read_untracked()
            .and_then(|cm| {
                let array = cm.get_class(ClassId::new(class_id))?;
                if array.origin.is_compatibility_stub() || !array.name.starts_with("[L") {
                    return None;
                }
                let component = array.array_info.as_ref()?.component_class_id;
                let cc = cm.get_class(component)?;
                is_sound_final_target(cc).then_some(component)
            })
            .map_or(0, |c| i64::from(c.as_u32()) + 1)
    } else if field_index != 0 {
        let is_static = (field_index & 0x4000) != 0;
        let is_inst = (field_index & 0x8000) != 0;
        if is_static == is_inst {
            return 0;
        }
        let idx = (field_index & 0x3FFF) as usize;
        vm.classes
            .class_manager
            .try_read_untracked()
            .and_then(|cm| {
                let (field, field_decl_cid) = if is_static {
                    let decl_cid = ClassId::new(class_id);
                    let decl = cm.get_class(decl_cid)?;
                    if decl.origin.is_compatibility_stub() {
                        return None;
                    }
                    (decl.fields.iter().filter(|f| f.is_static()).nth(idx)?, decl_cid)
                } else {
                    let mut cur = Some(ClassId::new(class_id));
                    let mut depth = 0usize;
                    loop {
                        let cid = cur?;
                        depth += 1;
                        if depth > 4096 {
                            return None;
                        }
                        let cls = cm.get_class(cid)?;
                        if cls.origin.is_compatibility_stub() {
                            return None;
                        }
                        if idx >= cls.first_field_index {
                            if let Some(f) = cls
                                .fields
                                .iter()
                                .filter(|f| !f.is_static())
                                .nth(idx - cls.first_field_index)
                            {
                                break (f, cid);
                            }
                        }
                        cur = cls.superclass;
                    }
                };
                let desc: &str = field.descriptor.as_ref();
                if !(desc.starts_with('L') && desc.ends_with(';')) {
                    return None;
                }
                let target_name = &desc[1..desc.len() - 1];
                let target_id = cm.find_cp_class_for_class(target_name, field_decl_cid)?;
                if cm.find_unique_class_by_name(target_name) != Some(target_id) {
                    return None;
                }
                let tc = cm.get_class(target_id)?;
                is_sound_final_target(tc).then_some(target_id)
            })
            .map_or(0, |c| i64::from(c.as_u32()) + 1)
    } else {
        let is_final = vm
            .classes
            .class_manager
            .try_read_untracked()
            .and_then(|cm| {
                let cc = cm.get_class(ClassId::new(class_id))?;
                Some(is_sound_final_target(cc))
            })
            .unwrap_or(false);
        i64::from(is_final)
    }
}
