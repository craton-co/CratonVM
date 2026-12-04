// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

// Native images: VM's natives (aot/src/classlib.rs, NATIVES) and the methods
// whose answer the launcher or the class loaders would give.
final class CvmVM {
    private CvmVM() {
    }

    /** Every image class is the boot loader's (Class.getClassLoader is null). */
    static boolean isSystemDomainLoader(ClassLoader loader) {
        return loader == null;
    }

    /** An image launches without -D options, so no saved property is set. */
    static String getSavedProperty(String key) {
        return null;
    }

    /** HotSpot's default: the largest heap. */
    static long maxDirectMemory() {
        return Runtime.getRuntime().maxMemory();
    }

    /** sun.misc.Unsafe: images do not warn about its memory access. */
    static void beforeMemoryAccess() {
    }

    /** jdk.internal.perf.Perf: a counter no tool reads. */
    static java.nio.ByteBuffer createLong(Object self, String name, int variability, int units, long value) {
        return java.nio.ByteBuffer.allocate(8);
    }

    static void initialize() {
    }

    static ClassLoader latestUserDefinedLoader0() {
        return null;
    }

    static long getuid() {
        return CvmSys.call(102, 0, 0, 0);
    }

    static long geteuid() {
        return CvmSys.call(107, 0, 0, 0);
    }

    static long getgid() {
        return CvmSys.call(104, 0, 0, 0);
    }

    static long getegid() {
        return CvmSys.call(108, 0, 0, 0);
    }

    static long getNanoTimeAdjustment(long offsetInSeconds) {
        long p = CvmSys.alloc(16);
        try {
            CvmSys.call(228, 0, p, 0);
            long seconds = Unsafe.getUnsafe().getLong(null, p) - offsetInSeconds;
            return seconds * 1_000_000_000 + Unsafe.getUnsafe().getLong(null, p + 8);
        } finally {
            CvmSys.free(p);
        }
    }

    static String[] getRuntimeArguments() {
        return new String[0];
    }
}
