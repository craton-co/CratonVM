// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

// Native-image substitute (aot/src/classlib.rs): an image has no class data
// sharing archive (its image heap plays that part), so every query answers
// "not archiving" and archived statics stay unset, as when HotSpot runs
// without an archive; the JDK then computes them in its initializers.
public class CDS {
    public CDS() {
    }

    public static boolean isLoggingLambdaFormInvokers() {
        return false;
    }

    public static boolean isDumpingArchive() {
        return false;
    }

    public static boolean isUsingArchive() {
        return false;
    }

    public static boolean isDumpingStaticArchive() {
        return false;
    }

    public static boolean isSingleThreadVM() {
        return false;
    }

    public static void keepAlive(Object o) {
    }

    public static void initializeFromArchive(Class<?> c) {
    }

    public static void defineArchivedModules(ClassLoader platformLoader, ClassLoader systemLoader) {
    }

    public static long getRandomSeedForDumping() {
        return 0;
    }

    public static void logLambdaFormInvoker(String prefix, String holder, String name, String type) {
    }

    public static void logSpeciesType(String prefix, String cn) {
    }

    public static boolean needsClassInitBarrier(Class<?> c) {
        return false;
    }
}
