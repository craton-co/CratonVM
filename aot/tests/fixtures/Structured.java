// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.time.Duration;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.StructuredTaskScope;
import java.util.concurrent.StructuredTaskScope.Joiner;
import java.util.concurrent.StructuredTaskScope.Subtask;
import java.util.concurrent.atomic.AtomicInteger;

// Structured concurrency (a preview API: compile with
// `javac --release 25 --enable-preview`): every joiner, failure, cancellation
// and timeout, nested scopes, inherited scoped values, and misuse.
public class Structured {
    static final ScopedValue<String> USER = ScopedValue.newInstance();

    interface Body {
        Object run() throws Throwable;
    }

    static void show(String what, Body b) {
        try {
            System.out.println(what + ": " + b.run());
        } catch (Throwable e) {
            System.out.println(what + " threw " + e);
        }
    }

    static int slow(int v, int ms) throws InterruptedException {
        Thread.sleep(ms);
        return v;
    }

    static int fail(String why) {
        throw new IllegalStateException(why);
    }

    static int sum(int n) throws Exception {
        if (n <= 1) {
            return n;
        }
        try (var scope = StructuredTaskScope.<Integer>open()) {
            var a = scope.fork(() -> sum(n / 2));
            var b = scope.fork(() -> sum(n - n / 2));
            scope.join();
            return a.get() + b.get();
        }
    }

    public static void main(String[] args) throws Exception {
        show("both", () -> {
            try (var scope = StructuredTaskScope.open()) {
                Subtask<String> name = scope.fork(() -> "ann");
                Subtask<Integer> n = scope.fork(() -> slow(7, 20));
                Subtask<?> nothing = scope.fork(() -> { });
                scope.join();
                return name.get() + n.get() + nothing.get() + name.state();
            }
        });
        show("failure", () -> {
            AtomicInteger interrupted = new AtomicInteger();
            try (var scope = StructuredTaskScope.open()) {
                Subtask<Object> sleeper = scope.fork(() -> {
                    try {
                        Thread.sleep(60_000);
                    } catch (InterruptedException e) {
                        interrupted.incrementAndGet();
                    }
                    return null;
                });
                Subtask<Integer> bad = scope.fork(() -> {
                    Thread.sleep(20);
                    return fail("no luck");
                });
                try {
                    return scope.join();
                } catch (StructuredTaskScope.FailedException e) {
                    System.out.println(e.getCause() + " " + scope.isCancelled() + " " + sleeper.state()
                            + " " + bad.state() + " " + bad.exception().getMessage());
                }
            }
            return interrupted.get();
        });
        show("all", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>allSuccessfulOrThrow())) {
                for (int i = 0; i < 10; i++) {
                    int v = i;
                    scope.fork(() -> slow(v * v, 10 - v));
                }
                return scope.join().map(Subtask::get).toList();
            }
        });
        show("any", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<String>anySuccessfulResultOrThrow())) {
                scope.fork(() -> {
                    Thread.sleep(60_000);
                    return "late";
                });
                scope.fork(() -> "" + fail("first"));
                scope.fork(() -> {
                    Thread.sleep(50);
                    return "winner";
                });
                return scope.join();
            }
        });
        show("none", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>anySuccessfulResultOrThrow())) {
                scope.fork(() -> fail("only"));
                return scope.join();
            }
        });
        show("empty", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>anySuccessfulResultOrThrow())) {
                return scope.join();
            }
        });
        show("await all", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>awaitAll())) {
                List<Subtask<Integer>> tasks = List.of(scope.fork(() -> 1), scope.fork(() -> fail("x")));
                scope.join();
                return tasks.stream().map(Subtask::state).toList();
            }
        });
        show("until", () -> {
            try (var scope = StructuredTaskScope.open(
                    Joiner.<Integer>allUntil(t -> t.state() == Subtask.State.SUCCESS && t.get() == 1))) {
                scope.fork(() -> slow(1, 20));
                scope.fork(() -> slow(2, 60_000));
                return scope.join().map(Subtask::state).toList();
            }
        });
        show("timeout", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>awaitAll(),
                    cf -> cf.withTimeout(Duration.ofMillis(50)))) {
                scope.fork(() -> slow(1, 60_000));
                return scope.join();
            }
        });
        show("in time", () -> {
            try (var scope = StructuredTaskScope.open(Joiner.<Integer>allSuccessfulOrThrow(),
                    cf -> cf.withTimeout(Duration.ofMinutes(5)).withName("quick")
                            .withThreadFactory(Thread.ofPlatform().name("worker-", 1).factory()))) {
                scope.fork(() -> Thread.currentThread().getName().length());
                return scope + " " + scope.join().map(Subtask::get).toList();
            }
        });
        show("inherited", () -> ScopedValue.where(USER, "ann").call(() -> {
            try (var scope = StructuredTaskScope.<String>open()) {
                USER.isBound();
                var outer = scope.fork(() -> USER.get());
                var inner = scope.fork(() -> ScopedValue.where(USER, "bob").call(() -> {
                    try (var nested = StructuredTaskScope.<String>open()) {
                        var t = nested.fork(() -> USER.get());
                        nested.join();
                        return t.get();
                    }
                }));
                scope.join();
                return outer.get() + " " + inner.get();
            }
        }));
        show("unbound", () -> {
            try (var scope = StructuredTaskScope.<Boolean>open()) {
                boolean here = USER.isBound();
                var t = scope.fork(() -> USER.isBound());
                scope.join();
                return here + " " + t.get();
            }
        });
        show("rebound", () -> {
            try (var scope = StructuredTaskScope.open()) {
                return ScopedValue.where(USER, "cat").call(() -> scope.fork(() -> 1));
            }
        });
        show("not joined", () -> {
            try (var scope = StructuredTaskScope.open()) {
                return scope.fork(() -> 1).get();
            }
        });
        show("forked only", () -> {
            try (var scope = StructuredTaskScope.open()) {
                scope.fork(() -> 1);
                return "left";
            }
        });
        show("joined twice", () -> {
            try (var scope = StructuredTaskScope.open()) {
                scope.join();
                return scope.join();
            }
        });
        show("wrong thread", () -> {
            try (var scope = StructuredTaskScope.open()) {
                var t = scope.fork(() -> {
                    try {
                        scope.fork(() -> 1);
                        return "forked";
                    } catch (WrongThreadException e) {
                        return e.getMessage();
                    }
                });
                scope.join();
                return t.get();
            }
        });
        show("out of order", () -> {
            var outer = StructuredTaskScope.open();
            var inner = StructuredTaskScope.open();
            try {
                outer.close();
                return "closed";
            } finally {
                inner.close();
            }
        });
        show("escaped", () -> ScopedValue.where(USER, "dan").call(() -> StructuredTaskScope.open().isCancelled()));
        CountDownLatch ended = new CountDownLatch(1);
        Thread t = Thread.ofVirtual().start(() -> {
            var scope = StructuredTaskScope.open();
            scope.fork(() -> {
                ended.countDown();
                return 1;
            });
        });
        t.join();
        ended.await();
        show("sum", () -> sum(2000));
    }
}
