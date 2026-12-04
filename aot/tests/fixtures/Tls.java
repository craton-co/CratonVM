import com.sun.net.httpserver.HttpsConfigurator;
import com.sun.net.httpserver.HttpsServer;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.security.KeyStore;
import java.security.cert.X509Certificate;
import java.util.Arrays;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import javax.net.ssl.HttpsURLConnection;
import javax.net.ssl.KeyManagerFactory;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLException;
import javax.net.ssl.SSLParameters;
import javax.net.ssl.SSLServerSocket;
import javax.net.ssl.SSLSession;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509TrustManager;

// TLS both ways inside one program. Tls.p12, which the test makes with
// keytool, holds a self-signed certificate for localhost.
public class Tls {
    static final char[] PASSWORD = "changeit".toCharArray();

    static SSLContext context() throws Exception {
        KeyStore store = KeyStore.getInstance("PKCS12");
        try (InputStream in = Tls.class.getResourceAsStream("Tls.p12")) {
            store.load(in, PASSWORD);
        }
        KeyManagerFactory keys = KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm());
        keys.init(store, PASSWORD);
        KeyStore trusted = KeyStore.getInstance("PKCS12");
        trusted.load(null, null);
        trusted.setCertificateEntry("me", store.getCertificate("localhost"));
        TrustManagerFactory trust = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm());
        trust.init(trusted);
        SSLContext c = SSLContext.getInstance("TLS");
        c.init(keys.getKeyManagers(), trust.getTrustManagers(), null);
        return c;
    }

    static void echo(SSLServerSocket server) throws IOException {
        try (SSLSocket s = (SSLSocket) server.accept()) {
            DataInputStream in = new DataInputStream(s.getInputStream());
            DataOutputStream out = new DataOutputStream(s.getOutputStream());
            byte[] b = new byte[in.readInt()];
            in.readFully(b);
            for (int i = 0; i < b.length; i++) {
                b[i] ^= 1;
            }
            out.writeInt(b.length);
            out.write(b);
            out.flush();
            in.read();
        }
    }

    static void talk(ExecutorService pool, SSLContext server, SSLContext client, String protocol, boolean mutual,
            String name) throws Exception {
        try (SSLServerSocket listen = (SSLServerSocket) server.getServerSocketFactory()
                .createServerSocket(0, 10, InetAddress.getLoopbackAddress())) {
            listen.setNeedClientAuth(mutual);
            Future<?> done = pool.submit(() -> {
                echo(listen);
                return null;
            });
            try (SSLSocket s = (SSLSocket) client.getSocketFactory().createSocket(InetAddress.getLoopbackAddress(),
                    listen.getLocalPort())) {
                SSLParameters p = s.getSSLParameters();
                p.setProtocols(new String[] {protocol});
                p.setEndpointIdentificationAlgorithm(name == null ? null : "HTTPS");
                s.setSSLParameters(p);
                s.startHandshake();
                SSLSession session = s.getSession();
                byte[] b = new byte[300000];
                Arrays.fill(b, (byte) 6);
                DataOutputStream out = new DataOutputStream(s.getOutputStream());
                out.writeInt(b.length);
                out.write(b);
                out.flush();
                DataInputStream in = new DataInputStream(s.getInputStream());
                byte[] r = new byte[in.readInt()];
                in.readFully(r);
                X509Certificate peer = (X509Certificate) session.getPeerCertificates()[0];
                System.out.println(session.getProtocol() + " " + session.getCipherSuite() + " "
                        + peer.getSubjectX500Principal() + " " + r.length + " " + r[0] + r[r.length - 1] + " "
                        + (session.getLocalCertificates() != null));
            } catch (SSLException e) {
                System.out.println(protocol + " " + e.getClass().getSimpleName() + ": " + e.getMessage());
            }
            try {
                done.get();
            } catch (Exception e) {
                System.out.println("server " + (e.getCause() instanceof SSLException));
            }
        }
    }

    static void https(ExecutorService pool, SSLContext c) throws Exception {
        HttpsServer web = HttpsServer.create(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 0);
        web.setHttpsConfigurator(new HttpsConfigurator(c));
        web.setExecutor(pool);
        web.createContext("/", x -> {
            byte[] b = ("you asked for " + x.getRequestURI() + " " + new String(x.getRequestBody().readAllBytes(),
                    StandardCharsets.UTF_8)).getBytes(StandardCharsets.UTF_8);
            x.sendResponseHeaders(200, b.length);
            x.getResponseBody().write(b);
            x.close();
        });
        web.start();
        String at = "https://localhost:" + web.getAddress().getPort();
        HttpsURLConnection u = (HttpsURLConnection) URI.create(at + "/old").toURL().openConnection();
        u.setSSLSocketFactory(c.getSocketFactory());
        System.out.println(u.getResponseCode() + " " + new String(u.getInputStream().readAllBytes(), StandardCharsets.UTF_8)
                + " " + u.getCipherSuite());
        try (HttpClient http = HttpClient.newBuilder().sslContext(c).build()) {
            HttpResponse<String> r = http.send(HttpRequest.newBuilder(URI.create(at + "/new"))
                    .POST(HttpRequest.BodyPublishers.ofString("with a body")).build(), HttpResponse.BodyHandlers.ofString());
            System.out.println(r.statusCode() + " " + r.version() + " " + r.body());
        }
        web.stop(0);
    }

    public static void main(String[] args) throws Exception {
        SSLContext c = context();
        ExecutorService pool = Executors.newCachedThreadPool();
        talk(pool, c, c, "TLSv1.3", false, null);
        talk(pool, c, c, "TLSv1.2", false, null);
        talk(pool, c, c, "TLSv1.3", true, "localhost");
        talk(pool, c, c, "TLSv1.2", true, null);
        talk(pool, c, SSLContext.getDefault(), "TLSv1.3", false, null);
        https(pool, c);
        pool.shutdown();
        TrustManagerFactory f = TrustManagerFactory.getInstance("PKIX");
        f.init((KeyStore) null);
        System.out.println("well-known authorities "
                + (((X509TrustManager) f.getTrustManagers()[0]).getAcceptedIssuers().length > 50));
    }
}
