// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

// Small computing kernels: each prints its result. `Kernels bench [name]`
// prints the best of several timed runs of each instead.
public class Kernels {
    interface Kernel {
        long run();
    }

    static int fib(int n) {
        return n < 2 ? n : fib(n - 1) + fib(n - 2);
    }

    static long sieve() {
        boolean[] composite = new boolean[2_000_000];
        long sum = 0;
        for (int i = 2; i < composite.length; i++) {
            if (!composite[i]) {
                sum += i;
                for (long j = (long) i * i; j < composite.length; j += i) {
                    composite[(int) j] = true;
                }
            }
        }
        return sum;
    }

    static long matrix() {
        int n = 160;
        double[][] a = new double[n][n];
        double[][] b = new double[n][n];
        for (int i = 0; i < n; i++) {
            for (int j = 0; j < n; j++) {
                a[i][j] = i * 0.5 + j;
                b[i][j] = i - j * 0.25;
            }
        }
        double[][] c = new double[n][n];
        for (int i = 0; i < n; i++) {
            for (int j = 0; j < n; j++) {
                double s = 0;
                for (int k = 0; k < n; k++) {
                    s += a[i][k] * b[k][j];
                }
                c[i][j] = s;
            }
        }
        return Double.doubleToLongBits(c[7][11] + c[n - 1][n - 1]);
    }

    static long collatz() {
        long best = 0;
        for (int i = 1; i < 60_000; i++) {
            long x = i;
            int steps = 0;
            while (x != 1) {
                x = (x & 1) == 0 ? x >> 1 : 3 * x + 1;
                steps++;
            }
            if (steps > best >> 32) {
                best = ((long) steps << 32) | i;
            }
        }
        return best;
    }

    static final class Body {
        double x;
        double y;
        double vx;
        double vy;
        final double mass;

        Body(double x, double y, double vx, double vy, double mass) {
            this.x = x;
            this.y = y;
            this.vx = vx;
            this.vy = vy;
            this.mass = mass;
        }
    }

    static long bodies() {
        Body[] all = new Body[8];
        for (int i = 0; i < all.length; i++) {
            all[i] = new Body(i * 3.1, i * i * 0.7, 0.1 * i, -0.2, 1 + i % 3);
        }
        for (int step = 0; step < 20_000; step++) {
            for (int i = 0; i < all.length; i++) {
                Body a = all[i];
                for (int j = i + 1; j < all.length; j++) {
                    Body b = all[j];
                    double dx = a.x - b.x;
                    double dy = a.y - b.y;
                    double d = dx * dx + dy * dy + 0.01;
                    double f = 0.001 / (d * Math.sqrt(d));
                    a.vx -= dx * b.mass * f;
                    a.vy -= dy * b.mass * f;
                    b.vx += dx * a.mass * f;
                    b.vy += dy * a.mass * f;
                }
            }
            for (Body b : all) {
                b.x += 0.01 * b.vx;
                b.y += 0.01 * b.vy;
            }
        }
        return Double.doubleToLongBits(all[0].x + all[7].y);
    }

    interface Shape {
        int area();
    }

    record Square(int side) implements Shape {
        public int area() {
            return side * side;
        }
    }

    record Box(int w, int h) implements Shape {
        public int area() {
            return w * h;
        }
    }

    record Unit() implements Shape {
        public int area() {
            return 1;
        }
    }

    static long dispatch() {
        Shape[] shapes = new Shape[999];
        for (int i = 0; i < shapes.length; i++) {
            shapes[i] = i % 3 == 0 ? new Square(i & 7) : i % 3 == 1 ? new Box(i & 15, 3) : new Unit();
        }
        long sum = 0;
        for (int r = 0; r < 4000; r++) {
            for (Shape s : shapes) {
                sum += s.area();
            }
        }
        return sum;
    }

    static long sort() {
        int[] a = new int[400_000];
        int x = 12345;
        for (int i = 0; i < a.length; i++) {
            x ^= x << 13;
            x ^= x >>> 17;
            x ^= x << 5;
            a[i] = x;
        }
        Arrays.sort(a);
        return a[0] * 31L + a[a.length / 2];
    }

    static long maps() {
        Map<Integer, Integer> m = new HashMap<>();
        for (int i = 0; i < 300_000; i++) {
            m.merge(i * 7 % 50_021, 1, Integer::sum);
        }
        long sum = 0;
        for (Map.Entry<Integer, Integer> e : m.entrySet()) {
            sum += (long) e.getKey() * e.getValue();
        }
        return sum;
    }

    static long lists() {
        List<Integer> l = new ArrayList<>();
        for (int i = 0; i < 300_000; i++) {
            l.add(i ^ 0x55);
        }
        long sum = 0;
        for (int r = 0; r < 5; r++) {
            for (int i = 0; i < l.size(); i++) {
                sum += l.get(i);
            }
            for (int v : l) {
                sum -= v >> 1;
            }
        }
        return sum;
    }

    static long text() {
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < 100_000; i++) {
            sb.append(i % 100).append(',');
        }
        String s = sb.toString();
        long h = 0;
        for (int i = 0; i < s.length(); i++) {
            h = h * 31 + s.charAt(i);
        }
        for (int i = 0; i < 100_000; i++) {
            h += ("k" + i).hashCode();
        }
        return h;
    }

    record Tree(Tree left, Tree right) {
        static Tree of(int depth) {
            return depth == 0 ? new Tree(null, null) : new Tree(of(depth - 1), of(depth - 1));
        }

        int count() {
            return left == null ? 1 : 1 + left.count() + right.count();
        }
    }

    static long trees() {
        long n = 0;
        for (int i = 0; i < 20; i++) {
            n += Tree.of(14).count();
        }
        return n;
    }

    public static void main(String[] args) {
        String[] names = {"fib", "sieve", "matrix", "collatz", "bodies", "dispatch", "sort", "maps", "lists", "text",
            "trees"};
        Kernel[] kernels = {() -> fib(32), Kernels::sieve, Kernels::matrix, Kernels::collatz, Kernels::bodies,
            Kernels::dispatch, Kernels::sort, Kernels::maps, Kernels::lists, Kernels::text, Kernels::trees};
        for (int k = 0; k < kernels.length; k++) {
            if (args.length == 0) {
                System.out.println(names[k] + " " + kernels[k].run());
                continue;
            }
            if (args.length > 1 && !names[k].equals(args[1])) {
                continue;
            }
            long best = Long.MAX_VALUE;
            for (int r = 0; r < 15; r++) {
                long start = System.nanoTime();
                kernels[k].run();
                best = Math.min(best, System.nanoTime() - start);
            }
            System.out.println(names[k] + " " + best / 10_000 / 100.0 + " ms");
        }
    }
}
