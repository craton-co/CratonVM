// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs) for Integer's boxing cache:
// HotSpot sizes it from a VM property and the CDS archive; an image has
// the default range, built at build time.
final class Integer$IntegerCache {
    static final int low = -128;
    static final int high = 127;
    static final Integer[] cache;

    static {
        Integer[] c = new Integer[(high - low) + 1];
        int j = low;
        for (int i = 0; i < c.length; i++) {
            c[i] = new Integer(j++);
        }
        cache = c;
    }

    private Integer$IntegerCache() {
    }
}
