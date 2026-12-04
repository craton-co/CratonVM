import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Collections;
import java.util.zip.Adler32;
import java.util.zip.CRC32;
import java.util.zip.DataFormatException;
import java.util.zip.Deflater;
import java.util.zip.GZIPInputStream;
import java.util.zip.GZIPOutputStream;
import java.util.zip.Inflater;
import java.util.zip.ZipEntry;
import java.util.zip.ZipFile;
import java.util.zip.ZipInputStream;
import java.util.zip.ZipOutputStream;

/** Checksums, deflate, gzip and zip files. */
public class Zips {
    static byte[] text(int n) {
        StringBuilder sb = new StringBuilder();
        for (int i = 0; sb.length() < n; i++) {
            sb.append("line ").append(i * 7919L % 1000).append(i % 3 == 0 ? " abc\n" : " xyz, ");
        }
        return sb.toString().getBytes(StandardCharsets.UTF_8);
    }

    static long crc(byte[] b) {
        CRC32 c = new CRC32();
        c.update(b);
        return c.getValue();
    }

    public static void main(String[] args) throws Exception {
        byte[] data = text(200_000);
        Adler32 adler = new Adler32();
        adler.update(data, 0, data.length);
        CRC32 direct = new CRC32();
        direct.update(ByteBuffer.allocateDirect(data.length).put(data).flip());
        System.out.println(crc(data) + " " + adler.getValue() + " " + direct.getValue());

        for (int level : new int[] {-1, 0, 1, 6, 9}) {
            Deflater d = new Deflater(level, level == 1);
            d.setInput(data);
            d.finish();
            byte[] out = new byte[data.length + 1000];
            int n = 0;
            while (!d.finished()) {
                n += d.deflate(out, n, Math.min(5000, out.length - n));
            }
            System.out.print(level + ": " + n + " " + crc(Arrays.copyOf(out, n)) + " " + d.getAdler() + " ");
            d.end();
            Inflater i = new Inflater(level == 1);
            i.setInput(ByteBuffer.allocateDirect(n).put(out, 0, n).flip());
            byte[] back = new byte[data.length];
            int m = 0;
            while (m < back.length) {
                m += i.inflate(back, m, Math.min(7000, back.length - m));
            }
            System.out.println(Arrays.equals(data, back) + " " + i.getBytesRead() + " " + i.getBytesWritten());
            i.end();
        }

        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        try (GZIPOutputStream gz = new GZIPOutputStream(bytes)) {
            gz.write(data);
        }
        System.out.println(bytes.size() + " " + crc(bytes.toByteArray()) + " " + Arrays.equals(data,
                new GZIPInputStream(new ByteArrayInputStream(bytes.toByteArray())).readAllBytes()));

        Deflater dictionary = new Deflater();
        dictionary.setDictionary("line abc xyz".getBytes());
        dictionary.setInput("line abc xyz line".getBytes());
        dictionary.finish();
        byte[] small = new byte[100];
        int length = dictionary.deflate(small);
        Inflater reader = new Inflater();
        reader.setInput(small, 0, length);
        byte[] plain = new byte[100];
        System.out.print(length + " " + reader.inflate(plain) + " " + reader.needsDictionary() + " ");
        reader.setDictionary("line abc xyz".getBytes());
        System.out.println(new String(plain, 0, reader.inflate(plain)));
        try {
            Inflater bad = new Inflater();
            bad.setInput("not deflated".getBytes());
            bad.inflate(plain);
        } catch (DataFormatException e) {
            System.out.println(e.getMessage());
        }

        Path file = Files.createTempFile("native-image-zips", ".zip");
        try (ZipOutputStream zip = new ZipOutputStream(Files.newOutputStream(file))) {
            zip.putNextEntry(new ZipEntry("dir/big.txt"));
            zip.write(data);
            ZipEntry stored = new ZipEntry("stored");
            stored.setMethod(ZipEntry.STORED);
            stored.setSize(3);
            stored.setCrc(crc("abc".getBytes()));
            zip.putNextEntry(stored);
            zip.write("abc".getBytes());
        }
        try (ZipFile zip = new ZipFile(file.toFile())) {
            for (ZipEntry e : Collections.list(zip.entries())) {
                System.out.println(e.getName() + " " + e.getSize() + " " + e.getCompressedSize() + " " + e.getCrc() + " "
                        + crc(zip.getInputStream(e).readAllBytes()));
            }
            System.out.println(zip.getEntry("none"));
        }
        try (ZipInputStream in = new ZipInputStream(Files.newInputStream(file))) {
            for (ZipEntry e; (e = in.getNextEntry()) != null; ) {
                System.out.println(e.getName() + " " + in.readAllBytes().length);
            }
        }
        Files.delete(file);
    }
}
