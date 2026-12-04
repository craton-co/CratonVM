// Every kind of root the native image collector must find and update:
// locals, operand-stack values held across allocating calls, statics,
// array elements, lambda captures, heap strings, and cycles.
public class GcStress {
    static Node keep;
    static Node[] ring = new Node[64];

    interface Grow {
        Node apply(Node n, int v);
    }

    static final class Node {
        Node left, right;
        long value;
        String label;

        Node(Node left, Node right, long value) {
            this.left = left;
            this.right = right;
            this.value = value;
            this.label = "n" + value;
        }
    }

    static final class Page implements Cloneable {
        int[] data;

        Page(int v) {
            data = new int[] {v, v};
        }

        Page copy() throws CloneNotSupportedException {
            return (Page) clone();
        }
    }

    static Node build(int depth, long v) {
        if (depth == 0) {
            return new Node(null, null, v);
        }
        // The new Node and the left subtree sit on the operand stack while
        // the right subtree allocates.
        return new Node(build(depth - 1, 2 * v), build(depth - 1, 2 * v + 1), v);
    }

    static long check(Node n) {
        return n.left == null ? n.value : n.value + check(n.left) + check(n.right);
    }

    public static void main(String[] args) throws Exception {
        Node anchor = build(12, 1);
        long anchorCheck = check(anchor);
        keep = build(6, 3);
        String trail = "start";
        Node[] window = new Node[100];
        for (int i = 0; i < 3000; i++) {
            Node t = build(8, i);
            window[i % 100] = t;
            ring[i % 64] = new Node(t, ring[(i + 63) % 64], i);
            if (i % 500 == 0) {
                trail = trail + "|" + i;
            }
        }
        long total = 0;
        for (Node n : window) {
            total += check(n);
        }
        long ringTotal = 0;
        for (Node n : ring) {
            ringTotal += n.value + check(n.left);
        }
        // A cycle through two nodes, kept only by a static.
        Node a = new Node(null, null, 5);
        Node b = new Node(a, a, 6);
        a.left = b;
        a.right = b;
        keep.left = a;
        a = null;
        b = null;
        Node captured = anchor;
        Grow grow = (n, v) -> new Node(n, captured, v);
        Node chain = null;
        for (int i = 0; i < 200000; i++) {
            chain = grow.apply(i % 1000 == 0 ? null : chain, i);
        }
        int depth = 0;
        for (Node n = chain; n != null; n = n.left) {
            depth++;
        }
        // Clones whose own allocation collects must hold the moved array.
        Page[] pages = new Page[5000];
        for (int i = 0; i < 5000000; i++) {
            Page old = pages[i % 5000];
            pages[i % 5000] = (old == null ? new Page(i) : old.copy());
            if (i % 50000 == 0) {
                pages[i % 5000] = new Page(i);
            }
        }
        long clones = 0;
        for (Page p : pages) {
            clones += p.data[0] + p.data[1];
        }
        System.out.println("clones " + clones);
        System.out.println("anchor " + anchorCheck + " " + check(anchor) + " " + anchor.label);
        System.out.println("window " + total + " ring " + ringTotal);
        System.out.println("trail " + trail);
        System.out.println("cycle " + keep.left.left.value + " " + keep.left.left.left.value
                + " " + (keep.left.right.right == keep.left));
        System.out.println("chain " + depth + " " + chain.value + " "
                + (chain.right == anchor) + " " + chain.label);
        System.out.println("keep " + check(keep.right) + " " + window[7].label + " " + window[7].left.label);
    }
}
