import io.netty.buffer.ByteBuf;
import io.netty.buffer.UnpooledByteBufAllocator;
import java.security.MessageDigest;

/** testHugeDecompress's input loop, split: ByteBuf.writeByte alone, SHA-256 update(byte) alone. */
public class HugeFill {
    static final int MB = 1024 * 1024;

    public static void main(String[] a) throws Exception {
        int mb = Integer.parseInt(a[0]);
        long t0 = System.nanoTime();
        for (int i = 0; i < mb; i++) {
            ByteBuf in = UnpooledByteBufAllocator.DEFAULT.buffer(MB);
            for (int j = 0; j < MB; j++) {
                in.writeByte((byte) (i + (j & 0xA0)));
            }
            in.release();
        }
        report("writeByte", t0, mb);
        MessageDigest digest = MessageDigest.getInstance("SHA-256");
        t0 = System.nanoTime();
        for (int i = 0; i < mb; i++) {
            for (int j = 0; j < MB; j++) {
                digest.update((byte) (i + (j & 0xA0)));
            }
        }
        report("digest.update(byte)", t0, mb);
        byte[] chunk = new byte[MB];
        t0 = System.nanoTime();
        for (int i = 0; i < mb; i++) {
            digest.update(chunk);
        }
        report("digest.update(byte[1M])", t0, mb);
    }

    static void report(String what, long t0, int mb) {
        System.out.printf("%s %.2f ns/byte%n", what, (System.nanoTime() - t0) / (mb * (double) MB));
    }
}
