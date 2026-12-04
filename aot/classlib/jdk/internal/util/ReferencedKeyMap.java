// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.util;

import java.util.AbstractMap;
import java.util.HashMap;
import java.util.Iterator;
import java.util.Map;
import java.util.Set;
import java.util.function.Supplier;
import java.util.function.UnaryOperator;

// Native-image substitute (aot/src/classlib.rs): see ReferencedKeySet here.
// A HashMap with the JDK class's API; keys are held strongly.
//
// shortcut: entries are never released; real reference clearing comes with
// java.lang.ref support in the collector.
public final class ReferencedKeyMap<K, V> extends AbstractMap<K, V> {
    private final HashMap<K, V> map = new HashMap<>();

    private ReferencedKeyMap() {
    }

    public static <K, V> Supplier<Map<ReferenceKey<K>, V>> concurrentHashMapSupplier() {
        return null;
    }

    public static <K, V> ReferencedKeyMap<K, V> create(boolean isSoft,
            Supplier<Map<ReferenceKey<K>, V>> supplier) {
        return new ReferencedKeyMap<>();
    }

    public int size() {
        return map.size();
    }

    public boolean containsKey(Object key) {
        return map.containsKey(key);
    }

    public V get(Object key) {
        return map.get(key);
    }

    public V put(K key, V value) {
        return map.put(key, value);
    }

    public V remove(Object key) {
        return map.remove(key);
    }

    public void clear() {
        map.clear();
    }

    public Set<Map.Entry<K, V>> entrySet() {
        return map.entrySet();
    }

    public V putIfAbsent(K key, V value) {
        return map.putIfAbsent(key, value);
    }

    /** The JDK's `{k = v, ...}` form. */
    public String toString() {
        StringBuilder sb = new StringBuilder("{");
        Iterator<Map.Entry<K, V>> it = map.entrySet().iterator();
        while (it.hasNext()) {
            Map.Entry<K, V> e = it.next();
            sb.append(e.getKey()).append(" = ").append(e.getValue());
            if (it.hasNext()) {
                sb.append(", ");
            }
        }
        return sb.append('}').toString();
    }

    public void removeStaleReferences() {
    }

    public void prepareForAOTCache() {
    }

    static <T> T intern(ReferencedKeyMap<T, ReferenceKey<T>> setMap, T key) {
        throw new UnsupportedOperationException("ReferencedKeySet interns through its own map");
    }

    static <T> T intern(ReferencedKeyMap<T, ReferenceKey<T>> setMap, T key, UnaryOperator<T> interner) {
        throw new UnsupportedOperationException("ReferencedKeySet interns through its own map");
    }

    static <T> boolean internAddKey(ReferencedKeyMap<T, ReferenceKey<T>> setMap, T key) {
        throw new UnsupportedOperationException("ReferencedKeySet interns through its own map");
    }
}
