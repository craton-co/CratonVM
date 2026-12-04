// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.ref;

import jdk.internal.misc.Unsafe;

// Native images: the natives of Reference and PhantomReference
// (aot/src/classlib.rs, NATIVES). The collector clears weak and phantom
// references (substrate/src/gc.rs, also the other natives) and hands them to the JDK's handler thread,
// which an image starts when something can wait for them.
//
// shortcut: soft references never clear.
final class CvmReference {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final long REFERENT = U.objectFieldOffset(Reference.class, "referent");

    private CvmReference() {
    }

    static boolean refersTo0(Object self, Object o) {
        return U.getReference(self, REFERENT) == o;
    }

    static void clear0(Object self) {
        U.putReference(self, REFERENT, null);
    }

    /** Called before main (gc::ImageMeta::reference_handler). */
    static void start() {
        Reference.startReferenceHandlerThread(null);
    }
}
