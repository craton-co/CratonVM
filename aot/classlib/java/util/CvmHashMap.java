// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// HashMap.comparableClassFor, which reads generic interface signatures to
// see whether a key class is Comparable to itself. Images have no generic
// reflection, so only String (the JDK's own first check) qualifies.
//
// shortcut: other self-comparable keys in a treeified bin (8+ colliding
// keys) are ordered by tie-break instead of compareTo; lookups are
// unaffected, iteration order inside such a bin can differ from HotSpot.
// Exact answers come with generic signatures in the image.
final class CvmHashMap {
    private CvmHashMap() {
    }

    static Class<?> comparableClassFor(Object x) {
        return x instanceof String ? String.class : null;
    }
}
