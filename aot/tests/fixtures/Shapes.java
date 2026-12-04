import java.util.function.IntBinaryOperator;
import java.util.function.IntUnaryOperator;
import java.util.function.IntFunction;
import java.util.function.Supplier;
import java.util.function.ToLongFunction;

public class Shapes {
    interface Shape {
        long area();
        default String describe() { return name() + " with area " + area(); }
        String name();
    }

    static abstract class Base implements Shape {
        static int created;
        static { System.out.println("Base initialized"); }
        final int id;
        Base() { id = ++created; }
        public String name() { return "shape#" + id; }
    }

    static class Rect extends Base {
        final int w, h;
        Rect(int w, int h) { this.w = w; this.h = h; }
        public long area() { return (long) w * h; }
        public String name() { return "rect " + w + "x" + h; }
    }

    static class Square extends Rect {
        static { System.out.println("Square initialized"); }
        Square(int s) { super(s, s); }
        public String name() { return "square(" + super.name() + ")"; }
    }

    static class Tri extends Base {
        final int b, h;
        Tri(int b, int h) { this.b = b; this.h = h; }
        public long area() { return (long) b * h / 2; }
    }

    static class Node {
        int value; Node next;
        Node(int value, Node next) { this.value = value; this.next = next; }
        Node(int value) { this(value, null); }
    }

    static int counter = 40;
    static final long BIG = 1L << 40;

    static int sum(Node n) {
        int s = 0;
        while (n != null) { s += n.value; n = n.next; }
        return s;
    }

    static String day(int d) {
        switch (d) {
            case 1: return "Mon";
            case 2: return "Tue";
            case 3: return "Wed";
            default: return "?";
        }
    }

    static int sparse(int k) {
        switch (k) {
            case -100: return 1;
            case 7: return 2;
            case 1000000: return 3;
            default: return 0;
        }
    }

    static int apply(IntBinaryOperator op, int a, int b) { return op.applyAsInt(a, b); }

    static int twice(IntUnaryOperator f, int x) { return f.applyAsInt(f.applyAsInt(x)); }

    static int triple(int x) { return 3 * x; }

    public static void main(String[] args) {
        System.out.println("start");
        Shape[] shapes = { new Rect(3, 4), new Square(5), new Tri(6, 7), new Rect(10, 20) };
        long total = 0;
        for (Shape s : shapes) {
            System.out.println(s.describe());
            total += s.area();
        }
        System.out.println("total " + total + ", created " + Base.created);
        int rects = 0;
        for (int i = 0; i < shapes.length; i++) {
            if (shapes[i] instanceof Rect) rects++;
        }
        Object o = shapes[1];
        Rect r = (Rect) o;
        System.out.println("rects=" + rects + " square side " + r.w + " isTri=" + (o instanceof Tri));
        Node list = null;
        for (int i = 1; i <= 10; i++) list = new Node(i * i, list);
        System.out.println("sum of squares " + sum(list));
        int[] fib = new int[20];
        fib[0] = 0; fib[1] = 1;
        for (int i = 2; i < fib.length; i++) fib[i] = fib[i - 1] + fib[i - 2];
        System.out.println("fib[19]=" + fib[19]);
        long[] big = new long[3];
        big[2] = BIG + counter;
        char[] cs = new char[] { 'J', 'a', 'v', 'a' };
        byte[] bs = { (byte) 200, 100 };
        short[] ss = { (short) 70000 };
        boolean[] flags = new boolean[2];
        flags[1] = true;
        System.out.println(big[2] + " " + cs[0] + cs[3] + " " + bs[0] + " " + ss[0] + " " + flags[1] + " " + flags[0]);
        for (int d = 0; d <= 4; d++) System.out.print(day(d) + (d < 4 ? "," : "\n"));
        System.out.println(sparse(-100) + sparse(7) + sparse(1000000) + sparse(5));
        int base = 10;
        System.out.println(apply((a, b) -> a * b + base, 6, 7));
        IntFunction<Node> mk = Node::new;
        System.out.println(mk.apply(7).value);
        ToLongFunction<Shape> areaOf = Shape::area;
        System.out.println(areaOf.applyAsLong(shapes[2]));
        System.out.println(twice(Shapes::triple, 2));
        IntUnaryOperator inc = x -> x + counter;
        System.out.println(twice(inc, 1));
        Supplier<Node> maker = () -> new Node(99, null);
        System.out.println(maker.get().value);
        String s = null;
        char c = 'x';
        System.out.println("null=" + s + " char=" + c + " long=" + Long.MIN_VALUE + " neg=" + (-counter));
        counter += 2;
        System.out.println("counter " + counter);
        String[] words = new String[2];
        words[0] = "alpha";
        System.out.println(words[0] + "/" + words[1] + " args=" + args.length);
    }
}
