import java.io.FileInputStream;
import java.security.Key;
import java.security.KeyStore;
import java.security.PrivateKey;
import java.security.Signature;
import java.security.interfaces.ECPrivateKey;
import java.security.interfaces.RSAPrivateKey;
import java.util.Arrays;
import javax.net.ssl.KeyManagerFactory;
import javax.net.ssl.X509KeyManager;

// Prints, per PKCS#12 store named on the command line, the key interface that
// KeyStore.getKey and a PKIX key manager's getPrivateKey answer with, and
// whether that key signs. Third-party providers (BouncyCastle's PSS signer)
// insist on RSAPrivateKey / ECPrivateKey.
public class PrivateKeyTypesProbe {
    static String kind(Key k) {
        return k instanceof RSAPrivateKey ? "RSAPrivateKey" : k instanceof ECPrivateKey ? "ECPrivateKey" : "other";
    }

    public static final class CustomKm implements javax.net.ssl.KeyManager {}

    public static final class CustomSpi extends javax.net.ssl.KeyManagerFactorySpi {
        protected void engineInit(KeyStore ks, char[] pw) {}
        protected void engineInit(javax.net.ssl.ManagerFactoryParameters p) {}
        protected javax.net.ssl.KeyManager[] engineGetKeyManagers() { return new javax.net.ssl.KeyManager[] {new CustomKm()}; }
    }

    // A provider's own server socket, as BouncyCastle's ProvSSLServerSocket is.
    public static final class ProviderServerSocket extends javax.net.ssl.SSLServerSocket {
        ProviderServerSocket() throws java.io.IOException { super(0); }
        public String[] getEnabledCipherSuites() { return new String[0]; }
        public void setEnabledCipherSuites(String[] s) {}
        public String[] getSupportedCipherSuites() { return new String[0]; }
        public String[] getSupportedProtocols() { return new String[0]; }
        public String[] getEnabledProtocols() { return new String[0]; }
        public void setEnabledProtocols(String[] p) {}
        public void setNeedClientAuth(boolean b) {}
        public boolean getNeedClientAuth() { return false; }
        public void setWantClientAuth(boolean b) {}
        public boolean getWantClientAuth() { return false; }
        public void setUseClientMode(boolean b) {}
        public boolean getUseClientMode() { return false; }
        public void setEnableSessionCreation(boolean b) {}
        public boolean getEnableSessionCreation() { return true; }
    }

    public static void main(String[] args) throws Exception {
        try (ProviderServerSocket own = new ProviderServerSocket()) {
            System.out.println("provider server socket bound=" + own.isBound() + " closed=" + own.isClosed()
                    + " port=" + (own.getLocalPort() > 0));
        }
        java.security.Provider custom = new java.security.Provider("CustomKmf", "1", "") {{
            put("KeyManagerFactory.PKIX", CustomSpi.class.getName());
        }};
        KeyManagerFactory own = KeyManagerFactory.getInstance("PKIX", custom);
        own.init(null, null);
        System.out.println("custom provider getKeyManagers=" + own.getKeyManagers()[0].getClass().getSimpleName());
        char[] pw = "changeit".toCharArray();
        for (String path : args) {
            KeyStore ks = KeyStore.getInstance("PKCS12");
            try (FileInputStream in = new FileInputStream(path)) { ks.load(in, pw); }
            String alias = ks.aliases().nextElement();
            Key stored = ks.getKey(alias, pw);
            KeyManagerFactory kmf = KeyManagerFactory.getInstance("PKIX");
            kmf.init(ks, pw);
            X509KeyManager km = (X509KeyManager) kmf.getKeyManagers()[0];
            PrivateKey managed = km.getPrivateKey(km.chooseServerAlias(stored.getAlgorithm(), null, null));
            Signature s = Signature.getInstance(stored.getAlgorithm().equals("EC") ? "SHA256withECDSA" : "SHA256withRSA");
            s.initSign(managed);
            s.update(new byte[3]);
            byte[] sig = s.sign();
            s.initVerify(ks.getCertificate(alias).getPublicKey());
            s.update(new byte[3]);
            javax.net.ssl.TrustManagerFactory tmf = javax.net.ssl.TrustManagerFactory.getInstance("PKIX", "SunJSSE");
            tmf.init(ks);
            System.out.println(stored.getAlgorithm() + " getKey=" + kind(stored) + " getPrivateKey=" + kind(managed)
                    + " sameEncoding=" + Arrays.equals(stored.getEncoded(), managed.getEncoded()) + " verifies=" + s.verify(sig)
                    + " sunJsseTrustManagers=" + tmf.getTrustManagers().length);
        }
    }
}
