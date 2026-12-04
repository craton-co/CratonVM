// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.vm;

// Native-image substitute (aot/src/classlib.rs): the substrate's virtual
// threads do not use jdk.internal.vm.Continuation, so there is none to pin.
public class ContinuationSupport {
    private ContinuationSupport() {
    }

    public static boolean isSupported() {
        return false;
    }

    public static void pinIfSupported() {
    }

    public static void unpinIfSupported() {
    }
}
