// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.io.Serializable;
import java.lang.reflect.Array;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

// Reference arrays know their element type: class names, covariant
// instanceof and casts, ArrayStoreException on aastore and arraycopy,
// Arrays.copyOf, toArray, Array.newInstance, clone, multi-dimensional.
public class ArrayTypes {
    static String name(Object o) {
        return o.getClass().getName();
    }

    public static void main(String[] args) {
        String[] strings = {"a", "b"};
        Object[] objects = strings;
        System.out.println(name(args) + " " + name(strings) + " " + name(new Integer[0]));
        Object x = strings;
        System.out.println((x instanceof String[]) + " " + (x instanceof Object[]) + " "
                + (x instanceof Integer[]) + " " + (x instanceof CharSequence[]) + " "
                + (x instanceof Cloneable) + " " + (x instanceof Serializable));
        Object ints = new int[1];
        System.out.println((ints instanceof Object[]) + " " + (ints instanceof int[]) + " " + (ints instanceof Cloneable));

        try {
            objects[0] = Integer.valueOf(1);
        } catch (ArrayStoreException e) {
            System.out.println(e);
        }
        Number[] numbers = new Integer[2];
        numbers[0] = 7;
        try {
            numbers[1] = 1.5;
        } catch (ArrayStoreException e) {
            System.out.println(e.getMessage() + " " + numbers[0]);
        }
        objects[1] = "still a string";
        objects[0] = null;
        System.out.println(Arrays.toString(strings));

        try {
            Object[] plain = {"x", 2, "y"};
            String[] target = new String[3];
            System.arraycopy(plain, 0, target, 0, 3);
        } catch (ArrayStoreException e) {
            System.out.println(e.getMessage());
        }
        Object[] wide = new Object[2];
        System.arraycopy(strings, 0, wide, 0, 2);
        CharSequence[] seqs = new CharSequence[2];
        System.arraycopy(strings, 0, seqs, 0, 2);
        System.out.println(Arrays.toString(wide) + " " + Arrays.toString(seqs));

        String[] longer = Arrays.copyOf(strings, 4);
        List<String> list = new ArrayList<>(List.of("p", "q"));
        String[] fromList = list.toArray(new String[0]);
        Object made = Array.newInstance(String.class, 3);
        System.out.println(name(longer) + " " + name(fromList) + " " + name(made) + " " + name(strings.clone()));
        System.out.println(longer.getClass().getComponentType().getName() + " "
                + int[].class.getComponentType() + " " + String[][].class.getComponentType().getName());

        String[][] grid = new String[2][3];
        int[][][] cube = new int[2][2][2];
        grid[1][2] = "corner";
        System.out.println(name(grid) + " " + name(grid[0]) + " " + name(cube) + " " + name(cube[1][1])
                + " " + grid[1][2] + " " + (grid instanceof Object[][]));

        try {
            Object[] plain = new Object[1];
            String[] bad = (String[]) plain;
            System.out.println(bad.length);
        } catch (ClassCastException e) {
            System.out.println(e.getMessage());
        }
    }
}
