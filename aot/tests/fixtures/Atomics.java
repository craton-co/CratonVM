// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;

// VarHandle updates of the fields that are not int, long or references.
public class Atomics {
    volatile boolean flag;
    byte b = 120;
    short s = -2;
    char c = 'a';
    float f = 1.5f;
    double d = -0.0;
    static boolean once;
    static byte sb = -128;

    static final VarHandle FLAG, B, S, C, F, D, ONCE, SB;

    static {
        try {
            MethodHandles.Lookup l = MethodHandles.lookup();
            FLAG = l.findVarHandle(Atomics.class, "flag", boolean.class);
            B = l.findVarHandle(Atomics.class, "b", byte.class);
            S = l.findVarHandle(Atomics.class, "s", short.class);
            C = l.findVarHandle(Atomics.class, "c", char.class);
            F = l.findVarHandle(Atomics.class, "f", float.class);
            D = l.findVarHandle(Atomics.class, "d", double.class);
            ONCE = l.findStaticVarHandle(Atomics.class, "once", boolean.class);
            SB = l.findStaticVarHandle(Atomics.class, "sb", byte.class);
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    public static void main(String[] args) {
        Atomics a = new Atomics();
        System.out.println(FLAG.compareAndSet(a, false, true) + " " + FLAG.compareAndSet(a, false, true) + " " + a.flag);
        System.out.println((boolean) FLAG.getAndSet(a, false) + " " + (boolean) FLAG.getAndBitwiseOr(a, true) + " " + a.flag);
        System.out.println((byte) B.getAndAdd(a, (byte) 10) + " " + a.b + " " + (byte) B.getAndBitwiseAnd(a, (byte) 15) + " " + a.b);
        System.out.println((short) S.compareAndExchange(a, (short) 1, (short) 5) + " " + a.s + " "
                + (short) S.compareAndExchange(a, (short) -2, (short) 5) + " " + a.s);
        System.out.println((char) C.getAndAdd(a, (char) 1) + " " + a.c + " " + (char) C.getAndSet(a, '￿') + " "
                + (int) (char) C.getAndAdd(a, (char) 2) + " " + (int) a.c);
        System.out.println((float) F.getAndAdd(a, 2.25f) + " " + a.f + " " + F.compareAndSet(a, 3.75f, -1f) + " " + a.f);
        System.out.println(D.compareAndSet(a, 0.0, 1.0) + " " + D.compareAndSet(a, -0.0, 1.0) + " "
                + (double) D.getAndAdd(a, 0.5) + " " + a.d);
        System.out.println(ONCE.compareAndSet(false, true) + " " + once + " " + (byte) SB.getAndAdd((byte) -1) + " " + sb);
    }
}
