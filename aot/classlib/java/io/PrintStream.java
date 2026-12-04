// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.io;

import java.nio.charset.Charset;
import java.util.Formatter;
import java.util.Locale;
import java.util.Objects;

// Native-image substitute (aot/src/classlib.rs): the JDK's PrintStream
// writes text through a BufferedWriter and an OutputStreamWriter, which
// would put the charset encoders into every image that prints. This one
// encodes each string at once, so a surrogate pair split over two prints is
// replaced instead of joined.
public class PrintStream extends FilterOutputStream implements Appendable, Closeable {
    private final boolean autoFlush;
    private final Charset charset;
    private boolean trouble;
    private Formatter formatter;
    private boolean closing;

    private PrintStream(Charset charset, OutputStream out, boolean autoFlush) {
        super(Objects.requireNonNull(out, "Null output stream"));
        this.autoFlush = autoFlush;
        this.charset = charset;
    }

    private static Charset toCharset(String name) throws UnsupportedEncodingException {
        Objects.requireNonNull(name, "charsetName");
        try {
            return Charset.forName(name);
        } catch (IllegalArgumentException e) {
            throw new UnsupportedEncodingException(name);
        }
    }

    public PrintStream(OutputStream out) {
        this(out, false);
    }

    public PrintStream(OutputStream out, boolean autoFlush) {
        this(out instanceof PrintStream p ? p.charset : Charset.defaultCharset(), out, autoFlush);
    }

    public PrintStream(OutputStream out, boolean autoFlush, String encoding) throws UnsupportedEncodingException {
        this(toCharset(encoding), out, autoFlush);
    }

    public PrintStream(OutputStream out, boolean autoFlush, Charset charset) {
        this(Objects.requireNonNull(charset, "charset"), out, autoFlush);
    }

    public PrintStream(String fileName) throws FileNotFoundException {
        this(Charset.defaultCharset(), new FileOutputStream(fileName), false);
    }

    public PrintStream(String fileName, String csn) throws FileNotFoundException, UnsupportedEncodingException {
        this(toCharset(csn), new FileOutputStream(fileName), false);
    }

    public PrintStream(String fileName, Charset charset) throws IOException {
        this(Objects.requireNonNull(charset, "charset"), new FileOutputStream(fileName), false);
    }

    public PrintStream(File file) throws FileNotFoundException {
        this(Charset.defaultCharset(), new FileOutputStream(file), false);
    }

    public PrintStream(File file, String csn) throws FileNotFoundException, UnsupportedEncodingException {
        this(toCharset(csn), new FileOutputStream(file), false);
    }

    public PrintStream(File file, Charset charset) throws IOException {
        this(Objects.requireNonNull(charset, "charset"), new FileOutputStream(file), false);
    }

    private void ensureOpen() throws IOException {
        if (out == null) {
            throw new IOException("Stream closed");
        }
    }

    public void flush() {
        synchronized (this) {
            try {
                ensureOpen();
                out.flush();
            } catch (IOException x) {
                trouble = true;
            }
        }
    }

    public void close() {
        synchronized (this) {
            if (!closing) {
                closing = true;
                try {
                    out.close();
                } catch (IOException x) {
                    trouble = true;
                }
                out = null;
            }
        }
    }

    public boolean checkError() {
        if (out != null) {
            flush();
        }
        if (out instanceof PrintStream ps) {
            return ps.checkError();
        }
        return trouble;
    }

    protected void setError() {
        trouble = true;
    }

    protected void clearError() {
        trouble = false;
    }

    public void write(int b) {
        synchronized (this) {
            try {
                ensureOpen();
                out.write(b);
                if (b == '\n' && autoFlush) {
                    out.flush();
                }
            } catch (InterruptedIOException x) {
                Thread.currentThread().interrupt();
            } catch (IOException x) {
                trouble = true;
            }
        }
    }

    public void write(byte[] buf, int off, int len) {
        synchronized (this) {
            try {
                ensureOpen();
                out.write(buf, off, len);
                if (autoFlush) {
                    out.flush();
                }
            } catch (InterruptedIOException x) {
                Thread.currentThread().interrupt();
            } catch (IOException x) {
                trouble = true;
            }
        }
    }

    public void write(byte[] buf) throws IOException {
        this.write(buf, 0, buf.length);
    }

    public void writeBytes(byte[] buf) {
        this.write(buf, 0, buf.length);
    }

    /** Text reaches `out` through `write(byte[], int, int)`, which a subclass may override. */
    private void text(String s) {
        byte[] b = s.getBytes(charset);
        this.write(b, 0, b.length);
    }

    /**
     * A line; a subclass sees it as `print` and then the line's end, as in the
     * JDK.
     */
    private void line(String s) {
        if (getClass() == PrintStream.class) {
            text(s.concat(System.lineSeparator()));
        } else {
            synchronized (this) {
                print(s);
                text(System.lineSeparator());
            }
        }
    }

    public void print(boolean b) {
        text(String.valueOf(b));
    }

    public void print(char c) {
        text(String.valueOf(c));
    }

    public void print(int i) {
        text(String.valueOf(i));
    }

    public void print(long l) {
        text(String.valueOf(l));
    }

    public void print(float f) {
        text(String.valueOf(f));
    }

    public void print(double d) {
        text(String.valueOf(d));
    }

    public void print(char[] s) {
        text(new String(s));
    }

    // Not String.valueOf(Object): it would bring every toString into images.

    public void print(String s) {
        text(s == null ? "null" : s);
    }

    public void print(Object obj) {
        text(String.valueOf(obj));
    }

    public void println() {
        text(System.lineSeparator());
    }

    public void println(boolean x) {
        line(String.valueOf(x));
    }

    public void println(char x) {
        line(String.valueOf(x));
    }

    public void println(int x) {
        line(String.valueOf(x));
    }

    public void println(long x) {
        line(String.valueOf(x));
    }

    public void println(float x) {
        line(String.valueOf(x));
    }

    public void println(double x) {
        line(String.valueOf(x));
    }

    public void println(char[] x) {
        line(new String(x));
    }

    public void println(String x) {
        line(x == null ? "null" : x);
    }

    public void println(Object x) {
        line(String.valueOf(x));
    }

    public PrintStream printf(String format, Object... args) {
        return format(format, args);
    }

    public PrintStream printf(Locale l, String format, Object... args) {
        return format(l, format, args);
    }

    public PrintStream format(String format, Object... args) {
        return format(Locale.getDefault(Locale.Category.FORMAT), format, args);
    }

    public PrintStream format(Locale l, String format, Object... args) {
        synchronized (this) {
            if (formatter == null || formatter.locale() != l) {
                formatter = new Formatter(this, l);
            }
            formatter.format(l, format, args);
        }
        return this;
    }

    public PrintStream append(CharSequence csq) {
        print(String.valueOf(csq));
        return this;
    }

    public PrintStream append(CharSequence csq, int start, int end) {
        return append((csq == null ? "null" : csq).subSequence(start, end));
    }

    public PrintStream append(char c) {
        print(c);
        return this;
    }

    public Charset charset() {
        return charset;
    }
}
