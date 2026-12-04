//! Unit tests for MIC declaring-class compile deduplication and warmup gating.
use super::j27_disprows_dispatch_target_tests::one_method_class;
use super::*;
use cratonvm_classloading::{ClassLoaderId, DefineClassOptions, CLASS_INIT_INITIALIZED};

#[test]
fn mic_compile_target_prefers_declaring_class_when_inherited() {
    let inherited = CachedDispatchTarget {
        class_name: std::rc::Rc::from("p/Sub"),
        cacheable_receiver: true,
        globally_named: true,
        selection_error: false,
        selected_cid: 0,
        declaring_compile: Some((0x20, std::rc::Rc::from("p/Base"))),
        warm_invoc_key: Some(42),
    };
    let (cid, cname) = inherited.mic_compile_target(0x51);
    assert_eq!(cid, 0x20);
    assert_eq!(&*cname, "p/Base");

    let own = CachedDispatchTarget {
        declaring_compile: None,
        ..inherited
    };
    let (own_cid, own_cname) = own.mic_compile_target(0x51);
    assert_eq!(own_cid, 0x51);
    assert_eq!(&*own_cname, "p/Sub");
}

#[test]
fn mic_warm_count_gates_cold_calls_only_under_bg_deferral() {
    let key = Some(99u128);
    assert!(!mic_warm_count_admits(key, true, 0, 0));
    assert!(!mic_warm_count_admits(key, true, 7, 3));
    assert!(mic_warm_count_admits(key, true, MIC_DEFER_MIN_WARM_CALLS, 0));
    assert!(mic_warm_count_admits(key, true, 1, MIC_DEFER_MIN_WARM_CALLS));
    assert!(
        mic_warm_count_admits(key, false, 0, 0),
        "non-deferring mode must admit immediately"
    );
    assert!(
        mic_warm_count_admits(None, true, 0, 0),
        "synchronized/native/special targets without a template key are not warmup-gated"
    );
}

#[test]
fn resolve_mic_declaring_target_deduplicates_subclasses_onto_base() {
    let shared = crate::vm::SharedVm::new(crate::config::VmConfig::default());
    let empty_sub = |name: &str, sup: &str| -> Vec<u8> {
        let mut b = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        b.extend_from_slice(&5u16.to_be_bytes());
        b.push(1);
        b.extend_from_slice(&(name.len() as u16).to_be_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&[7, 0, 1]);
        b.push(1);
        b.extend_from_slice(&(sup.len() as u16).to_be_bytes());
        b.extend_from_slice(sup.as_bytes());
        b.extend_from_slice(&[7, 0, 3]);
        b.extend_from_slice(&0x0021u16.to_be_bytes());
        b.extend_from_slice(&2u16.to_be_bytes());
        b.extend_from_slice(&4u16.to_be_bytes());
        b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        b
    };

    let (base_id, sub_a_id, sub_b_id, sub_override_id, sync_sub_id) = {
        let mut cm = shared.classes.class_manager.write();
        let mut def = |name: &str, bytes: &[u8]| -> ClassId {
            let id = cm
                .define_class_with_options(
                    name,
                    bytes,
                    ClassLoaderId::Application,
                    DefineClassOptions::default(),
                )
                .expect("define");
            cm.class_store()
                .get(id)
                .expect("class")
                .init_state
                .store(CLASS_INIT_INITIALIZED, std::sync::atomic::Ordering::Release);
            id
        };
        let base_id = def("p/DedupBase", &one_method_class("p/DedupBase", "java/lang/Object", 0x0001));
        let sub_override_id = def(
            "p/DedupSubOverride",
            &one_method_class("p/DedupSubOverride", "p/DedupBase", 0x0001),
        );
        let sub_a_id = def("p/DedupEmptyA", &empty_sub("p/DedupEmptyA", "p/DedupBase"));
        let sub_b_id = def("p/DedupEmptyB", &empty_sub("p/DedupEmptyB", "p/DedupBase"));
        let _sync_base_id = def(
            "p/DedupSyncBase",
            &one_method_class("p/DedupSyncBase", "java/lang/Object", 0x0021),
        );
        let sync_sub_id = def(
            "p/DedupSyncSub",
            &empty_sub("p/DedupSyncSub", "p/DedupSyncBase"),
        );
        (base_id, sub_a_id, sub_b_id, sub_override_id, sync_sub_id)
    };

    let info = JitInvokeInfo {
        class_name: "p/DedupBase",
        method_name: "m",
        descriptor: "()I",
        num_jit_args: 1,
        return_type: b'I',
        invoke_kind: 0,
        owner_class_id: base_id.as_u32(),
        declaring_class_id: base_id.as_u32(),
    };
    let sync_info = JitInvokeInfo {
        class_name: "p/DedupSyncBase",
        ..info
    };

    let cm = shared.classes.class_manager.read();
    let (decl_a, warm_a) =
        resolve_mic_declaring_target(&shared, &cm, sub_a_id, false, false, &info);
    let (decl_b, warm_b) =
        resolve_mic_declaring_target(&shared, &cm, sub_b_id, false, false, &info);
    assert_eq!(
        decl_a.as_ref().map(|(id, n)| (*id, &**n)),
        Some((base_id.as_u32(), "p/DedupBase"))
    );
    assert_eq!(decl_a, decl_b, "two inheriting subclasses must share one compile target");
    assert!(warm_a.is_some() && warm_a == warm_b);

    let (decl_override, warm_override) =
        resolve_mic_declaring_target(&shared, &cm, sub_override_id, false, false, &info);
    assert!(
        decl_override.is_none(),
        "an overriding subclass must compile under its own class id"
    );
    assert!(warm_override.is_some() && warm_override != warm_a);

    let (decl_sync, warm_sync) =
        resolve_mic_declaring_target(&shared, &cm, sync_sub_id, false, false, &sync_info);
    assert!(decl_sync.is_none() && warm_sync.is_none());
}
