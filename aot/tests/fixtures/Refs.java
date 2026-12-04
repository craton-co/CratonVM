import java.io.File;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.lang.ref.Cleaner;
import java.lang.ref.PhantomReference;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.SoftReference;
import java.lang.ref.WeakReference;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.List;
import java.util.WeakHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** Weak and phantom references, queues, cleaners and what they release. */
public class Refs {
    static WeakReference<Object> early = new WeakReference<>(new Object());

    static Object make(int i) {
        return new int[] {i};
    }

    static boolean gone(Reference<?> r) throws InterruptedException {
        for (int i = 0; i < 100 && !r.refersTo(null); i++) {
            System.gc();
            Thread.sleep(5);
        }
        return r.refersTo(null);
    }

    static void drop(List<WeakReference<Object>> refs, ReferenceQueue<Object> queue) {
        for (int i = 0; i < 1000; i++) {
            refs.add(new WeakReference<>(make(i), queue));
        }
    }

    public static void main(String[] args) throws Exception {
        Object kept = make(1);
        WeakReference<Object> strong = new WeakReference<>(kept);
        SoftReference<Object> soft = new SoftReference<>(make(2));
        ReferenceQueue<Object> queue = new ReferenceQueue<>();
        List<WeakReference<Object>> refs = new ArrayList<>();
        drop(refs, queue);
        System.out.println(gone(refs.get(999)) + " " + (strong.get() == kept) + " " + (soft.get() != null) + " "
                + gone(early));
        int queued = 0;
        while (queued < refs.size() && queue.remove(5000) != null) {
            queued++;
        }
        System.out.println(queued + " " + queue.poll());

        WeakHashMap<Object, String> map = new WeakHashMap<>();
        for (int i = 0; i < 100; i++) {
            map.put(make(i), "v" + i);
        }
        map.put(kept, "kept");
        for (int i = 0; i < 100 && map.size() > 1; i++) {
            System.gc();
            Thread.sleep(5);
        }
        System.out.println(map.size() + " " + map.get(kept));

        PhantomReference<Object> phantom = new PhantomReference<>(make(3), queue);
        for (int i = 0; i < 20; i++) {
            System.gc();
        }
        System.out.println((queue.remove(5000) == phantom) + " " + phantom.get());

        CountDownLatch cleaned = new CountDownLatch(10);
        Cleaner cleaner = Cleaner.create();
        for (int i = 0; i < 10; i++) {
            cleaner.register(make(i), cleaned::countDown);
        }
        Cleaner.Cleanable now = cleaner.register(kept, () -> System.out.println("cleaned once"));
        now.clean();
        now.clean();
        for (int i = 0; i < 100 && cleaned.getCount() > 0; i++) {
            System.gc();
            cleaned.await(20, TimeUnit.MILLISECONDS);
        }
        System.out.println(cleaned.getCount() + " left");

        // Direct memory and open files are released with their objects.
        long sum = 0;
        for (int i = 0; i < 3000; i++) {
            ByteBuffer b = ByteBuffer.allocateDirect(1 << 20);
            b.put(i & 1023, (byte) 1);
            sum += b.get(i & 1023);
            if (i % 200 == 0) {
                System.gc();
            }
        }
        System.out.println(sum);
        File f = File.createTempFile("native-image-refs", null);
        new FileOutputStream(f).write(7);
        for (int i = 0; i < 3000; i++) {
            sum += new FileInputStream(f).read();
            if (i % 200 == 0) {
                System.gc();
                Thread.sleep(2);
            }
        }
        System.out.println(sum + " " + f.delete());
        Reference.reachabilityFence(kept);
    }
}
