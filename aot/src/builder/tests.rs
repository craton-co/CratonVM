// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use crate::world::find_jdk;
use crate::world::Body;

fn fixtures() -> Vec<PathBuf> {
    vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")]
}

/// Reachable application methods (the class library and the parts of
/// java.base it uses are in every image).
fn java_names(c: &Compiled) -> Vec<String> {
    c.world
        .bodies
        .iter()
        .filter_map(|b| match b {
            Body::Java((class, n, _)) if !c.world.is_classlib(class) && !c.world.is_jdk(class) => {
                Some(n.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn reachability_follows_invokestatic_from_main() {
    let c = compile_world(fixtures(), "Arith", &[]).unwrap();
    assert_eq!(c.world.bodies[0], Body::Entry);
    let mut names = java_names(&c);
    names.sort_unstable();
    assert_eq!(names, ["factorial", "fib", "gcd", "isPrime", "main", "mix"]);
    assert_eq!(c.bodies.len(), c.world.bodies.len());
    assert!(c.bodies.iter().all(|b| !b.code.is_empty()));
}

#[test]
fn string_constants_become_heap_string_objects() {
    let c = compile_world(fixtures(), "Hello", &[]).unwrap();
    let obj = cratonvm_substrate::layout::byte_array_object(b"Hello, World!");
    assert!(c.heap.ro.windows(obj.len()).any(|w| w == obj));
    let image = image_object(&c, CompatibilityMode::JdkOnly).unwrap();
    assert!(image.starts_with(b"\x7fELF"));
}

#[test]
fn division_sites_carry_their_hotspot_frame() {
    let c = compile_world(fixtures(), "DivZero", &[]).unwrap();
    let main = c.bodies.iter().flat_map(|b| &b.safepoints);
    assert!(main.flat_map(|p| &p.lines).any(|l| l.line == 5));
    for part in ["DivZero", "main", "DivZero.java"] {
        let text = cratonvm_substrate::layout::byte_array_object(part.as_bytes());
        assert!(c.heap.ro.windows(text.len()).any(|w| w == text), "{part}");
    }
}

#[test]
fn npe_messages_are_built_from_operand_provenance() {
    let c = compile_world(fixtures(), "NpeField", &[]).unwrap();
    let msg = b"Cannot read field \"x\" because \"a.next\" is null";
    assert!(c.heap.ro.windows(msg.len()).any(|w| w == msg));
    let c = compile_world(fixtures(), "NpeCall", &[]).unwrap();
    let msg = b"Cannot invoke \"NpeCall.get(int, String)\" because the return value of \"NpeCall.make()\" is null";
    assert!(c.heap.ro.windows(msg.len()).any(|w| w == msg));
}

#[test]
fn virtual_calls_reach_only_instantiated_overrides() {
    let c = compile_world(fixtures(), "Shapes", &[]).unwrap();
    let names = java_names(&c);
    for m in ["area", "describe", "name", "<clinit>", "triple"] {
        assert!(names.iter().any(|n| n == m), "{m} missing from {names:?}");
    }
    assert!(c.world.bodies.iter().any(|b| matches!(b, Body::Lambda(_))));
    assert!(c
        .world
        .bodies
        .iter()
        .any(|b| matches!(b, Body::ClassInit(_))));
}

#[test]
fn unsupported_constructs_stop_the_build_with_a_reason() {
    let e = compile_world(fixtures(), "NoSuchMain", &[]).err().unwrap();
    assert_eq!(e.reason, "Could not find or load main class NoSuchMain");
}

#[test]
fn build_time_classes_lose_their_init_checks_and_run_time_ones_keep_one_per_block() {
    let c = compile_world(fixtures(), "Init", &[]).unwrap();
    let main = c
        .world
        .id(&Body::Java((
            "Init".into(),
            "main".into(),
            "([Ljava/lang/String;)V".into(),
        )))
        .unwrap();
    let guards = |class: &str| {
        let (id, _) = c.world.class_id(class).unwrap();
        c.bodies[main.0 as usize]
            .relocs
            .iter()
            .filter(|r| r.target == RelocTarget::ClinitGuard(cratonvm_types::ClassId::new(id)))
            .count()
    };
    // Table and Chain were initialized while building; `Noisy.X` is read
    // twice in one block but checked once.
    assert_eq!(guards("Init$Table"), 0);
    assert_eq!(guards("Init$Chain"), 0);
    assert_eq!(guards("Init$Noisy"), 1);
    assert_eq!(guards("Init$Reader"), 1);
    // The entry no longer initializes the (build-time) main class.
    assert!(!c.world.needs_init("Init"));
}

#[test]
fn exception_tables_lower_to_handlers_and_call_sites_carry_frames() {
    let c = compile_world(fixtures(), "Exc", &[]).unwrap_or_else(|e| panic!("{e}"));
    let body = |class: &str, name: &str, desc: &str| {
        let id = c
            .world
            .id(&Body::Java((class.into(), name.into(), desc.into())))
            .unwrap();
        &c.bodies[id.0 as usize]
    };
    let kind = body("Exc", "kind", "(Ljava/lang/Throwable;)Ljava/lang/String;");
    // Five catch clauses, in source order, most specific first.
    assert_eq!(kind.handlers.len(), 5);
    let (arith, _) = c.world.class_id("java/lang/ArithmeticException").unwrap();
    assert_eq!(kind.handlers[0].class, arith);
    let (throwable, span) = c.world.class_id("java/lang/Throwable").unwrap();
    assert_eq!(
        (kind.handlers[4].class, kind.handlers[4].span),
        (throwable, span)
    );
    // Application frames are named; class-library frames are omitted.
    let depth = body("Exc", "depth", "(I)I");
    assert!(depth.safepoints.iter().all(|p| !p.lines.is_empty()));
    let npe = body(
        "java/lang/NullPointerException",
        "cvmThrow",
        "(Ljava/lang/String;)V",
    );
    assert!(npe.safepoints.iter().all(|p| p.lines.is_empty()));
    // The entry catches everything.
    assert_eq!(c.bodies[0].handlers[0].span, u32::MAX);
}

#[test]
fn jdk_calls_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Jdk", &[]).unwrap_or_else(|e| panic!("{e}"));
    for class in [
        "java/lang/Math",
        "java/util/Arrays",
        "java/util/Objects",
        "java/lang/Runnable",
    ] {
        assert!(c.world.is_jdk(class), "{class} not loaded from java.base");
    }
    // Substituted and modeled classes never come from the JDK.
    assert!(!c.world.is_jdk("java/lang/System"));
    // The JDK's own String, at the substrate's fixed id.
    assert!(c.world.is_jdk("java/lang/String"));
    assert_eq!(
        c.world.class_id("java/lang/String"),
        Some((cratonvm_substrate::layout::STRING_ID, 1))
    );
    // Static calls into java.base do not initialize the JDK class (its
    // first static field access does); application classes keep JVMS 5.5.
    assert!(!c.world.static_call_inits("java/lang/Integer"));
    assert!(c.world.static_call_inits("Jdk"));
    // Without a JDK the same program stops at its first java.base call.
    let e = compile_world_with(fixtures(), None, "Jdk", &[])
        .err()
        .unwrap();
    assert!(e.to_string().contains("java.base"), "{e}");
}

#[test]
fn string_code_compiles_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Strs", &[]).unwrap_or_else(|e| panic!("{e}"));
    for class in [
        "java/lang/StringBuilder",
        "java/lang/StringLatin1",
        "jdk/internal/util/DecimalDigits",
    ] {
        assert!(c.world.is_jdk(class), "{class} not loaded from java.base");
    }
    // Substituted String.format and Preconditions.outOfBounds keep the
    // formatter machinery out of the image.
    for class in [
        "java/util/Formatter",
        "java/util/ImmutableCollections",
        "java/util/Locale",
    ] {
        assert!(c.world.class(class).is_none(), "{class} reached");
    }
    // Strings, StringBuilder and the boxing cache start initialized.
    for class in [
        "java/lang/String",
        "java/lang/StringBuilder",
        "java/lang/Integer$IntegerCache",
    ] {
        assert!(
            c.snapshot.initialized.contains(class),
            "{class} not built at build time"
        );
    }
}

#[test]
fn floating_point_compiles_and_formats_through_the_jdk() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Floats", &[]).unwrap_or_else(|e| panic!("{e}"));
    // Printing and concatenation format through the JDK's own code.
    for class in [
        "jdk/internal/math/DoubleToDecimal",
        "jdk/internal/math/FloatToDecimal",
    ] {
        assert!(c.world.is_jdk(class), "{class} not loaded from java.base");
    }
}

#[test]
fn collections_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Colls", &[]).unwrap_or_else(|e| panic!("{e}"));
    for class in [
        "java/util/ArrayList",
        "java/util/HashMap",
        "java/util/TreeMap",
    ] {
        assert!(c.world.is_jdk(class), "{class} not loaded from java.base");
    }
}

#[test]
fn regular_expressions_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Regex", &[]).unwrap_or_else(|e| panic!("{e}"));
    assert!(c.world.is_jdk("java/util/regex/Pattern"));
    // Instance and static substitutes keep Unicode normalization and the
    // ICU data out of every image that uses a regex.
    for class in ["java/text/Normalizer", "jdk/internal/icu/text/UnicodeSet"] {
        assert!(c.world.class(class).is_none(), "{class} reached");
    }
    let named = Body::Java((
        "java/util/regex/CvmPattern".into(),
        "N".into(),
        "(Ljava/lang/Object;)I".into(),
    ));
    assert!(
        c.world.bodies.contains(&named),
        "instance substitute not used"
    );
}

#[test]
fn enums_and_locales_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c =
        compile_world_with(fixtures(), Some(&jdk), "Enums", &[]).unwrap_or_else(|e| panic!("{e}"));
    assert!(c.world.is_jdk("java/util/Locale"));
}

#[test]
fn reference_arrays_get_their_own_classes() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "ArrayTypes", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    let w = &c.world;
    let strings = w
        .array_id("[Ljava/lang/String;")
        .expect("String[] has a class");
    let grid = w
        .array_id("[[Ljava/lang/String;")
        .expect("String[][] has a class");
    assert_ne!(strings, grid);
    assert!(w.is_ref_array_id(strings) && w.is_ref_array_id(grid));
    // Covariance: String[] is an Object[] and a CharSequence[], not an
    // Integer[]; int[] is no Object[]; arrays are Cloneable.
    assert!(w.type_assignable("[Ljava/lang/String;", "[Ljava/lang/Object;"));
    assert!(w.type_assignable("[Ljava/lang/String;", "[Ljava/lang/CharSequence;"));
    assert!(!w.type_assignable("[Ljava/lang/String;", "[Ljava/lang/Integer;"));
    assert!(!w.type_assignable("[I", "[Ljava/lang/Object;"));
    assert!(w.type_assignable("[[I", "[Ljava/lang/Object;"));
    assert!(w.type_assignable("[I", "java/lang/Cloneable"));
    assert!(w.bodies.contains(&Body::StoreCheck));
}

#[test]
fn streams_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Streams", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(c.world.is_jdk("java/util/stream/ReferencePipeline"));
    // Streams run sequentially: the parallel paths are cut, so fork/join
    // and the platform logger stay out of the image.
    for class in [
        "java/util/concurrent/ForkJoinPool",
        "sun/util/logging/PlatformLogger",
    ] {
        assert!(c.world.class(class).is_none(), "{class} reached");
    }
    let cut = c
        .world
        .bodies
        .iter()
        .any(|b| matches!(b, Body::Cut((_, n, _)) if n == "evaluateParallel"));
    assert!(cut, "no cut parallel evaluation in the image");
}

#[test]
fn threads_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Threads", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(c.world.is_jdk("java/util/concurrent/locks/ReentrantLock"));
}

#[test]
fn reflect_compiles_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Reflect", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    let r = &c.world.reflection;
    assert!(r.classes.contains(&"Reflect$Point".to_string()));
    assert!(r
        .members
        .iter()
        .any(|m| m.class == "Reflect$Point" && m.name == "sum"));
    assert!(c.world.bodies.contains(&Body::Reflect));
    // Comparator.comparing's lambda is serializable (FLAG_SERIALIZABLE).
    assert!(c
        .world
        .lambdas
        .iter()
        .any(|l| l.interface == "java/util/Comparator"
            && l.markers.iter().any(|m| m == "java/io/Serializable")));
}

#[test]
fn reflection_registrations_wait_for_their_condition() {
    // The fixtures' metadata registers Reflect$Point when Reflect is reached.
    let w =
        crate::world::World::analyze(fixtures(), None, "Hello").unwrap_or_else(|e| panic!("{e}"));
    assert!(w.reflection.classes.is_empty());
    assert!(!w.bodies.contains(&Body::Reflect));
}

#[test]
fn method_handles_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Handles", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    // Every invokeExact/invoke site goes through MethodHandle.cvmInvoke.
    let (o, n, d) = crate::classlib::POLYMORPHIC_INVOKE;
    assert!(c
        .world
        .bodies
        .contains(&Body::Java((o.into(), n.into(), d.into()))));
    assert!(c
        .world
        .reflection
        .types
        .iter()
        .any(|t| t == "LHandles$Point;"));
}

#[test]
fn resources_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Resources", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    let names: Vec<&str> = c
        .world
        .reflection
        .resources
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(
        names,
        ["res/data.bin", "res/greeting.txt", "res/nested/deep.txt"]
    );
}

#[test]
fn resource_rules_wait_for_their_condition() {
    let w =
        crate::world::World::analyze(fixtures(), None, "Hello").unwrap_or_else(|e| panic!("{e}"));
    assert!(w.reflection.resources.is_empty());
}

#[test]
fn proxies_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Proxies", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    let names: Vec<&str> = c
        .world
        .reflection
        .proxies
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, ["jdk/proxy1/$Proxy0", "jdk/proxy1/$Proxy1"]);
    assert!(c.world.instantiated.contains("jdk/proxy1/$Proxy0"));
}

#[test]
fn virtual_threads_compile_from_java_base_bytecode() {
    let Some(jdk) = find_jdk(None) else {
        eprintln!("no JDK found; skipping");
        return;
    };
    let c = compile_world_with(fixtures(), Some(&jdk), "Virtual", &[])
        .unwrap_or_else(|e| panic!("{e}"));
    // The per-task executor is the image's own, without thread containers.
    assert!(c
        .world
        .class("java/util/concurrent/ThreadPerTaskExecutor")
        .is_none());
    assert!(c.world.bodies.iter().any(|b| matches!(b,
        Body::Java((c, n, _)) if c == "java/lang/CvmThreadBuilder$Virtual" && n == "start")));
}
