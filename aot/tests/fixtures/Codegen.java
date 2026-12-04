// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayList;
import java.util.LinkedList;
import java.util.List;

// What an optimizing code generator can get wrong: operands that outlive the
// local they came from, values that cross branches, registers across
// exceptions, NaN, calls compiled in place, and exact receiver types.
public class Codegen {
    static int calls;

    static int next() {
        return ++calls;
    }

    static int pick(boolean b, int x, int y) {
        return b ? x : y;
    }

    static int thrower(int i) {
        if (i % 3 == 0) {
            throw new IllegalStateException("i=" + i);
        }
        return i;
    }

    // Many loop locals, live across calls that throw and catch.
    static long across(int n) {
        long a = 1;
        long b = 2;
        int c = 3;
        double d = 0.5;
        for (int i = 0; i < n; i++) {
            a = a * 31 + i;
            b ^= a >>> 7;
            c += guarded(i);
            d = d * 1.0001 + c;
        }
        return a + b + c + (long) d;
    }

    static int guarded(int i) {
        long x = i * 7L;
        int y = i;
        for (int k = 0; k < 3; k++) {
            x += k * y;
        }
        try {
            return thrower(i) + (int) x;
        } catch (IllegalStateException e) {
            return e.getMessage().length() + y;
        } finally {
            calls++;
        }
    }

    static String compare(double x, double y) {
        return (x < y ? "l" : "-") + (x <= y ? "L" : "-") + (x > y ? "g" : "-") + (x >= y ? "G" : "-")
                + (x == y ? "e" : "-") + (x != y ? "n" : "-") + (!(x < y) ? "1" : "0") + (!(x >= y) ? "1" : "0");
    }

    static String compare(float x, float y) {
        return (x < y ? "l" : "-") + (x <= y ? "L" : "-") + (x > y ? "g" : "-") + (x >= y ? "G" : "-")
                + (x == y ? "e" : "-") + (x != y ? "n" : "-");
    }

    static int size(List<String> given, boolean fresh) {
        int before = 0;
        for (int i = 0; i < 2; i++) {
            before += given.size();
            if (fresh) {
                given = new LinkedList<>();
            }
        }
        return before * 10 + given.size();
    }

    // A loop closed by a switch, and a local that changes class in it.
    static String switching(int n) {
        Base b = new Base();
        StringBuilder sb = new StringBuilder();
        while (true) {
            sb.append(b.who());
            switch (n--) {
                case 3:
                    b = new Derived();
                    continue;
                case 2:
                    continue;
                case 1:
                    b = new Base();
                    continue;
                default:
                    return sb.toString();
            }
        }
    }

    static class Base {
        private String name() {
            return "base";
        }

        String who() {
            return name();
        }
    }

    static class Derived extends Base {
        String name() {
            return "derived";
        }

        String who() {
            return super.who() + "+";
        }
    }

    static int inner(int[] a, int i) {
        return a[i];
    }

    static int middle(int[] a, int i) {
        return inner(a, i) + 1;
    }

    static int outer(int[] a, int i) {
        return 2 * middle(a, i);
    }

    record Pair(Object left, Object right) {
        int hash() {
            return left.hashCode();
        }
    }

    static void trace(Runnable r) {
        try {
            r.run();
            System.out.println("no exception");
        } catch (RuntimeException e) {
            System.out.println(e);
            e.printStackTrace();
        }
    }

    static int choose(int k, int base) {
        return base * 100 + switch (k) {
            case 1 -> base + 1;
            case 2, 3 -> pick(k == 2, 20, 30);
            case 1000 -> next() * 0 + 7;
            default -> -1;
        };
    }

    public static void main(String[] args) {
        int i = 1;
        int[] a = {10, 20, 30, 40, 50};
        a[i++] = i + a[i++] * 2 + i;
        System.out.println(i + " " + a[1] + " " + a[2]);
        int j = 3;
        j = j++ + ++j;
        System.out.println(j);
        long l = 5;
        l += l++ * (l = 7) - l;
        System.out.println(l);
        int x = 4;
        System.out.println(x + pick(x > 3, x = 9, next()) * x + (x < 5 ? x : -x));
        System.out.println(across(1000));
        double nan = Double.NaN;
        System.out.println(compare(1.0, 2.0) + " " + compare(2.0, 2.0) + " " + compare(3.0, 2.0) + " " + compare(nan, 1.0)
                + " " + compare(0.0, -0.0));
        System.out.println(compare(1f, 2f) + " " + compare(2f, 2f) + " " + compare(Float.NaN, 1f));
        for (double d : new double[] {1.9, -1.9, 1e10, -1e10, 1e300, -1e300, nan, 2147483647.5, -2147483648.5}) {
            System.out.println((int) d + " " + (long) d + " " + (float) d + " " + (int) (float) d + " " + (long) (float) d);
        }
        System.out.println((double) Long.MAX_VALUE + " " + (float) Integer.MIN_VALUE + " " + Math.sqrt(2) + " "
                + Math.sqrt(-1) + " " + (double) 1.1f);
        System.out.println((1 << 33) + " " + (1L << 65) + " " + (-17 >> 2) + " " + (-17 >>> 28) + " " + (-17L >>> 60)
                + " " + (7 * -3) + " " + (5 - Integer.MIN_VALUE));
        List<String> given = new ArrayList<>(List.of("a", "b", "c"));
        System.out.println(size(given, true) + " " + size(given, false));
        System.out.println(new Derived().who() + " " + new Derived().name());
        System.out.println(choose(1, 5) + " " + choose(2, 5) + " " + choose(3, 5) + " " + choose(1000, 5) + " "
                + choose(9, 5));
        System.out.println(switching(3));
        int[] none = null;
        trace(() -> outer(a, 7));
        trace(() -> outer(none, 0));
        trace(() -> new Pair(null, 1).hash());
        trace(() -> new Pair(1, null).right().toString());
        try {
            given.get(pick(given.isEmpty(), 0, 99));
        } catch (IndexOutOfBoundsException e) {
            System.out.println(e);
        }
        char c = '€';
        String wide = "z😀";
        System.out.println("n" + null + true + 'x' + c + wide + -12 + Long.MIN_VALUE + 0 + 1.5 + "é" + wide.length());
        String lone = "a" + (char) (0xd800 + args.length);
        System.out.println(lone.length() + " " + (int) (lone + "b").charAt(1));
        System.out.println(calls);
    }
}
