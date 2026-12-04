use super::{
    ir, ir_cold_instance_self_call_dispatch_enabled, profile, site_unreached_by_branch_profile,
};

/// `findEntry`'s tail: `aload_0; getfield #1; ifne -> 12; aload_0;
/// invokevirtual #2 (the self-call, pc 8); areturn; aconst_null; areturn`.
const TAIL: [u8; 14] = [
    0x2a, // 0: aload_0
    0xb4, 0x00, 0x01, // 1: getfield #1
    0x9a, 0x00, 0x08, // 4: ifne +8 -> 12
    0x2a, // 7: aload_0
    0xb6, 0x00, 0x02, // 8: invokevirtual #2
    0xb0, // 11: areturn
    0x01, // 12: aconst_null
    0xb0, // 13: areturn
];

fn prof(taken: u32, not_taken: u32) -> profile::MethodProfile {
    let mut p = profile::MethodProfile::default();
    p.branches
        .insert(4, profile::BranchCounts { taken, not_taken });
    p
}

#[test]
fn an_arm_the_profile_never_entered_is_unreached() {
    let floor = ir::MIN_OBSERVATIONS_TO_PRUNE;
    let always = prof(floor, 0);
    assert!(site_unreached_by_branch_profile(Some(&always), &TAIL, 14, 8));
    assert!(
        !site_unreached_by_branch_profile(Some(&always), &TAIL, 14, 12),
        "the taken arm is reached"
    );
    assert!(!site_unreached_by_branch_profile(None, &TAIL, 14, 8), "no profile");
    assert!(
        !site_unreached_by_branch_profile(Some(&prof(floor - 1, 0)), &TAIL, 14, 8),
        "under the sample floor"
    );
    assert!(
        !site_unreached_by_branch_profile(Some(&prof(floor, 1)), &TAIL, 14, 8),
        "the arm ran once"
    );
    assert!(
        !site_unreached_by_branch_profile(Some(&always), &TAIL, 14, 40),
        "outside the method's own code"
    );
    // The mirror: a never-taken branch makes its TARGET unreached.
    assert!(site_unreached_by_branch_profile(Some(&prof(0, floor)), &TAIL, 14, 12));
    assert!(!site_unreached_by_branch_profile(Some(&prof(0, floor)), &TAIL, 14, 8));
}

/// The default-recorded evidence: the self-call site never ran while
/// another site of the method ran at least the floor.
#[test]
fn call_site_counts_prove_a_site_cold() {
    use super::COLD_SELF_CALL_MIN_SITE_OBSERVATIONS as FLOOR;
    // `getfield` is no invoke; pretend pc 1 is another invoke site.
    let sites = |own: u32, other: u32| {
        let mut p = profile::MethodProfile::default();
        if own > 0 {
            p.call_sites.insert(8, own);
        }
        p.call_sites.insert(1, other);
        p
    };
    assert!(site_unreached_by_branch_profile(Some(&sites(0, FLOOR)), &TAIL, 14, 8));
    assert!(
        !site_unreached_by_branch_profile(Some(&sites(1, FLOOR)), &TAIL, 14, 8),
        "the self-call ran once: a recursion may be hot"
    );
    assert!(
        !site_unreached_by_branch_profile(Some(&sites(0, FLOOR - 1)), &TAIL, 14, 8),
        "too little evidence"
    );
    assert!(
        !site_unreached_by_branch_profile(
            Some(&profile::MethodProfile::default()),
            &TAIL,
            14,
            8
        ),
        "an empty profile proves nothing"
    );
}

#[test]
fn the_switch_defaults_on_with_a_zero_kill() {
    let key = concat!("CRATON", "VM_JIT_IR_COLD_INSTANCE_SELF_CALL_DISPATCH");
    cratonvm_types::flags::with_thread_overrides(&[(key, None)], || {
        assert!(ir_cold_instance_self_call_dispatch_enabled());
    });
}

#[test]
fn site_unreached_by_branch_profile_counts_receiver_observations() {
    use super::COLD_SELF_CALL_MIN_SITE_OBSERVATIONS as FLOOR;
    let code = [0xb6, 0x00, 0x01, 0xb7, 0x00, 0x02, 0xb1];
    let mut prof = crate::profile::MethodProfile::default();
    let mut recvs = rustc_hash::FxHashMap::default();
    recvs.insert(1, FLOOR);
    prof.receivers.insert(0, recvs);
    assert!(site_unreached_by_branch_profile(
        Some(&prof),
        &code,
        code.len(),
        3,
    ));
}

#[test]
fn multi_arm_switch_call_sites_prove_unentered_self_call_arm_cold() {
    // 6 switch arms at pcs 0, 3, 6, 9, 12, 15 and unreached self-call at pc 18.
    let code = [
        0xb6, 0x00, 0x01, // 0
        0xb6, 0x00, 0x02, // 3
        0xb6, 0x00, 0x03, // 6
        0xb6, 0x00, 0x04, // 9
        0xb6, 0x00, 0x05, // 12
        0xb6, 0x00, 0x06, // 15
        0xb6, 0x00, 0x07, // 18: unreached self-call
        0xb1,             // 21: return
    ];
    let mut prof = crate::profile::MethodProfile::default();
    for pc in [0usize, 3, 6, 9, 12, 15] {
        prof.call_sites.insert(pc, 34);
    }
    assert!(
        site_unreached_by_branch_profile(Some(&prof), &code, code.len(), 18),
        "6 active arms totaling 204 >= 160 with max 34 >= 16 prove pc=18 cold at c1_threshold=200"
    );
    prof.call_sites.insert(18, 1);
    assert!(
        !site_unreached_by_branch_profile(Some(&prof), &code, code.len(), 18),
        "running once disqualifies cold-self-call admission"
    );
    let mut sparse = crate::profile::MethodProfile::default();
    sparse.call_sites.insert(0, 60);
    sparse.call_sites.insert(3, 60);
    assert!(
        !site_unreached_by_branch_profile(Some(&sparse), &code, code.len(), 18),
        "total 120 < 160 stays conservative"
    );
}
