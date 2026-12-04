// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn batch_registration_deduplicates_existing_and_intra_batch_entries_with_skip_bits() {
    let mut rp = ReferenceProcessor::new();
    let skip = Arc::new(crate::skip_bits::ZSkipBits::new(true));
    skip.init_persistent(crate::heap_bitmap::HeapBitmap::new(0x1000, 0x40_0000));
    rp.attach_persistent_skip_bits(Arc::clone(&skip));

    // Pre-existing weak and phantom rows.
    rp.register_discovered_weak_phantom(ReferenceType::Weak, 0x1000, 1, false, 0x2000, None);
    rp.register_discovered_weak_phantom(ReferenceType::Phantom, 0x3000, 2, false, 0x4000, None);
    assert_eq!(rp.weak_refs.len(), 1);
    assert_eq!(rp.phantom_refs.len(), 1);

    let mut batch = Vec::with_capacity(10_005);
    // Duplicates of pre-existing entries:
    batch.push((ReferenceType::Weak, 0x1000, 1, false, 0x9999, None));
    batch.push((ReferenceType::Phantom, 0x3000, 2, false, 0x9999, None));
    // 10,000 distinct weak entries + intra-batch duplicate:
    for i in 0..10_000usize {
        let obj = 0x10_0000 + i * 16;
        batch.push((ReferenceType::Weak, obj, 1, false, obj + 8, None));
    }
    batch.push((ReferenceType::Weak, 0x10_0000, 1, false, 0xDEAD, None));
    batch.push((ReferenceType::Phantom, 0x5000, 2, true, 0x6000, Some(0x7000)));
    batch.push((ReferenceType::Phantom, 0x5000, 2, true, 0x6008, Some(0x7000)));

    rp.register_discovered_weak_phantom_batch(batch);

    assert_eq!(rp.weak_refs.len(), 10_001);
    assert_eq!(rp.phantom_refs.len(), 2);
    assert_eq!(rp.weak_refs[0].referent, 0x2000, "existing row preserved");
    assert_eq!(rp.weak_refs[1].referent, 0x10_0008, "first intra-batch row wins");
    assert!(skip.persistent_contains(0x10_0000));
    assert!(skip.persistent_contains(0x5000));
    assert_eq!(skip.persistent_len(), 10_003);
}
