import java.net.URI;
import java.nio.file.*;
import java.util.Map;

/**
 * Watch registration on a `Path` / `FileSystem` that is NOT the default
 * provider's runs that object's own code, as on HotSpot.
 *
 * The watch natives were registered on the interfaces `java/nio/file/Path`
 * and `java/nio/file/FileSystem`, so on Windows they answered for every
 * implementation: Spring Boot's `NestedPath.register` (which throws
 * `UnsupportedOperationException`) reached the default provider's watch
 * service instead (`NestedPathTests.registerThrowsException`).
 */
public class ForeignPathWatch {
    public static void main(String[] args) throws Exception {
        WatchService ws = FileSystems.getDefault().newWatchService();
        ws.close(); // a closed service makes a wrongly-routed register visible

        Path user = new UserPath();
        row("user register(2)", () -> user.register(ws, StandardWatchEventKinds.ENTRY_CREATE));
        row("user register(3)", () -> user.register(ws, new WatchEvent.Kind<?>[] { StandardWatchEventKinds.ENTRY_CREATE }));

        Path zip = Files.createTempFile("fpw", ".zip");
        Files.delete(zip);
        try (FileSystem zfs = FileSystems.newFileSystem(URI.create("jar:" + zip.toUri()), Map.of("create", "true"))) {
            Path inZip = zfs.getPath("/");
            row("zipfs register(2)", () -> inZip.register(ws, StandardWatchEventKinds.ENTRY_CREATE));
            row("zipfs newWatchService", () -> zfs.newWatchService());
        } finally {
            Files.deleteIfExists(zip);
        }
        row("default register(2)", () -> zip.getParent().register(ws, StandardWatchEventKinds.ENTRY_CREATE));
    }

    /** Overrides only the 3-arg `register`, like `NestedPath`: the 2-arg one is `Path`'s default. */
    static final class UserPath implements Path {
        public WatchKey register(WatchService w, WatchEvent.Kind<?>[] k, WatchEvent.Modifier... m) {
            throw new UnsupportedOperationException("user register");
        }
        public FileSystem getFileSystem() { throw new UnsupportedOperationException(); }
        public boolean isAbsolute() { return false; }
        public Path getRoot() { return null; }
        public Path getFileName() { return this; }
        public Path getParent() { return null; }
        public int getNameCount() { return 1; }
        public Path getName(int i) { return this; }
        public Path subpath(int b, int e) { return this; }
        public boolean startsWith(Path o) { return o == this; }
        public boolean endsWith(Path o) { return o == this; }
        public Path normalize() { return this; }
        public Path resolve(Path o) { return o; }
        public Path relativize(Path o) { return o; }
        public URI toUri() { throw new UnsupportedOperationException(); }
        public Path toAbsolutePath() { return this; }
        public Path toRealPath(LinkOption... o) { return this; }
        public int compareTo(Path o) { return o == this ? 0 : 1; }
        public String toString() { return "userPath"; }
    }

    interface Call { Object run() throws Exception; }

    static void row(String label, Call c) {
        try {
            System.out.println(label + ": returned " + (c.run() == null ? "null" : "a value"));
        } catch (Exception e) {
            System.out.println(label + ": " + e.getClass().getName() + (e.getMessage() == null ? "" : ": " + e.getMessage()));
        }
    }
}
