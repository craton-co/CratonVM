// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.util.List;
import java.util.Objects;
import jdk.internal.misc.Unsafe;
import jdk.internal.reflect.CvmReflect;

// Native-image field var handles (see VarHandle): instance fields through
// Unsafe at the field's offset, static fields through the reflective
// dispatcher, their read-modify-writes under one lock.
final class CvmVarHandles {
    private CvmVarHandles() {
    }

    private static final Unsafe U = Unsafe.getUnsafe();

    /** Operations of VarHandle.cvmAccess. */
    static final int GET = 0;
    static final int SET = 1;
    static final int CAS = 2;
    static final int CAE = 3;
    static final int GET_AND_SET = 4;
    static final int GET_AND_ADD = 5;
    static final int OR = 6;
    static final int AND = 7;
    static final int XOR = 8;

    static final class Field extends VarHandle {
        private final Class<?> holder;
        private final Class<?> type;
        private final long offset;
        private final int member;
        private final boolean isStatic;

        Field(Class<?> holder, Class<?> type, long offset, int member, boolean isStatic) {
            super(type, isStatic ? List.of() : List.of(holder));
            this.holder = holder;
            this.type = type;
            this.offset = offset;
            this.member = member;
            this.isStatic = isStatic;
        }

        Object cvmAccess(Object[] a, int op) {
            Object result = access(a, op);
            if (op == SET) {
                // As a volatile store.
                U.fullFence();
            }
            return result;
        }

        private Object access(Object[] a, int op) {
            if (isStatic) {
                return staticAccess(a, op);
            }
            Object o = Objects.requireNonNull(a[0]);
            if (!holder.isInstance(o)) {
                throw new ClassCastException("Cannot cast " + o.getClass().getName() + " to " + holder.getName());
            }
            if (type == int.class) {
                return ints(o, offset, a, op);
            }
            if (type == long.class) {
                return longs(o, offset, a, op);
            }
            if (!type.isPrimitive()) {
                return refs(o, offset, type, a, op);
            }
            if (op == GET) {
                return CvmReflect.call(member, o, null);
            }
            if (op == SET) {
                CvmReflect.set(member, o, a[1]);
                return null;
            }
            return bits(o, a, op);
        }

        /** Updates of the other primitive fields, on the bits of their slot. */
        private Object bits(Object o, Object[] a, int op) {
            boolean wide = type == double.class;
            long x = toBits(a[1]);
            if (op == CAS) {
                return swap(o, wide, x, toBits(a[2]));
            }
            while (true) {
                long cur = wide ? U.getLong(o, offset) : U.getInt(o, offset);
                if (op == CAE && cur != x) {
                    return fromBits(cur);
                }
                long next = op == CAE ? toBits(a[2]) : op == GET_AND_SET ? x : updateBits(cur, x, op);
                if (swap(o, wide, cur, next)) {
                    return fromBits(cur);
                }
            }
        }

        private boolean swap(Object o, boolean wide, long expected, long x) {
            return wide
                    ? U.compareAndSetLong(o, offset, expected, x)
                    : U.compareAndSetInt(o, offset, (int) expected, (int) x);
        }

        private long toBits(Object v) {
            if (type == boolean.class) {
                return (Boolean) v ? 1 : 0;
            }
            if (type == char.class) {
                return (Character) v;
            }
            if (type == float.class) {
                return Float.floatToRawIntBits((Float) v);
            }
            if (type == double.class) {
                return Double.doubleToRawLongBits((Double) v);
            }
            return type == byte.class ? (Byte) v : (Short) v;
        }

        private Object fromBits(long b) {
            if (type == boolean.class) {
                return b != 0;
            }
            if (type == char.class) {
                return (char) b;
            }
            if (type == float.class) {
                return Float.intBitsToFloat((int) b);
            }
            if (type == double.class) {
                return Double.longBitsToDouble(b);
            }
            if (type == byte.class) {
                return (byte) b;
            }
            return (short) b;
        }

        private long updateBits(long x, long y, int op) {
            boolean floating = type == float.class || type == double.class;
            if (op == GET_AND_ADD ? type == boolean.class : floating) {
                throw new UnsupportedOperationException();
            }
            if (op != GET_AND_ADD) {
                return op == OR ? x | y : op == AND ? x & y : x ^ y;
            }
            if (type == float.class) {
                return toBits((Float) fromBits(x) + (Float) fromBits(y));
            }
            if (type == double.class) {
                return toBits((Double) fromBits(x) + (Double) fromBits(y));
            }
            // Wrapped to the type.
            return toBits(fromBits(x + y));
        }

        /** Static fields: plain reads and writes, updates under one lock. */
        private Object staticAccess(Object[] a, int op) {
            if (op == GET) {
                return CvmReflect.call(member, null, null);
            }
            if (op == SET) {
                CvmReflect.set(member, null, a[0]);
                return null;
            }
            synchronized (CvmVarHandles.class) {
                Object cur = CvmReflect.call(member, null, null);
                switch (op) {
                    case CAS:
                    case CAE: {
                        boolean same = type.isPrimitive() ? cur.equals(a[0]) : cur == a[0];
                        if (same) {
                            CvmReflect.set(member, null, a[1]);
                        }
                        return op == CAS ? (Object) same : cur;
                    }
                    case GET_AND_SET:
                        CvmReflect.set(member, null, a[0]);
                        return cur;
                    default:
                        CvmReflect.set(member, null, update(cur, a[0], op));
                        return cur;
                }
            }
        }

        private Object update(Object cur, Object v, int op) {
            if (type == int.class) {
                int x = (Integer) cur;
                int y = (Integer) v;
                return op == GET_AND_ADD ? x + y : op == OR ? x | y : op == AND ? x & y : x ^ y;
            }
            if (type == long.class) {
                long x = (Long) cur;
                long y = (Long) v;
                return op == GET_AND_ADD ? x + y : op == OR ? x | y : op == AND ? x & y : x ^ y;
            }
            return fromBits(updateBits(toBits(cur), toBits(v), op));
        }
    }

    private static Object ints(Object o, long offset, Object[] a, int op) {
        switch (op) {
            case GET:
                return U.getInt(o, offset);
            case SET:
                U.putInt(o, offset, (Integer) a[1]);
                return null;
            case CAS:
                return U.compareAndSetInt(o, offset, (Integer) a[1], (Integer) a[2]);
            case CAE:
                return U.compareAndExchangeInt(o, offset, (Integer) a[1], (Integer) a[2]);
            case GET_AND_SET:
                return U.getAndSetInt(o, offset, (Integer) a[1]);
            case GET_AND_ADD:
                return U.getAndAddInt(o, offset, (Integer) a[1]);
            case OR:
                return U.getAndBitwiseOrInt(o, offset, (Integer) a[1]);
            case AND:
                return U.getAndBitwiseAndInt(o, offset, (Integer) a[1]);
            default:
                return U.getAndBitwiseXorInt(o, offset, (Integer) a[1]);
        }
    }

    private static Object longs(Object o, long offset, Object[] a, int op) {
        switch (op) {
            case GET:
                return U.getLong(o, offset);
            case SET:
                U.putLong(o, offset, (Long) a[1]);
                return null;
            case CAS:
                return U.compareAndSetLong(o, offset, (Long) a[1], (Long) a[2]);
            case CAE:
                return U.compareAndExchangeLong(o, offset, (Long) a[1], (Long) a[2]);
            case GET_AND_SET:
                return U.getAndSetLong(o, offset, (Long) a[1]);
            case GET_AND_ADD:
                return U.getAndAddLong(o, offset, (Long) a[1]);
            case OR:
                return U.getAndBitwiseOrLong(o, offset, (Long) a[1]);
            case AND:
                return U.getAndBitwiseAndLong(o, offset, (Long) a[1]);
            default:
                return U.getAndBitwiseXorLong(o, offset, (Long) a[1]);
        }
    }

    private static Object refs(Object o, long offset, Class<?> type, Object[] a, int op) {
        switch (op) {
            case GET:
                return U.getReference(o, offset);
            case SET:
                U.putReference(o, offset, cast(type, a[1]));
                return null;
            case CAS:
                return U.compareAndSetReference(o, offset, a[1], cast(type, a[2]));
            case CAE:
                return U.compareAndExchangeReference(o, offset, a[1], cast(type, a[2]));
            case GET_AND_SET:
                return U.getAndSetReference(o, offset, cast(type, a[1]));
            default:
                throw new UnsupportedOperationException("numeric access to a reference field");
        }
    }

    private static Object cast(Class<?> type, Object v) {
        if (v != null && !type.isInstance(v)) {
            throw new ClassCastException("Cannot cast " + v.getClass().getName() + " to " + type.getName());
        }
        return v;
    }

    /** Array elements: coordinates are the array and the index. */
    static final class Elements extends VarHandle {
        private final Class<?> arrayClass;
        private final Class<?> type;

        Elements(Class<?> arrayClass) {
            super(arrayClass.getComponentType(), List.of(arrayClass, int.class));
            this.arrayClass = arrayClass;
            this.type = arrayClass.getComponentType();
        }

        Object cvmAccess(Object[] a, int op) {
            Object array = Objects.requireNonNull(a[0]);
            if (!arrayClass.isInstance(array)) {
                throw new ClassCastException("Cannot cast " + array.getClass().getName() + " to " + arrayClass.getName());
            }
            int i = Objects.checkIndex((Integer) a[1], java.lang.reflect.Array.getLength(array));
            Object[] values = {array, a.length > 2 ? a[2] : null, a.length > 3 ? a[3] : null};
            Object result;
            if (type == int.class) {
                result = ints(array, Unsafe.ARRAY_INT_BASE_OFFSET + 4L * i, values, op);
            } else if (type == long.class) {
                result = longs(array, Unsafe.ARRAY_LONG_BASE_OFFSET + 8L * i, values, op);
            } else if (!type.isPrimitive()) {
                result = refs(array, Unsafe.ARRAY_OBJECT_BASE_OFFSET + 8L * i, type, values, op);
            } else if (op == GET) {
                return java.lang.reflect.Array.get(array, i);
            } else if (op == SET) {
                java.lang.reflect.Array.set(array, i, a[2]);
                result = null;
            } else {
                // shortcut: no atomic updates of byte, short, char, boolean, float and double elements.
                throw new UnsupportedOperationException("atomic update of a " + type.getName() + " array element");
            }
            if (op == SET) {
                U.fullFence();
            }
            return result;
        }
    }

    /** A `byte[]` read as wider values: coordinates are the array and the byte index. */
    static final class Bytes extends VarHandle {
        private final Class<?> type;
        private final boolean big;

        Bytes(Class<?> type, boolean big) {
            super(type, List.of(byte[].class, int.class));
            this.type = type;
            this.big = big;
        }

        Object cvmAccess(Object[] a, int op) {
            byte[] b = (byte[]) Objects.requireNonNull(a[0]);
            int size = type == long.class || type == double.class ? 8 : type == int.class || type == float.class ? 4 : 2;
            long at = Unsafe.ARRAY_BYTE_BASE_OFFSET
                    + (long) Objects.checkIndex((Integer) a[1], Math.max(b.length - size + 1, 0));
            if (op == GET) {
                if (type == int.class) {
                    return U.getIntUnaligned(b, at, big);
                }
                if (type == long.class) {
                    return U.getLongUnaligned(b, at, big);
                }
                if (type == short.class) {
                    return U.getShortUnaligned(b, at, big);
                }
                if (type == char.class) {
                    return U.getCharUnaligned(b, at, big);
                }
                return type == float.class ? (Object) Float.intBitsToFloat(U.getIntUnaligned(b, at, big))
                        : (Object) Double.longBitsToDouble(U.getLongUnaligned(b, at, big));
            }
            if (op != SET) {
                // shortcut: no atomic updates through a view.
                throw new UnsupportedOperationException("atomic update through a byte array view");
            }
            if (type == int.class) {
                U.putIntUnaligned(b, at, (Integer) a[2], big);
            } else if (type == long.class) {
                U.putLongUnaligned(b, at, (Long) a[2], big);
            } else if (type == short.class) {
                U.putShortUnaligned(b, at, (Short) a[2], big);
            } else if (type == char.class) {
                U.putCharUnaligned(b, at, (Character) a[2], big);
            } else if (type == float.class) {
                U.putIntUnaligned(b, at, Float.floatToRawIntBits((Float) a[2]), big);
            } else {
                U.putLongUnaligned(b, at, Double.doubleToRawLongBits((Double) a[2]), big);
            }
            return null;
        }
    }
}
