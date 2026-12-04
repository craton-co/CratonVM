// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package sun.nio.cs;

import java.nio.charset.Charset;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// StandardCharsets.lookup, which finds the class of every charset the JDK
// ships by name.
//
// shortcut: Charset.forName finds only the charsets of
// java.nio.charset.StandardCharsets; another one throws
// UnsupportedCharsetException as an unknown name does. Add them here.
final class CvmCharsets {
    private CvmCharsets() {
    }

    static Charset lookup(Object self, String name) {
        if (is(name, "UTF-8", StandardCharsets.aliases_UTF_8())) {
            return UTF_8.INSTANCE;
        }
        if (is(name, "ISO-8859-1", StandardCharsets.aliases_ISO_8859_1())) {
            return ISO_8859_1.INSTANCE;
        }
        if (is(name, "US-ASCII", StandardCharsets.aliases_US_ASCII())) {
            return US_ASCII.INSTANCE;
        }
        if (is(name, "UTF-16", StandardCharsets.aliases_UTF_16())) {
            return java.nio.charset.StandardCharsets.UTF_16;
        }
        if (is(name, "UTF-16BE", StandardCharsets.aliases_UTF_16BE())) {
            return java.nio.charset.StandardCharsets.UTF_16BE;
        }
        if (is(name, "UTF-16LE", StandardCharsets.aliases_UTF_16LE())) {
            return java.nio.charset.StandardCharsets.UTF_16LE;
        }
        if (is(name, "UTF-32", StandardCharsets.aliases_UTF_32())) {
            return java.nio.charset.StandardCharsets.UTF_32;
        }
        if (is(name, "UTF-32BE", StandardCharsets.aliases_UTF_32BE())) {
            return java.nio.charset.StandardCharsets.UTF_32BE;
        }
        if (is(name, "UTF-32LE", StandardCharsets.aliases_UTF_32LE())) {
            return java.nio.charset.StandardCharsets.UTF_32LE;
        }
        return null;
    }

    private static boolean is(String wanted, String name, String[] aliases) {
        if (wanted.equalsIgnoreCase(name)) {
            return true;
        }
        for (String alias : aliases) {
            if (wanted.equalsIgnoreCase(alias)) {
                return true;
            }
        }
        return false;
    }
}
