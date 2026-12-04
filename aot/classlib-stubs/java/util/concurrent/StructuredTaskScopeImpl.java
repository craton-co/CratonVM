// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.concurrent;

// The members aot/classlib's CvmStructured uses; never shipped.
abstract class StructuredTaskScopeImpl<T, R> {
    Future<?> timerTask;
    volatile boolean cancelled;
    volatile boolean timeoutExpired;

    void cancel() {
    }
}
