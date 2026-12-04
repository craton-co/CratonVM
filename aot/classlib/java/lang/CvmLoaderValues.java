// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.concurrent.ConcurrentHashMap;
import sun.reflect.annotation.AnnotationType;

// Native images: what the JDK keeps in fields of ClassLoader and Class
// (CvmJavaLangAccess).
final class CvmLoaderValues {
    private static final ConcurrentHashMap<?, ?> BOOT = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<ClassLoader, ConcurrentHashMap<?, ?>> OF = new ConcurrentHashMap<>();
    static final ConcurrentHashMap<Class<?>, AnnotationType> ANNOTATIONS = new ConcurrentHashMap<>();

    private CvmLoaderValues() {
    }

    static ConcurrentHashMap<?, ?> of(ClassLoader loader) {
        if (loader == null) {
            return BOOT;
        }
        ConcurrentHashMap<?, ?> m = OF.get(loader);
        if (m == null) {
            m = new ConcurrentHashMap<>();
            ConcurrentHashMap<?, ?> other = OF.putIfAbsent(loader, m);
            m = other == null ? m : other;
        }
        return m;
    }
}
