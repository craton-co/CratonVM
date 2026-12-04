// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.zip;

import jdk.internal.misc.Unsafe;

// Native images: the natives of Adler32 (aot/src/classlib.rs, NATIVES), apart
// from CvmZip because CRC32 has ordinary methods of the same names.
final class CvmAdler {
    private static final Unsafe U = Unsafe.getUnsafe();

    private CvmAdler() {
    }

    static int update(int sum, int b) {
        int low = ((sum & 0xFFFF) + (b & 0xFF)) % 65521;
        return ((sum >>> 16) + low) % 65521 << 16 | low;
    }

    private static int adler(int sum, Object o, long at, int len) {
        int a = sum & 0xFFFF;
        int b = sum >>> 16;
        for (int i = 0; i < len; i++) {
            a = (a + (U.getByte(o, at + i) & 0xFF)) % 65521;
            b = (b + a) % 65521;
        }
        return b << 16 | a;
    }

    static int updateBytes(int sum, byte[] b, int off, int len) {
        return adler(sum, b, Unsafe.ARRAY_BYTE_BASE_OFFSET + off, len);
    }

    static int updateByteBuffer(int sum, long address, int off, int len) {
        return adler(sum, null, address + off, len);
    }
}
