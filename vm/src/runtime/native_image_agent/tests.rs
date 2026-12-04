use super::*;

#[test]
fn records_each_use_once_and_writes_the_build_image_format() {
    let mut r = Recorder::default();
    assert!(r.record(Event::Type("a.B".into())));
    assert!(!r.record(Event::Type("a.B".into())));
    assert!(r.record(Event::All("a.B".into(), "allDeclaredMethods")));
    assert!(r.record(Event::Method(
        "a.B".into(),
        "m".into(),
        Some(vec!["int".into(), "java.lang.String[]".into()])
    )));
    assert!(r.record(Event::Method("a.C".into(), "<init>".into(), None)));
    assert!(r.record(Event::Field("a.C".into(), "f".into())));
    assert!(!r.record(Event::Field("a.C".into(), "f".into())));
    assert!(r.record(Event::Proxy(vec!["a.I".into(), "a.J".into()])));
    assert!(r.record(Event::Resource("res/x.txt".into())));
    let doc: serde_json::Value = serde_json::from_str(&r.to_json()).unwrap();
    assert_eq!(
        doc,
        serde_json::json!({
            "reflection": [
                {"type": "a.B", "allDeclaredMethods": true,
                 "methods": [{"name": "m", "parameterTypes": ["int", "java.lang.String[]"]}]},
                {"type": "a.C", "methods": [{"name": "<init>"}], "fields": [{"name": "f"}]},
                {"type": {"proxy": ["a.I", "a.J"]}}
            ],
            "resources": [{"glob": "res/x.txt"}]
        })
    );
}

#[test]
fn only_the_applications_requests_count() {
    let class = hook(
        "java/lang/Class",
        "forName",
        "(Ljava/lang/String;)Ljava/lang/Class;",
    )
    .unwrap();
    assert_eq!(class.0, Hook::ForName);
    // Callers innermost first.
    assert!(asked_by_application(["app/Main"].into_iter(), class.1));
    assert!(!asked_by_application(
        ["java/util/ServiceLoader", "app/Main"].into_iter(),
        class.1
    ));
    assert!(!asked_by_application(std::iter::empty(), class.1));
    let loader = hook(
        "java/lang/ClassLoader",
        "getResource",
        "(Ljava/lang/String;)Ljava/net/URL;",
    )
    .unwrap();
    // Class.getResourceAsStream forwards to the loader for the application.
    assert!(asked_by_application(
        [
            "java/lang/ClassLoader",
            "jdk/internal/loader/BuiltinClassLoader",
            "java/lang/Class",
            "app/Main"
        ]
        .into_iter(),
        loader.1
    ));
    assert!(hook("java/lang/Class", "getName", "()Ljava/lang/String;").is_none());
}

#[test]
fn class_names_in_source_form() {
    assert_eq!(java_name("a/b/C$D"), "a.b.C$D");
    assert_eq!(java_name("[Ljava/lang/String;"), "java.lang.String[]");
    assert_eq!(java_name("[[I"), "int[][]");
}

#[test]
fn proxies_keep_their_first_use_order() {
    let mut r = Recorder::default();
    assert!(r.record(Event::Proxy(vec!["b.I".into()])));
    assert!(r.record(Event::Proxy(vec!["a.I".into()])));
    assert!(!r.record(Event::Proxy(vec!["b.I".into()])));
    let doc: serde_json::Value = serde_json::from_str(&r.to_json()).unwrap();
    assert_eq!(doc["reflection"][0]["type"]["proxy"][0], "b.I");
    assert_eq!(doc["reflection"][1]["type"]["proxy"][0], "a.I");
    assert_eq!(
        hook(
            "java/lang/ClassLoader",
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;"
        )
        .map(|h| h.0),
        Some(Hook::LoadClass)
    );
}
