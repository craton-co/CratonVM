// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.time.Duration;
import java.util.concurrent.StructureViolationException;
import java.util.concurrent.TimeUnit;
import jdk.internal.vm.ScopedValueContainer;
import jdk.internal.vm.StackableScope;
import jdk.internal.vm.ThreadContainer;

// Native-image substitute (aot/src/classlib.rs): platform threads on the
// substrate's threads (substrate/src/threads.rs), with HotSpot's names
// (`Thread-N`), join, sleep and interrupt semantics, daemon threads and
// uncaught-exception reports. The fields JDK code reads directly
// (thread locals, ThreadLocalRandom's seeds, LockSupport's blocker) are
// kept under their JDK names.
//
// Virtual threads are continuations the substrate's carrier switches
// between (substrate/src/threads.rs; OS threads where it has none).
//
// shortcut: no thread groups, priorities beyond the field, stack traces of
// other threads or carrier threads; JDK
// code that needs more stops the build.
public class Thread implements Runnable {
    public static final int MIN_PRIORITY = 1;
    public static final int NORM_PRIORITY = 5;
    public static final int MAX_PRIORITY = 10;

    private volatile String name;
    private int priority = NORM_PRIORITY;
    private boolean daemon;
    private final Runnable target;
    private final long tid;
    private final boolean virtual;
    /** The substrate's id of this thread once started (substrate/src/threads.rs `stamp`). */
    private long cvmId;
    /** 0 new, 1 started, 2 terminated. */
    private volatile int state;
    /** Interrupt status before the thread starts (the substrate keeps it after). */
    private volatile boolean interrupted;
    private volatile UncaughtExceptionHandler uncaughtExceptionHandler;
    private ClassLoader contextClassLoader;
    private boolean contextClassLoaderSet;
    private static volatile UncaughtExceptionHandler defaultUncaughtExceptionHandler;

    // Read by java.base under these names.
    ThreadLocal.ThreadLocalMap threadLocals;
    ThreadLocal.ThreadLocalMap inheritableThreadLocals;
    private ThreadLocal.ThreadLocalMap terminatingThreadLocals;
    private volatile Object parkBlocker;
    long threadLocalRandomSeed;
    int threadLocalRandomProbe;
    int threadLocalRandomSecondarySeed;

    /** ScopedValue's bindings; Thread.class (its NEW_THREAD_BINDINGS) until set. */
    private Object scopedValueBindings = Thread.class;
    /** ScopedValue's cache: HotSpot keeps one per carrier. */
    private Object[] scopedValueCache;
    private ThreadContainer container;
    private volatile StackableScope headStackableScopes;

    private static int threadNumber;
    private static long nextTid = 2;

    public Thread() {
        this((Runnable) null, (String) null);
    }

    public Thread(Runnable task) {
        this(task, null);
    }

    public Thread(String name) {
        this((Runnable) null, name);
    }

    public Thread(Runnable task, String name) {
        this(task, name, false);
    }

    public Thread(ThreadGroup group, Runnable task, String name, long stackSize, boolean inheritThreadLocals) {
        this(task, name, false);
        if (!inheritThreadLocals) {
            inheritableThreadLocals = null;
        }
    }

    /** The group is ignored: images have no thread groups (see getThreadGroup). */
    public Thread(ThreadGroup group, Runnable task, String name, long stackSize) {
        this(task, name, false);
    }

    public Thread(ThreadGroup group, Runnable task, String name) {
        this(task, name, false);
    }

    public Thread(ThreadGroup group, String name) {
        this((Runnable) null, name, false);
    }

    public Thread(ThreadGroup group, Runnable task) {
        this(task, null, false);
    }

    /** shortcut: every thread answers one group, which does not list them. */
    public final ThreadGroup getThreadGroup() {
        return getState() == State.TERMINATED ? null : CvmGroup.MAIN;
    }

    static ThreadGroup virtualThreadGroup() {
        return CvmGroup.MAIN;
    }

    /** shortcut: another thread's is empty. */
    public StackTraceElement[] getStackTrace() {
        return this == currentThread() ? new Exception().getStackTrace() : new StackTraceElement[0];
    }

    /** shortcut: only the calling thread, as images have no thread groups' lists. */
    static Thread[] getAllThreads() {
        return new Thread[] {currentThread()};
    }

    public static int activeCount() {
        return getAllThreads().length;
    }

    public static int enumerate(Thread[] tarray) {
        Thread[] all = getAllThreads();
        int n = Math.min(all.length, tarray.length);
        System.arraycopy(all, 0, tarray, 0, n);
        return n;
    }

    public static java.util.Map<Thread, StackTraceElement[]> getAllStackTraces() {
        java.util.Map<Thread, StackTraceElement[]> out = new java.util.HashMap<>();
        for (Thread t : getAllThreads()) {
            out.put(t, t.getStackTrace());
        }
        return out;
    }

    @Deprecated
    public final void checkAccess() {
    }

    public static void dumpStack() {
        new Exception("Stack trace").printStackTrace();
    }

    /** A thread for a builder: unnamed virtual threads are named "". */
    Thread(Runnable task, String name, boolean virtual) {
        this.target = task;
        this.virtual = virtual;
        this.name = name != null ? name : virtual ? "" : "Thread-" + nextNumber();
        this.tid = nextTid();
        Thread parent = currentThread();
        if (parent != null && parent.inheritableThreadLocals != null) {
            this.inheritableThreadLocals = ThreadLocal.createInheritedMap(parent.inheritableThreadLocals);
        }
        if (virtual) {
            this.daemon = true;
        } else if (parent != null) {
            this.daemon = parent.daemon;
            this.priority = parent.priority;
            this.contextClassLoader = parent.contextClassLoader;
            this.contextClassLoaderSet = parent.contextClassLoaderSet;
        }
    }

    /** The main thread: id 1, named "main". */
    private Thread(boolean main) {
        this.target = null;
        this.virtual = false;
        this.name = "main";
        this.tid = 1;
        this.state = 1;
    }

    private static synchronized int nextNumber() {
        return threadNumber++;
    }

    private static synchronized long nextTid() {
        return nextTid++;
    }

    public static Thread currentThread() {
        Thread t = cvmCurrent();
        if (t == null) {
            t = new Thread(true);
            cvmSetCurrent(t);
        }
        return t;
    }

    static Thread currentCarrierThread() {
        return currentThread();
    }

    public void start() {
        synchronized (this) {
            if (state != 0) {
                throw new IllegalThreadStateException();
            }
            state = 1;
        }
        if (virtual) {
            cvmStartVirtual(this, interrupted);
        } else {
            cvmStart(this, daemon, interrupted);
        }
    }

    /** Start in a thread container (structured concurrency), as the JDK does. */
    void start(ThreadContainer container) {
        synchronized (this) {
            if (state != 0 || this.container != null) {
                throw new IllegalThreadStateException();
            }
            this.container = container;
            boolean started = false;
            container.add(this);
            try {
                inheritScopedValueBindings(container);
                start();
                started = true;
            } finally {
                if (!started) {
                    container.remove(this);
                }
            }
        }
    }

    private void inheritScopedValueBindings(ThreadContainer container) {
        ScopedValueContainer.BindingsSnapshot snapshot;
        if (container.owner() != null && (snapshot = container.scopedValueBindings()) != null) {
            Object bindings = snapshot.scopedValueBindings();
            if (currentThread().scopedValueBindings != bindings) {
                throw new StructureViolationException("Scoped value bindings have changed");
            }
            this.scopedValueBindings = bindings;
        }
    }

    public void run() {
        if (target != null) {
            target.run();
        }
    }

    /** What a started thread runs (the substrate calls it). */
    static void cvmRun(Thread t) {
        try {
            t.run();
        } catch (Throwable e) {
            t.dispatchUncaughtException(e);
        } finally {
            t.exit();
        }
    }

    /** Close the scopes left open, leave the container, end. */
    private void exit() {
        try {
            if (headStackableScopes != null) {
                StackableScope.popAll();
            }
        } finally {
            try {
                if (container != null) {
                    container.remove(this);
                }
            } finally {
                synchronized (this) {
                    state = 2;
                    notifyAll();
                }
            }
        }
    }

    private void dispatchUncaughtException(Throwable e) {
        UncaughtExceptionHandler h = uncaughtExceptionHandler;
        if (h == null) {
            h = defaultUncaughtExceptionHandler;
        }
        if (h != null) {
            h.uncaughtException(this, e);
        } else {
            System.err.print("Exception in thread \"" + name + "\" ");
            e.printStackTrace();
        }
    }

    public final void join() throws InterruptedException {
        join(0);
    }

    public final void join(long millis) throws InterruptedException {
        if (millis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        synchronized (this) {
            if (millis > 0) {
                long start = System.nanoTime();
                for (long left = millis; isAlive() && left > 0; ) {
                    wait(left);
                    left = millis - (System.nanoTime() - start) / 1_000_000L;
                }
            } else {
                while (isAlive()) {
                    wait(0);
                }
            }
        }
    }

    public final void join(long millis, int nanos) throws InterruptedException {
        if (millis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        if (nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("nanosecond timeout value out of range");
        }
        join(nanos > 0 && millis < Long.MAX_VALUE ? millis + 1 : millis);
    }

    public final boolean join(Duration duration) throws InterruptedException {
        long nanos = TimeUnit.NANOSECONDS.convert(duration);
        if (state == 0) {
            throw new IllegalThreadStateException("Thread not started");
        }
        if (nanos > 0) {
            join(nanos / 1_000_000, (int) (nanos % 1_000_000));
        }
        return state == 2;
    }

    public static void sleep(Duration duration) throws InterruptedException {
        long nanos = TimeUnit.NANOSECONDS.convert(duration);
        if (nanos >= 0) {
            sleep(nanos / 1_000_000, (int) (nanos % 1_000_000));
        }
    }

    @Deprecated
    public final void stop() {
        throw new UnsupportedOperationException();
    }

    public static void sleep(long millis) throws InterruptedException {
        if (millis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        if (cvmSleep(millis)) {
            throw new InterruptedException("sleep interrupted");
        }
    }

    public static void sleep(long millis, int nanos) throws InterruptedException {
        if (millis < 0) {
            throw new IllegalArgumentException("timeout value is negative");
        }
        if (nanos < 0 || nanos > 999999) {
            throw new IllegalArgumentException("nanosecond timeout value out of range");
        }
        sleep(nanos > 0 && millis < Long.MAX_VALUE ? millis + 1 : millis);
    }

    public static void yield() {
        cvmYield();
    }

    public static void onSpinWait() {
        cvmYield();
    }

    public void interrupt() {
        if (state == 1) {
            cvmInterrupt(this);
        } else if (state == 0) {
            interrupted = true;
        }
    }

    public boolean isInterrupted() {
        return state == 1 ? cvmIsInterrupted(this, false) : state == 0 && interrupted;
    }

    public static boolean interrupted() {
        Thread t = currentThread();
        return cvmIsInterrupted(t, true);
    }

    public final boolean isAlive() {
        return state == 1;
    }

    public final boolean isDaemon() {
        return daemon;
    }

    public final void setDaemon(boolean on) {
        if (virtual && !on) {
            throw new IllegalArgumentException("'false' not legal for virtual threads");
        }
        if (state != 0) {
            throw new IllegalThreadStateException();
        }
        daemon = on;
    }

    public final boolean isVirtual() {
        return virtual;
    }

    public static Builder.OfVirtual ofVirtual() {
        return new CvmThreadBuilder.Virtual();
    }

    public static Builder.OfPlatform ofPlatform() {
        return new CvmThreadBuilder.Platform();
    }

    public static Thread startVirtualThread(Runnable task) {
        return ofVirtual().start(task);
    }

    public final String getName() {
        return name;
    }

    public final synchronized void setName(String name) {
        if (name == null) {
            throw new NullPointerException("name cannot be null");
        }
        this.name = name;
    }

    public final int getPriority() {
        return priority;
    }

    public final void setPriority(int newPriority) {
        if (newPriority > MAX_PRIORITY || newPriority < MIN_PRIORITY) {
            throw new IllegalArgumentException();
        }
        if (!virtual) {
            priority = newPriority;
        }
    }

    @Deprecated
    public long getId() {
        return tid;
    }

    public final long threadId() {
        return tid;
    }

    public State getState() {
        if (state == 0) {
            return State.NEW;
        }
        if (state == 2) {
            return State.TERMINATED;
        }
        switch (cvmBlocking(this)) {
            case 1:
                return State.BLOCKED;
            case 2:
                return State.WAITING;
            case 3:
                return State.TIMED_WAITING;
            default:
                return State.RUNNABLE;
        }
    }

    public static boolean holdsLock(Object obj) {
        if (obj == null) {
            throw new NullPointerException();
        }
        return cvmHoldsLock(obj);
    }

    /** The loader set for this thread, else the parent's, else the system loader. */
    public ClassLoader getContextClassLoader() {
        return contextClassLoaderSet ? contextClassLoader : ClassLoader.getSystemClassLoader();
    }

    public void setContextClassLoader(ClassLoader cl) {
        contextClassLoader = cl;
        contextClassLoaderSet = true;
    }

    public UncaughtExceptionHandler getUncaughtExceptionHandler() {
        return uncaughtExceptionHandler;
    }

    public void setUncaughtExceptionHandler(UncaughtExceptionHandler ueh) {
        uncaughtExceptionHandler = ueh;
    }

    public static UncaughtExceptionHandler getDefaultUncaughtExceptionHandler() {
        return defaultUncaughtExceptionHandler;
    }

    public static void setDefaultUncaughtExceptionHandler(UncaughtExceptionHandler ueh) {
        defaultUncaughtExceptionHandler = ueh;
    }

    static Object scopedValueBindings() {
        return currentThread().scopedValueBindings;
    }

    static void setScopedValueBindings(Object bindings) {
        currentThread().scopedValueBindings = bindings;
    }

    /** Never reached: HotSpot drops the bindings on a stack overflow, images keep them. */
    static Object findScopedValueBindings() {
        return null;
    }

    static Object[] scopedValueCache() {
        return currentThread().scopedValueCache;
    }

    static void setScopedValueCache(Object[] cache) {
        currentThread().scopedValueCache = cache;
    }

    static void ensureMaterializedForStackWalk(Object o) {
    }

    ThreadContainer threadContainer() {
        return container;
    }

    StackableScope headStackableScopes() {
        return headStackableScopes;
    }

    static void setHeadStackableScope(StackableScope scope) {
        currentThread().headStackableScopes = scope;
    }

    ThreadLocal.ThreadLocalMap threadLocals() {
        return threadLocals;
    }

    void setThreadLocals(ThreadLocal.ThreadLocalMap map) {
        threadLocals = map;
    }

    void setInheritableThreadLocals(ThreadLocal.ThreadLocalMap map) {
        inheritableThreadLocals = map;
    }

    ThreadLocal.ThreadLocalMap inheritableThreadLocals() {
        return inheritableThreadLocals;
    }

    ThreadLocal.ThreadLocalMap terminatingThreadLocals() {
        return terminatingThreadLocals;
    }

    void setTerminatingThreadLocals(ThreadLocal.ThreadLocalMap map) {
        terminatingThreadLocals = map;
    }

    public String toString() {
        if (virtual) {
            StringBuilder sb = new StringBuilder("VirtualThread[#");
            sb.append(tid);
            if (!name.isEmpty()) {
                sb.append(',').append(name);
            }
            sb.append("]/");
            // In lower case; String.toLowerCase would bring Locale into every image.
            String state = getState().name();
            for (int i = 0; i < state.length(); i++) {
                char c = state.charAt(i);
                sb.append(c == '_' ? c : (char) (c + ('a' - 'A')));
            }
            return sb.toString();
        }
        return "Thread[#" + tid + "," + name + "," + priority + "," + "main" + "]";
    }

    /** Thread.Builder, as the JDK declares it (implemented by CvmThreadBuilder). */
    public interface Builder {
        Builder name(String name);

        Builder name(String prefix, long start);

        Builder inheritInheritableThreadLocals(boolean inherit);

        Builder uncaughtExceptionHandler(UncaughtExceptionHandler ueh);

        Thread unstarted(Runnable task);

        Thread start(Runnable task);

        java.util.concurrent.ThreadFactory factory();

        interface OfPlatform extends Builder {
            @Override
            OfPlatform name(String name);

            @Override
            OfPlatform name(String prefix, long start);

            @Override
            OfPlatform inheritInheritableThreadLocals(boolean inherit);

            OfPlatform group(ThreadGroup group);

            @Override
            OfPlatform uncaughtExceptionHandler(UncaughtExceptionHandler ueh);

            OfPlatform daemon(boolean on);

            default OfPlatform daemon() {
                return daemon(true);
            }

            OfPlatform priority(int priority);

            OfPlatform stackSize(long stackSize);
        }

        interface OfVirtual extends Builder {
            @Override
            OfVirtual name(String name);

            @Override
            OfVirtual name(String prefix, long start);

            @Override
            OfVirtual inheritInheritableThreadLocals(boolean inherit);

            @Override
            OfVirtual uncaughtExceptionHandler(UncaughtExceptionHandler ueh);
        }
    }

    public enum State {
        NEW,
        RUNNABLE,
        BLOCKED,
        WAITING,
        TIMED_WAITING,
        TERMINATED;
    }

    @FunctionalInterface
    public interface UncaughtExceptionHandler {
        void uncaughtException(Thread t, Throwable e);
    }

    private static native Thread cvmCurrent();

    private static native void cvmSetCurrent(Thread t);

    private static native void cvmStart(Thread t, boolean daemon, boolean interrupted);

    /** A virtual thread: a continuation on the carrier (substrate/src/threads.rs). */
    private static native void cvmStartVirtual(Thread t, boolean interrupted);

    private static native boolean cvmSleep(long millis);

    private static native void cvmYield();

    private static native void cvmInterrupt(Thread t);

    private static native boolean cvmIsInterrupted(Thread t, boolean clear);

    private static native boolean cvmHoldsLock(Object o);

    /** Why the started thread is blocked: 0 not, 1 monitor, 2 waiting, 3 timed; -1 ended. */
    private static native int cvmBlocking(Thread t);
}
