// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.security;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// SecureRandom.getSeed, which ThreadLocalRandom's initializer calls only
// when java.util.secureRandomSeed is set (never, in an image: see
// System.getProperty). Without it every image using ConcurrentHashMap
// would carry the security providers.
//
// shortcut: SecureRandom comes with the security providers.
final class CvmSecureRandom {
    private CvmSecureRandom() {
    }

    static byte[] getSeed(int numBytes) {
        throw new UnsupportedOperationException("SecureRandom is not supported in a native image");
    }

    /** Security: no second properties file (java.security.properties), which a URL can name. */
    static void loadExtra() {
    }
}
