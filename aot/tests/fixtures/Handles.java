// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.WrongMethodTypeException;
import java.util.List;

// Method handles over members registered in
// META-INF/native-image/handles/reachability-metadata.json: lookups,
// invokeExact and invoke with their type checks and conversions,
// invokeWithArguments, bound and adapted handles, field handles, and
// HotSpot's exceptions and messages.
public class Handles {
    public static class Point {
        static int count;
        int x;
        long y;

        Point(int x, long y) {
            this.x = x;
            this.y = y;
            count++;
        }

        int sum(int a, long b) {
            return (int) (x + y + a + b);
        }

        static String join(String a, Object b) {
            return a + "/" + b;
        }

        private String secret() {
            return "secret" + x;
        }

        void fail() {
            throw new IllegalStateException("failed " + x);
        }

        @Override
        public String toString() {
            return "Point(" + x + "," + y + ")";
        }
    }

    static boolean isEven(int v) {
        return v % 2 == 0;
    }

    static int half(int v) {
        return v / 2;
    }

    static int triple(int v) {
        return v * 3;
    }

    public static void main(String[] args) throws Throwable {
        MethodHandles.Lookup lookup = MethodHandles.lookup();
        MethodType t = MethodType.methodType(int.class, int.class, long.class);
        System.out.println(t + " " + t.toMethodDescriptorString() + " " + t.parameterCount() + " "
                + t.returnType() + " " + t.parameterType(1) + " " + t.parameterList());
        System.out.println(t.changeReturnType(void.class) + " " + t.insertParameterTypes(0, String.class) + " "
                + t.dropParameterTypes(0, 1) + " " + t.appendParameterTypes(Object.class) + " " + t.wrap() + " "
                + t.generic() + " " + t.hasPrimitives() + " "
                + t.equals(MethodType.methodType(int.class, new Class<?>[] {int.class, long.class})));
        System.out.println(MethodType.genericMethodType(2) + " " + MethodType.methodType(void.class));

        MethodHandle ctor = lookup.findConstructor(Point.class, MethodType.methodType(void.class, int.class, long.class));
        Point p = (Point) ctor.invokeExact(3, 4L);
        System.out.println(ctor.type() + " " + p + " " + Point.count);

        MethodHandle sum = lookup.findVirtual(Point.class, "sum", t);
        int r = (int) sum.invokeExact(p, 10, 20L);
        System.out.println(r + " " + sum + " " + sum.type());
        long widened = (long) sum.invoke(p, (short) 1, 2);
        Object boxed = sum.invoke(p, 1, 2L);
        System.out.println(widened + " " + boxed + " " + sum.invokeWithArguments(p, 5, 6L) + " "
                + sum.invokeWithArguments(List.of(p, 7, 8L)));

        MethodHandle join = lookup.findStatic(Point.class, "join",
                MethodType.methodType(String.class, String.class, Object.class));
        System.out.println((String) join.invokeExact("a", (Object) 42));

        MethodHandle bound = sum.bindTo(p);
        System.out.println(bound.type() + " " + (int) bound.invokeExact(1, 1L));
        MethodHandle inserted = MethodHandles.insertArguments(join, 0, "pre");
        System.out.println(inserted.type() + " " + (String) inserted.invokeExact((Object) "x"));
        MethodHandle dropped = MethodHandles.dropArguments(join, 1, int.class);
        System.out.println(dropped.type() + " " + (String) dropped.invokeExact("a", 9, (Object) "b"));
        MethodHandle length = lookup.findVirtual(String.class, "length", MethodType.methodType(int.class));
        MethodHandle filtered = MethodHandles.filterReturnValue(join, length);
        System.out.println(filtered.type() + " " + (int) filtered.invokeExact("ab", (Object) "cd"));
        MethodHandle half = lookup.findStatic(Handles.class, "half", MethodType.methodType(int.class, int.class));
        MethodHandle triple = lookup.findStatic(Handles.class, "triple", MethodType.methodType(int.class, int.class));
        MethodHandle even = lookup.findStatic(Handles.class, "isEven", MethodType.methodType(boolean.class, int.class));
        MethodHandle guard = MethodHandles.guardWithTest(even, half, triple);
        System.out.println((int) guard.invokeExact(10) + " " + (int) guard.invokeExact(7));
        MethodHandle argFiltered = MethodHandles.filterArguments(half, 0, triple);
        System.out.println((int) argFiltered.invokeExact(4));
        MethodHandle k = MethodHandles.constant(String.class, "k");
        MethodHandle id = MethodHandles.identity(int.class);
        System.out.println((String) k.invokeExact() + " " + (int) id.invokeExact(5) + " " + k.type() + " " + id.type());

        MethodHandle getX = lookup.findGetter(Point.class, "x", int.class);
        MethodHandle setX = lookup.findSetter(Point.class, "x", int.class);
        MethodHandle getCount = lookup.findStaticGetter(Point.class, "count", int.class);
        MethodHandle setCount = lookup.findStaticSetter(Point.class, "count", int.class);
        setX.invokeExact(p, 7);
        setCount.invokeExact(40);
        System.out.println((int) getX.invokeExact(p) + " " + (int) getCount.invokeExact() + " " + getX.type() + " "
                + setX.type() + " " + getCount.type() + " " + setCount.type());

        MethodHandle secret = lookup.findVirtual(Point.class, "secret", MethodType.methodType(String.class));
        System.out.println((String) secret.invokeExact(p));
        MethodHandle unreflected = lookup.unreflect(Point.class.getDeclaredMethod("sum", int.class, long.class));
        System.out.println(unreflected.type() + " " + unreflected.invoke(p, 0, 0L));
        MethodHandle generic = sum.asType(MethodType.genericMethodType(3));
        System.out.println(generic.type() + " " + generic.invokeExact((Object) p, (Object) 1, (Object) 1L));

        try {
            int bad = (int) sum.invokeExact(p, 1, 2);
            System.out.println(bad);
        } catch (WrongMethodTypeException e) {
            System.out.println("WrongMethodTypeException " + e.getMessage());
        }
        try {
            String bad = (String) join.invoke(1, 2);
            System.out.println(bad);
        } catch (WrongMethodTypeException e) {
            System.out.println("WrongMethodTypeException " + e.getMessage());
        } catch (ClassCastException e) {
            System.out.println("ClassCastException " + e.getMessage());
        }
        try {
            Object bad = generic.invokeExact((Object) "no", (Object) 1, (Object) 1L);
            System.out.println(bad);
        } catch (ClassCastException e) {
            System.out.println("ClassCastException " + e.getMessage());
        }
        try {
            lookup.findVirtual(Point.class, "nope", MethodType.methodType(void.class));
        } catch (NoSuchMethodException e) {
            System.out.println("NoSuchMethodException " + e.getMessage());
        }
        try {
            lookup.findStatic(Point.class, "sum", t);
        } catch (IllegalAccessException e) {
            System.out.println("IllegalAccessException " + e.getMessage());
        }
        try {
            lookup.findGetter(Point.class, "missing", int.class);
        } catch (NoSuchFieldException e) {
            System.out.println("NoSuchFieldException " + e.getMessage());
        }
        try {
            MethodHandle fail = lookup.findVirtual(Point.class, "fail", MethodType.methodType(void.class));
            fail.invokeExact(p);
        } catch (IllegalStateException e) {
            System.out.println("IllegalStateException " + e.getMessage());
        }
        try {
            sum.invokeWithArguments(p, 1);
        } catch (WrongMethodTypeException e) {
            System.out.println("WrongMethodTypeException " + e.getMessage());
        }
    }
}
