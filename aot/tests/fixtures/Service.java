// What a long-running service needs of its process: waiting and waking,
// files that are where and as they say, errors it survives, shutdown hooks.
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.RandomAccessFile;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;

public class Service {
    public static void main(String[] args) throws Exception {
        if (args.length == 0) {
            joins();
            notifies();
            canonicalPaths();
            synchronousFiles();
            interns();
            hugeArrays();
        } else if (args[0].equals("files")) {
            files();
        } else if (args[0].equals("heap")) {
            heap();
        } else {
            Runtime.getRuntime().addShutdownHook(new Thread(() -> System.out.println("hook ran")));
            System.out.println("ready");
            Thread.sleep(60_000);
        }
    }

    static void joins() throws Exception {
        for (long millis : new long[] {Long.MAX_VALUE, 60_000, 0}) {
            Thread t = new Thread(() -> pause(200));
            t.start();
            t.join(millis);
            System.out.println("join " + millis + " alive " + t.isAlive());
        }
        Thread slow = new Thread(() -> pause(60_000));
        slow.setDaemon(true);
        slow.start();
        slow.join(50);
        System.out.println("join 50 alive " + slow.isAlive());
    }

    static void pause(long millis) {
        try {
            Thread.sleep(millis);
        } catch (InterruptedException e) {
            System.out.println(e);
        }
    }

    /** A thread notified and interrupted at once was notified: no wake-up is lost. */
    static void notifies() throws Exception {
        Object lock = new Object();
        for (boolean notify : new boolean[] {true, false}) {
            Thread t = new Thread(() -> {
                synchronized (lock) {
                    try {
                        lock.wait();
                        System.out.println("notified, interrupted " + Thread.interrupted());
                    } catch (InterruptedException e) {
                        System.out.println("only interrupted " + Thread.interrupted());
                    }
                }
            });
            t.start();
            while (t.getState() != Thread.State.WAITING) {
                Thread.sleep(1);
            }
            synchronized (lock) {
                if (notify) {
                    lock.notify();
                }
                t.interrupt();
            }
            t.join();
        }
    }

    static void canonicalPaths() throws IOException {
        File dir = Files.createTempDirectory("service").toFile().getCanonicalFile();
        File target = new File(dir, "target");
        File sub = new File(target, "sub");
        sub.mkdirs();
        File file = new File(sub, "file");
        file.createNewFile();
        Path link = Files.createSymbolicLink(new File(dir, "link").toPath(), sub.toPath());
        Path broken = Files.createSymbolicLink(new File(dir, "broken").toPath(), Path.of("nowhere"));
        String[] names = {"link/file", "link/../x", "link/none/../y", "./target//sub/.", "broken/z", "none/.."};
        for (String name : names) {
            String path = new File(dir, name).getCanonicalPath();
            System.out.println(name + " -> " + path.substring(dir.getPath().length()));
        }
        System.out.println(new File("/..").getCanonicalPath());
        for (File f : new File[] {file, sub, target, link.toFile(), broken.toFile(), dir}) {
            f.delete();
        }
    }

    static void synchronousFiles() throws IOException {
        for (String mode : new String[] {"r", "rw", "rwd", "rws"}) {
            File f = File.createTempFile("service", ".data");
            try (RandomAccessFile open = new RandomAccessFile(f, mode)) {
                for (String fd : new File("/proc/self/fd").list()) {
                    Path link = Path.of("/proc/self/fd", fd);
                    if (Files.isSymbolicLink(link) && Files.readSymbolicLink(link).equals(f.toPath())) {
                        String info = Files.readString(Path.of("/proc/self/fdinfo", fd));
                        String flags = info.substring(info.indexOf("flags:") + 6, info.indexOf("mnt_id")).trim();
                        // Access mode, O_DSYNC and O_SYNC.
                        System.out.println(mode + " " + Integer.toOctalString(Integer.parseInt(flags, 8) & 04010003));
                    }
                }
            }
            f.delete();
        }
    }

    static void interns() {
        String s = new StringBuilder("not a ").append("constant").toString();
        System.out.println("itself " + (s.intern() == s));
        System.gc();
        System.out.println("same " + ("not a " + "constant".substring(0)).intern().equals(s)
                + " " + (new StringBuilder("not a con").append("stant").toString().intern() == s));
        System.out.println("constant " + (new StringBuilder("jo").append("ins").toString().intern() == "joins"));
    }

    static void hugeArrays() {
        try {
            System.out.println(new long[64][Integer.MAX_VALUE - 8].length);
        } catch (OutOfMemoryError e) {
            System.out.println(e + " in " + e.getStackTrace()[0].getMethodName());
        }
        try {
            System.out.println(new long[Integer.MAX_VALUE - 8][Integer.MAX_VALUE - 8][9].length);
        } catch (OutOfMemoryError e) {
            System.out.println(e);
        }
    }

    /** More files than the soft limit the process starts with. */
    static void files() throws IOException {
        List<InputStream> open = new ArrayList<>();
        while (open.size() < 1000) {
            open.add(new FileInputStream("/dev/null"));
        }
        System.out.println("opened " + open.size());
    }

    /** Run with -Xmx64m. */
    static void heap() throws Exception {
        long max = Runtime.getRuntime().maxMemory() >> 20;
        System.out.println("max " + (max > 50 && max <= 64));
        // Every way to allocate, until nothing fits, with other threads doing the same.
        Thread[] threads = new Thread[4];
        int[] caught = new int[threads.length];
        for (int i = 0; i < threads.length; i++) {
            int me = i;
            threads[i] = new Thread(() -> {
                for (int round = 0; round < 5; round++) {
                    List<Object> keep = new ArrayList<>();
                    try {
                        while (true) {
                            keep.add(new byte[20_000]);
                            keep.add("n" + keep.size() + me);
                            keep.add(new int[10][100]);
                            keep.add(new long[100].clone());
                        }
                    } catch (OutOfMemoryError e) {
                        keep = null;
                        caught[me]++;
                    }
                }
            });
            threads[i].start();
        }
        for (Thread t : threads) {
            t.join();
        }
        System.out.println("caught " + java.util.Arrays.toString(caught));
        long length = 0;
        for (int i = 0; i < 3_000_000; i++) {
            length += ("a name a client chose " + i).intern().length();
        }
        String status = Files.readString(Path.of("/proc/self/status"));
        String rss = status.substring(status.indexOf("VmRSS:") + 6, status.indexOf("kB", status.indexOf("VmRSS:"))).trim();
        System.out.println(length + " interned, small " + (Long.parseLong(rss) < 400_000));
    }
}
