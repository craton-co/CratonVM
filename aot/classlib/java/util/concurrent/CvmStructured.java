// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.concurrent;

import java.time.Duration;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// StructuredTaskScopeImpl.scheduleTimeout, which schedules on the common
// fork/join pool: a virtual thread sleeps until the timeout instead.
// classlib-stubs opens the scope's private members to javac.
final class CvmStructured {
    private CvmStructured() {
    }

    static void scheduleTimeout(Object receiver, Duration timeout) {
        StructuredTaskScopeImpl<?, ?> scope = (StructuredTaskScopeImpl<?, ?>) receiver;
        long nanos = TimeUnit.NANOSECONDS.convert(timeout);
        Timer timer = new Timer(() -> {
            TimeUnit.NANOSECONDS.sleep(nanos);
            if (!scope.cancelled) {
                scope.timeoutExpired = true;
                scope.cancel();
            }
            return null;
        });
        scope.timerTask = timer;
        Thread.ofVirtual().start(timer);
    }

    private static final class Timer extends FutureTask<Void> {
        Timer(Callable<Void> task) {
            super(task);
        }

        /** Interrupts the sleep, so a cancelled timer's thread ends at once. */
        @Override
        public boolean cancel(boolean mayInterrupt) {
            return super.cancel(true);
        }
    }
}
