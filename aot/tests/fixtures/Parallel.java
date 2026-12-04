// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.CyclicBarrier;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

// Threads running at the same time: allocation with collections meanwhile,
// atomics, monitors, volatile ordering, class initialization, identity
// hashes, and a busy thread that only a parallel one can release.
public class Parallel {
    static final int THREADS = 8;
    static int guarded;
    static volatile int x;
    static volatile int y;
    static volatile boolean stop;

    static class Slow {
        static final AtomicInteger RUNS = new AtomicInteger();
        static int value;

        static {
            RUNS.incrementAndGet();
            try {
                Thread.sleep(50);
            } catch (InterruptedException e) {
                throw new RuntimeException(e);
            }
            value = 42;
        }
    }

    static class Failing {
        static int value = fail();

        static int fail() {
            throw new IllegalStateException("never");
        }
    }

    record Node(Node next, int value) {
    }

    interface Body {
        void run(int id) throws Exception;
    }

    /** Run `body` on THREADS threads that start together. */
    static void all(boolean virtual, Body body) throws Exception {
        CyclicBarrier start = new CyclicBarrier(THREADS);
        List<Thread> threads = new ArrayList<>();
        AtomicInteger failures = new AtomicInteger();
        for (int i = 0; i < THREADS; i++) {
            int id = i;
            Runnable task = () -> {
                try {
                    start.await();
                    body.run(id);
                } catch (Throwable e) {
                    e.printStackTrace();
                    failures.incrementAndGet();
                }
            };
            threads.add(virtual ? Thread.ofVirtual().start(task) : Thread.ofPlatform().start(task));
        }
        for (Thread t : threads) {
            t.join();
        }
        if (failures.get() != 0) {
            System.out.println("failures " + failures);
        }
    }

    static long lists(int rounds) {
        long sum = 0;
        for (int r = 0; r < rounds; r++) {
            Node list = null;
            for (int i = 0; i < 1000; i++) {
                list = new Node(list, i);
            }
            Map<Integer, String> map = new HashMap<>();
            for (int i = 0; i < 100; i++) {
                map.put(i, "v" + (i + r));
            }
            for (Node n = list; n != null; n = n.next()) {
                sum += n.value();
            }
            sum += map.get(50).length();
        }
        return sum;
    }

    /** `Parallel bench`: the same work for each of 1, 2, 4, ... threads. */
    static void bench() throws Exception {
        for (int n = 1; n <= Runtime.getRuntime().availableProcessors(); n *= 2) {
            for (boolean virtual : new boolean[] {false, true}) {
                long start = System.nanoTime();
                List<Thread> threads = new ArrayList<>();
                for (int i = 0; i < n; i++) {
                    Runnable task = () -> lists(10_000);
                    threads.add(virtual ? Thread.ofVirtual().start(task) : Thread.ofPlatform().start(task));
                }
                for (Thread t : threads) {
                    t.join();
                }
                System.out.println(n + (virtual ? " virtual " : " platform ") + (System.nanoTime() - start) / 1_000_000
                        + " ms");
            }
        }
    }

    public static void main(String[] args) throws Exception {
        if (args.length > 0) {
            bench();
            return;
        }
        for (boolean virtual : new boolean[] {false, true}) {
            AtomicLong sum = new AtomicLong();
            all(virtual, id -> sum.addAndGet(lists(1500)));
            System.out.println("lists " + sum);

            guarded = 0;
            AtomicInteger atomic = new AtomicInteger();
            ConcurrentHashMap<Integer, Integer> counts = new ConcurrentHashMap<>();
            all(virtual, id -> {
                for (int i = 0; i < 20_000; i++) {
                    synchronized (Parallel.class) {
                        guarded++;
                    }
                    atomic.getAndIncrement();
                    counts.merge(i % 100, 1, Integer::sum);
                }
            });
            System.out.println("counts " + guarded + " " + atomic + " " + counts.size() + " " + counts.get(7));

            Object[] shared = new Object[2000];
            for (int i = 0; i < shared.length; i++) {
                shared[i] = new Object();
            }
            int[][] hashes = new int[THREADS][shared.length];
            all(virtual, id -> {
                for (int i = 0; i < shared.length; i++) {
                    synchronized (shared[i]) {
                        hashes[id][i] = System.identityHashCode(shared[i]);
                    }
                }
            });
            int differ = 0;
            for (int[] h : hashes) {
                for (int i = 0; i < h.length; i++) {
                    if (h[i] != hashes[0][i] || h[i] == 0) {
                        differ++;
                    }
                }
            }
            System.out.println("hashes differ " + differ);
        }

        all(false, id -> {
            if (Slow.value != 42) {
                System.out.println("saw a class half initialized");
            }
        });
        System.out.println("initialized " + Slow.RUNS);
        AtomicInteger first = new AtomicInteger();
        AtomicInteger later = new AtomicInteger();
        all(false, id -> {
            try {
                System.out.println(Failing.value);
            } catch (ExceptionInInitializerError e) {
                first.incrementAndGet();
            } catch (NoClassDefFoundError e) {
                later.incrementAndGet();
            }
        });
        System.out.println("failed " + first + " " + later);

        // Each thread stores its own flag, then reads the other's: with
        // volatile fields they never both miss.
        int both = 0;
        int[] seen = new int[2];
        CyclicBarrier step = new CyclicBarrier(2);
        Thread other = Thread.ofPlatform().start(() -> {
            try {
                for (int i = 0; i < 2000; i++) {
                    step.await();
                    y = 1;
                    seen[1] = x;
                    step.await();
                }
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });
        for (int i = 0; i < 2000; i++) {
            x = 0;
            y = 0;
            step.await();
            x = 1;
            seen[0] = y;
            step.await();
            if (seen[0] == 0 && seen[1] == 0) {
                both++;
            }
        }
        other.join();
        System.out.println("both missed " + both);

        // The virtual thread spins without yielding; another must run to end it.
        CountDownLatch spinning = new CountDownLatch(1);
        Thread spinner = Thread.ofVirtual().start(() -> {
            spinning.countDown();
            while (!stop) {
            }
        });
        spinning.await();
        Thread.ofVirtual().start(() -> stop = true).join();
        spinner.join();
        System.out.println("released");
    }
}
