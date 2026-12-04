package uk.ac.manchester.tornado.examples;

import uk.ac.manchester.tornado.api.TaskGraph;
import uk.ac.manchester.tornado.api.TornadoExecutionPlan;
import uk.ac.manchester.tornado.api.annotations.Parallel;
import uk.ac.manchester.tornado.api.enums.DataTransferMode;

public class TornadoGcChurnBench {
    public static void scale(int[] in, int[] out) {
        for (@Parallel int i = 0; i < out.length; i++) {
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
            TaskGraph tg = new TaskGraph("gc" + r)
                    .transferToDevice(DataTransferMode.FIRST_EXECUTION, in)
                    .task("scale", TornadoGcChurnBench::scale, in, out)
                    .transferToHost(DataTransferMode.EVERY_EXECUTION, out);
            TornadoExecutionPlan plan = new TornadoExecutionPlan(tg.snapshot());
            plan.execute();
            checksum += (long) out[0] + (long) out[n / 2] + (long) out[n - 1];
        }
        long elapsedMs = (System.nanoTime() - t0) / 1_000_000L;
        System.out.println("rounds=" + rounds + " n=" + n + " elapsed_ms=" + elapsedMs + " CHECKSUM=" + checksum);
    }
}
