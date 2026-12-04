// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

package demo;

import jakarta.annotation.PostConstruct;
import jakarta.annotation.PreDestroy;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import org.aopalliance.intercept.MethodInterceptor;
import org.springframework.aop.framework.ProxyFactoryBean;
import org.springframework.beans.factory.ObjectProvider;
import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.beans.factory.annotation.Qualifier;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.beans.factory.config.ConfigurableBeanFactory;
import org.springframework.context.ApplicationContext;
import org.springframework.context.ApplicationContextInitializer;
import org.springframework.context.ApplicationEventPublisher;
import org.springframework.context.annotation.AnnotationConfigApplicationContext;
import org.springframework.context.annotation.Bean;
import org.springframework.context.annotation.ComponentScan;
import org.springframework.context.annotation.Configuration;
import org.springframework.context.annotation.Lazy;
import org.springframework.context.annotation.Primary;
import org.springframework.context.annotation.Profile;
import org.springframework.context.annotation.PropertySource;
import org.springframework.context.annotation.Scope;
import org.springframework.context.event.EventListener;
import org.springframework.context.support.GenericApplicationContext;
import org.springframework.context.support.ResourceBundleMessageSource;
import org.springframework.core.annotation.Order;
import org.springframework.core.convert.support.DefaultConversionService;
import org.springframework.core.env.Environment;
import org.springframework.core.io.ClassPathResource;
import org.springframework.expression.spel.standard.SpelExpressionParser;
import org.springframework.scheduling.annotation.Async;
import org.springframework.scheduling.annotation.EnableAsync;
import org.springframework.scheduling.annotation.EnableScheduling;
import org.springframework.scheduling.annotation.Scheduled;
import org.springframework.scheduling.concurrent.ThreadPoolTaskExecutor;
import org.springframework.scheduling.concurrent.ThreadPoolTaskScheduler;
import org.springframework.stereotype.Component;
import org.springframework.stereotype.Service;

// A Spring application context processed ahead of time, as Spring's native
// support does: the JVM runs it from its annotations, an image from the
// initializer and the metadata Spring generated.
public class SpringMain {
    public interface Greeter {
        String greet(String name);
    }

    public record Person(String name, int age) {
    }

    public record Order2(long id, Person buyer) {
    }

    @Service
    @Primary
    static class Polite implements Greeter {
        private final String prefix;

        Polite(@Value("${greeting.prefix:Hello}") String prefix) {
            this.prefix = prefix;
        }

        @Override
        public String greet(String name) {
            return prefix + ", " + name + "!";
        }
    }

    @Component("loud")
    @Order(1)
    static class Loud implements Greeter {
        @Override
        public String greet(String name) {
            return name.toUpperCase(Locale.ROOT) + "!!!";
        }
    }

    @Service
    static class Shop {
        private final Greeter greeter;
        private final ApplicationEventPublisher events;
        private final AtomicInteger ids = new AtomicInteger();
        @Autowired
        @Qualifier("loud")
        private Greeter other;
        private List<Greeter> all;
        private Map<String, Greeter> byName;
        @Value("#{${shop.limit} * 2}")
        private int limit;
        @Value("${shop.names}")
        private List<String> names;

        Shop(Greeter greeter, ApplicationEventPublisher events) {
            this.greeter = greeter;
            this.events = events;
        }

        @Autowired
        void setAll(List<Greeter> all, Map<String, Greeter> byName) {
            this.all = all;
            this.byName = byName;
        }

        @PostConstruct
        void open() {
            System.out.println("open " + limit + " " + names);
        }

        @PreDestroy
        void close() {
            System.out.println("closed after " + ids.get());
        }

        String sell(String name, int age) {
            long id = ids.incrementAndGet();
            events.publishEvent(new Order2(id, new Person(name, age)));
            return greeter.greet(name) + " " + other.greet(name) + " " + all.size() + " " + byName.keySet();
        }
    }

    @Component
    static class Audit {
        final StringBuilder log = new StringBuilder();

        @EventListener
        void on(Order2 o) {
            log.append(o.id()).append(':').append(o.buyer().name()).append(' ');
        }

        @EventListener(condition = "#o.buyer().age() > 60")
        void seniors(Order2 o) {
            log.append("senior ");
        }
    }

    @Component
    @Scope(ConfigurableBeanFactory.SCOPE_PROTOTYPE)
    static class Basket {
        private static final AtomicInteger MADE = new AtomicInteger();
        final int number = MADE.incrementAndGet();
    }

    @Component
    @Lazy
    static class Expensive {
        Expensive() {
            System.out.println("expensive made");
        }
    }

    @Component
    static class Worker {
        final CountDownLatch ticks = new CountDownLatch(3);

        @Async
        public CompletableFuture<String> work(int n) {
            return CompletableFuture.completedFuture(Thread.currentThread().getName().replaceAll("[0-9]+$", "#") + (n * n));
        }

        public boolean ticked() throws InterruptedException {
            return ticks.await(5, TimeUnit.SECONDS);
        }

        @Scheduled(fixedRate = 20)
        void tick() {
            ticks.countDown();
        }
    }

    @Component
    @Profile("never")
    static class Never {
    }

    static class Hints implements org.springframework.aot.hint.RuntimeHintsRegistrar {
        @Override
        public void registerHints(org.springframework.aot.hint.RuntimeHints hints, ClassLoader loader) {
            hints.proxies().registerJdkProxy(
                    org.springframework.aop.framework.AopProxyUtils.completeJdkProxyInterfaces(Greeter.class));
            hints.resources().registerResourceBundle("demo.messages");
            hints.reflection().registerType(String.class,
                    org.springframework.aot.hint.MemberCategory.INVOKE_PUBLIC_METHODS);
        }
    }

    @Configuration
    @ComponentScan
    @org.springframework.aot.hint.annotation.RegisterReflectionForBinding({Order2.class, Person.class})
    @org.springframework.context.annotation.ImportRuntimeHints(Hints.class)
    @EnableAsync
    @EnableScheduling
    @PropertySource("classpath:demo/app.properties")
    static class App {
        @Bean
        Person owner(Environment env) {
            return new Person(env.getProperty("shop.owner"), env.getProperty("shop.age", Integer.class, 1));
        }

        // Calls between bean methods give the one bean.
        @Bean
        Order2 first() {
            return new Order2(0, owner(null));
        }

        @Bean
        Executor taskExecutor() {
            ThreadPoolTaskExecutor e = new ThreadPoolTaskExecutor();
            e.setThreadNamePrefix("worker-");
            e.setCorePoolSize(2);
            return e;
        }

        @Bean
        ThreadPoolTaskScheduler taskScheduler() {
            return new ThreadPoolTaskScheduler();
        }

        @Bean
        static org.springframework.core.convert.ConversionService conversionService() {
            return new DefaultConversionService();
        }

        @Bean
        ResourceBundleMessageSource messageSource() {
            ResourceBundleMessageSource m = new ResourceBundleMessageSource();
            m.setBasename("demo.messages");
            return m;
        }

        @Bean
        ProxyFactoryBean timed(Polite polite) throws Exception {
            ProxyFactoryBean f = new ProxyFactoryBean();
            f.setProxyInterfaces(new Class<?>[] {Greeter.class});
            f.setTarget(polite);
            f.addAdvice((MethodInterceptor) i -> "<" + i.getMethod().getName() + " " + i.proceed() + ">");
            return f;
        }
    }

    static void use(ApplicationContext c) throws Exception {
        Shop shop = c.getBean(Shop.class);
        System.out.println(shop.sell("Ada", 36));
        System.out.println(shop.sell("Bob", 70));
        System.out.println(c.getBean(Audit.class).log);
        System.out.println(c.getBean("owner") + " " + (c.getBean(Order2.class).buyer() == c.getBean("owner")));
        ObjectProvider<Basket> baskets = c.getBeanProvider(Basket.class);
        System.out.println(baskets.getObject().number + " " + baskets.getObject().number);
        System.out.println(c.getBean("timed", Greeter.class).greet("proxy"));
        System.out.println(c.getMessage("bye", new Object[] {"Eve", 3}, Locale.ENGLISH));
        c.getBean(Expensive.class);
        Worker w = c.getBean(Worker.class);
        System.out.println(w.work(7).get(5, TimeUnit.SECONDS) + " " + w.ticked());
        System.out.println(c.getBeanNamesForType(Never.class).length + " " + c.getBeanNamesForType(Greeter.class).length);
        System.out.println(new SpelExpressionParser().parseExpression("name.substring(1) + ' is ' + (age + 1)")
                .getValue(c.getBean("owner")));
        System.out.println(DefaultConversionService.getSharedInstance().convert("1,2,3", int[].class).length);
        System.out.println(new String(new ClassPathResource("demo/app.properties").getContentAsByteArray()).length() > 10);
        try {
            c.getBean("missing");
        } catch (Exception e) {
            System.out.println(e.getClass().getSimpleName() + ": " + e.getMessage());
        }
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] args) throws Exception {
        GenericApplicationContext c;
        if (System.getProperty("org.graalvm.nativeimage.imagecode") != null || args.length > 0) {
            c = new GenericApplicationContext();
            ((ApplicationContextInitializer<GenericApplicationContext>) Class
                    .forName("demo.SpringMain__ApplicationContextInitializer").getDeclaredConstructor().newInstance())
                    .initialize(c);
            c.refresh();
        } else {
            c = new AnnotationConfigApplicationContext(App.class);
        }
        try (c) {
            use(c);
        }
    }
}
