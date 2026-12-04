// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;
use cratonvm_reader::attribute::force_decode_all;

#[test]
fn constant_lookups_are_found_with_their_parameters() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/Lookups.class");
    let mut cf = cratonvm_reader::class_reader::read_class(&std::fs::read(path).unwrap()).unwrap();
    for m in &mut cf.methods {
        force_decode_all(&mut m.attributes, &cf.constant_pool).unwrap();
    }
    let main = cf.find_method("main", "([Ljava/lang/String;)V").unwrap();
    let found = lookups(&cf, &main.code().unwrap().code);
    let method = |class: &str, name: &str, parameters: &[&str], inherited| Lookup {
        class: class.into(),
        member: Some((
            name.into(),
            parameters.iter().map(|p| p.to_string()).collect(),
            inherited,
        )),
    };
    for wanted in [
        method(
            "java/lang/StringBuilder",
            "insert",
            &["I", "Ljava/lang/String;"],
            true,
        ),
        method("java/util/ArrayList", "<init>", &["I"], false),
        Lookup {
            class: "java/util/LinkedList".into(),
            member: None,
        },
        method("java/util/LinkedList", "size", &[], true),
    ] {
        assert!(found.contains(&wanted), "{wanted:?} not in {found:?}");
    }
}
