// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

// Native-image substitute (aot/src/classlib.rs): HotSpot injects these
// values at startup; an image fixes them for its target, Linux x86-64.
final class UnsafeConstants {
    private UnsafeConstants() {
    }

    static final int ADDRESS_SIZE0 = 8;
    static final int PAGE_SIZE = 4096;
    static final boolean BIG_ENDIAN = false;
    static final boolean UNALIGNED_ACCESS = true;
    static final int DATA_CACHE_LINE_FLUSH_SIZE = 0;
}
