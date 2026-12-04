public class Cast {
    static class A {}
    static class B extends A {}
    static class C extends A {}
    public static void main(String[] args) {
        A a = new C();
        System.out.println(a instanceof B);
        B b = (B) a;
        System.out.println(b);
    }
}
