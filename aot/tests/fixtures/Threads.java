// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.locks.ReentrantLock;

// Threads: start/join, synchronized methods and blocks, wait/notify,
// atomics, locks, latches, interrupts, thread locals, daemons and uncaught
// exceptions. Output is printed by main after joins, so it is deterministic.
public class Threads {
    static int synchronizedCount;
    static int blockCount;
    static final Object LOCK = new Object();

    static synchronized void bump() {
        synchronizedCount++;
    }

    static final class Channel {
        private final ArrayDeque<Integer> items = new ArrayDeque<>();
        private boolean closed;

        synchronized void put(int v) {
            items.add(v);
            notifyAll();
        }

        synchronized void close() {
            closed = true;
            notifyAll();
        }

        synchronized Integer take() throws InterruptedException {
            while (items.isEmpty() && !closed) {
                wait();
            }
            return items.poll();
        }
    }

    public static void main(String[] args) throws Exception {
        Thread nap = new Thread(null, () -> {
            try {
                Thread.sleep(java.time.Duration.ofMillis(100));
            } catch (InterruptedException e) {
                System.out.println(e.getMessage());
            }
        }, "nap");
        try {
            nap.join(java.time.Duration.ofMillis(1));
        } catch (IllegalThreadStateException e) {
            System.out.println(e.getMessage());
        }
        nap.start();
        System.out.println(nap.join(java.time.Duration.ofMillis(1)) + " " + nap.join(java.time.Duration.ofSeconds(9))
                + " " + new Thread((ThreadGroup) null, "named").getName());
        nap.join(1, 1);
        String[] seen = new String[1];
        Thread hello = new Thread(() -> seen[0] = Thread.currentThread().getName());
        System.out.println(hello.getName() + " " + hello.isAlive() + " " + hello.getState());
        hello.start();
        hello.join();
        System.out.println(seen[0] + " " + hello.isAlive() + " " + hello.getState() + " "
                + Thread.currentThread().getName());

        AtomicInteger atomic = new AtomicInteger();
        AtomicLong sum = new AtomicLong();
        ReentrantLock lock = new ReentrantLock();
        int[] locked = {0};
        Map<String, Integer> counts = new ConcurrentHashMap<>();
        List<Thread> workers = new ArrayList<>();
        for (int i = 0; i < 4; i++) {
            int id = i;
            Thread w = new Thread(() -> {
                for (int j = 0; j < 5000; j++) {
                    bump();
                    synchronized (LOCK) {
                        blockCount++;
                    }
                    atomic.incrementAndGet();
                    sum.addAndGet(j);
                    lock.lock();
                    try {
                        locked[0]++;
                    } finally {
                        lock.unlock();
                    }
                    counts.merge("k" + (j % 3), 1, Integer::sum);
                    if (j % 500 == 0) {
                        Thread.yield();
                    }
                }
            }, "worker-" + id);
            workers.add(w);
            w.start();
        }
        for (Thread w : workers) {
            w.join();
        }
        System.out.println(synchronizedCount + " " + blockCount + " " + atomic.get() + " " + sum.get() + " "
                + locked[0] + " " + new java.util.TreeMap<>(counts));

        Channel channel = new Channel();
        long[] consumed = {0, 0};
        Thread consumer = new Thread(() -> {
            try {
                Integer v;
                while ((v = channel.take()) != null) {
                    consumed[0] += v;
                    consumed[1]++;
                }
            } catch (InterruptedException e) {
                consumed[1] = -1;
            }
        }, "consumer");
        consumer.start();
        for (int i = 1; i <= 100; i++) {
            channel.put(i);
            if (i % 10 == 0) {
                Thread.sleep(1);
            }
        }
        channel.close();
        consumer.join();
        System.out.println("consumed " + consumed[1] + " sum " + consumed[0]);

        CountDownLatch ready = new CountDownLatch(3);
        CountDownLatch go = new CountDownLatch(1);
        AtomicInteger started = new AtomicInteger();
        for (int i = 0; i < 3; i++) {
            new Thread(() -> {
                ready.countDown();
                try {
                    go.await();
                    started.incrementAndGet();
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            }).start();
        }
        ready.await();
        System.out.println("ready " + ready.getCount() + " started " + started.get());
        go.countDown();
        while (started.get() < 3) {
            Thread.sleep(1);
        }
        System.out.println("started " + started.get());

        String[] outcome = new String[1];
        Thread sleeper = new Thread(() -> {
            try {
                Thread.sleep(60_000);
                outcome[0] = "slept";
            } catch (InterruptedException e) {
                outcome[0] = e.getMessage() + " " + Thread.currentThread().isInterrupted();
            }
        });
        sleeper.start();
        Thread.sleep(20);
        sleeper.interrupt();
        sleeper.join();
        System.out.println(outcome[0]);

        ThreadLocal<String> local = ThreadLocal.withInitial(() -> Thread.currentThread().getName());
        String[] fromOther = new String[1];
        Thread other = new Thread(() -> fromOther[0] = local.get(), "local-thread");
        other.start();
        other.join();
        System.out.println(local.get() + " " + fromOther[0]);

        Thread failing = new Thread(() -> {
            throw new IllegalStateException("boom");
        }, "failing");
        String[] reported = new String[1];
        failing.setUncaughtExceptionHandler((th, e) -> reported[0] = th.getName() + ": " + e);
        failing.start();
        failing.join();
        System.out.println(reported[0]);

        try {
            LOCK.notify();
        } catch (IllegalMonitorStateException e) {
            System.out.println(e.getMessage());
        }
        synchronized (LOCK) {
            System.out.println(Thread.holdsLock(LOCK));
        }
        System.out.println(Thread.holdsLock(LOCK));

        Thread daemon = new Thread(() -> {
            try {
                Thread.sleep(600_000);
            } catch (InterruptedException e) {
                // ends with the process
            }
        });
        daemon.setDaemon(true);
        daemon.start();
        System.out.println("main done " + daemon.isDaemon());
    }
}
