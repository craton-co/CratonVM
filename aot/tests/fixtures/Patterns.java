import java.util.List;

/** Pattern-matching switches. */
public class Patterns {
    sealed interface Shape permits Circle, Square, Unit {
    }

    record Circle(double r) implements Shape {
    }

    record Square(int side) implements Shape {
    }

    enum Unit implements Shape {
        POINT, LINE
    }

    record Pair(Object a, Object b) {
    }

    static String shape(Shape s) {
        return switch (s) {
            case Circle(double r) when r > 10 -> "big circle";
            case Circle c -> "circle " + c.r();
            case Square(int side) -> "square " + side;
            case Unit u -> "unit " + u.name().toLowerCase();
        };
    }

    static String any(Object o) {
        return switch (o) {
            case null -> "null!";
            case Integer i when i > 100 -> "large " + i;
            case Integer i -> "int " + i;
            case String s when s.isEmpty() -> "empty";
            case String s -> "string " + s;
            case int[] a -> a.length + " ints";
            case Pair(Integer a, Pair(String b, var c)) -> "nested " + a + b + c;
            case Pair p -> "pair of " + any(p.a()) + " and " + any(p.b());
            case List<?> l -> "list of " + l.size();
            default -> o.getClass().getName();
        };
    }

    static int text(String s) {
        return switch (s) {
            case "one" -> 1;
            case String t when t.length() > 5 -> t.length();
            case "two" -> 2;
            case String t -> -1;
        };
    }

    static String unit(Unit u, boolean first) {
        return switch (u) {
            case Unit v when first -> "first " + v;
            case POINT -> "point";
            case LINE -> "line";
        };
    }

    public static void main(String[] args) {
        for (Shape s : new Shape[] {new Circle(12), new Circle(2.5), new Square(4), Unit.LINE}) {
            System.out.println(shape(s));
        }
        for (Object o : new Object[] {null, 5, 500, "", "x", new int[3], new Pair(1, new Pair("b", 2.0)),
            new Pair(1, null), List.of(1, 2), 'c'}) {
            System.out.println(any(o));
        }
        System.out.println(text("one") + " " + text("two") + " " + text("three") + " " + text("eleven"));
        System.out.println(unit(Unit.POINT, true) + ", " + unit(Unit.POINT, false) + ", " + unit(Unit.LINE, true));
    }
}
