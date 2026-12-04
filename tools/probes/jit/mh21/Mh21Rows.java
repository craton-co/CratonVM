// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Run on HotSpot 25, CratonVM Real-JDK and CratonVM --compatible. Diff fact lines.
// Add -Dmh21.time=true for timings. Use a diagnostic JIT build for engagement traces.
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;

public class Mh21Rows {
    static int add(int a, int b) {
        return a + b;
    }

    static int neg(int x) {
        return -x;
    }

    static int dbl(int x) {
        return 2 * x;
    }

    static long addL(long a, long b) {
        return a + b;
    }

    static long widen(int x) {
        return (1L << 40) + 3 * x;
    }

    static int narrow(long x) {
        return (int) x + 17 * (int) (x >> 40);
    }

    static int THROW_AT = -1;
    static int THROWS;
    static int BEFORE_RETURN_FILTER;

    static int trackedAdd(int a, int b) {
        int sum = a + b;
        if (sum == THROW_AT) BEFORE_RETURN_FILTER++;
        return sum;
    }

    static int check(int x) {
        if (x == THROW_AT) {
            THROWS++;
            throw new IllegalStateException("boom " + x);
        }
        return x;
    }

    static String echo(String s) {
        return "echo:" + s;
    }

    static String join(String head, String... rest) {
        return head + ":" + String.join(",", rest);
    }

    static abstract class Base {
        abstract int plus(int x);
    }

    static final class A extends Base {
        final int k;

        A(int k) {
            this.k = k;
        }

        int plus(int x) {
            return x + k;
        }
    }

    static final class B extends Base {
        final int k;

        B(int k) {
            this.k = k;
        }

        int plus(int x) {
            return x + 2 * k;
        }
    }

    static final class C extends Base {
        final int k;

        C(int k) {
            this.k = k;
        }

        int plus(int x) {
            return x + 3 * k;
        }
    }

    static final MethodHandle ADD;
    static final MethodHandle NEG;
    static final MethodHandle DBL;
    static final MethodHandle ADDL;
    static final MethodHandle CHECK;
    static final MethodHandle ECHO;
    static final MethodHandle JOIN;
    static final MethodHandle PLUS;
    static final MethodHandle FA;
    static final MethodHandle FB;
    static final MethodHandle FR;
    static final MethodHandle FCHK;
    static final MethodHandle FMAIN;
    static final MethodHandle FNESTED;
    static final MethodHandle FVIRTUAL;
    static final MethodHandle INSI;
    static final MethodHandle INSJ;
    static final MethodHandle BOUND_A;
    static final MethodHandle INS_A;
    static final MethodHandle BOUND_ECHO;
    static final MethodHandle INS_JOIN;

    static {
        try {
            MethodHandles.Lookup l = MethodHandles.lookup();
            MethodType iiI = MethodType.methodType(int.class, int.class, int.class);
            MethodType iI = MethodType.methodType(int.class, int.class);
            ADD = l.findStatic(Mh21Rows.class, "add", iiI);
            NEG = l.findStatic(Mh21Rows.class, "neg", iI);
            DBL = l.findStatic(Mh21Rows.class, "dbl", iI);
            ADDL = l.findStatic(Mh21Rows.class, "addL",
                    MethodType.methodType(long.class, long.class, long.class));
            CHECK = l.findStatic(Mh21Rows.class, "check", iI);
            ECHO = l.findStatic(Mh21Rows.class, "echo",
                    MethodType.methodType(String.class, String.class));
            JOIN = l.findStatic(Mh21Rows.class, "join",
                    MethodType.methodType(String.class, String.class, String[].class));
            PLUS = l.findVirtual(Base.class, "plus", iI);
            FA = MethodHandles.filterArguments(ADD, 0, NEG);
            FB = MethodHandles.filterArguments(ADD, 1, DBL);
            FR = MethodHandles.filterReturnValue(ADD, NEG);
            FCHK = MethodHandles.filterArguments(ADD, 0, CHECK);
            var tracked = l.findStatic(Mh21Rows.class, "trackedAdd", iiI);
            FMAIN = MethodHandles.filterReturnValue(tracked, CHECK);
            var widen = l.findStatic(Mh21Rows.class, "widen", MethodType.methodType(long.class, int.class));
            var narrow = l.findStatic(Mh21Rows.class, "narrow", MethodType.methodType(int.class, long.class));
            var inner = MethodHandles.filterArguments(ADD, 0, narrow);
            FNESTED = MethodHandles.filterArguments(inner, 0, widen);
            var length = l.findVirtual(String.class, "length", MethodType.methodType(int.class));
            FVIRTUAL = MethodHandles.filterArguments(ADD, 1, length);
            INSI = MethodHandles.insertArguments(ADD, 0, -70001);
            INSJ = MethodHandles.insertArguments(ADDL, 0, (1L << 37) + 33L);
            BOUND_A = PLUS.bindTo(new A(3));
            INS_A = MethodHandles.insertArguments(PLUS, 0, new A(3));
            BOUND_ECHO = ECHO.bindTo("bound");
            INS_JOIN = MethodHandles.insertArguments(JOIN, 0, "h");
        } catch (ReflectiveOperationException e) {
            throw new ExceptionInInitializerError(e);
        }
    }

    static final Base[] TRI = {new A(1), new B(1), new C(1), new A(2)};
    static final boolean TIME = Boolean.getBoolean("mh21.time");
    static final int REPS = 30;
    static final int N = 20_000;

    static void fact(String name, Object value) {
        System.out.println("fact " + name + " " + value);
    }

    static String describe(Throwable t) {
        return t.getClass().getName() + ": " + t.getMessage();
    }

    interface Body {
        Object run() throws Throwable;
    }

    static void row(String name, Body body) {
        Object v;
        try {
            v = body.run();
        } catch (Throwable t) {
            v = describe(t);
        }
        fact(name, v);
    }

    /** Only the class of what a body raises (a helpful NPE text is not compared). */
    static void classRow(String name, Body body) {
        Object v;
        try {
            v = body.run();
        } catch (Throwable t) {
            v = t.getClass().getName();
        }
        fact(name, v);
    }

    // ---- compiled loops ------------------------------------------------------

    static int twoFilters(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (int) FA.invokeExact(i, 1) + (int) FB.invokeExact(i, 2);
        }
        return sum;
    }

    static int twoFiltersRef(int n) {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (-i + 1) + (i + 2 * 2);
        }
        return sum;
    }

    static int filterReturn(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (int) FR.invokeExact(i, 3);
        }
        return sum;
    }

    static int filterReturnRef(int n) {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += -(i + 3);
        }
        return sum;
    }

    static int insertInt(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) sum += (int) INSI.invokeExact(i);
        return sum;
    }

    static long insertLong(int n) throws Throwable {
        long sum = 0;
        for (long i = 0; i < n; i++) sum += (long) INSJ.invokeExact(i);
        return sum;
    }

    static int nestedFilter(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) sum += (int) FNESTED.invokeExact(i, 5);
        return sum;
    }

    static int virtualFilter(int n, String s) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) sum += (int) FVIRTUAL.invokeExact(i, s);
        return sum;
    }

    static int filterInTry(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            try {
                sum += (int) FCHK.invokeExact(i, 23);
            } catch (IllegalStateException e) {
                if (!e.getMessage().equals("boom " + i)) throw e;
                sum -= 12345 + i;
            }
        }
        return sum;
    }

    static int filterInTryRef(int n) {
        int sum = 0;
        for (int i = 0; i < n; i++) sum += i == THROW_AT ? -12345 - i : i + 23;
        return sum;
    }

    static int returnFilterInTry(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            try {
                sum += (int) FMAIN.invokeExact(i, 23);
            } catch (IllegalStateException e) {
                if (!e.getMessage().equals("boom " + (i + 23))) throw e;
                sum -= 54321 + i;
            }
        }
        return sum;
    }

    static int returnFilterInTryRef(int n) {
        int sum = 0;
        for (int i = 0; i < n; i++) sum += i + 23 == THROW_AT ? -54321 - i : i + 23;
        return sum;
    }

    static int boundVirtual(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (int) BOUND_A.invokeExact(i);
        }
        return sum;
    }

    static int insertVirtual(int n) throws Throwable {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (int) INS_A.invokeExact(i);
        }
        return sum;
    }

    static int boundVirtualRef(int n) {
        int sum = 0;
        for (int i = 0; i < n; i++) {
            sum += i + 3;
        }
        return sum;
    }

    static int boundStatic(int n) throws Throwable {
        int len = 0;
        for (int i = 0; i < n; i++) {
            len += ((String) BOUND_ECHO.invokeExact()).length();
        }
        return len;
    }

    static int boundStaticRef(int n) {
        return n * "echo:bound".length();
    }

    static long bindEachTri(int n) throws Throwable {
        long sum = 0;
        for (int i = 0; i < n; i++) {
            sum += (int) PLUS.bindTo(TRI[i & 3]).invokeExact(i);
        }
        return sum;
    }

    static long bindEachTriRef(int n) {
        long sum = 0;
        for (int i = 0; i < n; i++) {
            sum += TRI[i & 3].plus(i);
        }
        return sum;
    }

    interface IntRows {
        int run(int n) throws Throwable;
    }

    interface LongRows {
        long run(int n) throws Throwable;
    }

    static void loop(String name, IntRows rows, IntRows ref) throws Throwable {
        long got = 0;
        long want = 0;
        for (int rep = 0; rep < REPS; rep++) {
            got += rows.run(N);
            want += ref.run(N);
        }
        fact(name, got + " same=" + (got == want));
        if (TIME) {
            long t0 = System.nanoTime();
            long sink = 0;
            for (int rep = 0; rep < REPS; rep++) {
                sink += rows.run(N);
            }
            long ns = (System.nanoTime() - t0) / ((long) REPS * N);
            System.out.println("time " + name + " " + ns + " sink=" + (sink != 42));
        }
    }

    static void loopLong(String name, LongRows rows, LongRows ref) throws Throwable {
        long got = 0;
        long want = 0;
        for (int rep = 0; rep < REPS; rep++) {
            got += rows.run(N);
            want += ref.run(N);
        }
        fact(name, got + " same=" + (got == want));
        if (TIME) {
            long t0 = System.nanoTime();
            long sink = 0;
            for (int rep = 0; rep < REPS; rep++) {
                sink += rows.run(N);
            }
            long ns = (System.nanoTime() - t0) / ((long) REPS * N);
            System.out.println("time " + name + " " + ns + " sink=" + (sink != 42));
        }
    }

    // ---- exception shapes ----------------------------------------------------

    static Object wmteFilter() throws Throwable {
        return (long) FA.invokeExact(1, 2);
    }

    static Object wmteBound() throws Throwable {
        return (long) BOUND_A.invokeExact(1);
    }

    static Object wmteNoCast() throws Throwable {
        return (Object) FA.invokeExact(1, 2);
    }

    static Object throwInFilter() throws Throwable {
        return (int) FCHK.invokeExact(7, 1);
    }

    static Object boundNullVirtual() throws Throwable {
        MethodHandle h = PLUS.bindTo(null);
        return (int) h.invokeExact(1);
    }

    static Object insertWidenLong() throws Throwable {
        MethodHandle h = MethodHandles.insertArguments(ADDL, 0, 5);
        return (long) h.invokeExact(7L);
    }

    static Object callerSensitive() throws Throwable {
        MethodHandle forName = MethodHandles.lookup().findStatic(Class.class, "forName",
                MethodType.methodType(Class.class, String.class));
        MethodHandle bound = MethodHandles.insertArguments(forName, 0, "java.lang.String");
        return ((Class<?>) bound.invokeExact()) == String.class;
    }

    static Object varargsInsert() throws Throwable {
        String fixed = (String) INS_JOIN.invokeExact(new String[] {"x", "y"});
        return JOIN.isVarargsCollector() + " " + INS_JOIN.isVarargsCollector() + " "
                + INS_JOIN.type() + " " + fixed;
    }

    static Object varargsInsertInvoke() throws Throwable {
        return (String) INS_JOIN.invoke("x", "y");
    }

    static Object asTypeOverBound() throws Throwable {
        MethodHandle h = BOUND_A.asType(MethodType.methodType(Object.class, Integer.class));
        return (Object) h.invokeExact((Integer) 4);
    }

    public static void main(String[] args) throws Throwable {
        loop("two-filters", Mh21Rows::twoFilters, Mh21Rows::twoFiltersRef);
        loop("filter-return", Mh21Rows::filterReturn, Mh21Rows::filterReturnRef);
        loop("bound-virtual", Mh21Rows::boundVirtual, Mh21Rows::boundVirtualRef);
        loop("insert-virtual", Mh21Rows::insertVirtual, Mh21Rows::boundVirtualRef);
        loop("bound-static", Mh21Rows::boundStatic, Mh21Rows::boundStaticRef);
        loopLong("bind-each-tri", Mh21Rows::bindEachTri, Mh21Rows::bindEachTriRef);

        loop("insert-int", Mh21Rows::insertInt, n -> n * (n - 1) / 2 + n * -70001);
        loopLong("insert-long", Mh21Rows::insertLong,
                n -> (long) n * (n - 1) / 2 + n * ((1L << 37) + 33L));
        loop("nested-filter", Mh21Rows::nestedFilter, n -> 22 * n + 3 * n * (n - 1) / 2);
        loop("virtual-filter", n -> virtualFilter(n, "test"), n -> n * (n - 1) / 2 + 4 * n);
        row("virtual-filter-null", () -> virtualFilter(1, null));
        loop("filter-in-try-hot", Mh21Rows::filterInTry, Mh21Rows::filterInTryRef);
        loop("return-filter-in-try-hot", Mh21Rows::returnFilterInTry, Mh21Rows::returnFilterInTryRef);
        THROW_AT = 7;
        fact("filter-in-try-throw", filterInTry(37) == filterInTryRef(37) && THROWS == 1);
        THROW_AT = 31;
        fact("return-filter-in-try-throw",
                returnFilterInTry(37) == returnFilterInTryRef(37)
                && THROWS == 2 && BEFORE_RETURN_FILTER == 1);
        THROW_AT = -1;

        row("wmte-filter", Mh21Rows::wmteFilter);
        row("wmte-bound", Mh21Rows::wmteBound);
        row("wmte-nocast", Mh21Rows::wmteNoCast);
        THROW_AT = 7;
        row("throw-in-filter", Mh21Rows::throwInFilter);
        THROW_AT = -1;
        classRow("npe-bound-null-virtual", Mh21Rows::boundNullVirtual);
        row("insert-widen-long", Mh21Rows::insertWidenLong);
        row("cce-bind-string-for-base", () -> PLUS.bindTo("str"));
        row("cce-insert-long-for-int", () -> MethodHandles.insertArguments(ADD, 0, 5L));
        classRow("npe-insert-null-primitive",
                () -> MethodHandles.insertArguments(ADD, 0, (Object) null));
        row("iae-insert-too-many", () -> MethodHandles.insertArguments(ADD, 0, 1, 2, 3));
        row("iae-insert-bad-pos", () -> MethodHandles.insertArguments(ADD, 2, 1));
        row("iae-filter-too-many", () -> MethodHandles.filterArguments(ADD, 1, NEG, NEG));
        row("filter-maxpos", () -> MethodHandles.filterArguments(ADD, Integer.MAX_VALUE, NEG));
        row("filter-negpos", () -> MethodHandles.filterArguments(ADD, -1, NEG));
        row("fold-maxpos", () -> MethodHandles.foldArguments(ADD, Integer.MAX_VALUE, DBL));
        row("fold-negpos", () -> MethodHandles.foldArguments(ADD, -1, DBL));
        row("caller-sensitive-bound", Mh21Rows::callerSensitive);
        row("varargs-insert", Mh21Rows::varargsInsert);
        row("varargs-insert-invoke", Mh21Rows::varargsInsertInvoke);
        row("astype-over-bound", Mh21Rows::asTypeOverBound);
        fact("DONE", "mh21");
    }
}
