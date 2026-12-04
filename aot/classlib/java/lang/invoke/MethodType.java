// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.util.Arrays;
import java.util.List;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): a method type as a return
// class and parameter classes, with the JDK's factories, transformations,
// descriptors and toString.
//
// shortcut: not interned (equal types are equal, not identical) and no
// Serializable form.
public final class MethodType {
    private final Class<?> rtype;
    private final Class<?>[] ptypes;

    private MethodType(Class<?> rtype, Class<?>[] ptypes) {
        if (rtype == null) {
            throw new NullPointerException();
        }
        for (Class<?> p : ptypes) {
            if (p == null) {
                throw new NullPointerException();
            }
            if (p == void.class) {
                throw new IllegalArgumentException("parameter type cannot be void");
            }
        }
        this.rtype = rtype;
        this.ptypes = ptypes;
    }

    public static MethodType methodType(Class<?> rtype, Class<?>[] ptypes) {
        return new MethodType(rtype, ptypes.clone());
    }

    public static MethodType methodType(Class<?> rtype, List<Class<?>> ptypes) {
        return new MethodType(rtype, ptypes.toArray(new Class<?>[0]));
    }

    public static MethodType methodType(Class<?> rtype, Class<?> ptype0, Class<?>... ptypes) {
        Class<?>[] all = new Class<?>[ptypes.length + 1];
        all[0] = ptype0;
        System.arraycopy(ptypes, 0, all, 1, ptypes.length);
        return new MethodType(rtype, all);
    }

    public static MethodType methodType(Class<?> rtype) {
        return new MethodType(rtype, new Class<?>[0]);
    }

    public static MethodType methodType(Class<?> rtype, Class<?> ptype0) {
        return new MethodType(rtype, new Class<?>[] {ptype0});
    }

    public static MethodType methodType(Class<?> rtype, MethodType ptypes) {
        return new MethodType(rtype, ptypes.ptypes);
    }

    public static MethodType genericMethodType(int objectArgCount) {
        Class<?>[] all = new Class<?>[objectArgCount];
        Arrays.fill(all, Object.class);
        return new MethodType(Object.class, all);
    }

    public static MethodType genericMethodType(int objectArgCount, boolean finalArray) {
        MethodType t = genericMethodType(objectArgCount);
        return finalArray ? t.appendParameterTypes(Object[].class) : t;
    }

    public static MethodType fromMethodDescriptorString(String descriptor, ClassLoader loader) {
        return cvmFromDescriptor(descriptor);
    }

    /** The type of a call site's descriptor (its types are reflected types). */
    static MethodType cvmFromDescriptor(String descriptor) {
        String[] parts = CvmReflect.split(descriptor);
        Class<?>[] params = new Class<?>[parts.length - 1];
        for (int i = 0; i < params.length; i++) {
            params[i] = CvmReflect.typeOf(parts[i]);
        }
        return new MethodType(CvmReflect.typeOf(parts[parts.length - 1]), params);
    }

    public Class<?> returnType() {
        return rtype;
    }

    public Class<?> parameterType(int num) {
        return ptypes[num];
    }

    public int parameterCount() {
        return ptypes.length;
    }

    public List<Class<?>> parameterList() {
        return List.of(ptypes);
    }

    public Class<?>[] parameterArray() {
        return ptypes.clone();
    }

    public Class<?> lastParameterType() {
        return ptypes.length == 0 ? void.class : ptypes[ptypes.length - 1];
    }

    public MethodType changeParameterType(int num, Class<?> nptype) {
        Class<?>[] p = ptypes.clone();
        p[num] = nptype;
        return new MethodType(rtype, p);
    }

    public MethodType changeReturnType(Class<?> nrtype) {
        return new MethodType(nrtype, ptypes);
    }

    public MethodType insertParameterTypes(int num, Class<?>... ptypesToInsert) {
        if (num < 0 || num > ptypes.length) {
            throw new IndexOutOfBoundsException(Integer.toString(num));
        }
        Class<?>[] p = new Class<?>[ptypes.length + ptypesToInsert.length];
        System.arraycopy(ptypes, 0, p, 0, num);
        System.arraycopy(ptypesToInsert, 0, p, num, ptypesToInsert.length);
        System.arraycopy(ptypes, num, p, num + ptypesToInsert.length, ptypes.length - num);
        return new MethodType(rtype, p);
    }

    public MethodType insertParameterTypes(int num, List<Class<?>> ptypesToInsert) {
        return insertParameterTypes(num, ptypesToInsert.toArray(new Class<?>[0]));
    }

    public MethodType appendParameterTypes(Class<?>... ptypesToInsert) {
        return insertParameterTypes(ptypes.length, ptypesToInsert);
    }

    public MethodType appendParameterTypes(List<Class<?>> ptypesToInsert) {
        return insertParameterTypes(ptypes.length, ptypesToInsert);
    }

    public MethodType dropParameterTypes(int start, int end) {
        if (start < 0 || start > end || end > ptypes.length) {
            throw new IndexOutOfBoundsException("start=" + start + " end=" + end);
        }
        Class<?>[] p = new Class<?>[ptypes.length - (end - start)];
        System.arraycopy(ptypes, 0, p, 0, start);
        System.arraycopy(ptypes, end, p, start, ptypes.length - end);
        return new MethodType(rtype, p);
    }

    public boolean hasPrimitives() {
        if (rtype.isPrimitive()) {
            return true;
        }
        for (Class<?> p : ptypes) {
            if (p.isPrimitive()) {
                return true;
            }
        }
        return false;
    }

    public boolean hasWrappers() {
        return !unwrap().equals(this);
    }

    public MethodType erase() {
        Class<?>[] p = new Class<?>[ptypes.length];
        for (int i = 0; i < p.length; i++) {
            p[i] = ptypes[i].isPrimitive() ? ptypes[i] : Object.class;
        }
        return new MethodType(rtype.isPrimitive() ? rtype : Object.class, p);
    }

    public MethodType generic() {
        return genericMethodType(ptypes.length);
    }

    public MethodType wrap() {
        Class<?>[] p = new Class<?>[ptypes.length];
        for (int i = 0; i < p.length; i++) {
            p[i] = wrapper(ptypes[i]);
        }
        return new MethodType(wrapper(rtype), p);
    }

    public MethodType unwrap() {
        Class<?>[] p = new Class<?>[ptypes.length];
        for (int i = 0; i < p.length; i++) {
            p[i] = primitive(ptypes[i]);
        }
        return new MethodType(primitive(rtype), p);
    }

    static Class<?> wrapper(Class<?> c) {
        if (!c.isPrimitive()) {
            return c;
        }
        if (c == int.class) {
            return Integer.class;
        }
        if (c == long.class) {
            return Long.class;
        }
        if (c == boolean.class) {
            return Boolean.class;
        }
        if (c == double.class) {
            return Double.class;
        }
        if (c == float.class) {
            return Float.class;
        }
        if (c == char.class) {
            return Character.class;
        }
        if (c == byte.class) {
            return Byte.class;
        }
        return c == short.class ? Short.class : Void.class;
    }

    static Class<?> primitive(Class<?> c) {
        if (c == Integer.class) {
            return int.class;
        }
        if (c == Long.class) {
            return long.class;
        }
        if (c == Boolean.class) {
            return boolean.class;
        }
        if (c == Double.class) {
            return double.class;
        }
        if (c == Float.class) {
            return float.class;
        }
        if (c == Character.class) {
            return char.class;
        }
        if (c == Byte.class) {
            return byte.class;
        }
        if (c == Short.class) {
            return short.class;
        }
        return c == Void.class ? void.class : c;
    }

    public String toMethodDescriptorString() {
        StringBuilder out = new StringBuilder("(");
        for (Class<?> p : ptypes) {
            out.append(p.descriptorString());
        }
        return out.append(')').append(rtype.descriptorString()).toString();
    }

    public String descriptorString() {
        return toMethodDescriptorString();
    }

    public boolean equals(Object x) {
        return x instanceof MethodType t && t.rtype == rtype && Arrays.equals(t.ptypes, ptypes);
    }

    public int hashCode() {
        int h = 31 + rtype.hashCode();
        for (Class<?> p : ptypes) {
            h = 31 * h + p.hashCode();
        }
        return h;
    }

    public String toString() {
        StringBuilder out = new StringBuilder("(");
        for (int i = 0; i < ptypes.length; i++) {
            out.append(i > 0 ? "," : "").append(ptypes[i].getSimpleName());
        }
        return out.append(')').append(rtype.getSimpleName()).toString();
    }
}
