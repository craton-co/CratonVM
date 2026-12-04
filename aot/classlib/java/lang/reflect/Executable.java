// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import java.lang.annotation.Annotation;
import jdk.internal.reflect.CvmAnnotations;
import jdk.internal.reflect.CvmGenerics;
import jdk.internal.reflect.CvmReflect;

// Native-image substitute (aot/src/classlib.rs): what methods and
// constructors registered for reflection share, including HotSpot's
// argument checks and conversions before the builder's dispatcher
// (jdk.internal.reflect.CvmReflect) runs the call.
public abstract class Executable extends AccessibleObject implements Member, GenericDeclaration {
    final Class<?> clazz;
    final int member;
    final Class<?>[] parameterTypes;
    final Class<?>[] exceptionTypes;
    final int modifiers;

    Executable(Class<?> clazz, int member, Class<?>[] parameterTypes, Class<?>[] exceptionTypes, int modifiers) {
        this.clazz = clazz;
        this.member = member;
        this.parameterTypes = parameterTypes;
        this.exceptionTypes = exceptionTypes;
        this.modifiers = modifiers;
    }

    public Class<?> getDeclaringClass() {
        return clazz;
    }

    /** The reflective dispatcher member (MethodHandles.Lookup.unreflect*). */
    public int cvmMember() {
        return member;
    }

    public int getModifiers() {
        return modifiers;
    }

    public Class<?>[] getParameterTypes() {
        return parameterTypes.clone();
    }

    public Type[] getGenericParameterTypes() {
        return CvmGenerics.parameterTypes(this);
    }

    public Type[] getGenericExceptionTypes() {
        return CvmGenerics.exceptionTypes(this);
    }

    public abstract TypeVariable<?>[] getTypeParameters();

    @SuppressWarnings("unchecked")
    public <T extends Annotation> T getAnnotation(Class<T> annotationClass) {
        java.util.Objects.requireNonNull(annotationClass);
        return (T) CvmAnnotations.ofMember(member).get(annotationClass);
    }

    public Annotation[] getAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.ofMember(member));
    }

    public Annotation[] getDeclaredAnnotations() {
        return CvmAnnotations.array(CvmAnnotations.ofMember(member));
    }

    public Annotation[][] getParameterAnnotations() {
        return CvmAnnotations.parameters(member, parameterTypes.length);
    }

    public Parameter[] getParameters() {
        Parameter[] out = new Parameter[parameterTypes.length];
        String names = CvmReflect.memberText('n', member);
        String[] given = names == null ? new String[0] : names.split(" ");
        for (int i = 0; i < out.length; i++) {
            if (given.length == out.length) {
                int comma = given[i].indexOf(',');
                out[i] = new Parameter(comma == 0 ? null : given[i].substring(0, comma),
                        Integer.parseInt(given[i].substring(comma + 1)), this, i);
            } else {
                out[i] = new Parameter("arg" + i, 0, this, i);
            }
        }
        return out;
    }

    // What the JDK's Parameter asks.
    boolean hasRealParameterData() {
        return CvmReflect.memberText('n', member) != null;
    }

    Class<?>[] getSharedParameterTypes() {
        return parameterTypes;
    }

    Type[] getAllGenericParameterTypes() {
        return getGenericParameterTypes();
    }

    public AnnotatedType[] getAnnotatedParameterTypes() {
        Type[] types = getGenericParameterTypes();
        AnnotatedType[] out = new AnnotatedType[types.length];
        for (int i = 0; i < out.length; i++) {
            out[i] = new CvmAnnotatedType(types[i], member, i);
        }
        return out;
    }

    public abstract AnnotatedType getAnnotatedReturnType();

    public abstract String toGenericString();

    /** `&lt;T&gt; `, the type parameters as toGenericString writes them. */
    String typeParameterText() {
        StringBuilder sb = new StringBuilder();
        for (TypeVariable<?> v : getTypeParameters()) {
            sb.append(sb.length() == 0 ? "<" : ",").append(v.getName());
            Type[] bounds = v.getBounds();
            if (bounds.length != 1 || bounds[0] != Object.class) {
                for (int i = 0; i < bounds.length; i++) {
                    sb.append(i == 0 ? " extends " : " & ").append(bounds[i].getTypeName());
                }
            }
        }
        return sb.length() == 0 ? "" : sb.append("> ").toString();
    }

    String genericSignature() {
        StringBuilder sb = new StringBuilder("(");
        Type[] types = getGenericParameterTypes();
        for (int i = 0; i < types.length; i++) {
            String t = types[i].getTypeName();
            if (isVarArgs() && i == types.length - 1) {
                t = t.substring(0, t.length() - 2) + "...";
            }
            sb.append(i == 0 ? "" : ",").append(t);
        }
        sb.append(')');
        Type[] thrown = getGenericExceptionTypes();
        for (int i = 0; i < thrown.length; i++) {
            sb.append(i == 0 ? " throws " : ",").append(thrown[i].getTypeName());
        }
        return sb.toString();
    }

    public int getParameterCount() {
        return parameterTypes.length;
    }

    public Class<?>[] getExceptionTypes() {
        return exceptionTypes.clone();
    }

    public boolean isVarArgs() {
        return (modifiers & 0x0080) != 0;
    }

    public boolean isSynthetic() {
        return (modifiers & 0x1000) != 0;
    }

    /** The arguments checked and converted to the parameter types. */
    Object[] arguments(Object[] args) {
        int given = args == null ? 0 : args.length;
        if (given != parameterTypes.length) {
            throw new IllegalArgumentException(
                    "wrong number of arguments: " + given + " expected: " + parameterTypes.length);
        }
        Object[] out = new Object[given];
        for (int i = 0; i < given; i++) {
            Object v = CvmReflect.convert(args[i], parameterTypes[i]);
            if (v == CvmReflect.NO) {
                throw new IllegalArgumentException("argument type mismatch");
            }
            out[i] = v;
        }
        return out;
    }

    /** Run the call, wrapping what it throws. */
    Object run(Object target, Object[] args) throws InvocationTargetException {
        try {
            return CvmReflect.call(member, target, args);
        } catch (Throwable t) {
            throw new InvocationTargetException(t);
        }
    }

    String modifierText(int mask) {
        int mod = modifiers & mask;
        return mod == 0 ? "" : Modifier.toString(mod) + " ";
    }
}
