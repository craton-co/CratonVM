// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package sun.nio.ch;

import java.io.FileDescriptor;
import java.io.IOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.locks.LockSupport;
import java.util.function.BooleanSupplier;
import jdk.internal.misc.CvmSys;
import jdk.internal.misc.Unsafe;

// Native images: the natives of Net, IOUtil, EPoll, EventFD, NativeThread and
// the dispatchers (aot/src/classlib.rs, NATIVES), and Poller's poll for
// virtual threads.
//
// shortcut: IPv4 only, no multicast; add sockaddr_in6 when a program needs it.
final class CvmNet {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final int O_NONBLOCK = 0x800;

    private CvmNet() {
    }

    // ---------------------------------------------------------------- Net

    static boolean isIPv6Available0() {
        return false;
    }

    static boolean isReusePortAvailable0() {
        return true;
    }

    static int isExclusiveBindAvailable() {
        return -1;
    }

    static boolean shouldShutdownWriteBeforeClose0() {
        return false;
    }

    static boolean shouldSetBothIPv4AndIPv6Options0() {
        return false;
    }

    static boolean canIPv6SocketJoinIPv4Group0() {
        return false;
    }

    static boolean canJoin6WithIPv4Group0() {
        return false;
    }

    static boolean canUseIPv6OptionsWithIPv4LocalAddress0() {
        return false;
    }

    static short pollinValue() {
        return 1;
    }

    static short polloutValue() {
        return 4;
    }

    static short pollerrValue() {
        return 8;
    }

    static short pollhupValue() {
        return 16;
    }

    static short pollnvalValue() {
        return 32;
    }

    static short pollconnValue() {
        return 4;
    }

    static int socket0(boolean preferIPv6, boolean stream, boolean reuse, boolean fastLoopback) {
        long fd = CvmSys.call(CvmSys.SOCKET, 2, stream ? 1 : 2, 0);
        if (fd < 0) {
            Unsafe.getUnsafe().throwException(new java.net.SocketException(CvmSys.message((int) -fd)));
        }
        if (reuse) {
            option((int) fd, 1, 2, 1);
        }
        return (int) fd;
    }

    private static long option(int fd, int level, int opt, int value) {
        long p = CvmSys.alloc(8);
        try {
            U.putInt(null, p, value);
            return CvmSys.call(CvmSys.SETSOCKOPT, fd, level, opt, p, 4);
        } finally {
            CvmSys.free(p);
        }
    }

    /** A sockaddr_in; the caller frees it. */
    private static long address(InetAddress a, int port) {
        long p = CvmSys.alloc(16);
        U.putShort(null, p, (short) 2);
        U.putByte(null, p + 2, (byte) (port >> 8));
        U.putByte(null, p + 3, (byte) port);
        byte[] b = a.getAddress();
        for (int i = 0; i < 4; i++) {
            // The last four bytes are an IPv4-mapped address's too.
            U.putByte(null, p + 4 + i, b[b.length - 4 + i]);
        }
        return p;
    }

    private static int port(long p) {
        return (U.getByte(null, p + 2) & 0xFF) << 8 | U.getByte(null, p + 3) & 0xFF;
    }

    private static InetAddress inet(long p) throws IOException {
        byte[] b = new byte[4];
        CvmSys.copyIn(p + 4, b, 0, 4);
        return InetAddress.getByAddress(b);
    }

    static void bind0(FileDescriptor fd, boolean preferIPv6, boolean exclusive, InetAddress a, int port)
            throws IOException {
        long p = address(a, port);
        try {
            CvmSys.checkNet(CvmSys.call(CvmSys.BIND, CvmSys.fd(fd), p, 16));
        } finally {
            CvmSys.free(p);
        }
    }

    static void listen(FileDescriptor fd, int backlog) throws IOException {
        CvmSys.checkNet(CvmSys.call(CvmSys.LISTEN, CvmSys.fd(fd), backlog, 0));
    }

    static int connect0(boolean preferIPv6, FileDescriptor fd, InetAddress a, int port) throws IOException {
        long p = address(a, port);
        try {
            long r = CvmSys.block(CvmSys.CONNECT, CvmSys.fd(fd), p, 16, 0);
            if (r == -CvmSys.EINPROGRESS) {
                return IOStatus.UNAVAILABLE;
            }
            CvmSys.checkNet(r);
            return 1;
        } finally {
            CvmSys.free(p);
        }
    }

    static int accept(FileDescriptor fd, FileDescriptor created, InetSocketAddress[] from) throws IOException {
        long p = CvmSys.alloc(32);
        try {
            U.putInt(null, p + 16, 16);
            long r = CvmSys.block(CvmSys.ACCEPT4, CvmSys.fd(fd), p, p + 16, 0);
            if (r == -CvmSys.EAGAIN) {
                return IOStatus.UNAVAILABLE;
            }
            CvmSys.setFd(created, (int) CvmSys.checkNet(r));
            from[0] = new InetSocketAddress(inet(p), port(p));
            return 1;
        } finally {
            CvmSys.free(p);
        }
    }

    static void shutdown(FileDescriptor fd, int how) throws IOException {
        long r = CvmSys.call(CvmSys.SHUTDOWN, CvmSys.fd(fd), how, 0);
        if (r != -107) {
            CvmSys.checkNet(r);
        }
    }

    private static long name(int nr, FileDescriptor fd) throws IOException {
        long p = CvmSys.alloc(32);
        U.putInt(null, p + 16, 16);
        long r = CvmSys.call(nr, CvmSys.fd(fd), p, p + 16);
        if (r < 0) {
            CvmSys.free(p);
            CvmSys.checkNet(r);
        }
        return p;
    }

    private static int portOf(int nr, FileDescriptor fd) throws IOException {
        long p = name(nr, fd);
        try {
            return port(p);
        } finally {
            CvmSys.free(p);
        }
    }

    private static InetAddress addressOf(int nr, FileDescriptor fd) throws IOException {
        long p = name(nr, fd);
        try {
            return inet(p);
        } finally {
            CvmSys.free(p);
        }
    }

    static int localPort(FileDescriptor fd) throws IOException {
        return portOf(CvmSys.GETSOCKNAME, fd);
    }

    static InetAddress localInetAddress(FileDescriptor fd) throws IOException {
        return addressOf(CvmSys.GETSOCKNAME, fd);
    }

    static int remotePort(FileDescriptor fd) throws IOException {
        return portOf(CvmSys.GETPEERNAME, fd);
    }

    static InetAddress remoteInetAddress(FileDescriptor fd) throws IOException {
        return addressOf(CvmSys.GETPEERNAME, fd);
    }

    static int getIntOption0(FileDescriptor fd, boolean mayNeedConversion, int level, int opt) throws IOException {
        long p = CvmSys.alloc(16);
        try {
            U.putInt(null, p + 8, 8);
            CvmSys.checkNet(CvmSys.call(CvmSys.GETSOCKOPT, CvmSys.fd(fd), level, opt, p, p + 8));
            // SO_LINGER is {on, seconds}; the kernel doubles buffer sizes.
            if (level == 1 && opt == 13) {
                return U.getInt(null, p) == 0 ? -1 : U.getInt(null, p + 4);
            }
            int v = U.getInt(null, p);
            return level == 1 && (opt == 7 || opt == 8) ? v / 2 : v;
        } finally {
            CvmSys.free(p);
        }
    }

    static void setIntOption0(FileDescriptor fd, boolean mayNeedConversion, int level, int opt, int arg, boolean isIPv6)
            throws IOException {
        long p = CvmSys.alloc(8);
        try {
            int size = 4;
            if (level == 1 && opt == 13) {
                U.putInt(null, p, arg >= 0 ? 1 : 0);
                U.putInt(null, p + 4, Math.max(arg, 0));
                size = 8;
            } else {
                U.putInt(null, p, arg);
            }
            CvmSys.checkNet(CvmSys.call(CvmSys.SETSOCKOPT, CvmSys.fd(fd), level, opt, p, size));
        } finally {
            CvmSys.free(p);
        }
    }

    /** The events of `events` ready on `fd` within `millis` (-1: no limit). */
    private static int poll(int fd, int events, long millis) throws IOException {
        long p = CvmSys.alloc(8);
        try {
            U.putInt(null, p, fd);
            U.putShort(null, p + 4, (short) events);
            int wait = (int) Math.min(millis, Integer.MAX_VALUE);
            long r = CvmSys.block(CvmSys.POLL, p, 1, wait, 0);
            return CvmSys.checkNet(r) == 0 ? 0 : U.getShort(null, p + 6);
        } finally {
            CvmSys.free(p);
        }
    }

    static int poll(FileDescriptor fd, int events, long millis) throws IOException {
        return poll(CvmSys.fd(fd), events, millis);
    }

    static boolean pollConnect(FileDescriptor fd, long millis) throws IOException {
        if (poll(CvmSys.fd(fd), 4, millis) == 0) {
            return false;
        }
        int error = getIntOption0(fd, false, 1, 4);
        CvmSys.checkNet(-error);
        return true;
    }

    static int available(FileDescriptor fd) throws IOException {
        long p = CvmSys.alloc(8);
        try {
            CvmSys.checkNet(CvmSys.call(CvmSys.IOCTL, CvmSys.fd(fd), 0x541B, p));
            return U.getInt(null, p);
        } finally {
            CvmSys.free(p);
        }
    }

    static int sendOOB(FileDescriptor fd, byte data) throws IOException {
        throw new java.net.SocketException("urgent data is not supported in a native image");
    }

    static boolean discardOOB(FileDescriptor fd) {
        return false;
    }

    // ---------------------------------------------------------------- IOUtil

    static boolean randomBytes(byte[] bytes) {
        long p = CvmSys.alloc(bytes.length + 1);
        try {
            boolean all = CvmSys.call(CvmSys.GETRANDOM, p, bytes.length, 0) == bytes.length;
            CvmSys.copyIn(p, bytes, 0, bytes.length);
            return all;
        } finally {
            CvmSys.free(p);
        }
    }

    static long makePipe(boolean blocking) throws IOException {
        long p = CvmSys.alloc(8);
        try {
            CvmSys.check(CvmSys.call(CvmSys.PIPE2, p, blocking ? 0 : O_NONBLOCK, 0));
            return (long) U.getInt(null, p) << 32 | U.getInt(null, p + 4) & 0xFFFFFFFFL;
        } finally {
            CvmSys.free(p);
        }
    }

    static int write1(int fd, byte b) throws IOException {
        long p = CvmSys.alloc(1);
        try {
            U.putByte(null, p, b);
            return status(CvmSys.block(CvmSys.WRITE, fd, p, 1, 0));
        } finally {
            CvmSys.free(p);
        }
    }

    static boolean drain(int fd) throws IOException {
        boolean any = false;
        long p = CvmSys.alloc(128);
        try {
            while (true) {
                long n = CvmSys.call(CvmSys.READ, fd, p, 128);
                if (n == -CvmSys.EAGAIN || n == 0) {
                    return any;
                }
                CvmSys.check(n);
                any = true;
                if (n < 128) {
                    return true;
                }
            }
        } finally {
            CvmSys.free(p);
        }
    }

    static int drain1(int fd) throws IOException {
        long p = CvmSys.alloc(1);
        try {
            return status(CvmSys.call(CvmSys.READ, fd, p, 1));
        } finally {
            CvmSys.free(p);
        }
    }

    static void configureBlocking(FileDescriptor fd, boolean blocking) throws IOException {
        long flags = CvmSys.check(CvmSys.call(CvmSys.FCNTL, CvmSys.fd(fd), 3, 0));
        long wanted = blocking ? flags & ~O_NONBLOCK : flags | O_NONBLOCK;
        CvmSys.check(CvmSys.call(CvmSys.FCNTL, CvmSys.fd(fd), 4, wanted));
    }

    static int fdVal(FileDescriptor fd) {
        return CvmSys.fd(fd);
    }

    static void setfdVal(FileDescriptor fd, int value) {
        CvmSys.setFd(fd, value);
    }

    static int fdLimit() {
        return 65536;
    }

    static int iovMax() {
        return 1024;
    }

    static long writevMax() {
        return Integer.MAX_VALUE;
    }

    // ---------------------------------------------------------------- EPoll, EventFD, NativeThread

    static int eventSize() {
        return 12;
    }

    static int eventsOffset() {
        return 0;
    }

    static int dataOffset() {
        return 4;
    }

    static int create() throws IOException {
        return (int) CvmSys.check(CvmSys.call(CvmSys.EPOLL_CREATE1, 0x80000, 0, 0));
    }

    static int ctl(int epfd, int op, int fd, int events) {
        long p = CvmSys.alloc(12);
        try {
            U.putInt(null, p, events);
            U.putInt(null, p + 4, fd);
            long r = CvmSys.call(CvmSys.EPOLL_CTL, epfd, op, fd, p, 0);
            return (int) -r;
        } finally {
            CvmSys.free(p);
        }
    }

    static int wait(int epfd, long events, int count, int millis) throws IOException {
        return (int) CvmSys.check(CvmSys.block(CvmSys.EPOLL_WAIT, epfd, events, count, millis));
    }

    static int eventfd0() throws IOException {
        return (int) CvmSys.check(CvmSys.call(CvmSys.EVENTFD2, 0, 0, 0));
    }

    static int set0(int fd) throws IOException {
        long p = CvmSys.alloc(8);
        try {
            U.putLong(null, p, 1);
            return status(CvmSys.call(CvmSys.WRITE, fd, p, 8));
        } finally {
            CvmSys.free(p);
        }
    }

    static boolean supportPendingSignals0() {
        return false;
    }

    static long current0() {
        return 0;
    }

    static void signal0(long thread) {
    }

    // ---------------------------------------------------------------- dispatchers

    /** A read or write result as IOStatus has it. */
    private static int status(long r) throws IOException {
        return r == -CvmSys.EAGAIN ? IOStatus.UNAVAILABLE : (int) CvmSys.check(r);
    }

    private static long read(int nr, FileDescriptor fd, long address, long len, long at) throws IOException {
        long r = CvmSys.block(nr, CvmSys.fd(fd), address, len, at);
        if (r == -104) {
            throw new sun.net.ConnectionResetException("Connection reset");
        }
        return r == 0 && len > 0 ? IOStatus.EOF : status(r);
    }

    static int read0(FileDescriptor fd, long address, int len) throws IOException {
        return (int) read(CvmSys.READ, fd, address, len, 0);
    }

    static int pread0(FileDescriptor fd, long address, int len, long position) throws IOException {
        return (int) read(CvmSys.PREAD, fd, address, len, position);
    }

    static long readv0(FileDescriptor fd, long address, int len) throws IOException {
        return read(CvmSys.READV, fd, address, len, 0);
    }

    static int write0(FileDescriptor fd, long address, int len) throws IOException {
        return status(CvmSys.block(CvmSys.WRITE, CvmSys.fd(fd), address, len, 0));
    }

    static int pwrite0(FileDescriptor fd, long address, int len, long position) throws IOException {
        return status(CvmSys.block(CvmSys.PWRITE, CvmSys.fd(fd), address, len, position));
    }

    static long writev0(FileDescriptor fd, long address, int len) throws IOException {
        return status(CvmSys.block(CvmSys.WRITEV, CvmSys.fd(fd), address, len, 0));
    }

    static void close0(FileDescriptor fd) throws IOException {
        int n = CvmSys.fd(fd);
        if (n != -1) {
            CvmSys.setFd(fd, -1);
            CvmSys.check(CvmSys.call(CvmSys.CLOSE, n, 0, 0));
        }
    }

    static void closeIntFD(int fd) throws IOException {
        CvmSys.check(CvmSys.call(CvmSys.CLOSE, fd, 0, 0));
    }

    /** Threads blocked on a socket being closed wake up and see it closed. */
    static void preClose0(FileDescriptor fd) {
        CvmSys.call(CvmSys.SHUTDOWN, CvmSys.fd(fd), 2, 0);
    }

    static int force0(FileDescriptor fd, boolean metaData) throws IOException {
        int nr = metaData ? CvmSys.FSYNC : CvmSys.FDATASYNC;
        return (int) CvmSys.check(CvmSys.block(nr, CvmSys.fd(fd), 0, 0, 0));
    }

    static long seek0(FileDescriptor fd, long offset) throws IOException {
        return CvmSys.check(CvmSys.call(CvmSys.LSEEK, CvmSys.fd(fd), Math.max(offset, 0), offset < 0 ? 1 : 0));
    }

    static int truncate0(FileDescriptor fd, long size) throws IOException {
        return (int) CvmSys.check(CvmSys.call(CvmSys.FTRUNCATE, CvmSys.fd(fd), size, 0));
    }

    static long size0(FileDescriptor fd) throws IOException {
        long p = CvmSys.alloc(144);
        try {
            CvmSys.check(CvmSys.call(CvmSys.FSTAT, CvmSys.fd(fd), p, 0));
            return U.getLong(null, p + 48);
        } finally {
            CvmSys.free(p);
        }
    }

    static long allocationGranularity0() {
        return 4096;
    }

    // ---------------------------------------------------------------- Poller

    /** Virtual threads' waits, with the thread that ends them. */
    private static final class Waits {
        /** Virtual threads waiting for a file descriptor, by descriptor and event. */
        private static final ConcurrentHashMap<Long, Thread> WAITING = new ConcurrentHashMap<>();
        /** The program's own descriptor of each wait, for stopPoll. */
        private static final ConcurrentHashMap<Long, Integer> OF = new ConcurrentHashMap<>();
        private static final int EPOLL = start();

        private static int start() {
            try {
                int ep = create();
                Thread t = new Thread(() -> serve(ep), "Poller");
                t.setDaemon(true);
                t.start();
                return ep;
            } catch (IOException e) {
                throw new java.io.UncheckedIOException(e);
            }
        }

        private static void serve(int ep) {
            long events = CvmSys.alloc(12 * 64);
            while (true) {
                long n = CvmSys.block(CvmSys.EPOLL_WAIT, ep, events, 64, -1);
                for (int i = 0; i < n; i++) {
                    // What ctl below registered: a duplicate descriptor per wait.
                    Thread t = WAITING.remove((long) U.getInt(null, events + 12 * i + 4));
                    if (t != null) {
                        LockSupport.unpark(t);
                    }
                }
            }
        }
    }

    /**
     * Poller.poll: park the virtual thread until `fd` is ready for `event`,
     * `nanos` (0: no limit) pass, it is interrupted or `isOpen` is false.
     * Each wait polls a duplicate of the descriptor, so one thread can read
     * while another writes.
     */
    static void poll(int fd, int event, long nanos, BooleanSupplier isOpen) throws IOException {
        int own = (int) CvmSys.check(CvmSys.call(CvmSys.FCNTL, fd, 1030, 0));
        Long key = (long) own;
        Waits.OF.put(key, fd);
        Waits.WAITING.put(key, Thread.currentThread());
        try {
            // EPOLLONESHOT
            int error = ctl(Waits.EPOLL, 1, own, event | 1 << 30);
            if (error != 0) {
                throw new IOException(CvmSys.message(error));
            }
            if (isOpen.getAsBoolean()) {
                if (nanos > 0) {
                    LockSupport.parkNanos(nanos);
                } else {
                    LockSupport.park();
                }
            }
        } finally {
            Waits.WAITING.remove(key);
            Waits.OF.remove(key);
            // The registration belongs to the open file, not this descriptor.
            ctl(Waits.EPOLL, 2, own, 0);
            CvmSys.call(CvmSys.CLOSE, own, 0, 0);
        }
    }

    /** Closing a socket shuts it down first, which ends the waits on it. */
    /** Wake the waits on `fd`, of either event: they look whether it is still open. */
    static void stopPoll(int fd, int event) {
        for (java.util.Map.Entry<Long, Integer> e : Waits.OF.entrySet()) {
            Thread t = e.getValue() == fd ? Waits.WAITING.remove(e.getKey()) : null;
            if (t != null) {
                LockSupport.unpark(t);
            }
        }
    }

    // ---------------------------------------------------------------- FileDispatcherImpl

    /** FileKey's: the device and inode. */
    static void init(FileDescriptor fd, long[] info) throws IOException {
        long p = CvmSys.alloc(144);
        try {
            CvmSys.check(CvmSys.call(CvmSys.FSTAT, CvmSys.fd(fd), p, 0));
            info[0] = U.getLong(null, p);
            info[1] = U.getLong(null, p + 8);
        } finally {
            CvmSys.free(p);
        }
    }

    static long transferTo0(FileDescriptor src, long position, long count, FileDescriptor dst, boolean append) {
        // IOStatus.UNSUPPORTED: FileChannelImpl copies through a buffer.
        return -4;
    }

    static long transferFrom0(FileDescriptor src, FileDescriptor dst, long position, long count, boolean append) {
        return -4;
    }

    /** mmap: shared, read only (0) or written (1), or private (2). */
    static long map0(FileDescriptor fd, int kind, long position, long length, boolean sync) throws IOException {
        int protection = kind == 0 ? 1 : 3;
        return CvmSys.check(CvmSys.mmap(length, protection, kind == 2 ? 2 : 1, CvmSys.fd(fd), position));
    }

    static int unmap0(long address, long length) {
        return (int) CvmSys.call(11, address, length, 0);
    }

    static int available0(FileDescriptor fd) throws IOException {
        return available(fd);
    }

    static boolean isOther0(FileDescriptor fd) {
        long p = CvmSys.alloc(144);
        try {
            int kind = CvmSys.call(CvmSys.FSTAT, CvmSys.fd(fd), p, 0) < 0 ? 0 : U.getInt(null, p + 24) & 0xF000;
            return kind != 0x8000 && kind != 0x4000 && kind != 0xA000;
        } finally {
            CvmSys.free(p);
        }
    }

    /** struct flock: type, whence, start, length. */
    private static long lock(int nr, FileDescriptor fd, int type, long pos, long size) {
        long p = CvmSys.alloc(32);
        try {
            U.putShort(null, p, (short) type);
            U.putLong(null, p + 8, pos);
            U.putLong(null, p + 16, size == Long.MAX_VALUE ? 0 : size);
            return CvmSys.block(CvmSys.FCNTL, CvmSys.fd(fd), nr, p, 0);
        } finally {
            CvmSys.free(p);
        }
    }

    /** FileDispatcher: 0 locked, -1 held by another process. */
    static int lock0(FileDescriptor fd, boolean blocking, long pos, long size, boolean shared) throws IOException {
        long r = lock(blocking ? 7 : 6, fd, shared ? 0 : 1, pos, size);
        if (!blocking && (r == -CvmSys.EAGAIN || r == -13)) {
            return -1;
        }
        return (int) CvmSys.check(r);
    }

    static void release0(FileDescriptor fd, long pos, long size) throws IOException {
        CvmSys.check(lock(6, fd, 2, pos, size));
    }
}
