// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.TreeMap;
import java.util.stream.Collectors;
import java.util.stream.IntStream;
import java.util.stream.Stream;

// java.util.stream from real java.base: pipelines, primitive streams,
// collectors, Optional, short-circuiting and laziness.
public class Streams {
    record Person(String name, int age, String city) {
    }

    public static void main(String[] args) {
        List<Integer> nums = List.of(5, 3, 8, 1, 9, 2, 7);
        System.out.println(nums.stream().filter(n -> n % 2 == 1).map(n -> n * n).collect(Collectors.toList()));
        System.out.println(nums.stream().sorted().map(String::valueOf).collect(Collectors.joining(", ", "[", "]")));
        System.out.println(nums.stream().mapToInt(Integer::intValue).sum() + " "
                + nums.stream().mapToInt(n -> n).max().getAsInt() + " "
                + nums.stream().reduce(0, Integer::sum) + " " + nums.stream().count());
        System.out.println(IntStream.rangeClosed(1, 5).map(i -> i * i).boxed().collect(Collectors.toList()));
        System.out.println(IntStream.range(0, 20).filter(i -> i % 3 == 0).limit(4).sum() + " "
                + IntStream.of(4, 8, 15, 16, 23, 42).average().getAsDouble());
        System.out.println(Stream.iterate(1, x -> x * 2).limit(10).collect(Collectors.toList()));
        System.out.println(Stream.of("b", "a", "c", "a").distinct().sorted().toList());
        System.out.println(nums.stream().anyMatch(n -> n > 8) + " " + nums.stream().allMatch(n -> n > 0) + " "
                + nums.stream().noneMatch(n -> n == 4));
        Optional<Integer> first = nums.stream().filter(n -> n > 6).findFirst();
        System.out.println(first + " " + first.map(n -> n + 1).orElse(-1) + " "
                + nums.stream().filter(n -> n > 100).findFirst().isPresent());

        List<Person> people = List.of(
                new Person("Ann", 34, "Oslo"), new Person("Bob", 25, "Rome"),
                new Person("Cid", 41, "Oslo"), new Person("Dee", 29, "Rome"),
                new Person("Eve", 22, "Lima"));
        Map<String, List<String>> byCity = people.stream().collect(Collectors.groupingBy(
                Person::city, TreeMap::new, Collectors.mapping(Person::name, Collectors.toList())));
        System.out.println(byCity);
        Map<Boolean, Long> adults = people.stream().collect(Collectors.partitioningBy(p -> p.age() >= 30, Collectors.counting()));
        System.out.println(adults);
        System.out.println(people.stream().mapToInt(Person::age).summaryStatistics());
        java.util.ArrayDeque<String> names = people.stream().map(Person::name)
                .collect(Collectors.toCollection(java.util.ArrayDeque::new));
        TreeMap<String, Integer> ages = people.stream()
                .collect(Collectors.toMap(Person::name, Person::age, (a, b) -> a, TreeMap::new));
        System.out.println(names + " " + ages);
        System.out.println(Arrays.stream(new String[] {"x", "yy", "zzz"}).mapToInt(String::length).boxed().toList());
        System.out.println(Stream.of(List.of(1, 2), List.of(3), List.<Integer>of()).flatMap(List::stream).toList());
        System.out.println(nums.parallelStream().map(n -> n + 1).sorted().toList());

        StringBuilder trace = new StringBuilder();
        long counted = Stream.of("a", "b", "c").peek(trace::append).filter(s -> !s.equals("b")).count();
        System.out.println(trace + " " + counted);
        try (AutoCloseable r = () -> {
            throw new IllegalStateException("close failed");
        }) {
            throw new RuntimeException("body failed");
        } catch (Exception e) {
            System.out.println(e.getMessage() + " " + e.getSuppressed().length + " " + e.getSuppressed()[0].getMessage());
        }
        try {
            Stream<Integer> once = nums.stream();
            once.count();
            once.count();
        } catch (IllegalStateException e) {
            System.out.println(e.getMessage());
        }
    }
}
