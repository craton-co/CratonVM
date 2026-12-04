// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

package shop;

import io.quarkus.runtime.Quarkus;
import io.quarkus.runtime.QuarkusApplication;
import io.quarkus.runtime.annotations.QuarkusMain;
import io.smallrye.mutiny.Uni;
import jakarta.annotation.PostConstruct;
import jakarta.enterprise.context.ApplicationScoped;
import jakarta.enterprise.event.Event;
import jakarta.enterprise.event.Observes;
import jakarta.inject.Inject;
import jakarta.ws.rs.DELETE;
import jakarta.ws.rs.DefaultValue;
import jakarta.ws.rs.GET;
import jakarta.ws.rs.HeaderParam;
import jakarta.ws.rs.POST;
import jakarta.ws.rs.Path;
import jakarta.ws.rs.PathParam;
import jakarta.ws.rs.QueryParam;
import jakarta.ws.rs.WebApplicationException;
import jakarta.ws.rs.container.ContainerRequestContext;
import jakarta.ws.rs.container.ContainerResponseContext;
import jakarta.ws.rs.core.Response;
import java.math.BigDecimal;
import java.net.URI;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.time.LocalDate;
import java.util.ArrayList;
import java.util.Collection;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentSkipListMap;
import java.util.concurrent.atomic.AtomicLong;
import org.eclipse.microprofile.config.inject.ConfigProperty;
import org.jboss.logging.Logger;
import org.jboss.resteasy.reactive.RestResponse;
import org.jboss.resteasy.reactive.server.ServerExceptionMapper;
import org.jboss.resteasy.reactive.server.ServerResponseFilter;

// A Quarkus REST service that asks itself and ends.
@QuarkusMain
public class Main implements QuarkusApplication {
    private static final Logger LOG = Logger.getLogger(Main.class);

    public enum Kind { TOOL, TOY }

    public record Item(Long id, String name, BigDecimal price, Kind kind, LocalDate since, List<String> tags) {
    }

    @ApplicationScoped
    public static class Items {
        private final Map<Long, Item> all = new ConcurrentSkipListMap<>();
        private final AtomicLong next = new AtomicLong();
        @Inject
        Event<Item> sold;

        @PostConstruct
        void open() {
            System.out.println("open");
        }

        Item add(Item i) {
            Item kept = new Item(next.incrementAndGet(), i.name(), i.price(), i.kind(), i.since(), i.tags());
            all.put(kept.id(), kept);
            sold.fire(kept);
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

        void remove(long id) {
            all.remove(id);
        }
    }

    @ApplicationScoped
    public static class Audit {
        final StringBuffer log = new StringBuffer();

        void on(@Observes Item i) {
            log.append(i.name()).append(' ');
        }
    }

    public static class Missing extends RuntimeException {
        Missing(long id) {
            super("no item " + id);
        }
    }

    @Path("/items")
    public static class ItemResource {
        private final Items items;

        ItemResource(Items items) {
            this.items = items;
        }

        @GET
        public List<Item> list(@QueryParam("kind") Kind kind, @QueryParam("limit") @DefaultValue("10") int limit) {
            return items.all().stream().filter(i -> kind == null || i.kind() == kind).limit(limit).toList();
        }

        @GET
        @Path("{id}")
        public Item one(@PathParam("id") long id) {
            return items.get(id);
        }

        @POST
        public Response add(Item item) {
            Item kept = items.add(item);
            return Response.created(URI.create("/items/" + kept.id())).entity(kept).build();
        }

        @DELETE
        @Path("{id}")
        public void remove(@PathParam("id") long id) {
            items.remove(id);
        }

        @ServerExceptionMapper
        public RestResponse<Map<String, String>> missing(Missing e) {
            return RestResponse.status(Response.Status.NOT_FOUND, Map.of("error", e.getMessage()));
        }
    }

    @Path("/")
    public static class Other {
        @ConfigProperty(name = "shop.name")
        String name;
        @ConfigProperty(name = "shop.tags")
        List<String> tags;
        @ConfigProperty(name = "shop.missing")
        Optional<String> missing;
        @Inject
        Audit audit;

        @GET
        @Path("about")
        public String about(@HeaderParam("X-Who") String who) {
            return who + " at " + name + " " + tags + " " + missing.isPresent() + " " + audit.log;
        }

        @GET
        @Path("later")
        public Uni<String> later() {
            return Uni.createFrom().item("la").onItem().transform(s -> s + "ter");
        }

        @GET
        @Path("teapot")
        public String teapot() {
            throw new WebApplicationException("short and stout", 418);
        }

        @ServerResponseFilter
        public void stamp(ContainerRequestContext in, ContainerResponseContext out) {
            out.getHeaders().putSingle("X-Stamp", in.getMethod());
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
                + r.headers().firstValue("Location").orElse("").replaceAll(":[0-9]+", "") + " " + r.body().strip();
    }

    @Inject
    Items items;

    @Override
    public int run(String... args) throws Exception {
        int port = org.eclipse.microprofile.config.ConfigProvider.getConfig().getValue("quarkus.http.port", Integer.class);
        String at = "http://localhost:" + port;
        String json = "Content-Type";
        try (HttpClient http = HttpClient.newHttpClient()) {
            System.out.println(ask(http, "POST", at + "/items", "{\"name\":\"Hammer\",\"price\":12.50,\"kind\":\"TOOL\","
                    + "\"since\":\"2024-02-29\",\"tags\":[\"iron\",\"\u00fcber\"]}", json, "application/json"));
            System.out.println(ask(http, "POST", at + "/items", "{\"name\":\"Yo-yo\",\"price\":3,\"kind\":\"TOY\"}", json,
                    "application/json"));
            System.out.println(ask(http, "GET", at + "/items", null));
            System.out.println(ask(http, "GET", at + "/items?kind=TOY&limit=5", null));
            System.out.println(ask(http, "GET", at + "/items/1", null));
            System.out.println(ask(http, "GET", at + "/items/99", null));
            System.out.println(ask(http, "DELETE", at + "/items/2", null));
            System.out.println(ask(http, "POST", at + "/items", "{broken", json, "application/json"));
            System.out.println(ask(http, "GET", at + "/about", null, "X-Who", "me"));
            System.out.println(ask(http, "GET", at + "/later", null));
            System.out.println(ask(http, "GET", at + "/teapot", null));
            System.out.println(ask(http, "GET", at + "/nowhere", null));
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
        }
        LOG.infof("sold %d items", items.all().size());
        LOG.warn("with a problem", new IllegalStateException("fine"));
        return 3;
    }

    public static void main(String... args) {
        Quarkus.run(Main.class, args);
    }
}
