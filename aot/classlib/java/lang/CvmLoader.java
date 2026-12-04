// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import jdk.internal.reflect.CvmReflect;

// Native-image application and platform class loaders (see ClassLoader):
// the application loader finds the classes reflection knows and the
// embedded resources; the platform loader finds neither, as on HotSpot for
// classpath classes and resources.
final class CvmLoader extends ClassLoader {
    static final CvmLoader PLATFORM = new CvmLoader("platform", null, "PlatformClassLoader");
    static final CvmLoader APP = new CvmLoader("app", PLATFORM, "AppClassLoader");

    private final String kind;

    private CvmLoader(String name, ClassLoader parent, String kind) {
        super(name, parent);
        this.kind = kind;
    }

    protected Class<?> findClass(String name) throws ClassNotFoundException {
        if (this != APP) {
            throw new ClassNotFoundException(name);
        }
        return CvmReflect.forName(name, false);
    }

    public InputStream getResourceAsStream(String name) {
        if (this != APP) {
            return null;
        }
        byte[] bytes = CvmReflect.resource(name);
        return bytes == null ? null : new ByteArrayInputStream(bytes);
    }

    protected java.net.URL findResource(String name) {
        return this == APP ? java.net.CvmResource.of(name) : null;
    }

    protected java.util.Enumeration<java.net.URL> findResources(String name) {
        return this == APP ? java.util.Collections.enumeration(java.net.CvmResource.all(name))
                : java.util.Collections.emptyEnumeration();
    }

    public String toString() {
        return "jdk.internal.loader.ClassLoaders$" + kind + "@" + Integer.toHexString(hashCode());
    }

    // jdk.internal.loader.ClassLoaders: an image has one loader.

    static ClassLoader appClassLoader() {
        return getSystemClassLoader();
    }

    static ClassLoader platformClassLoader() {
        return getSystemClassLoader();
    }
}
