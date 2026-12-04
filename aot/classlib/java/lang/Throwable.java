// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): stands in for the JDK class
// until java.base is part of the closed world.
public class Throwable {
    private String detailMessage;
    private Throwable cause = this;
    /** The method and the line of each frame, innermost first ({@link #cvmBacktrace}). */
    private int[] backtrace;
    /** The same once asked for, or what the program set. */
    private StackTraceElement[] trace;
    private Throwable[] suppressed = new Throwable[0];

    public Throwable() {
        fillInStackTrace();
    }

    public Throwable(String message) {
        fillInStackTrace();
        detailMessage = message;
    }

    public Throwable(String message, Throwable cause) {
        fillInStackTrace();
        detailMessage = message;
        this.cause = cause;
    }

    public Throwable(Throwable cause) {
        fillInStackTrace();
        detailMessage = (cause == null ? null : cause.toString());
        this.cause = cause;
    }

    protected Throwable(String message, Throwable cause, boolean enableSuppression, boolean writableStackTrace) {
        if (writableStackTrace) {
            fillInStackTrace();
        } else {
            trace = new StackTraceElement[0];
        }
        detailMessage = message;
        this.cause = cause;
    }

    public String getMessage() {
        return detailMessage;
    }

    public String getLocalizedMessage() {
        return getMessage();
    }

    public Throwable getCause() {
        return (cause == this ? null : cause);
    }

    public Throwable initCause(Throwable cause) {
        if (this.cause != this) {
            throw new IllegalStateException("Can't overwrite cause with "
                    + (cause == null ? "a null" : cause.toString()), this);
        }
        if (cause == this) {
            throw new IllegalArgumentException("Self-causation not permitted", this);
        }
        this.cause = cause;
        return this;
    }

    public final void addSuppressed(Throwable exception) {
        if (exception == this) {
            throw new IllegalArgumentException("Self-suppression not permitted", exception);
        }
        if (exception == null) {
            throw new NullPointerException("Cannot suppress a null exception.");
        }
        Throwable[] grown = new Throwable[suppressed.length + 1];
        System.arraycopy(suppressed, 0, grown, 0, suppressed.length);
        grown[suppressed.length] = exception;
        suppressed = grown;
    }

    public final Throwable[] getSuppressed() {
        return suppressed.clone();
    }

    public Throwable fillInStackTrace() {
        backtrace = cvmBacktrace();
        trace = null;
        return this;
    }

    public String toString() {
        String s = cvmClassName(this);
        String message = getLocalizedMessage();
        return (message != null) ? (s + ": " + message) : s;
    }

    public void printStackTrace() {
        StringBuilder out = new StringBuilder();
        cvmPrint(out, this, "", "", null, new Throwable[0]);
        System.err.print(out.toString());
    }

    public void printStackTrace(java.io.PrintStream s) {
        StringBuilder out = new StringBuilder();
        cvmPrint(out, this, "", "", null, new Throwable[0]);
        s.print(out.toString());
    }

    public void printStackTrace(java.io.PrintWriter s) {
        StringBuilder out = new StringBuilder();
        cvmPrint(out, this, "", "", null, new Throwable[0]);
        s.print(out.toString());
    }

    public StackTraceElement[] getStackTrace() {
        return cvmTrace().clone();
    }

    public void setStackTrace(StackTraceElement[] stackTrace) {
        StackTraceElement[] copy = stackTrace.clone();
        for (int i = 0; i < copy.length; i++) {
            if (copy[i] == null) {
                throw new NullPointerException("stackTrace[" + i + "]");
            }
        }
        trace = copy;
    }

    private StackTraceElement[] cvmTrace() {
        if (trace == null) {
            int[] b = backtrace;
            StackTraceElement[] out = new StackTraceElement[b.length / 2];
            for (int i = 0; i < out.length; i++) {
                int m = b[2 * i];
                int line = b[2 * i + 1];
                out[i] = cvmElement(m, line);
            }
            trace = out;
        }
        return trace;
    }

    /**
     * HotSpot's printEnclosedStackTrace: frames not shared with the
     * enclosing trace, then suppressed exceptions (indented), then the
     * cause; a throwable seen before prints as a circular reference.
     * Returns the throwables printed so far.
     */
    private static Throwable[] cvmPrint(StringBuilder out, Throwable t, String caption, String prefix,
            StackTraceElement[] enclosing, Throwable[] seen) {
        for (Throwable s : seen) {
            if (s == t) {
                cvmLine(out, prefix + caption + "[CIRCULAR REFERENCE: " + t.toString() + "]");
                return seen;
            }
        }
        Throwable[] now = new Throwable[seen.length + 1];
        System.arraycopy(seen, 0, now, 0, seen.length);
        now[seen.length] = t;
        StackTraceElement[] trace = t.cvmTrace();
        int m = trace.length - 1;
        int n = enclosing == null ? -1 : enclosing.length - 1;
        while (m >= 0 && n >= 0 && trace[m].equals(enclosing[n])) {
            m--;
            n--;
        }
        int inCommon = trace.length - 1 - m;
        cvmLine(out, prefix + caption + t.toString());
        for (int i = 0; i <= m; i++) {
            cvmLine(out, prefix + "\tat " + trace[i]);
        }
        if (inCommon != 0) {
            cvmLine(out, prefix + "\t... " + inCommon + " more");
        }
        for (Throwable s : t.suppressed) {
            now = cvmPrint(out, s, "Suppressed: ", prefix + "\t", trace, now);
        }
        Throwable cause = t.getCause();
        if (cause != null) {
            now = cvmPrint(out, cause, "Caused by: ", prefix, trace, now);
        }
        return now;
    }

    private static void cvmLine(StringBuilder out, String line) {
        out.append(line).append(System.lineSeparator());
    }

    // The image entry's handler for an exception that leaves main.
    static void cvmUncaught(Throwable t) {
        System.err.print("Exception in thread \"main\" ");
        t.printStackTrace();
    }

    private static native int[] cvmBacktrace();

    static StackTraceElement cvmElement(int m, int line) {
        return new StackTraceElement(null, (String) cvmMethodPart(m, 3), null, (String) cvmMethodPart(m, 0),
                (String) cvmMethodPart(m, 1), (String) cvmMethodPart(m, 2), line == 0 ? -1 : line);
    }

    /** What {@link #cvmBacktrace} found where this was made. */
    final int[] cvmFrames() {
        return backtrace;
    }

    /** The class's name (0), name (1), file (2), module (3) or Class (4) of a method `cvmBacktrace` gave, or null. */
    static native Object cvmMethodPart(int method, int part);

    static native String cvmClassName(Object o);
}
