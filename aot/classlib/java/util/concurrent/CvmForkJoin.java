// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.concurrent;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// ForkJoinPool.managedBlock, which Condition.await calls: images have no
// fork/join worker threads to compensate for, so it blocks as the JDK does
// outside a pool (its unmanagedBlock), without bringing ForkJoinPool in.
final class CvmForkJoin {
    private CvmForkJoin() {
    }

    static void managedBlock(ForkJoinPool.ManagedBlocker blocker) throws InterruptedException {
        if (blocker == null) {
            throw new NullPointerException();
        }
        do {
        } while (!blocker.isReleasable() && !blocker.block());
    }
}
