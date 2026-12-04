// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.invoke;

import java.util.List;

// Native-image substitute (aot/src/classlib.rs): a variable handle is a
// field accessor (CvmVarHandles). The compiler lowers every access-mode
// call site (get, set, compareAndSet, getAndAdd, ... and their memory-order
// variants) to cvmAccess with the coordinates and values boxed in an
// Object[] and the operation (aot/src/classlib.rs Polymorphic::Access).
// Every memory order is the strongest one. On x86-64 only the full fence
// needs an instruction.
//
// shortcut: field, array and byte-array view handles (no byte-buffer views), no
// access-mode type checks beyond the field's own conversions.
public abstract class VarHandle {
    private final Class<?> varType;
    private final List<Class<?>> coordinates;

    VarHandle(Class<?> varType, List<Class<?>> coordinates) {
        this.varType = varType;
        this.coordinates = coordinates;
    }

    /** Run operation `op` with the boxed coordinates and values `args`. */
    abstract Object cvmAccess(Object[] args, int op);

    public enum AccessMode {
        GET("get", 0),
        SET("set", 1),
        GET_VOLATILE("getVolatile", 0),
        SET_VOLATILE("setVolatile", 1),
        GET_ACQUIRE("getAcquire", 0),
        SET_RELEASE("setRelease", 1),
        GET_OPAQUE("getOpaque", 0),
        SET_OPAQUE("setOpaque", 1),
        COMPARE_AND_SET("compareAndSet", 2),
        COMPARE_AND_EXCHANGE("compareAndExchange", 3),
        COMPARE_AND_EXCHANGE_ACQUIRE("compareAndExchangeAcquire", 3),
        COMPARE_AND_EXCHANGE_RELEASE("compareAndExchangeRelease", 3),
        WEAK_COMPARE_AND_SET_PLAIN("weakCompareAndSetPlain", 2),
        WEAK_COMPARE_AND_SET("weakCompareAndSet", 2),
        WEAK_COMPARE_AND_SET_ACQUIRE("weakCompareAndSetAcquire", 2),
        WEAK_COMPARE_AND_SET_RELEASE("weakCompareAndSetRelease", 2),
        GET_AND_SET("getAndSet", 4),
        GET_AND_SET_ACQUIRE("getAndSetAcquire", 4),
        GET_AND_SET_RELEASE("getAndSetRelease", 4),
        GET_AND_ADD("getAndAdd", 5),
        GET_AND_ADD_ACQUIRE("getAndAddAcquire", 5),
        GET_AND_ADD_RELEASE("getAndAddRelease", 5),
        GET_AND_BITWISE_OR("getAndBitwiseOr", 6),
        GET_AND_BITWISE_OR_RELEASE("getAndBitwiseOrRelease", 6),
        GET_AND_BITWISE_OR_ACQUIRE("getAndBitwiseOrAcquire", 6),
        GET_AND_BITWISE_AND("getAndBitwiseAnd", 7),
        GET_AND_BITWISE_AND_RELEASE("getAndBitwiseAndRelease", 7),
        GET_AND_BITWISE_AND_ACQUIRE("getAndBitwiseAndAcquire", 7),
        GET_AND_BITWISE_XOR("getAndBitwiseXor", 8),
        GET_AND_BITWISE_XOR_RELEASE("getAndBitwiseXorRelease", 8),
        GET_AND_BITWISE_XOR_ACQUIRE("getAndBitwiseXorAcquire", 8);

        private final String methodName;
        /** Of {@link VarHandle#cvmAccess}. */
        final int op;

        AccessMode(String methodName, int op) {
            this.methodName = methodName;
            this.op = op;
        }

        public String methodName() {
            return methodName;
        }

        public static AccessMode valueFromMethodName(String methodName) {
            for (AccessMode m : values()) {
                if (m.methodName.equals(methodName)) {
                    return m;
                }
            }
            throw new IllegalArgumentException("No AccessMode value for method name " + methodName);
        }
    }

    public MethodType accessModeType(AccessMode accessMode) {
        int op = accessMode.op;
        MethodType t = MethodType.methodType(op == CvmVarHandles.SET ? void.class
                : op == CvmVarHandles.CAS ? boolean.class : varType, coordinates);
        int values = op == CvmVarHandles.GET ? 0 : op == CvmVarHandles.CAS || op == CvmVarHandles.CAE ? 2 : 1;
        for (int i = 0; i < values; i++) {
            t = t.insertParameterTypes(t.parameterCount(), varType);
        }
        return t;
    }

    public boolean isAccessModeSupported(AccessMode accessMode) {
        return true;
    }

    public boolean hasInvokeExactBehavior() {
        return false;
    }

    public MethodHandle toMethodHandle(AccessMode accessMode) {
        return new CvmHandles.Of(accessModeType(accessMode), a -> cvmAccess(a, accessMode.op));
    }

    public Class<?> varType() {
        return varType;
    }

    public List<Class<?>> coordinateTypes() {
        return coordinates;
    }

    /** The access-mode types are not checked exactly either way. */
    public VarHandle withInvokeExactBehavior() {
        return this;
    }

    public VarHandle withInvokeBehavior() {
        return this;
    }

    public static void fullFence() {
        jdk.internal.misc.Unsafe.getUnsafe().fullFence();
    }

    public static void acquireFence() {
    }

    public static void releaseFence() {
    }

    public static void loadLoadFence() {
    }

    public static void storeStoreFence() {
    }

    public String toString() {
        return "VarHandle[varType=" + varType.getName() + ", coord=" + coordinates + "]";
    }
}
