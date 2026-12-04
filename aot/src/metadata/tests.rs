// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn reads_both_formats_with_conditions_and_parameter_types() {
    let modern = parse(
        r#"{"reflection": [
            {"condition": {"typeReached": "a.Main"}, "type": "a.B$C",
             "allDeclaredFields": true,
             "methods": [{"name": "<init>", "parameterTypes": ["int", "java.lang.String[]"]},
                         {"name": "run"}],
             "fields": [{"name": "x"}]},
            {"type": {"proxy": ["a.I"]}}
        ], "resources": []}"#,
    )
    .unwrap();
    assert_eq!(
        modern,
        vec![Registration {
            condition: Some("a/Main".into()),
            class: "a/B$C".into(),
            all_declared_fields: true,
            fields: vec!["x".into()],
            methods: vec![
                (
                    "<init>".into(),
                    Some(vec!["I".into(), "[Ljava/lang/String;".into()])
                ),
                ("run".into(), None),
            ],
            listed: true,
            ..Registration::default()
        }]
    );
    let legacy = parse(
        r#"[{"name": "a.D", "condition": {"typeReachable": "a.E"}, "allPublicMethods": true}]"#,
    )
    .unwrap();
    assert_eq!(legacy[0].class, "a/D");
    assert_eq!(legacy[0].condition.as_deref(), Some("a/E"));
    assert!(legacy[0].all_public_methods);
    assert!(parse("{}").unwrap().is_empty());
    assert!(parse("[1").is_err());
}

#[test]
fn finds_metadata_under_meta_inf_native_image() {
    let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let regs = read_classpath(&[fixtures]).unwrap().reflection;
    assert!(regs
        .iter()
        .any(|r| r.class == "Reflect$Point" && r.condition.as_deref() == Some("Reflect")));
}

#[test]
fn resource_globs_and_legacy_patterns_select_classpath_files() {
    let modern = parse_resources(
        r#"{"resources": [{"condition": {"typeReached": "a.Main"}, "glob": "res/*.txt"},
                          {"glob": "/deep/**"}]}"#,
    )
    .unwrap();
    assert_eq!(modern[0].condition.as_deref(), Some("a/Main"));
    assert!(modern[0].matches("res/a.txt"));
    assert!(!modern[0].matches("res/sub/a.txt"));
    assert!(!modern[0].matches("res/a.txt.bak"));
    assert!(modern[1].matches("deep/x/y.bin"));
    let legacy = parse_resources(
        r#"{"resources": {"includes": [{"pattern": "\\Qconf/app.properties\\E"}, {"pattern": "img/.*\\.png"}]}}"#,
    )
    .unwrap();
    assert!(legacy[0].matches("conf/app.properties"));
    assert!(!legacy[0].matches("conf/appXproperties"));
    assert!(legacy[1].matches("img/a.png"));
    assert!(parse_resources(r#"{"reflection": []}"#).unwrap().is_empty());

    let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let found = classpath_resources(&[fixtures], &modern_res()).unwrap();
    let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["res/data.bin", "res/greeting.txt", "res/nested/deep.txt"]
    );
    assert_eq!(found[0].1, [0, 1, 0x7f, 0x80, 0xfe, 0xff]);
}

fn modern_res() -> Vec<ResourceRule> {
    parse_resources(r#"{"resources": [{"glob": "res/**"}]}"#).unwrap()
}

#[test]
fn proxy_entries_in_both_formats() {
    let modern = parse_proxies(
        r#"{"reflection": [{"type": "a.B"},
            {"condition": {"typeReached": "a.Main"}, "type": {"proxy": ["a.I", "a.J"]}}]}"#,
    )
    .unwrap();
    assert_eq!(
        modern,
        [ProxyRule {
            condition: Some("a/Main".into()),
            interfaces: vec!["a/I".into(), "a/J".into()],
        }]
    );
    let legacy = parse_proxies(r#"[{"interfaces": ["a.K"]}, ["a.L", "a.M"]]"#).unwrap();
    assert_eq!(legacy[0].interfaces, ["a/K"]);
    assert_eq!(legacy[1].interfaces, ["a/L", "a/M"]);
}

#[test]
fn listed_members_and_bundles_are_read() {
    let r = parse(r#"[{"name": "a.B", "queryAllPublicMethods": true}]"#).unwrap();
    assert!(r[0].query_public_methods && r[0].only_queries());
    let text = r#"{"resources": [{"bundle": "a.Text"}], "bundles": [{"name": "b.Text"}]}"#;
    let rules = parse_resources(text).unwrap();
    let matches = |name: &str| rules.iter().any(|r| r.matches(name));
    assert!(matches("a/Text.properties") && matches("b/Text_de_CH.properties"));
    assert!(!matches("a/Texts.properties") && !matches("a/Text/x.properties"));
}
