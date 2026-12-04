// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.misc;

import java.io.FileDescriptor;
import java.io.IOException;
import java.net.ConnectException;
import java.net.NoRouteToHostException;
import java.net.BindException;
import java.net.SocketException;
import jdk.internal.access.SharedSecrets;

// Native images: Linux x86-64 system calls, on which the class library's
// CvmIO, CvmNet and CvmInet implement the natives of java.base.
public final class CvmSys {
    public static final int READ = 0;
    public static final int WRITE = 1;
    public static final int OPEN = 2;
    public static final int CLOSE = 3;
    public static final int FSTAT = 5;
    public static final int POLL = 7;
    public static final int LSEEK = 8;
    public static final int IOCTL = 16;
    public static final int PREAD = 17;
    public static final int PWRITE = 18;
    public static final int READV = 19;
    public static final int WRITEV = 20;
    public static final int ACCESS = 21;
    public static final int SOCKET = 41;
    public static final int CONNECT = 42;
    public static final int SHUTDOWN = 48;
    public static final int BIND = 49;
    public static final int LISTEN = 50;
    public static final int GETSOCKNAME = 51;
    public static final int GETPEERNAME = 52;
    public static final int SETSOCKOPT = 54;
    public static final int GETSOCKOPT = 55;
    public static final int FCNTL = 72;
    public static final int FSYNC = 74;
    public static final int FDATASYNC = 75;
    public static final int FTRUNCATE = 77;
    public static final int RENAME = 82;
    public static final int MKDIR = 83;
    public static final int RMDIR = 84;
    public static final int UNLINK = 87;
    public static final int READLINK = 89;
    public static final int CHMOD = 90;
    public static final int EPOLL_WAIT = 232;
    public static final int EPOLL_CTL = 233;
    public static final int ACCEPT4 = 288;
    public static final int EVENTFD2 = 290;
    public static final int EPOLL_CREATE1 = 291;
    public static final int PIPE2 = 293;
    public static final int GETRANDOM = 318;

    public static final int EINTR = 4;
    public static final int EAGAIN = 11;
    public static final int EINPROGRESS = 115;

    private static final Unsafe U = Unsafe.getUnsafe();

    private CvmSys() {
    }

    /** System call `nr`: its result, or minus the error number. */
    private static native long call0(long nr, long a, long b, long c, long d, long e);

    /** One that may wait: other threads can collect garbage meanwhile. */
    private static native long block0(long nr, long a, long b, long c, long d, long e);

    /** mmap of `length` bytes of `fd` from `offset`. */
    public static native long mmap(long length, long protection, long flags, long fd, long offset);

    public static long call(int nr, long a, long b, long c, long d, long e) {
        return call0(nr, a, b, c, d, e);
    }

    public static long call(int nr, long a, long b, long c) {
        return call0(nr, a, b, c, 0, 0);
    }

    /** {@link #call}, waiting if need be and starting again when a signal interrupts it. */
    public static long block(int nr, long a, long b, long c, long d) {
        while (true) {
            long r = block0(nr, a, b, c, d, 0);
            if (r != -EINTR) {
                return r;
            }
        }
    }

    /** `r`, or the exception its error number stands for. */
    public static long check(long r) throws IOException {
        if (r < 0) {
            throw new IOException(message((int) -r));
        }
        return r;
    }

    /** {@link #check} for sockets. */
    public static long checkNet(long r) throws IOException {
        if (r >= 0) {
            return r;
        }
        String m = message((int) -r);
        switch ((int) -r) {
            case 111: case 110:
                throw new ConnectException(m);
            case 113: case 101:
                throw new NoRouteToHostException(m);
            case 98: case 99: case 13:
                throw new BindException(m);
            default:
                throw new SocketException(m);
        }
    }

    /** The C library's text for error number `errno`. */
    public static String message(int errno) {
        switch (errno) {
            case 1: return "Operation not permitted";
            case 2: return "No such file or directory";
            case 5: return "Input/output error";
            case 9: return "Bad file descriptor";
            case 11: return "Resource temporarily unavailable";
            case 12: return "Cannot allocate memory";
            case 13: return "Permission denied";
            case 17: return "File exists";
            case 20: return "Not a directory";
            case 21: return "Is a directory";
            case 22: return "Invalid argument";
            case 24: return "Too many open files";
            case 28: return "No space left on device";
            case 30: return "Read-only file system";
            case 32: return "Broken pipe";
            case 39: return "Directory not empty";
            case 98: return "Address already in use";
            case 99: return "Cannot assign requested address";
            case 101: return "Network is unreachable";
            case 104: return "Connection reset by peer";
            case 107: return "Transport endpoint is not connected";
            case 110: return "Connection timed out";
            case 111: return "Connection refused";
            case 113: return "No route to host";
            default: return "Unknown error " + errno;
        }
    }

    public static int fd(FileDescriptor fd) {
        return SharedSecrets.getJavaIOFileDescriptorAccess().get(fd);
    }

    public static void setFd(FileDescriptor fd, int value) {
        SharedSecrets.getJavaIOFileDescriptorAccess().set(fd, value);
    }

    /** `s` as a C string; the caller frees it. */
    public static long cstring(String s) {
        byte[] b = s.getBytes(java.nio.charset.StandardCharsets.UTF_8);
        long p = U.allocateMemory(b.length + 1);
        copyOut(b, 0, p, b.length);
        U.putByte(null, p + b.length, (byte) 0);
        return p;
    }

    /** The string at `p`. */
    public static String string(long p) {
        int n = 0;
        while (U.getByte(null, p + n) != 0) {
            n++;
        }
        byte[] b = new byte[n];
        copyIn(p, b, 0, n);
        return new String(b, java.nio.charset.StandardCharsets.UTF_8);
    }

    public static long alloc(long bytes) {
        long p = U.allocateMemory(bytes);
        U.setMemory(null, p, bytes, (byte) 0);
        return p;
    }

    public static void free(long p) {
        U.freeMemory(p);
    }

    public static void copyOut(byte[] from, int off, long to, int len) {
        U.copyMemory(from, Unsafe.ARRAY_BYTE_BASE_OFFSET + off, null, to, len);
    }

    public static void copyIn(long from, byte[] to, int off, int len) {
        U.copyMemory(null, from, to, Unsafe.ARRAY_BYTE_BASE_OFFSET + off, len);
    }

    private static final String HOME = "/java.home/";

    /**
     * `open` of the C string at `path`. The system property java.home names
     * a directory that holds only what the builder embedded (aot/src/classlib.rs,
     * JDK_FILES); such a file opens as an unnamed one in memory.
     */
    public static long open(long path, int flags, int mode) {
        for (int i = 0; i < HOME.length(); i++) {
            if (U.getByte(null, path + i) != HOME.charAt(i)) {
                return block(OPEN, path, flags, mode, 0);
            }
        }
        byte[] content = jdk.internal.reflect.CvmReflect.resource(string(path).substring(1));
        if (content == null) {
            return -2;
        }
        long p = alloc(Math.max(content.length, 16));
        try {
            // memfd_create(p, MFD_CLOEXEC): the name does not matter.
            long fd = call0(319, p, 1, 0, 0, 0);
            if (fd < 0) {
                return fd;
            }
            copyOut(content, 0, p, content.length);
            for (long done = 0; done < content.length; ) {
                long n = call0(WRITE, fd, p + done, content.length - done, 0, 0);
                if (n < 0) {
                    call0(CLOSE, fd, 0, 0, 0, 0);
                    return n;
                }
                done += n;
            }
            call0(LSEEK, fd, 0, 0, 0, 0);
            return fd;
        } finally {
            free(p);
        }
    }

    /** Whether `path` is one {@link #open} finds in the image. */
    public static boolean embedded(String path) {
        return path.startsWith(HOME);
    }

    /** Write the path the file at `path` really has to `to`, at most `size` bytes: how many, or minus the error number. */
    public static long realPath(long path, long to, int size) {
        // O_PATH | O_CLOEXEC; the kernel names what it opened.
        long fd = call(OPEN, path, 0x280000, 0);
        if (fd < 0) {
            return fd;
        }
        long link = cstring("/proc/self/fd/" + fd);
        try {
            return call(READLINK, link, to, size);
        } finally {
            free(link);
            call(CLOSE, fd, 0, 0);
        }
    }

    /** The path the file at `path` really has, or null without one. */
    public static String realPath(String path) {
        long name = cstring(path);
        long to = alloc(4097);
        try {
            return realPath(name, to, 4096) < 0 ? null : string(to);
        } finally {
            free(to);
            free(name);
        }
    }

    /** A path call: `nr(path, b, c)`. */
    public static long path(int nr, String path, long b, long c) {
        long p = cstring(path);
        try {
            return call(nr, p, b, c);
        } finally {
            free(p);
        }
    }
}
