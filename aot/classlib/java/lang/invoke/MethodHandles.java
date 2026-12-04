// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.List;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): lookups find members
// registered for reflection (reachability metadata) and answer with
// direct handles; the combinators build the adapting handles of
// CvmHandles, with the JDK's types and messages.
//
// shortcut: no access checks (every lookup has full privilege, as a
// nestmate's would), no findSpecial, VarHandles, varargs collectors or
// spreaders.
public final class MethodHandles {
    private MethodHandles() {
    }

    private static final Lookup PUBLIC = new Lookup(Object.class);

    /** Compiled calls go to cvmLookup with their class (caller sensitive). */
    public static Lookup lookup() {
        return PUBLIC;
    }

    static Lookup cvmLookup(Class<?> caller) {
        return new Lookup(caller);
    }

    public static Lookup publicLookup() {
        return PUBLIC;
    }

    public static Lookup privateLookupIn(Class<?> targetClass, Lookup caller) {
        return new Lookup(targetClass);
    }

    private static Object[] part(Object[] args, int from, int to) {
        return java.util.Arrays.copyOfRange(args, from, to);
    }

    public static MethodHandle arrayConstructor(Class<?> arrayClass) {
        return new CvmHandles.Of(MethodType.methodType(arrayClass, int.class),
                a -> java.lang.reflect.Array.newInstance(arrayClass.getComponentType(), (Integer) a[0]));
    }

    public static MethodHandle arrayLength(Class<?> arrayClass) {
        return new CvmHandles.Of(MethodType.methodType(int.class, arrayClass),
                a -> java.lang.reflect.Array.getLength(a[0]));
    }

    public static MethodHandle arrayElementGetter(Class<?> arrayClass) {
        return new CvmHandles.Of(MethodType.methodType(arrayClass.getComponentType(), arrayClass, int.class),
                a -> java.lang.reflect.Array.get(a[0], (Integer) a[1]));
    }

    public static MethodHandle arrayElementSetter(Class<?> arrayClass) {
        return new CvmHandles.Of(MethodType.methodType(void.class, arrayClass, int.class, arrayClass.getComponentType()), a -> {
            java.lang.reflect.Array.set(a[0], (Integer) a[1], a[2]);
            return null;
        });
    }

    public static MethodHandle throwException(Class<?> returnType, Class<? extends Throwable> exType) {
        return new CvmHandles.Of(MethodType.methodType(returnType, exType), a -> {
            throw (Throwable) a[0];
        });
    }

    public static MethodHandle zero(Class<?> type) {
        return type == void.class ? new CvmHandles.Of(MethodType.methodType(type), a -> null)
                : constant(type, MethodHandle.zero(type));
    }

    public static MethodHandle empty(MethodType type) {
        Object result = MethodHandle.zero(type.returnType());
        return new CvmHandles.Of(type, a -> result);
    }

    public static MethodHandle dropReturn(MethodHandle target) {
        return target.asType(target.type().changeReturnType(void.class));
    }

    public static MethodHandle explicitCastArguments(MethodHandle target, MethodType newType) {
        return target.asType(newType);
    }

    public static MethodHandle permuteArguments(MethodHandle target, MethodType newType, int... reorder) {
        int[] order = reorder.clone();
        if (order.length != target.type().parameterCount()) {
            throw new IllegalArgumentException("bad reorder array: " + java.util.Arrays.toString(reorder));
        }
        return new CvmHandles.Of(newType, a -> {
            Object[] all = new Object[order.length];
            for (int i = 0; i < all.length; i++) {
                all[i] = a[order[i]];
            }
            return target.call(all);
        });
    }

    public static MethodHandle collectArguments(MethodHandle target, int pos, MethodHandle filter) {
        boolean value = filter.type().returnType() != void.class;
        int n = filter.type().parameterCount();
        MethodType t = value ? target.type().dropParameterTypes(pos, pos + 1) : target.type();
        return new CvmHandles.Of(t.insertParameterTypes(pos, filter.type().parameterList()), a -> {
            Object r = filter.call(part(a, pos, pos + n));
            Object[] all = new Object[a.length - n + (value ? 1 : 0)];
            System.arraycopy(a, 0, all, 0, pos);
            if (value) {
                all[pos] = r;
            }
            System.arraycopy(a, pos + n, all, pos + (value ? 1 : 0), a.length - pos - n);
            return target.call(all);
        });
    }

    public static MethodHandle foldArguments(MethodHandle target, MethodHandle combiner) {
        return foldArguments(target, 0, combiner);
    }

    public static MethodHandle foldArguments(MethodHandle target, int pos, MethodHandle combiner) {
        boolean value = combiner.type().returnType() != void.class;
        int n = combiner.type().parameterCount();
        return new CvmHandles.Of(value ? target.type().dropParameterTypes(pos, pos + 1) : target.type(), a -> {
            Object r = combiner.call(part(a, pos, pos + n));
            if (!value) {
                return target.call(a);
            }
            Object[] all = new Object[a.length + 1];
            System.arraycopy(a, 0, all, 0, pos);
            all[pos] = r;
            System.arraycopy(a, pos, all, pos + 1, a.length - pos);
            return target.call(all);
        });
    }

    public static MethodHandle catchException(MethodHandle target, Class<? extends Throwable> exType, MethodHandle handler) {
        int n = handler.type().parameterCount() - 1;
        return new CvmHandles.Of(target.type(), a -> {
            try {
                return target.call(a);
            } catch (Throwable t) {
                if (!exType.isInstance(t)) {
                    throw t;
                }
                Object[] all = new Object[n + 1];
                all[0] = t;
                System.arraycopy(a, 0, all, 1, n);
                return handler.call(all);
            }
        });
    }

    public static MethodHandle tryFinally(MethodHandle target, MethodHandle cleanup) {
        boolean value = target.type().returnType() != void.class;
        int n = cleanup.type().parameterCount();
        return new CvmHandles.Of(target.type(), a -> {
            Throwable thrown = null;
            Object result = MethodHandle.zero(target.type().returnType());
            try {
                result = target.call(a);
            } catch (Throwable t) {
                thrown = t;
            }
            Object[] all = new Object[n];
            all[0] = thrown;
            int lead = value ? 2 : 1;
            if (value) {
                all[1] = result;
            }
            System.arraycopy(a, 0, all, lead, n - lead);
            result = cleanup.call(all);
            if (thrown != null) {
                throw thrown;
            }
            return result;
        });
    }

    public static MethodHandle invoker(MethodType type) {
        return new CvmHandles.Of(type.insertParameterTypes(0, MethodHandle.class),
                a -> ((MethodHandle) a[0]).asType(type).call(part(a, 1, a.length)));
    }

    public static MethodHandle exactInvoker(MethodType type) {
        return new CvmHandles.Of(type.insertParameterTypes(0, MethodHandle.class), a -> {
            MethodHandle h = (MethodHandle) a[0];
            if (!h.type().equals(type)) {
                throw new WrongMethodTypeException("handle's method type " + h.type() + " but found " + type);
            }
            return h.call(part(a, 1, a.length));
        });
    }

    public static MethodHandle spreadInvoker(MethodType type, int leadingArgCount) {
        return invoker(type).asSpreader(Object[].class, type.parameterCount() - leadingArgCount);
    }

    public static MethodHandle constant(Class<?> type, Object value) {
        if (type == void.class) {
            throw new IllegalArgumentException("void type");
        }
        Object v = type.isPrimitive() ? MethodHandle.convert(value, MethodType.wrapper(type), type)
                : MethodHandle.convert(value, Object.class, type);
        return new CvmHandles.Constant(MethodType.methodType(type), v, false);
    }

    public static MethodHandle identity(Class<?> type) {
        if (type == void.class) {
            throw new IllegalArgumentException("void type");
        }
        return new CvmHandles.Constant(MethodType.methodType(type, type), null, true);
    }

    public static MethodHandle insertArguments(MethodHandle target, int pos, Object... values) {
        MethodType t = target.type();
        if (pos < 0 || pos + values.length > t.parameterCount()) {
            throw new IllegalArgumentException("too many values to insert");
        }
        Object[] converted = new Object[values.length];
        for (int i = 0; i < values.length; i++) {
            Class<?> p = t.parameterType(pos + i);
            converted[i] = MethodHandle.convert(values[i], p.isPrimitive() ? MethodType.wrapper(p) : Object.class, p);
        }
        return new CvmHandles.Inserted(target, pos, converted);
    }

    public static MethodHandle dropArguments(MethodHandle target, int pos, Class<?>... valueTypes) {
        return new CvmHandles.Dropped(target, pos, valueTypes.clone());
    }

    public static MethodHandle dropArguments(MethodHandle target, int pos, List<Class<?>> valueTypes) {
        return new CvmHandles.Dropped(target, pos, valueTypes.toArray(new Class<?>[0]));
    }

    public static MethodHandle filterReturnValue(MethodHandle target, MethodHandle filter) {
        Class<?> r = target.type().returnType();
        MethodType f = filter.type();
        boolean ok = r == void.class ? f.parameterCount() == 0 : f.parameterCount() == 1 && f.parameterType(0) == r;
        if (!ok) {
            throw new IllegalArgumentException("target and filter types do not match: " + target.type() + ", " + f);
        }
        return new CvmHandles.FilteredReturn(target, filter);
    }

    public static MethodHandle filterArguments(MethodHandle target, int pos, MethodHandle... filters) {
        MethodType t = target.type();
        for (int i = 0; i < filters.length; i++) {
            MethodHandle f = filters[i];
            if (f == null) {
                continue;
            }
            MethodType ft = f.type();
            if (ft.parameterCount() != 1 || ft.returnType() != t.parameterType(pos + i)) {
                throw new IllegalArgumentException("target and filter types do not match: " + t + ", " + ft);
            }
            t = t.changeParameterType(pos + i, ft.parameterType(0));
        }
        return new CvmHandles.FilteredArguments(target, pos, filters.clone(), t);
    }

    public static MethodHandle guardWithTest(MethodHandle test, MethodHandle target, MethodHandle fallback) {
        MethodType g = test.type();
        if (g.returnType() != boolean.class || !target.type().equals(fallback.type())) {
            throw new IllegalArgumentException("target and fallback types must match: " + target.type() + " != "
                    + fallback.type());
        }
        return new CvmHandles.Guard(test, target, fallback);
    }

    public static final class Lookup {
        public static final int PUBLIC = Modifier.PUBLIC;
        public static final int PRIVATE = Modifier.PRIVATE;
        public static final int PROTECTED = Modifier.PROTECTED;
        public static final int PACKAGE = Modifier.STATIC;

        private final Class<?> lookupClass;

        Lookup(Class<?> lookupClass) {
            this.lookupClass = lookupClass;
        }

        public Class<?> findClass(String targetName) throws ClassNotFoundException, IllegalAccessException {
            return Class.forName(targetName, false, lookupClass.getClassLoader());
        }

        public <T> Class<T> accessClass(Class<T> targetClass) throws IllegalAccessException {
            return targetClass;
        }

        public Class<?> defineClass(byte[] bytes) throws IllegalAccessException {
            throw new UnsupportedOperationException("a native image defines no classes");
        }

        public Class<?> previousLookupClass() {
            return null;
        }

        public boolean hasFullPrivilegeAccess() {
            return true;
        }

        @Deprecated
        public boolean hasPrivateAccess() {
            return true;
        }

        public Lookup dropLookupMode(int modeToDrop) {
            return this;
        }

        public MethodHandle bind(Object receiver, String name, MethodType type)
                throws NoSuchMethodException, IllegalAccessException {
            return findVirtual(receiver.getClass(), name, type).bindTo(receiver);
        }

        public Class<?> lookupClass() {
            return lookupClass;
        }

        public Lookup in(Class<?> requestedLookupClass) {
            return new Lookup(requestedLookupClass);
        }

        public String toString() {
            return lookupClass.getName();
        }

        public VarHandle findVarHandle(Class<?> recv, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(recv, name, type, false, "getField");
            return new CvmVarHandles.Field(recv, type, e.offset, e.index, false);
        }

        public VarHandle findStaticVarHandle(Class<?> decl, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(decl, name, type, true, "getStatic");
            return new CvmVarHandles.Field(decl, type, -1, e.index, true);
        }

        public <T> Class<T> ensureInitialized(Class<T> targetClass) {
            try {
                CvmReflect.forName(targetClass.getName(), true);
            } catch (ClassNotFoundException e) {
                // Reflection does not know it, so it initializes on first use.
            }
            return targetClass;
        }

        public VarHandle unreflectVarHandle(Field f) throws IllegalAccessException {
            boolean s = Modifier.isStatic(f.getModifiers());
            try {
                return s ? findStaticVarHandle(f.getDeclaringClass(), f.getName(), f.getType())
                        : findVarHandle(f.getDeclaringClass(), f.getName(), f.getType());
            } catch (NoSuchFieldException e) {
                throw new IllegalAccessException(e.getMessage());
            }
        }

        public int lookupModes() {
            return PUBLIC | PRIVATE | PROTECTED | PACKAGE;
        }

        /** The member `name desc` of `refc` or its registered supertypes. */
        private static CvmReflect.Entry find(Class<?> refc, String name, String desc, boolean field) {
            CvmReflect.members(refc);
            for (Class<?> c = refc; c != null; c = c.getSuperclass()) {
                CvmReflect.Entry e = declared(c, name, desc, field);
                if (e != null) {
                    return e;
                }
                if (!field) {
                    for (Class<?> i : c.getInterfaces()) {
                        e = declared(i, name, desc, false);
                        if (e != null) {
                            return e;
                        }
                    }
                }
            }
            return null;
        }

        private static CvmReflect.Entry declared(Class<?> c, String name, String desc, boolean field) {
            if (!CvmReflect.isRegistered(c)) {
                return null;
            }
            for (CvmReflect.Entry e : CvmReflect.members(c)) {
                if (e.usable && e.field == field && e.name.equals(name) && e.desc.equals(desc)) {
                    return e;
                }
            }
            return null;
        }

        private static CvmReflect.Entry method(Class<?> refc, String name, MethodType type, boolean isStatic,
                String kind) throws NoSuchMethodException, IllegalAccessException {
            CvmReflect.Entry e = find(refc, name, type.toMethodDescriptorString(), false);
            String what = "no such method: " + refc.getName() + "." + name + type + "/" + kind;
            if (e == null) {
                throw new NoSuchMethodException(what);
            }
            if (Modifier.isStatic(e.flags) != isStatic) {
                throw new IllegalAccessException(what);
            }
            return e;
        }

        public MethodHandle findVirtual(Class<?> refc, String name, MethodType type)
                throws NoSuchMethodException, IllegalAccessException {
            CvmReflect.Entry e = method(refc, name, type, false,
                    refc.isInterface() ? "invokeInterface" : "invokeVirtual");
            return new CvmHandles.Direct(type.insertParameterTypes(0, refc), e.index, CvmHandles.VIRTUAL).withVarargs((e.flags & 0x0080) != 0);
        }

        public MethodHandle findStatic(Class<?> refc, String name, MethodType type)
                throws NoSuchMethodException, IllegalAccessException {
            CvmReflect.Entry e = method(refc, name, type, true, "invokeStatic");
            return new CvmHandles.Direct(type, e.index, CvmHandles.STATIC).withVarargs((e.flags & 0x0080) != 0);
        }

        public MethodHandle findConstructor(Class<?> refc, MethodType type)
                throws NoSuchMethodException, IllegalAccessException {
            CvmReflect.members(refc);
            CvmReflect.Entry e = declared(refc, "<init>", type.toMethodDescriptorString(), false);
            if (e == null) {
                throw new NoSuchMethodException(
                        "no such constructor: " + refc.getName() + ".<init>" + type + "/newInvokeSpecial");
            }
            return new CvmHandles.Direct(type.changeReturnType(refc), e.index, CvmHandles.STATIC).withVarargs((e.flags & 0x0080) != 0);
        }

        private static CvmReflect.Entry field(Class<?> refc, String name, Class<?> type, boolean isStatic,
                String kind) throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = find(refc, name, type.descriptorString(), true);
            String what = "no such field: " + refc.getName() + "." + name + "/" + type.getName() + "/" + kind;
            if (e == null) {
                throw new NoSuchFieldException(what);
            }
            if (Modifier.isStatic(e.flags) != isStatic) {
                throw new IllegalAccessException(what);
            }
            return e;
        }

        public MethodHandle findGetter(Class<?> refc, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(refc, name, type, false, "getField");
            return new CvmHandles.Direct(MethodType.methodType(type, refc), e.index, CvmHandles.GET);
        }

        public MethodHandle findSetter(Class<?> refc, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(refc, name, type, false, "putField");
            return new CvmHandles.Direct(MethodType.methodType(void.class, refc, type), e.index, CvmHandles.PUT);
        }

        public MethodHandle findStaticGetter(Class<?> refc, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(refc, name, type, true, "getStatic");
            return new CvmHandles.Direct(MethodType.methodType(type), e.index, CvmHandles.GET_STATIC);
        }

        public MethodHandle findStaticSetter(Class<?> refc, String name, Class<?> type)
                throws NoSuchFieldException, IllegalAccessException {
            CvmReflect.Entry e = field(refc, name, type, true, "putStatic");
            return new CvmHandles.Direct(MethodType.methodType(void.class, type), e.index, CvmHandles.PUT_STATIC);
        }

        public MethodHandle unreflect(Method m) throws IllegalAccessException {
            MethodType t = MethodType.methodType(m.getReturnType(), m.getParameterTypes());
            if (Modifier.isStatic(m.getModifiers())) {
                return new CvmHandles.Direct(t, m.cvmMember(), CvmHandles.STATIC).withVarargs(m.isVarArgs());
            }
            return new CvmHandles.Direct(t.insertParameterTypes(0, m.getDeclaringClass()), m.cvmMember(),
                    CvmHandles.VIRTUAL).withVarargs(m.isVarArgs());
        }

        public MethodHandle unreflectConstructor(Constructor<?> c) throws IllegalAccessException {
            MethodType t = MethodType.methodType(c.getDeclaringClass(), c.getParameterTypes());
            return new CvmHandles.Direct(t, c.cvmMember(), CvmHandles.STATIC).withVarargs(c.isVarArgs());
        }

        public MethodHandle unreflectGetter(Field f) throws IllegalAccessException {
            boolean s = Modifier.isStatic(f.getModifiers());
            MethodType t = s ? MethodType.methodType(f.getType())
                    : MethodType.methodType(f.getType(), f.getDeclaringClass());
            return new CvmHandles.Direct(t, f.cvmMember(), s ? CvmHandles.GET_STATIC : CvmHandles.GET);
        }

        public MethodHandle unreflectSetter(Field f) throws IllegalAccessException {
            boolean s = Modifier.isStatic(f.getModifiers());
            MethodType t = s ? MethodType.methodType(void.class, f.getType())
                    : MethodType.methodType(void.class, f.getDeclaringClass(), f.getType());
            return new CvmHandles.Direct(t, f.cvmMember(), s ? CvmHandles.PUT_STATIC : CvmHandles.PUT);
        }
    }

    public static VarHandle arrayElementVarHandle(Class<?> arrayClass) {
        if (!arrayClass.isArray()) {
            throw new IllegalArgumentException("not an array type: " + arrayClass.getSimpleName());
        }
        return new CvmVarHandles.Elements(arrayClass);
    }

    public static VarHandle byteArrayViewVarHandle(Class<?> viewArrayClass, java.nio.ByteOrder byteOrder) {
        return new CvmVarHandles.Bytes(viewArrayClass.getComponentType(), byteOrder == java.nio.ByteOrder.BIG_ENDIAN);
    }
}
