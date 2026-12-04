// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.concurrent;

import jdk.internal.access.JavaUtilConcurrentTLRAccess;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// SharedSecrets.getJavaUtilConcurrentTLRAccess, which finds it through
// Class.forName (ScopedValue's cache draws random numbers from it).
final class CvmRandomAccess implements JavaUtilConcurrentTLRAccess {
    private static final CvmRandomAccess INSTANCE = new CvmRandomAccess();

    private CvmRandomAccess() {
    }

    static JavaUtilConcurrentTLRAccess getJavaUtilConcurrentTLRAccess() {
        return INSTANCE;
    }

    public int nextSecondaryThreadLocalRandomSeed() {
        return ThreadLocalRandom.nextSecondarySeed();
    }

    public int getThreadLocalRandomProbe() {
        return ThreadLocalRandom.getProbe();
    }

    public int advanceThreadLocalRandomProbe(int r) {
        return ThreadLocalRandom.advanceProbe(r);
    }
}
