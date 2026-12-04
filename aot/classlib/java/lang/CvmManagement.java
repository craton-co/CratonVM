// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.lang.management.MemoryUsage;

// Native images: the natives of the JDK's management beans (aot/src/classlib.rs,
// NATIVES): the process, its memory and the calling thread.
//
// shortcut: no thread, class, compilation or collector statistics.
final class CvmManagement {
    private static final long START = start();

    private CvmManagement() {
    }

    private static String read(String file) throws java.io.IOException {
        try (java.io.FileInputStream in = new java.io.FileInputStream(file)) {
            return new String(in.readAllBytes(), java.nio.charset.StandardCharsets.ISO_8859_1);
        }
    }

    /** When the process started: the system's start and, 100 a second, the ticks to the process's. */
    private static long start() {
        try {
            String own = read("/proc/self/stat");
            String system = read("/proc/stat");
            int at = system.indexOf("btime ") + 6;
            long ticks = Long.parseLong(own.substring(own.lastIndexOf(')') + 2).split(" ")[19]);
            return 1000 * Long.parseLong(system.substring(at, system.indexOf(10, at))) + 10 * ticks;
        } catch (java.io.IOException | RuntimeException e) {
            return System.currentTimeMillis();
        }
    }

    static String getVersion0() {
        return "4.0";
    }

    static void initOptionalSupportFields() {
    }

    /** ManagementFactoryHelper: the logging bean needs module layers. */
    static boolean isPlatformLoggingMXBeanAvailable() {
        return false;
    }

    static String[] getVmArguments0(Object self) {
        return new String[0];
    }

    static int getProcessId(Object self) {
        return (int) ProcessHandle.current().pid();
    }

    static int getAvailableProcessors(Object self) {
        return Runtime.getRuntime().availableProcessors();
    }

    static long getStartupTime(Object self) {
        return START;
    }

    static long getUptime0(Object self) {
        return System.currentTimeMillis() - START;
    }

    static MemoryUsage getMemoryUsage0(Object self, boolean heap) {
        Runtime r = Runtime.getRuntime();
        return heap ? new MemoryUsage(0, r.totalMemory() - r.freeMemory(), r.totalMemory(), r.maxMemory())
                : new MemoryUsage(0, 0, 0, -1);
    }

    static int getLiveThreadCount(Object self) {
        return Thread.activeCount();
    }

    static int getPeakThreadCount(Object self) {
        return Thread.activeCount();
    }

    static int getDaemonThreadCount(Object self) {
        return 0;
    }

    static long getTotalThreadCount(Object self) {
        return Thread.activeCount();
    }

    static long getTotalClassCount(Object self) {
        return 0;
    }

    static long getUnloadedClassCount(Object self) {
        return 0;
    }

    static boolean getVerboseClass(Object self) {
        return false;
    }

    static boolean getVerboseGC(Object self) {
        return false;
    }

    static Thread[] getThreads() {
        return Thread.getAllThreads();
    }

    static Thread[] findMonitorDeadlockedThreads0() {
        return null;
    }

    static Thread[] findDeadlockedThreads0() {
        return null;
    }
}
