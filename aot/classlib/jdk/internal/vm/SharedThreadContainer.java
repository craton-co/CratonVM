// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.vm;

import java.util.stream.Stream;

// Native-image substitute (aot/src/classlib.rs): the thread container
// ThreadPoolExecutor starts its workers in. Images keep no registry of
// thread containers (it exists for thread dumps and structured
// concurrency), so a container just starts its threads.
public class SharedThreadContainer implements AutoCloseable {
    private final String name;
    private volatile boolean closed;

    private SharedThreadContainer(String name) {
        this.name = name;
    }

    public static SharedThreadContainer create(ThreadContainer parent, String name) {
        return new SharedThreadContainer(name);
    }

    public static SharedThreadContainer create(String name) {
        return new SharedThreadContainer(name);
    }

    public String name() {
        return name;
    }

    public Thread owner() {
        return null;
    }

    public void onStart(Thread thread) {
    }

    public void onExit(Thread thread) {
    }

    public Stream<Thread> threads() {
        return Stream.empty();
    }

    public void start(Thread thread) {
        thread.start();
    }

    public void close() {
        closed = true;
    }
}
