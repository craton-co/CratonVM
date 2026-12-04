// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import jdk.internal.misc.CvmSys;
import jdk.internal.misc.Unsafe;

// Native images: the thread that ends a program with shutdown hooks on SIGHUP,
// SIGINT or SIGTERM. The runtime has blocked those it waits for
// (substrate/src/process.rs).
final class CvmSignals implements Runnable {
    private static final int SIGPROCMASK = 14;
    private static final int SIGTIMEDWAIT = 128;
    private static final long ENDING = 1L | 1L << 1 | 1L << 14;

    private CvmSignals() {
    }

    /** Called before main (gc::ImageMeta::signals). */
    static void start() {
        Thread t = new Thread(new CvmSignals(), "Signal Dispatcher");
        t.setDaemon(true);
        t.start();
    }

    public void run() {
        Unsafe u = Unsafe.getUnsafe();
        long set = CvmSys.alloc(8);
        CvmSys.call(SIGPROCMASK, 0, 0, set, 8, 0);
        u.putLong(null, set, u.getLong(null, set) & ENDING);
        Runtime.getRuntime().exit(128 + (int) CvmSys.block(SIGTIMEDWAIT, set, 0, 0, 8));
    }
}
