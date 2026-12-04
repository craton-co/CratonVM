// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.concurrent.ConcurrentHashMap;

// Native images: the array classes no object of the image has, made when a
// program asks for them.
final class CvmArrayTypes {
    private static final ConcurrentHashMap<Class<?>, Class<?>> MADE = new ConcurrentHashMap<>();

    private CvmArrayTypes() {
    }

    static Class<?> of(Class<?> component) {
        Class<?> c = MADE.get(component);
        if (c == null) {
            c = component.cvmArrayType();
            Class<?> other = MADE.putIfAbsent(component, c);
            c = other == null ? c : other;
        }
        return c;
    }
}
