// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

// Native-image substitute (aot/src/classlib.rs): the JDK's version also
// erases thread locals and keeps the thread out of the application's thread
// group and context class loader, none of which images have.
public final class InnocuousThread extends Thread {
    private static final java.util.concurrent.atomic.AtomicInteger NUMBER =
            new java.util.concurrent.atomic.AtomicInteger();

    private InnocuousThread(String name, Runnable target, int priority) {
        super(target, name);
        setDaemon(true);
        if (priority >= 0) {
            setPriority(priority);
        }
    }

    /** Thread locals last as long as the thread. */
    public void eraseThreadLocals() {
    }

    private static String newName() {
        return "InnocuousThread-" + NUMBER.incrementAndGet();
    }

    public static Thread newThread(Runnable target) {
        return newThread(newName(), target);
    }

    public static Thread newThread(String name, Runnable target) {
        return newThread(name, target, -1);
    }

    public static Thread newThread(String name, Runnable target, int priority) {
        return new InnocuousThread(name, target, priority);
    }

    public static Thread newSystemThread(Runnable target) {
        return newThread(newName(), target);
    }

    public static Thread newSystemThread(String name, Runnable target) {
        return newThread(name, target, -1);
    }

    public static Thread newSystemThread(String name, Runnable target, int priority) {
        return newThread(name, target, priority);
    }

    public static Thread newSystemThread(String name, Runnable target, long stackSize, int priority) {
        return newThread(name, target, priority);
    }
}
