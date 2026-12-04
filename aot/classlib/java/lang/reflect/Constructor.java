// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): a constructor registered
// for reflection; newInstance checks the arguments as HotSpot does, then
// the builder's dispatcher allocates and runs it. The public constructor
// is the image's own; code compiled against the JDK cannot see it.
public final class Constructor<T> extends Executable {
    public Constructor(Class<T> clazz, int member, Class<?>[] parameterTypes, Class<?>[] exceptionTypes,
            int modifiers) {
        super(clazz, member, parameterTypes, exceptionTypes, modifiers);
    }

    @SuppressWarnings("unchecked")
    public TypeVariable<Constructor<T>>[] getTypeParameters() {
        return (TypeVariable<Constructor<T>>[]) (TypeVariable<?>[]) jdk.internal.reflect.CvmGenerics.typeParameters(this);
    }

    @SuppressWarnings("unchecked")
    public Class<T> getDeclaringClass() {
        return (Class<T>) clazz;
    }

    public AnnotatedType getAnnotatedReturnType() {
        return new CvmAnnotatedType(clazz, member, -1);
    }

    public String toGenericString() {
        return modifierText(Modifier.constructorModifiers()) + typeParameterText() + clazz.getTypeName()
                + genericSignature();
    }

    public String getName() {
        return clazz.getName();
    }

    @SuppressWarnings("unchecked")
    public T newInstance(Object... initargs)
            throws InstantiationException, IllegalAccessException, InvocationTargetException {
        if (Modifier.isAbstract(clazz.getModifiers())) {
            throw new InstantiationException();
        }
        return (T) run(null, arguments(initargs));
    }

    public boolean equals(Object obj) {
        return obj instanceof Constructor<?> other && other.member == member && other.clazz == clazz;
    }

    public int hashCode() {
        return clazz.getName().hashCode();
    }

    public String toString() {
        return modifierText(Modifier.constructorModifiers()) + CvmReflect.typeName(clazz)
                + CvmReflect.signature(parameterTypes, exceptionTypes);
    }
}
