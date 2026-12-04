// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import java.util.Objects;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): proxy classes are
// generated at build time for the interface lists registered in
// reachability metadata (aot/src/proxy.rs); newProxyInstance finds the one
// for its interfaces and constructs it with the handler.
//
// shortcut: the loader argument is ignored, and an unregistered interface
// list throws UnsupportedOperationException; no invokeDefault.
public class Proxy implements java.io.Serializable {
    private static final long serialVersionUID = -2222568056686623797L;

    protected InvocationHandler h;

    protected Proxy(InvocationHandler h) {
        Objects.requireNonNull(h);
        this.h = h;
    }

    public static Object newProxyInstance(ClassLoader loader, Class<?>[] interfaces, InvocationHandler h) {
        Objects.requireNonNull(h);
        return CvmReflect.newProxy(interfaces, h);
    }

    @Deprecated
    public static Class<?> getProxyClass(ClassLoader loader, Class<?>... interfaces) {
        return CvmReflect.proxyClass(interfaces);
    }

    public static boolean isProxyClass(Class<?> cl) {
        return CvmReflect.isProxyClass(cl);
    }

    public static InvocationHandler getInvocationHandler(Object proxy) {
        if (!isProxyClass(proxy.getClass())) {
            throw new IllegalArgumentException("not a proxy instance");
        }
        return ((Proxy) proxy).h;
    }
}
