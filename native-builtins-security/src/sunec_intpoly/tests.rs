use super::*;
use num_bigint::BigUint;

// Limb vectors captured from JDK 25's real

// MontgomeryIntegerPolynomialP256.{mult,square} (ecprobe_tmp/MontSamples.java).
// Each MULT entry is (a_limbs, b_limbs, expected_r_limbs).
#[rustfmt::skip]
const MULT_VECTORS: &[(&[i64; 5], &[i64; 5], &[i64; 5])] = &[
    // zero * x
    (&[0x0, 0x0, 0x0, 0x0, 0x0],
     &[0xdeadbeefd, 0x300000000000, 0xffffff2152411, 0x1102fffffffff, 0xeadbeeef1524],
     &[0x0, 0x0, 0x0, 0x0, 0x0]),
    // one(mont) * x
    (&[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff],
     &[0x99998962fc961, 0x68acf1356999, 0x66666676af37c, 0xf1377530eca96, 0xfc962fc868ac],
     &[0x99998962fc961, 0x68acf1356999, 0x66666676af37c, 0xf1377530eca96, 0xfc962fc868ac]),
    // x * one(mont)
    (&[0xba997530eca87, 0x790000000fedc, 0x2345668acf135, 0x3578fffffff01, 0x654320efacf1],
     &[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff],
     &[0xba997530eca87, 0x790000000fedc, 0x2345668acf135, 0x3578fffffff01, 0x654320efacf1]),
    // (p-1) * (p-1)
    (&[0xfffffffffffef, 0x10fffffffffff, 0x0, 0x11000000000, 0xffffffef0000],
     &[0xfffffffffffef, 0x10fffffffffff, 0x0, 0x11000000000, 0xffffffef0000],
     &[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff]),
    // random 1
    (&[0x842eff98a9759, 0xe0996c9949873, 0xadd036e077ccf, 0x9c4a28b369013, 0x9b18fd15a035],
     &[0xfdeef74613ef0, 0xd1abc768a0775, 0x7492792376809, 0x871743f7451f6, 0x51d467691430],
     &[0x5d345a7ca4667, 0xb48fc3b761b32, 0x3eb9eb427c5d3, 0xf10a7242677fc, 0x1c5bea89843c]),
    // random 2
    (&[0xfffee789abcc6, 0x54aaaaaab7fff, 0x21876543, 0x431f555555400, 0x789abcbf8765],
     &[0xaaa899999996e, 0x5eccccccaaaaa, 0x5555575555555, 0x77e5333333755, 0xeeeeeee57777],
     &[0xca82d7fcf7571, 0x251b27abfacdd, 0x1eb83d0c8db0e, 0x8632fde04ab05, 0xb44cc347d916]),
];

// SQUARE entries (a_limbs, expected_r_limbs) from the real JDK square().
#[rustfmt::skip]
const SQUARE_VECTORS: &[(&[i64; 5], &[i64; 5])] = &[
    (&[0x842eff98a9759, 0xe0996c9949873, 0xadd036e077ccf, 0x9c4a28b369013, 0x9b18fd15a035],
     &[0x4f4424402354b, 0xb23fcdfd72be7, 0xf1bea8600adff, 0x68720d8f836c7, 0x7366dace0f4b]),
    (&[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff],
     &[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff]),
    (&[0xfffffffffffef, 0x10fffffffffff, 0x0, 0x11000000000, 0xffffffef0000],
     &[0x10, 0xf000000000000, 0xfffffffffffff, 0xffeffffffffff, 0xfffff]),
];

// (a, b, r) from HotSpot 25.0.4+7 `-Xint` (the Java body), out-of-range
// limbs: `SbrW5Bigint.java limbs`, 2026-09-29.
#[rustfmt::skip]
const HOTSPOT_EDGE_VECTORS: &[(&[i64; 5], &[i64; 5], &[i64; 5])] = &[
    (&[-1, -1, -1, -1, -1], &[-1, -1, -1, -1, -1],
     &[2903124356194211, 3672921276709762, 3375846714481153, 1410745367181051, 233113644889080]),
    (&[i64::MIN, i64::MIN, i64::MIN, i64::MIN, i64::MIN], &[1, 2, 3, 4, 5],
     &[844424795945008, 846073794949328, 3660823158874496, 2251802764921600, 17592186051841]),
    (&[4503599627370496, 4503599627370496, 4503599627370496, 4503599627370496, 4503599627370496],
     &[4503599627370495, 4503599627370495, 4503599627370495, 4503599627370495, 4503599627370495],
     &[4204395025727487, 4221986406465536, 4220956151185664, 4221024868565248, 4502491525808386]),
    (&[4503599627370495, 17592186044415, 0, 68719476736, 281474976645120],
     &[4503599627370495, 17592186044415, 0, 68719476736, 281474976645120],
     &[0, 0, 0, 0, 0]),
    (&[-1, 0, -1, 0, -1], &[i64::MAX, 12345, i64::MAX, -98765, 7],
     &[2445590755185333, 1147828580619821, 1969976928259022, 3121627012799220, 21500584191914]),
];

/// An independent, value-level reference: `a*b*2^-260 mod p` through
/// `num-bigint`, canonical limbs out. For canonical inputs the Java body
/// is fully reduced, so the two must agree limb for limb.
fn value_mult(a: &[i64; 5], b: &[i64; 5]) -> [i64; 5] {
    let p = BigUint::parse_bytes(
        b"ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
        16,
    )
    .unwrap();
    let dec = |l: &[i64; 5]| {
        let mut x = BigUint::from(0u8);
        for i in (0..5).rev() {
            x = (x << 52u32) + BigUint::from(l[i] as u64);
        }
        x
    };
    let r = (BigUint::from(1u8) << 260u32) % &p;
    let r_inv = r.modpow(&(&p - 2u32), &p);
    let mut v = dec(a) * dec(b) % &p * r_inv % &p;
    let mask = BigUint::from(LIMB_MASK as u64);
    let mut out = [0i64; 5];
    for slot in out.iter_mut() {
        *slot = (&v & &mask).iter_u64_digits().next().unwrap_or(0) as i64;
        v >>= 52u32;
    }
    out
}

#[test]
fn mult_matches_jdk_byte_for_byte() {
    for (a, b, expect) in MULT_VECTORS {
        assert_eq!(
            &jdk_mult(a, b),
            *expect,
            "mult mismatch for a={a:x?} b={b:x?}"
        );
    }
}

#[test]
fn square_matches_jdk_and_equals_mult_self() {
    for (a, expect) in SQUARE_VECTORS {
        assert_eq!(&jdk_mult(a, a), *expect, "square mismatch for a={a:x?}");
    }
}

/// Random canonical field elements: the transcription agrees with the
/// value-level reference (an independent code path) and stays canonical.
#[test]
fn canonical_inputs_agree_with_the_value_reference() {
    let p_limbs = MODULUS;
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let lt_p = |x: &[i64; 5]| {
        for i in (0..5).rev() {
            if x[i] != p_limbs[i] {
                return x[i] < p_limbs[i];
            }
        }
        false
    };
    let mut checked = 0;
    while checked < 2000 {
        let mut a = [0i64; 5];
        let mut b = [0i64; 5];
        for i in 0..5 {
            a[i] = (next() as i64) & LIMB_MASK;
            b[i] = (next() as i64) & LIMB_MASK;
        }
        a[4] &= 0xffff_ffff_ffff; // below 2^256
        b[4] &= 0xffff_ffff_ffff;
        if !lt_p(&a) || !lt_p(&b) {
            continue;
        }
        let got = jdk_mult(&a, &b);
        assert_eq!(got, value_mult(&a, &b), "a={a:x?} b={b:x?}");
        for limb in got {
            assert!(
                (0..(1i64 << 52)).contains(&limb),
                "non-canonical limb {limb:#x}"
            );
        }
        checked += 1;
    }
}

/// Out-of-range limbs are where the old value-level body diverged: the
/// Java body is plain wrapping `long` arithmetic there, not a field
/// operation. The expected limbs are HotSpot 25.0.4+7's (`-Xint`, the Java
/// body) for `MontgomeryIntegerPolynomialP256.ONE.mult`, printed by
/// `SbrW5Bigint.java limbs`.
#[test]
fn out_of_range_limbs_follow_the_java_arithmetic() {
    for (a, b, expect) in HOTSPOT_EDGE_VECTORS {
        assert_eq!(&jdk_mult(a, b), *expect, "a={a:x?} b={b:x?}");
    }
}

#[test]
fn intpoly_25519_matches_hotspot25_and_bigint_congruence() {
    use num_bigint::BigInt;

    let mut a1 = [0i64; 10];
    let mut b1 = [0i64; 10];
    let mut seq = [0i64; 10];
    for i in 0..10 {
        a1[i] = (1i64 << 24) - 100 - (i as i64) * 17;
        b1[i] = (1i64 << 23) + (i as i64) * 12345;
        seq[i] = if i % 2 == 0 { 1 } else { -1 } * (1_000_000 + (i as i64) * 99_991);
    }
    let neg = [-7_777_777i64; 10];
    assert_eq!(
        jdk_25519_mult(&a1, &b1),
        [
            -17981376, 456426, 30647602, -1358076, 31827450, -10843221, -1982030, -15527514,
            8799521, -2939461
        ]
    );
    assert_eq!(
        jdk_25519_square(&a1),
        [
            -25093264, 10678917, 8928469, -30543017, 26306764, -22024205, 25615248, -32276895,
            5450538, 4404393
        ]
    );
    assert_eq!(jdk_25519_square(&a1), jdk_25519_mult(&a1, &a1));
    assert_eq!(
        jdk_25519_mult(&neg, &seq),
        [
            32292512, -2050345, 19505338, 10735456, 6719537, 23521257, -6066264, -30801806,
            -18852064, -18016005
        ]
    );
    assert_eq!(
        jdk_25519_square(&seq),
        [
            17082208, 21560086, -21022863, 32766842, 25965083, 30505436, 14796433, 23807656,
            3548265, 21705287
        ]
    );
    assert_eq!(jdk_25519_reduce(&seq), seq);

    let p = (BigInt::from(1u8) << 255u32) - BigInt::from(19u8);
    let eval = |l: &[i64; 10]| {
        let mut acc = BigInt::from(0);
        for (i, &v) in l.iter().enumerate() {
            acc += BigInt::from(v) << (26 * i as u32);
        }
        ((acc % &p) + &p) % &p
    };
    let mut s = 0x1234_5678_9abc_def0u64;
    for _ in 0..300 {
        let mut a = [0i64; 10];
        let mut b = [0i64; 10];
        for i in 0..10 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            a[i] = (s as i64) >> 37; // signed redundant limbs in [-2^26, 2^26)
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            b[i] = (s as i64) >> 37;
        }
        let m = jdk_25519_mult(&a, &b);
        let sq = jdk_25519_square(&a);
        let red = jdk_25519_reduce(&a);
        assert_eq!(eval(&m), (eval(&a) * eval(&b)) % &p);
        assert_eq!(sq, jdk_25519_mult(&a, &a));
        assert_eq!(eval(&red), eval(&a));
    }
}

#[test]
fn intpoly_p384_matches_hotspot25_and_bigint_congruence() {
    use num_bigint::BigInt;

    let mut a1 = [0i64; 14];
    let mut b1 = [0i64; 14];
    let mut seq = [0i64; 14];
    for i in 0..14 {
        a1[i] = (1i64 << 24) - 100 - (i as i64) * 17;
        b1[i] = (1i64 << 23) + (i as i64) * 12345;
        seq[i] = if i % 2 == 0 { 1 } else { -1 } * (1_000_000 + (i as i64) * 99_991);
    }
    let neg = [-7_777_777i64; 14];
    assert_eq!(
        jdk_p384_mult(&a1, &b1),
        [
            20433664, -7735337, -90179173, -9773172, 82727070, -84004282, -111648115, 45729184,
            -107764622, -94360205, 18675547, 17618693, -4980753, 43429309
        ]
    );
    assert_eq!(
        jdk_p384_square(&a1),
        [
            -120603120, -60516323, 124956638, 96270543, 16014266, -54313745, -3263912, 26062844,
            -32661080, -13960783, 126020511, 110654445, -110333270, -50341916
        ]
    );
    assert_eq!(jdk_p384_square(&a1), jdk_p384_mult(&a1, &a1));
    assert_eq!(
        jdk_p384_mult(&neg, &seq),
        [
            32821184, -130342585, -111101720, 99969898, -61874982, -31341029, 81037575, 25976701,
            -125769230, 29814698, 34145766, 56642866, 7317337, 83471295
        ]
    );
    assert_eq!(
        jdk_p384_square(&seq),
        [
            52700416, -60783775, 58710872, -96252703, -54973672, 55289594, -3222682, -48596628,
            72424674, -44538968, -37931891, -95765135, -96493015, 83087658
        ]
    );
    assert_eq!(jdk_p384_reduce(&seq), seq);

    let p = (BigInt::from(1u8) << 384u32)
        - (BigInt::from(1u8) << 128u32)
        - (BigInt::from(1u8) << 96u32)
        + (BigInt::from(1u8) << 32u32)
        - BigInt::from(1u8);
    let eval = |l: &[i64; 14]| {
        let mut acc = BigInt::from(0);
        for (i, &v) in l.iter().enumerate() {
            acc += BigInt::from(v) << (28 * i as u32);
        }
        ((acc % &p) + &p) % &p
    };
    let mut s = 0xfedc_ba98_7654_3210u64;
    for _ in 0..300 {
        let mut a = [0i64; 14];
        let mut b = [0i64; 14];
        for i in 0..14 {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            a[i] = (s as i64) >> 35; // signed redundant limbs in [-2^28, 2^28)
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            b[i] = (s as i64) >> 35;
        }
        let m = jdk_p384_mult(&a, &b);
        let sq = jdk_p384_square(&a);
        let red = jdk_p384_reduce(&a);
        assert_eq!(eval(&m), (eval(&a) * eval(&b)) % &p);
        assert_eq!(sq, jdk_p384_mult(&a, &a));
        assert_eq!(eval(&red), eval(&a));
    }
}

#[test]
fn all_sunec_intpoly_triples_register_as_intrinsic_and_preserve_category() {
    use cratonvm_native_api::NativeKind;
    let mut r = NativeMethodRegistry::new();
    r.set_real_jdk(true);
    register_sunec_intpoly_with_jit_policy(&mut r, false);
    for (c, m, d) in [
        (CLASS, "mult", "([J[J[J)V"),
        (CLASS, "square", "([J[J)V"),
        (CLASS_25519, "mult", "([J[J[J)V"),
        (CLASS_25519, "square", "([J[J)V"),
        (CLASS_25519, "reduce", "([J)V"),
        (CLASS_P384, "mult", "([J[J[J)V"),
        (CLASS_P384, "square", "([J[J)V"),
        (CLASS_P384, "reduce", "([J)V"),
        (CLASS_BASE, "conditionalAssign", "(I[J[J)V"),
        (CLASS_BASE, "conditionalSwap", "(I[J[J)V"),
    ] {
        assert_eq!(r.kind_of(c, m, d), Some(NativeKind::Intrinsic), "{c}.{m}{d}");
    }

    let mut r_jit = NativeMethodRegistry::new();
    r_jit.set_real_jdk(true);
    register_sunec_intpoly_with_jit_policy(&mut r_jit, true);
    assert_eq!(r_jit.kind_of(CLASS_P384, "mult", "([J[J[J)V"), Some(NativeKind::Intrinsic));
    assert_eq!(r_jit.kind_of(CLASS_25519, "mult", "([J[J[J)V"), None);
    assert_eq!(r_jit.kind_of(CLASS_BASE, "conditionalSwap", "(I[J[J)V"), None);
}
