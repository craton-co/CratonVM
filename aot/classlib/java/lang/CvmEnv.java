// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import jdk.internal.misc.CvmSys;

// Native images: the natives of ProcessEnvironment and Shutdown
// (aot/src/classlib.rs, NATIVES), and Shutdown.logRuntimeExit, which logs
// through System.Logger.
final class CvmEnv {
    private CvmEnv() {
    }

    /** The environment as {name, value, name, value, ...}. */
    static byte[][] environ() {
        java.util.ArrayList<byte[]> out = new java.util.ArrayList<>();
        long fd = CvmSys.path(CvmSys.OPEN, "/proc/self/environ", 0, 0);
        java.io.ByteArrayOutputStream all = new java.io.ByteArrayOutputStream();
        long p = CvmSys.alloc(4096);
        byte[] b = new byte[4096];
        for (long n; (n = CvmSys.call(CvmSys.READ, fd, p, b.length)) > 0; ) {
            CvmSys.copyIn(p, b, 0, (int) n);
            all.write(b, 0, (int) n);
        }
        CvmSys.free(p);
        CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
        byte[] env = all.toByteArray();
        for (int at = 0; at < env.length; ) {
            int end = at;
            int equals = -1;
            while (end < env.length && env[end] != 0) {
                // A name can start with '='.
                if (env[end] == '=' && equals < 0 && end > at) {
                    equals = end;
                }
                end++;
            }
            if (equals >= 0) {
                out.add(java.util.Arrays.copyOfRange(env, at, equals));
                out.add(java.util.Arrays.copyOfRange(env, equals + 1, end));
            }
            at = end + 1;
        }
        return out.toArray(new byte[0][]);
    }

    /** Environment variable `name`, or `otherwise`. */
    static String get(String name, String otherwise) {
        byte[][] env = environ();
        for (int i = 0; i < env.length; i += 2) {
            if (new String(env[i]).equals(name)) {
                return new String(env[i + 1]);
            }
        }
        return otherwise;
    }

    static String workingDirectory() {
        long p = CvmSys.alloc(4096);
        try {
            return CvmSys.call(79, p, 4096, 0) < 0 ? "/" : CvmSys.string(p);
        } finally {
            CvmSys.free(p);
        }
    }

    static String osVersion() {
        // struct utsname: 65-byte strings, the third the release.
        long p = CvmSys.alloc(400);
        try {
            CvmSys.call(63, p, 0, 0);
            return CvmSys.string(p + 130);
        } finally {
            CvmSys.free(p);
        }
    }

    static long maxMemory(Object runtime) {
        return System.cvmHeap(0);
    }

    static long totalMemory(Object runtime) {
        return System.cvmHeap(1);
    }

    static long freeMemory(Object runtime) {
        return System.cvmHeap(2);
    }

    static void gc(Object runtime) {
        System.cvmGc();
    }

    static void logRuntimeExit(int status) {
    }

    static void beforeHalt() {
    }

    static void halt0(int status) {
        System.cvmExit(status);
    }

    // ---------------------------------------------------------------- TimeZone

    /** As the JDK: TZ, then where /etc/localtime points. */
    static String getSystemTimeZoneID(String javaHome) {
        String tz = get("TZ", null);
        if (tz != null && !tz.isEmpty()) {
            return tz.startsWith(":") ? tz.substring(1) : tz;
        }
        long p = CvmSys.alloc(4096);
        try {
            if (CvmSys.path(89, "/etc/localtime", p, 4095) > 0) {
                String target = CvmSys.string(p);
                int zone = target.indexOf("zoneinfo/");
                if (zone >= 0) {
                    return target.substring(zone + 9);
                }
            }
            return null;
        } finally {
            CvmSys.free(p);
        }
    }

    static String getSystemGMTOffsetID() {
        return "GMT";
    }

    // ---------------------------------------------------------------- ProcessHandleImpl

    static long getCurrentPid0() {
        return CvmSys.call(39, 0, 0, 0);
    }

    /** shortcut: 0 (unknown) for the start time of a process that lives, -1 for none. */
    static long isAlive0(long pid) {
        return CvmSys.call(62, pid, 0, 0) == -3 ? -1 : 0;
    }

    /** shortcut: nothing is known of a process but its id. */
    static void info0(Object self, long pid) {
    }
}
