// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.io;

import jdk.internal.misc.CvmSys;
import jdk.internal.misc.Unsafe;

// Native images: the natives of FileDescriptor, FileInputStream,
// FileOutputStream, RandomAccessFile and UnixFileSystem (aot/src/classlib.rs,
// NATIVES). An instance method takes its receiver first, as an Object.
final class CvmIO {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final int O_WRONLY = 1;
    private static final int O_RDWR = 2;
    private static final int O_CREAT = 0x40;
    private static final int O_TRUNC = 0x200;
    private static final int O_APPEND = 0x400;
    private static final int O_CLOEXEC = 0x80000;
    private static final int O_DSYNC = 0x1000;
    private static final int O_SYNC = 0x101000;

    private CvmIO() {
    }

    // ---------------------------------------------------------------- FileDescriptor

    static long getHandle(int fd) {
        return -1;
    }

    static boolean getAppend(int fd) {
        return (CvmSys.call(CvmSys.FCNTL, fd, 3, 0) & O_APPEND) != 0;
    }

    static void close0(Object self) throws IOException {
        FileDescriptor fd = (FileDescriptor) self;
        int n = CvmSys.fd(fd);
        if (n != -1) {
            CvmSys.setFd(fd, -1);
            CvmSys.check(CvmSys.call(CvmSys.CLOSE, n, 0, 0));
        }
    }

    static void sync0(Object self) throws SyncFailedException {
        if (CvmSys.block(CvmSys.FSYNC, CvmSys.fd((FileDescriptor) self), 0, 0, 0) < 0) {
            throw new SyncFailedException("sync failed");
        }
    }

    static void cleanupClose0(int fd, long handle) throws IOException {
        CvmSys.check(CvmSys.call(CvmSys.CLOSE, fd, 0, 0));
    }

    // ---------------------------------------------------------------- streams

    private static FileDescriptor of(Object self) throws IOException {
        if (self instanceof FileInputStream in) {
            return in.getFD();
        }
        if (self instanceof FileOutputStream out) {
            return out.getFD();
        }
        return ((RandomAccessFile) self).getFD();
    }

    private static int fd(Object self) throws IOException {
        int n = CvmSys.fd(of(self));
        if (n == -1) {
            throw new IOException("Stream Closed");
        }
        return n;
    }

    private static void open(Object self, String path, int flags) throws FileNotFoundException {
        long p = CvmSys.cstring(path);
        long fd = CvmSys.open(p, flags | O_CLOEXEC, 0666);
        CvmSys.free(p);
        // Opening a directory for reading succeeds; Java refuses.
        if (fd >= 0 && (mode((int) fd) & 0xF000) == 0x4000) {
            CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
            fd = -21;
        }
        if (fd < 0) {
            throw new FileNotFoundException(path + " (" + CvmSys.message((int) -fd) + ")");
        }
        try {
            CvmSys.setFd(of(self), (int) fd);
        } catch (IOException e) {
            throw new FileNotFoundException(path);
        }
    }

    static void open0(Object self, String path) throws FileNotFoundException {
        open(self, path, 0);
    }

    static void open0(Object self, String path, boolean append) throws FileNotFoundException {
        open(self, path, O_WRONLY | O_CREAT | (append ? O_APPEND : O_TRUNC));
    }

    /** RandomAccessFile's modes: 1 read only, 2 read and write, 4 and 8 synchronous. */
    static void open0(Object self, String path, int mode) throws FileNotFoundException {
        int synchronous = (mode & 4) != 0 ? O_SYNC : (mode & 8) != 0 ? O_DSYNC : 0;
        open(self, path, (mode & 1) != 0 ? 0 : O_RDWR | O_CREAT | synchronous);
    }

    static int read(int fd, byte[] b, int off, int len) throws IOException {
        if (len == 0) {
            return 0;
        }
        java.util.Objects.checkFromIndexSize(off, len, b.length);
        int n = Math.min(len, 1 << 20);
        long p = U.allocateMemory(n);
        try {
            int got = (int) CvmSys.check(CvmSys.block(CvmSys.READ, fd, p, n, 0));
            CvmSys.copyIn(p, b, off, got);
            return got == 0 ? -1 : got;
        } finally {
            U.freeMemory(p);
        }
    }

    static void write(int fd, byte[] b, int off, int len) throws IOException {
        java.util.Objects.checkFromIndexSize(off, len, b.length);
        long p = U.allocateMemory(Math.max(len, 1));
        try {
            CvmSys.copyOut(b, off, p, len);
            for (int done = 0; done < len; ) {
                done += (int) CvmSys.check(CvmSys.block(CvmSys.WRITE, fd, p + done, len - done, 0));
            }
        } finally {
            U.freeMemory(p);
        }
    }

    static int read0(Object self) throws IOException {
        byte[] b = new byte[1];
        return read(fd(self), b, 0, 1) < 0 ? -1 : b[0] & 0xFF;
    }

    static int readBytes(Object self, byte[] b, int off, int len) throws IOException {
        return read(fd(self), b, off, len);
    }

    static int readBytes0(Object self, byte[] b, int off, int len) throws IOException {
        return read(fd(self), b, off, len);
    }

    static void write(Object self, int b, boolean append) throws IOException {
        write(fd(self), new byte[] {(byte) b}, 0, 1);
    }

    static void write0(Object self, int b) throws IOException {
        write(fd(self), new byte[] {(byte) b}, 0, 1);
    }

    static void writeBytes(Object self, byte[] b, int off, int len, boolean append) throws IOException {
        write(fd(self), b, off, len);
    }

    static void writeBytes0(Object self, byte[] b, int off, int len) throws IOException {
        write(fd(self), b, off, len);
    }

    private static long seek(Object self, long offset, int whence) throws IOException {
        return CvmSys.check(CvmSys.call(CvmSys.LSEEK, fd(self), offset, whence));
    }

    static long position0(Object self) throws IOException {
        return seek(self, 0, 1);
    }

    static long getFilePointer(Object self) throws IOException {
        return seek(self, 0, 1);
    }

    static void seek0(Object self, long position) throws IOException {
        seek(self, position, 0);
    }

    static long skip0(Object self, long n) throws IOException {
        long before = seek(self, 0, 1);
        return seek(self, n, 1) - before;
    }

    static long length0(Object self) throws IOException {
        return stat(fd(self), 48);
    }

    static void setLength0(Object self, long length) throws IOException {
        CvmSys.check(CvmSys.call(CvmSys.FTRUNCATE, fd(self), length, 0));
    }

    static int available0(Object self) throws IOException {
        return available(fd(self));
    }

    static int available(int fd) throws IOException {
        if ((mode(fd) & 0xF000) == 0x8000) {
            return (int) Math.clamp(stat(fd, 48) - CvmSys.check(CvmSys.call(CvmSys.LSEEK, fd, 0, 1)), 0, Integer.MAX_VALUE);
        }
        long p = CvmSys.alloc(8);
        try {
            // FIONREAD
            return CvmSys.call(CvmSys.IOCTL, fd, 0x541B, p) < 0 ? 0 : U.getInt(null, p);
        } finally {
            CvmSys.free(p);
        }
    }

    static boolean isRegularFile0(Object self, FileDescriptor fd) {
        return (mode(CvmSys.fd(fd)) & 0xF000) == 0x8000;
    }

    /** The long at `offset` of `fd`'s struct stat. */
    private static long stat(int fd, int offset) throws IOException {
        long p = CvmSys.alloc(144);
        try {
            CvmSys.check(CvmSys.call(CvmSys.FSTAT, fd, p, 0));
            return U.getLong(null, p + offset);
        } finally {
            CvmSys.free(p);
        }
    }

    private static int mode(int fd) {
        try {
            return (int) stat(fd, 24);
        } catch (IOException e) {
            return 0;
        }
    }

    // ---------------------------------------------------------------- UnixFileSystem

    /** The long at `offset` of the struct stat of `file`, -1 when there is none. */
    private static long stat(File file, int offset) {
        if (CvmSys.embedded(file.getPath())) {
            long name = CvmSys.cstring(file.getPath());
            long fd = CvmSys.open(name, O_CLOEXEC, 0);
            CvmSys.free(name);
            if (fd < 0) {
                return -1;
            }
            try {
                return stat((int) fd, offset);
            } catch (IOException e) {
                return -1;
            } finally {
                CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
            }
        }
        long p = CvmSys.alloc(144);
        try {
            return CvmSys.path(4, file.getPath(), p, 0) < 0 ? -1 : U.getLong(null, p + offset);
        } finally {
            CvmSys.free(p);
        }
    }

    /** Where `path` really is: links are followed as far as it exists. */
    static String canonicalize0(Object self, String path) {
        for (int end = path.length(); end > 0; end = path.lastIndexOf('/', end - 1)) {
            String real = CvmSys.realPath(path.substring(0, end));
            if (real != null) {
                return collapse(real + path.substring(end));
            }
        }
        return collapse(path);
    }

    private static String collapse(String path) {
        java.util.ArrayList<String> parts = new java.util.ArrayList<>();
        for (String s : path.split("/")) {
            if (s.equals("..")) {
                if (!parts.isEmpty()) {
                    parts.remove(parts.size() - 1);
                }
            } else if (!s.isEmpty() && !s.equals(".")) {
                parts.add(s);
            }
        }
        return "/" + String.join("/", parts);
    }

    static int getBooleanAttributes0(Object self, File f) {
        long mode = stat(f, 24);
        if (mode == -1) {
            return 0;
        }
        int kind = (int) mode & 0xF000;
        return 1 | (kind == 0x8000 ? 2 : 0) | (kind == 0x4000 ? 4 : 0);
    }

    static boolean checkAccess0(Object self, File f, int access) {
        if (CvmSys.embedded(f.getPath())) {
            return access == 4 && stat(f, 24) != -1;
        }
        return CvmSys.path(CvmSys.ACCESS, f.getPath(), access, 0) == 0;
    }

    static long getLastModifiedTime0(Object self, File f) {
        long seconds = stat(f, 88);
        return seconds == -1 ? 0 : seconds * 1000 + stat(f, 96) / 1_000_000;
    }

    static long getLength0(Object self, File f) {
        return Math.max(stat(f, 48), 0);
    }

    static boolean createFileExclusively0(Object self, String path) throws IOException {
        long fd = CvmSys.path(CvmSys.OPEN, path, O_RDWR | O_CREAT | 0x80 | O_CLOEXEC, 0666);
        if (fd == -17) {
            return false;
        }
        CvmSys.call(CvmSys.CLOSE, CvmSys.check(fd), 0, 0);
        return true;
    }

    static boolean delete0(Object self, File f) {
        return CvmSys.path(CvmSys.UNLINK, f.getPath(), 0, 0) == 0
                || CvmSys.path(CvmSys.RMDIR, f.getPath(), 0, 0) == 0;
    }

    static boolean createDirectory0(Object self, File f) {
        return CvmSys.path(CvmSys.MKDIR, f.getPath(), 0777, 0) == 0;
    }

    static boolean rename0(Object self, File from, File to) {
        long p = CvmSys.cstring(to.getPath());
        try {
            return CvmSys.path(CvmSys.RENAME, from.getPath(), p, 0) == 0;
        } finally {
            CvmSys.free(p);
        }
    }

    static String[] list0(Object self, File f) {
        long fd = CvmSys.path(CvmSys.OPEN, f.getPath(), 0x10000 | O_CLOEXEC, 0);
        if (fd < 0) {
            return null;
        }
        java.util.ArrayList<String> names = new java.util.ArrayList<>();
        long p = CvmSys.alloc(32768);
        try {
            // getdents64: ino (8), off (8), record length (2), type (1), name
            for (long n; (n = CvmSys.call(217, fd, p, 32768)) > 0; ) {
                for (long at = p; at < p + n; at += U.getShort(null, at + 16)) {
                    String s = CvmSys.string(at + 19);
                    if (!s.equals(".") && !s.equals("..")) {
                        names.add(s);
                    }
                }
            }
        } finally {
            CvmSys.free(p);
            CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
        }
        return names.toArray(new String[0]);
    }

    static long getNameMax0(Object self, String path) {
        return 255;
    }

    /** File.getTotalSpace (0), getFreeSpace (1) and getUsableSpace (2). */
    static long getSpace0(Object self, File f, int which) {
        // struct statfs: type, block size, blocks, free, available
        long p = CvmSys.alloc(120);
        try {
            return CvmSys.path(137, f.getPath(), p, 0) < 0 ? 0
                    : U.getLong(null, p + 8) * U.getLong(null, p + 16 + 8 * which);
        } finally {
            CvmSys.free(p);
        }
    }

    static boolean setPermission0(Object self, File f, int access, boolean enable, boolean ownerOnly) {
        long mode = stat(f, 24);
        int bits = ownerOnly ? access << 6 : access << 6 | access << 3 | access;
        return mode != -1 && CvmSys.path(CvmSys.CHMOD, f.getPath(),
                (enable ? mode | bits : mode & ~bits) & 07777, 0) == 0;
    }

    static boolean setReadOnly0(Object self, File f) {
        long mode = stat(f, 24);
        return mode != -1 && CvmSys.path(CvmSys.CHMOD, f.getPath(), mode & 07555, 0) == 0;
    }

    static boolean setLastModifiedTime0(Object self, File f, long time) {
        // utimensat's access and modification times; the former is kept.
        long p = CvmSys.alloc(32);
        long path = CvmSys.cstring(f.getPath());
        try {
            U.putLong(null, p + 8, (1L << 30) - 2);
            U.putLong(null, p + 16, Math.floorDiv(time, 1000L));
            U.putLong(null, p + 24, Math.floorMod(time, 1000L) * 1_000_000);
            return CvmSys.call(280, -100, path, p, 0, 0) == 0;
        } finally {
            CvmSys.free(path);
            CvmSys.free(p);
        }
    }
}
