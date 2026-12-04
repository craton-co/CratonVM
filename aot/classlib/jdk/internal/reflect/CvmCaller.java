// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.reflect;

// Native images: Reflection's natives (aot/src/classlib.rs, NATIVES), which
// the JDK uses for access checks and to pick a loader or module; images check
// no access and have one of each.
final class CvmCaller {
    private CvmCaller() {
    }

    static Class<?> getCallerClass() {
        return Object.class;
    }

    static boolean verifyMemberAccess(Class<?> caller, Class<?> member, Class<?> target, int modifiers) {
        return true;
    }

    static int getClassAccessFlags(Class<?> c) {
        return c.getModifiers();
    }

    static boolean areNestMates(Class<?> a, Class<?> b) {
        return true;
    }
}
