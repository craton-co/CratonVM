// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.concurrent.ThreadFactory;

// Native-image Thread.Builder implementations (Thread.ofPlatform,
// Thread.ofVirtual) with the JDK's naming (a fixed name, or a prefix and a
// counter shared by builder and factory) and settings.
//
// shortcut: stackSize is recorded but
// not applied.
abstract class CvmThreadBuilder {
    String name;
    long counter = -1;
    Thread.UncaughtExceptionHandler handler;

    private CvmThreadBuilder() {
    }

    boolean inherit = true;

    abstract boolean isVirtual();

    void apply(Thread t) {
        if (!inherit) {
            t.setInheritableThreadLocals(null);
        }
        if (handler != null) {
            t.setUncaughtExceptionHandler(handler);
        }
    }

    synchronized String nextName() {
        if (name != null && counter >= 0) {
            return name + (counter++);
        }
        return name;
    }

    void setName(String name) {
        if (name == null) {
            throw new NullPointerException();
        }
        this.name = name;
        this.counter = -1;
    }

    void setName(String prefix, long start) {
        if (prefix == null) {
            throw new NullPointerException();
        }
        if (start < 0) {
            throw new IllegalArgumentException("'start' is negative");
        }
        this.name = prefix;
        this.counter = start;
    }

    Thread newThread(Runnable task) {
        if (task == null) {
            throw new NullPointerException();
        }
        Thread t = new Thread(task, nextName(), isVirtual());
        apply(t);
        return t;
    }

    ThreadFactory newFactory() {
        return this::newThread;
    }

    static final class Platform extends CvmThreadBuilder implements Thread.Builder.OfPlatform {
        private Boolean daemon;
        private int priority;

        boolean isVirtual() {
            return false;
        }

        void apply(Thread t) {
            super.apply(t);
            if (daemon != null) {
                t.setDaemon(daemon);
            }
            if (priority != 0) {
                t.setPriority(priority);
            }
        }

        public Thread.Builder.OfPlatform name(String name) {
            setName(name);
            return this;
        }

        public Thread.Builder.OfPlatform name(String prefix, long start) {
            setName(prefix, start);
            return this;
        }

        public Thread.Builder.OfPlatform group(ThreadGroup group) {
            java.util.Objects.requireNonNull(group);
            return this;
        }

        public Thread.Builder.OfPlatform inheritInheritableThreadLocals(boolean inherit) {
            this.inherit = inherit;
            return this;
        }

        public Thread.Builder.OfPlatform uncaughtExceptionHandler(Thread.UncaughtExceptionHandler ueh) {
            if (ueh == null) {
                throw new NullPointerException();
            }
            handler = ueh;
            return this;
        }

        public Thread.Builder.OfPlatform daemon(boolean on) {
            daemon = on;
            return this;
        }

        public Thread.Builder.OfPlatform priority(int priority) {
            if (priority < Thread.MIN_PRIORITY || priority > Thread.MAX_PRIORITY) {
                throw new IllegalArgumentException();
            }
            this.priority = priority;
            return this;
        }

        public Thread.Builder.OfPlatform stackSize(long stackSize) {
            if (stackSize < 0) {
                throw new IllegalArgumentException();
            }
            return this;
        }

        public Thread unstarted(Runnable task) {
            return newThread(task);
        }

        public Thread start(Runnable task) {
            Thread t = newThread(task);
            t.start();
            return t;
        }

        public ThreadFactory factory() {
            return newFactory();
        }
    }

    static final class Virtual extends CvmThreadBuilder implements Thread.Builder.OfVirtual {
        boolean isVirtual() {
            return true;
        }

        public Thread.Builder.OfVirtual name(String name) {
            setName(name);
            return this;
        }

        public Thread.Builder.OfVirtual name(String prefix, long start) {
            setName(prefix, start);
            return this;
        }

        public Thread.Builder.OfVirtual inheritInheritableThreadLocals(boolean inherit) {
            this.inherit = inherit;
            return this;
        }

        public Thread.Builder.OfVirtual uncaughtExceptionHandler(Thread.UncaughtExceptionHandler ueh) {
            if (ueh == null) {
                throw new NullPointerException();
            }
            handler = ueh;
            return this;
        }

        public Thread unstarted(Runnable task) {
            return newThread(task);
        }

        public Thread start(Runnable task) {
            Thread t = newThread(task);
            t.start();
            return t;
        }

        public ThreadFactory factory() {
            return newFactory();
        }
    }
}
