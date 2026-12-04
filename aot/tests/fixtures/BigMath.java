// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

import java.math.BigInteger;
import java.time.Duration;

// BigInteger through every multiplication size (schoolbook, Karatsuba and
// Toom-Cook), and Duration arithmetic.
public class BigMath {
    public static void main(String[] args) {
        BigInteger f = BigInteger.ONE;
        for (int i = 2; i <= 30; i++) {
            f = f.multiply(BigInteger.valueOf(i));
        }
        System.out.println(f + " " + f.negate().mod(BigInteger.valueOf(1_000_003)));
        for (int bits : new int[] {100, 3_000, 10_000, 40_000}) {
            BigInteger a = BigInteger.valueOf(3).pow(bits * 5 / 8);
            BigInteger b = BigInteger.ONE.shiftLeft(bits).subtract(BigInteger.TEN);
            BigInteger p = a.multiply(b);
            System.out.println(bits + " " + p.bitLength() + " " + p.hashCode() + " "
                    + a.multiply(a).equals(a.pow(2)) + " " + p.divide(b).equals(a));
        }
        Duration d = Duration.ofMillis(-1500).plusHours(2).multipliedBy(3);
        System.out.println(d + " " + d.toSeconds() + " " + d.getNano() + " " + d.compareTo(Duration.ofDays(1)));
    }
}
