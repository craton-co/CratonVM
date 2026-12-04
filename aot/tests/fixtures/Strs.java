// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

// java.lang.String, StringBuilder and number formatting from real java.base.
public class Strs {
    static String twice(CharSequence cs) {
        return cs.toString() + cs.length();
    }

    /** Broken and whole text in `cs`, both ways, as hash codes. */
    static void coding(java.nio.charset.Charset cs) {
        byte[] bytes = {0, 0, 0x41, (byte) 0xD8, (byte) 0xDC, (byte) 0xFE, (byte) 0xFF, 1, 0x10};
        char[] chars = {'a', '\uD83D', '\uDE00', '\uFEFF', '\u00e9', '\u20ac'};
        int seed = 1;
        int decoded = 0;
        int encoded = 0;
        for (int i = 0; i < 20000; i++) {
            byte[] b = new byte[i % 13];
            for (int k = 0; k < b.length; k++) {
                seed = seed * 1103515245 + 12345;
                b[k] = bytes[(seed >>> 16) % bytes.length];
            }
            decoded = 31 * decoded + new String(b, cs).hashCode();
            StringBuilder t = new StringBuilder();
            for (int k = 0; k < i % 5; k++) {
                seed = seed * 1103515245 + 12345;
                t.append(chars[(seed >>> 16) % chars.length]);
            }
            for (byte e : t.toString().getBytes(cs)) {
                encoded = 31 * encoded + e;
            }
        }
        System.out.println(cs + " " + decoded + " " + encoded);
    }

    public static void main(String[] args) {
        coding(java.nio.charset.StandardCharsets.UTF_8);
        coding(java.nio.charset.StandardCharsets.UTF_16);
        coding(java.nio.charset.StandardCharsets.UTF_16BE);
        coding(java.nio.charset.StandardCharsets.UTF_16LE);
        coding(java.nio.charset.StandardCharsets.UTF_32);
        coding(java.nio.charset.StandardCharsets.UTF_32BE);
        coding(java.nio.charset.StandardCharsets.UTF_32LE);
        String s = "héllo";
        String wide = "a€😀";
        System.out.println(s.length());
        System.out.println(wide.length());
        System.out.println(s.charAt(1));
        System.out.println(wide.charAt(1));
        System.out.println(s.indexOf('l'));
        System.out.println(s.substring(1, 3));
        System.out.println(wide.substring(1));
        System.out.println(s.equals("h" + "éllo".substring(0)));
        System.out.println(s.hashCode());
        System.out.println(wide.hashCode());
        System.out.println(s.compareTo("hello"));
        System.out.println("abc".contains("bc"));
        System.out.println("abc".startsWith("ab"));
        System.out.println(twice(s));
        Object o = wide;
        System.out.println(o instanceof CharSequence);
        System.out.println(o.equals(wide));

        StringBuilder sb = new StringBuilder();
        sb.append("x=").append(42).append(',').append(-7L).append(' ').append(true);
        sb.append(wide).insert(0, '[').append(']');
        System.out.println(sb.toString());
        System.out.println(sb.length());
        System.out.println(sb.reverse().toString());

        System.out.println(Integer.toString(-123));
        System.out.println(Integer.toHexString(255));
        System.out.println(Long.toString(Long.MIN_VALUE));
        System.out.println(String.valueOf(99));
        System.out.println(String.valueOf('c'));
        System.out.println(Integer.parseInt("-4096") + 1);

        int[] a = {3, 1, 2};
        System.out.println(java.util.Arrays.copyOfRange(a, 1, 3).length);
        for (String arg : args) {
            System.out.println(arg.length() + ":" + arg);
        }
        try {
            System.out.println(s.substring(9));
        } catch (StringIndexOutOfBoundsException e) {
            System.out.println(e.toString());
        }
        try {
            System.out.println("abc".charAt(-1));
        } catch (IndexOutOfBoundsException e) {
            System.out.println(e.getMessage());
        }
    }
}
