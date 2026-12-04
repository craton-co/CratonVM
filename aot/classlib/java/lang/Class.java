// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.io.InputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.util.ArrayList;
import jdk.internal.reflect.CvmAnnotations;
import jdk.internal.reflect.CvmGenerics;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): one Class object per class
// id, laid out by the builder in the image heap (fields `name`, `kind`,
// `superclass`, `componentType`, `arrayType`, `id`, `interfaces`:
// substrate/src/layout.rs CLASS_*), plus the primitive classes, built at
// build time. Object.getClass and `X.class` constants return them.
//
// Reflection (forName, modifiers, interfaces, members) answers for what
// the build registered (jdk.internal.reflect.CvmReflect).
//
// shortcut: no packages or modules of JDK classes' own; classpath classes belong to the application loader, JDK classes to the
// boot loader (null). JDK code that needs more stops the build.
public final class Class<T> implements java.io.Serializable, java.lang.reflect.GenericDeclaration,
        java.lang.reflect.Type, java.lang.reflect.AnnotatedElement, java.lang.invoke.TypeDescriptor.OfField<Class<?>> {
    private static final int CLASS = 0;
    private static final int INTERFACE = 1;
    private static final int PRIMITIVE = 2;
    private static final int ARRAY = 3;
    /** Flag on `kind`: a classpath class (layout.rs CLASS_KIND_APP). */
    private static final int APP = 0x100;

    private final String name;
    private final int kind;
    private final Class<? super T> superclass;
    private final Class<?> componentType;
    private final Class<?> arrayType;
    private final int id;
    /** An Object[] of the interfaces it names itself, or null. */
    private final Class<?>[] interfaces;

    private Class(String name, int kind) {
        this.name = name;
        this.kind = kind;
        this.superclass = null;
        this.componentType = null;
        this.arrayType = null;
        this.id = 0;
        this.interfaces = null;
    }

    /** The class of arrays of `component`, of which the image has none. */
    private Class(Class<?> component) {
        this.name = component.isArray() ? "[" + component.name : "[L" + component.name + ";";
        this.kind = ARRAY | (component.kind >>> 16 & 7 | 0x0410) << 16;
        this.superclass = (Class<? super T>) (Class<?>) Object.class;
        this.componentType = component;
        this.arrayType = null;
        this.id = 0;
        this.interfaces = null;
    }

    Class<?> cvmArrayType() {
        return new Class<>(this);
    }

    static Class<?> getPrimitiveClass(String name) {
        return new Class<>(name, PRIMITIVE);
    }

    public String getName() {
        return name;
    }

    public boolean isInterface() {
        return (kind & 0xFF) == INTERFACE;
    }

    public boolean isPrimitive() {
        return (kind & 0xFF) == PRIMITIVE;
    }

    public boolean isArray() {
        return (kind & 0xFF) == ARRAY;
    }

    /** The element class of an array class, else null. */
    public Class<?> getComponentType() {
        if ((kind & 0xFF) != ARRAY) {
            return null;
        }
        if (componentType != null) {
            return componentType;
        }
        // Primitive elements: the builder lays out no primitive classes.
        switch (name) {
            case "[Z": return Boolean.TYPE;
            case "[C": return Character.TYPE;
            case "[F": return Float.TYPE;
            case "[D": return Double.TYPE;
            case "[B": return Byte.TYPE;
            case "[S": return Short.TYPE;
            case "[I": return Integer.TYPE;
            case "[J": return Long.TYPE;
            default: return Object.class;
        }
    }

    /** Whether this is an enum class (not an enum constant's body). */
    public boolean isEnum() {
        return superclass == Enum.class;
    }

    /** The enum's constants in order, or null for other classes. */
    public T[] getEnumConstants() {
        T[] values = getEnumConstantsShared();
        return values == null ? null : values.clone();
    }

    @SuppressWarnings("unchecked")
    T[] getEnumConstantsShared() {
        return isEnum() ? (T[]) cvmEnumValues(this) : null;
    }

    /**
     * Constant names to constants (Enum.valueOf).
     *
     * shortcut: built on each call; HotSpot caches it in the Class, but
     * image Class objects live outside the collected heap.
     */
    java.util.Map<String, T> enumConstantDirectory() {
        T[] universe = getEnumConstantsShared();
        if (universe == null) {
            throw new IllegalArgumentException(getName() + " is not an enum class");
        }
        java.util.Map<String, T> directory = new java.util.HashMap<>((int) (universe.length / 0.75f) + 1);
        for (T constant : universe) {
            directory.put(((Enum<?>) constant).name(), constant);
        }
        return directory;
    }

    /**
     * The name in Java source form: nested class names joined with '.'.
     *
     * shortcut: from the binary name ('$' read as nesting, a numbered
     * segment as anonymous: null); exact answers need InnerClasses data.
     */
    public String getCanonicalName() {
        if ((kind & 0xFF) == ARRAY) {
            Class<?> component = getComponentType();
            String c = component.getCanonicalName();
            return c == null ? null : c + "[]";
        }
        if ((kind & 0xFF) == PRIMITIVE) {
            return name;
        }
        StringBuilder out = new StringBuilder();
        int start = 0;
        for (int i = 0; i <= name.length(); i++) {
            if (i == name.length() || name.charAt(i) == '$') {
                if (start > 0 && start < name.length() && name.charAt(start) >= '0' && name.charAt(start) <= '9') {
                    return null;
                }
                out.append(name, start, i);
                if (i < name.length()) {
                    out.append('.');
                }
                start = i + 1;
            }
        }
        return out.toString();
    }

    /**
     * The name in source: the last segment of the binary name, without the
     * number javac gives local classes; "" for anonymous classes.
     *
     * shortcut: from the binary name, as getCanonicalName.
     */
    public String getSimpleName() {
        if ((kind & 0xFF) == ARRAY) {
            return getComponentType().getSimpleName() + "[]";
        }
        String simple = name.substring(Math.max(name.lastIndexOf('.'), name.lastIndexOf('$')) + 1);
        int start = 0;
        while (start < simple.length() && simple.charAt(start) >= '0' && simple.charAt(start) <= '9') {
            start++;
        }
        return simple.substring(start);
    }

    /** The type descriptor: `I`, `[J`, `Ljava/lang/String;`. */
    public String descriptorString() {
        if ((kind & 0xFF) == PRIMITIVE) {
            switch (name) {
                case "boolean": return "Z";
                case "byte": return "B";
                case "char": return "C";
                case "short": return "S";
                case "int": return "I";
                case "long": return "J";
                case "float": return "F";
                case "double": return "D";
                default: return "V";
            }
        }
        String internal = name.replace('.', '/');
        return (kind & 0xFF) == ARRAY ? internal : "L" + internal + ";";
    }

    public boolean isAnnotation() {
        return isInterface() && (getModifiers() & 0x2000) != 0;
    }

    public boolean isSynthetic() {
        return (getModifiers() & 0x1000) != 0;
    }

    public boolean isHidden() {
        return false;
    }

    public boolean isRecord() {
        return getSuperclass() == Record.class;
    }

    /** The registered instance fields of a record are its components. */
    public java.lang.reflect.RecordComponent[] getRecordComponents() {
        if (!isRecord()) {
            return null;
        }
        java.util.List<java.lang.reflect.RecordComponent> out = new java.util.ArrayList<>();
        for (Field f : getDeclaredFields()) {
            if (!java.lang.reflect.Modifier.isStatic(f.getModifiers())) {
                out.add(new java.lang.reflect.RecordComponent(f));
            }
        }
        return out.toArray(new java.lang.reflect.RecordComponent[0]);
    }

    public boolean isSealed() {
        return CvmReflect.permitted(this) != null;
    }

    public Class<?>[] getPermittedSubclasses() {
        return CvmReflect.permitted(this);
    }

    public Class<?>[] getClasses() {
        ArrayList<Class<?>> out = new ArrayList<>();
        for (Class<?> c = this; c != null; c = c.getSuperclass()) {
            for (Class<?> d : c.getDeclaredClasses()) {
                if (java.lang.reflect.Modifier.isPublic(d.getModifiers())) {
                    out.add(d);
                }
            }
        }
        return out.toArray(new Class<?>[0]);
    }

    public String toGenericString() {
        if (isPrimitive()) {
            return toString();
        }
        Class<?> c = this;
        String dims = "";
        for (; c.isArray(); c = c.getComponentType()) {
            dims += "[]";
        }
        StringBuilder sb = new StringBuilder();
        if (c == this) {
            int mod = getModifiers() & java.lang.reflect.Modifier.classModifiers();
            sb.append(mod == 0 ? "" : java.lang.reflect.Modifier.toString(mod) + " ");
            sb.append(isSealed() ? "sealed " : "").append(isAnnotation() ? "@" : "");
            sb.append(isInterface() ? "interface " : isEnum() ? "enum " : isRecord() ? "record " : "class ");
        }
        sb.append(c.getName());
        String separator = "<";
        for (java.lang.reflect.TypeVariable<?> v : c.getTypeParameters()) {
            sb.append(separator).append(v.getName());
            java.lang.reflect.Type[] bounds = v.getBounds();
            for (int i = 0; i < bounds.length && bounds[0] != Object.class; i++) {
                sb.append(i == 0 ? " extends " : " & ").append(bounds[i].getTypeName());
            }
            separator = ",";
        }
        return sb.append(separator.equals(",") ? ">" : "").append(dims).toString();
    }

    public Class<?> componentType() {
        return getComponentType();
    }

    public Class<?> arrayType() {
        if (this == void.class) {
            throw new UnsupportedOperationException(new IllegalArgumentException());
        }
        if (isPrimitive()) {
            return java.lang.reflect.Array.newInstance(this, 0).getClass();
        }
        return arrayType != null ? arrayType : CvmArrayTypes.of(this);
    }

    public String getPackageName() {
        if (isPrimitive()) {
            return "java.lang";
        }
        Class<?> c = this;
        while (c.isArray()) {
            c = c.getComponentType();
        }
        String base = c.getName();
        return base.substring(0, Math.max(base.lastIndexOf('.'), 0));
    }

    public Module getModule() {
        return CvmModule.UNNAMED;
    }

    // Nesting: known for the types reflection knows.

    public Class<?> getEnclosingClass() {
        return CvmReflect.enclosing(this);
    }

    public Class<?> getDeclaringClass() {
        return isMemberClass() ? getEnclosingClass() : null;
    }

    /** shortcut: a local class answers its class, not its method. */
    public Method getEnclosingMethod() {
        return null;
    }

    public Constructor<?> getEnclosingConstructor() {
        return null;
    }

    public Class<?>[] getDeclaredClasses() {
        return CvmReflect.declaredClasses(this);
    }

    public Class<?> getNestHost() {
        Class<?> c = this;
        for (Class<?> e = c.getEnclosingClass(); e != null; e = c.getEnclosingClass()) {
            c = e;
        }
        return c;
    }

    public boolean isNestmateOf(Class<?> c) {
        return getNestHost() == c.getNestHost();
    }

    public boolean isMemberClass() {
        return CvmReflect.nesting(this) == CvmReflect.MEMBER;
    }

    public boolean isLocalClass() {
        return CvmReflect.nesting(this) == CvmReflect.LOCAL;
    }

    public boolean isAnonymousClass() {
        return CvmReflect.nesting(this) == CvmReflect.ANONYMOUS;
    }

    public java.lang.reflect.Type getGenericSuperclass() {
        return CvmGenerics.superclass(this);
    }

    public java.lang.reflect.Type[] getGenericInterfaces() {
        return CvmGenerics.interfaces(this);
    }

    public java.lang.reflect.TypeVariable<Class<T>>[] getTypeParameters() {
        return CvmGenerics.typeParameters(this);
    }

    @SuppressWarnings("unchecked")
    public <A extends java.lang.annotation.Annotation> A getAnnotation(Class<A> annotationClass) {
        java.util.Objects.requireNonNull(annotationClass);
        return (A) CvmAnnotations.all(this).get(annotationClass);
    }

    public java.lang.annotation.Annotation[] getAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.all(this));
    }

    @SuppressWarnings("unchecked")
    public <A extends java.lang.annotation.Annotation> A getDeclaredAnnotation(Class<A> annotationClass) {
        java.util.Objects.requireNonNull(annotationClass);
        return (A) CvmAnnotations.declared(this).get(annotationClass);
    }

    public java.lang.annotation.Annotation[] getDeclaredAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.declared(this));
    }

    @SuppressWarnings("unchecked")
    public <U> Class<? extends U> asSubclass(Class<U> clazz) {
        if (!clazz.isAssignableFrom(this)) {
            throw new ClassCastException(this.toString());
        }
        return (Class<? extends U>) this;
    }

    /** The superclass; null for Object, interfaces and primitive types. */
    public Class<? super T> getSuperclass() {
        return superclass;
    }

    /** The application loader for classpath classes, null (boot) for the JDK's. */
    public ClassLoader getClassLoader() {
        return (kind & APP) != 0 ? ClassLoader.getSystemClassLoader() : null;
    }

    public InputStream getResourceAsStream(String name) {
        ClassLoader loader = getClassLoader();
        if (loader == null) {
            // What the builder found JDK code to read (aot/src/world.rs, note_resource).
            byte[] b = CvmReflect.resource("jdk:" + resolveName(name));
            return b == null ? null : new java.io.ByteArrayInputStream(b);
        }
        return loader.getResourceAsStream(resolveName(name));
    }

    /** A `resource:` URL; null for the JDK's classes. */
    public java.net.URL getResource(String name) {
        ClassLoader loader = getClassLoader();
        return loader == null ? null : loader.getResource(resolveName(name));
    }

    public Package getPackage() {
        return isPrimitive() || isArray() ? null : new Package(getPackageName(), CvmModule.UNNAMED);
    }

    /** shortcut: no code source or permissions; images keep neither. */
    public java.security.ProtectionDomain getProtectionDomain() {
        return new java.security.ProtectionDomain(null, null);
    }

    public Object[] getSigners() {
        return null;
    }

    public static Class<?> forPrimitiveName(String primitiveName) {
        return switch (primitiveName) {
            case "boolean" -> boolean.class;
            case "char" -> char.class;
            case "byte" -> byte.class;
            case "short" -> short.class;
            case "int" -> int.class;
            case "long" -> long.class;
            case "float" -> float.class;
            case "double" -> double.class;
            case "void" -> void.class;
            default -> null;
        };
    }

    /** Images have one module; the name decides. */
    public static Class<?> forName(Module module, String name) {
        try {
            return forName(name, false, null);
        } catch (ClassNotFoundException e) {
            return null;
        }
    }

    /** A resource name relative to this class's package unless absolute. */
    private String resolveName(String name) {
        if (name.startsWith("/")) {
            return name.substring(1);
        }
        Class<?> c = this;
        while (c.isArray()) {
            c = c.getComponentType();
        }
        String base = c.getName();
        int dot = base.lastIndexOf('.');
        return dot < 0 ? name : base.substring(0, dot).replace('.', '/') + "/" + name;
    }

    public boolean desiredAssertionStatus() {
        return false;
    }

    /**
     * A new array of `length` elements of this class (Array.newInstance).
     *
     * shortcut: only array classes the image already has (a type the program
     * creates or tests); others stop with UnsupportedOperationException.
     */
    public Object cvmNewArray(int length) {
        if (arrayType == null) {
            throw new UnsupportedOperationException(
                    "array class of " + name + " is not in the native image");
        }
        if (length < 0) {
            throw new NegativeArraySizeException(String.valueOf(length));
        }
        return cvmNewArray(length, arrayType.id);
    }

    private static native Object cvmNewArray(int length, int id);

    /** The builder's enum dispatcher: `c`'s values(), null for others. */
    private static native Object[] cvmEnumValues(Class<?> c);

    public String toString() {
        return ((kind & 0xFF) == INTERFACE ? "interface " : (kind & 0xFF) == PRIMITIVE ? "" : "class ") + name;
    }

    public static Class<?> forName(String className) throws ClassNotFoundException {
        return CvmReflect.forName(className, true);
    }

    public static Class<?> forName(String name, boolean initialize, ClassLoader loader)
            throws ClassNotFoundException {
        return CvmReflect.forName(name, initialize);
    }

    public int getModifiers() {
        return isPrimitive() ? 0x0411 : kind >>> 16;
    }

    public Class<?>[] getInterfaces() {
        if (isArray()) {
            return new Class<?>[] {Cloneable.class, java.io.Serializable.class};
        }
        Class<?>[] out = new Class<?>[interfaces == null ? 0 : interfaces.length];
        for (int i = 0; i < out.length; i++) {
            out[i] = interfaces[i];
        }
        return out;
    }

    public boolean isInstance(Object obj) {
        return CvmReflect.isInstance(this, obj);
    }

    public boolean isAssignableFrom(Class<?> cls) {
        if (cls == null) {
            throw new NullPointerException();
        }
        return CvmReflect.isAssignable(this, cls);
    }

    @SuppressWarnings("unchecked")
    public T cast(Object obj) {
        if (obj != null && !isInstance(obj)) {
            throw new ClassCastException("Cannot cast " + obj.getClass().getName() + " to " + getName());
        }
        return (T) obj;
    }

    public String getTypeName() {
        return CvmReflect.typeName(this);
    }

    public Field[] getDeclaredFields() {
        ArrayList<Field> out = new ArrayList<>();
        for (CvmReflect.Entry e : CvmReflect.members(this)) {
            if (e.field) {
                out.add(CvmReflect.newField(this, e));
            }
        }
        return out.toArray(new Field[0]);
    }

    public Method[] getDeclaredMethods() {
        ArrayList<Method> out = new ArrayList<>();
        for (CvmReflect.Entry e : CvmReflect.members(this)) {
            if (!e.field && !e.name.equals("<init>")) {
                out.add(CvmReflect.newMethod(this, e));
            }
        }
        return out.toArray(new Method[0]);
    }

    public Constructor<?>[] getDeclaredConstructors() {
        ArrayList<Constructor<?>> out = new ArrayList<>();
        for (CvmReflect.Entry e : CvmReflect.members(this)) {
            if (e.name.equals("<init>")) {
                out.add(CvmReflect.newConstructor(this, e));
            }
        }
        return out.toArray(new Constructor<?>[0]);
    }

    public Constructor<?>[] getConstructors() {
        ArrayList<Constructor<?>> out = new ArrayList<>();
        for (Constructor<?> c : getDeclaredConstructors()) {
            if (Modifier.isPublic(c.getModifiers())) {
                out.add(c);
            }
        }
        return out.toArray(new Constructor<?>[0]);
    }

    /** This class, then its superinterfaces, then its superclasses: the registered ones. */
    private ArrayList<Class<?>> lookupOrder() {
        ArrayList<Class<?>> out = new ArrayList<>();
        for (Class<?> c = this; c != null; c = c.getSuperclass()) {
            addWithInterfaces(c, out);
        }
        return out;
    }

    private static void addWithInterfaces(Class<?> c, ArrayList<Class<?>> out) {
        if (out.contains(c) || CvmReflect.typeIndex(c) < 0) {
            return;
        }
        out.add(c);
        for (Class<?> i : c.getInterfaces()) {
            addWithInterfaces(i, out);
        }
    }

    public Field[] getFields() {
        CvmReflect.members(this);
        ArrayList<Field> out = new ArrayList<>();
        for (Class<?> c : lookupOrder()) {
            if (CvmReflect.isRegistered(c)) {
                for (Field f : c.getDeclaredFields()) {
                    if (Modifier.isPublic(f.getModifiers())) {
                        out.add(f);
                    }
                }
            }
        }
        return out.toArray(new Field[0]);
    }

    public Method[] getMethods() {
        CvmReflect.members(this);
        return publicMethods();
    }

    private Method[] publicMethods() {
        ArrayList<Method> out = new ArrayList<>();
        for (Class<?> c : lookupOrder()) {
            if (!CvmReflect.isRegistered(c)) {
                continue;
            }
            for (Method m : c.getDeclaredMethods()) {
                int mods = m.getModifiers();
                // Static interface methods are not inherited.
                boolean inherited = !(Modifier.isStatic(mods) && c.isInterface() && c != this);
                if (Modifier.isPublic(mods) && inherited) {
                    boolean shadowed = false;
                    for (Method seen : out) {
                        if (seen.getName().equals(m.getName())
                                && java.util.Arrays.equals(seen.getParameterTypes(), m.getParameterTypes())) {
                            shadowed = true;
                        }
                    }
                    if (!shadowed) {
                        out.add(m);
                    }
                }
            }
        }
        return out.toArray(new Method[0]);
    }

    public Field getDeclaredField(String name) throws NoSuchFieldException {
        for (Field f : CvmReflect.isRegistered(this) ? getDeclaredFields() : new Field[0]) {
            if (f.getName().equals(name)) {
                return f;
            }
        }
        throw new NoSuchFieldException(name);
    }

    public Field getField(String name) throws NoSuchFieldException {
        for (Field f : getFields()) {
            if (f.getName().equals(name)) {
                return f;
            }
        }
        throw new NoSuchFieldException(name);
    }

    private static Method find(Method[] methods, String name, Class<?>[] types) {
        Class<?>[] want = types == null ? new Class<?>[0] : types;
        for (Method m : methods) {
            if (m.getName().equals(name) && java.util.Arrays.equals(m.getParameterTypes(), want)) {
                return m;
            }
        }
        return null;
    }

    public Method getDeclaredMethod(String name, Class<?>... parameterTypes) throws NoSuchMethodException {
        // As GraalVM: an unregistered member is one the class does not have.
        Method m = CvmReflect.isRegistered(this) ? find(getDeclaredMethods(), name, parameterTypes) : null;
        if (m == null) {
            throw new NoSuchMethodException(getName() + "." + name + CvmReflect.argumentTypes(parameterTypes));
        }
        return m;
    }

    public Method getMethod(String name, Class<?>... parameterTypes) throws NoSuchMethodException {
        Method m = find(publicMethods(), name, parameterTypes);
        if (m == null) {
            throw new NoSuchMethodException(getName() + "." + name + CvmReflect.argumentTypes(parameterTypes));
        }
        return m;
    }

    private Constructor<T> constructor(Constructor<?>[] all, Class<?>[] types) throws NoSuchMethodException {
        Class<?>[] want = types == null ? new Class<?>[0] : types;
        for (Constructor<?> c : all) {
            if (java.util.Arrays.equals(c.getParameterTypes(), want)) {
                @SuppressWarnings("unchecked")
                Constructor<T> found = (Constructor<T>) c;
                return found;
            }
        }
        throw new NoSuchMethodException(getName() + ".<init>" + CvmReflect.argumentTypes(types));
    }

    public Constructor<T> getDeclaredConstructor(Class<?>... parameterTypes) throws NoSuchMethodException {
        return constructor(CvmReflect.isRegistered(this) ? getDeclaredConstructors() : new Constructor<?>[0],
                parameterTypes);
    }

    @Deprecated
    public T newInstance() throws InstantiationException, IllegalAccessException {
        try {
            return getDeclaredConstructor().newInstance();
        } catch (NoSuchMethodException e) {
            throw (InstantiationException) new InstantiationException(getName()).initCause(e);
        } catch (java.lang.reflect.InvocationTargetException e) {
            // As HotSpot: what the constructor throws propagates unwrapped.
            throw CvmReflect.sneaky(e.getCause());
        }
    }

    public Constructor<T> getConstructor(Class<?>... parameterTypes) throws NoSuchMethodException {
        return constructor(CvmReflect.isRegistered(this) ? getConstructors() : new Constructor<?>[0],
                parameterTypes);
    }
}
