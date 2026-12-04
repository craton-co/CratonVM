// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;

// Classpath resources registered in
// META-INF/native-image/resources/reachability-metadata.json, read through
// Class and ClassLoader lookups with HotSpot's name resolution.
public class Resources {
    public static void main(String[] args) throws Exception {
        try (InputStream in = Resources.class.getResourceAsStream("/res/greeting.txt")) {
            String text = new String(in.readAllBytes(), StandardCharsets.UTF_8);
            System.out.println(text.length() + " " + (int) text.charAt(1) + " " + (int) text.charAt(7) + " "
                    + text.lines().map(String::length).toList() + " " + text.substring(9));
        }
        try (InputStream in = Resources.class.getResourceAsStream("res/nested/deep.txt")) {
            System.out.println(new String(in.readAllBytes(), StandardCharsets.UTF_8).strip());
        }

        ClassLoader loader = Resources.class.getClassLoader();
        System.out.println((loader != null) + " " + (ClassLoader.getSystemClassLoader() == loader) + " "
                + (Thread.currentThread().getContextClassLoader() == loader) + " " + String.class.getClassLoader()
                + " " + (loader.getParent() != null) + " " + loader.getName());
        try (InputStream in = loader.getResourceAsStream("res/data.bin")) {
            System.out.println(in.available() + " " + in.read() + " " + in.read() + " " + in.skip(1));
            byte[] buf = new byte[8];
            int n = in.read(buf, 0, 2);
            System.out.println(n + " " + Arrays.toString(Arrays.copyOf(buf, n)) + " " + in.available());
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            System.out.println(in.transferTo(out) + " " + Arrays.toString(out.toByteArray()) + " " + in.read());
        }
        System.out.println(loader.getResourceAsStream("/res/data.bin"));
        System.out.println(Resources.class.getResourceAsStream("missing.txt"));
        try (InputStream in = ClassLoader.getSystemResourceAsStream("res/greeting.txt")) {
            System.out.println(in.readAllBytes().length);
        }
        System.out.println(loader.loadClass("Resources") == Resources.class);
        try {
            loader.loadClass("NoSuchClass");
        } catch (ClassNotFoundException e) {
            System.out.println("ClassNotFoundException " + e.getMessage());
        }
    }
}
