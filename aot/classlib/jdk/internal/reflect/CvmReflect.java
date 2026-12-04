// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.reflect;

import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;

// Native-image reflection (aot/src/compile.rs `reflect`): what the build
// registered from reachability metadata, read from the directory the
// builder writes, and the checks and conversions HotSpot's accessors make
// before the builder's dispatcher runs the access or call.
//
// shortcut: no access checks against the caller (private members answer
// without setAccessible).
public final class CvmReflect {
    private CvmReflect() {
    }

    /** One registered member, as the directory lists it. */
    public static final class Entry {
        public final int index;
        public final int owner;
        public final int flags;
        public final String name;
        public final String desc;
        public final boolean field;
        public final int[] exceptions;
        /** A field's offset in an instance, or among the statics; -1 for executables. */
        public final long offset;
        /** Not only listed: the image can call it. */
        public final boolean usable;

        Entry(int index, int owner, int flags, String name, String desc, boolean field, int[] exceptions,
                long offset, boolean usable) {
            this.usable = usable;
            this.offset = offset;
            this.index = index;
            this.owner = owner;
            this.flags = flags;
            this.name = name;
            this.desc = desc;
            this.field = field;
            this.exceptions = exceptions;
        }
    }

    private static String[] types;
    private static boolean[] registered;
    private static List<Entry>[] members;
    private static volatile HashMap<String, Integer> byDesc;
    private static HashMap<String, Integer> resources;
    /** Per proxy class: type index, constructor member, interface type indices. */
    private static List<int[]> proxies;
    /** Each member's entry, by member index. */
    private static Entry[] byIndex;
    private static Method[] proxyMethods;
    /** What describe.rs says of types ("t") and members ("m"), by its letter, theirs and the index. */
    private static HashMap<String, String> texts;
    /** Per service type: its providers' types. */
    private static HashMap<Integer, int[]> services;
    /** Per type: the class it is declared in or encloses it (or -1), its kind (NESTED_*). */
    private static int[] outer;
    private static int[] nested;
    public static final int MEMBER = 1;
    public static final int LOCAL = 2;
    public static final int ANONYMOUS = 3;

    /**
     * The builder's dispatcher: `op` per aot/src/world.rs Reflection::op
     * (0 the directory; per type: Class, initialized Class, instance test;
     * per member: get or call, set).
     */
    private static native Object cvmReflect(int op, Object target, Object[] args);

    @SuppressWarnings("unchecked")
    private static void load() {
        if (byDesc != null) {
            return;
        }
        String[] lines = ((String) cvmReflect(0, null, null)).split("\n");
        List<String[]> t = new ArrayList<>();
        for (String line : lines) {
            if (line.startsWith("T ")) {
                t.add(line.split(" "));
            }
        }
        int n = t.size();
        String[] ty = new String[n];
        HashMap<String, Integer> index = new HashMap<>();
        for (int i = 0; i < n; i++) {
            String[] f = t.get(i);
            ty[i] = f[1];
            index.put(f[1], i);
        }
        boolean[] reg = new boolean[n];
        List<Entry>[] mem = new List[n];
        HashMap<String, Integer> res = new HashMap<>();
        List<int[]> px = new ArrayList<>();
        HashMap<String, String> tx = new HashMap<>();
        HashMap<Integer, int[]> sv = new HashMap<>();
        int[] out = new int[n];
        int[] nest = new int[n];
        for (String line : lines) {
            if (line.startsWith("N ")) {
                String[] f = line.split(" ");
                int of = Integer.parseInt(f[1]);
                out[of] = Integer.parseInt(f[2]);
                nest[of] = Integer.parseInt(f[3]);
                continue;
            }
            if (line.startsWith("V ")) {
                String[] f = line.split(" ");
                sv.put(Integer.parseInt(f[1]), indices(f[2]));
                continue;
            }
            if (!line.isEmpty() && line.charAt(0) >= 'a') {
                int space = line.indexOf(' ');
                tx.put(line.substring(0, space), unescape(line.substring(space + 1)));
                continue;
            }
            if (line.startsWith("P ")) {
                String[] f = line.split(" ");
                int[] proxied = indices(f[3]);
                int[] row = new int[2 + proxied.length];
                row[0] = Integer.parseInt(f[1]);
                row[1] = Integer.parseInt(f[2]);
                System.arraycopy(proxied, 0, row, 2, proxied.length);
                px.add(row);
                continue;
            }
            if (line.startsWith("S ")) {
                String[] f = line.split(" ", 3);
                res.put(f[2], Integer.parseInt(f[1]));
                continue;
            }
            String[] f = line.split(" ");
            switch (f[0]) {
                case "R" -> reg[Integer.parseInt(f[1])] = true;
                case "F", "M", "Q" -> {
                    int owner = Integer.parseInt(f[2]);
                    if (mem[owner] == null) {
                        mem[owner] = new ArrayList<>();
                    }
                    boolean field = f[0].equals("F");
                    mem[owner].add(new Entry(Integer.parseInt(f[1]), owner, Integer.parseInt(f[3]), f[4], f[5],
                            field, field ? new int[0] : indices(f[6]), field ? Long.parseLong(f[6]) : -1,
                            !f[0].equals("Q")));
                }
                default -> { }
            }
        }
        types = ty;
        registered = reg;
        int count = 0;
        for (List<Entry> m : mem) {
            count += m == null ? 0 : m.size();
        }
        Entry[] all = new Entry[count];
        for (List<Entry> m : mem) {
            if (m != null) {
                for (Entry e : m) {
                    all[e.index] = e;
                }
            }
        }
        byIndex = all;
        texts = tx;
        services = sv;
        outer = out;
        nested = nest;
        proxyMethods = new Method[count];
        proxies = px;
        members = mem;
        resources = res;
        byDesc = index;
    }

    /** The builder writes a line break in a text as `\\n`, a backslash as `\\\\`. */
    private static String unescape(String s) {
        if (s.indexOf('\\') < 0) {
            return s;
        }
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            if (c == '\\') {
                c = s.charAt(++i) == 'n' ? '\n' : '\\';
            }
            sb.append(c);
        }
        return sb.toString();
    }

    private static String typeText(char what, Class<?> c) {
        int t = typeIndex(c);
        return t < 0 ? null : texts.get(what + "t" + t);
    }

    public static String typeAnnotations(Class<?> c) {
        return typeText('a', c);
    }

    /** The classes sealed class `c` permits, or null. */
    public static Class<?>[] permitted(Class<?> c) {
        String b = typeText('b', c);
        if (b == null) {
            return null;
        }
        String[] names = b.split(" ");
        Class<?>[] out = new Class<?>[names.length];
        for (int i = 0; i < out.length; i++) {
            out[i] = typeOf(names[i]);
        }
        return out;
    }

    public static String typeSignature(Class<?> c) {
        return typeText('s', c);
    }

    public static String memberAnnotations(int member) {
        return memberText('a', member);
    }

    /** See aot/src/describe.rs, Texts. */
    public static String memberText(char what, int member) {
        load();
        return texts.get(what + "m" + member);
    }

    /** The classes declared in `c` that reflection knows. */
    public static Class<?>[] declaredClasses(Class<?> c) {
        int t = typeIndex(c);
        List<Class<?>> out = new ArrayList<>();
        for (int i = 0; t >= 0 && i < outer.length; i++) {
            if (nested[i] == MEMBER && outer[i] == t) {
                out.add(type(i, false));
            }
        }
        return out.toArray(new Class<?>[0]);
    }

    public static String memberSignature(int member) {
        load();
        return texts.get("sm" + member);
    }

    /** The classes META-INF/services names for `service`. */
    public static Class<?>[] providers(Class<?> service) {
        int t = typeIndex(service);
        int[] p = t < 0 ? null : services.get(t);
        Class<?>[] out = new Class<?>[p == null ? 0 : p.length];
        for (int i = 0; i < out.length; i++) {
            out[i] = type(p[i], false);
        }
        return out;
    }

    /** The class `c` is nested in, or null. */
    public static Class<?> enclosing(Class<?> c) {
        int t = typeIndex(c);
        return t < 0 || nested[t] == 0 || outer[t] < 0 ? null : type(outer[t], false);
    }

    /** MEMBER, LOCAL or ANONYMOUS for a nested class, else 0. */
    public static int nesting(Class<?> c) {
        int t = typeIndex(c);
        return t < 0 ? 0 : nested[t];
    }

    private static int[] indices(String list) {
        if (list.equals("-")) {
            return new int[0];
        }
        String[] parts = list.split(",");
        int[] out = new int[parts.length];
        for (int i = 0; i < parts.length; i++) {
            out[i] = Integer.parseInt(parts[i]);
        }
        return out;
    }

    /** The type index of `c`, or -1 when reflection does not know it. */
    public static int typeIndex(Class<?> c) {
        load();
        if (c.isPrimitive()) {
            return -1;
        }
        Integer i = byDesc.get(c.descriptorString());
        return i == null ? -1 : i;
    }

    public static boolean isRegistered(Class<?> c) {
        int t = typeIndex(c);
        return t >= 0 && registered[t];
    }

    /**
     * The registered members of `c`: none for a library's class without
     * metadata, as on GraalVM; the application's own need none to be listed.
     */
    public static List<Entry> members(Class<?> c) {
        int t = typeIndex(c);
        if (t < 0 || !registered[t]) {
            return List.of();
        }
        List<Entry> m = members[t];
        return m == null ? List.of() : m;
    }

    /** `Class.forName`: a type reflection knows, initialized if asked. */
    public static Class<?> forName(String name, boolean initialize) throws ClassNotFoundException {
        load();
        String desc = name.startsWith("[") ? name.replace('.', '/') : "L" + name.replace('.', '/') + ";";
        Integer t = name.indexOf('/') >= 0 ? null : byDesc.get(desc);
        if (t == null) {
            throw new ClassNotFoundException(name);
        }
        return type(t, initialize);
    }

    public static Class<?> type(int t, boolean initialize) {
        return (Class<?>) cvmReflect(1 + 3 * t + (initialize ? 1 : 0), null, null);
    }

    /** Whether `o` is an instance of `c` (null is not). */
    public static boolean isInstance(Class<?> c, Object o) {
        if (o == null || c.isPrimitive()) {
            return false;
        }
        int t = typeIndex(c);
        if (t >= 0) {
            load();
            return cvmReflect(3 + 3 * t, o, null) != null;
        }
        return isAssignable(c, o.getClass());
    }

    /** `Class.isAssignableFrom`, over the supertypes reflection knows. */
    public static boolean isAssignable(Class<?> to, Class<?> from) {
        if (to == from) {
            return true;
        }
        if (to.isPrimitive() || from.isPrimitive()) {
            return false;
        }
        if (from.isArray()) {
            if (to.isArray()) {
                Class<?> a = to.getComponentType();
                Class<?> b = from.getComponentType();
                return !a.isPrimitive() && !b.isPrimitive() && isAssignable(a, b);
            }
            return to == Object.class || to == Cloneable.class || to == java.io.Serializable.class;
        }
        if (to == Object.class) {
            return true;
        }
        for (Class<?> c = from; c != null; c = c.getSuperclass()) {
            if (c == to) {
                return true;
            }
            if (to.isInterface()) {
                for (Class<?> i : c.getInterfaces()) {
                    if (isAssignable(to, i)) {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    /** The class of descriptor `desc`: a primitive type or a known type. */
    public static Class<?> typeOf(String desc) {
        switch (desc) {
            case "Z": return boolean.class;
            case "B": return byte.class;
            case "C": return char.class;
            case "S": return short.class;
            case "I": return int.class;
            case "J": return long.class;
            case "F": return float.class;
            case "D": return double.class;
            case "V": return void.class;
            default:
                load();
                return type(byDesc.get(desc), false);
        }
    }

    /** Parameter descriptors of method descriptor `desc`, then its return. */
    public static String[] split(String desc) {
        List<String> out = new ArrayList<>();
        int i = 1;
        while (desc.charAt(i) != ')') {
            int start = i;
            while (desc.charAt(i) == '[') {
                i++;
            }
            i = desc.charAt(i) == 'L' ? desc.indexOf(';', i) + 1 : i + 1;
            out.add(desc.substring(start, i));
        }
        out.add(desc.substring(i + 1));
        return out.toArray(new String[0]);
    }

    public static Class<?>[] parameterTypes(String desc) {
        String[] parts = split(desc);
        Class<?>[] out = new Class<?>[parts.length - 1];
        for (int i = 0; i < out.length; i++) {
            out[i] = typeOf(parts[i]);
        }
        return out;
    }

    public static Class<?>[] exceptionTypes(int[] exceptions) {
        Class<?>[] out = new Class<?>[exceptions.length];
        for (int i = 0; i < out.length; i++) {
            out[i] = type(exceptions[i], false);
        }
        return out;
    }

    /** A field's value (boxed), a method's result or a constructor's object. */
    public static Object call(int member, Object target, Object[] args) {
        load();
        return cvmReflect(1 + 3 * types.length + 2 * member, target, args);
    }

    /** The bytes of embedded resource `name`, or null (shared: do not write). */
    public static byte[] resource(String name) {
        load();
        Integer i = resources.get(name);
        return i == null ? null : (byte[]) cvmReflect(1 + 3 * types.length + 2 * byIndex.length + i, null, null);
    }

    /** The `Method` a generated proxy passes its handler for `member` (aot/src/proxy.rs). */
    public static Method proxyMethod(int member) {
        load();
        Method m = proxyMethods[member];
        if (m == null) {
            Entry e = byIndex[member];
            m = newMethod(type(e.owner, false), e);
            proxyMethods[member] = m;
        }
        return m;
    }

    public static boolean isProxyClass(Class<?> c) {
        int t = typeIndex(c);
        for (int[] p : proxies) {
            if (p[0] == t) {
                return true;
            }
        }
        return false;
    }

    /** A new instance of the proxy class generated for `interfaces`. */
    public static Object newProxy(Class<?>[] interfaces, java.lang.reflect.InvocationHandler h) {
        return call(proxy(interfaces)[1], null, new Object[] {h});
    }

    public static Class<?> proxyClass(Class<?>[] interfaces) {
        return type(proxy(interfaces)[0], true);
    }

    private static int[] proxy(Class<?>[] interfaces) {
        load();
        for (int[] p : proxies) {
            boolean same = p.length - 2 == interfaces.length;
            for (int i = 0; same && i < interfaces.length; i++) {
                same = typeIndex(interfaces[i]) == p[2 + i];
            }
            if (same) {
                return p;
            }
        }
        StringBuilder names = new StringBuilder();
        for (Class<?> c : interfaces) {
            names.append(names.length() > 0 ? ", " : "").append(c.getName());
        }
        throw new UnsupportedOperationException("no proxy class for [" + names
                + "] in the native image (register it in META-INF/native-image/reachability-metadata.json)");
    }

    /** {@link Entry#offset} of field `member`. */
    public static long offset(int member) {
        load();
        return byIndex[member].offset;
    }

    public static void set(int member, Object target, Object value) {
        load();
        cvmReflect(2 + 3 * types.length + 2 * member, target, new Object[] {value});
    }

    /**
     * `value` converted to an argument of type `to` by identity or a
     * widening primitive conversion (JLS 5.1.2), boxed as `to`'s wrapper;
     * `NO` when it does not convert.
     */
    public static Object convert(Object value, Class<?> to) {
        if (!to.isPrimitive()) {
            return value == null || isInstance(to, value) ? value : NO;
        }
        if (value == null) {
            return NO;
        }
        if (to == boolean.class) {
            return value instanceof Boolean ? value : NO;
        }
        if (value instanceof Boolean) {
            return NO;
        }
        if (value instanceof Character ch) {
            if (to == char.class) {
                return ch;
            }
            return to == byte.class || to == short.class ? NO : widen((int) ch.charValue(), to);
        }
        if (to == char.class) {
            return NO;
        }
        int rank = rank(value);
        if (rank < 0 || rank > rank(to)) {
            return NO;
        }
        Number n = (Number) value;
        if (to == byte.class) {
            return n.byteValue();
        }
        if (to == short.class) {
            return n.shortValue();
        }
        if (to == int.class) {
            return n.intValue();
        }
        if (to == long.class) {
            return n.longValue();
        }
        if (to == float.class) {
            return value instanceof Long l ? (float) l.longValue() : n.floatValue();
        }
        return value instanceof Long l ? (double) l.longValue() : n.doubleValue();
    }

    private static Object widen(int v, Class<?> to) {
        if (to == int.class) {
            return v;
        }
        if (to == long.class) {
            return (long) v;
        }
        if (to == float.class) {
            return (float) v;
        }
        return (double) v;
    }

    private static int rank(Object v) {
        if (v instanceof Byte) {
            return 0;
        }
        if (v instanceof Short) {
            return 1;
        }
        if (v instanceof Integer) {
            return 2;
        }
        if (v instanceof Long) {
            return 3;
        }
        if (v instanceof Float) {
            return 4;
        }
        return v instanceof Double ? 5 : -1;
    }

    private static int rank(Class<?> c) {
        if (c == byte.class) {
            return 0;
        }
        if (c == short.class) {
            return 1;
        }
        if (c == int.class) {
            return 2;
        }
        if (c == long.class) {
            return 3;
        }
        return c == float.class ? 4 : 5;
    }

    /** Throws `t` unchecked (Class.newInstance rethrows what the constructor throws). */
    @SuppressWarnings("unchecked")
    public static <T extends Throwable> RuntimeException sneaky(Throwable t) throws T {
        throw (T) t;
    }

    /** Marks a value that does not convert. */
    public static final Object NO = new Object();

    /** `Class.getTypeName`: `int[][]` for arrays, else the name. */
    public static String typeName(Class<?> c) {
        int dims = 0;
        while (c.isArray()) {
            dims++;
            c = c.getComponentType();
        }
        StringBuilder out = new StringBuilder(c.getName());
        for (int i = 0; i < dims; i++) {
            out.append("[]");
        }
        return out.toString();
    }

    /** `Executable.toString`'s parameter and exception lists. */
    public static String signature(Class<?>[] params, Class<?>[] exceptions) {
        StringBuilder out = new StringBuilder("(");
        for (int i = 0; i < params.length; i++) {
            out.append(i > 0 ? "," : "").append(typeName(params[i]));
        }
        out.append(')');
        for (int i = 0; i < exceptions.length; i++) {
            out.append(i > 0 ? "," : " throws ").append(typeName(exceptions[i]));
        }
        return out.toString();
    }

    /** `Class.methodToString`'s argument list for NoSuchMethodException. */
    public static String argumentTypes(Class<?>[] types) {
        StringBuilder out = new StringBuilder("(");
        if (types != null) {
            for (int i = 0; i < types.length; i++) {
                out.append(i > 0 ? "," : "").append(types[i] == null ? "null" : types[i].getName());
            }
        }
        return out.append(')').toString();
    }

    // Member names are interned, as HotSpot's are: the JDK compares them with ==.

    public static Field newField(Class<?> c, Entry e) {
        return new Field(c, e.index, e.name.intern(), typeOf(e.desc), e.flags);
    }

    public static Method newMethod(Class<?> c, Entry e) {
        String[] parts = split(e.desc);
        return new Method(c, e.index, e.name.intern(), parameterTypes(e.desc), typeOf(parts[parts.length - 1]),
                exceptionTypes(e.exceptions), e.flags);
    }

    public static <T> Constructor<T> newConstructor(Class<T> c, Entry e) {
        return new Constructor<>(c, e.index, parameterTypes(e.desc), exceptionTypes(e.exceptions), e.flags);
    }
}
