// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.reflect;

// Native images: a constant label of a pattern switch (aot/src/proxy.rs,
// switch_bytes) on a boxed selector, as SwitchBootstraps tests it.
public final class CvmSwitch {
    private CvmSwitch() {
    }

    public static boolean is(Object selector, int label) {
        return selector instanceof Integer i ? i == label : selector instanceof Character c && c == label;
    }
}
