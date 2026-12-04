// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): a method registered for
// reflection. invoke checks the receiver and arguments as HotSpot does,
// then the builder's dispatcher calls it (virtually unless static or
// private). The public constructor is the image's own; code compiled
// against the JDK cannot see it.
public final class Method extends Executable {
    private final String name;
    private final Class<?> returnType;

    public Method(Class<?> clazz, int member, String name, Class<?>[] parameterTypes, Class<?> returnType,
            Class<?>[] exceptionTypes, int modifiers) {
        super(clazz, member, parameterTypes, exceptionTypes, modifiers);
        this.name = name;
        this.returnType = returnType;
    }

    public Type getGenericReturnType() {
        return jdk.internal.reflect.CvmGenerics.returnType(this);
    }

    @SuppressWarnings("unchecked")
    public TypeVariable<Method>[] getTypeParameters() {
        return (TypeVariable<Method>[]) jdk.internal.reflect.CvmGenerics.typeParameters(this);
    }

    public String getName() {
        return name;
    }

    public Class<?> getReturnType() {
        return returnType;
    }

    public Object getDefaultValue() {
        return jdk.internal.reflect.CvmAnnotations.defaultValue(member);
    }

    public AnnotatedType getAnnotatedReturnType() {
        return new CvmAnnotatedType(getGenericReturnType(), member, -1);
    }

    public String toGenericString() {
        return modifierText(Modifier.methodModifiers()) + (isDefault() ? "default " : "") + typeParameterText()
                + getGenericReturnType().getTypeName() + " " + clazz.getTypeName() + "." + name + genericSignature();
    }

    public boolean isBridge() {
        return (modifiers & 0x0040) != 0;
    }

    public boolean isDefault() {
        return (modifiers & (Modifier.ABSTRACT | Modifier.PUBLIC | Modifier.STATIC)) == Modifier.PUBLIC
                && clazz.isInterface();
    }

    public Object invoke(Object obj, Object... args)
            throws IllegalAccessException, InvocationTargetException {
        Object target = null;
        if (!Modifier.isStatic(modifiers)) {
            if (obj == null) {
                throw new NullPointerException();
            }
            if (!clazz.isInstance(obj)) {
                throw new IllegalArgumentException("object of type " + obj.getClass().getName()
                        + " is not an instance of " + clazz.getName());
            }
            target = obj;
        }
        return run(target, arguments(args));
    }

    public boolean equals(Object obj) {
        return obj instanceof Method other && other.member == member && other.clazz == clazz;
    }

    public int hashCode() {
        return clazz.getName().hashCode() ^ name.hashCode();
    }

    public String toString() {
        return modifierText(Modifier.methodModifiers()) + (isDefault() ? "default " : "")
                + CvmReflect.typeName(returnType) + " " + CvmReflect.typeName(clazz) + "." + name
                + CvmReflect.signature(parameterTypes, exceptionTypes);
    }
}
