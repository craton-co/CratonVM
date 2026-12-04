// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang.reflect;

import java.lang.annotation.Annotation;

// Native-image substitute (aot/src/classlib.rs): a record component, by the
// field that holds it.
//
// shortcut: annotations are the field's.
public final class RecordComponent implements AnnotatedElement {
    private final Field field;

    public RecordComponent(Field field) {
        this.field = field;
    }

    public String getName() {
        return field.getName();
    }

    public Class<?> getType() {
        return field.getType();
    }

    public Type getGenericType() {
        return field.getGenericType();
    }

    public Method getAccessor() {
        try {
            return field.getDeclaringClass().getDeclaredMethod(field.getName());
        } catch (NoSuchMethodException e) {
            return null;
        }
    }

    public <T extends Annotation> T getAnnotation(Class<T> annotationClass) {
        return field.getAnnotation(annotationClass);
    }

    public Annotation[] getAnnotations() {
        return field.getAnnotations();
    }

    public Annotation[] getDeclaredAnnotations() {
        return field.getDeclaredAnnotations();
    }

    public Class<?> getDeclaringRecord() {
        return field.getDeclaringClass();
    }

    public String toString() {
        return getType().getTypeName() + " " + getName();
    }
}
