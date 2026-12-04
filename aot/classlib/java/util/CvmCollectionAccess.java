// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

import java.util.function.Function;
import java.util.function.IntFunction;
import jdk.internal.access.JavaUtilCollectionAccess;

// Native-image substitute (aot/src/classlib.rs, METHODS) for
// SharedSecrets.getJavaUtilCollectionAccess: the JDK installs its
// implementation by loading ImmutableCollections$Access through
// Class.forName; images use this one, built at build time, which calls
// ImmutableCollections directly (Stream.toList and friends).
//
// shortcut: no stable collections (stableList, stableMap throw); they come
// with java.lang.StableValue support.
final class CvmCollectionAccess implements JavaUtilCollectionAccess {
    private static final CvmCollectionAccess INSTANCE = new CvmCollectionAccess();

    private CvmCollectionAccess() {
    }

    static JavaUtilCollectionAccess getJavaUtilCollectionAccess() {
        return INSTANCE;
    }

    public <E> List<E> listFromTrustedArray(Object[] array) {
        return ImmutableCollections.listFromTrustedArray(array);
    }

    public <E> List<E> listFromTrustedArrayNullsAllowed(Object[] array) {
        return ImmutableCollections.listFromTrustedArrayNullsAllowed(array);
    }

    public <E> List<E> stableList(int size, IntFunction<? extends E> mapper) {
        throw new UnsupportedOperationException("stable collections are not supported in a native image");
    }

    public <K, V> Map<K, V> stableMap(Set<K> keys, Function<? super K, ? extends V> mapper) {
        throw new UnsupportedOperationException("stable collections are not supported in a native image");
    }
}
