// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native images: the thread group every thread answers.
final class CvmGroup {
    static final ThreadGroup MAIN = new ThreadGroup(new ThreadGroup(), "main", Thread.MAX_PRIORITY, false);

    private CvmGroup() {
    }
}
