// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.zip;

import jdk.internal.misc.Unsafe;

// Native images: the natives of CRC32, Deflater and Inflater
// (aot/src/classlib.rs, NATIVES); substrate/src/zip.rs runs zlib.
final class CvmZip {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final int[] TABLE = new int[256];

    static {
        for (int n = 0; n < 256; n++) {
            int c = n;
            for (int k = 0; k < 8; k++) {
                c = (c & 1) != 0 ? 0xEDB88320 ^ (c >>> 1) : c >>> 1;
            }
            TABLE[n] = c;
        }
    }

    private CvmZip() {
    }

    static int update(int crc, int b) {
        int c = ~crc;
        return ~(TABLE[(c ^ b) & 0xFF] ^ (c >>> 8));
    }

    static int updateBytes0(int crc, byte[] b, int off, int len) {
        int c = ~crc;
        for (int i = off; i < off + len; i++) {
            c = TABLE[(c ^ b[i]) & 0xFF] ^ (c >>> 8);
        }
        return ~c;
    }

    static int updateByteBuffer0(int crc, long address, int off, int len) {
        int c = ~crc;
        for (int i = off; i < off + len; i++) {
            c = TABLE[(c ^ U.getByte(null, address + i)) & 0xFF] ^ (c >>> 8);
        }
        return ~c;
    }

    // ---------------------------------------------------------------- Deflater and Inflater

    private static final int STREAM_END = 1;
    private static final int NEED_DICTIONARY = 2;
    private static final int BUFFER_ERROR = -5;
    private static final int MEMORY_ERROR = -4;

    private static native long deflater(int level, int strategy, boolean nowrap);

    private static native long inflater(boolean nowrap);

    private static native long run(long z, Object in, long inAt, Object out, long outAt, long lengths);

    private static native void dictionary(long z, Object in, long inAt, int len);

    private static native long control(long z, int what);

    static long init(int level, int strategy, boolean nowrap) {
        return deflater(level, strategy, nowrap);
    }

    static long init(boolean nowrap) {
        return inflater(nowrap);
    }

    static void setDictionary(long z, byte[] b, int off, int len) {
        dictionary(z, b, Unsafe.ARRAY_BYTE_BASE_OFFSET + off, len);
        checkDictionary(z);
    }

    static void setDictionaryBuffer(long z, long address, int len) {
        dictionary(z, null, address, len);
        checkDictionary(z);
    }

    private static void checkDictionary(long z) {
        if (U.getInt(null, z) != 0) {
            throw new IllegalArgumentException(message(z));
        }
    }

    static int getAdler(long z) {
        return (int) control(z, 0);
    }

    static void reset(long z) {
        control(z, 1);
    }

    static void end(long z) {
        control(z, 2);
    }

    private static String message(long z) {
        long m = U.getLong(null, z + 16);
        return m == 0 ? null : jdk.internal.misc.CvmSys.string(m);
    }

    private static long run(long z, Object in, long inAt, int inLen, Object out, long outAt, int outLen) {
        return run(z, in, inAt, out, outAt, (long) inLen << 32 | outLen);
    }

    /** What was read and, times 2^31, written; bit 62 for the end, 63 for a wanted dictionary. */
    private static long inflate(Object self, long z, Object in, long inAt, int inLen, Object out, long outAt,
            int outLen) throws DataFormatException {
        long done = run(z, in, inAt, inLen, out, outAt, outLen);
        switch (U.getInt(null, z)) {
            case 0: return done;
            case STREAM_END: return done | 1L << 62;
            case NEED_DICTIONARY: return done | 1L << 63;
            case BUFFER_ERROR: return 0;
            case MEMORY_ERROR: throw new OutOfMemoryError();
            default:
                U.putInt(self, U.objectFieldOffset(Inflater.class, "inputConsumed"), (int) (done & 0x7FFF_FFFF));
                U.putInt(self, U.objectFieldOffset(Inflater.class, "outputConsumed"), (int) (done >>> 31));
                throw new DataFormatException(message(z));
        }
    }

    /** As {@link #inflate}; bit 63 when the parameters are still to be set. */
    private static long deflate(long z, Object in, long inAt, int inLen, Object out, long outAt, int outLen, int flush,
            int params) {
        U.putInt(null, z + 4, flush);
        U.putInt(null, z + 8, params);
        long done = run(z, in, inAt, inLen, out, outAt, outLen);
        switch (U.getInt(null, z)) {
            case 0: return done;
            case STREAM_END: return done | 1L << 62;
            case BUFFER_ERROR: return (params & 1) != 0 ? done | 1L << 63 : 0;
            default: throw new InternalError(message(z));
        }
    }

    static long inflateBytesBytes(Object self, long z, byte[] in, int inOff, int inLen,
            byte[] out, int outOff, int outLen) throws DataFormatException {
        return inflate(self, z, in, Unsafe.ARRAY_BYTE_BASE_OFFSET + inOff, inLen, out, Unsafe.ARRAY_BYTE_BASE_OFFSET + outOff, outLen);
    }

    static long inflateBytesBuffer(Object self, long z, byte[] in, int inOff, int inLen,
            long out, int outLen) throws DataFormatException {
        return inflate(self, z, in, Unsafe.ARRAY_BYTE_BASE_OFFSET + inOff, inLen, null, out, outLen);
    }

    static long inflateBufferBytes(Object self, long z, long in, int inLen,
            byte[] out, int outOff, int outLen) throws DataFormatException {
        return inflate(self, z, null, in, inLen, out, Unsafe.ARRAY_BYTE_BASE_OFFSET + outOff, outLen);
    }

    static long inflateBufferBuffer(Object self, long z, long in, int inLen,
            long out, int outLen) throws DataFormatException {
        return inflate(self, z, null, in, inLen, null, out, outLen);
    }

    static long deflateBytesBytes(Object self, long z, byte[] in, int inOff, int inLen,
            byte[] out, int outOff, int outLen, int flush, int params) {
        return deflate(z, in, Unsafe.ARRAY_BYTE_BASE_OFFSET + inOff, inLen, out, Unsafe.ARRAY_BYTE_BASE_OFFSET + outOff, outLen, flush, params);
    }

    static long deflateBytesBuffer(Object self, long z, byte[] in, int inOff, int inLen,
            long out, int outLen, int flush, int params) {
        return deflate(z, in, Unsafe.ARRAY_BYTE_BASE_OFFSET + inOff, inLen, null, out, outLen, flush, params);
    }

    static long deflateBufferBytes(Object self, long z, long in, int inLen,
            byte[] out, int outOff, int outLen, int flush, int params) {
        return deflate(z, null, in, inLen, out, Unsafe.ARRAY_BYTE_BASE_OFFSET + outOff, outLen, flush, params);
    }

    static long deflateBufferBuffer(Object self, long z, long in, int inLen,
            long out, int outLen, int flush, int params) {
        return deflate(z, null, in, inLen, null, out, outLen, flush, params);
    }
}
