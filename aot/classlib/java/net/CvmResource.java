// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.net;

import java.io.ByteArrayInputStream;
import java.io.FileNotFoundException;
import java.io.IOException;
import java.io.InputStream;
import jdk.internal.reflect.CvmReflect;

// Native images: URLs of embedded resources, `resource:/name`, as GraalVM's.
public final class CvmResource extends URLStreamHandler {
    private static final CvmResource HANDLER = new CvmResource();

    private CvmResource() {
    }

    /** The URL of resource `name`, or null when the image has none. */
    public static URL of(String name) {
        if (CvmReflect.resource(name) == null) {
            return null;
        }
        try {
            return new URL("resource", "", -1, "/" + name, HANDLER);
        } catch (MalformedURLException e) {
            throw new InternalError(e);
        }
    }

    /** The URLs of every resource `name`: the builder numbers those of later classpath entries (`name#1`). */
    public static java.util.List<URL> all(String name) {
        java.util.List<URL> out = new java.util.ArrayList<>();
        for (URL u = of(name); u != null; u = of(name + "#" + out.size())) {
            out.add(u);
        }
        return out;
    }

    /**
     * URL's protocol handlers (aot/src/classlib.rs, METHODS): the JDK's for the
     * protocols whose connections a program uses, CREATED_BY_NAME, so that naming
     * a URL does not bring every one of them.
     */
    static URLStreamHandler createURLStreamHandler(Object self, String protocol) {
        if (protocol.equals("file")) {
            return new sun.net.www.protocol.file.Handler();
        }
        if (protocol.equals("resource")) {
            return HANDLER;
        }
        try {
            return (URLStreamHandler) CvmReflect.forName("sun.net.www.protocol." + protocol + ".Handler", true)
                    .getDeclaredConstructor().newInstance();
        } catch (ReflectiveOperationException e) {
            return switch (protocol) {
                case "http" -> new Named(80);
                case "https" -> new Named(443);
                case "jar", "jrt", "ftp", "mailto" -> new Named(-1);
                default -> null;
            };
        }
    }

    /** A protocol whose URLs can be named but not opened. */
    private static final class Named extends URLStreamHandler {
        private final int port;

        Named(int port) {
            this.port = port;
        }

        protected int getDefaultPort() {
            return port;
        }

        protected URLConnection openConnection(URL url) throws IOException {
            throw new IOException("the " + url.getProtocol() + " protocol is not in this native image: register sun.net"
                    + ".www.protocol." + url.getProtocol() + ".Handler for reflection");
        }
    }

    protected URLConnection openConnection(URL url) {
        return new URLConnection(url) {
            private byte[] content;

            public void connect() throws IOException {
                if (!connected) {
                    String ref = url.getRef();
                    content = CvmReflect.resource(url.getPath().substring(1) + (ref == null ? "" : "#" + ref));
                    if (content == null) {
                        throw new FileNotFoundException(url.toString());
                    }
                    connected = true;
                }
            }

            public InputStream getInputStream() throws IOException {
                connect();
                return new ByteArrayInputStream(content);
            }

            public long getContentLengthLong() {
                try {
                    connect();
                    return content.length;
                } catch (IOException e) {
                    return -1;
                }
            }
        };
    }
}
