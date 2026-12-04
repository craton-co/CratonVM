import io.netty.buffer.ByteBuf;
import io.netty.buffer.Unpooled;
import io.netty.handler.codec.compression.Snappy;

/** Netty's pure-Java Snappy over 1 MiB chunks of zeros and of testHugeDecompress's pattern. */
public class SnappyRate {
    public static void main(String[] a) {
        int mb = Integer.parseInt(a[0]);
        byte[] pattern = new byte[1 << 20];
        for (int j = 0; j < pattern.length; j++) pattern[j] = (byte) (7 + (j & 0xA0));
        for (byte[] src : new byte[][] {new byte[1 << 20], pattern}) {
            Snappy snappy = new Snappy();
            ByteBuf in = Unpooled.wrappedBuffer(src);
            ByteBuf enc = Unpooled.buffer(2 << 20), dec = Unpooled.buffer(2 << 20);
            long te = 0, td = 0;
            for (int i = 0; i < mb; i++) {
                in.readerIndex(0); enc.clear(); dec.clear(); snappy.reset();
                long t0 = System.nanoTime();
                snappy.encode(in, enc, src.length);
                long t1 = System.nanoTime();
                snappy.decode(enc, dec);
                te += t1 - t0; td += System.nanoTime() - t1;
            }
            System.out.printf("%s encode %.2f ns/byte decode %.2f ns/byte%n", src == pattern ? "pattern" : "zeros",
                    te / (mb * 1048576.0), td / (mb * 1048576.0));
        }
    }
}
