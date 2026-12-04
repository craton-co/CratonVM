import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicInteger;

/** An HTTP server with one virtual thread per connection, and its clients. */
public class Http {
    static final AtomicInteger SERVED = new AtomicInteger();

    static void serve(Socket socket) {
        try (socket) {
            BufferedReader in = new BufferedReader(
                    new InputStreamReader(socket.getInputStream(), StandardCharsets.ISO_8859_1));
            OutputStream out = socket.getOutputStream();
            String request;
            while ((request = in.readLine()) != null && !request.isEmpty()) {
                int length = 0;
                for (String h; !(h = in.readLine()).isEmpty(); ) {
                    if (h.toLowerCase().startsWith("content-length:")) {
                        length = Integer.parseInt(h.substring(15).trim());
                    }
                }
                char[] body = new char[length];
                for (int n = 0; n < length; ) {
                    n += in.read(body, n, length - n);
                }
                String[] parts = request.split(" ");
                String answer = switch (parts[1]) {
                    case "/hello" -> "Hello from " + (Thread.currentThread().isVirtual() ? "a virtual" : "an OS")
                            + " thread";
                    case "/echo" -> parts[0] + ":" + new String(body);
                    default -> "no " + parts[1];
                };
                byte[] bytes = answer.getBytes(StandardCharsets.UTF_8);
                String status = answer.startsWith("no ") ? "404 Not Found" : "200 OK";
                out.write(("HTTP/1.1 " + status + "\r\nContent-Length: " + bytes.length + "\r\n\r\n")
                        .getBytes(StandardCharsets.ISO_8859_1));
                out.write(bytes);
                SERVED.incrementAndGet();
            }
        } catch (IOException e) {
            System.out.println("server: " + e);
        }
    }

    static String[] call(BufferedReader in, OutputStream out, String method, String path, String body)
            throws IOException {
        out.write((method + " " + path + " HTTP/1.1\r\nHost: localhost\r\nContent-Length: " + body.length()
                + "\r\n\r\n" + body).getBytes(StandardCharsets.ISO_8859_1));
        String status = in.readLine();
        int length = 0;
        for (String h; !(h = in.readLine()).isEmpty(); ) {
            if (h.startsWith("Content-Length: ")) {
                length = Integer.parseInt(h.substring(16));
            }
        }
        char[] answer = new char[length];
        for (int n = 0; n < length; ) {
            n += in.read(answer, n, length - n);
        }
        return new String[] {status, new String(answer)};
    }

    /** Writing to a peer that has gone is an exception, not the end of the program. */
    static void gone() throws Exception {
        try (ServerSocket server = new ServerSocket(0, 1, InetAddress.getLoopbackAddress());
                Socket s = new Socket(server.getInetAddress(), server.getLocalPort())) {
            server.accept().close();
            for (int i = 0; i < 50; i++) {
                s.getOutputStream().write(i);
                Thread.sleep(20);
            }
            System.out.println("nobody noticed");
        } catch (IOException e) {
            System.out.println("gone: " + e.getClass().getSimpleName());
        }
    }

    public static void main(String[] args) throws Exception {
        gone();
        try (ServerSocket server = new ServerSocket(0, 100, InetAddress.getLoopbackAddress());
                ExecutorService threads = Executors.newVirtualThreadPerTaskExecutor()) {
            threads.submit(() -> {
                try {
                    while (true) {
                        Socket s = server.accept();
                        threads.submit(() -> serve(s));
                    }
                } catch (IOException closed) {
                    return null;
                }
            });
            try (Socket s = new Socket(server.getInetAddress(), server.getLocalPort())) {
                BufferedReader in = new BufferedReader(
                        new InputStreamReader(s.getInputStream(), StandardCharsets.UTF_8));
                OutputStream out = s.getOutputStream();
                for (String[] r : new String[][] {{"GET", "/hello", ""}, {"POST", "/echo", "some text"},
                    {"GET", "/nowhere", ""}}) {
                    System.out.println(String.join(" | ", call(in, out, r[0], r[1], r[2])));
                }
            }
            List<Future<Integer>> clients = new ArrayList<>();
            for (int c = 0; c < 50; c++) {
                int id = c;
                clients.add(threads.submit(() -> {
                    try (Socket s = new Socket(server.getInetAddress(), server.getLocalPort())) {
                        BufferedReader in = new BufferedReader(
                                new InputStreamReader(s.getInputStream(), StandardCharsets.UTF_8));
                        int good = 0;
                        for (int i = 0; i < 20; i++) {
                            String text = "client " + id + " request " + i;
                            good += call(in, s.getOutputStream(), "PUT", "/echo", text)[1].equals("PUT:" + text)
                                    ? 1 : 0;
                        }
                        return good;
                    }
                }));
            }
            int good = 0;
            for (Future<Integer> f : clients) {
                good += f.get();
            }
            System.out.println(good + " of 1000 answers right, " + SERVED.get() + " requests served");
            server.close();
        }
        try {
            new Socket("localhost", 1).close();
        } catch (IOException e) {
            System.out.println(e);
        }
    }
}
