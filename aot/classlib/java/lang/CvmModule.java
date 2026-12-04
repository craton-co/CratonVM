// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native images have one, unnamed, module.
final class CvmModule {
    static final Module UNNAMED = new Module((ClassLoader) null);

    private CvmModule() {
    }

    /** jdk.internal.loader.BootLoader's. */
    static Module getUnnamedModule() {
        return UNNAMED;
    }
}
