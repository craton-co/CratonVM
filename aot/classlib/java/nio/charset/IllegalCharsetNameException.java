// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.nio.charset;

// Native-image substitute (aot/src/classlib.rs): the JDK's version makes its
// message with String.valueOf(Object), and every image that prints reaches
// it through the UTF-8 charset, so each would hold every toString.
public class IllegalCharsetNameException extends IllegalArgumentException {
    private final String charsetName;

    public IllegalCharsetNameException(String charsetName) {
        super(charsetName == null ? "null" : charsetName);
        this.charsetName = charsetName;
    }

    public String getCharsetName() {
        return charsetName;
    }
}
