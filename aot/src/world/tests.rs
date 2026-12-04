// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

fn world(main: &str) -> World {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    World::analyze(vec![fixtures], None, main).unwrap()
}

#[test]
fn class_ids_nest_subclasses_inside_their_superclass_range() {
    let w = world("Shapes");
    let (base, span) = w.class_id("Shapes$Base").unwrap();
    for sub in ["Shapes$Rect", "Shapes$Square", "Shapes$Tri"] {
        let (id, _) = w.class_id(sub).unwrap();
        assert!(
            base < id && id < base + span,
            "{sub} {id} outside {base}+{span}"
        );
    }
    let (node, _) = w.class_id("Shapes$Node").unwrap();
    assert!(!(base..base + span).contains(&node));
    assert_eq!(w.class_names[base as usize], "Shapes$Base");
}

#[test]
fn layouts_put_superclass_fields_first() {
    let w = world("Shapes");
    let (id_off, _) = w.field("Shapes$Square", "id").unwrap();
    let (w_off, kind) = w.field("Shapes$Square", "w").unwrap();
    assert_eq!(id_off, HEADER_BYTES);
    assert_eq!(w_off, HEADER_BYTES + 8);
    assert_eq!(kind, Kind::Int);
    assert_eq!(w.instance_size("Shapes$Square"), HEADER_BYTES + 24);
}

#[test]
fn dispatch_tables_select_per_instantiated_receiver() {
    let w = world("Shapes");
    let mut pairs: Vec<(String, String)> = w
        .receivers("Shapes$Shape", "name", "()Ljava/lang/String;")
        .into_iter()
        .map(|r| match r.unwrap() {
            (c, Body::Java((decl, _, _))) => (c, decl),
            (c, other) => (c, format!("{other:?}")),
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        [
            ("Shapes$Rect".to_string(), "Shapes$Rect".to_string()),
            ("Shapes$Square".to_string(), "Shapes$Square".to_string()),
            ("Shapes$Tri".to_string(), "Shapes$Base".to_string()),
        ]
    );
}

#[test]
fn class_init_follows_static_initializers_up_the_chain() {
    let w = world("Shapes");
    assert!(w.needs_init("Shapes$Square"));
    assert!(w.needs_init("Shapes$Tri")); // through Base
    assert!(!w.needs_init("Shapes$Node"));
}

#[test]
fn reach_paths_lead_back_to_main() {
    let w = world("Shapes");
    let area = w
        .bodies
        .iter()
        .find(|b| matches!(b, Body::Java((c, n, _)) if c == "Shapes$Tri" && n == "area"))
        .cloned()
        .expect("Tri.area reached");
    let path = w.reach_path(&area);
    assert!(path[0].contains("Tri"), "{path:?}");
    // Reached through dispatch of the virtual call site that names it.
    assert!(path[1].starts_with("virtual call"), "{path:?}");
    assert!(path[2].contains("main"), "{path:?}");
    let main = Body::Java((
        "Shapes".into(),
        "main".into(),
        "([Ljava/lang/String;)V".into(),
    ));
    assert_eq!(w.reach_path(&main).len(), 1);
}

#[test]
fn lambda_adaptations_box_and_unbox_as_the_metafactory_does() {
    // BiFunction<Integer, Integer, Integer> f = Integer::sum;
    let sum = Lambda {
        class: "L".into(),
        interface: "java/util/function/BiFunction".into(),
        sam_name: "apply".into(),
        sam_desc: "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;".into(),
        captured: vec![],
        impl_kind: 6,
        impl_ref: ("java/lang/Integer".into(), "sum".into(), "(II)I".into()),
        markers: vec![],
        bridges: vec![],
    };
    let unbox = Some(Adapt::Unbox((
        "java/lang/Integer".into(),
        "intValue".into(),
        "()I".into(),
    )));
    let boxed = Some(Adapt::Box((
        "java/lang/Integer".into(),
        "valueOf".into(),
        "(I)Ljava/lang/Integer;".into(),
    )));
    assert_eq!(sum.adaptations(), Ok((vec![unbox.clone(), unbox], boxed)));
    // Comparator<String> c = String::compareTo: receiver from the first
    // argument, no conversion.
    let cmp = Lambda {
        sam_desc: "(Ljava/lang/Object;Ljava/lang/Object;)I".into(),
        impl_kind: 5,
        impl_ref: (
            "java/lang/String".into(),
            "compareTo".into(),
            "(Ljava/lang/String;)I".into(),
        ),
        ..sum
    };
    assert_eq!(cmp.adaptations(), Ok((vec![None, None], None)));
}
