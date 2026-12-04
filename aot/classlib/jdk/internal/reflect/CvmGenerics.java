// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.reflect;

import java.lang.reflect.Constructor;
import java.lang.reflect.Executable;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Type;
import java.lang.reflect.TypeVariable;
import sun.reflect.generics.factory.CoreReflectionFactory;
import sun.reflect.generics.repository.ClassRepository;
import sun.reflect.generics.repository.ConstructorRepository;
import sun.reflect.generics.repository.FieldRepository;
import sun.reflect.generics.repository.MethodRepository;
import sun.reflect.generics.scope.ClassScope;
import sun.reflect.generics.scope.ConstructorScope;
import sun.reflect.generics.scope.MethodScope;

// Native images: generic signatures through the JDK's own parser. The
// builder writes them in the reflection directory, with the types they name,
// when a program reaches this class.
public final class CvmGenerics {
    private CvmGenerics() {
    }

    private static ClassRepository repository(Class<?> c) {
        String s = CvmReflect.typeSignature(c);
        return s == null ? null : ClassRepository.make(s, CoreReflectionFactory.make(c, ClassScope.make(c)));
    }

    public static Type superclass(Class<?> c) {
        ClassRepository r = c.isInterface() ? null : repository(c);
        return r == null ? c.getSuperclass() : r.getSuperclass();
    }

    public static Type[] interfaces(Class<?> c) {
        ClassRepository r = repository(c);
        return r == null ? c.getInterfaces() : r.getSuperInterfaces();
    }

    @SuppressWarnings("unchecked")
    public static <T> TypeVariable<Class<T>>[] typeParameters(Class<T> c) {
        ClassRepository r = repository(c);
        return r == null ? (TypeVariable<Class<T>>[]) new TypeVariable<?>[0]
                : (TypeVariable<Class<T>>[]) r.getTypeParameters();
    }

    public static Type type(Field f) {
        String s = CvmReflect.memberSignature(f.cvmMember());
        Class<?> c = f.getDeclaringClass();
        return s == null ? f.getType()
                : FieldRepository.make(s, CoreReflectionFactory.make(c, ClassScope.make(c))).getGenericType();
    }

    public static Type returnType(Method m) {
        String s = CvmReflect.memberSignature(m.cvmMember());
        return s == null ? m.getReturnType() : of(m, s).getReturnType();
    }

    private static MethodRepository of(Method m, String s) {
        return MethodRepository.make(s, CoreReflectionFactory.make(m, MethodScope.make(m)));
    }

    private static ConstructorRepository of(Executable e) {
        String s = CvmReflect.memberSignature(e.cvmMember());
        if (s == null) {
            return null;
        }
        return e instanceof Method m ? of(m, s) : ConstructorRepository.make(s,
                CoreReflectionFactory.make(e, ConstructorScope.make((Constructor<?>) e)));
    }

    public static Type[] parameterTypes(Executable e) {
        ConstructorRepository r = of(e);
        Type[] types = r == null ? e.getParameterTypes() : r.getParameterTypes();
        // Compiler-made parameters are not in the signature.
        return types.length == e.getParameterCount() ? types : e.getParameterTypes();
    }

    public static Type[] exceptionTypes(Executable e) {
        ConstructorRepository r = of(e);
        Type[] types = r == null ? new Type[0] : r.getExceptionTypes();
        return types.length == 0 ? e.getExceptionTypes() : types;
    }

    public static TypeVariable<?>[] typeParameters(Executable e) {
        ConstructorRepository r = of(e);
        return r == null ? new TypeVariable<?>[0] : r.getTypeParameters();
    }
}
