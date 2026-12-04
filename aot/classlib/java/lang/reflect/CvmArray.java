// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import jdk.internal.reflect.CvmReflect;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// Array.newInstance(Class, int), whose JDK body is a VM native. The element
// class picks the array type, through its array class in the image.
final class CvmArray {
    private CvmArray() {
    }

    static Object newInstance(Class<?> componentType, int length) {
        if (componentType == null) {
            throw new NullPointerException();
        }
        if (componentType == Void.TYPE) {
            throw new IllegalArgumentException("Can not create an array of void");
        }
        if (!componentType.isPrimitive()) {
            return componentType.cvmNewArray(length);
        }
        switch (componentType.getName()) {
            case "boolean": return new boolean[length];
            case "char": return new char[length];
            case "float": return new float[length];
            case "double": return new double[length];
            case "byte": return new byte[length];
            case "short": return new short[length];
            case "int": return new int[length];
            default: return new long[length];
        }
    }

    private static IllegalArgumentException notArray() {
        return new IllegalArgumentException("Argument is not an array");
    }

    private static IllegalArgumentException mismatch() {
        return new IllegalArgumentException("array element type mismatch");
    }

    static int getLength(Object array) {
        if (array instanceof Object[] a) {
            return a.length;
        }
        if (array instanceof boolean[] a) {
            return a.length;
        }
        if (array instanceof byte[] a) {
            return a.length;
        }
        if (array instanceof char[] a) {
            return a.length;
        }
        if (array instanceof short[] a) {
            return a.length;
        }
        if (array instanceof int[] a) {
            return a.length;
        }
        if (array instanceof long[] a) {
            return a.length;
        }
        if (array instanceof float[] a) {
            return a.length;
        }
        if (array instanceof double[] a) {
            return a.length;
        }
        throw array == null ? new NullPointerException() : notArray();
    }

    static Object get(Object array, int index) {
        if (array instanceof Object[] a) {
            return a[index];
        }
        if (array instanceof boolean[] a) {
            return a[index];
        }
        if (array instanceof byte[] a) {
            return a[index];
        }
        if (array instanceof char[] a) {
            return a[index];
        }
        if (array instanceof short[] a) {
            return a[index];
        }
        if (array instanceof int[] a) {
            return a[index];
        }
        if (array instanceof long[] a) {
            return a[index];
        }
        if (array instanceof float[] a) {
            return a[index];
        }
        if (array instanceof double[] a) {
            return a[index];
        }
        throw array == null ? new NullPointerException() : notArray();
    }

    static void set(Object array, int index, Object value) {
        if (array instanceof Object[] a) {
            if (value != null && !a.getClass().getComponentType().isInstance(value)) {
                throw mismatch();
            }
            a[index] = value;
            return;
        }
        if (array == null) {
            throw new NullPointerException();
        }
        Class<?> type = array.getClass().getComponentType();
        if (type == null) {
            throw notArray();
        }
        Object v = CvmReflect.convert(value, type);
        if (v == CvmReflect.NO) {
            throw mismatch();
        }
        if (array instanceof boolean[] a) {
            a[index] = (Boolean) v;
        }
        if (array instanceof byte[] a) {
            a[index] = (Byte) v;
        }
        if (array instanceof char[] a) {
            a[index] = (Character) v;
        }
        if (array instanceof short[] a) {
            a[index] = (Short) v;
        }
        if (array instanceof int[] a) {
            a[index] = (Integer) v;
        }
        if (array instanceof long[] a) {
            a[index] = (Long) v;
        }
        if (array instanceof float[] a) {
            a[index] = (Float) v;
        }
        if (array instanceof double[] a) {
            a[index] = (Double) v;
        }
    }

    /** The element as primitive `to`. */
    private static Object read(Object array, int index, Class<?> to) {
        Object v = get(array, index);
        Object out = array instanceof Object[] ? CvmReflect.NO : CvmReflect.convert(v, to);
        if (out == CvmReflect.NO) {
            throw mismatch();
        }
        return out;
    }

    static boolean getBoolean(Object array, int index) {
        return (Boolean) read(array, index, boolean.class);
    }

    static void setBoolean(Object array, int index, boolean value) {
        set(array, index, value);
    }

    static byte getByte(Object array, int index) {
        return (Byte) read(array, index, byte.class);
    }

    static void setByte(Object array, int index, byte value) {
        set(array, index, value);
    }

    static char getChar(Object array, int index) {
        return (Character) read(array, index, char.class);
    }

    static void setChar(Object array, int index, char value) {
        set(array, index, value);
    }

    static short getShort(Object array, int index) {
        return (Short) read(array, index, short.class);
    }

    static void setShort(Object array, int index, short value) {
        set(array, index, value);
    }

    static int getInt(Object array, int index) {
        return (Integer) read(array, index, int.class);
    }

    static void setInt(Object array, int index, int value) {
        set(array, index, value);
    }

    static long getLong(Object array, int index) {
        return (Long) read(array, index, long.class);
    }

    static void setLong(Object array, int index, long value) {
        set(array, index, value);
    }

    static float getFloat(Object array, int index) {
        return (Float) read(array, index, float.class);
    }

    static void setFloat(Object array, int index, float value) {
        set(array, index, value);
    }

    static double getDouble(Object array, int index) {
        return (Double) read(array, index, double.class);
    }

    static void setDouble(Object array, int index, double value) {
        set(array, index, value);
    }
}
