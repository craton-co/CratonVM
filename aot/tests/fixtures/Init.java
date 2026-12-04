// Build-time class initialization: which initializers may run while the
// image is built, and that the result is indistinguishable from HotSpot's
// lazy initialization, including state mutated before a trigger and
// references from build-time objects to run-time objects across collections.
public class Init {
    static int[] primes = {2, 3, 5, 7};

    static final class Node {
        final int v;
        Node next;

        Node(int v, Node next) {
            this.v = v;
            this.next = next;
        }
    }

    // Pure: builds arrays, strings and its own counter.
    static final class Table {
        static final int[] SQUARES = new int[16];
        static final String NAME;
        static int counter;

        static {
            for (int i = 0; i < SQUARES.length; i++) {
                SQUARES[i] = i * i;
            }
            NAME = "table" + SQUARES.length;
            counter = 3;
        }
    }

    // Pure: an object graph.
    static final class Chain {
        static final Node HEAD;
        static final String LIT = "lit";

        static {
            Node n = null;
            for (int i = 5; i > 0; i--) {
                n = new Node(i, n);
            }
            HEAD = n;
        }
    }

    // Reads only another class's final static: still pure.
    static final class Derived {
        static final String LABEL = Table.NAME + "!";
    }

    // Prints: must run at its trigger, after "before noisy".
    static final class Noisy {
        static final int X;

        static {
            System.out.println("Noisy init");
            X = 42;
        }
    }

    // Reads another class's mutable static: must see main's write.
    static final class Reader {
        static final int SEEN = Table.counter;
    }

    // Reads another class's array contents: must see main's write.
    static final class Sum {
        static final int TOTAL;

        static {
            int s = 0;
            for (int v : Table.SQUARES) {
                s += v;
            }
            TOTAL = s;
        }
    }

    public static void main(String[] args) {
        System.out.println("main " + primes[3]);
        Table.counter = 7;
        Table.SQUARES[1] = 100;
        System.out.println("reader " + Reader.SEEN + " sum " + Sum.TOTAL);
        System.out.println(Table.NAME + " " + Table.SQUARES[5] + " " + Derived.LABEL);
        System.out.println("before noisy");
        System.out.println("noisy " + Noisy.X + " " + Noisy.X);
        int sum = 0;
        for (Node n = Chain.HEAD; n != null; n = n.next) {
            sum += n.v;
        }
        System.out.println("chain " + sum);
        // Build-time objects pointing at run-time ones, through many collections.
        Node tail = Chain.HEAD.next.next.next.next;
        for (int i = 0; i < 300000; i++) {
            tail.next = new Node(i, i % 3 == 0 ? null : tail.next);
        }
        int len = 0;
        long vs = 0;
        for (Node n = Chain.HEAD; n != null; n = n.next) {
            len++;
            vs += n.v;
        }
        System.out.println("grown " + len + " " + vs);
        System.out.println("identity " + (Chain.LIT == "lit") + " " + (Table.NAME == "table16"));
    }
}
