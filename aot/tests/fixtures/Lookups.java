import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.lang.reflect.Parameter;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.stream.Collectors;

// Reflection by constant names, which needs no metadata; StackWalker; and what
// reflection says of parameters, annotations and nested and sealed classes.
public class Lookups {
    @Retention(RetentionPolicy.RUNTIME)
    @interface Note {
        String value() default "none";

        int[] numbers() default {1, 2};

        Class<?> type() default Runnable.class;
    }

    sealed interface Shape permits Circle, Square {
    }

    record Circle(double r) implements Shape {
    }

    record Square(double side) implements Shape {
    }

    static <T extends Comparable<T>> T noted(@Note("first") T a, List<? super T> b, @Note(numbers = 3) int... c) {
        return a;
    }

    static String walk() {
        StackWalker w = StackWalker.getInstance(StackWalker.Option.RETAIN_CLASS_REFERENCE);
        return w.getCallerClass().getName() + " " + w.walk(s -> s.map(f -> f.getMethodName() + ":" + f.getLineNumber()
                + ":" + f.getDeclaringClass().getSimpleName()).collect(Collectors.joining(" ")));
    }

    public static void main(String[] args) throws Exception {
        Method insert = StringBuilder.class.getMethod("insert", int.class, String.class);
        System.out.println(insert.invoke(new StringBuilder("ad"), 1, "bc"));
        Constructor<?> list = ArrayList.class.getConstructor(int.class);
        System.out.println(list.newInstance(5));
        Class<?> linked = Class.forName("java.util.LinkedList");
        Method size = linked.getMethod("size");
        System.out.println(size.invoke(linked.getDeclaredConstructor().newInstance()));
        System.out.println(walk());

        Method noted = Arrays.stream(Lookups.class.getDeclaredMethods()).filter(m -> m.getName().equals("noted"))
                .findFirst().orElseThrow();
        System.out.println(noted.toGenericString());
        for (Parameter p : noted.getParameters()) {
            Note n = p.getAnnotation(Note.class);
            System.out.println(p.getParameterizedType() + " " + p.isVarArgs() + " "
                    + (n == null ? "-" : n.value() + Arrays.toString(n.numbers()) + n.type()));
        }
        for (String n : new String[] {"value", "numbers", "type"}) {
            Object d = Note.class.getDeclaredMethod(n).getDefaultValue();
            System.out.println(n + " " + (d instanceof int[] i ? Arrays.toString(i) : d));
        }
        System.out.println(Shape.class.isSealed() + " " + Arrays.toString(Shape.class.getPermittedSubclasses()) + " "
                + Circle.class.getPermittedSubclasses());
        System.out.println(Shape.class.toGenericString() + " " + List.class.toGenericString() + " " + int[][].class.toGenericString());
        System.out.println(Arrays.stream(Lookups.class.getDeclaredClasses()).map(Class::getSimpleName).sorted().toList());
        Runnable r = () -> { };
        System.out.println(Arrays.toString(r.getClass().getInterfaces()) + " " + Arrays.toString(Circle.class.getInterfaces())
                + " " + Comparable.class.arrayType() + " " + (Comparable.class.arrayType() == Comparable.class.arrayType()));
    }
}
