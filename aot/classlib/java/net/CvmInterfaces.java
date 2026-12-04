// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.net;

import jdk.internal.misc.CvmSys;
import jdk.internal.misc.Unsafe;

// Native images: the natives of NetworkInterface (aot/src/classlib.rs,
// NATIVES), over the interface requests of ioctl, which know the interfaces
// with an IPv4 address.
//
// shortcut: no interface addresses with their masks, and no sub-interfaces.
final class CvmInterfaces {
    private static final Unsafe U = Unsafe.getUnsafe();
    private static final int CONFIGURATION = 0x8912;
    private static final int FLAGS = 0x8913;
    private static final int MTU = 0x8921;
    private static final int HARDWARE = 0x8927;
    private static final int INDEX = 0x8933;
    /** struct ifreq: a 16-byte name, then 24 bytes for the answer. */
    private static final int ENTRY = 40;

    private CvmInterfaces() {
    }

    private static int socket() throws SocketException {
        long fd = CvmSys.call(CvmSys.SOCKET, 2, 2 | 0x80000, 0);
        if (fd < 0) {
            throw new SocketException(CvmSys.message((int) -fd));
        }
        return (int) fd;
    }

    /** The answer to `request` about `name`: 24 bytes, or null. */
    private static byte[] ask(int request, String name) throws SocketException {
        int fd = socket();
        long p = CvmSys.alloc(ENTRY);
        try {
            byte[] n = name.getBytes();
            CvmSys.copyOut(n, 0, p, Math.min(n.length, 15));
            if (CvmSys.call(CvmSys.IOCTL, fd, request, p) < 0) {
                return null;
            }
            byte[] out = new byte[24];
            CvmSys.copyIn(p + 16, out, 0, 24);
            return out;
        } finally {
            CvmSys.free(p);
            CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
        }
    }

    private static int number(int request, String name) throws SocketException {
        byte[] b = ask(request, name);
        return b == null ? 0 : (b[0] & 0xFF) | (b[1] & 0xFF) << 8 | (b[2] & 0xFF) << 16 | (b[3] & 0xFF) << 24;
    }

    static NetworkInterface[] getAll() throws SocketException {
        int fd = socket();
        long list = CvmSys.alloc(ENTRY * 64L);
        long p = CvmSys.alloc(16);
        try {
            U.putInt(null, p, ENTRY * 64);
            U.putLong(null, p + 8, list);
            if (CvmSys.call(CvmSys.IOCTL, fd, CONFIGURATION, p) < 0) {
                return null;
            }
            int count = U.getInt(null, p) / ENTRY;
            NetworkInterface[] all = new NetworkInterface[count];
            for (int i = 0; i < count; i++) {
                String name = CvmSys.string(list + ENTRY * i);
                byte[] address = new byte[4];
                CvmSys.copyIn(list + ENTRY * i + 20, address, 0, 4);
                NetworkInterface n = new NetworkInterface(name, number(INDEX, name),
                        new InetAddress[] {InetAddress.getByAddress(address)});
                U.putReference(n, U.objectFieldOffset(NetworkInterface.class, "displayName"), name);
                U.putReference(n, U.objectFieldOffset(NetworkInterface.class, "childs"), new NetworkInterface[0]);
                U.putReference(n, U.objectFieldOffset(NetworkInterface.class, "bindings"), new InterfaceAddress[0]);
                all[i] = n;
            }
            return all;
        } catch (UnknownHostException e) {
            throw new SocketException(e.getMessage());
        } finally {
            CvmSys.free(p);
            CvmSys.free(list);
            CvmSys.call(CvmSys.CLOSE, fd, 0, 0);
        }
    }

    static NetworkInterface getByName0(String name) throws SocketException {
        for (NetworkInterface n : getAll()) {
            if (n.getName().equals(name)) {
                return n;
            }
        }
        return null;
    }

    static NetworkInterface getByIndex0(int index) throws SocketException {
        for (NetworkInterface n : getAll()) {
            if (n.getIndex() == index) {
                return n;
            }
        }
        return null;
    }

    static NetworkInterface getByInetAddress0(InetAddress address) throws SocketException {
        for (NetworkInterface n : getAll()) {
            if (n.getInetAddresses().nextElement().equals(address)) {
                return n;
            }
        }
        return null;
    }

    static boolean boundInetAddress0(InetAddress address) throws SocketException {
        return getByInetAddress0(address) != null;
    }

    private static boolean flag(String name, int flag) throws SocketException {
        return (number(FLAGS, name) & flag) != 0;
    }

    static boolean isUp0(String name, int index) throws SocketException {
        return flag(name, 1);
    }

    static boolean isLoopback0(String name, int index) throws SocketException {
        return flag(name, 8);
    }

    static boolean isP2P0(String name, int index) throws SocketException {
        return flag(name, 0x10);
    }

    static boolean supportsMulticast0(String name, int index) throws SocketException {
        return flag(name, 0x1000);
    }

    static byte[] getMacAddr0(byte[] address, String name, int index) throws SocketException {
        byte[] b = ask(HARDWARE, name);
        if (b == null) {
            return null;
        }
        // struct sockaddr: the family, then the address; all zero is none.
        byte[] mac = java.util.Arrays.copyOfRange(b, 2, 8);
        return java.util.Arrays.equals(mac, new byte[6]) ? null : mac;
    }

    static int getMTU0(String name, int index) throws SocketException {
        return number(MTU, name);
    }
}
