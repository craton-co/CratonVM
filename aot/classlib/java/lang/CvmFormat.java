// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image method substitute (aot/src/classlib.rs, METHODS): stands in
// for String.format, which java.base uses to build its exception messages,
// so images do not pull in java.util.Formatter with its locale, calendar and
// time-zone machinery.
//
// shortcut: only the conversions JDK messages and toString methods use
// (%s %d %x %c %b %f %.Nf %n %%, explicit `%1$s` and relative `%<s`
// indexes), a width but no flags besides 0, locale en; anything else throws.
final class CvmFormat {
    private CvmFormat() {
    }

    static String format(String format, Object... args) {
        StringBuilder out = new StringBuilder();
        int next = 0;
        int last = -1;
        int n = format.length();
        for (int i = 0; i < n; i++) {
            char c = format.charAt(i);
            if (c != '%') {
                out.append(c);
                continue;
            }
            if (++i == n) {
                throw unsupported(format);
            }
            c = format.charAt(i);
            if (c == '%') {
                out.append('%');
                continue;
            }
            if (c == 'n') {
                out.append('\n');
                continue;
            }
            int index;
            int width = 0;
            char pad = ' ';
            int start = out.length();
            if (c == '<') {
                index = last;
                c = ++i < n ? format.charAt(i) : 0;
            } else {
                int digits = i;
                int value = 0;
                while (i < n && format.charAt(i) >= '0' && format.charAt(i) <= '9') {
                    value = value * 10 + (format.charAt(i) - '0');
                    i++;
                }
                if (i > digits && i < n && format.charAt(i) == '$') {
                    index = value - 1;
                    c = ++i < n ? format.charAt(i) : 0;
                } else {
                    width = value;
                    pad = i > digits && format.charAt(digits) == '0' ? '0' : ' ';
                    c = i < n ? format.charAt(i) : 0;
                    index = next++;
                }
            }
            // A precision, for %f only.
            int precision = -1;
            if (c == '.') {
                precision = 0;
                while (++i < n && format.charAt(i) >= '0' && format.charAt(i) <= '9') {
                    precision = precision * 10 + (format.charAt(i) - '0');
                }
                c = i < n ? format.charAt(i) : 0;
                if (c != 'f') {
                    throw unsupported(format);
                }
            }
            if (index < 0 || index >= args.length) {
                throw unsupported(format);
            }
            last = index;
            Object arg = args[index];
            switch (c) {
                case 'f':
                    out.append(arg == null ? "null" : fixed(((Number) arg).doubleValue(), precision < 0 ? 6 : precision));
                    break;
                case 's':
                case 'd':
                    out.append(String.valueOf(arg));
                    break;
                case 'x':
                    out.append(arg instanceof Long l ? Long.toHexString(l) : Integer.toHexString((Integer) arg));
                    break;
                case 'c':
                    out.append((char) (Character) arg);
                    break;
                case 'b':
                    out.append(arg == null ? "false" : arg instanceof Boolean b ? b.toString() : "true");
                    break;
                default:
                    throw unsupported(format);
            }
            while (out.length() - start < width) {
                out.insert(start, pad);
            }
        }
        return out.toString();
    }

    /** Formatter's %f: the JDK's own digits, rounded half-up, '.' (locale en). */
    private static String fixed(double value, int precision) {
        if (Double.isNaN(value)) {
            return "NaN";
        }
        boolean negative = Double.compare(value, 0.0) < 0;
        double magnitude = Math.abs(value);
        if (Double.isInfinite(magnitude)) {
            return negative ? "-Infinity" : "Infinity";
        }
        StringBuilder mantissa = new StringBuilder().append(
                jdk.internal.math.FormattedFPDecimal.valueOf(
                        magnitude, precision, jdk.internal.math.FormattedFPDecimal.PLAIN).getMantissa());
        // Formatter.addZeros: exactly `precision` digits after the point.
        int dot = mantissa.indexOf(".");
        int have = dot < 0 ? 0 : mantissa.length() - dot - 1;
        if (have < precision) {
            if (dot < 0) {
                mantissa.append('.');
            }
            for (; have < precision; have++) {
                mantissa.append('0');
            }
        }
        return negative ? "-" + mantissa : mantissa.toString();
    }

    private static IllegalArgumentException unsupported(String format) {
        return new IllegalArgumentException("format not supported in a native image: " + format);
    }
}
