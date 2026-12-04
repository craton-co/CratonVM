// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

use super::*;

fn fs(x: f32) -> i64 {
    f_slot(x)
}

fn ds(x: f64) -> i64 {
    d_slot(x)
}

#[test]
fn arithmetic_follows_ieee_and_java_remainder() {
    assert_eq!(arith(0x62, fs(0.1), fs(0.2)), Some(fs(0.1 + 0.2)));
    assert_eq!(arith(0x6F, ds(1.0), ds(0.0)), Some(ds(f64::INFINITY)));
    // Java's remainder truncates toward zero and keeps the dividend's sign.
    assert_eq!(arith(0x73, ds(-7.5), ds(2.0)), Some(ds(-1.5)));
    assert_eq!(arith(0x72, fs(5.5), fs(-2.0)), Some(fs(1.5)));
    assert_eq!(neg(0x77, ds(0.0)), ds(-0.0));
    // A float slot is sign-extended like an int slot.
    assert_eq!(fs(-1.0), i64::from(0xBF80_0000_u32 as i32));
}

#[test]
fn conversions_saturate_and_send_nan_to_zero() {
    assert_eq!(convert(0x8E, ds(1e300)), Some(i64::from(i32::MAX)));
    assert_eq!(convert(0x8F, ds(-1e300)), Some(i64::MIN));
    assert_eq!(convert(0x8B, fs(f32::NAN)), Some(0));
    assert_eq!(convert(0x8E, ds(-2.9)), Some(-2));
    assert_eq!(convert(0x86, -3), Some(fs(-3.0)));
    // long to float rounds to nearest.
    assert_eq!(convert(0x89, (1 << 24) + 1), Some(fs(16_777_216.0)));
    assert_eq!(convert(0x90, ds(0.1)), Some(fs(0.1)));
    assert_eq!(convert(0x88, 0), None);
}

#[test]
fn comparisons_order_nan_per_opcode() {
    assert_eq!(compare(0x97, ds(1.0), ds(2.0)), Some(-1));
    assert_eq!(compare(0x98, ds(2.0), ds(2.0)), Some(0));
    assert_eq!(compare(0x95, fs(3.0), fs(2.0)), Some(1));
    assert_eq!(compare(0x95, fs(f32::NAN), fs(0.0)), Some(-1));
    assert_eq!(compare(0x96, fs(f32::NAN), fs(0.0)), Some(1));
    assert_eq!(compare(0x98, ds(0.0), ds(-0.0)), Some(0));
}
