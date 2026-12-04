public class NpeField {
    int x;
    NpeField next;
    public static void main(String[] args) {
        NpeField a = new NpeField();
        a.x = 1;
        System.out.println(a.x);
        System.out.println(a.next.x);
    }
}
