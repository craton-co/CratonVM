// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedList;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;

// java.util collections from real java.base: lists, maps, sets, deques,
// iteration, sorting, boxing, equals/hashCode and toString.
public class Colls {
    record Point(int x, int y) {
    }

    static final class Key {
        final String name;

        Key(String name) {
            this.name = name;
        }

        @Override
        public boolean equals(Object o) {
            return o instanceof Key k && k.name.equals(name);
        }

        @Override
        public int hashCode() {
            return name.length();
        }

        @Override
        public String toString() {
            return "Key(" + name + ")";
        }
    }

    public static void main(String[] args) {
        List<Integer> list = new ArrayList<>();
        for (int i = 0; i < 20; i++) {
            list.add(i * 7 % 11);
        }
        System.out.println(list);
        System.out.println(list.size() + " " + list.get(3) + " " + list.contains(10) + " " + list.indexOf(5));
        list.remove(Integer.valueOf(0));
        list.remove(0);
        Collections.sort(list);
        System.out.println(list);
        list.sort((a, b) -> b - a);
        System.out.println(list.subList(0, 5));
        int sum = 0;
        for (int v : list) {
            sum += v;
        }
        System.out.println(sum);

        Map<String, Integer> counts = new HashMap<>();
        String[] words = {"the", "quick", "brown", "fox", "jumps", "over", "the", "lazy", "dog", "the", "end"};
        for (String w : words) {
            counts.merge(w, 1, Integer::sum);
        }
        System.out.println(counts.get("the") + " " + counts.get("fox") + " " + counts.get("cat"));
        System.out.println(counts.size() + " " + counts.containsKey("dog"));
        Map<String, Integer> sorted = new TreeMap<>(counts);
        System.out.println(sorted);

        Map<Key, String> byKey = new HashMap<>();
        byKey.put(new Key("ab"), "first");
        byKey.put(new Key("cd"), "second");
        byKey.put(new Key("ab"), "replaced");
        System.out.println(byKey.size() + " " + byKey.get(new Key("ab")) + " " + byKey.get(new Key("cd")));

        Map<String, List<Integer>> groups = new LinkedHashMap<>();
        for (int i = 0; i < 10; i++) {
            groups.computeIfAbsent(i % 3 == 0 ? "three" : i % 2 == 0 ? "even" : "odd", k -> new ArrayList<>()).add(i);
        }
        System.out.println(groups);

        Set<Point> points = new HashSet<>();
        points.add(new Point(1, 2));
        points.add(new Point(1, 2));
        points.add(new Point(3, 4));
        System.out.println(points.size() + " " + points.contains(new Point(3, 4)) + " " + new Point(5, 6));

        ArrayDeque<String> deque = new ArrayDeque<>();
        deque.push("a");
        deque.addLast("z");
        deque.offerFirst("0");
        System.out.println(deque + " " + deque.pollLast() + " " + deque.peek());

        LinkedList<Long> linked = new LinkedList<>();
        linked.add(1L << 40);
        linked.addFirst(-1L);
        Iterator<Long> it = linked.iterator();
        while (it.hasNext()) {
            System.out.println(it.next());
        }

        List<String> fixed = List.of("x", "y", "z");
        System.out.println(fixed + " " + fixed.get(1) + " " + Map.of("k", 1).get("k"));
        try {
            fixed.add("w");
        } catch (UnsupportedOperationException e) {
            System.out.println("immutable");
        }
        try {
            list.get(100);
        } catch (IndexOutOfBoundsException e) {
            System.out.println(e.getMessage());
        }
        System.out.println(Collections.max(list) + " " + Collections.emptyList() + " " + Collections.nCopies(3, "ab"));
    }
}
