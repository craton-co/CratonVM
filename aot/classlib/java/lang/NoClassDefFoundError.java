// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): stands in for the JDK class
// until java.base is part of the closed world.
public class NoClassDefFoundError extends LinkageError {
    public NoClassDefFoundError() {
        super();
    }

    public NoClassDefFoundError(String message) {
        super(message);
    }

    /** What code runs that needs a class the image does not have. */
    static void cvmMissing(String className) {
        throw new NoClassDefFoundError(className);
    }

    static void cvmNoMethod(String message) {
        throw new AbstractMethodError(message);
    }

    static void cvmThrow(String className) {
        throw new NoClassDefFoundError("Could not initialize class " + className);
    }
}
