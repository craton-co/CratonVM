// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): stands in for the JDK class
// until java.base is part of the closed world.
public final class System {
    // Not final: setIn, setOut and setErr replace them.
    public static java.io.InputStream in = new java.io.BufferedInputStream(new java.io.CvmStd.In());
    public static java.io.PrintStream out = new java.io.PrintStream(new java.io.CvmStd(1), true,
            sun.nio.cs.UTF_8.INSTANCE);
    public static java.io.PrintStream err = new java.io.PrintStream(new java.io.CvmStd(2), true,
            sun.nio.cs.UTF_8.INSTANCE);
    /** The properties, once the program asks for all of them or changes one. */
    private static java.util.Properties props;
    private static final String[] PROPERTIES = {"line.separator", "file.separator", "path.separator", "java.version",
        "java.specification.version", "java.specification.name", "java.specification.vendor",
        "java.vm.specification.version", "java.vm.specification.name", "java.vm.specification.vendor",
        "java.vm.name", "java.vendor", "java.home", "java.class.version", "java.class.path", "java.io.tmpdir", "java.library.path",
        "os.name", "os.arch", "os.version", "user.dir", "user.home", "user.name", "user.language", "file.encoding",
        "native.encoding", "stdout.encoding", "stderr.encoding", "stdin.encoding", "sun.jnu.encoding",
        "java.util.logging.SimpleFormatter.format", "org.graalvm.nativeimage.imagecode",
        "org.graalvm.nativeimage.kind"};

    private System() {
    }

    /** HotSpot's checks and messages, then a raw element copy. */
    public static void arraycopy(Object src, int srcPos, Object dest, int destPos, int length) {
        if (src == null || dest == null) {
            throw new NullPointerException();
        }
        int s = cvmArrayKind(src);
        int d = cvmArrayKind(dest);
        if (s < 0) {
            throw new ArrayStoreException("arraycopy: source type "
                    + Throwable.cvmClassName(src) + " is not an array");
        }
        if (d < 0) {
            throw new ArrayStoreException("arraycopy: destination type "
                    + Throwable.cvmClassName(dest) + " is not an array");
        }
        if (s != d) {
            throw new ArrayStoreException("arraycopy: type mismatch: can not copy "
                    + cvmName(s) + "[] into " + cvmName(d) + "[]");
        }
        int srcLength = cvmArrayLength(src);
        int destLength = cvmArrayLength(dest);
        if (srcPos < 0) {
            throw new ArrayIndexOutOfBoundsException("arraycopy: source index " + srcPos
                    + " out of bounds for " + cvmName(s) + "[" + srcLength + "]");
        }
        if (destPos < 0) {
            throw new ArrayIndexOutOfBoundsException("arraycopy: destination index " + destPos
                    + " out of bounds for " + cvmName(d) + "[" + destLength + "]");
        }
        if (length < 0) {
            throw new ArrayIndexOutOfBoundsException("arraycopy: length " + length + " is negative");
        }
        if ((long) srcPos + length > srcLength) {
            throw new ArrayIndexOutOfBoundsException("arraycopy: last source index "
                    + ((long) srcPos + length) + " out of bounds for " + cvmName(s) + "[" + srcLength + "]");
        }
        if ((long) destPos + length > destLength) {
            throw new ArrayIndexOutOfBoundsException("arraycopy: last destination index "
                    + ((long) destPos + length) + " out of bounds for " + cvmName(d) + "[" + destLength + "]");
        }
        if (length > 0) {
            if (s == 2 && src.getClass() != dest.getClass() && dest.getClass() != Object[].class) {
                copyChecked((Object[]) src, srcPos, (Object[]) dest, destPos, length);
            } else {
                cvmCopy(src, srcPos, dest, destPos, length);
            }
        }
    }

    /**
     * Reference arrays of different types: each element must fit the
     * destination; the ones before a misfit are copied, as on HotSpot.
     */
    private static void copyChecked(Object[] src, int srcPos, Object[] dest, int destPos, int length) {
        for (int i = 0; i < length; i++) {
            Object v = src[srcPos + i];
            if (v != null && !cvmStoreCheck(dest, v)) {
                throw new ArrayStoreException("arraycopy: element type mismatch: can not cast one of the elements of "
                        + src.getClass().getComponentType().getName() + "[] to the type of the destination array, "
                        + dest.getClass().getComponentType().getName());
            }
            dest[destPos + i] = v;
        }
    }

    /** Whether `value` may be stored in `array` (the builder's store check). */
    private static native boolean cvmStoreCheck(Object array, Object value);

    /** HotSpot's element-type name for array kind `kind` (an array class id). */
    private static String cvmName(int kind) {
        switch (kind) {
            case 2: return "object array";
            case 3: return "boolean";
            case 4: return "char";
            case 5: return "float";
            case 6: return "double";
            case 7: return "byte";
            case 8: return "short";
            case 9: return "int";
            default: return "long";
        }
    }

    public static void setIn(java.io.InputStream in) {
        System.in = in;
    }

    public static void setOut(java.io.PrintStream out) {
        System.out = out;
    }

    public static void setErr(java.io.PrintStream err) {
        System.err = err;
    }

    /** The `-Dname=value` options the program was started with, before its own arguments. */
    private static String[] options;

    static String[] cvmOptions(String[] args) {
        int n = 0;
        while (n < args.length && args[n].startsWith("-D")) {
            n++;
        }
        if (n == 0) {
            return args;
        }
        options = new String[n];
        String[] rest = new String[args.length - n];
        for (int i = 0; i < args.length; i++) {
            if (i < n) {
                options[i] = args[i].substring(2);
            } else {
                rest[i - n] = args[i];
            }
        }
        return rest;
    }

    public static String getProperty(String key) {
        checkKey(key);
        java.util.Properties p = props;
        return p == null ? builtin(key) : p.getProperty(key);
    }

    private static String builtin(String key) {
        for (int i = options == null ? -1 : options.length - 1; i >= 0; i--) {
            String o = options[i];
            if (o.equals(key)) {
                return "";
            }
            if (o.length() > key.length() && o.charAt(key.length()) == '=' && o.startsWith(key)) {
                return o.substring(key.length() + 1);
            }
        }
        switch (key) {
            case "line.separator": return "\n";
            case "file.separator": return "/";
            case "path.separator": return ":";
            case "java.version": return "25";
            case "java.specification.version": case "java.vm.specification.version": return "25";
            case "java.specification.name": return "Java Platform API Specification";
            case "java.vm.specification.name": return "Java Virtual Machine Specification";
            case "java.specification.vendor": case "java.vm.specification.vendor": return "Oracle Corporation";
            case "java.vm.name": return "CratonVM Native Image";
            case "java.vendor": return "Craton Software Company";
            case "java.class.version": return "69.0";
            // How frameworks know GraalVM's images, and so these.
            case "org.graalvm.nativeimage.imagecode": return "runtime";
            case "org.graalvm.nativeimage.kind": return "executable";
            // Holds the JDK files the builder embedded (CvmSys.open).
            case "java.home": return "/java.home";
            // Without the JDK's date and method, whose %t conversions images lack.
            case "java.util.logging.SimpleFormatter.format": return "%4$s: %5$s%6$s%n";
            case "java.class.path": case "java.library.path": return "";
            case "java.io.tmpdir": return "/tmp";
            case "os.name": return "Linux";
            case "os.arch": return "amd64";
            case "os.version": return CvmEnv.osVersion();
            case "user.dir": return CvmEnv.workingDirectory();
            case "user.home": return CvmEnv.get("HOME", "?");
            case "user.name": return CvmEnv.get("USER", "?");
            case "user.language": return "en";
            case "file.encoding": case "native.encoding": case "stdout.encoding": case "stderr.encoding":
            case "stdin.encoding": case "sun.jnu.encoding": return "UTF-8";
            default: return null;
        }
    }

    public static java.util.Properties getProperties() {
        synchronized (PROPERTIES) {
            if (props == null) {
                java.util.Properties p = new java.util.Properties();
                for (String key : PROPERTIES) {
                    p.setProperty(key, builtin(key));
                }
                for (int i = 0; options != null && i < options.length; i++) {
                    int at = options[i].indexOf('=');
                    String key = at < 0 ? options[i] : options[i].substring(0, at);
                    p.setProperty(key, builtin(key));
                }
                props = p;
            }
            return props;
        }
    }

    public static void setProperties(java.util.Properties p) {
        synchronized (PROPERTIES) {
            props = p;
        }
    }

    public static String setProperty(String key, String value) {
        checkKey(key);
        return (String) getProperties().setProperty(key, value);
    }

    public static String clearProperty(String key) {
        checkKey(key);
        return (String) getProperties().remove(key);
    }

    public static String getProperty(String key, String def) {
        String v = getProperty(key);
        return v == null ? def : v;
    }

    /** Ends the process once the shutdown hooks have run. */
    public static void exit(int status) {
        Runtime.getRuntime().exit(status);
    }

    public static Logger getLogger(String name) {
        return new CvmLogger(java.util.Objects.requireNonNull(name));
    }

    public static Logger getLogger(String name, java.util.ResourceBundle bundle) {
        java.util.Objects.requireNonNull(bundle);
        return getLogger(name);
    }

    /** The JDK's interface (it is nested in the class this one replaces). */
    public interface Logger {
        enum Level {
            ALL(Integer.MIN_VALUE), TRACE(400), DEBUG(500), INFO(800), WARNING(900), ERROR(1000),
            OFF(Integer.MAX_VALUE);

            private final int severity;

            Level(int severity) {
                this.severity = severity;
            }

            public final String getName() {
                return name();
            }

            public final int getSeverity() {
                return severity;
            }
        }

        String getName();

        boolean isLoggable(Level level);

        default void log(Level level, String msg) {
            log(level, (java.util.ResourceBundle) null, msg, (Object[]) null);
        }

        default void log(Level level, java.util.function.Supplier<String> msgSupplier) {
            if (isLoggable(level)) {
                log(level, (java.util.ResourceBundle) null, msgSupplier.get(), (Object[]) null);
            }
        }

        default void log(Level level, Object obj) {
            if (isLoggable(level)) {
                log(level, (java.util.ResourceBundle) null, obj.toString(), (Object[]) null);
            }
        }

        default void log(Level level, String msg, Throwable thrown) {
            log(level, null, msg, thrown);
        }

        default void log(Level level, java.util.function.Supplier<String> msgSupplier, Throwable thrown) {
            if (isLoggable(level)) {
                log(level, null, msgSupplier.get(), thrown);
            }
        }

        default void log(Level level, String format, Object... params) {
            log(level, null, format, params);
        }

        void log(Level level, java.util.ResourceBundle bundle, String msg, Throwable thrown);

        void log(Level level, java.util.ResourceBundle bundle, String format, Object... params);
    }

    public static java.nio.channels.Channel inheritedChannel() {
        return null;
    }

    @Deprecated
    public static SecurityManager getSecurityManager() {
        return null;
    }

    @Deprecated
    public static void setSecurityManager(SecurityManager sm) {
        throw new UnsupportedOperationException("Setting a Security Manager is not supported");
    }

    /** The JDK's libraries are linked into the image; there are no others. */
    public static void loadLibrary(String libname) {
    }

    public static void load(String filename) {
        throw new UnsatisfiedLinkError(filename + ": a native image loads no libraries");
    }

    /** As where the streams are not a terminal's. */
    public static java.io.Console console() {
        return null;
    }

    @Deprecated
    public static void runFinalization() {
    }

    public static String mapLibraryName(String libname) {
        return "lib" + libname + ".so";
    }

    static native void cvmExit(int status);

    public static void gc() {
        cvmGc();
    }

    static native void cvmGc();

    /** The heap's bytes: 0 the most, 1 now, 2 free. */
    static native long cvmHeap(int which);

    public static String getenv(String name) {
        return ProcessEnvironment.getenv(name);
    }

    public static java.util.Map<String, String> getenv() {
        return ProcessEnvironment.getenv();
    }

    public static int identityHashCode(Object x) {
        return x == null ? 0 : cvmIdentityHash(x);
    }

    private static native int cvmIdentityHash(Object x);

    public static String lineSeparator() {
        return "\n";
    }

    private static void checkKey(String key) {
        if (key == null) {
            throw new NullPointerException("key can't be null");
        }
        if (key.isEmpty()) {
            throw new IllegalArgumentException("key can't be empty");
        }
    }

    /** Monotonic nanoseconds (CLOCK_MONOTONIC), as HotSpot on Linux. */
    public static native long nanoTime();

    /** Milliseconds since the epoch (CLOCK_REALTIME). */
    public static native long currentTimeMillis();

    /** The array class id of `o`, or -1 when it is not an array. */
    private static native int cvmArrayKind(Object o);

    private static native int cvmArrayLength(Object o);

    /** Overlap-safe copy of `length` elements of two same-kind arrays. */
    private static native void cvmCopy(Object src, int srcPos, Object dest, int destPos, int length);
}
