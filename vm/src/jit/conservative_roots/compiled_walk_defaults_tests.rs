//! Unit tests for default-on compiled-frame walk and throwable-capture memos.

use super::refresh_moving_young_coverage_for::{compiled_walk_switches, WalkLookups};

#[test]
fn compiled_walk_switches_enable_scoped_memos_and_method_slot_front_cache() {
    let sw = compiled_walk_switches();
    assert!(sw.two_way_return_memo);
    assert!(sw.shared_inline_chains);
    assert!(sw.activation_memo);
    assert!(sw.memo_miss_fused);
    assert!(sw.walk_shared_inline_chains);
    assert!(sw.method_slot_front_cache);
    assert!(sw.stackwalk_scoped_code_lookups);
    assert!(sw.stackwalk_repeat_entry_memo);
}

#[test]
fn throwable_layout_cache_enables_walk_scoped_fused_rewritten_and_trim_memo() {
    let vm = crate::vm::SharedVm::new(crate::VmConfig::default());
    let lc = &vm.threads.throwable_layout_cache;
    assert!(lc.trim_is_a_memo_enabled());
    assert!(lc.walk_scoped_lookups_enabled());
    assert!(lc.fused_capture_enabled());
    assert!(lc.bounded_walk_enabled());
    assert!(lc.fused_rewritten_enabled());
}

#[test]
fn walk_scoped_lookups_retains_alternating_two_way_return_addresses() {
    let mut wl = WalkLookups::walk_scoped();
    let a = 0x1000_0040usize;
    let b = 0x1000_0080usize;
    let first_a = wl.code_range(a);
    let first_b = wl.code_range(b);
    assert_eq!(wl.code_range(a), first_a);
    assert_eq!(wl.code_range(b), first_b);
    assert_eq!(wl.last, Some((b, first_b)));
    assert_eq!(wl.prev, Some((a, first_a)));
}
