// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.net;

import jdk.internal.misc.CvmSys;

// Native images: the natives of InetAddress and Inet4AddressImpl
// (aot/src/classlib.rs, NATIVES). IPv4 only, as sun.nio.ch.CvmNet.
final class CvmInet {
    private CvmInet() {
    }

    static boolean isIPv4Available() {
        return true;
    }

    static boolean isIPv6Supported() {
        return false;
    }

    static String getLocalHostName(Object self) {
        // struct utsname: 65-byte strings, the second the node name.
        long p = CvmSys.alloc(400);
        try {
            CvmSys.call(63, p, 0, 0);
            return CvmSys.string(p + 65);
        } finally {
            CvmSys.free(p);
        }
    }

    /** The IPv4 addresses the C library finds for the C string `name`, four bytes each, at `to`. */
    private static native int cvmLookup(long name, long to, int most);

    static InetAddress[] lookupAllHostAddr(Object self, String name) throws UnknownHostException {
        long n = CvmSys.cstring(name);
        long p = CvmSys.alloc(4 * 32);
        try {
            int count = cvmLookup(n, p, 32);
            if (count <= 0) {
                throw new UnknownHostException(name + ": Name or service not known");
            }
            InetAddress[] out = new InetAddress[count];
            for (int i = 0; i < count; i++) {
                byte[] b = new byte[4];
                CvmSys.copyIn(p + 4 * i, b, 0, 4);
                out[i] = InetAddress.getByAddress(name, b);
            }
            return out;
        } finally {
            CvmSys.free(p);
            CvmSys.free(n);
        }
    }

    /** InetAddressCachePolicy's security properties, unset: its defaults, without java.security. */
    static Integer getProperty(String property, String systemProperty) {
        return null;
    }

    static String getHostByAddr(Object self, byte[] addr) throws UnknownHostException {
        throw new UnknownHostException("reverse lookup is not supported in a native image");
    }
}
