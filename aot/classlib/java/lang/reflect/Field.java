// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import java.lang.annotation.Annotation;
import jdk.internal.reflect.CvmAnnotations;
import jdk.internal.reflect.CvmGenerics;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): a field registered for
// reflection, read and written through the builder's dispatcher
// (jdk.internal.reflect.CvmReflect) with HotSpot's conversions and
// messages. The public constructor is the image's own; code compiled
// against the JDK cannot see it.
public final class Field extends AccessibleObject implements Member {
    private final Class<?> clazz;
    private final int member;
    private final String name;
    private final Class<?> type;
    private final int modifiers;

    public Field(Class<?> clazz, int member, String name, Class<?> type, int modifiers) {
        this.clazz = clazz;
        this.member = member;
        this.name = name;
        this.type = type;
        this.modifiers = modifiers;
    }

    public Class<?> getDeclaringClass() {
        return clazz;
    }

    /** The reflective dispatcher member (MethodHandles.Lookup.unreflect*). */
    public int cvmMember() {
        return member;
    }

    public String getName() {
        return name;
    }

    public int getModifiers() {
        return modifiers;
    }

    public boolean isSynthetic() {
        return (modifiers & 0x1000) != 0;
    }

    public boolean isEnumConstant() {
        return (modifiers & 0x4000) != 0;
    }

    public Class<?> getType() {
        return type;
    }

    public Type getGenericType() {
        return CvmGenerics.type(this);
    }

    public AnnotatedType getAnnotatedType() {
        return new CvmAnnotatedType(getGenericType(), member, -1);
    }

    public String toGenericString() {
        int mod = modifiers & Modifier.fieldModifiers();
        return (mod == 0 ? "" : Modifier.toString(mod) + " ") + getGenericType().getTypeName() + " "
                + clazz.getTypeName() + "." + name;
    }

    @SuppressWarnings("unchecked")
    public <T extends Annotation> T getAnnotation(Class<T> annotationClass) {
        java.util.Objects.requireNonNull(annotationClass);
        return (T) CvmAnnotations.ofMember(member).get(annotationClass);
    }

    public Annotation[] getAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.ofMember(member));
    }

    public Annotation[] getDeclaredAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.ofMember(member));
    }

    public boolean equals(Object obj) {
        return obj instanceof Field other && other.member == member && other.clazz == clazz;
    }

    public int hashCode() {
        return clazz.getName().hashCode() ^ name.hashCode();
    }

    public String toString() {
        int mod = modifiers & Modifier.fieldModifiers();
        return (mod == 0 ? "" : Modifier.toString(mod) + " ") + type.getTypeName() + " "
                + clazz.getTypeName() + "." + name;
    }

    private boolean isStatic() {
        return Modifier.isStatic(modifiers);
    }

    private String describe() {
        return (Modifier.isStatic(modifiers) ? "static " : "") + (Modifier.isFinal(modifiers) ? "final " : "")
                + type.getName() + " field " + clazz.getName() + "." + name;
    }

    private Object target(Object obj) {
        if (isStatic()) {
            return null;
        }
        if (obj == null) {
            throw new NullPointerException("Cannot invoke \"Object.getClass()\" because \"obj\" is null");
        }
        if (!clazz.isInstance(obj)) {
            throw new IllegalArgumentException("Can not set " + describe() + " to " + obj.getClass().getName());
        }
        return obj;
    }

    public Object get(Object obj) throws IllegalAccessException {
        return CvmReflect.call(member, target(obj), null);
    }

    public void set(Object obj, Object value) throws IllegalAccessException {
        Object o = target(obj);
        if (Modifier.isFinal(modifiers) && (isStatic() || !override)) {
            throw new IllegalAccessException("Can not set " + describe() + " to "
                    + (value == null ? "null value" : value.getClass().getName()));
        }
        Object v = CvmReflect.convert(value, type);
        if (v == CvmReflect.NO) {
            throw new IllegalArgumentException("Can not set " + describe() + " to "
                    + (value == null ? "null value" : value.getClass().getName()));
        }
        CvmReflect.set(member, o, v);
    }

    /** The value converted to primitive `to`, as getInt and the others do. */
    private Object read(Object obj, Class<?> to) throws IllegalAccessException {
        Object v = get(obj);
        Object out = type.isPrimitive() ? CvmReflect.convert(v, to) : CvmReflect.NO;
        if (out == CvmReflect.NO) {
            throw new IllegalArgumentException("Attempt to get " + type.getName() + " field \""
                    + clazz.getName() + "." + name + "\" with illegal data type conversion to " + to.getName());
        }
        return out;
    }

    public boolean getBoolean(Object obj) throws IllegalAccessException {
        return (Boolean) read(obj, boolean.class);
    }

    public byte getByte(Object obj) throws IllegalAccessException {
        return (Byte) read(obj, byte.class);
    }

    public char getChar(Object obj) throws IllegalAccessException {
        return (Character) read(obj, char.class);
    }

    public short getShort(Object obj) throws IllegalAccessException {
        return (Short) read(obj, short.class);
    }

    public int getInt(Object obj) throws IllegalAccessException {
        return (Integer) read(obj, int.class);
    }

    public long getLong(Object obj) throws IllegalAccessException {
        return (Long) read(obj, long.class);
    }

    public float getFloat(Object obj) throws IllegalAccessException {
        return (Float) read(obj, float.class);
    }

    public double getDouble(Object obj) throws IllegalAccessException {
        return (Double) read(obj, double.class);
    }

    public void setBoolean(Object obj, boolean z) throws IllegalAccessException {
        set(obj, z);
    }

    public void setByte(Object obj, byte b) throws IllegalAccessException {
        set(obj, b);
    }

    public void setChar(Object obj, char c) throws IllegalAccessException {
        set(obj, c);
    }

    public void setShort(Object obj, short s) throws IllegalAccessException {
        set(obj, s);
    }

    public void setInt(Object obj, int i) throws IllegalAccessException {
        set(obj, i);
    }

    public void setLong(Object obj, long l) throws IllegalAccessException {
        set(obj, l);
    }

    public void setFloat(Object obj, float f) throws IllegalAccessException {
        set(obj, f);
    }

    public void setDouble(Object obj, double d) throws IllegalAccessException {
        set(obj, d);
    }
}
