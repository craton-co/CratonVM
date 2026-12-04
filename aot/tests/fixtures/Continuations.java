// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;

// Virtual threads at scale: 100,000 sleeping at once, 100,000 parked on a
// latch, a stack overflow inside one, two alternating through
// Thread.yield, 10,000 executor tasks and 10,000 contending for a monitor.
// Only the results are printed, so the output is deterministic.
public class Continuations {
    static final Object LOCK = new Object();
    static long counter;
    static volatile int turn;

    static int depth(int n) {
        return n == Integer.MIN_VALUE ? 0 : 1 + depth(n + 1);
    }

    public static void main(String[] args) throws Exception {
        int n = 100_000;
        AtomicLong sum = new AtomicLong();
        List<Thread> threads = new ArrayList<>(n);
        for (int i = 0; i < n; i++) {
            int v = i;
            threads.add(Thread.ofVirtual().start(() -> {
                try {
                    Thread.sleep(200);
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
                sum.addAndGet(v);
            }));
        }
        for (Thread t : threads) {
            t.join();
        }
        System.out.println("slept " + sum.get());

        CountDownLatch ready = new CountDownLatch(n);
        CountDownLatch go = new CountDownLatch(1);
        AtomicInteger released = new AtomicInteger();
        threads.clear();
        for (int i = 0; i < n; i++) {
            threads.add(Thread.ofVirtual().start(() -> {
                ready.countDown();
                try {
                    go.await();
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
                released.incrementAndGet();
            }));
        }
        ready.await();
        System.out.println("parked " + released.get());
        go.countDown();
        for (Thread t : threads) {
            t.join();
        }
        System.out.println("released " + released.get());

        String[] overflow = new String[1];
        Thread deep = Thread.ofVirtual().start(() -> {
            try {
                depth(0);
                overflow[0] = "no overflow";
            } catch (StackOverflowError e) {
                overflow[0] = "overflow caught";
            }
        });
        deep.join();
        System.out.println(overflow[0]);

        int rounds = 1000;
        int[] moves = new int[2];
        Thread[] players = new Thread[2];
        for (int p = 0; p < 2; p++) {
            int me = p;
            players[p] = Thread.ofVirtual().start(() -> {
                for (int r = 0; r < rounds; r++) {
                    while (turn != me) {
                        Thread.yield();
                    }
                    moves[me]++;
                    turn = 1 - me;
                }
            });
        }
        for (Thread t : players) {
            t.join();
        }
        System.out.println("moves " + moves[0] + " " + moves[1]);

        try (ExecutorService executor = Executors.newVirtualThreadPerTaskExecutor()) {
            List<Future<Integer>> futures = new ArrayList<>();
            for (int i = 0; i < 10_000; i++) {
                int v = i;
                futures.add(executor.submit(() -> {
                    Thread.sleep(10);
                    return v % 7;
                }));
            }
            long total = 0;
            for (Future<Integer> f : futures) {
                total += f.get();
            }
            System.out.println("tasks " + total);
        }

        threads.clear();
        for (int i = 0; i < 10_000; i++) {
            threads.add(Thread.ofVirtual().start(() -> {
                synchronized (LOCK) {
                    counter++;
                    Thread.yield();
                    counter++;
                }
            }));
        }
        for (Thread t : threads) {
            t.join();
        }
        System.out.println("counter " + counter);
    }
}
