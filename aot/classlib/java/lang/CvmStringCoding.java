// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.nio.charset.Charset;
import java.nio.charset.CharsetDecoder;
import java.nio.charset.MalformedInputException;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for
// String's general charset paths. Images have only the standard charsets, and
// String handles all but UTF-16 and UTF-32 itself; coding those here keeps
// the java.nio buffer and coder machinery out of every image.
final class CvmStringCoding {
    private static final char BOM = '﻿';
    private static final char REPLACEMENT = '�';

    private CvmStringCoding() {
    }

    /** The `width` bytes at `at`, as a number. */
    private static int unit(byte[] b, int at, int width, boolean little) {
        int v = 0;
        for (int i = 0; i < width; i++) {
            v = v << 8 | b[little ? at + width - 1 - i : at + i] & 0xFF;
        }
        return v;
    }

    private static int put(byte[] b, int at, int width, boolean little, int v) {
        for (int i = 0; i < width; i++) {
            b[little ? at + i : at + width - 1 - i] = (byte) (v >> 8 * i);
        }
        return at + width;
    }

    static int decodeWithDecoder(CharsetDecoder cd, char[] dst, byte[] src, int offset, int length) {
        String name = cd.charset().name();
        int width = name.startsWith("UTF-32") ? 4 : 2;
        boolean little = name.endsWith("LE");
        int at = offset;
        int end = offset + length;
        // UTF-16BE and UTF-16LE take a byte order mark for a character.
        boolean either = name.length() == 6;
        if (length >= width && (either || width == 4)) {
            if (unit(src, at, width, little) == BOM) {
                at += width;
            } else if (either && unit(src, at, width, true) == BOM) {
                little = true;
                at += width;
            }
        }
        int n = 0;
        while (at < end) {
            int left = end - at;
            int c = left < width ? -1 : unit(src, at, width, little);
            at += width;
            if (width == 4) {
                if (Character.isValidCodePoint(c)) {
                    n += Character.toChars(c, dst, n);
                } else {
                    dst[n++] = REPLACEMENT;
                }
            } else if (c == -1 || Character.isLowSurrogate((char) c)) {
                dst[n++] = REPLACEMENT;
            } else if (!Character.isHighSurrogate((char) c)) {
                dst[n++] = (char) c;
            } else {
                // With the unit after it: both, or one replacement for all that is left.
                char low = left < 4 ? 0 : (char) unit(src, at, 2, little);
                at = left < 4 ? end : at + 2;
                if (Character.isLowSurrogate(low)) {
                    dst[n++] = (char) c;
                    dst[n++] = low;
                } else {
                    dst[n++] = REPLACEMENT;
                }
            }
        }
        return n;
    }

    static byte[] encodeWithEncoder(Charset cs, byte coder, byte[] val, boolean doReplace) {
        String name = cs.name();
        int width = name.startsWith("UTF-32") ? 4 : 2;
        boolean little = name.endsWith("LE");
        int length = val.length >> coder;
        byte[] out = new byte[width * (length + 1)];
        int n = name.equals("UTF-16") && length > 0 ? put(out, 0, 2, false, BOM) : 0;
        for (int i = 0; i < length; i++) {
            int c = coder == 0 ? val[i] & 0xFF : StringUTF16.getChar(val, i);
            if (Character.isSurrogate((char) c)) {
                char low = i + 1 < length && Character.isHighSurrogate((char) c) ? StringUTF16.getChar(val, i + 1) : 0;
                if (Character.isLowSurrogate(low)) {
                    i++;
                    if (width == 4) {
                        c = Character.toCodePoint((char) c, low);
                    } else {
                        n = put(out, n, 2, little, c);
                        c = low;
                    }
                } else if (doReplace) {
                    c = REPLACEMENT;
                } else {
                    throw new IllegalArgumentException(new MalformedInputException(1));
                }
            }
            n = put(out, n, width, little, c);
        }
        return java.util.Arrays.copyOf(out, n);
    }
}
