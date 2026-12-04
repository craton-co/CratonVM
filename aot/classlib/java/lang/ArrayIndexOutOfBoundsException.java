// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs): stands in for the JDK class
// until java.base is part of the closed world.
public class ArrayIndexOutOfBoundsException extends IndexOutOfBoundsException {
    public ArrayIndexOutOfBoundsException() {
        super();
    }

    public ArrayIndexOutOfBoundsException(String message) {
        super(message);
    }

    public ArrayIndexOutOfBoundsException(int index) {
        super("Array index out of range: " + index);
    }

    static void cvmThrow(int index, int length) {
        throw new ArrayIndexOutOfBoundsException(
                "Index " + index + " out of bounds for length " + length);
    }
}
