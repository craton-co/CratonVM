// Real java.base bytecode compiled into the image: Math, Integer, Long,
// Objects, Arrays and System.arraycopy, against HotSpot. Every JDK method
// here stays clear of string building (which needs the real String).
import java.util.Arrays;
import java.util.Objects;

public class Jdk {
    static void show(int[] a) {
        String s = "";
        for (int v : a) {
            s = s + v + " ";
        }
        System.out.println(s);
    }

    public static void main(String[] args) {
        System.out.println(Math.max(3, 7) + " " + Math.min(-2L, 5L) + " " + Math.abs(-9)
                + " " + Math.floorMod(-7, 3) + " " + Math.floorDiv(-7, 2));
        System.out.println(Integer.bitCount(255) + " " + Integer.reverse(1) + " "
                + Integer.highestOneBit(100) + " " + Integer.numberOfLeadingZeros(1) + " "
                + Integer.compare(3, 9) + " " + Integer.signum(-4) + " " + Integer.rotateLeft(1, 33));
        System.out.println(Long.numberOfTrailingZeros(64L) + " " + Long.bitCount(-1L) + " "
                + Long.reverseBytes(1L) + " " + Long.compareUnsigned(-1L, 1L));
        int[] a = {5, 3, 9, 1};
        int[] b = Arrays.copyOf(a, 6);
        show(b);
        Arrays.fill(b, 7);
        System.arraycopy(a, 0, b, 1, 4);
        System.arraycopy(b, 0, b, 1, 3);
        show(b);
        try {
            Objects.requireNonNull(null, "must not be null");
        } catch (NullPointerException e) {
            System.out.println("npe: " + e.getMessage());
        }
        try {
            System.arraycopy(a, 2, b, 0, 5);
        } catch (ArrayIndexOutOfBoundsException e) {
            System.out.println(e.getMessage());
        }
        try {
            System.arraycopy(a, -1, b, 0, 1);
        } catch (ArrayIndexOutOfBoundsException e) {
            System.out.println(e.getMessage());
        }
        try {
            System.arraycopy(a, 0, b, 0, -1);
        } catch (ArrayIndexOutOfBoundsException e) {
            System.out.println(e.getMessage());
        }
        try {
            System.arraycopy(a, 0, new long[4], 0, 1);
        } catch (ArrayStoreException e) {
            System.out.println(e.getMessage());
        }
        try {
            System.arraycopy(new Object[1], 0, new boolean[1], 0, 1);
        } catch (ArrayStoreException e) {
            System.out.println(e.getMessage());
        }
        Runnable r = () -> System.out.println("a java.base interface");
        r.run();
        Objects.requireNonNull(null);
    }
}
