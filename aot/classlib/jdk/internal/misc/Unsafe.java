// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

// Native-image substitute (aot/src/classlib.rs): the part of Unsafe that
// java.base's string and number code uses, over the image object layout
// (`substrate/src/layout.rs`: every array's data starts at byte 16). The
// accessors are substrate natives (`natives.rs`); x86-64 allows unaligned
// access, so the unaligned forms are the plain ones.
//
// shortcut: no off-heap memory, and field offsets only at build time;
// JDK code that reaches them stops or throws.
public final class Unsafe {
    private static final Unsafe theUnsafe = new Unsafe();

    private Unsafe() {
    }

    public static Unsafe getUnsafe() {
        return theUnsafe;
    }

    public static final long INVALID_FIELD_OFFSET = -1;
    public static final int ADDRESS_SIZE = 8;
    public static final long ARRAY_BOOLEAN_BASE_OFFSET = 16;
    public static final int ARRAY_BOOLEAN_INDEX_SCALE = 1;
    public static final long ARRAY_BYTE_BASE_OFFSET = 16;
    public static final int ARRAY_BYTE_INDEX_SCALE = 1;
    public static final long ARRAY_SHORT_BASE_OFFSET = 16;
    public static final int ARRAY_SHORT_INDEX_SCALE = 2;
    public static final long ARRAY_CHAR_BASE_OFFSET = 16;
    public static final int ARRAY_CHAR_INDEX_SCALE = 2;
    public static final long ARRAY_INT_BASE_OFFSET = 16;
    public static final int ARRAY_INT_INDEX_SCALE = 4;
    public static final long ARRAY_LONG_BASE_OFFSET = 16;
    public static final int ARRAY_LONG_INDEX_SCALE = 8;
    public static final long ARRAY_FLOAT_BASE_OFFSET = 16;
    public static final int ARRAY_FLOAT_INDEX_SCALE = 4;
    public static final long ARRAY_DOUBLE_BASE_OFFSET = 16;
    public static final int ARRAY_DOUBLE_INDEX_SCALE = 8;
    public static final long ARRAY_OBJECT_BASE_OFFSET = 16;
    public static final int ARRAY_OBJECT_INDEX_SCALE = 8;

    /** A primitive array; the image's allocations are always zeroed. */
    public Object allocateUninitializedArray(Class<?> componentType, int length) {
        if (componentType == null) {
            throw new IllegalArgumentException("Component type is null");
        }
        if (!componentType.isPrimitive()) {
            throw new IllegalArgumentException("Component type is not primitive");
        }
        if (length < 0) {
            throw new IllegalArgumentException("Negative length");
        }
        return java.lang.reflect.Array.newInstance(componentType, length);
    }

    public boolean isBigEndian() {
        return false;
    }

    public void throwException(Throwable ee) {
        throw Unsafe.<RuntimeException>sneak(ee);
    }

    @SuppressWarnings("unchecked")
    private static <T extends Throwable> T sneak(Throwable t) throws T {
        throw (T) t;
    }

    public native byte getByte(Object o, long offset);

    public native void putByte(Object o, long offset, byte x);

    public native short getShort(Object o, long offset);

    public native void putShort(Object o, long offset, short x);

    public native short getShortUnaligned(Object o, long offset);

    public native void putShortUnaligned(Object o, long offset, short x);

    public native char getChar(Object o, long offset);

    public native void putChar(Object o, long offset, char x);

    public native char getCharUnaligned(Object o, long offset);

    public native void putCharUnaligned(Object o, long offset, char x);

    public native int getInt(Object o, long offset);

    public native void putInt(Object o, long offset, int x);

    public native int getIntUnaligned(Object o, long offset);

    public native void putIntUnaligned(Object o, long offset, int x);

    public native long getLong(Object o, long offset);

    public native void putLong(Object o, long offset, long x);

    public native long getLongUnaligned(Object o, long offset);

    public native void putLongUnaligned(Object o, long offset, long x);

    // Atomics: x86-64 orders plain loads and stores as acquire and release
    // do, so only volatile stores need a fence, and the atomic natives are
    // volatile whatever order is asked for.

    public native Object getReference(Object o, long offset);

    public native void putReference(Object o, long offset, Object x);

    public native boolean compareAndSetInt(Object o, long offset, int expected, int x);

    public native int compareAndExchangeInt(Object o, long offset, int expected, int x);

    public native int getAndSetInt(Object o, long offset, int x);

    public final boolean weakCompareAndSetIntPlain(Object o, long offset, int expected, int x) {
        return compareAndSetInt(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetIntAcquire(Object o, long offset, int expected, int x) {
        return compareAndSetInt(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetIntRelease(Object o, long offset, int expected, int x) {
        return compareAndSetInt(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetInt(Object o, long offset, int expected, int x) {
        return compareAndSetInt(o, offset, expected, x);
    }

    public final int compareAndExchangeIntAcquire(Object o, long offset, int expected, int x) {
        return compareAndExchangeInt(o, offset, expected, x);
    }

    public final int getAndSetIntAcquire(Object o, long offset, int x) {
        return getAndSetInt(o, offset, x);
    }

    public final int compareAndExchangeIntRelease(Object o, long offset, int expected, int x) {
        return compareAndExchangeInt(o, offset, expected, x);
    }

    public final int getAndSetIntRelease(Object o, long offset, int x) {
        return getAndSetInt(o, offset, x);
    }

    public native boolean compareAndSetLong(Object o, long offset, long expected, long x);

    public native long compareAndExchangeLong(Object o, long offset, long expected, long x);

    public native long getAndSetLong(Object o, long offset, long x);

    public final boolean weakCompareAndSetLongPlain(Object o, long offset, long expected, long x) {
        return compareAndSetLong(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetLongAcquire(Object o, long offset, long expected, long x) {
        return compareAndSetLong(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetLongRelease(Object o, long offset, long expected, long x) {
        return compareAndSetLong(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetLong(Object o, long offset, long expected, long x) {
        return compareAndSetLong(o, offset, expected, x);
    }

    public final long compareAndExchangeLongAcquire(Object o, long offset, long expected, long x) {
        return compareAndExchangeLong(o, offset, expected, x);
    }

    public final long getAndSetLongAcquire(Object o, long offset, long x) {
        return getAndSetLong(o, offset, x);
    }

    public final long compareAndExchangeLongRelease(Object o, long offset, long expected, long x) {
        return compareAndExchangeLong(o, offset, expected, x);
    }

    public final long getAndSetLongRelease(Object o, long offset, long x) {
        return getAndSetLong(o, offset, x);
    }

    public native boolean compareAndSetReference(Object o, long offset, Object expected, Object x);

    public native Object compareAndExchangeReference(Object o, long offset, Object expected, Object x);

    public native Object getAndSetReference(Object o, long offset, Object x);

    public final boolean weakCompareAndSetReferencePlain(Object o, long offset, Object expected, Object x) {
        return compareAndSetReference(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetReferenceAcquire(Object o, long offset, Object expected, Object x) {
        return compareAndSetReference(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetReferenceRelease(Object o, long offset, Object expected, Object x) {
        return compareAndSetReference(o, offset, expected, x);
    }

    public final boolean weakCompareAndSetReference(Object o, long offset, Object expected, Object x) {
        return compareAndSetReference(o, offset, expected, x);
    }

    public final Object compareAndExchangeReferenceAcquire(Object o, long offset, Object expected, Object x) {
        return compareAndExchangeReference(o, offset, expected, x);
    }

    public final Object getAndSetReferenceAcquire(Object o, long offset, Object x) {
        return getAndSetReference(o, offset, x);
    }

    public final Object compareAndExchangeReferenceRelease(Object o, long offset, Object expected, Object x) {
        return compareAndExchangeReference(o, offset, expected, x);
    }

    public final Object getAndSetReferenceRelease(Object o, long offset, Object x) {
        return getAndSetReference(o, offset, x);
    }

    public native int getAndAddInt(Object o, long offset, int delta);

    public final int getAndAddIntAcquire(Object o, long offset, int delta) {
        return getAndAddInt(o, offset, delta);
    }

    public final int getAndAddIntRelease(Object o, long offset, int delta) {
        return getAndAddInt(o, offset, delta);
    }

    public native long getAndAddLong(Object o, long offset, long delta);

    public final long getAndAddLongAcquire(Object o, long offset, long delta) {
        return getAndAddLong(o, offset, delta);
    }

    public final long getAndAddLongRelease(Object o, long offset, long delta) {
        return getAndAddLong(o, offset, delta);
    }

    public final int getIntVolatile(Object o, long offset) {
        return getInt(o, offset);
    }

    public final int getIntAcquire(Object o, long offset) {
        return getInt(o, offset);
    }

    public final int getIntOpaque(Object o, long offset) {
        return getInt(o, offset);
    }

    public final void putIntVolatile(Object o, long offset, int x) {
        putInt(o, offset, x);
        fullFence();
    }

    public final void putIntRelease(Object o, long offset, int x) {
        putInt(o, offset, x);
    }

    public final void putIntOpaque(Object o, long offset, int x) {
        putInt(o, offset, x);
    }

    public final long getLongVolatile(Object o, long offset) {
        return getLong(o, offset);
    }

    public final long getLongAcquire(Object o, long offset) {
        return getLong(o, offset);
    }

    public final long getLongOpaque(Object o, long offset) {
        return getLong(o, offset);
    }

    public final void putLongVolatile(Object o, long offset, long x) {
        putLong(o, offset, x);
        fullFence();
    }

    public final void putLongRelease(Object o, long offset, long x) {
        putLong(o, offset, x);
    }

    public final void putLongOpaque(Object o, long offset, long x) {
        putLong(o, offset, x);
    }

    public final Object getReferenceVolatile(Object o, long offset) {
        return getReference(o, offset);
    }

    public final Object getReferenceAcquire(Object o, long offset) {
        return getReference(o, offset);
    }

    public final Object getReferenceOpaque(Object o, long offset) {
        return getReference(o, offset);
    }

    public final void putReferenceVolatile(Object o, long offset, Object x) {
        putReference(o, offset, x);
        fullFence();
    }

    public final void putReferenceRelease(Object o, long offset, Object x) {
        putReference(o, offset, x);
    }

    public final void putReferenceOpaque(Object o, long offset, Object x) {
        putReference(o, offset, x);
    }

    public final byte getByteVolatile(Object o, long offset) {
        return getByte(o, offset);
    }

    public final byte getByteAcquire(Object o, long offset) {
        return getByte(o, offset);
    }

    public final byte getByteOpaque(Object o, long offset) {
        return getByte(o, offset);
    }

    public final void putByteVolatile(Object o, long offset, byte x) {
        putByte(o, offset, x);
        fullFence();
    }

    public final void putByteRelease(Object o, long offset, byte x) {
        putByte(o, offset, x);
    }

    public final void putByteOpaque(Object o, long offset, byte x) {
        putByte(o, offset, x);
    }

    public final short getShortVolatile(Object o, long offset) {
        return getShort(o, offset);
    }

    public final short getShortAcquire(Object o, long offset) {
        return getShort(o, offset);
    }

    public final short getShortOpaque(Object o, long offset) {
        return getShort(o, offset);
    }

    public final void putShortVolatile(Object o, long offset, short x) {
        putShort(o, offset, x);
        fullFence();
    }

    public final void putShortRelease(Object o, long offset, short x) {
        putShort(o, offset, x);
    }

    public final void putShortOpaque(Object o, long offset, short x) {
        putShort(o, offset, x);
    }

    public final char getCharVolatile(Object o, long offset) {
        return getChar(o, offset);
    }

    public final char getCharAcquire(Object o, long offset) {
        return getChar(o, offset);
    }

    public final char getCharOpaque(Object o, long offset) {
        return getChar(o, offset);
    }

    public final void putCharVolatile(Object o, long offset, char x) {
        putChar(o, offset, x);
        fullFence();
    }

    public final void putCharRelease(Object o, long offset, char x) {
        putChar(o, offset, x);
    }

    public final void putCharOpaque(Object o, long offset, char x) {
        putChar(o, offset, x);
    }

    public final boolean getBoolean(Object o, long offset) {
        return getByte(o, offset) != 0;
    }

    public final void putBoolean(Object o, long offset, boolean x) {
        putByte(o, offset, (byte) (x ? 1 : 0));
    }

    public final boolean getBooleanVolatile(Object o, long offset) {
        return getBoolean(o, offset);
    }

    public final void putBooleanVolatile(Object o, long offset, boolean x) {
        putBoolean(o, offset, x);
        fullFence();
    }

    public void loadFence() {
    }

    public void storeFence() {
    }

    public native void fullFence();

    // Memory outside the heap.

    public native long allocateMemory(long bytes);

    public native long reallocateMemory(long address, long bytes);

    public native void freeMemory(long address);

    public native void setMemory(Object o, long offset, long bytes, byte value);

    public native void copyMemory(Object from, long fromOffset, Object to, long toOffset, long bytes);

    public void setMemory(long address, long bytes, byte value) {
        setMemory(null, address, bytes, value);
    }

    public void copyMemory(long from, long to, long bytes) {
        copyMemory(null, from, null, to, bytes);
    }

    public void copySwapMemory(Object from, long fromOffset, Object to, long toOffset, long bytes, long size) {
        for (long at = 0; at < bytes; at += size) {
            for (long i = 0; i < size; i++) {
                putByte(to, toOffset + at + i, getByte(from, fromOffset + at + size - 1 - i));
            }
        }
    }

    public int pageSize() {
        return 4096;
    }

    public int addressSize() {
        return 8;
    }

    public boolean unalignedAccess() {
        return true;
    }

    public static boolean isWritebackEnabled() {
        return false;
    }

    public byte getByte(long address) {
        return getByte(null, address);
    }

    public void putByte(long address, byte x) {
        putByte(null, address, x);
    }

    public short getShort(long address) {
        return getShort(null, address);
    }

    public void putShort(long address, short x) {
        putShort(null, address, x);
    }

    public char getChar(long address) {
        return getChar(null, address);
    }

    public void putChar(long address, char x) {
        putChar(null, address, x);
    }

    public int getInt(long address) {
        return getInt(null, address);
    }

    public void putInt(long address, int x) {
        putInt(null, address, x);
    }

    public long getLong(long address) {
        return getLong(null, address);
    }

    public void putLong(long address, long x) {
        putLong(null, address, x);
    }

    public short getShortUnaligned(Object o, long offset, boolean bigEndian) {
        short x = getShort(o, offset);
        return bigEndian ? Short.reverseBytes(x) : x;
    }

    public void putShortUnaligned(Object o, long offset, short x, boolean bigEndian) {
        putShort(o, offset, bigEndian ? Short.reverseBytes(x) : x);
    }

    public char getCharUnaligned(Object o, long offset, boolean bigEndian) {
        char x = getChar(o, offset);
        return bigEndian ? Character.reverseBytes(x) : x;
    }

    public void putCharUnaligned(Object o, long offset, char x, boolean bigEndian) {
        putChar(o, offset, bigEndian ? Character.reverseBytes(x) : x);
    }

    public int getIntUnaligned(Object o, long offset, boolean bigEndian) {
        int x = getInt(o, offset);
        return bigEndian ? Integer.reverseBytes(x) : x;
    }

    public void putIntUnaligned(Object o, long offset, int x, boolean bigEndian) {
        putInt(o, offset, bigEndian ? Integer.reverseBytes(x) : x);
    }

    public long getLongUnaligned(Object o, long offset, boolean bigEndian) {
        long x = getLong(o, offset);
        return bigEndian ? Long.reverseBytes(x) : x;
    }

    public void putLongUnaligned(Object o, long offset, long x, boolean bigEndian) {
        putLong(o, offset, bigEndian ? Long.reverseBytes(x) : x);
    }

    public final boolean compareAndSetBoolean(Object o, long offset, boolean expected, boolean x) {
        return compareAndSetInt(o, offset, expected ? 1 : 0, x ? 1 : 0);
    }

    public final void loadLoadFence() {
    }

    public final void storeStoreFence() {
    }

    public long arrayBaseOffset(Class<?> arrayClass) {
        return 16;
    }

    public int arrayIndexScale(Class<?> arrayClass) {
        switch (arrayClass.getName()) {
            case "[Z": case "[B": return 1;
            case "[C": case "[S": return 2;
            case "[I": case "[F": return 4;
            default: return 8;
        }
    }

    /**
     * Field offsets come from the builder: JDK initializers asking for them
     * run at build time (aot/src/clinit.rs).
     *
     * shortcut: a run-time request throws; it comes with field metadata in
     * the image.
     */
    public long objectFieldOffset(Class<?> c, String name) {
        throw new UnsupportedOperationException(
                "Unsafe.objectFieldOffset(" + c.getName() + ", " + name + ") at run time in a native image");
    }

    // Bitwise read-modify-writes as compare-and-exchange loops (one lock
    // holder runs Java code at a time, so every ordering is the strongest).

    public final int getAndBitwiseAndInt(Object o, long offset, int mask) {
        int guess = 0;
        while (true) {
            int seen = compareAndExchangeInt(o, offset, guess, guess & mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final int getAndBitwiseAndIntAcquire(Object o, long offset, int mask) {
        return getAndBitwiseAndInt(o, offset, mask);
    }

    public final int getAndBitwiseAndIntRelease(Object o, long offset, int mask) {
        return getAndBitwiseAndInt(o, offset, mask);
    }

    public final int getAndBitwiseOrInt(Object o, long offset, int mask) {
        int guess = 0;
        while (true) {
            int seen = compareAndExchangeInt(o, offset, guess, guess | mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final int getAndBitwiseOrIntAcquire(Object o, long offset, int mask) {
        return getAndBitwiseOrInt(o, offset, mask);
    }

    public final int getAndBitwiseOrIntRelease(Object o, long offset, int mask) {
        return getAndBitwiseOrInt(o, offset, mask);
    }

    public final int getAndBitwiseXorInt(Object o, long offset, int mask) {
        int guess = 0;
        while (true) {
            int seen = compareAndExchangeInt(o, offset, guess, guess ^ mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final int getAndBitwiseXorIntAcquire(Object o, long offset, int mask) {
        return getAndBitwiseXorInt(o, offset, mask);
    }

    public final int getAndBitwiseXorIntRelease(Object o, long offset, int mask) {
        return getAndBitwiseXorInt(o, offset, mask);
    }

    public final long getAndBitwiseAndLong(Object o, long offset, long mask) {
        long guess = 0;
        while (true) {
            long seen = compareAndExchangeLong(o, offset, guess, guess & mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final long getAndBitwiseAndLongAcquire(Object o, long offset, long mask) {
        return getAndBitwiseAndLong(o, offset, mask);
    }

    public final long getAndBitwiseAndLongRelease(Object o, long offset, long mask) {
        return getAndBitwiseAndLong(o, offset, mask);
    }

    public final long getAndBitwiseOrLong(Object o, long offset, long mask) {
        long guess = 0;
        while (true) {
            long seen = compareAndExchangeLong(o, offset, guess, guess | mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final long getAndBitwiseOrLongAcquire(Object o, long offset, long mask) {
        return getAndBitwiseOrLong(o, offset, mask);
    }

    public final long getAndBitwiseOrLongRelease(Object o, long offset, long mask) {
        return getAndBitwiseOrLong(o, offset, mask);
    }

    public final long getAndBitwiseXorLong(Object o, long offset, long mask) {
        long guess = 0;
        while (true) {
            long seen = compareAndExchangeLong(o, offset, guess, guess ^ mask);
            if (seen == guess) {
                return seen;
            }
            guess = seen;
        }
    }

    public final long getAndBitwiseXorLongAcquire(Object o, long offset, long mask) {
        return getAndBitwiseXorLong(o, offset, mask);
    }

    public final long getAndBitwiseXorLongRelease(Object o, long offset, long mask) {
        return getAndBitwiseXorLong(o, offset, mask);
    }

    public long objectFieldOffset(java.lang.reflect.Field f) {
        return jdk.internal.reflect.CvmReflect.offset(f.cvmMember());
    }

    public void invokeCleaner(java.nio.ByteBuffer directBuffer) {
        if (!directBuffer.isDirect()) {
            throw new IllegalArgumentException("buffer is non-direct");
        }
        sun.nio.ch.DirectBuffer db = (sun.nio.ch.DirectBuffer) directBuffer;
        if (db.attachment() != null) {
            throw new IllegalArgumentException("duplicate or slice");
        }
        jdk.internal.ref.Cleaner cleaner = db.cleaner();
        if (cleaner != null) {
            cleaner.clean();
        }
    }

    public float getFloat(Object o, long offset) {
        return Float.intBitsToFloat(getInt(o, offset));
    }

    public void putFloat(Object o, long offset, float x) {
        putInt(o, offset, Float.floatToRawIntBits(x));
    }

    public double getDouble(Object o, long offset) {
        return Double.longBitsToDouble(getLong(o, offset));
    }

    public void putDouble(Object o, long offset, double x) {
        putLong(o, offset, Double.doubleToRawLongBits(x));
    }

    public void ensureClassInitialized(Class<?> c) {
        try {
            jdk.internal.reflect.CvmReflect.forName(c.getName(), true);
        } catch (ClassNotFoundException e) {
            // Reflection does not know it, so it initializes on first use.
        }
    }

    public boolean shouldBeInitialized(Class<?> c) {
        return false;
    }

    /** No base: a static field's offset is its address. */
    public Object staticFieldBase(java.lang.reflect.Field f) {
        return null;
    }

    public long staticFieldOffset(java.lang.reflect.Field f) {
        return cvmStatics() + jdk.internal.reflect.CvmReflect.offset(f.cvmMember());
    }

    /** The address of the static fields. */
    private static native long cvmStatics();

    /** Block until unparked, interrupted or timed out (substrate, anchored). */
    public native void park(boolean isAbsolute, long time);

    public native void unpark(Object thread);
}
