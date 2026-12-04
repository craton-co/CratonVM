// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package sun.nio.fs;

import jdk.internal.misc.CvmSys;
import jdk.internal.misc.Unsafe;

// Native images: the natives of UnixNativeDispatcher, LinuxNativeDispatcher
// and UnixFileSystem, behind java.nio.file (aot/src/classlib.rs, NATIVES).
//
// shortcut: no extended attributes, mount table (Files.getFileStore) or user
// and group names by the system's database (they show as numbers).
final class CvmFs {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final int AT_FDCWD = -100;
    private static final int NO_ENTRY = 2;

    private CvmFs() {
    }

    private static long check(long r) throws UnixException {
        if (r < 0) {
            throw new UnixException((int) -r);
        }
        return r;
    }

    private static long call(int nr, long a, long b, long c) throws UnixException {
        return check(CvmSys.call(nr, a, b, c));
    }

    private static byte[] bytes(long p, int n) {
        byte[] b = new byte[n];
        CvmSys.copyIn(p, b, 0, n);
        return b;
    }

    private static byte[] cstring(long p) {
        int n = 0;
        while (U.getByte(null, p + n) != 0) {
            n++;
        }
        return bytes(p, n);
    }

    /** What these natives support beyond the basic calls: nothing. */
    static int init() {
        return 0;
    }

    static boolean fchmodatNoFollowSupported0() {
        return false;
    }

    static byte[] getcwd() {
        long p = CvmSys.alloc(4096);
        try {
            return CvmSys.call(79, p, 4096, 0) < 0 ? new byte[] {'/'} : cstring(p);
        } finally {
            CvmSys.free(p);
        }
    }

    static int dup(int fd) throws UnixException {
        return (int) call(32, fd, 0, 0);
    }

    static int open0(long path, int flags, int mode) throws UnixException {
        return (int) check(CvmSys.open(path, flags, mode));
    }

    static void close0(int fd) throws UnixException {
        call(CvmSys.CLOSE, fd, 0, 0);
    }

    static int read0(int fd, long buf, int n) throws UnixException {
        return (int) check(CvmSys.block(CvmSys.READ, fd, buf, n, 0));
    }

    static int write0(int fd, long buf, int n) throws UnixException {
        return (int) check(CvmSys.block(CvmSys.WRITE, fd, buf, n, 0));
    }

    static void link0(long from, long to) throws UnixException {
        call(86, from, to, 0);
    }

    static void unlink0(long path) throws UnixException {
        call(CvmSys.UNLINK, path, 0, 0);
    }

    static void mknod0(long path, int mode, long dev) throws UnixException {
        call(133, path, mode, dev);
    }

    static void rename0(long from, long to) throws UnixException {
        call(CvmSys.RENAME, from, to, 0);
    }

    static void mkdir0(long path, int mode) throws UnixException {
        call(CvmSys.MKDIR, path, mode, 0);
    }

    static void rmdir0(long path) throws UnixException {
        call(CvmSys.RMDIR, path, 0, 0);
    }

    static byte[] readlink0(long path) throws UnixException {
        long p = CvmSys.alloc(4096);
        try {
            return bytes(p, (int) call(89, path, p, 4096));
        } finally {
            CvmSys.free(p);
        }
    }

    static byte[] realpath0(long path) throws UnixException {
        long p = CvmSys.alloc(4096);
        try {
            return bytes(p, (int) check(CvmSys.realPath(path, p, 4096)));
        } finally {
            CvmSys.free(p);
        }
    }

    static void symlink0(long target, long path) throws UnixException {
        call(88, target, path, 0);
    }

    private static int stat(int nr, long a, UnixFileAttributes to) {
        long p = CvmSys.alloc(144);
        try {
            long r = CvmSys.call(nr, a, p, 0);
            if (r < 0) {
                return (int) -r;
            }
            to.st_dev = U.getLong(null, p);
            to.st_ino = U.getLong(null, p + 8);
            to.st_nlink = (int) U.getLong(null, p + 16);
            to.st_mode = U.getInt(null, p + 24);
            to.st_uid = U.getInt(null, p + 28);
            to.st_gid = U.getInt(null, p + 32);
            to.st_rdev = U.getLong(null, p + 40);
            to.st_size = U.getLong(null, p + 48);
            to.st_atime_sec = U.getLong(null, p + 72);
            to.st_atime_nsec = U.getLong(null, p + 80);
            to.st_mtime_sec = U.getLong(null, p + 88);
            to.st_mtime_nsec = U.getLong(null, p + 96);
            to.st_ctime_sec = U.getLong(null, p + 104);
            to.st_ctime_nsec = U.getLong(null, p + 112);
            return 0;
        } finally {
            CvmSys.free(p);
        }
    }

    static int stat0(long path, UnixFileAttributes to) {
        return stat(4, path, to);
    }

    static void lstat0(long path, UnixFileAttributes to) throws UnixException {
        check(-stat(6, path, to));
    }

    static void fstat0(int fd, UnixFileAttributes to) throws UnixException {
        check(-stat(CvmSys.FSTAT, fd, to));
    }

    static void chown0(long path, int uid, int gid) throws UnixException {
        call(92, path, uid, gid);
    }

    static void fchown0(int fd, int uid, int gid) throws UnixException {
        call(93, fd, uid, gid);
    }

    static void lchown0(long path, int uid, int gid) throws UnixException {
        call(94, path, uid, gid);
    }

    static void chmod0(long path, int mode) throws UnixException {
        call(CvmSys.CHMOD, path, mode, 0);
    }

    static void fchmod0(int fd, int mode) throws UnixException {
        call(91, fd, mode, 0);
    }

    private static void times(int fd, long path, long access, long modified, int flags) throws UnixException {
        long p = CvmSys.alloc(32);
        try {
            U.putLong(null, p, Math.floorDiv(access, 1_000_000_000L));
            U.putLong(null, p + 8, Math.floorMod(access, 1_000_000_000L));
            U.putLong(null, p + 16, Math.floorDiv(modified, 1_000_000_000L));
            U.putLong(null, p + 24, Math.floorMod(modified, 1_000_000_000L));
            check(CvmSys.call(280, fd, path, p, flags, 0));
        } finally {
            CvmSys.free(p);
        }
    }

    static void futimens0(int fd, long access, long modified) throws UnixException {
        times(fd, 0, access, modified, 0);
    }

    static void utimensat0(int fd, long path, long access, long modified, int flags) throws UnixException {
        times(fd, path, access, modified, flags);
    }

    // A directory stream: descriptor, position and end at p, the entries after.

    static long opendir0(long path) throws UnixException {
        return fdopendir((int) call(CvmSys.OPEN, path, 0x90000, 0));
    }

    static long fdopendir(int fd) {
        long p = CvmSys.alloc(16 + 32768);
        U.putInt(null, p, fd);
        return p;
    }

    static void closedir(long dir) throws UnixException {
        int fd = U.getInt(null, dir);
        CvmSys.free(dir);
        close0(fd);
    }

    static byte[] readdir0(long dir) throws UnixException {
        int at = U.getInt(null, dir + 4);
        int end = U.getInt(null, dir + 8);
        if (at == end) {
            // getdents64: ino (8), off (8), record length (2), type (1), name
            end = (int) call(217, U.getInt(null, dir), dir + 16, 32768);
            U.putInt(null, dir + 8, end);
            at = 0;
            if (end == 0) {
                U.putInt(null, dir + 4, 0);
                return null;
            }
        }
        long entry = dir + 16 + at;
        U.putInt(null, dir + 4, at + U.getShort(null, entry + 16));
        return cstring(entry + 19);
    }

    static int access0(long path, int mode) {
        return (int) -CvmSys.call(CvmSys.ACCESS, path, mode, 0);
    }

    static byte[] getpwuid(int uid) throws UnixException {
        throw new UnixException(NO_ENTRY);
    }

    static byte[] getgrgid(int gid) throws UnixException {
        throw new UnixException(NO_ENTRY);
    }

    static int getpwnam0(long name) {
        return -1;
    }

    static int getgrnam0(long name) {
        return -1;
    }

    static void statvfs0(long path, UnixFileStoreAttributes to) throws UnixException {
        // struct statfs
        long p = CvmSys.alloc(120);
        try {
            call(137, path, p, 0);
            to.f_blocks = U.getLong(null, p + 16);
            to.f_bfree = U.getLong(null, p + 24);
            to.f_bavail = U.getLong(null, p + 32);
            to.f_frsize = U.getLong(null, p + 72);
        } finally {
            CvmSys.free(p);
        }
    }

    static byte[] strerror(int errno) {
        return CvmSys.message(errno).getBytes(java.nio.charset.StandardCharsets.ISO_8859_1);
    }

    static int posix_fadvise(int fd, long offset, long len, int advice) {
        return 0;
    }

    /** The JDK copies through a buffer when this answers "unsupported" (IOStatus). */
    static int directCopy0(int to, int from, long cancel) {
        return -6;
    }

    static void bufferedCopy0(int to, int from, long buf, int size, long cancel) throws UnixException {
        for (int n; (n = read0(from, buf, size)) > 0; ) {
            for (int done = 0; done < n; ) {
                done += write0(to, buf + done, n - done);
            }
        }
    }
}
