public class GpuGcChurnBench {
    static void scale(int[] in, int[] out) {
        int n = out.length;
        for (int i = 0; i < n; i++) {
            out[i] = in[i] * 3 + 7;
        }
    }

    public static void main(String[] args) {
        int n = args.length > 0 ? Integer.parseInt(args[0]) : 67_108_864;
        int rounds = args.length > 1 ? Integer.parseInt(args[1]) : 48;
        long t0 = System.nanoTime();
        long checksum = 0;
        for (int r = 0; r < rounds; r++) {
            int[] in = new int[n];
            int[] out = new int[n];
            in[0] = r + 1;
            in[n - 1] = r + 7;
            scale(in, out);
            checksum += (long) out[0] + (long) out[n / 2] + (long) out[n - 1];
        }
        long elapsedMs = (System.nanoTime() - t0) / 1_000_000L;
        System.out.println("rounds=" + rounds + " n=" + n + " elapsed_ms=" + elapsedMs + " CHECKSUM=" + checksum);
    }
}
