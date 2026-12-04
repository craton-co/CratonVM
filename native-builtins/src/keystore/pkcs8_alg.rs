// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#[allow(unused_imports)]
use super::*;

/// Stamp store `id` on `this`, which must be the CURRENT address (the id is
/// written through it, and it is recorded as the store's carrier).
pub(super) fn set_store_id(ctx: &mut dyn NativeContext, this: ObjectRef, id: i32) {
    // gc-common w14-f: an object re-stamped with another id (a load that
    // could not replace its old store in place) stops carrying the old one.
    let previous = get_store_id(ctx, this);
    ctx.set_field_by_name(this, "cratonvm$keystore$storeId", Value::Int(id));
    // Only into the synthetic layout's slot: on a real `KeyStoreDelegator` /
    // `PKCS12KeyStore` slot 4 is a real field, which this used to null
    // (gc-common w34-c, see `store_id_slot_is_synthetic`).
    if store_id_slot_is_synthetic(&*ctx, this) {
        ctx.set_field(this, FIELD_STORE_ID, Value::Int(id));
    }
    // Always record in the identity side-table so retrieval works even when the
    // KeyStoreSpi object has no usable field (real JavaKeyStore$JKS = 1 field).
    // Filed under `this`'s weak lock key (current: the id was just written
    // through it), so the row goes with `this` and no other object -- a later
    // one, or a LIVE one with the same identity hash -- ever resolves it
    // (gc-common w13-a, w27-b).
    file_store_id_row(&*ctx, this, id);
    // The store lives while `this` does (gc-common w14-f). An object with no
    // identity hash pins it instead.
    note_store_carrier(&*ctx, this, id);
    if previous != 0 && previous != id {
        forget_store_carrier(&*ctx, this, previous);
    }
}

/// Map the first byte of a PKCS#8 DER to a coarse algorithm index. RSA and
/// EC are the only two we expect from a TLS keystore. Default to RSA-ish.
pub(super) fn detect_algo_idx(key_der: &[u8]) -> i32 {
    // PKCS#8 PrivateKeyInfo: SEQUENCE { Integer 0, AlgorithmIdentifier, OCTET STRING }
    // AlgorithmIdentifier: SEQUENCE { OID, optional params }. RSA OID is
    // 1.2.840.113549.1.1.1 (DER `06 09 2A 86 48 86 F7 0D 01 01 01`).
    // EC OID is `1.2.840.10045.2.1` (`06 07 2A 86 48 CE 3D 02 01`).
    let needle_rsa = [
        0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01,
    ];
    let needle_ec = [0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
    if find_subseq(key_der, &needle_rsa).is_some() {
        return 6; // RSA
    }
    if find_subseq(key_der, &needle_ec).is_some() {
        return 7; // EC
    }
    6 // default RSA
}

pub(super) fn find_subseq(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    for i in 0..=hay.len() - needle.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
    }
    None
}

pub(super) fn fnv1a_32(b: &[u8]) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for &x in b {
        h ^= x as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}
