// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package jdk.internal.util;

// Native-image substitute (aot/src/classlib.rs): HotSpot reads these from
// the system properties at startup; an image fixes them for its target,
// Linux x86-64 with UTF-8, and the default locale `en`, as HotSpot picks
// under the C locale.
//
// shortcut: the locale does not follow LANG; that comes with an image
// property table read at startup.
public final class StaticProperty {
    public static final String USER_LANGUAGE;
    public static final String USER_LANGUAGE_DISPLAY;
    public static final String USER_LANGUAGE_FORMAT;
    public static final String USER_SCRIPT;
    public static final String USER_SCRIPT_DISPLAY;
    public static final String USER_SCRIPT_FORMAT;
    public static final String USER_COUNTRY;
    public static final String USER_COUNTRY_DISPLAY;
    public static final String USER_COUNTRY_FORMAT;
    public static final String USER_VARIANT;
    public static final String USER_VARIANT_DISPLAY;
    public static final String USER_VARIANT_FORMAT;
    public static final String USER_EXTENSIONS;
    public static final String USER_EXTENSIONS_DISPLAY;
    public static final String USER_EXTENSIONS_FORMAT;
    public static final String USER_REGION;

    static {
        // Assigned here rather than as constants so getstatic reads them.
        USER_LANGUAGE = "en";
        USER_SCRIPT = "";
        USER_COUNTRY = "";
        USER_VARIANT = "";
        USER_EXTENSIONS = "";
        USER_LANGUAGE_DISPLAY = USER_LANGUAGE;
        USER_LANGUAGE_FORMAT = USER_LANGUAGE;
        USER_SCRIPT_DISPLAY = USER_SCRIPT;
        USER_SCRIPT_FORMAT = USER_SCRIPT;
        USER_COUNTRY_DISPLAY = USER_COUNTRY;
        USER_COUNTRY_FORMAT = USER_COUNTRY;
        USER_VARIANT_DISPLAY = USER_VARIANT;
        USER_VARIANT_FORMAT = USER_VARIANT;
        USER_EXTENSIONS_DISPLAY = USER_EXTENSIONS;
        USER_EXTENSIONS_FORMAT = USER_EXTENSIONS;
        USER_REGION = null;
    }

    private StaticProperty() {
    }

    public static String javaHome() {
        return System.getProperty("java.home");
    }

    public static String userHome() {
        return System.getProperty("user.home");
    }

    public static String userDir() {
        return System.getProperty("user.dir");
    }

    public static String userName() {
        return System.getProperty("user.name");
    }

    public static String javaLibraryPath() {
        return System.getProperty("java.library.path");
    }

    public static String javaIoTmpDir() {
        return "/tmp";
    }

    public static String sunBootLibraryPath() {
        return System.getProperty("sun.boot.library.path");
    }

    public static String jdkSerialFilter() {
        return null;
    }

    public static String jdkSerialFilterFactory() {
        return null;
    }

    public static String nativeEncoding() {
        return "UTF-8";
    }

    public static String fileEncoding() {
        return "UTF-8";
    }

    public static String javaPropertiesDate() {
        return null;
    }

    public static String jnuEncoding() {
        return "UTF-8";
    }

    public static String javaLocaleUseOldISOCodes() {
        return "";
    }

    public static String osName() {
        return "Linux";
    }

    public static String osArch() {
        return "amd64";
    }

    public static String osVersion() {
        return System.getProperty("os.version");
    }
}
