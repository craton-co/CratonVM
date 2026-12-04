import com.google.gson.Gson;
import com.google.gson.GsonBuilder;
import com.google.gson.JsonObject;
import com.google.gson.JsonParser;
import com.google.gson.annotations.SerializedName;
import com.google.gson.reflect.TypeToken;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

public class GsonMain {
    enum Level { LOW, @SerializedName("top") HIGH }

    static class Address {
        String street = "Main";
        int number = 7;
    }

    static class Person {
        String name;
        int age;
        double score;
        boolean active;
        @SerializedName("e_mail") String email;
        transient String secret = "hidden";
        List<String> tags;
        Map<String, Integer> counts;
        Address address = new Address();
        Level level;
        int[] numbers;
    }

    record Point(int x, int y, String label) {
    }

    public static void main(String[] args) {
        Gson gson = new Gson();
        Person p = new Person();
        p.name = "Ada \"the first\"";
        p.age = 36;
        p.score = 9.5;
        p.active = true;
        p.email = "ada@example.com";
        p.tags = List.of("math", "code");
        p.counts = new LinkedHashMap<>(Map.of("a", 1));
        p.level = Level.HIGH;
        p.numbers = new int[] {1, 2, 3};
        String json = gson.toJson(p);
        System.out.println(json);
        Person q = gson.fromJson(json, Person.class);
        System.out.println(q.name + " " + q.age + " " + q.score + " " + q.active + " " + q.email + " " + q.secret
                + " " + q.tags + " " + q.counts + " " + q.address.street + q.address.number + " " + q.level + " "
                + q.numbers.length);
        Point pt = gson.fromJson("{\"x\":3,\"y\":4,\"label\":\"p\"}", Point.class);
        System.out.println(pt + " " + gson.toJson(pt));
        List<Point> points = gson.fromJson("[{\"x\":1,\"y\":2},{\"x\":5,\"y\":6,\"label\":\"z\"}]",
                new TypeToken<List<Point>>() { }.getType());
        System.out.println(points.size() + " " + points.get(1));
        JsonObject o = JsonParser.parseString("{\"k\":[1,2.5,null,true],\"s\":\"t\"}").getAsJsonObject();
        System.out.println(o.get("k").getAsJsonArray().size() + " " + o);
        System.out.println(new GsonBuilder().setPrettyPrinting().create().toJson(Map.of("one", 1)));
        try {
            gson.fromJson("{\"age\":\"x\"}", Person.class);
        } catch (com.google.gson.JsonSyntaxException e) {
            System.out.println(e.getMessage());
        }
    }
}
