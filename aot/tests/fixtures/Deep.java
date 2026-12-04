// Unbounded recursion throws a catchable StackOverflowError, the program
// recovers and overflows again, and a printed trace stops at HotSpot's
// MaxJavaStackTraceDepth (1024 frames).
public class Deep {
    static int depth;

    static void down() { depth++; down(); }

    public static void main(String[] args) {
        for (int round = 0; round < 3; round++) {
            depth = 0;
            try {
                down();
            } catch (StackOverflowError e) {
                System.out.println("round " + round + ": " + e.toString() + " deep=" + (depth > 10000));
            }
        }
        try {
            down();
        } catch (StackOverflowError e) {
            e.printStackTrace();
        }
        System.out.println("recovered");
    }
}
