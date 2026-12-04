// Allocation-heavy tree benchmark (benchmarks-game shape) for the native
// image collector. Depth is 14 plus the number of command-line arguments,
// since parsing an int needs java.base.
public class BinaryTrees {
    static final int MIN_DEPTH = 4;

    static final class TreeNode {
        final TreeNode left, right;

        TreeNode(TreeNode left, TreeNode right) {
            this.left = left;
            this.right = right;
        }

        int itemCheck() {
            return left == null ? 1 : 1 + left.itemCheck() + right.itemCheck();
        }
    }

    static TreeNode bottomUpTree(int depth) {
        return depth > 0
                ? new TreeNode(bottomUpTree(depth - 1), bottomUpTree(depth - 1))
                : new TreeNode(null, null);
    }

    public static void main(String[] args) {
        int maxDepth = 14 + args.length;
        int stretchDepth = maxDepth + 1;
        System.out.println("stretch tree of depth " + stretchDepth + "\t check: "
                + bottomUpTree(stretchDepth).itemCheck());
        TreeNode longLived = bottomUpTree(maxDepth);
        for (int depth = MIN_DEPTH; depth <= maxDepth; depth += 2) {
            int iterations = 1 << (maxDepth - depth + MIN_DEPTH);
            int check = 0;
            for (int i = 1; i <= iterations; i++) {
                check += bottomUpTree(depth).itemCheck();
            }
            System.out.println(iterations + "\t trees of depth " + depth + "\t check: " + check);
        }
        System.out.println("long lived tree of depth " + maxDepth + "\t check: "
                + longLived.itemCheck());
    }
}
