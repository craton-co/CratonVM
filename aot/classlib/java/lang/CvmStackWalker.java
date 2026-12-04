// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.function.Consumer;
import java.util.function.Function;
import java.util.stream.Stream;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for
// StackWalker, on the frames a Throwable records.
//
// shortcut: no method types, bytecode indices or hidden frames.
final class CvmStackWalker {
    private CvmStackWalker() {
    }

    private static final class Frame implements StackWalker.StackFrame {
        private final int method;
        private final int line;
        private final boolean retain;

        Frame(int method, int line, boolean retain) {
            this.method = method;
            this.line = line;
            this.retain = retain;
        }

        public String getClassName() {
            return (String) Throwable.cvmMethodPart(method, 0);
        }

        public String getMethodName() {
            return (String) Throwable.cvmMethodPart(method, 1);
        }

        public Class<?> getDeclaringClass() {
            if (!retain) {
                throw new UnsupportedOperationException("No access to RETAIN_CLASS_REFERENCE");
            }
            return (Class<?>) Throwable.cvmMethodPart(method, 4);
        }

        public int getByteCodeIndex() {
            return -1;
        }

        public String getFileName() {
            return (String) Throwable.cvmMethodPart(method, 2);
        }

        public int getLineNumber() {
            return line == 0 ? -1 : line;
        }

        public boolean isNativeMethod() {
            return false;
        }

        public StackTraceElement toStackTraceElement() {
            return Throwable.cvmElement(method, line);
        }

        public String toString() {
            return toStackTraceElement().toString();
        }
    }

    private static List<StackWalker.StackFrame> frames(Object self) {
        boolean retain = ((StackWalker) self).hasOption(StackWalker.Option.RETAIN_CLASS_REFERENCE);
        int[] f = new Throwable().cvmFrames();
        List<StackWalker.StackFrame> out = new ArrayList<>(f.length / 2);
        for (int i = 0; i < f.length; i += 2) {
            if (Throwable.cvmMethodPart(f[i], 4) != StackWalker.class) {
                out.add(new Frame(f[i], f[i + 1], retain));
            }
        }
        return out;
    }

    static Object walk(Object self, Function<? super Stream<StackWalker.StackFrame>, ?> function) {
        Objects.requireNonNull(function);
        return function.apply(frames(self).stream());
    }

    static void forEach(Object self, Consumer<? super StackWalker.StackFrame> action) {
        Objects.requireNonNull(action);
        frames(self).forEach(action);
    }

    static Class<?> getCallerClass(Object self) {
        if (!((StackWalker) self).hasOption(StackWalker.Option.RETAIN_CLASS_REFERENCE)) {
            throw new UnsupportedOperationException("The stack walker does not have RETAIN_CLASS_REFERENCE access");
        }
        List<StackWalker.StackFrame> f = frames(self);
        if (f.size() < 2) {
            throw new IllegalCallerException("no caller frame");
        }
        return f.get(1).getDeclaringClass();
    }
}
