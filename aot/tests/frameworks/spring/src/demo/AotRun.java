// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

package demo;

import java.nio.file.Path;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.context.aot.ContextAotProcessor;
import org.springframework.context.support.GenericApplicationContext;

// Build time only: Spring's ahead-of-time processing of SpringMain.
public class AotRun extends ContextAotProcessor {
    AotRun(Settings s) {
        super(SpringMain.class, s);
    }

    @Override
    protected GenericApplicationContext prepareApplicationContext(Class<?> application) {
        AnnotationConfigApplicationContext c = new AnnotationConfigApplicationContext();
        c.register(SpringMain.App.class);
        return c;
    }

    public static void main(String[] a) {
        Settings s = Settings.builder().sourceOutput(Path.of(a[0], "src")).classOutput(Path.of(a[0], "classes"))
                .resourceOutput(Path.of(a[0], "res")).groupId("demo").artifactId("spring").build();
        System.out.println(new AotRun(s).process());
    }
}
