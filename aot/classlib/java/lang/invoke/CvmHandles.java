// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.util.Arrays;
import jdk.internal.reflect.CvmReflect;

// Native-image method handle kinds (see MethodHandle): direct handles run a
// registered member through the reflective dispatcher
// (jdk.internal.reflect.CvmReflect); the others adapt another handle as the
// MethodHandles combinators do.
final class CvmHandles {
    private CvmHandles() {
    }

    /** What a direct handle does with its member. */
    static final int STATIC = 0;
    static final int VIRTUAL = 1;
    static final int GET = 2;
    static final int PUT = 3;
    static final int GET_STATIC = 4;
    static final int PUT_STATIC = 5;

    static final class Direct extends MethodHandle {
        private final int member;
        private final int kind;

        Direct(MethodType type, int member, int kind) {
            super(type);
            this.member = member;
            this.kind = kind;
        }

        Object call(Object[] a) {
            switch (kind) {
                case STATIC:
                    return CvmReflect.call(member, null, a);
                case VIRTUAL:
                    return CvmReflect.call(member, receiver(a[0]), Arrays.copyOfRange(a, 1, a.length));
                case GET:
                    return CvmReflect.call(member, receiver(a[0]), null);
                case PUT:
                    CvmReflect.set(member, receiver(a[0]), a[1]);
                    return null;
                case GET_STATIC:
                    return CvmReflect.call(member, null, null);
                default:
                    CvmReflect.set(member, null, a[0]);
                    return null;
            }
        }

        private static Object receiver(Object o) {
            if (o == null) {
                throw new NullPointerException();
            }
            return o;
        }
    }

    /** `asType`: converts arguments and result between types. */
    interface Body {
        Object call(Object[] args) throws Throwable;
    }

    /** A handle that runs `body`. */
    static final class Of extends MethodHandle {
        private final Body body;

        Of(MethodType type, Body body) {
            super(type);
            this.body = body;
        }

        Object call(Object[] args) throws Throwable {
            return body.call(args);
        }
    }

    /** `target` with its last arguments collected where a call has another number of them. */
    static final class Varargs extends MethodHandle {
        private final MethodHandle target;

        Varargs(MethodHandle target) {
            super(target.type());
            this.target = target;
        }

        Object call(Object[] args) throws Throwable {
            return target.call(args);
        }

        public boolean isVarargsCollector() {
            return true;
        }

        public MethodHandle asFixedArity() {
            return target;
        }

        public MethodHandle asType(MethodType newType) {
            MethodType t = type();
            int last = t.parameterCount() - 1;
            int given = newType.parameterCount();
            if (newType.equals(t)) {
                return this;
            }
            if (given == last + 1 && t.parameterType(last).isAssignableFrom(newType.parameterType(last))) {
                return target.asType(newType);
            }
            return target.asCollector(t.parameterType(last), Math.max(given - last, 0)).asType(newType);
        }
    }

    static final class Adapter extends MethodHandle {
        private final MethodHandle target;

        Adapter(MethodHandle target, MethodType type) {
            super(type);
            this.target = target;
        }

        Object call(Object[] a) throws Throwable {
            MethodType from = type();
            MethodType to = target.type();
            Object[] args = new Object[a.length];
            for (int i = 0; i < a.length; i++) {
                args[i] = MethodHandle.convert(a[i], from.parameterType(i), to.parameterType(i));
            }
            return MethodHandle.convert(target.call(args), to.returnType(), from.returnType());
        }
    }

    /** `insertArguments`: fixed values at `pos`. */
    static final class Inserted extends MethodHandle {
        private final MethodHandle target;
        private final int pos;
        private final Object[] values;

        Inserted(MethodHandle target, int pos, Object[] values) {
            super(target.type().dropParameterTypes(pos, pos + values.length));
            this.target = target;
            this.pos = pos;
            this.values = values;
        }

        Object call(Object[] a) throws Throwable {
            Object[] args = new Object[a.length + values.length];
            System.arraycopy(a, 0, args, 0, pos);
            System.arraycopy(values, 0, args, pos, values.length);
            System.arraycopy(a, pos, args, pos + values.length, a.length - pos);
            return target.call(args);
        }
    }

    /** `dropArguments`: ignored parameters at `pos`. */
    static final class Dropped extends MethodHandle {
        private final MethodHandle target;
        private final int pos;
        private final int count;

        Dropped(MethodHandle target, int pos, Class<?>[] types) {
            super(target.type().insertParameterTypes(pos, types));
            this.target = target;
            this.pos = pos;
            this.count = types.length;
        }

        Object call(Object[] a) throws Throwable {
            Object[] args = new Object[a.length - count];
            System.arraycopy(a, 0, args, 0, pos);
            System.arraycopy(a, pos + count, args, pos, a.length - pos - count);
            return target.call(args);
        }
    }

    /** `filterReturnValue`. */
    static final class FilteredReturn extends MethodHandle {
        private final MethodHandle target;
        private final MethodHandle filter;

        FilteredReturn(MethodHandle target, MethodHandle filter) {
            super(target.type().changeReturnType(filter.type().returnType()));
            this.target = target;
            this.filter = filter;
        }

        Object call(Object[] a) throws Throwable {
            Object r = target.call(a);
            return filter.call(target.type().returnType() == void.class ? new Object[0] : new Object[] {r});
        }
    }

    /** `filterArguments`: `filters[i]` (or null) applied to argument `pos + i`. */
    static final class FilteredArguments extends MethodHandle {
        private final MethodHandle target;
        private final int pos;
        private final MethodHandle[] filters;

        FilteredArguments(MethodHandle target, int pos, MethodHandle[] filters, MethodType type) {
            super(type);
            this.target = target;
            this.pos = pos;
            this.filters = filters;
        }

        Object call(Object[] a) throws Throwable {
            Object[] args = a.clone();
            for (int i = 0; i < filters.length; i++) {
                if (filters[i] != null) {
                    args[pos + i] = filters[i].call(new Object[] {a[pos + i]});
                }
            }
            return target.call(args);
        }
    }

    /** `guardWithTest`. */
    static final class Guard extends MethodHandle {
        private final MethodHandle test;
        private final MethodHandle target;
        private final MethodHandle fallback;

        Guard(MethodHandle test, MethodHandle target, MethodHandle fallback) {
            super(target.type());
            this.test = test;
            this.target = target;
            this.fallback = fallback;
        }

        Object call(Object[] a) throws Throwable {
            Object[] prefix = Arrays.copyOf(a, test.type().parameterCount());
            return ((Boolean) test.call(prefix)) ? target.call(a) : fallback.call(a);
        }
    }

    /** `constant` and `identity`. */
    static final class Constant extends MethodHandle {
        private final Object value;
        private final boolean identity;

        Constant(MethodType type, Object value, boolean identity) {
            super(type);
            this.value = value;
            this.identity = identity;
        }

        Object call(Object[] a) {
            return identity ? a[0] : value;
        }
    }
}
