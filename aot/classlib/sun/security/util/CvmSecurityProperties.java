// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package sun.security.util;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// SecurityProperties.includedInExceptions: an image has no java.security
// properties file, so jdk.includeInExceptions is unset and no category is
// included, the JDK's answer for an unset property.
final class CvmSecurityProperties {
    private CvmSecurityProperties() {
    }

    static boolean includedInExceptions(String refName) {
        return false;
    }
}
