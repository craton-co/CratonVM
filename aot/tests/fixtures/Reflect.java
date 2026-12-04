// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.Arrays;
import java.util.Comparator;

// Reflection over classes registered in
// META-INF/native-image/reflect/reachability-metadata.json: Class.forName,
// declared fields, methods and constructors, invocation with boxing and
// widening, field access, and HotSpot's exceptions and messages.
public class Reflect {
    public interface Shape {
        double area();
    }

    public static class Point implements Shape {
        public static int created;
        private static final String ORIGIN = "origin";
        public int x;
        protected long y;
        private String label = "p";
        final double weight = 1.5;

        public Point() {
            this(0, 0);
        }

        public Point(int x, long y) {
            this.x = x;
            this.y = y;
            created++;
        }

        private Point(String label) {
            this.label = label;
        }

        public double area() {
            return 0;
        }

        public int sum(int a, long b) {
            return (int) (x + y + a + b);
        }

        public static String join(String a, Object b) {
            return a + "/" + b;
        }

        private String label() {
            return label;
        }

        protected void fail(String why) throws java.io.IOException {
            throw new java.io.IOException(why);
        }

        @Override
        public String toString() {
            return "Point(" + x + "," + y + "," + label + ")";
        }
    }

    public static final class Square extends Point {
        public double side = 2;

        public Square() {
        }

        @Override
        public double area() {
            return side * side;
        }
    }

    static class Lazy {
        static {
            System.out.println("Lazy initialized");
        }

        static int value = 7;
    }

    public static void main(String[] args) throws Exception {
        Class<?> point = Class.forName("Reflect$Point");
        System.out.println(point.getName() + " " + point.getSimpleName() + " " + Modifier.toString(point.getModifiers())
                + " super=" + point.getSuperclass().getName() + " " + Arrays.toString(point.getInterfaces()));
        System.out.println(point == Point.class);

        Field[] fields = point.getDeclaredFields();
        Arrays.sort(fields, Comparator.comparing(Field::getName));
        for (Field f : fields) {
            System.out.println(f + " | " + f.getType().getName() + " " + Modifier.toString(f.getModifiers()));
        }

        Method[] methods = point.getDeclaredMethods();
        Arrays.sort(methods, Comparator.comparing(Method::toString));
        for (Method m : methods) {
            System.out.println(m + " | " + m.getName() + " " + m.getParameterCount() + " "
                    + m.getReturnType().getName() + " " + Arrays.toString(m.getExceptionTypes()));
        }

        Constructor<?>[] ctors = point.getDeclaredConstructors();
        Arrays.sort(ctors, Comparator.comparing(Constructor::toString));
        for (Constructor<?> c : ctors) {
            System.out.println(c + " | " + Arrays.toString(c.getParameterTypes()));
        }

        Object p = point.getConstructor(int.class, long.class).newInstance(3, 4L);
        System.out.println(p + " created=" + Point.created);
        Method sum = point.getMethod("sum", int.class, long.class);
        System.out.println(sum.invoke(p, 10, 20L));
        System.out.println(sum.invoke(p, (short) 1, 2));
        System.out.println(point.getMethod("join", String.class, Object.class).invoke(null, "a", 42));
        Method label = point.getDeclaredMethod("label");
        label.setAccessible(true);
        System.out.println(label.invoke(p));

        Object q = point.getDeclaredConstructor().newInstance();
        Constructor<?> named = point.getDeclaredConstructor(String.class);
        named.setAccessible(true);
        System.out.println(q + " " + named.newInstance("n"));

        Field x = point.getField("x");
        x.setInt(p, 9);
        System.out.println(x.get(p) + " " + x.getInt(p) + " " + x.getLong(p) + " " + x.getDouble(p));
        Field y = point.getDeclaredField("y");
        y.set(p, 11L);
        System.out.println(y.get(p));
        Field lbl = point.getDeclaredField("label");
        lbl.setAccessible(true);
        lbl.set(p, "L");
        System.out.println(p + " " + lbl.get(p));
        Field created = point.getField("created");
        created.set(null, 100);
        System.out.println(created.get(null) + " " + Point.created);
        Field weight = point.getDeclaredField("weight");
        weight.setAccessible(true);
        System.out.println(weight.getDouble(p));

        Class<?> square = Class.forName("Reflect$Square");
        Object s = square.getConstructor().newInstance();
        System.out.println(point.getMethod("area").invoke(s) + " " + point.isInstance(s) + " "
                + square.isInstance(p) + " " + point.isAssignableFrom(square) + " "
                + Shape.class.isAssignableFrom(square) + " " + Modifier.toString(square.getModifiers()));
        System.out.println(Shape.class.getMethod("area").invoke(s));

        System.out.println("before Lazy");
        Class<?> lazy = Class.forName("Reflect$Lazy");
        System.out.println(lazy.getDeclaredField("value").get(null));

        try {
            point.getMethod("fail", String.class).invoke(p, "io");
        } catch (NoSuchMethodException e) {
            System.out.println("NoSuchMethodException " + e.getMessage());
        }
        Method fail = point.getDeclaredMethod("fail", String.class);
        try {
            fail.invoke(p, "io");
        } catch (InvocationTargetException e) {
            System.out.println("InvocationTargetException " + e.getCause());
        }
        try {
            sum.invoke(p, 1);
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }
        try {
            sum.invoke(p, "1", 2L);
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }
        try {
            sum.invoke("not a point", 1, 2L);
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }
        try {
            sum.invoke(null, 1, 2L);
        } catch (NullPointerException e) {
            System.out.println("NullPointerException");
        }
        try {
            x.set(p, "nine");
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }
        try {
            point.getDeclaredField("missing");
        } catch (NoSuchFieldException e) {
            System.out.println("NoSuchFieldException " + e.getMessage());
        }
        try {
            point.getDeclaredConstructor(double.class);
        } catch (NoSuchMethodException e) {
            System.out.println("NoSuchMethodException " + e.getMessage());
        }
        try {
            Class.forName("Reflect$Missing");
        } catch (ClassNotFoundException e) {
            System.out.println("ClassNotFoundException " + e.getMessage());
        }
    }
}
