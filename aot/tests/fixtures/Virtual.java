// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.LockSupport;
import java.util.concurrent.locks.ReentrantLock;

// Virtual threads: the builders, factories and startVirtualThread, their
// properties (daemon, unnamed, priority), many concurrent virtual threads
// with sleep, monitors and locks, parking, interrupts, uncaught exceptions,
// the virtual-thread-per-task executor and a fixed platform pool. Output
// is printed by main after joins, so it is deterministic.
public class Virtual {
    static int monitorCount;

    public static void main(String[] args) throws Exception {
        Thread main = Thread.currentThread();
        System.out.println(main.isVirtual() + " " + main.getName());

        String[] seen = new String[1];
        Thread v = Thread.ofVirtual().name("v1").start(() -> {
            Thread t = Thread.currentThread();
            seen[0] = t.getName() + " " + t.isVirtual() + " " + t.isDaemon();
        });
        v.join();
        System.out.println(seen[0] + " " + v.getState() + " " + v.isVirtual() + " " + v.isAlive());

        Thread u = Thread.ofVirtual().unstarted(() -> { });
        System.out.println(u.getName().isEmpty() + " " + u.getState() + " " + u.isDaemon() + " " + u.getPriority());
        u.start();
        u.join();
        System.out.println(u.getState());
        Thread s = Thread.startVirtualThread(() -> { });
        s.join();
        System.out.println(s.isAlive() + " " + s.isVirtual());

        ThreadFactory f = Thread.ofVirtual().name("worker-", 0).factory();
        Thread w0 = f.newThread(() -> { });
        Thread w1 = f.newThread(() -> { });
        System.out.println(w0.getName() + " " + w1.getName() + " " + w0.getState());
        Thread p = Thread.ofPlatform().name("plat").daemon(true).unstarted(() -> { });
        System.out.println(p.getName() + " " + p.isDaemon() + " " + p.isVirtual());
        try {
            Thread.ofVirtual().unstarted(() -> { }).setDaemon(false);
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }

        AtomicLong sum = new AtomicLong();
        ReentrantLock lock = new ReentrantLock();
        long[] locked = {0};
        Object monitor = new Object();
        List<Thread> threads = new ArrayList<>();
        for (int i = 0; i < 1000; i++) {
            int n = i;
            threads.add(Thread.ofVirtual().start(() -> {
                try {
                    Thread.sleep(n % 7);
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
                sum.addAndGet(n);
                synchronized (monitor) {
                    monitorCount++;
                }
                lock.lock();
                try {
                    locked[0] += n;
                } finally {
                    lock.unlock();
                }
            }));
        }
        for (Thread t : threads) {
            t.join();
        }
        System.out.println(sum.get() + " " + monitorCount + " " + locked[0]);

        boolean[] woke = new boolean[1];
        Thread parker = Thread.ofVirtual().start(() -> {
            LockSupport.park();
            woke[0] = true;
        });
        while (parker.getState() != Thread.State.WAITING && parker.isAlive()) {
            Thread.sleep(1);
        }
        LockSupport.unpark(parker);
        parker.join();
        System.out.println("unparked " + woke[0]);

        String[] outcome = new String[1];
        Thread sleeper = Thread.ofVirtual().start(() -> {
            try {
                Thread.sleep(60_000);
                outcome[0] = "slept";
            } catch (InterruptedException e) {
                outcome[0] = "interrupted " + Thread.currentThread().isInterrupted();
            }
        });
        Thread.sleep(20);
        sleeper.interrupt();
        sleeper.join();
        System.out.println(outcome[0]);

        String[] reported = new String[1];
        Thread failing = Thread.ofVirtual().name("failing")
                .uncaughtExceptionHandler((t, e) -> reported[0] = t.getName() + ": " + e)
                .start(() -> {
                    throw new IllegalStateException("boom");
                });
        failing.join();
        System.out.println(reported[0]);

        ExecutorService executor = Executors.newVirtualThreadPerTaskExecutor();
        try (executor) {
            List<Future<Integer>> futures = new ArrayList<>();
            for (int i = 0; i < 100; i++) {
                int n = i;
                futures.add(executor.submit(() -> n * n));
            }
            long total = 0;
            for (Future<Integer> fu : futures) {
                total += fu.get();
            }
            System.out.println("squares " + total);
        }
        System.out.println(executor.isShutdown() + " " + executor.isTerminated());

        ExecutorService pool = Executors.newFixedThreadPool(2);
        List<Callable<String>> tasks = new ArrayList<>();
        for (int i = 0; i < 4; i++) {
            int n = i;
            tasks.add(() -> "task" + n + " " + Thread.currentThread().isVirtual());
        }
        for (Future<String> fu : pool.invokeAll(tasks)) {
            System.out.println(fu.get());
        }
        pool.shutdown();
        System.out.println(pool.awaitTermination(10, TimeUnit.SECONDS));
    }
}
