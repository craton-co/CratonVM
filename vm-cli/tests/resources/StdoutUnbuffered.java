// A `print` with no newline reaches fd 1 before a later stderr line, as on
// HotSpot, where System.out is an autoflush PrintStream over an unbuffered
// FileOutputStream.
public class StdoutUnbuffered {
    public static void main(String[] args) {
        System.out.print("...");
        System.err.println("E1");
        System.out.println("END");
    }
}
