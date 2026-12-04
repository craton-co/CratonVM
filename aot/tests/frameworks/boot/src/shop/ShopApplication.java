// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

package shop;

import jakarta.servlet.FilterChain;
import jakarta.servlet.http.HttpServletRequest;
import jakarta.servlet.http.HttpServletResponse;
import jakarta.servlet.http.HttpSession;
import java.io.IOException;
import java.math.BigDecimal;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.Duration;
import java.time.LocalDate;
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Callable;
import java.util.concurrent.ConcurrentSkipListMap;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.atomic.AtomicLong;
import org.slf4j.Logger;
import org.slf4j.LoggerFactory;
import org.springframework.beans.factory.annotation.Value;
import org.springframework.boot.ApplicationArguments;
import org.springframework.boot.SpringApplication;
import org.springframework.boot.autoconfigure.SpringBootApplication;
import org.springframework.boot.context.properties.ConfigurationProperties;
import org.springframework.boot.context.properties.EnableConfigurationProperties;
import org.springframework.boot.context.event.ApplicationReadyEvent;
import org.springframework.boot.context.properties.bind.DefaultValue;
import org.springframework.context.ConfigurableApplicationContext;
import org.springframework.context.event.EventListener;
import org.springframework.http.HttpStatus;
import org.springframework.http.ProblemDetail;
import org.springframework.http.ResponseEntity;
import org.springframework.stereotype.Component;
import org.springframework.stereotype.Repository;
import org.springframework.web.bind.annotation.DeleteMapping;
import org.springframework.web.bind.annotation.ExceptionHandler;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.PostMapping;
import org.springframework.web.bind.annotation.RequestBody;
import org.springframework.web.bind.annotation.RequestHeader;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RequestParam;
import org.springframework.web.bind.annotation.ResponseStatus;
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.bind.annotation.RestControllerAdvice;
import org.springframework.web.filter.OncePerRequestFilter;

// A Spring Boot REST service that asks itself and ends.
@SpringBootApplication
@EnableConfigurationProperties(ShopApplication.Settings.class)
public class ShopApplication {
    private static final Logger LOG = LoggerFactory.getLogger(ShopApplication.class);

    @ConfigurationProperties("shop")
    public record Settings(String name, @DefaultValue("7") int days, Duration timeout, List<String> tags,
            Map<String, Integer> limits) {
    }

    public enum Kind { TOOL, TOY }

    public record Item(Long id, String name, BigDecimal price, Kind kind, LocalDate since, List<String> tags) {
    }

    @Repository
    public static class Items {
        private final Map<Long, Item> all = new ConcurrentSkipListMap<>();
        private final AtomicLong next = new AtomicLong();

        Item add(Item i) {
            Item kept = new Item(next.incrementAndGet(), i.name(), i.price(), i.kind(), i.since(), i.tags());
            all.put(kept.id(), kept);
            return kept;
        }

        Item get(long id) {
            Item i = all.get(id);
            if (i == null) {
                throw new Missing(id);
            }
            return i;
        }

        Collection<Item> all() {
            return all.values();
        }

        boolean remove(long id) {
            return all.remove(id) != null;
        }
    }

    public static class Missing extends RuntimeException {
        Missing(long id) {
            super("no item " + id);
        }
    }

    @RestController
    @RequestMapping("/items")
    public static class ItemController {
        private final Items items;

        ItemController(Items items) {
            this.items = items;
        }

        @GetMapping
        List<Item> list(@RequestParam(required = false) Kind kind, @RequestParam(defaultValue = "10") int limit) {
            return items.all().stream().filter(i -> kind == null || i.kind() == kind).limit(limit).toList();
        }

        @GetMapping("/{id}")
        Item one(@PathVariable long id) {
            return items.get(id);
        }

        @PostMapping
        ResponseEntity<Item> add(@RequestBody Item item) {
            Item kept = items.add(item);
            return ResponseEntity.created(URI.create("/items/" + kept.id())).body(kept);
        }

        @DeleteMapping("/{id}")
        @ResponseStatus(HttpStatus.NO_CONTENT)
        void remove(@PathVariable long id) {
            items.remove(id);
        }
    }

    @RestController
    public static class Other {
        @GetMapping("/settings")
        Settings settings(Settings s) {
            return s;
        }

        private final Settings settings;

        Other(Settings settings) {
            this.settings = settings;
        }

        @GetMapping("/about")
        Map<String, Object> about(@RequestHeader("X-Who") String who) {
            return Map.of("shop", settings);
        }

        @GetMapping("/later")
        Callable<String> later() {
            return () -> "later";
        }

        @GetMapping("/count")
        String count(HttpSession s) {
            Integer n = (Integer) s.getAttribute("n");
            s.setAttribute("n", n == null ? 1 : n + 1);
            return "visit " + s.getAttribute("n");
        }
    }

    @RestControllerAdvice
    public static class Problems {
        @ExceptionHandler
        ProblemDetail missing(Missing e) {
            return ProblemDetail.forStatusAndDetail(HttpStatus.NOT_FOUND, e.getMessage());
        }
    }

    @Component
    public static class Stamp extends OncePerRequestFilter {
        @Override
        protected void doFilterInternal(HttpServletRequest in, HttpServletResponse out, FilterChain chain)
                throws IOException, jakarta.servlet.ServletException {
            out.setHeader("X-Stamp", in.getMethod());
            chain.doFilter(in, out);
        }
    }

    static String ask(HttpClient http, String method, String uri, String body, String... headers) throws Exception {
        HttpRequest.Builder b = HttpRequest.newBuilder(URI.create(uri)).method(method,
                body == null ? HttpRequest.BodyPublishers.noBody() : HttpRequest.BodyPublishers.ofString(body));
        if (headers.length > 0) {
            b.headers(headers);
        }
        HttpResponse<String> r = http.send(b.build(), HttpResponse.BodyHandlers.ofString());
        return r.statusCode() + " " + r.headers().firstValue("Content-Type").orElse("-") + " "
                + r.headers().firstValue("X-Stamp").orElse("-") + " "
                + r.headers().firstValue("Location").orElse("") + " " + r.body().strip();
    }

    public static void main(String[] args) throws Exception {
        try (ConfigurableApplicationContext c = SpringApplication.run(ShopApplication.class, args);
                HttpClient http = HttpClient.newBuilder().cookieHandler(new java.net.CookieManager()).build()) {
            String at = "http://localhost:" + c.getEnvironment().getProperty("local.server.port");
            String json = "Content-Type";
            System.out.println(ask(http, "POST", at + "/items", "{\"name\":\"Hammer\",\"price\":12.50,\"kind\":\"TOOL\","
                    + "\"since\":\"2024-02-29\",\"tags\":[\"iron\",\"über\"]}", json, "application/json"));
            System.out.println(ask(http, "POST", at + "/items", "{\"name\":\"Yo-yo\",\"price\":3,\"kind\":\"TOY\"}", json,
                    "application/json"));
            System.out.println(ask(http, "GET", at + "/items", null));
            System.out.println(ask(http, "GET", at + "/items?kind=TOY&limit=5", null));
            System.out.println(ask(http, "GET", at + "/items/1", null));
            System.out.println(ask(http, "GET", at + "/items/99", null));
            System.out.println(ask(http, "DELETE", at + "/items/2", null));
            System.out.println(ask(http, "GET", at + "/items?kind=NONE", null).replaceAll("\"timestamp\":\"[^\"]*\"", "T"));
            System.out.println(ask(http, "POST", at + "/items", "{broken", json, "application/json")
                    .replaceAll("\"timestamp\":\"[^\"]*\"", "T"));
            System.out.println(ask(http, "GET", at + "/about", null, "X-Who", "me"));
            System.out.println(ask(http, "GET", at + "/later", null));
            System.out.println(ask(http, "GET", at + "/count", null) + " | " + ask(http, "GET", at + "/count", null));
            System.out.println(ask(http, "GET", at + "/hello.txt", null));
            System.out.println(ask(http, "GET", at + "/nowhere", null).replaceAll("\"timestamp\":\"[^\"]*\"", "T"));
            List<CompletableFuture<Integer>> all = new ArrayList<>();
            for (int i = 0; i < 500; i++) {
                all.add(http.sendAsync(HttpRequest.newBuilder(URI.create(at + "/items/1")).build(),
                        HttpResponse.BodyHandlers.ofString()).thenApply(HttpResponse::statusCode));
            }
            int ok = 0;
            for (CompletableFuture<Integer> f : all) {
                ok += f.get() == 200 ? 1 : 0;
            }
            System.out.println("answered " + ok);
            LOG.info("sold {} items in {}", c.getBean(Items.class).all().size(), c.getBean(Settings.class).name());
            LOG.warn("with a problem", new IllegalStateException("fine"));
        }
    }
}
