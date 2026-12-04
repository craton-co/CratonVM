// Exceptions in a native image: throw and catch across frames, finally,
// rethrow, catch order, runtime exceptions as catchable objects, failed
// class initialization, causes, and HotSpot's uncaught-exception report.
public class Exc {
    static final class Oops extends RuntimeException {
        final int code;

        Oops(String message, int code) {
            super(message);
            this.code = code;
        }
    }

    static final class Checked extends Exception {
        Checked(String message, Throwable cause) {
            super(message, cause);
        }
    }

    static final class Bad {
        static final int VALUE = compute();

        static int compute() {
            int[] a = new int[1];
            return a[2];
        }
    }

    static final class Box {
        Box next;
        int v;
    }

    static int depth(int n) {
        if (n == 0) {
            throw new Oops("bottom", 7);
        }
        return depth(n - 1) + 1;
    }

    static String finallyOrder(boolean fail) {
        String trace = "";
        try {
            trace = trace + "try ";
            if (fail) {
                throw new IllegalStateException("inner");
            }
            trace = trace + "done ";
        } catch (IllegalStateException e) {
            trace = trace + "catch(" + e.getMessage() + ") ";
        } finally {
            trace = trace + "finally";
        }
        return trace;
    }

    static int returnsFromFinally() {
        int x = 1;
        try {
            x = 2;
            throw new Oops("lost", 0);
        } finally {
            x = x * 10;
        }
    }

    static void rethrow() throws Checked {
        try {
            depth(3);
        } catch (Oops e) {
            throw new Checked("wrapped", e);
        }
    }

    static String kind(Throwable t) {
        try {
            throw t;
        } catch (ArithmeticException e) {
            return "arith";
        } catch (IndexOutOfBoundsException e) {
            return "index";
        } catch (RuntimeException e) {
            return "runtime";
        } catch (Error e) {
            return "error";
        } catch (Throwable e) {
            return "throwable";
        }
    }

    public static void main(String[] args) {
        try {
            depth(5);
        } catch (Oops e) {
            System.out.println("caught " + e.getMessage() + " code " + e.code);
        }
        System.out.println(finallyOrder(false));
        System.out.println(finallyOrder(true));
        try {
            returnsFromFinally();
        } catch (Oops e) {
            System.out.println("finally rethrew " + e.getMessage());
        }

        Box box = null;
        int[] small = new int[2];
        int zero = args.length;
        Object s = "str";
        try {
            System.out.println(box.v);
        } catch (NullPointerException e) {
            System.out.println("npe: " + e.getMessage());
        }
        try {
            small[5] = 1;
        } catch (ArrayIndexOutOfBoundsException e) {
            System.out.println("aioobe: " + e.getMessage());
        }
        try {
            System.out.println(10 / zero);
        } catch (ArithmeticException e) {
            System.out.println("arith: " + e.toString());
        }
        try {
            Box b = (Box) s;
            System.out.println(b.v);
        } catch (ClassCastException e) {
            System.out.println("cce: " + e.getMessage());
        }
        try {
            int[] neg = new int[zero - 3];
            System.out.println(neg.length);
        } catch (NegativeArraySizeException e) {
            System.out.println("negative: " + e.getMessage());
        }
        System.out.println(kind(new ArithmeticException()) + " " + kind(new ArrayIndexOutOfBoundsException(3))
                + " " + kind(new Oops("x", 1)) + " " + kind(new ExceptionInInitializerError())
                + " " + kind(new Exception()));

        // Locals and a live object graph survive collections inside a try.
        Box head = new Box();
        head.v = 1;
        try {
            for (int i = 0; i < 200000; i++) {
                Box b = new Box();
                b.v = i;
                b.next = head.next;
                if (i % 1000 == 0) {
                    head.next = b;
                }
            }
            throw new Oops("after churn", 3);
        } catch (Oops e) {
            int n = 0;
            for (Box b = head; b != null; b = b.next) {
                n++;
            }
            System.out.println("churn " + n + " " + head.next.v + " " + e.code);
        }

        try {
            System.out.println(Bad.VALUE);
        } catch (ExceptionInInitializerError e) {
            System.out.println("init failed: " + e.getCause().toString());
        }
        try {
            System.out.println(Bad.VALUE);
        } catch (NoClassDefFoundError e) {
            System.out.println("then: " + e.getMessage());
        }

        Box lock = new Box();
        try {
            synchronized (lock) {
                throw new Oops("in monitor", 2);
            }
        } catch (Oops e) {
            System.out.println("monitor released: " + e.getMessage());
        }

        Oops plain = new Oops("first", 1);
        try {
            plain.initCause(plain);
        } catch (IllegalArgumentException e) {
            System.out.println("self cause: " + e.getMessage());
        }
        Throwable chained = new IllegalStateException("outer").initCause(new Oops("root", 9));
        System.out.println("cause of " + chained.getMessage() + ": " + chained.getCause().getMessage());
        chained.printStackTrace();

        try {
            rethrow();
        } catch (Checked e) {
            System.out.println("checked " + e.getMessage() + " <- " + e.getCause().getMessage());
            e.printStackTrace();
        }
        System.out.println("now uncaught");
        new Exc().fail(2);
    }

    void fail(int n) {
        if (n > 0) {
            fail(n - 1);
            return;
        }
        try {
            rethrow();
        } catch (Checked e) {
            throw new IllegalStateException("gave up", e);
        }
    }
}
