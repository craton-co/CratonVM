// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.util.EnumMap;
import java.util.EnumSet;
import java.util.Locale;
import java.util.Map;
import java.util.Set;

// Enums (values, valueOf, switch, constant bodies, EnumMap, EnumSet) and
// Locale-dependent case conversion from real java.base.
public class Enums {
    enum Planet {
        MERCURY(3.303e+23, 2.4397e6),
        EARTH(5.976e+24, 6.37814e6),
        JUPITER(1.9e+27, 7.1492e7);

        final double mass;
        final double radius;

        Planet(double mass, double radius) {
            this.mass = mass;
            this.radius = radius;
        }

        double gravity() {
            return 6.67300E-11 * mass / (radius * radius);
        }
    }

    enum Op {
        ADD("+") {
            int apply(int a, int b) {
                return a + b;
            }
        },
        MUL("*") {
            int apply(int a, int b) {
                return a * b;
            }
        };

        final String symbol;

        Op(String symbol) {
            this.symbol = symbol;
        }

        abstract int apply(int a, int b);
    }

    enum Day { MON, TUE, WED, THU, FRI, SAT, SUN }

    static String kind(Day d) {
        switch (d) {
            case SAT:
            case SUN:
                return "weekend";
            default:
                return "weekday";
        }
    }

    public static void main(String[] args) {
        for (Planet p : Planet.values()) {
            System.out.println(p + " " + p.ordinal() + " " + (float) p.gravity());
        }
        System.out.println(Planet.valueOf("EARTH").name() + " " + Planet.EARTH.compareTo(Planet.JUPITER));
        try {
            Planet.valueOf("PLUTO");
        } catch (IllegalArgumentException e) {
            System.out.println(e.getMessage());
        }
        for (Op op : Op.values()) {
            System.out.println(op + " " + op.symbol + " " + op.apply(6, 7) + " " + op.getDeclaringClass().getName());
        }
        System.out.println(kind(Day.SAT) + " " + kind(Day.WED) + " " + Day.valueOf("FRI").ordinal());
        System.out.println(Enum.valueOf(Day.class, "SUN") == Day.SUN);

        Map<Day, Integer> hours = new EnumMap<>(Day.class);
        hours.put(Day.FRI, 6);
        hours.put(Day.MON, 8);
        System.out.println(hours);
        Set<Day> weekend = EnumSet.of(Day.SAT, Day.SUN);
        System.out.println(weekend + " " + EnumSet.complementOf(EnumSet.copyOf(weekend)).size()
                + " " + EnumSet.range(Day.TUE, Day.THU));

        System.out.println("Hello, World".toUpperCase() + " " + "MiXeD".toLowerCase());
        System.out.println("straße".toUpperCase(Locale.ROOT) + " " + "ΣΟΦΟΣ".toLowerCase(Locale.ROOT));
        System.out.println(Locale.ROOT + "|" + Locale.US + " " + Locale.FRANCE.getCountry());
        System.out.println(Character.toUpperCase('q') + " " + Character.isLetter('é') + " " + Character.isDigit('7'));
        System.out.println("TitleCase".equalsIgnoreCase("TITLECASE") + " " + "b".compareToIgnoreCase("A"));
    }
}
