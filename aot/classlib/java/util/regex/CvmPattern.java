// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util.regex;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for the
// parts of Pattern that need Unicode data beyond java.lang.Character: the
// canonical-equivalence path (CANON_EQ: java.text.Normalizer and ICU) and
// named characters \N{...} (a zipped name table). Each would otherwise be
// in every image that uses a regular expression.
//
// shortcut: these throw; they come with Unicode normalization and names.
final class CvmPattern {
    private CvmPattern() {
    }

    static String normalize(String pattern) {
        throw new UnsupportedOperationException("Pattern.CANON_EQ is not supported in a native image");
    }

    static int N(Object p) {
        throw new UnsupportedOperationException(
                "named characters (\\N{...}) are not supported in a native image");
    }

    static boolean match(Object node, Matcher matcher, int i, CharSequence seq) {
        throw new UnsupportedOperationException("Pattern.CANON_EQ is not supported in a native image");
    }
}
