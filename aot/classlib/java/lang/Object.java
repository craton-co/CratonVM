// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): the root class with the
// methods images support. The header (class id, mark word) is the
// substrate's; the identity hash lives in the mark word.
//
// shortcut: no finalize; it comes with finalization in the collector.
public class Object {
    public Object() {
    }

    public final Class<?> getClass() {
        return cvmClassOf(this);
    }

    public boolean equals(Object obj) {
        return this == obj;
    }

    public int hashCode() {
        return cvmIdentityHash(this);
    }

    protected Object clone() throws CloneNotSupportedException {
        if (!(this instanceof Cloneable)) {
            throw new CloneNotSupportedException(getClass().getName());
        }
        Object copy;
        do {
            copy = cvmClone(this);
        } while (copy == null);
        return copy;
    }

    public String toString() {
        return getClass().getName() + "@" + Integer.toHexString(hashCode());
    }

    public final void wait() throws InterruptedException {
        wait(0L);
    }

    public final void wait(long timeoutMillis) throws InterruptedException {
        if (timeoutMillis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        int r = cvmWait(this, timeoutMillis);
        if (r == 1) {
            throw new IllegalMonitorStateException("current thread is not owner");
        }
        if (r == 2) {
            throw new InterruptedException();
        }
    }

    public final void wait(long timeoutMillis, int nanos) throws InterruptedException {
        if (timeoutMillis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        if (nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("nanosecond timeout value out of range");
        }
        if (nanos > 0 && timeoutMillis < Long.MAX_VALUE) {
            timeoutMillis++;
        }
        wait(timeoutMillis);
    }

    public final void notify() {
        if (!cvmNotify(this, false)) {
            throw new IllegalMonitorStateException("current thread is not owner");
        }
    }

    public final void notifyAll() {
        if (!cvmNotify(this, true)) {
            throw new IllegalMonitorStateException("current thread is not owner");
        }
    }

    /** monitorexit, and a synchronized method's exits (the compiler calls it). */
    static void cvmMonitorExit(Object o) {
        if (!cvmExit(o)) {
            throw new IllegalMonitorStateException("current thread is not owner");
        }
    }

    /** monitorenter (substrate, anchored: it may block). */
    static native void cvmEnter(Object o);

    private static native boolean cvmExit(Object o);

    /** 0 woken, 1 not the owner, 2 interrupted (substrate, anchored). */
    private static native int cvmWait(Object o, long millis);

    private static native boolean cvmNotify(Object o, boolean all);

    private static native int cvmIdentityHash(Object o);

    private static native Class<?> cvmClassOf(Object o);

    /** A shallow copy with its own identity, or null after a collection (substrate, anchored). */
    private static native Object cvmClone(Object o);
}
