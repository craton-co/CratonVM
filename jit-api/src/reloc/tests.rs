// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn helper_ids_round_trip_through_names_and_skip_non_call_slots() {
    let ids: Vec<_> = HelperId::all().collect();
    assert!(!ids.is_empty());
    for id in &ids {
        assert_eq!(HelperId::by_name(id.desc().name), Some(*id));
        assert!(id.symbol().starts_with("cvm_rt_"));
    }
    let non_fn = HELPER_FIELDS
        .iter()
        .find(|d| d.kind != HelperKind::Function);
    if let Some(d) = non_fn {
        assert_eq!(HelperId::by_name(d.name), None);
    }
    assert_eq!(HelperId::by_name("no_such_helper"), None);
}

#[test]
fn jit_resolution_reads_the_live_slot_and_rejects_image_targets() {
    let mut helpers = JitRuntimeHelpers::default();
    let id = HelperId::all().next().unwrap();
    assert_eq!(
        helpers.resolve(RelocTarget::RuntimeHelper(id)),
        Err(RelocError::Unwired(id))
    );
    let words = &mut helpers as *mut JitRuntimeHelpers as *mut usize;
    // SAFETY: `JitRuntimeHelpers` is `#[repr(C)]` of `usize` words; the
    // descriptor offset is in bounds (pinned by helpers_abi tests).
    unsafe { *words.add(id.desc().offset / crate::HELPER_FIELD_STRIDE) = 0x1234 };
    assert_eq!(helpers.resolve(RelocTarget::RuntimeHelper(id)), Ok(0x1234));
    let img = RelocTarget::ImageHeapObject(ImageObjectOffset(8));
    assert_eq!(helpers.resolve(img), Err(RelocError::Unsupported(img)));
}

#[test]
fn rel32_measures_from_the_end_of_the_field_and_checks_range() {
    let t = RelocTarget::JavaMethod(MethodSymbolId(0));
    assert_eq!(rel32(100, 104, t), Ok(0));
    assert_eq!(rel32(100, 96, t), Ok(-8));
    assert_eq!(rel32(0, 1usize << 40, t), Err(RelocError::OutOfRange(t)));
}
