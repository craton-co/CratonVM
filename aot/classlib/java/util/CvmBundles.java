// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.util.concurrent.ConcurrentHashMap;
import jdk.internal.misc.Unsafe;
import jdk.internal.reflect.CvmReflect;

// Native-image method substitute (aot/src/classlib.rs, METHODS) for
// ResourceBundle's lookup, which searches modules and class loaders: a bundle
// is a class registered for reflection or an embedded properties file.
//
// shortcut: a ResourceBundle.Control chooses locales but not formats or
// reloading.
final class CvmBundles {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final ConcurrentHashMap<String, ResourceBundle> LOADED = new ConcurrentHashMap<>();

    private CvmBundles() {
    }

    static ResourceBundle getBundleImpl(Module caller, Module module, String baseName, Locale locale,
            ResourceBundle.Control control) {
        for (Locale l = locale; l != null; l = control.getFallbackLocale(baseName, l)) {
            List<Locale> candidates = control.getCandidateLocales(baseName, l);
            ResourceBundle bundle = null;
            for (int i = candidates.size() - 1; i >= 0; i--) {
                ResourceBundle next = load(baseName, candidates.get(i), control.toBundleName(baseName,
                        candidates.get(i)), bundle);
                bundle = next == null ? bundle : next;
            }
            // A root bundle found for another locale counts once no locale is left.
            if (bundle != null && (bundle.getLocale().equals(l) || !Locale.ROOT.equals(bundle.getLocale())
                    || control.getFallbackLocale(baseName, l) == null)) {
                return bundle;
            }
        }
        throw new MissingResourceException("Can't find bundle for base name " + baseName + ", locale " + locale,
                baseName + "_" + locale, "");
    }

    private static ResourceBundle load(String baseName, Locale locale, String name, ResourceBundle parent) {
        ResourceBundle b = LOADED.get(name);
        if (b != null) {
            return b;
        }
        b = create(name);
        if (b == null) {
            return null;
        }
        U.putReference(b, U.objectFieldOffset(ResourceBundle.class, "name"), baseName);
        U.putReference(b, U.objectFieldOffset(ResourceBundle.class, "locale"), locale);
        if (parent != null) {
            b.setParent(parent);
        }
        ResourceBundle raced = LOADED.putIfAbsent(name, b);
        return raced == null ? b : raced;
    }

    private static ResourceBundle create(String name) {
        try {
            Class<?> c = CvmReflect.forName(name, true);
            if (ResourceBundle.class.isAssignableFrom(c)) {
                return (ResourceBundle) c.getDeclaredConstructor().newInstance();
            }
        } catch (ReflectiveOperationException e) {
            // Not a class: a properties file.
        }
        byte[] text = CvmReflect.resource(name.replace('.', '/') + ".properties");
        if (text == null) {
            return null;
        }
        try {
            return new PropertyResourceBundle(new ByteArrayInputStream(text));
        } catch (IOException e) {
            throw new MissingResourceException(e.getMessage(), name, "");
        }
    }
}
