import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.Function;

public class JlamArrayCastProbe {
    static int callFn(Function<String[], Integer> f, Object arg) {
        @SuppressWarnings("unchecked")
        Function<Object, Integer> raw = (Function<Object, Integer>) (Function<?, ?>) f;
        return raw.apply(arg);
    }

    static void callConsumer(Consumer<int[]> c, Object arg) {
        @SuppressWarnings("unchecked")
        Consumer<Object> raw = (Consumer<Object>) (Consumer<?>) c;
        raw.accept(arg);
    }

    static int callBiFn(BiFunction<Object[], String[][], Integer> bf, Object a, Object b) {
        @SuppressWarnings("unchecked")
        BiFunction<Object, Object, Integer> raw = (BiFunction<Object, Object, Integer>) (BiFunction<?, ?, ?>) bf;
        return raw.apply(a, b);
    }

    static int callIfaceFn(Function<CharSequence[], Integer> f, Object arg) {
        @SuppressWarnings("unchecked")
        Function<Object, Integer> raw = (Function<Object, Integer>) (Function<?, ?>) f;
        return raw.apply(arg);
    }

    static String catchCce(Runnable r) {
        try {
            r.run();
            return "NO_EXCEPTION";
        } catch (ClassCastException e) {
            return e.getClass().getName() + ": " + e.getMessage();
        } catch (Throwable t) {
            return "OTHER:" + t.getClass().getName() + ": " + t.getMessage();
        }
    }

    public static void main(String[] args) {
        Function<String[], Integer> fn = arr -> arr == null ? -1 : arr.length;
        Consumer<int[]> cons = arr -> { if (arr != null && arr.length < 0) throw new AssertionError(); };
        BiFunction<Object[], String[][], Integer> bi = (a, b) -> a.length + b.length;
        Function<CharSequence[], Integer> ifaceFn = arr -> arr == null ? -1 : arr.length;

        String[] sArr = new String[] { "a", "b" };
        int[] iArr = new int[] { 1, 2, 3 };
        Object[] oArr = new Object[] { "x" };
        String[][] ssArr = new String[][] { sArr };

        int sum = 0;
        for (int i = 0; i < 60_000; i++) {
            sum += callFn(fn, sArr);
            callConsumer(cons, iArr);
            sum += callBiFn(bi, oArr, ssArr);
            sum += callIfaceFn(ifaceFn, sArr);
        }
        System.out.println("warm_sum=" + sum);

        System.out.println("fn_null=" + callFn(fn, null));
        System.out.println("fn_obj_arr=" + catchCce(() -> callFn(fn, new Object[0])));
        System.out.println("fn_int_arr=" + catchCce(() -> callFn(fn, new Integer[0])));
        System.out.println("fn_str=" + catchCce(() -> callFn(fn, "notAnArray")));

        callConsumer(cons, null);
        System.out.println("cons_null=OK");
        System.out.println("cons_obj_arr=" + catchCce(() -> callConsumer(cons, new Object[0])));
        System.out.println("cons_long_arr=" + catchCce(() -> callConsumer(cons, new long[0])));
        System.out.println("cons_obj=" + catchCce(() -> callConsumer(cons, new Object())));

        System.out.println("bi_obj2d=" + catchCce(() -> callBiFn(bi, oArr, new Object[1][1])));
        System.out.println("iface_null=" + callIfaceFn(ifaceFn, null));
        System.out.println("iface_int_arr=" + catchCce(() -> callIfaceFn(ifaceFn, new Integer[0])));
    }
}
