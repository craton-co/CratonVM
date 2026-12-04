// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): stands in for the JDK class
// until java.base is part of the closed world.
public class ClassCastException extends RuntimeException {
    public ClassCastException() {
        super();
    }

    public ClassCastException(String message) {
        super(message);
    }

    static void cvmThrow(Object object, String target) {
        throw new ClassCastException(cvmMessage(object, target));
    }

    private static native String cvmMessage(Object object, String target);
}
