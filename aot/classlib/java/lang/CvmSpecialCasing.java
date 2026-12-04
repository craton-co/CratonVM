// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image method substitutes (aot/src/classlib.rs, METHODS) for
// ConditionalSpecialCasing. The final-sigma rule asks a word BreakIterator
// for word boundaries, which brings the locale-provider and resource-bundle
// machinery; the soft-dotted and "more above" rules (Lithuanian) need
// Unicode combining classes from ICU.
//
// shortcut: a word ends where a letter or digit is not followed by one,
// which agrees with the word BreakIterator around Greek letters; the
// combining-class rules throw. They come with java.text and ICU data.
final class CvmSpecialCasing {
    private CvmSpecialCasing() {
    }

    /** Unicode Final_Sigma: a cased letter before, none after, in the word. */
    static boolean isFinalCased(String src, int index, java.util.Locale locale) {
        int len = src.length();
        for (int i = index; i > 0 && !boundary(src, i); ) {
            int ch = src.codePointBefore(i);
            if (cased(ch)) {
                for (int j = index + Character.charCount(src.codePointAt(index)); j < len && !boundary(src, j); ) {
                    int after = src.codePointAt(j);
                    if (cased(after)) {
                        return false;
                    }
                    j += Character.charCount(after);
                }
                return true;
            }
            i -= Character.charCount(ch);
        }
        return false;
    }

    private static boolean boundary(String s, int i) {
        return i <= 0 || i >= s.length()
                || !Character.isLetterOrDigit(s.codePointBefore(i))
                || !Character.isLetterOrDigit(s.codePointAt(i));
    }

    /** Unicode Cased: lowercase, uppercase or titlecase, Other_* included. */
    private static boolean cased(int ch) {
        return Character.isLowerCase(ch) || Character.isUpperCase(ch) || Character.isTitleCase(ch);
    }

    static int getCombiningClass(int ch) {
        throw new UnsupportedOperationException(
                "Unicode combining classes (Lithuanian casing rules) are not supported in a native image");
    }
}
