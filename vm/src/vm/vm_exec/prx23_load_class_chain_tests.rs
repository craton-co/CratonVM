use super::*;

fn link(is_class_loader: bool, declares: bool, application_bytes: bool) -> LoadClassLink {
    LoadClassLink {
        is_class_loader,
        declares,
        application_bytes,
    }
}

/// `B extends A extends ClassLoader`, A (application bytes) overrides:
/// B must not take the base native.
#[test]
fn prx23_a_superclass_override_defeats_the_base_native() {
    let chain = [
        link(false, false, true),
        link(false, true, true),
        link(true, false, false),
    ];
    assert!(!load_class_uses_base_native(chain));
}

/// The historical rules stay: the receiver's own declaration wins whatever
/// its origin, and a plain subclass of `ClassLoader` or a bare
/// `ClassLoader` receiver uses the base native.
#[test]
fn prx23_the_historical_rules_are_unchanged() {
    assert!(!load_class_uses_base_native([
        link(false, true, false),
        link(true, false, false)
    ]));
    assert!(load_class_uses_base_native([
        link(false, false, true),
        link(true, false, false)
    ]));
    assert!(load_class_uses_base_native([link(true, true, false)]));
    assert!(!load_class_uses_base_native(
        std::iter::empty::<LoadClassLink>()
    ));
}

/// A JDK (non-application) superclass that declares the method, and
/// anything above `ClassLoader`, do not count.
#[test]
fn prx23_a_jdk_declarer_and_classes_above_the_root_are_ignored() {
    assert!(load_class_uses_base_native([
        link(false, false, true),
        link(false, true, false),
        link(true, false, false),
    ]));
    assert!(load_class_uses_base_native([
        link(false, false, true),
        link(true, false, false),
        link(false, true, true),
    ]));
}

#[test]
fn prx23_load_class_base_native_memo_hits_and_invalidates_on_redefinition() {
    use crate::runtime::native_callee_memo::{
        fill_load_class_uses_base_native, load_class_base_stamp, lookup_load_class_uses_base_native,
    };

    let vm1 = crate::vm::Vm::new(crate::config::VmConfig::default());
    let vm2 = crate::vm::Vm::new(crate::config::VmConfig::default());
    let cid = cratonvm_classloading::ClassId::new(42);

    assert_eq!(lookup_load_class_uses_base_native(&vm1.shared, cid), None);
    let stamp = load_class_base_stamp(&vm1.shared);
    fill_load_class_uses_base_native(&vm1.shared, cid, stamp, true);
    assert_eq!(
        lookup_load_class_uses_base_native(&vm1.shared, cid),
        Some(true)
    );
    // Different VM identity must not redeem vm1's entry.
    assert_eq!(lookup_load_class_uses_base_native(&vm2.shared, cid), None);

    // A class redefinition invalidates the entry and rejects stale-stamp fills.
    cratonvm_classloading::bump_class_redefinition_count_of(cid);
    assert_eq!(lookup_load_class_uses_base_native(&vm1.shared, cid), None);
    fill_load_class_uses_base_native(&vm1.shared, cid, stamp, true);
    assert_eq!(lookup_load_class_uses_base_native(&vm1.shared, cid), None);
}
