use super::*;
use crate::memory::vm_heap::VmHeap;

#[test]
fn helper_selection_uses_the_owning_zgc_gate_block() {
    let a = VmHeap::new(cratonvm_gc::GcBackend::Zgc, 8 * 1024 * 1024);
    let b = VmHeap::new(cratonvm_gc::GcBackend::Zgc, 8 * 1024 * 1024);
    let pa = ref_store_plan_for_heap(Some(&a));
    let pb = ref_store_plan_for_heap(Some(&b));
    assert_ne!(pa.0 .0, pb.0 .0);
    assert_ne!(pa.0 .1, pb.0 .1);
    if a.is_zgc() {
        let own = a.zgc_jit_ref_store_plan().unwrap();
        assert_eq!(pa, ((own.0, own.1, own.2), 0));
    }
    if b.is_zgc() {
        b.zgc_set_mark_active(false);
        b.zgc_set_generational_enabled(false);
    }
    drop(b);
    assert_eq!(ref_store_plan_for_heap(Some(&a)), pa);
}

#[test]
fn jit_reference_get0_body_routes_compact_reads_through_fast_read_compact_ref_slot0() {
    let start = HELPERS_SRC
        .find("pub unsafe fn jit_reference_get0_body(")
        .expect("jit_reference_get0_body");
    let rest = &HELPERS_SRC[start..];
    let end = rest
        .find("pub(in crate::jit) unsafe extern \"C\" fn jit_reference_get0_direct")
        .expect("jit_reference_get0_direct");
    let body = &rest[..end];
    let slot0_call = body
        .find("fast_read_compact_ref_slot0(")
        .expect("fast_read_compact_ref_slot0 call");
    assert!(
        !body[..slot0_call].contains("last_ref_get0"),
        "jit_reference_get0_body must not bypass fast_read_compact_ref_slot0 (and referent_keep_alive / forwarding checks) via an unguarded pre-read of last_ref_get0"
    );
}
