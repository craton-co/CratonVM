// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package org.graalvm.nativeimage;

// Native images: frameworks ask this class of GraalVM's whether they run in a
// native image, so as not to define classes or look for class files.
public final class ImageInfo {
    private ImageInfo() {
    }

    public static boolean inImageCode() {
        return true;
    }

    public static boolean inImageRuntimeCode() {
        return true;
    }

    public static boolean inImageBuildtimeCode() {
        return false;
    }

    public static boolean isExecutable() {
        return true;
    }

    public static boolean isSharedLibrary() {
        return false;
    }
}
