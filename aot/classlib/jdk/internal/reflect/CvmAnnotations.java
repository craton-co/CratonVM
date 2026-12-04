// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.reflect;

import java.lang.annotation.Annotation;
import java.lang.annotation.Inherited;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;
import sun.reflect.annotation.AnnotationParser;

// Native images: the annotations the builder wrote in the reflection
// directory (aot/src/describe.rs documents the encoding), as the JDK's own
// annotation proxies. The builder writes them, and makes the proxy classes,
// when a program reaches this class.
public final class CvmAnnotations {
    private static final Map<String, Map<Class<? extends Annotation>, Annotation>> READ =
            new java.util.concurrent.ConcurrentHashMap<>();

    private final String text;
    private int at;

    private CvmAnnotations(String text) {
        this.text = text;
    }

    /** Declared annotations of the element whose directory text is `text` (null: none). */
    public static Map<Class<? extends Annotation>, Annotation> read(String text) {
        if (text == null) {
            return Map.of();
        }
        Map<Class<? extends Annotation>, Annotation> m = READ.get(text);
        if (m == null) {
            m = new LinkedHashMap<>();
            CvmAnnotations in = new CvmAnnotations(text);
            while (in.at < text.length()) {
                Annotation a = in.annotation();
                m.put(a.annotationType(), a);
            }
            READ.put(text, m);
        }
        return m;
    }

    public static Map<Class<? extends Annotation>, Annotation> declared(Class<?> c) {
        return read(CvmReflect.typeAnnotations(c));
    }

    public static Map<Class<? extends Annotation>, Annotation> ofMember(int member) {
        return read(CvmReflect.memberAnnotations(member));
    }

    /** The default value of an annotation's member, or null. */
    public static Object defaultValue(int member) {
        String d = CvmReflect.memberText('d', member);
        return d == null ? null : new CvmAnnotations(d).value();
    }

    /** The annotations of `count` parameters; the last ones have them when the compiler added some. */
    public static Annotation[][] parameters(int member, int count) {
        java.util.ArrayList<Annotation[]> given = new java.util.ArrayList<>();
        String p = CvmReflect.memberText('p', member);
        for (CvmAnnotations in = new CvmAnnotations(p); p != null && in.at < p.length(); ) {
            given.add(array(read(in.string())));
        }
        Annotation[][] out = new Annotation[count][];
        for (int i = 0; i < count; i++) {
            int at = i - (count - given.size());
            out[i] = at < 0 ? new Annotation[0] : given.get(at);
        }
        return out;
    }

    /** The annotations on the type of parameter `slot`, or (-1) on what a method returns or a field is. */
    public static Map<Class<? extends Annotation>, Annotation> ofType(int member, int slot) {
        Map<Class<? extends Annotation>, Annotation> out = new LinkedHashMap<>();
        String y = CvmReflect.memberText('y', member);
        for (CvmAnnotations in = new CvmAnnotations(y); y != null && in.at < y.length(); ) {
            boolean here = in.number(',') == slot;
            String text = in.string();
            if (here) {
                out.putAll(read(text));
            }
        }
        return out;
    }

    /** A class's annotations with those it inherits. */
    public static Map<Class<? extends Annotation>, Annotation> all(Class<?> c) {
        Map<Class<? extends Annotation>, Annotation> own = declared(c);
        Class<?> s = c.getSuperclass();
        if (s == null || s == Object.class) {
            return own;
        }
        Map<Class<? extends Annotation>, Annotation> out = null;
        for (Map.Entry<Class<? extends Annotation>, Annotation> e : all(s).entrySet()) {
            if (declared(e.getKey()).containsKey(Inherited.class)) {
                if (out == null) {
                    out = new LinkedHashMap<>();
                }
                out.put(e.getKey(), e.getValue());
            }
        }
        if (out == null) {
            return own;
        }
        out.putAll(own);
        return out;
    }

    public static Annotation[] array(Map<Class<? extends Annotation>, Annotation> m) {
        return m.values().toArray(new Annotation[0]);
    }

    private int number(char end) {
        int stop = text.indexOf(end, at);
        int n = Integer.parseInt(text.substring(at, stop));
        at = stop + 1;
        return n;
    }

    private String string() {
        int n = number(':');
        at += n;
        return text.substring(at - n, at);
    }

    @SuppressWarnings("unchecked")
    private Annotation annotation() {
        Class<?> type = CvmReflect.type(number(','), false);
        int defaulted = number(',');
        int required = number(';');
        // In HotSpot's order, which toString shows: the defaults' map, then the rest.
        Map<String, Object> defaults = new HashMap<>(0);
        for (int n = defaulted; n > 0; n--) {
            String name = string();
            defaults.put(name, value());
        }
        Map<String, Object> values = new LinkedHashMap<>(defaults);
        for (int n = required; n > 0; n--) {
            String name = string();
            values.put(name, value());
        }
        return AnnotationParser.annotationForMap((Class<? extends Annotation>) type, values);
    }

    private Object value() {
        char tag = text.charAt(at++);
        switch (tag) {
            case 's': return string();
            case '@': return annotation();
            case 'c': return CvmReflect.typeOf(string());
            case 'e': {
                Class<?> type = CvmReflect.type(number(','), true);
                String name = string();
                for (Object o : type.getEnumConstants()) {
                    if (((Enum<?>) o).name().equals(name)) {
                        return o;
                    }
                }
                throw new EnumConstantNotPresentException(type.asSubclass(Enum.class), name);
            }
            case '[': {
                Class<?> type = CvmReflect.typeOf(string());
                int n = number(';');
                Object out = java.lang.reflect.Array.newInstance(type, n);
                for (int i = 0; i < n; i++) {
                    java.lang.reflect.Array.set(out, i, value());
                }
                return out;
            }
            default: {
                int stop = text.indexOf(';', at);
                long v = Long.parseLong(text.substring(at, stop));
                at = stop + 1;
                switch (tag) {
                    case 'Z': return v != 0;
                    case 'B': return (byte) v;
                    case 'C': return (char) v;
                    case 'S': return (short) v;
                    case 'I': return (int) v;
                    case 'J': return v;
                    case 'F': return Float.intBitsToFloat((int) v);
                    default: return Double.longBitsToDouble(v);
                }
            }
        }
    }
}
