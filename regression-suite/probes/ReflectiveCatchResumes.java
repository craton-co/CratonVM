// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicLong;

/**
 * A compiled method whose {@code try/catch} swallows its callee's exception, called through
 * {@code Method.invoke}. Once {@code DirectMethodHandleAccessor.invokeImpl} was compiled it
 * reached the body through {@code invokeExact}, could not find the body's handler, and the
 * exception escaped as an {@code InvocationTargetException}: Netty's buffer tests failed in
 * {@code @AfterEach dispose()} with {@code IllegalReferenceCountException}.
 */
public class ReflectiveCatchResumes {
    static final class Counted {
        int refs = 1;

        boolean release() {
            if (refs == 0) {
                throw new IllegalStateException("refCnt: 0");
            }
            refs = 0;
            return true;
        }
    }

    public static class Case {
        Counted buffer = new Counted();

        public void dispose() {
            if (buffer != null) {
                if (!buffer.release()) {
                    throw new AssertionError();
                }
                try {
                    buffer.release();
                } catch (Exception e) {
                    // expected: already released
                }
                buffer = null;
            }
        }
    }

    public static void main(String[] args) throws Exception {
        Method dispose = Case.class.getMethod("dispose");
        AtomicLong escaped = new AtomicLong();
        ExecutorService pool = Executors.newFixedThreadPool(4);
        Future<?>[] runs = new Future<?>[4];
        for (int t = 0; t < runs.length; t++) {
            runs[t] = pool.submit(() -> {
                for (int i = 0; i < 20_000; i++) {
                    try {
                        dispose.invoke(new Case());
                    } catch (InvocationTargetException e) {
                        escaped.incrementAndGet();
                    }
                }
                return null;
            });
        }
        for (Future<?> run : runs) {
            run.get();
        }
        pool.shutdown();
        System.out.println("escaped from catch: " + escaped.get());
    }
}
