// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import jdk.internal.access.JavaLangAccess;
import jdk.internal.vm.StackableScope;
import jdk.internal.vm.ThreadContainer;

// Native-image substitute (aot/src/classlib.rs): HotSpot's System
// initialization installs JavaLangAccess; images get this implementation
// through SharedSecrets.getJavaLangAccess (a METHODS substitute), built at
// build time.
//
// shortcut: implements only what reached java.base code calls (compiled
// against aot/classlib-stubs); calling any other method stops the build.
final class CvmJavaLangAccess implements JavaLangAccess {
    private static final CvmJavaLangAccess INSTANCE = new CvmJavaLangAccess();

    private CvmJavaLangAccess() {
    }

    static JavaLangAccess getJavaLangAccess() {
        return INSTANCE;
    }

    public java.util.concurrent.ConcurrentHashMap<?, ?> createOrGetClassLoaderValueMap(ClassLoader cl) {
        return CvmLoaderValues.of(cl);
    }

    public boolean casAnnotationType(Class<?> klass, sun.reflect.annotation.AnnotationType oldType,
            sun.reflect.annotation.AnnotationType newType) {
        return CvmLoaderValues.ANNOTATIONS.putIfAbsent(klass, newType) == null;
    }

    public sun.reflect.annotation.AnnotationType getAnnotationType(Class<?> klass) {
        return CvmLoaderValues.ANNOTATIONS.get(klass);
    }

    public Class<?> findBootstrapClassOrNull(String name) {
        return null;
    }

    public java.io.PrintStream initialSystemErr() {
        return System.err;
    }

    public String concat(String prefix, Object value, String suffix) {
        return prefix + value + suffix;
    }

    public char uncheckedGetUTF16Char(byte[] value, int index) {
        return StringUTF16.getChar(value, index);
    }

    public void uncheckedPutCharUTF16(byte[] value, int index, int c) {
        StringUTF16.putChar(value, index, c);
    }

    public String uncheckedNewStringNoRepl(byte[] bytes, java.nio.charset.Charset cs)
            throws java.nio.charset.CharacterCodingException {
        return String.newStringNoRepl(bytes, cs);
    }

    public <E extends Enum<E>> E[] getEnumConstantsShared(Class<E> klass) {
        return klass.getEnumConstantsShared();
    }

    public String join(String prefix, String suffix, String delimiter, String[] elements, int size) {
        return String.join(prefix, suffix, delimiter, elements, size);
    }

    /** Every image thread is its own carrier. */
    public Thread currentCarrierThread() {
        return Thread.currentThread();
    }

    // The substrate parks virtual threads as it does platform threads.

    public void parkVirtualThread() {
        jdk.internal.misc.Unsafe.getUnsafe().park(false, 0L);
    }

    public void parkVirtualThread(long nanos) {
        if (nanos > 0) {
            jdk.internal.misc.Unsafe.getUnsafe().park(false, nanos);
        }
    }

    public void unparkVirtualThread(Thread thread) {
        jdk.internal.misc.Unsafe.getUnsafe().unpark(thread);
    }

    public void registerShutdownHook(int slot, boolean registerShutdownInProgress, Runnable hook) {
        Shutdown.add(slot, registerShutdownInProgress, hook);
    }

    /** shortcut: interrupting a thread does not close the channel it waits on. */
    public void blockedOn(sun.nio.ch.Interruptible b) {
    }

    // Strings.

    public int uncheckedCountPositives(byte[] ba, int off, int len) {
        return StringCoding.countPositives(ba, off, len);
    }

    public int countNonZeroAscii(String s) {
        return StringCoding.countNonZeroAscii(s);
    }

    public byte[] uncheckedGetBytesNoRepl(String s, java.nio.charset.Charset cs)
            throws java.nio.charset.CharacterCodingException {
        return String.getBytesNoRepl(s, cs);
    }

    public String newStringUTF8NoRepl(byte[] bytes, int off, int len) {
        return String.newStringUTF8NoRepl(bytes, off, len, true);
    }

    public byte[] getBytesUTF8NoRepl(String s) {
        return String.getBytesUTF8NoRepl(s);
    }

    public void uncheckedInflateBytesToChars(byte[] src, int srcOff, char[] dst, int dstOff, int len) {
        StringLatin1.inflate(src, srcOff, dst, dstOff, len);
    }

    public int uncheckedDecodeASCII(byte[] src, int srcOff, char[] dst, int dstOff, int len) {
        return String.decodeASCII(src, srcOff, dst, dstOff, len);
    }

    public int uncheckedEncodeASCII(char[] src, int srcOff, byte[] dst, int dstOff, int len) {
        return StringCoding.implEncodeAsciiArray(src, srcOff, dst, dstOff, len);
    }

    public boolean bytesCompatible(String string, java.nio.charset.Charset charset) {
        return string.bytesCompatible(charset);
    }

    // Scoped values and structured concurrency.

    public Object scopedValueBindings() {
        return Thread.scopedValueBindings();
    }

    public StackableScope headStackableScope(Thread thread) {
        return thread.headStackableScopes();
    }

    public void setHeadStackableScope(StackableScope scope) {
        Thread.setHeadStackableScope(scope);
    }

    public ThreadContainer threadContainer(Thread thread) {
        return thread.threadContainer();
    }

    public void start(Thread thread, ThreadContainer container) {
        thread.start(container);
    }

    // Every image thread is its own carrier, as in the JDK for platform threads.

    public <T> T getCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<T> local) {
        return ((ThreadLocal<T>) local).getCarrierThreadLocal();
    }

    public <T> void setCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<T> local, T value) {
        ((ThreadLocal<T>) local).setCarrierThreadLocal(value);
    }

    public void removeCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<?> local) {
        ((ThreadLocal<?>) local).removeCarrierThreadLocal();
    }
}
