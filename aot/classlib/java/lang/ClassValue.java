// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.concurrent.ConcurrentHashMap;

// Native-image substitute (aot/src/classlib.rs): the JDK keeps the values in
// its Class objects.
public abstract class ClassValue<T> {
    private static final Object NULL = new Object();
    private final ConcurrentHashMap<Class<?>, Object> values = new ConcurrentHashMap<>();

    protected ClassValue() {
    }

    protected abstract T computeValue(Class<?> type);

    @SuppressWarnings("unchecked")
    public T get(Class<?> type) {
        Object v = values.get(type);
        if (v == null) {
            T made = computeValue(type);
            v = made == null ? NULL : made;
            Object raced = values.putIfAbsent(type, v);
            v = raced == null ? v : raced;
        }
        return v == NULL ? null : (T) v;
    }

    public void remove(Class<?> type) {
        values.remove(type);
    }
}
