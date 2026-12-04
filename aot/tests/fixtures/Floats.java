// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

// float and double: arithmetic, conversions, comparisons, fields, arrays,
// and formatting through the JDK's own Float/Double.toString; and the
// Class objects behind getClass and class constants.
public class Floats {
    static double scale = 2.5;
    static final float RATIO = 0.75f;
    double weight;

    Floats(double weight) {
        this.weight = weight;
    }

    static double area(double r) {
        return Math.PI * r * r;
    }

    static float mix(int i, long l, float f, double d, float g, double h, int j, double k) {
        return (float) (i + l + f + d + g + h + j + k);
    }

    public static void main(String[] args) {
        double a = 0.1;
        double b = 0.2;
        System.out.println(a + b);
        System.out.println(1.0 / 3);
        System.out.println(2.0f / 3);
        System.out.println(-7.5 % 2.0);
        System.out.println(5.5f % -2.0f);
        System.out.println(-0.0);
        System.out.println(1.0 / 0);
        System.out.println(-1.0f / 0);
        System.out.println(0.0 / 0);
        System.out.println(1e10);
        System.out.println(1.0E-5);
        System.out.println(123456789.0f);
        System.out.println(Double.MAX_VALUE);
        System.out.println(Double.MIN_VALUE);
        System.out.println(Float.MIN_NORMAL);
        System.out.println(100.0);

        System.out.println((int) 3.99);
        System.out.println((int) -3.99);
        System.out.println((int) 1e20);
        System.out.println((long) -1e30);
        System.out.println((int) Double.NaN);
        System.out.println((char) 65.7);
        System.out.println((float) 0.1);
        System.out.println((double) 0.1f);
        System.out.println(Long.MAX_VALUE + 0.0);
        System.out.println((float) (1L << 40));

        double nan = Double.NaN;
        System.out.println(nan == nan);
        System.out.println(nan < 1 || nan >= 1);
        System.out.println(0.0 == -0.0);
        System.out.println(Double.compare(0.0, -0.0));
        System.out.println(Double.isNaN(nan));
        System.out.println(Float.compare(1.5f, 2.5f));
        System.out.println(Math.max(-0.0, 0.0));
        System.out.println(Math.abs(-2.5));
        System.out.println(Math.floor(-2.5));
        System.out.println(Math.ceil(2.1));
        System.out.println(Math.round(2.5));
        System.out.println(Math.round(-2.5f));

        System.out.println(area(2));
        System.out.println(scale * RATIO);
        Floats w = new Floats(70.25);
        w.weight += 0.5;
        System.out.println(w.weight);
        System.out.println(mix(1, 2L, 3.5f, 4.25, 5f, 6.5, 7, 8.125));

        double[] ds = new double[4];
        float[] fs = {1.5f, -2.25f, 3f};
        for (int i = 0; i < ds.length; i++) {
            ds[i] = i * 1.5;
        }
        double sum = 0;
        for (double d : ds) {
            sum += d;
        }
        for (float f : fs) {
            sum += f;
        }
        System.out.println(sum);
        System.out.println("d=" + ds[3] + " f=" + fs[1] + " n=" + 4 + " x=" + (float) sum);
        System.out.print(2.5f);
        System.out.println();
        System.out.println(Double.toString(3.0) + Float.toString(-0.5f));
        System.out.println(Double.doubleToLongBits(-0.0));
        System.out.println(Float.floatToIntBits(1.0f));
        System.out.println(Double.longBitsToDouble(0x400921FB54442D18L));

        // Class objects: getClass, class constants, primitive classes.
        System.out.println(w.getClass().getName());
        System.out.println(ds.getClass().getName() + " " + fs.getClass().toString());
        System.out.println(Runnable.class.toString() + " " + double.class.toString());
        System.out.println(w.getClass() == Floats.class);
        System.out.println(ds.getClass().getComponentType() == double.class);
        System.out.println("x".getClass().getName());
        // Stores whose value is used: dup2_x2 in its forms.
        double[] cells = new double[3];
        double chained = cells[0] = cells[1] = 2.5;
        long[] counts = new long[2];
        long before = counts[1]++ + (counts[0] = 7L) + counts[0]--;
        System.out.println(chained + " " + cells[0] + " " + cells[1] + " " + before + " " + counts[0] + " " + counts[1]
                + " " + Math.sin(1e6) + " " + Math.cos(-12345.678));
    }
}
