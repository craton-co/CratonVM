// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.io.IOException;
import java.lang.reflect.InvocationHandler;
import java.lang.reflect.Modifier;
import java.lang.reflect.Proxy;
import java.lang.reflect.UndeclaredThrowableException;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

// Dynamic proxies over interface lists registered in
// META-INF/native-image/proxies/reachability-metadata.json: handler
// dispatch with boxing, Object methods and default methods routed to the
// handler, declared and undeclared exceptions, return conversions, and
// HotSpot's proxy class names and messages.
public class Proxies {
    public interface Greeter {
        String greet(String name);

        int count();

        long sum(int a, long b);

        void fail() throws IOException;

        default String twice(String s) {
            return greet(s) + greet(s);
        }
    }

    public interface Named {
        String name();
    }

    public static void main(String[] args) throws Exception {
        List<String> log = new ArrayList<>();
        InvocationHandler h = (proxy, method, a) -> {
            log.add(method.getDeclaringClass().getSimpleName() + "." + method.getName() + Arrays.toString(a));
            switch (method.getName()) {
                case "greet":
                    return "hi " + a[0];
                case "count":
                    return 7;
                case "sum":
                    return (Integer) a[0] + (Long) a[1];
                case "fail":
                    throw new IOException("declared");
                case "twice":
                    return "default routed";
                case "name":
                    return "named";
                case "toString":
                    return "proxy!";
                case "hashCode":
                    return 42;
                case "equals":
                    return proxy == a[0];
                default:
                    return null;
            }
        };
        ClassLoader loader = Proxies.class.getClassLoader();
        Object p = Proxy.newProxyInstance(loader, new Class<?>[] {Greeter.class, Named.class}, h);
        Greeter g = (Greeter) p;
        Named n = (Named) p;
        System.out.println(g.greet("bob") + " " + g.count() + " " + g.sum(2, 3L) + " " + g.twice("x") + " "
                + n.name());
        System.out.println(p + " " + p.hashCode() + " " + p.equals(p) + " " + p.equals("x"));
        Class<?> c = p.getClass();
        System.out.println(c.getName() + " " + Proxy.isProxyClass(c) + " " + (Proxy.getInvocationHandler(p) == h)
                + " " + (p instanceof Greeter) + " " + Modifier.toString(c.getModifiers()) + " "
                + Arrays.toString(c.getInterfaces()) + " " + c.getSuperclass().getName());
        try {
            g.fail();
        } catch (IOException e) {
            System.out.println("IOException " + e.getMessage());
        }
        log.forEach(System.out::println);

        Greeter bad = (Greeter) Proxy.newProxyInstance(loader, new Class<?>[] {Greeter.class}, (proxy, m, a) -> {
            switch (m.getName()) {
                case "greet":
                    return 5;
                case "fail":
                    throw new Exception("undeclared");
                case "sum":
                    throw new IllegalStateException("runtime");
                default:
                    return null;
            }
        });
        System.out.println(bad.getClass().getName() + " " + (bad.getClass() != c));
        try {
            bad.count();
        } catch (NullPointerException e) {
            System.out.println("NullPointerException " + e.getMessage());
        }
        try {
            bad.greet("x");
        } catch (ClassCastException e) {
            System.out.println("ClassCastException " + e.getMessage());
        }
        try {
            bad.fail();
        } catch (UndeclaredThrowableException e) {
            System.out.println("UndeclaredThrowableException " + e.getCause());
        }
        try {
            bad.sum(1, 2);
        } catch (IllegalStateException e) {
            System.out.println("IllegalStateException " + e.getMessage());
        }
        Greeter again = (Greeter) Proxy.newProxyInstance(loader, new Class<?>[] {Greeter.class}, h);
        System.out.println((again.getClass() == bad.getClass()) + " " + Proxy.isProxyClass(String.class));
        try {
            Proxy.getInvocationHandler("x");
        } catch (IllegalArgumentException e) {
            System.out.println("IllegalArgumentException " + e.getMessage());
        }
    }
}
