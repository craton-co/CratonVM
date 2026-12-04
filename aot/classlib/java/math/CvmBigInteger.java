// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.math;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for
// BigInteger's Toom-Cook multiplication and squaring, whose steps are
// fork/join tasks: the JDK's Karatsuba algorithm gives the same result.
// classlib-stubs opens its private methods to javac.
//
// shortcut: asymptotically slower from about 2,300 digits on; write the
// Toom-Cook steps out here if programs need it.
final class CvmBigInteger {
    private CvmBigInteger() {
    }

    static BigInteger multiplyToomCook3(BigInteger a, BigInteger b, boolean parallel, int depth) {
        return BigInteger.multiplyKaratsuba(a, b);
    }

    static BigInteger squareToomCook3(Object a, boolean parallel, int depth) {
        return ((BigInteger) a).squareKaratsuba();
    }
}
