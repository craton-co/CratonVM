// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.io.IOException;
import java.io.InputStream;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Enumeration;
import java.util.List;
import java.util.Objects;

// Native-image substitute (aot/src/classlib.rs): an image loads no classes,
// so a class loader is a name, a parent, delegation over the classes
// reflection knows (Class.forName) and the resources embedded from
// reachability metadata. Classpath classes report the application loader
// (CvmLoader "app", parent "platform"), JDK classes the boot loader (null).
//
// shortcut: no defineClass and one lock per loader; user subclasses delegate
// to their parent and may override findClass.
public abstract class ClassLoader {
    private final ClassLoader parent;
    private final String name;

    protected ClassLoader() {
        this(null, getSystemClassLoader());
    }

    protected ClassLoader(ClassLoader parent) {
        this(null, parent);
    }

    protected ClassLoader(String name, ClassLoader parent) {
        this.name = name;
        this.parent = parent;
    }

    public String getName() {
        return name;
    }

    public final ClassLoader getParent() {
        return parent;
    }

    public Class<?> loadClass(String name) throws ClassNotFoundException {
        return loadClass(name, false);
    }

    protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
        if (parent != null) {
            try {
                return parent.loadClass(name, false);
            } catch (ClassNotFoundException e) {
                // fall through to this loader
            }
        }
        return findClass(name);
    }

    protected Class<?> findClass(String name) throws ClassNotFoundException {
        throw new ClassNotFoundException(name);
    }

    public InputStream getResourceAsStream(String name) {
        Objects.requireNonNull(name);
        return parent == null ? null : parent.getResourceAsStream(name);
    }

    public java.net.URL getResource(String name) {
        java.net.URL url = parent == null ? null : parent.getResource(name);
        return url == null ? findResource(name) : url;
    }

    public java.util.stream.Stream<java.net.URL> resources(String name) {
        try {
            return Collections.list(getResources(name)).stream();
        } catch (IOException e) {
            throw new java.io.UncheckedIOException(e);
        }
    }

    public Enumeration<java.net.URL> getResources(String name) throws IOException {
        List<java.net.URL> all = parent == null ? new ArrayList<>() : Collections.list(parent.getResources(name));
        all.addAll(Collections.list(findResources(name)));
        return Collections.enumeration(all);
    }

    protected java.net.URL findResource(String name) {
        return null;
    }

    protected Enumeration<java.net.URL> findResources(String name) throws IOException {
        return Collections.emptyEnumeration();
    }

    protected java.net.URL findResource(String moduleName, String name) throws IOException {
        return moduleName == null ? findResource(name) : null;
    }

    public static Enumeration<java.net.URL> getSystemResources(String name) throws IOException {
        return getSystemClassLoader().getResources(name);
    }

    // An image's classes are all defined when it is built.

    private static Class<?> cannotDefine(String name) {
        throw new UnsupportedOperationException("defining class " + name + " is not supported in a native image");
    }

    @Deprecated
    protected final Class<?> defineClass(byte[] b, int off, int len) {
        return cannotDefine(null);
    }

    protected final Class<?> defineClass(String name, byte[] b, int off, int len) {
        return cannotDefine(name);
    }

    protected final Class<?> defineClass(String name, byte[] b, int off, int len,
            java.security.ProtectionDomain domain) {
        return cannotDefine(name);
    }

    protected final Class<?> defineClass(String name, java.nio.ByteBuffer b, java.security.ProtectionDomain domain) {
        return cannotDefine(name);
    }

    protected final void resolveClass(Class<?> c) {
        Objects.requireNonNull(c);
    }

    protected final Class<?> findLoadedClass(String name) {
        return null;
    }

    protected final Class<?> findSystemClass(String name) throws ClassNotFoundException {
        return getSystemClassLoader().loadClass(name);
    }

    protected Object getClassLoadingLock(String className) {
        return this;
    }

    protected static boolean registerAsParallelCapable() {
        return true;
    }

    public final boolean isRegisteredAsParallelCapable() {
        return true;
    }

    public final Module getUnnamedModule() {
        return CvmModule.UNNAMED;
    }

    public final Package getDefinedPackage(String name) {
        return null;
    }

    public final Package[] getDefinedPackages() {
        return new Package[0];
    }

    @Deprecated
    protected Package getPackage(String name) {
        return null;
    }

    protected Package[] getPackages() {
        return new Package[0];
    }

    protected Package definePackage(String name, String specTitle, String specVersion, String specVendor,
            String implTitle, String implVersion, String implVendor, java.net.URL sealBase) {
        return new Package(name, CvmModule.UNNAMED);
    }

    public void setDefaultAssertionStatus(boolean enabled) {
    }

    public void setPackageAssertionStatus(String packageName, boolean enabled) {
    }

    public void setClassAssertionStatus(String className, boolean enabled) {
    }

    public void clearAssertionStatus() {
    }

    public static ClassLoader getSystemClassLoader() {
        return CvmLoader.APP;
    }

    public static ClassLoader getPlatformClassLoader() {
        return CvmLoader.PLATFORM;
    }

    public static InputStream getSystemResourceAsStream(String name) {
        return getSystemClassLoader().getResourceAsStream(name);
    }

    public static java.net.URL getSystemResource(String name) {
        return getSystemClassLoader().getResource(name);
    }
}
