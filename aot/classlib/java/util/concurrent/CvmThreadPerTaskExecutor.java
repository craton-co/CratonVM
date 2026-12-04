// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.concurrent;

import java.util.List;
import java.util.Objects;
import java.util.Set;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// Executors.newVirtualThreadPerTaskExecutor and newThreadPerTaskExecutor:
// one new thread per task, tracked until it ends. The JDK's version
// registers its threads in thread containers (jdk.internal.vm), which
// images do not have.
final class CvmThreadPerTaskExecutor extends AbstractExecutorService {
    private final ThreadFactory factory;
    private final Set<Thread> threads = ConcurrentHashMap.newKeySet();
    private final CountDownLatch terminated = new CountDownLatch(1);
    private volatile boolean shutdown;

    private CvmThreadPerTaskExecutor(ThreadFactory factory) {
        this.factory = Objects.requireNonNull(factory);
    }

    static ExecutorService newVirtualThreadPerTaskExecutor() {
        return new CvmThreadPerTaskExecutor(Thread.ofVirtual().factory());
    }

    static ExecutorService newThreadPerTaskExecutor(ThreadFactory threadFactory) {
        return new CvmThreadPerTaskExecutor(threadFactory);
    }

    public void execute(Runnable task) {
        Objects.requireNonNull(task);
        if (shutdown) {
            throw new RejectedExecutionException();
        }
        Thread t = factory.newThread(() -> {
            try {
                task.run();
            } finally {
                threads.remove(Thread.currentThread());
                tryTerminate();
            }
        });
        if (t == null) {
            throw new RejectedExecutionException();
        }
        threads.add(t);
        t.start();
    }

    private void tryTerminate() {
        if (shutdown && threads.isEmpty()) {
            terminated.countDown();
        }
    }

    public void shutdown() {
        shutdown = true;
        tryTerminate();
    }

    public List<Runnable> shutdownNow() {
        shutdown();
        for (Thread t : threads) {
            t.interrupt();
        }
        return List.of();
    }

    public boolean isShutdown() {
        return shutdown;
    }

    public boolean isTerminated() {
        return terminated.getCount() == 0;
    }

    public boolean awaitTermination(long timeout, TimeUnit unit) throws InterruptedException {
        return terminated.await(timeout, unit);
    }
}
