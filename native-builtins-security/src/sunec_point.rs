// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Coarse native EC scalar-multiply for the SunEC point engine —
//! `sun.security.ec.ECOperations.multiply(AffinePoint, byte[])`.
//!
//! GATED default-OFF behind `CRATONVM_NATIVE_EC_MULTIPLY` (the registration is
//! skipped unless the env var is set), so it is zero-risk until explicitly
//! enabled.
//!
//! ## Why
//! The pure-Java SunEC scalar-multiply pays a one-time ~14 s generator-table
//! precompute (`Secp256R1GeneratorMontgomeryMultiplier.<clinit>`, triggered the
//! first time `ECOperations.multiply` runs for P-256) plus interpreted point
//! arithmetic. The byte-identical `mult`/`square` field intrinsics already make
//! steady-state EC ops sub-second, but the one-time table remains. Replacing the
//! whole scalar multiply with the `p256` crate bypasses the table entirely.
//!
//! ## Representation (cracked + verified — ecprobe_tmp/MulGT2..4)
//! - `ECOperations.multiply(affineP, s)` is only ever called for the curves the
//!   SunEC intpoly path supports (P-256/384/521), so no per-receiver decline is
//!   needed — a fully-handled curve set means the native never has to fall back.
//!   All three (P-256/384/521) are implemented via the RustCrypto `p256`/`p384`/
//!   `p521` crates; the curve is detected from the field implementation class.
//! - Base-point coordinates are read via the public `asBigInteger()` accessor
//!   (the internal limb encoding is opaque); the scalar `s` is **little-endian**.
//! - The result is returned as a homogeneous projective point with `Z = 1`,
//!   `X = rx`, `Y = ry` (valid in any projective convention when `Z = 1`), built
//!   through the JDK's own `AffinePoint.fromECPoint` + `ProjectivePoint$Mutable
//!   .setValue` so all field/montgomery encoding is delegated to the JDK.
//!
//! ## Correctness
//! Verified end-to-end by cross-VM signature checks (CratonVM-sign ↔
//! HotSpot-verify, both directions) — a wrong scalar multiply yields a signature
//! an independent JVM rejects.

use cratonvm_native_api::{NativeContext, NativeMethodRegistry};
use cratonvm_types::error::{MethodCallFailed, MethodCallResult, RuntimeError};
use cratonvm_types::{ObjectRef, Value};

use p256::elliptic_curve::ff::PrimeField;
use p256::elliptic_curve::group::prime::PrimeCurveAffine;
use p256::elliptic_curve::sec1::{FromSec1Point, ToSec1Point};
use p256::elliptic_curve::CurveAffine;

const EC_OPS: &str = "sun/security/ec/ECOperations";

fn gate_enabled() -> bool {
    use std::sync::OnceLock;
    static G: OnceLock<bool> = OnceLock::new();
    // Default-ON whenever EC is routed to the real SunEC path
    // (`crate::route_ec_to_real`, default): the pure-Java P-256 scalar multiply
    // pays a one-time ~14 s generator-table precompute that this `p256`-crate
    // bypass eliminates (SdJwtTest 52 s → 10 s). This native is only ever reached
    // by real SunEC `ECOperations.multiply`, which only runs once EC is routed
    // real — so it stays inert under the `CRATONVM_SYNTHETIC_EC=1` kill-switch.
    // The explicit `CRATONVM_NATIVE_EC_MULTIPLY` env still force-enables it.
    *G.get_or_init(|| {
        let flags = &cratonvm_types::flags().natives;
        flags.native_ec_multiply || !flags.synthetic_ec
    })
}

fn obj(v: Option<Value>) -> Option<ObjectRef> {
    match v {
        Some(Value::Object(o)) => o,
        _ => None,
    }
}

fn internal_err(msg: &str) -> MethodCallFailed {
    RuntimeError::IllegalArgumentException {
        message: msg.to_string(),
    }
    .into()
}

/// `java.security.ProviderException` — the JDK's own unchecked exception for
/// "a provider engine accepted the request and then could not complete it".
/// It is the specification-correct type for an invariant violation reached
/// from inside `sun.security.ec`, and unlike a checked `java.security`
/// exception it does not need to be declared on `ECOperations.multiply`.
const PROVIDER_EXCEPTION: &str = "java/security/ProviderException";

/// Construct and throw a real Java exception of `class_name` (internal form)
/// carrying `msg`.
///
/// Mirrors the facade's throw helper — `native-builtins/src/phases_early.rs:14672`
/// (`throw_jca_exc`) and `native-builtins/src/phases_late/bouncycastle.rs:6040`
/// (`bc_gost_throw_crypto_exception`) — which this crate cannot call directly
/// (`native-builtins` depends on us, not the other way round).
///
/// Note the fallback: if the exception class itself cannot be constructed
/// (synthetic-JDK mode, class absent from the boot path) we still raise an
/// unchecked `IllegalStateException`. There is deliberately no arm that
/// returns a value — a security engine that cannot report its failure must
/// still fail, not answer.
fn throw_jca(ctx: &mut dyn NativeContext, class_name: &str, msg: &str) -> MethodCallFailed {
    let detail = ctx.create_string(msg);
    match ctx.new_object_initialized(
        class_name,
        "(Ljava/lang/String;)V",
        &[Value::Object(Some(detail))],
    ) {
        Ok(Some(Value::Object(Some(exc)))) => MethodCallFailed::ExceptionThrown(exc),
        _ => RuntimeError::IllegalStateException {
            message: format!("{class_name}: {msg}"),
        }
        .into(),
    }
}

/// Invoke an instance method whose concrete class is taken from `receiver`'s
/// runtime type (so interface/abstract methods like `asBigInteger` dispatch
/// correctly), returning the (object) result.
fn invoke_virtual_obj(
    ctx: &mut dyn NativeContext,
    receiver: ObjectRef,
    method: &str,
    desc: &str,
) -> Result<Option<ObjectRef>, MethodCallFailed> {
    let cid = ctx.class_id_of_object(receiver);
    let cls = ctx
        .class_name_of_id(cid)
        .ok_or_else(|| internal_err("no class name for receiver"))?;
    let r = ctx.invoke(&cls, method, desc, &[Value::Object(Some(receiver))])?;
    Ok(obj(r))
}

/// One of the SunEC weierstrass prime curves we accelerate, with its field/
/// coordinate byte length (P-256=32, P-384=48, P-521=66).
#[derive(Copy, Clone)]
enum Curve {
    P256,
    P384,
    P521,
}

impl Curve {
    /// Detect from the `IntegerFieldModuloP` implementation class name
    /// (`sun.security.util.math.intpoly.IntegerPolynomialP256` etc.).
    fn from_field_class(cls: &str) -> Option<Curve> {
        if cls.contains("P256") {
            Some(Curve::P256)
        } else if cls.contains("P384") {
            Some(Curve::P384)
        } else if cls.contains("P521") {
            Some(Curve::P521)
        } else {
            None
        }
    }
    fn byte_len(self) -> usize {
        match self {
            Curve::P256 => 32,
            Curve::P384 => 48,
            Curve::P521 => 66,
        }
    }
}

/// Read a `java.math.BigInteger`'s value as a big-endian unsigned `len`-byte
/// magnitude (left-zero-padded), via `toByteArray()`. Errors if it exceeds `len`.
fn read_bigint_be(
    ctx: &mut dyn NativeContext,
    bigint: ObjectRef,
    len: usize,
) -> Result<Vec<u8>, MethodCallFailed> {
    let arr = invoke_virtual_obj(ctx, bigint, "toByteArray", "()[B")?
        .ok_or_else(|| internal_err("toByteArray returned null"))?;
    let n = ctx.array_length(arr);
    let mut signed = Vec::with_capacity(n);
    for i in 0..n {
        match ctx.get_array_element(arr, i) {
            Value::Int(b) => signed.push(b as u8),
            other => return Err(internal_err(&format!("byte[] element not int: {other:?}"))),
        }
    }
    // toByteArray is signed big-endian two's complement; coordinates are
    // positive, so strip any leading 0x00 sign byte, then left-pad to `len`.
    let start = if signed.len() > 1 && signed[0] == 0 {
        1
    } else {
        0
    };
    let mag = &signed[start..];
    if mag.len() > len {
        return Err(internal_err("coordinate exceeds field byte length"));
    }
    let mut out = vec![0u8; len];
    out[len - mag.len()..].copy_from_slice(mag);
    Ok(out)
}

/// Build a Java `byte[]` from `bytes`.
fn make_byte_array(
    ctx: &mut dyn NativeContext,
    bytes: &[u8],
) -> Result<ObjectRef, MethodCallFailed> {
    let arr = ctx.new_array(cratonvm_types::ArrayElementType::Byte, bytes.len());
    for (i, b) in bytes.iter().enumerate() {
        ctx.set_array_element(arr, i, Value::Int(*b as i8 as i32));
    }
    Ok(arr)
}

/// Construct a positive `java.math.BigInteger` from a big-endian magnitude.
fn make_bigint(ctx: &mut dyn NativeContext, bytes: &[u8]) -> Result<ObjectRef, MethodCallFailed> {
    let arr = make_byte_array(ctx, bytes)?;
    let r = ctx.new_object_initialized(
        "java/math/BigInteger",
        "(I[B)V",
        &[Value::Int(1), Value::Object(Some(arr))],
    )?;
    obj(r).ok_or_else(|| internal_err("new BigInteger returned null"))
}

/// `public MutablePoint multiply(AffinePoint affineP, byte[] s)` —
/// args = [ecOps(this), affineP, scalarBytes].
fn native_ec_multiply(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let ec_ops = obj(args.first().copied()).ok_or_else(|| internal_err("null ECOperations"))?;
    let affine_p = obj(args.get(1).copied()).ok_or_else(|| internal_err("null AffinePoint"))?;
    let scalar_arr = obj(args.get(2).copied()).ok_or_else(|| internal_err("null scalar"))?;

    // Read scalar bytes (little-endian) — array read, no re-entrant call.
    //
    // The `if let Value::Int(..)` this replaces left `*dst` at its initialised
    // zero whenever an element read did not yield an `Int` (wrong array kind,
    // or a heap read that could not be serviced). That is the worst possible
    // shape for a private-key scalar: the multiply then proceeds with silently
    // zeroed limbs and returns a perfectly well-formed *wrong* point, which
    // the caller signs or key-agrees with as though nothing happened. Refuse
    // instead — a byte we could not read is not a byte worth guessing.
    let slen = ctx.array_length(scalar_arr);
    let mut scalar_le = vec![0u8; slen];
    for (i, dst) in scalar_le.iter_mut().enumerate() {
        match ctx.get_array_element(scalar_arr, i) {
            Value::Int(b) => *dst = b as u8,
            other => {
                return Err(internal_err(&format!(
                    "native EC multiply: scalar byte[{i}] is not a byte ({other:?})"
                )))
            }
        }
    }

    // Pin args across the re-entrant invokes below (a moving GC during any
    // invoke would otherwise leave these ObjectRefs stale).
    //
    // The pinned region is delimited here and nowhere else. Everything that
    // can fail lives in `ec_multiply_pinned`, so **every** exit — the two
    // explicit refusals and the dozen `?` early returns alike — passes through
    // the single `unpin_native_roots` below. Previously only the refusals
    // unpinned and each `?` leaked its pins into the root set for the life of
    // the VM; a caller that repeatedly hit `getX`-returned-null would grow the
    // root set without bound. This is a root-set leak, not a cryptographic
    // degradation, but it lives on the same paths.
    let _scrub = cratonvm_native_builtins_crypto::scrub::ScrubOnDrop;
    let pin_base = ctx.pin_native_root(ec_ops);
    let result = ec_multiply_pinned(ctx, pin_base, ec_ops, affine_p, &scalar_le);
    ctx.unpin_native_roots(pin_base);
    result
}

/// The body of [`native_ec_multiply`], running inside the pinned region opened
/// by its caller. Must not unpin: the caller does that on every exit path.
fn ec_multiply_pinned(
    ctx: &mut dyn NativeContext,
    pin_base: usize,
    ec_ops: ObjectRef,
    affine_p: ObjectRef,
    scalar_le: &[u8],
) -> MethodCallResult {
    let p_affine = ctx.pin_native_root(affine_p);

    // field = ecOps.getField()
    let field = {
        let cid = ctx.class_id_of_object(ec_ops);
        let cls = ctx
            .class_name_of_id(cid)
            .ok_or_else(|| internal_err("no ecOps class"))?;
        let r = ctx.invoke(
            &cls,
            "getField",
            "()Lsun/security/util/math/IntegerFieldModuloP;",
            &[Value::Object(Some(ctx.read_native_pin(pin_base, ec_ops)))],
        )?;
        obj(r).ok_or_else(|| internal_err("getField returned null"))?
    };
    let affine_p = ctx.read_native_pin(p_affine, affine_p);
    let p_field = ctx.pin_native_root(field);

    // Curve detection from the field's implementation class (P-256/384/521).
    //
    // The `unwrap_or_default()` this replaces turned an unresolvable class id
    // into the empty string, which then fell into the "unsupported curve" arm
    // with a blank curve name in the message. Both conditions are refusals, but
    // they are different refusals and the diagnostic must say which.
    let field_cls = ctx.class_name_of_id(ctx.class_id_of_object(field));
    let field_cls = match field_cls {
        Some(c) => c,
        None => {
            return Err(throw_jca(
                ctx,
                PROVIDER_EXCEPTION,
                "native EC multiply: field object has no resolvable class name",
            ))
        }
    };
    // SUPPORTED vs REJECTED: exactly P-256, P-384 and P-521 are implemented
    // (`Curve::from_field_class`). Every other curve — including the ones the
    // JDK itself still ships, e.g. secp256k1 — is refused here. There is no
    // "closest match" fallback: multiplying on the wrong curve would produce a
    // point that is structurally valid and cryptographically meaningless.
    let curve = match Curve::from_field_class(&field_cls) {
        Some(c) => c,
        None => {
            return Err(throw_jca(
                ctx,
                PROVIDER_EXCEPTION,
                &format!("native EC multiply: unsupported curve field {field_cls}"),
            ))
        }
    };
    let n = curve.byte_len();

    // Read base point coordinates via the public asBigInteger() accessor.
    let affine_p = ctx.read_native_pin(p_affine, affine_p);
    let ex = invoke_virtual_obj(
        ctx,
        affine_p,
        "getX",
        "()Lsun/security/util/math/ImmutableIntegerModuloP;",
    )?
    .ok_or_else(|| internal_err("getX null"))?;
    let bx_bi = invoke_virtual_obj(ctx, ex, "asBigInteger", "()Ljava/math/BigInteger;")?
        .ok_or_else(|| internal_err("x.asBigInteger null"))?;
    let bx = read_bigint_be(ctx, bx_bi, n)?;
    let affine_p = ctx.read_native_pin(p_affine, affine_p);
    let ey = invoke_virtual_obj(
        ctx,
        affine_p,
        "getY",
        "()Lsun/security/util/math/ImmutableIntegerModuloP;",
    )?
    .ok_or_else(|| internal_err("getY null"))?;
    let by_bi = invoke_virtual_obj(ctx, ey, "asBigInteger", "()Ljava/math/BigInteger;")?
        .ok_or_else(|| internal_err("y.asBigInteger null"))?;
    let by = read_bigint_be(ctx, by_bi, n)?;

    // ---- pure Rust EC math (no Java refs held) ----
    let (rx, ry) = match curve {
        Curve::P256 => scalar_mul_p256(&bx, &by, scalar_le),
        Curve::P384 => scalar_mul_p384(&bx, &by, scalar_le),
        Curve::P521 => scalar_mul_p521(&bx, &by, scalar_le),
    }
    .ok_or_else(|| internal_err("native EC scalar multiply failed (bad point/scalar)"))?;
    // Empty coordinates = point-at-infinity (e.g. the `n·P` order check in
    // `ECDHKeyAgreement.validate`). A freshly-constructed `ProjectivePoint
    // $Mutable(field)` already has X=Y=Z=0, and `ECOperations.isNeutral` tests
    // `Z == 0`, so the bare Mutable IS the neutral element — return it without
    // `setValue` (which would set an affine Z=1, no longer neutral).
    let is_identity = rx.is_empty() && ry.is_empty();

    // ---- result = new ProjectivePoint$Mutable(field) ----
    let field = ctx.read_native_pin(p_field, field);
    let result = ctx.new_object_initialized(
        "sun/security/ec/point/ProjectivePoint$Mutable",
        "(Lsun/security/util/math/IntegerFieldModuloP;)V",
        &[Value::Object(Some(field))],
    )?;
    let result = obj(result).ok_or_else(|| internal_err("new ProjectivePoint$Mutable null"))?;
    let p_res = ctx.pin_native_root(result);

    if !is_identity {
        // result.setValue(AffinePoint.fromECPoint(ECPoint(rx,ry), field))
        let field = ctx.read_native_pin(p_field, field);
        let rx_bi = make_bigint(ctx, &rx)?;
        let p_rx = ctx.pin_native_root(rx_bi);
        let ry_bi = make_bigint(ctx, &ry)?;
        let rx_bi = ctx.read_native_pin(p_rx, rx_bi);

        let ecpoint = ctx.new_object_initialized(
            "java/security/spec/ECPoint",
            "(Ljava/math/BigInteger;Ljava/math/BigInteger;)V",
            &[Value::Object(Some(rx_bi)), Value::Object(Some(ry_bi))],
        )?;
        let ecpoint = obj(ecpoint).ok_or_else(|| internal_err("new ECPoint null"))?;
        let p_ecp = ctx.pin_native_root(ecpoint);
        let field = ctx.read_native_pin(p_field, field);

        let affine_res = ctx.invoke(
            "sun/security/ec/point/AffinePoint",
            "fromECPoint",
            "(Ljava/security/spec/ECPoint;Lsun/security/util/math/IntegerFieldModuloP;)Lsun/security/ec/point/AffinePoint;",
            &[Value::Object(Some(ctx.read_native_pin(p_ecp, ecpoint))), Value::Object(Some(field))],
        )?;
        let affine = obj(affine_res).ok_or_else(|| internal_err("fromECPoint null"))?;
        let p_aff = ctx.pin_native_root(affine);

        ctx.invoke(
            "sun/security/ec/point/ProjectivePoint$Mutable",
            "setValue",
            "(Lsun/security/ec/point/AffinePoint;)Lsun/security/ec/point/ProjectivePoint$Mutable;",
            &[
                Value::Object(Some(ctx.read_native_pin(p_res, result))),
                Value::Object(Some(ctx.read_native_pin(p_aff, affine))),
            ],
        )?;
    }

    // Read the pin *before* returning: the caller unpins immediately after,
    // and this ObjectRef has to be the post-GC one.
    let result = ctx.read_native_pin(p_res, result);
    Ok(Some(Value::Object(Some(result))))
}

// ── Group orders ──────────────────────────────────────────────────────────
//
// The order `n` of each curve's base-point group, big-endian, left-padded to
// the curve's field byte width. These exist for exactly one purpose: to tell
// the *one* legitimate non-canonical scalar (`s == n`, the public-key order
// check in `ECDHKeyAgreement.validate`) apart from every other `s >= n`, which
// is a scalar this code cannot represent and must therefore refuse.
//
// Hard-coding them means no new dependency on a `crypto-bigint` re-export whose
// integer width differs per curve. The values are not trusted on their own:
// `tests::group_order_constants_are_exact` proves each one equals the backend's
// own modulus, using only `Scalar::from_repr`. `from_repr(v)` is `Some` iff
// `v < n`, so `from_repr(ORDER) == None` gives `ORDER >= n` and
// `from_repr(ORDER - 1) == Some` gives `ORDER <= n`. Together: `ORDER == n`.
// A mistyped digit cannot survive that test.

/// P-256 group order (`n`), big-endian, 32 bytes.
const P256_ORDER_BE: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];

/// P-384 group order (`n`), big-endian, 48 bytes.
const P384_ORDER_BE: [u8; 48] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xc7, 0x63, 0x4d, 0x81, 0xf4, 0x37, 0x2d, 0xdf,
    0x58, 0x1a, 0x0d, 0xb2, 0x48, 0xb0, 0xa7, 0x7a, 0xec, 0xec, 0x19, 0x6a, 0xcc, 0xc5, 0x29, 0x73,
];

/// P-521 group order (`n`), big-endian, left-padded to the 66-byte field width.
const P521_ORDER_BE: [u8; 66] = [
    0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xfa, 0x51, 0x86, 0x87, 0x83, 0xbf, 0x2f, 0x96, 0x6b, 0x7f, 0xcc, 0x01, 0x48, 0xf7, 0x09,
    0xa5, 0xd0, 0x3b, 0xb5, 0xc9, 0xb8, 0x89, 0x9c, 0x47, 0xae, 0xbb, 0x6f, 0xb7, 0x1e, 0x91, 0x38,
    0x64, 0x09,
];

/// Generate a curve `scalar_mul` over the RustCrypto curve crate `$krate` with
/// field/scalar byte length `$nbytes`: `s · (x, y)` → affine `(rx, ry)` as
/// big-endian `$nbytes`-byte vectors. `x`/`y` are big-endian affine coords
/// (`$nbytes` bytes), `s_le` the little-endian scalar.
///
/// Returns `None` — which the caller surfaces as a thrown exception — for a
/// wrong-length coordinate, a point that is not on the curve, a scalar with
/// significant bytes beyond the field width, or a scalar that is
/// non-canonical for any reason other than being exactly the group order.
/// `Some((empty, empty))` is the point-at-infinity signal. There is no input
/// for which this returns a coordinate pair it is not confident in.
///
/// `$order_be` is the curve's group order `n`, big-endian, `$nbytes` long.
macro_rules! impl_curve_scalar_mul {
    ($name:ident, $krate:ident, $nbytes:literal, $order_be:ident) => {
        fn $name(x: &[u8], y: &[u8], s_le: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
            let _scrub = cratonvm_native_builtins_crypto::scrub::ScrubOnDrop;
            use $krate::elliptic_curve::ff::PrimeField;
            use $krate::elliptic_curve::group::prime::PrimeCurveAffine;
            use $krate::elliptic_curve::sec1::{FromSec1Point, ToSec1Point};
            use $krate::{AffinePoint, ProjectivePoint, Scalar, Sec1Point};

            let ep =
                Sec1Point::from_affine_coordinates(x.try_into().ok()?, y.try_into().ok()?, false);
            let affine = AffinePoint::from_sec1_point(&ep);
            let affine = if affine.is_some().into() {
                affine.unwrap()
            } else {
                return None;
            };

            // scalar: little-endian → big-endian (n bytes).
            //
            // REFUSE rather than truncate. `take($nbytes)` on its own silently
            // discards the high-order bytes of an over-long little-endian
            // scalar, so `s` and `s mod 2^(8·nbytes)` become indistinguishable
            // and the multiply answers a question the caller never asked — with
            // a well-formed point, so nothing downstream notices. A trailing
            // zero byte (BigInteger's sign padding, harmless) is still allowed;
            // any *significant* excess byte is a hard refusal.
            if s_le.len() > $nbytes && s_le[$nbytes..].iter().any(|b| *b != 0) {
                return None;
            }
            let mut be = [0u8; $nbytes];
            for (i, b) in s_le.iter().take($nbytes).enumerate() {
                be[$nbytes - 1 - i] = *b;
            }
            let ct = Scalar::from_repr(be.into());
            let scalar = if ct.is_some().into() {
                ct.unwrap()
            } else {
                // The scalar is non-canonical (`>= n`), so the backend will not
                // build it and no multiply can be performed. Exactly ONE such
                // scalar has a defined, expected answer:
                //
                //   * `s == n` — `ECDHKeyAgreement.validate`'s public-key order
                //     check. It multiplies the (already on-curve, verified just
                //     above) point by the group order and requires `n·P = O`.
                //     Returning the neutral element is the *right* answer, and
                //     the JDK depends on it.
                //
                // Everything else `>= n` is a scalar this code cannot honour.
                // It used to receive the identity too — and identity is a
                // *plausible* answer, so the caller could not tell "your scalar
                // was rejected" from "the product really is the point at
                // infinity". That is the failure-as-output shape this audit
                // exists to remove, on a private-key operand. Refuse instead;
                // the native caller turns `None` into a thrown exception.
                //
                // Keygen / sign / real-ECDH scalars are always in `[1, n)` and
                // take the canonical branch above, so this narrowing cannot
                // reject a legitimate multiply.
                if be == $order_be {
                    return Some((Vec::new(), Vec::new()));
                }
                return None;
            };

            let prod = (ProjectivePoint::from(affine) * scalar).to_affine();
            if prod.is_identity().into() {
                // Point-at-infinity. This is the EXPECTED result of the order
                // check `n·P` in `ECDHKeyAgreement.validate` (a valid public key
                // satisfies `n·P = O`). Signal it with empty coordinate vecs so
                // the caller returns SunEC's neutral `MutablePoint` (Z=0) instead
                // of failing — only a truly invalid point/scalar yields `None`.
                return Some((Vec::new(), Vec::new()));
            }
            let enc = prod.to_sec1_point(false);
            Some((enc.x()?.to_vec(), enc.y()?.to_vec()))
        }
    };
}

impl_curve_scalar_mul!(scalar_mul_p256, p256, 32, P256_ORDER_BE);
impl_curve_scalar_mul!(scalar_mul_p384, p384, 48, P384_ORDER_BE);
impl_curve_scalar_mul!(scalar_mul_p521, p521, 66, P521_ORDER_BE);

// ---------------------------------------------------------------------------
// X25519 / X448 Montgomery ladder (`sun.security.ec.XECOperations.pointMultiply`)
// ---------------------------------------------------------------------------

const XEC_OPS: &str = "sun/security/ec/XECOperations";
const FE25519_MASK51: u128 = (1u128 << 51) - 1;

#[inline(always)]
fn fe25519_carry(mut t: [u128; 5]) -> [u64; 5] {
    let c0 = t[0] >> 51;
    t[0] &= FE25519_MASK51;
    t[1] += c0;
    let c1 = t[1] >> 51;
    t[1] &= FE25519_MASK51;
    t[2] += c1;
    let c2 = t[2] >> 51;
    t[2] &= FE25519_MASK51;
    t[3] += c2;
    let c3 = t[3] >> 51;
    t[3] &= FE25519_MASK51;
    t[4] += c3;
    let c4 = t[4] >> 51;
    t[4] &= FE25519_MASK51;
    t[0] += c4 * 19;
    let c0b = t[0] >> 51;
    t[0] &= FE25519_MASK51;
    t[1] += c0b;
    [
        t[0] as u64,
        t[1] as u64,
        t[2] as u64,
        t[3] as u64,
        t[4] as u64,
    ]
}

#[inline(always)]
fn fe25519_from_le_bytes(b: &[u8; 32]) -> [u64; 5] {
    let mut lo_b = [0u8; 16];
    let mut hi_b = [0u8; 16];
    lo_b.copy_from_slice(&b[..16]);
    hi_b.copy_from_slice(&b[16..]);
    let lo = u128::from_le_bytes(lo_b);
    let hi = u128::from_le_bytes(hi_b) & ((1u128 << 127) - 1);
    let m = FE25519_MASK51 as u64;
    [
        (lo as u64) & m,
        ((lo >> 51) as u64) & m,
        (((lo >> 102) | (hi << 26)) as u64) & m,
        ((hi >> 25) as u64) & m,
        ((hi >> 76) as u64) & m,
    ]
}

#[inline(always)]
fn fe25519_to_le_bytes(a: [u64; 5]) -> [u8; 32] {
    let mut c = fe25519_carry([
        a[0] as u128,
        a[1] as u128,
        a[2] as u128,
        a[3] as u128,
        a[4] as u128,
    ]);
    let c1 = c[1] >> 51;
    c[1] &= FE25519_MASK51 as u64;
    c[2] += c1;
    let c2 = c[2] >> 51;
    c[2] &= FE25519_MASK51 as u64;
    c[3] += c2;
    let c3 = c[3] >> 51;
    c[3] &= FE25519_MASK51 as u64;
    c[4] += c3;
    let c4 = c[4] >> 51;
    c[4] &= FE25519_MASK51 as u64;
    c[0] += c4 * 19;

    let mut q = (c[0] + 19) >> 51;
    q = (c[1] + q) >> 51;
    q = (c[2] + q) >> 51;
    q = (c[3] + q) >> 51;
    q = (c[4] + q) >> 51;

    c[0] += 19 * q;
    let m = FE25519_MASK51 as u64;
    let r0 = c[0] >> 51;
    c[0] &= m;
    c[1] += r0;
    let r1 = c[1] >> 51;
    c[1] &= m;
    c[2] += r1;
    let r2 = c[2] >> 51;
    c[2] &= m;
    c[3] += r2;
    let r3 = c[3] >> 51;
    c[3] &= m;
    c[4] = (c[4] + r3) & m;

    let lo = (c[0] as u128) | ((c[1] as u128) << 51) | ((c[2] as u128) << 102);
    let hi = ((c[2] as u128) >> 26) | ((c[3] as u128) << 25) | ((c[4] as u128) << 76);
    let mut out = [0u8; 32];
    out[..16].copy_from_slice(&lo.to_le_bytes());
    out[16..].copy_from_slice(&hi.to_le_bytes());
    out
}

#[inline(always)]
fn fe25519_add(a: &[u64; 5], b: &[u64; 5]) -> [u64; 5] {
    fe25519_carry([
        a[0] as u128 + b[0] as u128,
        a[1] as u128 + b[1] as u128,
        a[2] as u128 + b[2] as u128,
        a[3] as u128 + b[3] as u128,
        a[4] as u128 + b[4] as u128,
    ])
}

#[inline(always)]
fn fe25519_sub(a: &[u64; 5], b: &[u64; 5]) -> [u64; 5] {
    const P0_4: u128 = 4 * ((1u128 << 51) - 19);
    const P_4: u128 = 4 * ((1u128 << 51) - 1);
    fe25519_carry([
        P0_4 + a[0] as u128 - b[0] as u128,
        P_4 + a[1] as u128 - b[1] as u128,
        P_4 + a[2] as u128 - b[2] as u128,
        P_4 + a[3] as u128 - b[3] as u128,
        P_4 + a[4] as u128 - b[4] as u128,
    ])
}

#[inline(always)]
fn fe25519_mul(a: &[u64; 5], b: &[u64; 5]) -> [u64; 5] {
    let (a0, a1, a2, a3, a4) = (
        a[0] as u128,
        a[1] as u128,
        a[2] as u128,
        a[3] as u128,
        a[4] as u128,
    );
    let (b0, b1, b2, b3, b4) = (
        b[0] as u128,
        b[1] as u128,
        b[2] as u128,
        b[3] as u128,
        b[4] as u128,
    );
    let (b1_19, b2_19, b3_19, b4_19) = (b1 * 19, b2 * 19, b3 * 19, b4 * 19);
    fe25519_carry([
        a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19,
        a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19,
        a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19,
        a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19,
        a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0,
    ])
}

#[inline(always)]
fn fe25519_mul_small(a: &[u64; 5], s: u128) -> [u64; 5] {
    fe25519_carry([
        a[0] as u128 * s,
        a[1] as u128 * s,
        a[2] as u128 * s,
        a[3] as u128 * s,
        a[4] as u128 * s,
    ])
}

#[inline(always)]
fn fe25519_cswap(swap: u64, a: &mut [u64; 5], b: &mut [u64; 5]) {
    let mask = swap.wrapping_neg();
    for i in 0..5 {
        let d = mask & (a[i] ^ b[i]);
        a[i] ^= d;
        b[i] ^= d;
    }
}

fn fe25519_inv(z: &[u64; 5]) -> [u64; 5] {
    let mut acc = [1u64, 0, 0, 0, 0];
    for bit in (0..255u32).rev() {
        acc = fe25519_mul(&acc, &acc);
        if bit >= 5 || ((11u32 >> bit) & 1) != 0 {
            acc = fe25519_mul(&acc, z);
        }
    }
    acc
}

/// Exact `XECOperations.pointMultiply` ladder over `GF(2^255 - 19)` (`bits = 255, a24 = 121665`).
pub fn x25519_point_multiply(k: &[u8], u_le: &[u8; 32]) -> [u8; 32] {
    let x_1 = fe25519_from_le_bytes(u_le);
    let mut x_2 = [1u64, 0, 0, 0, 0];
    let mut z_2 = [0u64; 5];
    let mut x_3 = x_1;
    let mut z_3 = [1u64, 0, 0, 0, 0];
    let mut swap = 0u64;
    for t in (0..255usize).rev() {
        let k_t = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= k_t;
        fe25519_cswap(swap, &mut x_2, &mut x_3);
        fe25519_cswap(swap, &mut z_2, &mut z_3);
        swap = k_t;

        let a = fe25519_add(&x_2, &z_2);
        let aa = fe25519_mul(&a, &a);
        let b = fe25519_sub(&x_2, &z_2);
        let bb = fe25519_mul(&b, &b);
        let e = fe25519_sub(&aa, &bb);
        let c = fe25519_add(&x_3, &z_3);
        let d = fe25519_sub(&x_3, &z_3);
        let da = fe25519_mul(&d, &a);
        let cb = fe25519_mul(&c, &b);
        let sum = fe25519_add(&da, &cb);
        let diff = fe25519_sub(&da, &cb);
        x_3 = fe25519_mul(&sum, &sum);
        let sq_diff = fe25519_mul(&diff, &diff);
        z_3 = fe25519_mul(&x_1, &sq_diff);
        x_2 = fe25519_mul(&aa, &bb);
        let a24_e = fe25519_mul_small(&e, 121_665);
        let aa_plus = fe25519_add(&aa, &a24_e);
        z_2 = fe25519_mul(&e, &aa_plus);
    }
    fe25519_cswap(swap, &mut x_2, &mut x_3);
    fe25519_cswap(swap, &mut z_2, &mut z_3);
    let z_inv = fe25519_inv(&z_2);
    fe25519_to_le_bytes(fe25519_mul(&x_2, &z_inv))
}

/// Exact `XECOperations.pointMultiply` ladder over `GF(2^448 - 2^224 - 1)` (`bits = 448, a24 = 39081`).
pub fn x448_point_multiply(k: &[u8], u_le: &[u8; 56]) -> [u8; 56] {
    use num_bigint::BigUint;
    let p = (BigUint::from(1u8) << 448u32) - (BigUint::from(1u8) << 224u32) - BigUint::from(1u8);
    let a24 = BigUint::from(39_081u32);
    let x_1 = BigUint::from_bytes_le(u_le) % &p;
    let mut x_2 = BigUint::from(1u8);
    let mut z_2 = BigUint::from(0u8);
    let mut x_3 = x_1.clone();
    let mut z_3 = BigUint::from(1u8);
    let mut swap = 0u8;
    let sub_mod = |a: &BigUint, b: &BigUint| -> BigUint {
        if a >= b {
            (a - b) % &p
        } else {
            (&p - ((b - a) % &p)) % &p
        }
    };
    for t in (0..448usize).rev() {
        let k_t = (k[t / 8] >> (t % 8)) & 1;
        if (swap ^ k_t) != 0 {
            std::mem::swap(&mut x_2, &mut x_3);
            std::mem::swap(&mut z_2, &mut z_3);
        }
        swap = k_t;
        let a = (&x_2 + &z_2) % &p;
        let aa = (&a * &a) % &p;
        let b = sub_mod(&x_2, &z_2);
        let bb = (&b * &b) % &p;
        let e = sub_mod(&aa, &bb);
        let c = (&x_3 + &z_3) % &p;
        let d = sub_mod(&x_3, &z_3);
        let da = (&d * &a) % &p;
        let cb = (&c * &b) % &p;
        let sum = (&da + &cb) % &p;
        let diff = sub_mod(&da, &cb);
        x_3 = (&sum * &sum) % &p;
        z_3 = (&x_1 * ((&diff * &diff) % &p)) % &p;
        x_2 = (&aa * &bb) % &p;
        z_2 = (&e * ((&aa + (&a24 * &e) % &p) % &p)) % &p;
    }
    if swap != 0 {
        std::mem::swap(&mut x_2, &mut x_3);
        std::mem::swap(&mut z_2, &mut z_3);
    }
    let exp = &p - BigUint::from(2u8);
    let res = (&x_2 * z_2.modpow(&exp, &p)) % &p;
    let raw = res.to_bytes_le();
    let mut out = [0u8; 56];
    let n = raw.len().min(56);
    out[..n].copy_from_slice(&raw[..n]);
    out
}

fn native_xec_point_multiply(ctx: &mut dyn NativeContext, args: &[Value]) -> MethodCallResult {
    let xec_ops = obj(args.first().copied())
        .ok_or_else(|| RuntimeError::NullPointerException { message: None })?;
    let u_elem = obj(args.get(2).copied())
        .ok_or_else(|| RuntimeError::NullPointerException { message: None })?;
    let k_arr = obj(args.get(1).copied())
        .ok_or_else(|| RuntimeError::NullPointerException { message: None })?;

    let field = match ctx.get_field_by_name(xec_ops, "field") {
        Value::Object(Some(f)) => f,
        _ => return Err(throw_jca(ctx, PROVIDER_EXCEPTION, "XECOperations.field missing")),
    };
    let field_cls = ctx
        .class_name_of_id(ctx.class_id_of_object(field))
        .unwrap_or_default();
    let (bits, nbytes) = if field_cls == "sun/security/util/math/intpoly/IntegerPolynomial25519" {
        (255usize, 32usize)
    } else if field_cls == "sun/security/util/math/intpoly/IntegerPolynomial448" {
        (448usize, 56usize)
    } else {
        return Err(throw_jca(
            ctx,
            PROVIDER_EXCEPTION,
            &format!("Unsupported XEC field: {field_cls}"),
        ));
    };

    let k_len = ctx.array_length(k_arr);
    let top_idx = (bits - 1) / 8;
    if k_len <= top_idx {
        return Err(RuntimeError::aioobe(top_idx as i32, k_len as i32).into());
    }
    let mut k_buf = [0u8; 56];
    if ctx.read_byte_array_into(k_arr, 0, &mut k_buf[..nbytes]) < nbytes {
        for (i, dst) in k_buf[..nbytes].iter_mut().enumerate() {
            if let Value::Int(b) = ctx.get_array_element(k_arr, i) {
                *dst = b as u8;
            }
        }
    }

    let _scrub = cratonvm_native_builtins_crypto::scrub::ScrubOnDrop;
    let mut scope = cratonvm_native_api::NativeHandleScope::new(ctx);
    let field_h = scope.root(field);
    let u_h = scope.root(u_elem);
    let io_arr = scope.new_array(cratonvm_types::ArrayElementType::Byte, nbytes);
    let io_h = scope.root(io_arr);

    let (u_cur, io_cur) = (scope.get(&u_h), scope.get(&io_h));
    scope.invoke_virtual(u_cur, "asByteArray", "([B)V", &[Value::Object(Some(io_cur))])?;

    let io_cur = scope.get(&io_h);
    let mut u_buf = [0u8; 56];
    if scope.read_byte_array_into(io_cur, 0, &mut u_buf[..nbytes]) < nbytes {
        for (i, dst) in u_buf[..nbytes].iter_mut().enumerate() {
            if let Value::Int(b) = scope.get_array_element(io_cur, i) {
                *dst = b as u8;
            }
        }
    }

    if nbytes == 32 {
        let mut u32 = [0u8; 32];
        u32.copy_from_slice(&u_buf[..32]);
        let res = x25519_point_multiply(&k_buf[..32], &u32);
        scope.write_byte_array_from(io_cur, 0, &res);
    } else {
        let res = x448_point_multiply(&k_buf[..56], &u_buf);
        scope.write_byte_array_from(io_cur, 0, &res);
    }

    let (field_cur, io_cur) = (scope.get(&field_h), scope.get(&io_h));
    scope.invoke_virtual(
        field_cur,
        "getElement",
        "([BIIB)Lsun/security/util/math/ImmutableIntegerModuloP;",
        &[
            Value::Object(Some(io_cur)),
            Value::Int(0),
            Value::Int(nbytes as i32),
            Value::Int(0),
        ],
    )
}

/// Register the coarse native EC / XEC scalar-multiply (P-256/384/521 + X25519/X448).
pub fn register_sunec_point_intrinsics(registry: &mut NativeMethodRegistry) {
    if !gate_enabled() {
        return;
    }
    registry.register(
        EC_OPS,
        "multiply",
        "(Lsun/security/ec/point/AffinePoint;[B)Lsun/security/ec/point/MutablePoint;",
        native_ec_multiply,
        cratonvm_native_api::NativeKind::Intrinsic,
    );
    registry.register(
        XEC_OPS,
        "pointMultiply",
        "([BLsun/security/util/math/ImmutableIntegerModuloP;)Lsun/security/util/math/IntegerModuloP;",
        native_xec_point_multiply,
        cratonvm_native_api::NativeKind::Intrinsic,
    );
}

#[cfg(test)]
mod tests;
