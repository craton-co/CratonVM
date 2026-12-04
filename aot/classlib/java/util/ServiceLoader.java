// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.util;

import java.util.function.Supplier;
import java.util.stream.Stream;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): the providers the builder
// found in the classpath's META-INF/services (World::register_services).
// The JDK's version searches class loaders and modules.
//
// shortcut: no providers of the JDK's own modules; its built-in defaults apply.
public final class ServiceLoader<S> implements Iterable<S> {
    /** A located provider. */
    public interface Provider<S> extends Supplier<S> {
        Class<? extends S> type();

        S get();
    }

    private final Class<S> service;
    private List<S> loaded;

    private ServiceLoader(Class<S> service) {
        this.service = Objects.requireNonNull(service, "Service interface cannot be null");
    }

    public static <S> ServiceLoader<S> load(Class<S> service) {
        return new ServiceLoader<>(service);
    }

    public static <S> ServiceLoader<S> load(Class<S> service, ClassLoader loader) {
        return new ServiceLoader<>(service);
    }

    public static <S> ServiceLoader<S> loadInstalled(Class<S> service) {
        return new ServiceLoader<>(service);
    }

    public static <S> ServiceLoader<S> load(ModuleLayer layer, Class<S> service) {
        return new ServiceLoader<>(service);
    }

    @SuppressWarnings("unchecked")
    private static <S> S create(Class<?> service, Class<?> type) {
        try {
            return (S) type.getDeclaredConstructor().newInstance();
        } catch (java.lang.reflect.InvocationTargetException e) {
            throw new ServiceConfigurationError(service.getName() + ": Provider " + type.getName()
                    + " could not be instantiated", e.getCause());
        } catch (ReflectiveOperationException e) {
            throw new ServiceConfigurationError(service.getName() + ": " + type.getName()
                    + " Unable to get public no-arg constructor", e);
        }
    }

    public Iterator<S> iterator() {
        if (loaded == null) {
            loaded = new ArrayList<>();
        }
        Class<?>[] types = CvmReflect.providers(service);
        return new Iterator<>() {
            private int next;

            public boolean hasNext() {
                return next < types.length;
            }

            public S next() {
                if (next >= types.length) {
                    throw new NoSuchElementException();
                }
                if (next == loaded.size()) {
                    loaded.add(create(service, types[next]));
                }
                return loaded.get(next++);
            }
        };
    }

    @SuppressWarnings("unchecked")
    public Stream<Provider<S>> stream() {
        List<Provider<S>> out = new ArrayList<>();
        for (Class<?> type : CvmReflect.providers(service)) {
            out.add(new Provider<>() {
                public Class<? extends S> type() {
                    return (Class<? extends S>) type;
                }

                public S get() {
                    return create(service, type);
                }
            });
        }
        return out.stream();
    }

    public Optional<S> findFirst() {
        Iterator<S> i = iterator();
        return i.hasNext() ? Optional.of(i.next()) : Optional.empty();
    }

    public void reload() {
        loaded = null;
    }

    public String toString() {
        return "java.util.ServiceLoader[" + service.getName() + "]";
    }
}
