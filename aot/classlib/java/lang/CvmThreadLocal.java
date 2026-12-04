// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// ThreadLocal.printStackTrace, the jdk.traceVirtualThreadLocals diagnostic
// (never set in an image: System.getProperty), whose StackWalker would
// bring virtual threads, their fork/join scheduler and the class loaders.
final class CvmThreadLocal {
    private CvmThreadLocal() {
    }

    static void printStackTrace(Object threadLocal) {
        throw new UnsupportedOperationException("thread-local tracing is not supported in a native image");
    }
}
