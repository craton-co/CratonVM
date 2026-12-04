// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.util;

import java.util.List;
import java.util.function.BiFunction;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// Preconditions.outOfBounds: the JDK boxes the indexes into List.of and
// formats them with String.format; this builds the same messages and
// exceptions from the array, so images need neither.
//
// shortcut: only the JDK's own formatters (and none); a caller-supplied
// formatter stops with IllegalStateException. Stack traces lack the JDK's
// formatter frames (Preconditions$1/$4.apply, outOfBounds).
final class CvmPreconditions {
    private CvmPreconditions() {
    }

    static RuntimeException outOfBounds(
            BiFunction<String, List<Number>, ? extends RuntimeException> oobef,
            String checkKind,
            Number... args) {
        String message = message(checkKind, args);
        if (oobef == Preconditions.SIOOBE_FORMATTER) {
            return new StringIndexOutOfBoundsException(message);
        }
        if (oobef == Preconditions.AIOOBE_FORMATTER) {
            return new ArrayIndexOutOfBoundsException(message);
        }
        if (oobef == null || oobef == Preconditions.IOOBE_FORMATTER) {
            return new IndexOutOfBoundsException(message);
        }
        throw new IllegalStateException("custom out-of-bounds formatters are not supported in a native image");
    }

    /** Preconditions.outOfBoundsMessage over an array. */
    private static String message(String checkKind, Number[] args) {
        int expected = "checkIndex".equals(checkKind) ? 2
                : "checkFromToIndex".equals(checkKind) || "checkFromIndexSize".equals(checkKind) ? 3
                : 0;
        if (checkKind == null || expected == 0 || args.length != expected) {
            return "Range check failed: " + checkKind + " " + list(args);
        }
        String a = String.valueOf(args[0]);
        String b = String.valueOf(args[1]);
        if (expected == 2) {
            return "Index " + a + " out of bounds for length " + b;
        }
        String c = String.valueOf(args[2]);
        if ("checkFromToIndex".equals(checkKind)) {
            return "Range [" + a + ", " + b + ") out of bounds for length " + c;
        }
        return "Range [" + a + ", " + a + " + " + b + ") out of bounds for length " + c;
    }

    /** List.toString of the arguments. */
    private static String list(Number[] args) {
        StringBuilder sb = new StringBuilder("[");
        for (int i = 0; i < args.length; i++) {
            if (i > 0) {
                sb.append(", ");
            }
            sb.append(String.valueOf(args[i]));
        }
        return sb.append(']').toString();
    }
}
