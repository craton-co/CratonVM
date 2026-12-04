import java.math.BigInteger;
import java.nio.charset.StandardCharsets;
import java.security.KeyFactory;
import java.security.KeyPair;
import java.security.KeyPairGenerator;
import java.security.MessageDigest;
import java.security.NoSuchAlgorithmException;
import java.security.SecureRandom;
import java.security.Signature;
import java.security.spec.ECGenParameterSpec;
import java.security.spec.RSAPublicKeySpec;
import java.security.spec.X509EncodedKeySpec;
import java.util.HexFormat;
import javax.crypto.AEADBadTagException;
import javax.crypto.Cipher;
import javax.crypto.KeyAgreement;
import javax.crypto.KeyGenerator;
import javax.crypto.Mac;
import javax.crypto.SecretKeyFactory;
import javax.crypto.spec.GCMParameterSpec;
import javax.crypto.spec.IvParameterSpec;
import javax.crypto.spec.PBEKeySpec;
import javax.crypto.spec.SecretKeySpec;

/** Digests, MACs, ciphers, key derivation, signatures and key agreement. */
public class Crypto {
    static String hex(byte[] b) {
        return HexFormat.of().formatHex(b);
    }

    public static void main(String[] args) throws Exception {
        byte[] text = "some text to protect".getBytes(StandardCharsets.UTF_8);
        for (String a : new String[] {"MD5", "SHA-1", "SHA-224", "SHA-384", "SHA-512/256", "SHA3-256"}) {
            System.out.println(a + " " + hex(MessageDigest.getInstance(a).digest(text)));
        }
        SecretKeySpec key = new SecretKeySpec("0123456789abcdef".getBytes(), "AES");
        Mac mac = Mac.getInstance("HmacSHA256");
        mac.init(key);
        System.out.println(hex(mac.doFinal(text)));
        Cipher cbc = Cipher.getInstance("AES/CBC/PKCS5Padding");
        cbc.init(Cipher.ENCRYPT_MODE, key, new IvParameterSpec(new byte[16]));
        byte[] sealed = cbc.doFinal(text);
        cbc.init(Cipher.DECRYPT_MODE, key, new IvParameterSpec(new byte[16]));
        System.out.println(hex(sealed) + " " + new String(cbc.doFinal(sealed)));
        Cipher gcm = Cipher.getInstance("AES/GCM/NoPadding");
        gcm.init(Cipher.ENCRYPT_MODE, key, new GCMParameterSpec(128, new byte[12]));
        gcm.updateAAD("header".getBytes());
        byte[] tagged = gcm.doFinal(text);
        System.out.println(hex(tagged));
        tagged[0] ^= 1;
        gcm.init(Cipher.DECRYPT_MODE, key, new GCMParameterSpec(128, new byte[12]));
        gcm.updateAAD("header".getBytes());
        try {
            gcm.doFinal(tagged);
        } catch (AEADBadTagException e) {
            System.out.println(e.getMessage());
        }
        System.out.println(hex(SecretKeyFactory.getInstance("PBKDF2WithHmacSHA256")
                .generateSecret(new PBEKeySpec("password".toCharArray(), "salt".getBytes(), 1000, 256)).getEncoded()));
        KeyGenerator keys = KeyGenerator.getInstance("AES");
        keys.init(256);
        System.out.println(keys.generateKey().getEncoded().length);

        KeyPairGenerator rsa = KeyPairGenerator.getInstance("RSA");
        rsa.initialize(1024);
        KeyPair pair = rsa.generateKeyPair();
        Signature sign = Signature.getInstance("SHA256withRSA");
        sign.initSign(pair.getPrivate());
        sign.update(text);
        byte[] signature = sign.sign();
        sign.initVerify(KeyFactory.getInstance("RSA").generatePublic(
                new X509EncodedKeySpec(pair.getPublic().getEncoded())));
        sign.update(text);
        System.out.println(signature.length + " " + sign.verify(signature));
        System.out.println(KeyFactory.getInstance("RSA").generatePublic(
                new RSAPublicKeySpec(BigInteger.ONE.shiftLeft(1024).subtract(BigInteger.valueOf(105)),
                        BigInteger.valueOf(65537))).getFormat());

        KeyPairGenerator ec = KeyPairGenerator.getInstance("EC");
        ec.initialize(new ECGenParameterSpec("secp256r1"));
        KeyPair a = ec.generateKeyPair();
        KeyPair b = ec.generateKeyPair();
        KeyAgreement one = KeyAgreement.getInstance("ECDH");
        one.init(a.getPrivate());
        one.doPhase(b.getPublic(), true);
        KeyAgreement two = KeyAgreement.getInstance("ECDH");
        two.init(b.getPrivate());
        two.doPhase(a.getPublic(), true);
        System.out.println(MessageDigest.isEqual(one.generateSecret(), two.generateSecret()));
        Signature ecdsa = Signature.getInstance("SHA256withECDSA");
        ecdsa.initSign(a.getPrivate());
        ecdsa.update(text);
        byte[] s = ecdsa.sign();
        ecdsa.initVerify(a.getPublic());
        ecdsa.update(text);
        System.out.println(ecdsa.verify(s));
        System.out.println(SecureRandom.getInstance("SHA1PRNG").getAlgorithm() + " "
                + (new SecureRandom().nextLong() != new SecureRandom().nextLong()));
        try {
            MessageDigest.getInstance("NONE-1");
        } catch (NoSuchAlgorithmException e) {
            System.out.println(e.getMessage());
        }
    }
}
