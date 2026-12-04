import java.lang.annotation.Annotation;
import java.lang.annotation.Inherited;
import java.lang.annotation.Retention;
import java.lang.annotation.RetentionPolicy;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.ParameterizedType;
import java.lang.reflect.Type;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

/** Annotations, generic signatures and nesting of registered classes. */
public class Annos {
    @Retention(RetentionPolicy.RUNTIME)
    @Inherited
    @interface Info {
        String value();

        int[] sizes() default {1, 2};

        Class<?> type() default String.class;

        TimeUnit unit() default TimeUnit.SECONDS;

        Tag tag() default @Tag(name = "none");

        Tag[] tags() default {};

        double ratio() default 0.5;

        char mark() default '\n';
    }

    @Retention(RetentionPolicy.RUNTIME)
    @interface Tag {
        String name();
    }

    @Info(value = "a \\ \"box\"\n\u00e9", sizes = {}, type = int[].class, unit = TimeUnit.DAYS, tags = {@Tag(name = "x"),
        @Tag(name = "y")})
    static class Box<T extends Comparable<T>> {
        @Tag(name = "content")
        public List<? extends T> content;
        public Map<String, List<int[]>> byName;
        public int plain;

        @Tag(name = "maker")
        public <E extends Exception> List<T> make(T[] from, Map<String, ? super E> how) throws E {
            return null;
        }
    }

    static class SubBox extends Box<String> {
    }

    abstract static class Token<T> {
        Type captured() {
            return ((ParameterizedType) getClass().getGenericSuperclass()).getActualTypeArguments()[0];
        }
    }

    public static void main(String[] args) throws Exception {
        Info info = Box.class.getAnnotation(Info.class);
        System.out.println(info.value() + " " + Arrays.toString(info.sizes()) + " " + info.type() + " " + info.unit()
                + " " + info.tag().name() + " " + info.tags().length + info.tags()[1].name() + " " + info.ratio()
                + " " + (int) info.mark());
        System.out.println(info.annotationType() + " " + info.equals(SubBox.class.getAnnotation(Info.class)) + " "
                + (info.hashCode() == SubBox.class.getAnnotation(Info.class).hashCode()));
        System.out.println(SubBox.class.getDeclaredAnnotations().length + " " + SubBox.class.getAnnotations().length
                + " " + Box.class.isAnnotationPresent(Tag.class) + " " + Annos.class.getAnnotations().length);
        for (String name : new String[] {"content", "byName", "plain"}) {
            Field f = Box.class.getField(name);
            Tag tag = f.getAnnotation(Tag.class);
            System.out.println(name + ": " + f.getGenericType() + " " + (tag == null ? "-" : tag.toString()));
        }
        for (Method m : Box.class.getDeclaredMethods()) {
            System.out.println(m.getGenericReturnType() + " " + Arrays.toString(m.getGenericParameterTypes()) + " "
                    + Arrays.toString(m.getGenericExceptionTypes()) + " " + Arrays.toString(m.getTypeParameters())
                    + " " + m.getAnnotation(Tag.class).name());
        }
        System.out.println(SubBox.class.getGenericSuperclass() + " " + Arrays.toString(Box.class.getTypeParameters())
                + " " + Box.class.getTypeParameters()[0].getBounds()[0]);
        System.out.println(new Token<Map<String, List<Integer>>>() { }.captured());
        System.out.println(new Token<ArrayList<String>[]>() { }.captured());
        Class<?> anonymous = new Token<String>() { }.getClass();
        System.out.println(anonymous.isAnonymousClass() + " " + anonymous.getEnclosingClass() + " "
                + Box.class.isMemberClass() + " " + Box.class.getDeclaringClass() + " " + Annos.class.isMemberClass());
        for (Annotation a : Box.class.getAnnotations()) {
            System.out.println(a);
        }
    }
}
