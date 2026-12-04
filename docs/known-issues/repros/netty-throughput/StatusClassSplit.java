import io.netty.handler.codec.http.HttpStatusClass;
import static org.junit.jupiter.api.Assertions.assertEquals;

/** Splits the loop: valueOf alone, assertEquals alone, Object.equals on the enum alone. */
public class StatusClassSplit {
    static int sink;
    public static void main(String[] a) {
        long n = Long.parseLong(a[0]);
        Object u = HttpStatusClass.UNKNOWN;
        for (String m : new String[] {"valueOf", "assertEquals", "equals"}) {
            long t0 = System.nanoTime();
            for (int code = Integer.MIN_VALUE; code < Integer.MIN_VALUE + n; code++) {
                switch (m) {
                    case "valueOf" -> sink += HttpStatusClass.valueOf(code).ordinal();
                    case "assertEquals" -> assertEquals(u, HttpStatusClass.UNKNOWN);
                    default -> sink += u.equals(HttpStatusClass.UNKNOWN) ? 1 : 0;
                }
            }
            System.out.printf("%s %.1f ns/iter%n", m, (System.nanoTime() - t0) / (double) n);
        }
    }
}
