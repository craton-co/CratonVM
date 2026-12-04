// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company
package java.lang;

import java.util.ResourceBundle;

// Native images: what System.getLogger answers, informational messages and
// above on System.err.
//
// shortcut: no LoggerFinder services, and no date and caller in front of a
// message; the JDK's loggers bring java.util.logging or its own formatting.
final class CvmLogger implements System.Logger {
    private final String name;

    CvmLogger(String name) {
        this.name = name;
    }

    public String getName() {
        return name;
    }

    public boolean isLoggable(Level level) {
        return level != Level.OFF && level.getSeverity() >= Level.INFO.getSeverity();
    }

    public void log(Level level, ResourceBundle bundle, String msg, Throwable thrown) {
        if (isLoggable(level)) {
            System.err.println(level.getName() + ": " + msg);
            if (thrown != null) {
                thrown.printStackTrace();
            }
        }
    }

    public void log(Level level, ResourceBundle bundle, String format, Object... params) {
        if (isLoggable(level)) {
            String msg = format;
            for (int i = 0; params != null && i < params.length; i++) {
                msg = msg.replace("{" + i + "}", String.valueOf(params[i]));
            }
            System.err.println(level.getName() + ": " + msg);
        }
    }

    /** DefaultLoggerFinder: a program's loggers come from its own log manager. */
    static boolean isSystem(Module m) {
        return false;
    }
}
