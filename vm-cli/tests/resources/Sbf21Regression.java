public class Sbf21Regression {
    static class Base {
        String tag() { return "base"; }
    }
    static class Sub extends Base {
        @Override
        String tag() { return "sub"; }
    }

    static String kFp(double d, float f) {
        return new StringBuilder().append("d=").append(d).append(" f=").append(f).toString();
    }

    static String kCap(int i) {
        return new StringBuilder(64).append("n=").append(i).toString();
    }

    static String kCapNegConst() {
        return new StringBuilder(-1).append("x").toString();
    }

    static String tag(StringBuilder a, String s) {
        return a.length() + ":" + s + ":" + a.toString().equals(s);
    }

    static String kEscape(int i) {
        StringBuilder sb = new StringBuilder();
        return tag(sb.append(i), sb.toString());
    }

    static String kStale(int n) {
        StringBuilder sb = null;
        String s = "";
        int seen = 0;
        for (int i = 0; i < n; i++) {
            if (sb != null) {
                seen += sb.length();
            }
            sb = new StringBuilder();
            sb.append(i);
            s = sb.toString();
        }
        return s + ":" + seen;
    }

    static boolean kLoneBool(boolean b) {
        return new StringBuilder().append(b).toString() == (b ? "true" : "false");
    }

    static String kCallStack(int x, Base b) {
        return new StringBuilder("x=").append(x).append(':').append(b.tag()).append('!').toString();
    }

    static String kCallLocal(int x, Base b) {
        StringBuilder sb = new StringBuilder("x=");
        sb.append(x);
        sb.append(':');
        sb.append(b.tag());
        sb.append('!');
        return sb.toString();
    }

    static String kCallIface(int h, CharSequence cs) {
        return new StringBuilder("h=").append(Integer.toHexString(h)).append(" len=").append(cs.length()).toString();
    }

    static void check(String name, String got, String want) {
        if (!want.equals(got)) {
            System.out.println("BAD " + name + " got=" + got + " want=" + want);
            System.exit(1);
        }
    }

    public static void main(String[] args) {
        Base base = new Base();
        long acc = 0;
        for (int i = 0; i < 30000; i++) {
            acc += kFp(i * 0.5, i * 0.25f).length();
            acc += kCap(i).length();
            acc += kEscape(i).length();
            acc += kStale(3).length();
            acc += kLoneBool((i & 1) == 0) ? 1 : 0;
            acc += kCallStack(i, base).length();
            acc += kCallLocal(i, base).length();
            acc += kCallIface(i, "abc").length();
            try {
                kCapNegConst();
            } catch (NegativeArraySizeException e) {
                acc++;
            }
        }
        check("fp1", kFp(1.5, 0.1f), "d=1.5 f=0.1");
        check("fp2", kFp(-0.0, Float.NaN), "d=-0.0 f=NaN");
        check("fp3", kFp(Double.POSITIVE_INFINITY, Float.MIN_VALUE), "d=Infinity f=1.4E-45");
        check("cap", kCap(5), "n=5");
        try {
            kCapNegConst();
            System.exit(1);
        } catch (NegativeArraySizeException e) {
            check("cap-neg", e.getMessage(), "-1");
        }
        check("escape", kEscape(12345), "5:12345:true");
        check("stale", kStale(10), "9:9");
        check("lone-bool", kLoneBool(true) + " " + kLoneBool(false), "false false");

        // Break CHA / monomorphic assumption mid-chain.
        Base sub = new Sub();
        check("call-stack", kCallStack(42, sub), "x=42:sub!");
        check("call-local", kCallLocal(42, sub), "x=42:sub!");
        check("call-iface", kCallIface(255, new StringBuilder("hello")), "h=ff len=5");

        System.out.println("SBF21_OK " + (acc > 0));
    }
}
