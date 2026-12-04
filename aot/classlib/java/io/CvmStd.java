// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.io;

import jdk.internal.misc.CvmSys;

// Native images: what System.out and System.err write to. Smaller than a
// FileOutputStream, whose channels and cleaners every image would carry.
public final class CvmStd extends OutputStream {
    private final int fd;

    public CvmStd(int fd) {
        this.fd = fd;
    }

    public void write(int b) throws IOException {
        write(new byte[] {(byte) b}, 0, 1);
    }

    public void write(byte[] b, int off, int len) throws IOException {
        CvmIO.write(fd, b, off, len);
    }

    /** What System.in reads from. */
    public static final class In extends InputStream {
        public int read() throws IOException {
            byte[] b = new byte[1];
            return read(b, 0, 1) < 0 ? -1 : b[0] & 0xFF;
        }

        public int read(byte[] b, int off, int len) throws IOException {
            return CvmIO.read(0, b, off, len);
        }

        public int available() throws IOException {
            return CvmIO.available(0);
        }
    }
}
