// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// Tripwire.trip, the stream boxing diagnostic behind the
// org.openjdk.java.util.stream.tripwire property, which is never set in an
// image (System.getProperty); its logging would bring the platform logger
// and class loaders.
final class CvmTripwire {
    private CvmTripwire() {
    }

    static void trip(Class<?> trippingClass, String msg) {
        throw new UnsupportedOperationException("the stream tripwire is not supported in a native image");
    }
}
