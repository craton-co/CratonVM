// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

// Native images: String.format as the JDK has it, for code outside the JDK
// (aot/src/world.rs, full_format; java.lang.CvmFormat is the JDK's own).
final class CvmFormat {
    private CvmFormat() {
    }

    /**
     * LogRecord$CallerFinder: a log message names its logger, not the method
     * that wrote it, which the JDK finds with a StackWalker.
     */
    static Optional<StackWalker.StackFrame> get(Object self) {
        return Optional.empty();
    }

    /** ManagementFactory: none of the JDK's own monitoring beans, which read the running VM. */
    static Collection<Object> platformComponents() {
        return List.of();
    }

    // shortcut: Formatter writes numbers in English in every locale, so that a
    // program that formats them does not hold the locale data.

    static char getZero(Locale l) {
        return '0';
    }

    /** Formatter.FormatSpecifier's: `value` from `offset` on, grouped and padded. */
    static StringBuilder localizedMagnitude(Object self, Formatter fmt, StringBuilder sb, CharSequence value,
            int offset, int flags, int width, Locale l) {
        StringBuilder out = sb == null ? new StringBuilder() : sb;
        int begin = out.length();
        int dot = offset;
        while (dot < value.length() && value.charAt(dot) != '.') {
            dot++;
        }
        boolean grouped = Formatter.Flags.contains(flags, Formatter.Flags.GROUP);
        for (int i = offset; i < value.length(); i++) {
            out.append(value.charAt(i));
            if (grouped && i < dot - 1 && (dot - i) % 3 == 1) {
                out.append(',');
            }
        }
        if (width > out.length() && Formatter.Flags.contains(flags, Formatter.Flags.ZERO_PAD)) {
            out.insert(begin, "0".repeat(width - out.length()));
        }
        return out;
    }

    static String format(String format, Object... args) {
        return new Formatter().format(format, args).toString();
    }
}
