// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.NoSuchElementException;
import java.util.concurrent.Executors;

// Scoped values: binding, rebinding, several at once, unbound access,
// exceptions and stack overflows through a binding, more keys than the
// per-thread cache holds, and no inheritance by plain threads.
public class Scoped {
    static final ScopedValue<String> USER = ScopedValue.newInstance();
    static final ScopedValue<Integer> LEVEL = ScopedValue.newInstance();

    static String show() {
        return USER.orElse("nobody") + "/" + (LEVEL.isBound() ? LEVEL.get() : "-");
    }

    static int depth(int n) {
        return n == Integer.MIN_VALUE ? 0 : 1 + depth(n + 1);
    }

    static int nested(int n) {
        return n == 0 ? LEVEL.get() : ScopedValue.where(LEVEL, n).call(() -> nested(n - 1) + LEVEL.get());
    }

    public static void main(String[] args) throws Exception {
        System.out.println(show());
        try {
            USER.get();
        } catch (NoSuchElementException e) {
            System.out.println(e);
        }
        try {
            USER.orElseThrow(() -> new IllegalStateException("no user"));
        } catch (IllegalStateException e) {
            System.out.println(e);
        }
        ScopedValue.where(USER, "ann").run(() -> {
            System.out.println(show());
            ScopedValue.where(USER, "bob").where(LEVEL, 2).run(() -> System.out.println(show()));
            System.out.println(show());
        });
        System.out.println(show());
        System.out.println(nested(50));

        ScopedValue.Carrier both = ScopedValue.where(USER, "cat").where(LEVEL, 9);
        System.out.println(both.get(USER) + both.get(LEVEL));
        try {
            both.get(ScopedValue.newInstance());
        } catch (NoSuchElementException e) {
            System.out.println(e);
        }
        try {
            both.call(() -> {
                throw new java.io.IOException("from " + show());
            });
        } catch (java.io.IOException e) {
            System.out.println(e.getMessage() + ", then " + show());
        }
        try {
            both.run(() -> depth(0));
        } catch (StackOverflowError e) {
            System.out.println("overflow, then " + show());
        }
        ScopedValue.where(USER, null).run(() -> System.out.println(USER.isBound() + " " + USER.get()));

        @SuppressWarnings("unchecked")
        ScopedValue<Integer>[] many = new ScopedValue[100];
        ScopedValue.Carrier c = null;
        for (int i = 0; i < many.length; i++) {
            many[i] = ScopedValue.newInstance();
            c = c == null ? ScopedValue.where(many[i], i) : c.where(many[i], i);
        }
        c.run(() -> {
            long sum = 0;
            for (int r = 0; r < 1000; r++) {
                for (ScopedValue<Integer> v : many) {
                    sum += v.get();
                }
            }
            System.out.println(sum);
        });

        both.run(() -> {
            try {
                Thread t = Thread.ofVirtual().start(() -> System.out.println("virtual " + show()));
                t.join();
                t = Thread.ofPlatform().start(() -> System.out.println("platform " + show()));
                t.join();
                try (var pool = Executors.newVirtualThreadPerTaskExecutor()) {
                    System.out.println("executor " + pool.submit(Scoped::show).get());
                }
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });

        Thread[] threads = new Thread[50];
        int[] seen = new int[threads.length];
        for (int i = 0; i < threads.length; i++) {
            int id = i;
            threads[i] = Thread.ofVirtual().start(() -> ScopedValue.where(LEVEL, id).run(() -> {
                for (int r = 0; r < 100; r++) {
                    Thread.yield();
                    if (LEVEL.get() == id) {
                        seen[id]++;
                    }
                }
            }));
        }
        int total = 0;
        for (int i = 0; i < threads.length; i++) {
            threads[i].join();
            total += seen[i];
        }
        System.out.println(total);
    }
}
