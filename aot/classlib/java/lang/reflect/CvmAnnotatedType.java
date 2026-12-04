// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import java.lang.annotation.Annotation;
import java.util.Map;
import jdk.internal.reflect.CvmAnnotations;

// Native images: a field's, parameter's or returned type with its annotations
// (aot/src/describe.rs, on_types).
//
// shortcut: none of the subtypes (AnnotatedArrayType and so on), as the
// annotations inside a type are not in images.
final class CvmAnnotatedType implements AnnotatedType {
    private final Type type;
    private final Map<Class<? extends Annotation>, Annotation> annotations;

    CvmAnnotatedType(Type type, int member, int slot) {
        this.type = type;
        this.annotations = CvmAnnotations.ofType(member, slot);
    }

    public Type getType() {
        return type;
    }

    public AnnotatedType getAnnotatedOwnerType() {
        return null;
    }

    @SuppressWarnings("unchecked")
    public <T extends Annotation> T getAnnotation(Class<T> annotationClass) {
        return (T) annotations.get(annotationClass);
    }

    public Annotation[] getAnnotations() {
        return CvmAnnotations.array(annotations);
    }

    public Annotation[] getDeclaredAnnotations() {
        return CvmAnnotations.array(annotations);
    }

    public String toString() {
        StringBuilder sb = new StringBuilder();
        for (Annotation a : annotations.values()) {
            sb.append(a).append(' ');
        }
        return sb.append(type.getTypeName()).toString();
    }
}
