// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[test]
fn signatures_name_their_classes() {
    let names = |s| {
        super::named_classes(s)
            .into_iter()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(
        names("Ljava/util/Map<Ljava/lang/String;[La/B<TT;>.C;>;"),
        "a/B a/B$C java/lang/String java/util/Map"
    );
    assert_eq!(
        names("<LABEL:Ljava/lang/Object;T::La/I;>La/S<+TT;*>;La/J;"),
        "a/I a/J a/S java/lang/Object"
    );
    assert_eq!(
        names("<X:Ljava/lang/Object;>(TX;I)TX;^La/E;"),
        "a/E java/lang/Object"
    );
}
