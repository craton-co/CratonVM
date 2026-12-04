import io.netty.handler.codec.http.HttpStatusClass;
import static org.junit.jupiter.api.Assertions.assertEquals;

/** The second loop of HttpResponseStatusTest.testHttpStatusClassValueOf, over the first n codes. */
public class StatusClassLoop {
    public static void main(String[] a) {
        long n = Long.parseLong(a[0]);
        long t0 = System.nanoTime();
        for (int code = Integer.MIN_VALUE; code < Integer.MIN_VALUE + n; code++) {
            assertEquals(HttpStatusClass.UNKNOWN, HttpStatusClass.valueOf(code));
        }
        System.out.printf("n=%d %.1f ns/iter%n", n, (System.nanoTime() - t0) / (double) n);
    }
}
