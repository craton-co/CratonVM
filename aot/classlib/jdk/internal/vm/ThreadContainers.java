// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.vm;

import java.util.stream.Stream;

// Native-image substitute (aot/src/classlib.rs): the tree of thread
// containers. Images keep no registry of threads or containers (it exists
// for thread dumps), only the links structured concurrency follows.
public class ThreadContainers {
    private static final ThreadContainer ROOT = new Root();

    private ThreadContainers() {
    }

    public static boolean trackAllThreads() {
        return true;
    }

    public static Object registerContainer(ThreadContainer container) {
        return null;
    }

    public static void deregisterContainer(Object key) {
    }

    public static ThreadContainer root() {
        return ROOT;
    }

    static ThreadContainer parent(ThreadContainer container) {
        Thread owner = container.owner();
        if (owner != null) {
            ThreadContainer parent = container.enclosingScope(ThreadContainer.class);
            return parent != null ? parent : ROOT;
        }
        return container != ROOT ? ROOT : null;
    }

    private static final class Root extends ThreadContainer {
        Root() {
            super(true);
        }

        @Override
        public ThreadContainer parent() {
            return null;
        }

        @Override
        public String name() {
            return "<root>";
        }

        @Override
        public Stream<Thread> threads() {
            return Stream.empty();
        }
    }
}
