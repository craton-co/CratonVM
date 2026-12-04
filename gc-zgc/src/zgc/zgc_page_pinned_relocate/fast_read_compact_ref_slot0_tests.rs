// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use cratonvm_types::{
    ClassId, CompactLayout, FieldStorageKind, ObjectHeader, Value, MARK_FORWARDED,
};

struct NoMonitors;
impl MonitorCleanup for NoMonitors {
    fn remap_after_gc(&self, _: &cratonvm_types::PointerMap) {}
}

#[test]
fn fast_read_compact_ref_slot0_screens_arena_bounds_and_forwarded_before_keepalive() {
    let heap = ZgcRealHeap::new_shared(32 * 1024 * 1024);
    heap.set_tlab_enabled(false);
    heap.dbg_set_satb_filter_mode(Z_SATB_FILTER_FLUSH);
    let weak_cid = 5901u32;
    cratonvm_types::register_class_layout(
        heap.layout_domain(),
        weak_cid,
        std::sync::Arc::new(CompactLayout {
            field_disps: vec![8],
            is_ref: vec![true],
            field_kinds: vec![FieldStorageKind::Reference],
            ref_disps: vec![8],
            total_size: 16,
        }),
    );
    let root = heap.alloc_object(ClassId::new(weak_cid), 1);
    let weak = heap.alloc_object(ClassId::new(weak_cid), 1);
    let referent = heap.alloc_object(ClassId::new(weak_cid), 1);
    heap.set_field(root, 0, Value::Object(Some(weak)));
    let weak_addr = weak.as_ptr() as usize;
    let referent_addr = referent.as_ptr() as usize;

    // 1. Out-of-arena non-null referent word must decline (`None`), never be returned raw.
    unsafe {
        *((weak_addr + 8) as *mut u64) = 0x1008;
    }
    assert_eq!(
        heap.fast_read_compact_ref_slot0(weak_addr, |_| Some(8)),
        None,
        "out-of-arena referent word must decline to the slow path"
    );

    // 2. Open a real concurrent mark cycle so `root` and `weak` are scanned while
    //    `referent` is unreachable except via `weak`'s weak referent slot.
    unsafe {
        *((weak_addr + 8) as *mut u64) = referent_addr as u64;
    }
    heap.discover_reference(ReferenceType::Weak, weak, referent, None);
    {
        // SAFETY: single-threaded test.
        let stw = unsafe { StopTheWorldToken::new() };
        assert!(heap.start_concurrent_mark(&stw, &[root.as_ptr() as u64]));
    }

    // Forwarded referent must decline BEFORE any SATB keep-alive enqueue.
    let r_hdr = unsafe { &*(referent_addr as *const ObjectHeader) };
    let saved_mark = r_hdr.mark();
    let ingress_before = heap.counters.mark_ingress.pushed_total();
    let handed_before = heap.satb_direct_handoff_report().0;
    r_hdr.mark_word.store(
        ObjectHeader::quartet_of(saved_mark) | MARK_FORWARDED,
        Ordering::SeqCst,
    );
    assert_eq!(
        heap.fast_read_compact_ref_slot0(weak_addr, |_| Some(8)),
        None,
        "forwarded referent must decline"
    );
    assert_eq!(
        heap.counters.mark_ingress.pushed_total(),
        ingress_before,
        "forwarded referent stub must not be pushed to mark ingress"
    );
    assert_eq!(
        heap.satb_direct_handoff_report().0,
        handed_before,
        "forwarded referent stub must not be handed directly to mark workers"
    );

    // 3. Restore neutral mark, resurrect referent via `fast_read_compact_ref_slot0`,
    //    store into already-marked `root` and clear `weak` (CacheLongKeyLIRS pattern),
    //    then finish GC and verify `referent` survived!
    r_hdr.mark_word.store(saved_mark, Ordering::SeqCst);
    assert_eq!(
        heap.fast_read_compact_ref_slot0(weak_addr, |_| Some(8)),
        Some(referent_addr)
    );
    heap.set_field_no_satb(root, 0, Value::Object(Some(referent)));
    unsafe {
        *((weak_addr + 8) as *mut u64) = 0;
    }
    {
        // SAFETY: single-threaded test.
        let stw = unsafe { StopTheWorldToken::new() };
        let mut roots = [root];
        let _ = heap.collect_garbage(&stw, &mut roots, &NoMonitors);
    }
    assert!(
        heap.is_object_address(referent_addr).is_some(),
        "resurrected referent must survive ZGC concurrent mark + sweep via referent_keep_alive"
    );
}
