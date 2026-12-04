// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

// Native-image substitute (aot/src/classlib.rs) with what the runtime throws
// when there is no room for an object (substrate/src/gc.rs).
public class OutOfMemoryError extends VirtualMachineError {
    private static final long serialVersionUID = 8228564086184010517L;

    public OutOfMemoryError() {
        super();
    }

    public OutOfMemoryError(String message) {
        super(message);
    }

    static void cvmThrow() {
        throw new OutOfMemoryError("Java heap space");
    }
}
