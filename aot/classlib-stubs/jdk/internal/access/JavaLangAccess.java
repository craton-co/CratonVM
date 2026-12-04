// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.access;

// Compile-time stub only (never shipped): the JavaLangAccess methods the
// image class library implements (java/lang/CvmJavaLangAccess.java), so
// javac accepts a partial implementation. Images link against the JDK's
// own interface.
public interface JavaLangAccess {
    char uncheckedGetUTF16Char(byte[] value, int index);

    void uncheckedPutCharUTF16(byte[] value, int index, int c);

    String uncheckedNewStringNoRepl(byte[] bytes, java.nio.charset.Charset cs)
            throws java.nio.charset.CharacterCodingException;

    <E extends Enum<E>> E[] getEnumConstantsShared(Class<E> klass);

    String join(String prefix, String suffix, String delimiter, String[] elements, int size);

    Thread currentCarrierThread();

    void parkVirtualThread();

    void parkVirtualThread(long nanos);

    void unparkVirtualThread(Thread thread);

    Object scopedValueBindings();

    jdk.internal.vm.StackableScope headStackableScope(Thread thread);

    void setHeadStackableScope(jdk.internal.vm.StackableScope scope);

    jdk.internal.vm.ThreadContainer threadContainer(Thread thread);

    void start(Thread thread, jdk.internal.vm.ThreadContainer container);

    <T> T getCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<T> local);

    <T> void setCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<T> local, T value);

    void removeCarrierThreadLocal(jdk.internal.misc.CarrierThreadLocal<?> local);

    void registerShutdownHook(int slot, boolean registerShutdownInProgress, Runnable hook);

    void blockedOn(sun.nio.ch.Interruptible b);

    int uncheckedCountPositives(byte[] ba, int off, int len);

    int countNonZeroAscii(String s);

    byte[] uncheckedGetBytesNoRepl(String s, java.nio.charset.Charset cs)
            throws java.nio.charset.CharacterCodingException;

    String newStringUTF8NoRepl(byte[] bytes, int off, int len);

    byte[] getBytesUTF8NoRepl(String s);

    void uncheckedInflateBytesToChars(byte[] src, int srcOff, char[] dst, int dstOff, int len);

    int uncheckedDecodeASCII(byte[] src, int srcOff, char[] dst, int dstOff, int len);

    int uncheckedEncodeASCII(char[] src, int srcOff, byte[] dst, int dstOff, int len);

    boolean bytesCompatible(String string, java.nio.charset.Charset charset);

    java.util.concurrent.ConcurrentHashMap<?, ?> createOrGetClassLoaderValueMap(ClassLoader cl);

    boolean casAnnotationType(Class<?> klass, sun.reflect.annotation.AnnotationType oldType,
            sun.reflect.annotation.AnnotationType newType);

    sun.reflect.annotation.AnnotationType getAnnotationType(Class<?> klass);

    Class<?> findBootstrapClassOrNull(String name);

    java.io.PrintStream initialSystemErr();

    String concat(String prefix, Object value, String suffix);
}
