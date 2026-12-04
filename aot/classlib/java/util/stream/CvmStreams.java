// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.stream;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// AbstractPipeline.isParallel: images leave fork/join out, so every stream
// runs sequentially, a valid execution of a parallel stream (results are
// the same up to the order of forEach and the choice of findAny). The
// parallel evaluation paths are cut (classlib.rs, CUT).
//
// shortcut: Stream.isParallel() answers false after parallel(); parallel
// evaluation comes with fork/join.
final class CvmStreams {
    private CvmStreams() {
    }

    static boolean isParallel(Object pipeline) {
        return false;
    }

    /** java.util.stream.Tripwire.trip: see java/util/CvmTripwire.java. */
    static void trip(Class<?> trippingClass, String msg) {
        throw new UnsupportedOperationException("the stream tripwire is not supported in a native image");
    }
}
