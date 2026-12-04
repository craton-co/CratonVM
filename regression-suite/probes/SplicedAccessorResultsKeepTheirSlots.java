// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

/**
 * Two spliced {@code CharSequence.length()} results on the operand stack at once, inside an
 * inlined callee. The single-pass splice released the first result's frame slot right after
 * pushing it, so the second call landed in the same slot and {@code a.length() + b.length()}
 * answered {@code 2 * b.length()}: Netty's {@code HpackHeaderField.sizeOf} mis-sized dynamic
 * table entries and {@code HpackEncoderTest} failed with an NPE on an empty table.
 */
public class SplicedAccessorResultsKeepTheirSlots {
    static long sizeOf(CharSequence name, CharSequence value) {
        return name.length() + value.length() + 32;
    }

    static long total(CharSequence[] names, CharSequence[] values) {
        long sum = 0;
        for (int i = 0; i < names.length; i++) {
            sum += sizeOf(names[i], values[i]);
        }
        return sum;
    }

    public static void main(String[] args) {
        CharSequence[] names = {"k6", "accept-language", ":path", new StringBuilder("sb")};
        CharSequence[] values = {"x438", "false", "/dev/null", "v"};
        long want = 0;
        for (int i = 0; i < names.length; i++) {
            want += names[i].toString().length() + values[i].toString().length() + 32;
        }
        int bad = 0;
        long last = 0;
        for (int i = 0; i < 50_000; i++) {
            last = total(names, values);
            if (last != want) {
                bad++;
            }
        }
        System.out.println("mismatches: " + bad + " (last " + last + ", want " + want + ")");
    }
}
