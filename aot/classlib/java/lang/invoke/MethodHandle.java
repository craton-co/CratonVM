// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.util.List;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): a method handle is a typed
// function over boxed arguments (CvmHandles). The compiler lowers every
// invokeExact and invoke call site to cvmInvoke with the arguments boxed
// in an Object[] and the site's descriptor (aot/src/compile.rs
// `polymorphic`); asType adapts with the JDK's conversions and messages.
//
// shortcut: no lambda forms; each non-exact call builds its adapter anew.
public abstract class MethodHandle {
    private final MethodType type;

    MethodHandle(MethodType type) {
        this.type = type;
    }

    public MethodType type() {
        return type;
    }

    /** Run with `args` boxed as `type()`'s parameters; the result boxed as its return type. */
    abstract Object call(Object[] args) throws Throwable;

    /** What `invokeExact` (exact) and `invoke` call sites compile to. */
    final Object cvmInvoke(Object[] args, String site, boolean exact) throws Throwable {
        if (site.equals(type.toMethodDescriptorString())) {
            return call(args);
        }
        MethodType siteType = MethodType.cvmFromDescriptor(site);
        if (exact) {
            throw new WrongMethodTypeException("handle's method type " + type + " but found " + siteType);
        }
        return asType(siteType).call(args);
    }

    public Object invokeWithArguments(Object... arguments) throws Throwable {
        Object[] args = arguments == null ? new Object[0] : arguments;
        return asType(MethodType.genericMethodType(args.length)).call(args);
    }

    public Object invokeWithArguments(List<?> arguments) throws Throwable {
        return invokeWithArguments(arguments.toArray());
    }

    public MethodHandle asType(MethodType newType) {
        if (newType.equals(type)) {
            return this;
        }
        boolean ok = newType.parameterCount() == type.parameterCount()
                && convertible(type.returnType(), newType.returnType());
        for (int i = 0; ok && i < newType.parameterCount(); i++) {
            ok = convertible(newType.parameterType(i), type.parameterType(i));
        }
        if (!ok) {
            throw new WrongMethodTypeException("cannot convert " + this + " to " + newType);
        }
        return new CvmHandles.Adapter(this, newType);
    }

    public boolean isVarargsCollector() {
        return false;
    }

    public MethodHandle asFixedArity() {
        return this;
    }

    public MethodHandle asVarargsCollector(Class<?> arrayType) {
        if (type.parameterCount() == 0 || !type.parameterType(type.parameterCount() - 1).isAssignableFrom(arrayType)) {
            throw new IllegalArgumentException("array type not assignable to argument" + type + ", " + arrayType);
        }
        return new CvmHandles.Varargs(asFixedArity());
    }

    public MethodHandle withVarargs(boolean makeVarargs) {
        return makeVarargs == isVarargsCollector() ? this
                : makeVarargs ? asVarargsCollector(type.parameterType(type.parameterCount() - 1)) : asFixedArity();
    }

    public MethodHandle asSpreader(Class<?> arrayType, int arrayLength) {
        return asSpreader(type.parameterCount() - arrayLength, arrayType, arrayLength);
    }

    public MethodHandle asSpreader(int pos, Class<?> arrayType, int arrayLength) {
        if (!arrayType.isArray() || arrayLength < 0 || pos < 0 || pos + arrayLength > type.parameterCount()) {
            throw new IllegalArgumentException("bad spread array length");
        }
        MethodType spread = type;
        for (int i = pos; i < pos + arrayLength; i++) {
            spread = spread.changeParameterType(i, arrayType.getComponentType());
        }
        MethodHandle target = asFixedArity().asType(spread);
        return new CvmHandles.Of(type.dropParameterTypes(pos, pos + arrayLength).insertParameterTypes(pos, arrayType), args -> {
            Object array = args[pos];
            if (array == null && arrayLength != 0) {
                throw new NullPointerException("null array reference");
            }
            int given = array == null ? 0 : java.lang.reflect.Array.getLength(array);
            if (given != arrayLength) {
                throw new IllegalArgumentException("array is not of length " + arrayLength);
            }
            Object[] all = new Object[args.length - 1 + arrayLength];
            System.arraycopy(args, 0, all, 0, pos);
            for (int i = 0; i < arrayLength; i++) {
                all[pos + i] = java.lang.reflect.Array.get(array, i);
            }
            System.arraycopy(args, pos + 1, all, pos + arrayLength, args.length - pos - 1);
            return target.call(all);
        });
    }

    public MethodHandle asCollector(Class<?> arrayType, int arrayLength) {
        return asCollector(type.parameterCount() - 1, arrayType, arrayLength);
    }

    public MethodHandle asCollector(int pos, Class<?> arrayType, int arrayLength) {
        if (pos < 0 || pos >= type.parameterCount() || !type.parameterType(pos).isAssignableFrom(arrayType)) {
            throw new IllegalArgumentException("array type not assignable to argument");
        }
        Class<?>[] elements = new Class<?>[arrayLength];
        java.util.Arrays.fill(elements, arrayType.getComponentType());
        MethodHandle target = asFixedArity();
        return new CvmHandles.Of(type.dropParameterTypes(pos, pos + 1).insertParameterTypes(pos, elements), args -> {
            Object array = java.lang.reflect.Array.newInstance(arrayType.getComponentType(), arrayLength);
            for (int i = 0; i < arrayLength; i++) {
                java.lang.reflect.Array.set(array, i, args[pos + i]);
            }
            Object[] all = new Object[args.length - arrayLength + 1];
            System.arraycopy(args, 0, all, 0, pos);
            all[pos] = array;
            System.arraycopy(args, pos + arrayLength, all, pos + 1, args.length - pos - arrayLength);
            return target.call(all);
        });
    }

    public MethodHandle bindTo(Object x) {
        if (type.parameterCount() == 0 || type.parameterType(0).isPrimitive()) {
            throw new IllegalArgumentException("no leading reference parameter: " + x);
        }
        return MethodHandles.insertArguments(this, 0, x);
    }

    public String toString() {
        return "MethodHandle" + type;
    }

    /** Whether asType may convert a value of `from` to `to` (JDK rules). */
    static boolean convertible(Class<?> from, Class<?> to) {
        if (from == to || to == void.class || from == void.class) {
            return true;
        }
        if (from.isPrimitive() && to.isPrimitive()) {
            return CvmReflect.convert(zero(from), to) != CvmReflect.NO;
        }
        if (from.isPrimitive()) {
            Class<?> w = MethodType.wrapper(from);
            return to == w || to == Object.class || to == java.io.Serializable.class || to == Comparable.class
                    || to == Number.class && from != boolean.class && from != char.class;
        }
        if (to.isPrimitive()) {
            Class<?> p = MethodType.primitive(from);
            if (p.isPrimitive()) {
                return convertible(p, to);
            }
            return from == Object.class || from == Number.class || from == java.io.Serializable.class
                    || from == Comparable.class;
        }
        return true;
    }

    /** A boxed value of `from` (or null) converted to `to` at run time. */
    static Object convert(Object v, Class<?> from, Class<?> to) {
        if (from == to) {
            return v;
        }
        if (to == void.class) {
            return null;
        }
        if (from == void.class) {
            return to.isPrimitive() ? zero(to) : null;
        }
        if (to.isPrimitive()) {
            if (v == null) {
                throw new NullPointerException();
            }
            Object w = CvmReflect.convert(v, to);
            if (w == CvmReflect.NO) {
                throw new ClassCastException("Cannot cast " + v.getClass().getName() + " to "
                        + MethodType.wrapper(to).getName());
            }
            return w;
        }
        if (v != null && !CvmReflect.isInstance(to, v)) {
            throw new ClassCastException("Cannot cast " + v.getClass().getName() + " to " + to.getName());
        }
        return v;
    }

    static Object zero(Class<?> c) {
        if (c == int.class) {
            return 0;
        }
        if (c == long.class) {
            return 0L;
        }
        if (c == boolean.class) {
            return false;
        }
        if (c == double.class) {
            return 0.0;
        }
        if (c == float.class) {
            return 0.0f;
        }
        if (c == char.class) {
            return (char) 0;
        }
        if (c == byte.class) {
            return (byte) 0;
        }
        return c == short.class ? (Object) (short) 0 : null;
    }
}
