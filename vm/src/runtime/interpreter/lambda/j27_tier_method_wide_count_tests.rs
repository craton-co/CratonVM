use super::{bytecode_callee_tier_up_threshold, method_wide_sync};

#[test]
fn synchronized_compiled_callee_uses_fast_boot_warmup_unless_overridden() {
    assert_eq!(bytecode_callee_tier_up_threshold(2_000, true, false, false), 500);
    assert_eq!(bytecode_callee_tier_up_threshold(500, true, false, false), 500);
    assert_eq!(bytecode_callee_tier_up_threshold(2_000, true, false, true), 2_000);
    assert_eq!(bytecode_callee_tier_up_threshold(2_000, false, false, false), 2_000);
    assert_eq!(bytecode_callee_tier_up_threshold(2_000, true, true, false), 2_000);
}

/// The short-loop page's shape: 300 interpreted calls plus credit put the
/// method at 320 when its caller compiles; the template site's own count
/// is 16. The site takes 320, and a later sync that reaches 500 is a
/// crossing even though no exact stride point was hit.
#[test]
fn j27_a_template_site_takes_the_method_count_and_reports_the_crossing() {
    assert_eq!(method_wide_sync(16, 320, 500), (320, false));
    assert_eq!(method_wide_sync(336, 512, 500), (512, true));
    // Never backwards, and no crossing without a move.
    assert_eq!(method_wide_sync(600, 520, 500), (600, false));
    assert_eq!(method_wide_sync(500, 500, 500), (500, false));
    // Past the threshold a jump over a retry stride point (564) is a crossing
    // too; one that stays between two points is not.
    assert_eq!(method_wide_sync(520, 700, 500), (700, true));
    assert_eq!(method_wide_sync(565, 600, 500), (600, false));
}

/// The phase lock: the sync bumps the site by one every 16 calls, so it never
/// sits on an offer point (32 + 64k, all multiples of 16). Each step over one
/// must report the crossing, or the callee is never offered.
#[test]
fn a_sync_that_steps_over_an_offer_point_reports_it() {
    assert_eq!(method_wide_sync(31, 33, 32), (33, true));
    assert_eq!(method_wide_sync(95, 97, 32), (97, true));
    assert_eq!(method_wide_sync(79, 81, 32), (81, false));
    // Landing exactly on a point is `should_offer_tier_up`'s, and reported too.
    assert_eq!(method_wide_sync(90, 96, 32), (96, true));
    // The synced call's own count on a point (32 -> 33) is replaced, so it is
    // reported here or never.
    assert_eq!(method_wide_sync(32, 33, 32), (33, true));
    assert_eq!(method_wide_sync(96, 97, 32), (97, true));
}
