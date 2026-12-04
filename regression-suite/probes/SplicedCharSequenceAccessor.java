// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

/**
 * A {@code CharSequence} accessor ({@code charAt}, {@code length}, {@code isEmpty}) inside an
 * inlined callee, reached with a receiver that is not a {@code String}. The single-pass tier
 * served such a site with String's field layout and no receiver check, so
 * {@code Character.codePointAt(seq, i)} on Spring's {@code MaxAttemptsCharSequence} read the
 * wrapper's fields as a String and answered 0: {@code PathPatternTests} saw a regex miss.
 */
public class SplicedCharSequenceAccessor {
    static final class Counted implements CharSequence {
        final String text;
        final int[] count = new int[1];

        Counted(String text) {
            this.text = text;
        }

        public int length() {
            count[0]++;
            return text.length();
        }

        public char charAt(int i) {
            count[0]++;
            return text.charAt(i);
        }

        public CharSequence subSequence(int s, int e) {
            return new Counted(text.substring(s, e));
        }

        public String toString() {
            return text;
        }
    }

    static int scan(CharSequence seq, int i, int to) {
        while (i < to) {
            int ch = Character.codePointAt(seq, i);
            if (ch != 'a' && ch != 'b') {
                break;
            }
            i++;
        }
        return i;
    }

    static int size(CharSequence seq) {
        return seq.isEmpty() ? -1 : seq.length();
    }

    static int sizes(CharSequence seq) {
        return size(seq) + size(seq);
    }

    public static void main(String[] args) {
        int badScan = 0, badSize = 0;
        for (int i = 0; i < 20_000; i++) {
            if (scan(new Counted("ab"), 0, 2) != 2) {
                badScan++;
            }
            if (sizes(new Counted("abc")) != 6) {
                badSize++;
            }
            scan("ab", 0, 2);
            sizes("abc");
        }
        System.out.println("scan mismatches: " + badScan);
        System.out.println("size mismatches: " + badSize);
        System.out.println("regex: " + java.util.regex.Pattern.compile("[\\p{L}]*")
                .matcher(new Counted("com")).matches());
    }
}
