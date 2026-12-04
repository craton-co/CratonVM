public class Arith {
    static int fib(int n) {
        return n < 2 ? n : fib(n - 1) + fib(n - 2);
    }

    static long factorial(int n) {
        long r = 1;
        for (int i = 2; i <= n; i++) {
            r *= i;
        }
        return r;
    }

    static int gcd(int a, int b) {
        while (b != 0) {
            int t = a % b;
            a = b;
            b = t;
        }
        return a;
    }

    static long mix(int a, long b, int c, long d, int e, int f) {
        return (a + b) * c - d / e + (f << 3) + (b >>> 7) + (a ^ c);
    }

    static boolean isPrime(int n) {
        if (n < 2) return false;
        for (int i = 2; i * i <= n; i++) {
            if (n % i == 0) return false;
        }
        return true;
    }

    public static void main(String[] args) {
        System.out.println(fib(25));
        System.out.println(factorial(20));
        System.out.println(gcd(1071, 462));
        System.out.println(mix(7, 1L << 40, -3, 99999L, 4, 5));
        System.out.println(Integer.MAX_VALUE + 1);
        System.out.println(Integer.MIN_VALUE / -1);
        System.out.println(Long.MIN_VALUE % -1L);
        System.out.println(-7 / 2);
        System.out.println(-7 % 2);
        System.out.println((byte) 200);
        System.out.println((char) 65);
        System.out.println((short) 70000);
        System.out.println(5L < 6L);
        int primes = 0;
        for (int i = 0; i < 1000; i++) {
            if (isPrime(i)) primes++;
        }
        System.out.print("primes below 1000: ");
        System.out.println(primes);
        System.err.println("done");
    }
}
