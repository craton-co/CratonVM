public class NpeCall {
    int get(int k, String s) { return k; }
    static NpeCall make() { return null; }
    public static void main(String[] args) {
        System.out.println(make().get(1, "s"));
    }
}
