import jakarta.servlet.AsyncContext;
import jakarta.servlet.Filter;
import jakarta.servlet.FilterChain;
import jakarta.servlet.ServletException;
import jakarta.servlet.ServletRequest;
import jakarta.servlet.ServletResponse;
import jakarta.servlet.http.Cookie;
import jakarta.servlet.http.HttpServlet;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletResponse;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.TreeMap;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.logging.LogManager;
import java.util.stream.Stream;
import java.util.zip.GZIPInputStream;
import org.apache.catalina.Context;
import org.apache.catalina.connector.Connector;
import org.apache.catalina.servlets.DefaultServlet;
import org.apache.catalina.startup.Tomcat;
import org.apache.coyote.http11.AbstractHttp11Protocol;
import org.apache.tomcat.util.descriptor.web.FilterDef;
import org.apache.tomcat.util.descriptor.web.FilterMap;
import org.apache.tomcat.util.modeler.Registry;

/** An embedded Tomcat: servlets, a filter, sessions, async requests, errors, compression. */
public class TomcatMain {
    static final AtomicInteger FILTERED = new AtomicInteger();

    static class Hello extends HttpServlet {
        @Override
        protected void doGet(HttpServletRequest q, HttpServletResponse r) throws IOException {
            r.setContentType("text/plain;charset=UTF-8");
            r.addCookie(new Cookie("seen", "yes"));
            r.getWriter().print("Hello, " + q.getParameter("name") + " é " + q.getServletPath() + " "
                    + q.getHeader("X-Test"));
        }
    }

    static class Echo extends HttpServlet {
        @Override
        protected void doPost(HttpServletRequest q, HttpServletResponse r) throws IOException {
            BufferedReader in = q.getReader();
            StringBuilder body = new StringBuilder();
            for (int c; (c = in.read()) != -1; ) {
                body.append((char) c);
            }
            r.setContentType("text/plain;charset=UTF-8");
            r.getWriter().print("POST:" + body);
        }
    }

    static class Counter extends HttpServlet {
        @Override
        protected void doGet(HttpServletRequest q, HttpServletResponse r) throws IOException {
            Integer n = (Integer) q.getSession().getAttribute("n");
            q.getSession().setAttribute("n", n == null ? 1 : n + 1);
            r.getWriter().print("visit " + q.getSession().getAttribute("n"));
        }
    }

    static class Later extends HttpServlet {
        @Override
        protected void doGet(HttpServletRequest q, HttpServletResponse r) {
            AsyncContext a = q.startAsync();
            a.start(() -> {
                try {
                    a.getResponse().getWriter().print("later " + a.getRequest().getAttribute("filter"));
                } catch (IOException e) {
                    e.printStackTrace();
                }
                a.complete();
            });
        }
    }

    static class Big extends HttpServlet {
        @Override
        protected void doGet(HttpServletRequest q, HttpServletResponse r) throws IOException {
            r.setContentType("text/plain");
            for (int i = 0; i < 5000; i++) {
                r.getOutputStream().print("line " + i + "\n");
            }
        }
    }

    static class Broken extends HttpServlet {
        @Override
        protected void doGet(HttpServletRequest q, HttpServletResponse r) throws ServletException {
            throw new ServletException("broken on purpose");
        }
    }

    static class Counting implements Filter {
        @Override
        public void doFilter(ServletRequest q, ServletResponse r, FilterChain chain)
                throws IOException, ServletException {
            FILTERED.incrementAndGet();
            q.setAttribute("filter", "filtered");
            chain.doFilter(q, r);
        }
    }

    record Answer(String status, TreeMap<String, String> headers, byte[] body) {
    }

    static String line(InputStream in) throws IOException {
        ByteArrayOutputStream b = new ByteArrayOutputStream();
        for (int c; (c = in.read()) != '\n'; ) {
            if (c == -1) {
                throw new IOException("closed after " + b);
            }
            if (c != '\r') {
                b.write(c);
            }
        }
        return b.toString(StandardCharsets.ISO_8859_1);
    }

    static Answer call(Socket s, String method, String path, String headers, String body) throws IOException {
        byte[] bytes = body.getBytes(StandardCharsets.UTF_8);
        s.getOutputStream().write((method + " " + path + " HTTP/1.1\r\nHost: localhost\r\n" + headers
                + (bytes.length > 0 ? "Content-Length: " + bytes.length + "\r\n" : "") + "\r\n" + body)
                .getBytes(StandardCharsets.UTF_8));
        InputStream in = s.getInputStream();
        String status = line(in);
        TreeMap<String, String> h = new TreeMap<>();
        for (String l; !(l = line(in)).isEmpty(); ) {
            h.put(l.substring(0, l.indexOf(':')).toLowerCase(), l.substring(l.indexOf(':') + 1).trim());
        }
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        if (h.containsKey("content-length")) {
            out.write(in.readNBytes(Integer.parseInt(h.get("content-length"))));
        } else if ("chunked".equals(h.get("transfer-encoding"))) {
            for (int n; (n = Integer.parseInt(line(in), 16)) > 0; ) {
                out.write(in.readNBytes(n));
                line(in);
            }
            line(in);
        }
        h.remove("date");
        return new Answer(status, h, out.toByteArray());
    }

    static void show(Answer a) {
        TreeMap<String, String> h = new TreeMap<>(a.headers);
        h.computeIfPresent("set-cookie", (k, v) -> v.replaceAll("JSESSIONID=\\w+", "JSESSIONID=*"));
        System.out.println(a.status + " " + h + " " + new String(a.body, StandardCharsets.UTF_8));
    }

    static void add(Context c, String name, HttpServlet s) {
        Tomcat.addServlet(c, name, s).setAsyncSupported(true);
        c.addServletMappingDecoded("/" + name, name);
    }

    public static void main(String[] args) throws Exception {
        // Log lines carry the time.
        LogManager.getLogManager().reset();
        // As Spring Boot does unless asked for JMX.
        Registry.disableRegistry();
        Path base = Files.createTempDirectory("native-image-tomcat");
        Files.writeString(base.resolve("static.txt"), "a static file\n");
        Tomcat tomcat = new Tomcat();
        tomcat.setBaseDir(base.toString());
        Connector connector = new Connector();
        connector.setPort(0);
        AbstractHttp11Protocol<?> protocol = (AbstractHttp11Protocol<?>) connector.getProtocolHandler();
        protocol.setCompression("on");
        protocol.setAddress(InetAddress.getLoopbackAddress());
        tomcat.setConnector(connector);
        Context context = tomcat.addContext("", base.toString());
        add(context, "hello", new Hello());
        add(context, "echo", new Echo());
        add(context, "counter", new Counter());
        add(context, "later", new Later());
        add(context, "big", new Big());
        add(context, "broken", new Broken());
        Tomcat.addServlet(context, "default", new DefaultServlet());
        context.addServletMappingDecoded("/", "default");
        FilterDef def = new FilterDef();
        def.setFilterName("counting");
        def.setFilter(new Counting());
        def.setAsyncSupported("true");
        context.addFilterDef(def);
        FilterMap map = new FilterMap();
        map.setFilterName("counting");
        map.addURLPattern("/*");
        context.addFilterMap(map);
        tomcat.start();
        int port = connector.getLocalPort();

        try (Socket s = new Socket(InetAddress.getLoopbackAddress(), port)) {
            show(call(s, "GET", "/hello?name=T%C3%B6m", "X-Test: 1\r\n", ""));
            show(call(s, "POST", "/echo", "Content-Type: text/plain;charset=UTF-8\r\n", "some über text"));
            Answer first = call(s, "GET", "/counter", "", "");
            show(first);
            String cookie = first.headers.get("set-cookie").split(";")[0];
            show(call(s, "GET", "/counter", "Cookie: " + cookie + "\r\n", ""));
            show(call(s, "GET", "/later", "", ""));
            Answer big = call(s, "GET", "/big", "Accept-Encoding: gzip\r\n", "");
            System.out.println(big.status + " " + big.headers + " " + new GZIPInputStream(
                    new java.io.ByteArrayInputStream(big.body)).readAllBytes().length);
            Answer file = call(s, "GET", "/static.txt", "", "");
            System.out.println(file.status + " " + file.headers.keySet() + " " + new String(file.body));
            Answer missing = call(s, "GET", "/nowhere", "", "");
            System.out.println(missing.status + " " + new String(missing.body).contains("Not Found"));
        }
        try (Socket s = new Socket(InetAddress.getLoopbackAddress(), port)) {
            Answer broken = call(s, "GET", "/broken", "", "");
            String text = new String(broken.body);
            System.out.println(broken.status + " " + text.contains("broken on purpose") + " "
                    + text.contains("TomcatMain$Broken.doGet"));
        }

        try (ExecutorService clients = Executors.newFixedThreadPool(20)) {
            List<Future<Integer>> results = new ArrayList<>();
            for (int c = 0; c < 20; c++) {
                int id = c;
                results.add(clients.submit(() -> {
                    int good = 0;
                    try (Socket s = new Socket(InetAddress.getLoopbackAddress(), port)) {
                        for (int i = 0; i < 90; i++) {
                            String text = "client " + id + " request " + i;
                            good += new String(call(s, "POST", "/echo", "", text).body).equals("POST:" + text) ? 1 : 0;
                        }
                    }
                    return good;
                }));
            }
            int good = 0;
            for (Future<Integer> r : results) {
                good += r.get();
            }
            System.out.println(good + " of 1800 answers right, " + FILTERED.get() + " filtered");
        }
        tomcat.stop();
        tomcat.destroy();
        try (Stream<Path> files = Files.walk(base)) {
            files.sorted(Comparator.reverseOrder()).map(Path::toFile).forEach(File::delete);
        }
        System.out.println("stopped " + Files.exists(base));
    }
}
