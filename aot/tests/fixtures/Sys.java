import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.FileNotFoundException;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.PrintStream;
import java.io.RandomAccessFile;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.DirectoryStream;
import java.nio.file.Files;
import java.nio.file.NoSuchFileException;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.security.MessageDigest;
import java.util.HexFormat;
import java.util.Scanner;
import java.util.ServiceLoader;
import java.util.TreeSet;
import java.util.concurrent.CompletableFuture;
import java.util.function.Supplier;

/** Files, streams, the environment, services, digests, hooks and exit. */
public class Sys {
    public static class Greeter implements Supplier<String> {
        public String get() {
            return "a service";
        }
    }

    static void streams() throws IOException {
        PrintStream out = System.out;
        ByteArrayOutputStream bytes = new ByteArrayOutputStream();
        System.setOut(new PrintStream(bytes, true, StandardCharsets.UTF_8));
        System.out.printf("%5d|%-6s|%08.3f|%x%n", 42, "ab", 3.14159, 255);
        System.out.append("naïve ").print('c');
        System.setOut(out);
        System.out.println(bytes.size() + " " + bytes.toString(StandardCharsets.UTF_8));
        System.setIn(new ByteArrayInputStream("first line\n2 words\n".getBytes()));
        BufferedReader in = new BufferedReader(new InputStreamReader(System.in));
        System.out.println(in.readLine() + ", " + in.readLine().split(" ").length + ", " + in.readLine());
        System.out.println(String.format("%,d %+.2e %s %b %c %%", 1234567, 12345.678, null, true, 'x'));
    }

    static void files(Path dir) throws IOException {
        File file = dir.resolve("a.txt").toFile();
        try (FileOutputStream f = new FileOutputStream(file)) {
            f.write("hello\nworld\n".getBytes());
        }
        try (FileOutputStream f = new FileOutputStream(file, true)) {
            f.write('!');
        }
        try (FileInputStream f = new FileInputStream(file)) {
            System.out.println(f.available() + " " + (char) f.read() + " " + f.skip(5) + " "
                    + new String(f.readAllBytes()));
        }
        try (RandomAccessFile f = new RandomAccessFile(file, "rw")) {
            f.seek(6);
            f.write('W');
            f.setLength(11);
            System.out.println(f.length() + " " + f.getFilePointer());
        }
        Path copy = dir.resolve("b.txt");
        Files.copy(file.toPath(), copy, StandardCopyOption.REPLACE_EXISTING);
        Files.writeString(dir.resolve("c.txt"), "über");
        System.out.println(Files.readAllLines(copy) + " " + Files.size(dir.resolve("c.txt")) + " "
                + Files.readString(dir.resolve("c.txt")).length() + " " + Files.isDirectory(dir));
        Files.move(copy, dir.resolve("d.txt"));
        Files.createDirectories(dir.resolve("x/y"));
        TreeSet<String> names = new TreeSet<>();
        try (DirectoryStream<Path> entries = Files.newDirectoryStream(dir)) {
            for (Path p : entries) {
                names.add(p.getFileName().toString());
            }
        }
        System.out.println(names + " " + dir.toFile().list().length + " " + file.lastModified() / 1_000_000_000_000L);
        try {
            new FileInputStream(dir + "/none");
        } catch (FileNotFoundException e) {
            System.out.println(e.getMessage().replace(dir.toString(), "DIR"));
        }
        try {
            Files.delete(copy);
        } catch (NoSuchFileException e) {
            System.out.println("gone: " + e.getMessage().replace(dir.toString(), "DIR"));
        }
        try (Scanner s = new Scanner("7 eight 9.5")) {
            System.out.println(s.nextInt() + s.next() + s.hasNextInt());
        }
        for (String n : new String[] {"a.txt", "c.txt", "d.txt", "x/y", "x", ""}) {
            Files.delete(dir.resolve(n));
        }
        System.out.println(Files.exists(dir));
    }

    public static void main(String[] args) throws Exception {
        streams();
        files(Files.createTempDirectory("native-image-sys"));
        System.out.println((System.getenv("PATH") != null) + " " + System.getenv("NO_SUCH_VARIABLE") + " "
                + System.getProperty("os.name") + " " + System.getProperty("user.dir").startsWith("/") + " "
                + System.setProperty("my.key", "v") + " " + System.getProperty("my.key") + " "
                + System.getProperty("none", "default"));
        for (Supplier<?> s : ServiceLoader.load(Supplier.class)) {
            System.out.println(s.get());
        }
        for (String a : new String[] {"MD5", "SHA-1", "SHA-256"}) {
            System.out.println(a + " " + HexFormat.of().formatHex(MessageDigest.getInstance(a).digest("abc".getBytes())));
        }
        ByteBuffer b = ByteBuffer.allocateDirect(64);
        b.putInt(7).putDouble(1.5).flip();
        System.out.println(b.getInt() + " " + b.getDouble() + " " + b.remaining());
        System.out.println(CompletableFuture.supplyAsync(() -> 6).thenCombine(CompletableFuture.supplyAsync(() -> 7),
                (x, y) -> x * y).get());
        StackTraceElement top = new Throwable().getStackTrace()[0];
        System.out.println(top.getClassName() + "." + top.getMethodName() + " " + top.getFileName());
        Runtime.getRuntime().addShutdownHook(new Thread(() -> System.out.println("hook")));
        System.err.println("to the error stream");
        System.exit(3);
    }
}
