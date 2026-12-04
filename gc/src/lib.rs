#![cfg_attr(not(test), deny(unsafe_code))]
#![allow(dead_code)]
#![allow(unused_imports)]
#![allow(clippy::all)]
#![allow(deprecated)]
#![deny(duplicate_macro_attributes)]

pub use cratonvm_gc_core::{
    a2dbg, arena, autobox, blocked_access_debug, card_table, collector, compressed_oops,
    evac_pool, external_roots, gc, gc_flags, gc_quiescence, gen_young_sizing, gpu_critical, heap,
    heap_bitmap, heap_geometry, heap_reservation, jit_bounds, mark_bitmap, numa, reference, region,
    reservation, root_write_audit, safepoint, satb, shadow_stack, skip_bits, stale_objref_debug,
    thread_cpu, tlab, young_mark, zero_forensics,
};
#[cfg(feature = "lilliput-prototype")]
pub use cratonvm_gc_core::compact_header;

pub mod gc_metrics {
    pub use cratonvm_gc_core::gc_metrics::*;
    pub use crate::vm_heap::decision_report::collector_decision_report;
}

pub use cratonvm_gc_core::{
    class_layout, compact_ref_fields_enabled, flush_thread_satb_buffer, gc_metrics_report,
    install_class_info_hook, install_class_info_in_domain_hook, install_gc_finish_hook,
    install_gc_start_hook, is_compact_object, loader_pin, object_instance_size,
    register_class_layout, resolve_class_info, resolve_class_info_in, satb_thread_local_log,
    set_compact_ref_fields_enabled, ArrayElementType, ClassInfoHook, ClassInfoInDomainHook,
    CollectorDecision, CompactLayout, CompressedOop, CompressedOops, CompressedOopsMode,
    ConcurrentGcPhase, ConcurrentGcState, GarbageCollector, GcMetricsRaw, GcMetricsReport, Heap,
    JvmtiGcHook, MarkBitmap, MonitorCleanup, ObjectHeader, ObjectKind, ReferenceEntry,
    ReferenceProcessingResult, ReferenceProcessingStats, ReferenceProcessor, ReferenceType,
    RegionType, RememberedSet, SatbQueue, StopTheWorldToken, Tlab,
};
#[cfg(feature = "lilliput-prototype")]
pub use cratonvm_gc_core::{
    CompactAllocator, CompactHeader, CompactHeaderSavingsReport, HashCodeTable, HeaderView,
    LegacyHeaderFields, LockState, NarrowKlass, NarrowKlassTable,
};

pub use cratonvm_gc_gen::{
    concurrent_mark, gen_evac, gen_heap, old_gen, serial_pool_accounting, clear_jit_read_bounds,
    clear_jit_ref_store_plan, install_jit_satb_pre_gate_cell, jit_g1_barrier_addr,
    jit_read_bounds_addr, jit_ref_store_armed_markers, jit_ref_store_gate_addrs,
    jit_ref_store_post_skip_mask, jit_region_bounds_addr, jit_satb_pre_gate_addr,
    publish_jit_read_bounds, publish_jit_ref_store_plan, publish_jit_ref_store_plan_masked,
    set_jit_ref_store_post_active, set_jit_ref_store_pre_active, ConcurrentMarker,
    GenerationalHeap, HeapStats, HeapStatsSnapshot, JitG1BarrierTable, JitReadBoundsTable,
    JitRefStoreGates, JitRegionBoundsTable, JIT_G1_BARRIER, JIT_READ_BOUNDS, JIT_REF_STORE_GATES,
    JIT_REGION_BOUNDS, JIT_YOUNG_FLOOR_AGE_ZERO,
};

pub use cratonvm_gc_g1::{
    g1, g1_cards, g1_concurrent, g1_object_address_census, ConcurrentMarkController,
    ConcurrentMarkState, G1CollectionType, G1Collector, G1CollectorConfig,
};

#[cfg(feature = "zgc")]
pub use cratonvm_gc_zgc::{zgc, zgc_concurrent};

pub use gc_metrics::collector_decision_report;
pub mod vm_heap;
pub use vm_heap::{GcBackend, VmHeap};
