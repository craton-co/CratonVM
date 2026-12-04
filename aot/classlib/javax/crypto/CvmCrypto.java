// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package javax.crypto;

import java.security.Provider;
import jdk.internal.misc.Unsafe;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for
// JceSecurity: the providers are the image's own, and the policy is the JDK's
// default, unlimited, without its files.
final class CvmCrypto {
    private CvmCrypto() {
    }

    static Exception getVerificationResult(Provider p) {
        return null;
    }

    static void setupJurisdictionPolicies() throws Exception {
        CryptoPermissions all = new CryptoPermissions();
        all.add(CryptoAllPermission.INSTANCE);
        Unsafe u = Unsafe.getUnsafe();
        u.putReference(null, u.staticFieldOffset(JceSecurity.class.getDeclaredField("defaultPolicy")), all);
        u.putReference(null, u.staticFieldOffset(JceSecurity.class.getDeclaredField("exemptPolicy")),
                new CryptoPermissions());
    }
}
