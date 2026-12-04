// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.util;

import java.util.AbstractSet;
import java.util.HashMap;
import java.util.Iterator;
import java.util.Map;
import java.util.function.Supplier;
import java.util.function.UnaryOperator;

// Native-image substitute (aot/src/classlib.rs): the JDK's interning set
// (BaseLocale, MethodType, ...) keeps its elements through soft or weak
// references and builds its views with streams; images treat every
// reference as strong, so a plain HashMap gives the same answers and keeps
// streams, fork/join and the reference queues out of every image.
//
// shortcut: interned elements are never released; real reference
// clearing comes with java.lang.ref support in the collector.
public final class ReferencedKeySet<T> extends AbstractSet<T> {
    private final HashMap<T, T> map = new HashMap<>();

    private ReferencedKeySet() {
    }

    public static <E> Supplier<Map<ReferenceKey<E>, ReferenceKey<E>>> concurrentHashMapSupplier() {
        return null;
    }

    public static <E> ReferencedKeySet<E> create(boolean isSoft,
            Supplier<Map<ReferenceKey<E>, ReferenceKey<E>>> supplier) {
        return new ReferencedKeySet<>();
    }

    public void removeStaleReferences() {
    }

    public Iterator<T> iterator() {
        return map.keySet().iterator();
    }

    public int size() {
        return map.size();
    }

    public boolean isEmpty() {
        return map.isEmpty();
    }

    public boolean contains(Object o) {
        return map.containsKey(o);
    }

    public boolean add(T e) {
        return map.putIfAbsent(e, e) == null;
    }

    public boolean remove(Object o) {
        return map.remove(o) != null;
    }

    public void clear() {
        map.clear();
    }

    public T get(T e) {
        return map.get(e);
    }

    public T intern(T e) {
        T existing = map.putIfAbsent(e, e);
        return existing == null ? e : existing;
    }

    public T intern(T e, UnaryOperator<T> interner) {
        T existing = map.get(e);
        return existing != null ? existing : intern(interner.apply(e));
    }

    public void prepareForAOTCache() {
    }
}
