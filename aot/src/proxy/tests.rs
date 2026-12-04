// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

#[test]
fn generated_proxy_classes_parse_with_the_jdk_shape() {
    let methods = vec![
        ProxyMethod {
            name: "hashCode".into(),
            desc: "()I".into(),
            member: 0,
            exceptions: vec![],
        },
        ProxyMethod {
            name: "sum".into(),
            desc: "(IJLjava/lang/String;)J".into(),
            member: 3,
            exceptions: vec!["java/io/IOException".into()],
        },
        ProxyMethod {
            name: "run".into(),
            desc: "()V".into(),
            member: 4,
            exceptions: vec![],
        },
    ];
    let bytes = class_bytes(
        "jdk/proxy1/$Proxy0",
        &["a/I".into(), "a/J".into()],
        &methods,
    )
    .unwrap();
    let mut cf = cratonvm_reader::read_class(&bytes).unwrap();
    for m in &mut cf.methods {
        cratonvm_reader::force_decode_all(&mut m.attributes, &cf.constant_pool).unwrap();
    }
    assert_eq!(&*cf.this_class, "jdk/proxy1/$Proxy0");
    assert_eq!(cf.super_class.as_deref(), Some("java/lang/reflect/Proxy"));
    let ifaces: Vec<&str> = cf.interfaces.iter().map(|i| &**i).collect();
    assert_eq!(ifaces, ["a/I", "a/J"]);
    assert_eq!(cf.fields.len(), 3);
    let names: Vec<String> = cf
        .methods
        .iter()
        .map(|m| format!("{}{}", m.name, m.descriptor))
        .collect();
    assert_eq!(
        names,
        [
            "<init>(Ljava/lang/reflect/InvocationHandler;)V",
            "<clinit>()V",
            "hashCode()I",
            "sum(IJLjava/lang/String;)J",
            "run()V"
        ]
    );
}
