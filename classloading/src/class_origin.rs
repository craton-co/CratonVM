// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

//! Class provenance — where a loaded [`Class`](crate::Class) came from.
//!
//! Every `Class` in the store carries a [`ClassOrigin`]. It answers a question
//! the VM previously could only answer as a single bool
//! (`Class::is_synthetic_stub`): *did real class bytes back this type, and if
//! not, what produced it?*
//!
//! That distinction is the whole of `--real-jdk` (see
//! `docs/book/src/user-guide/real-jdk-mode.md` §1). Strict mode does **not** forbid
//! VM-created classes in general — array classes, hidden classes, lambdas,
//! dynamic proxies and reflection accessors are all legitimate products of a
//! conforming JVM and each carries its own origin here. What strict mode
//! forbids is exactly one of them: [`ClassOrigin::CompatibilityStub`], a
//! fabricated stand-in for a class whose real bytes were never found.
//!
//! The policy token itself ([`CompatibilityMode`]) lives in `cratonvm_types`
//! because `native-api` needs the same token for `NativeKind` and the two
//! crates may not see each other. Each crate keeps its own `allowed_in`
//! predicate next to its own enum; this module holds `classloading`'s half.

use std::sync::Arc;

use cratonvm_types::compat::CompatibilityMode;

use crate::class::{ClassId, ClassLoaderId};

/// Provenance of a loaded class.
///
/// Ordering of the variants is deliberate: real-bytes origins first, then the
/// legitimate VM-created ones, then the two that have no class file behind them
/// at all ([`ClassOrigin::VmInternal`] and [`ClassOrigin::CompatibilityStub`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClassOrigin {
    /// Real bytes from the boot runtime image (jimage / jmod / boot classpath).
    BootImage {
        /// JPMS module the class was attributed to, when known.
        module: Option<Arc<str>>,
        /// Where the bytes came from — a jimage/jar URL, or the boot
        /// classpath entry.
        source: Arc<str>,
    },
    /// Real bytes from the application (`-classpath`) or extension finder.
    ApplicationClassPath { source: Arc<str> },
    /// Real bytes handed to `ClassLoader.defineClass` by a user-defined loader.
    UserDefined {
        loader: ClassLoaderId,
        source: Option<Arc<str>>,
    },
    /// A `[`-prefixed array class synthesised by the bootstrap loader from its
    /// component type (JVMS §5.3.3). Never reads a class file, and is **not** a
    /// compatibility stub in either mode.
    VmArray,
    /// A JEP 371 hidden class (`Lookup.defineHiddenClass`). Real bytes, no name
    /// in the loader's namespace.
    HiddenClass { host: Option<ClassId> },
    /// A lambda / method-reference implementation class spun by
    /// `LambdaMetafactory` (or by this VM's invokedynamic path).
    GeneratedLambda { host: Option<ClassId> },
    /// A `java.lang.reflect.Proxy` `$ProxyN` generated for a specific set of
    /// interfaces.
    GeneratedProxy { interfaces: Arc<[ClassId]> },
    /// A reflection or serialization accessor
    /// (`GeneratedMethodAccessorN`, `GeneratedConstructorAccessorN`,
    /// `GeneratedSerializationConstructorAccessorN`).
    ReflectionAccessor { host: Option<ClassId> },
    /// A VM-internal helper type with no Java-visible class file and no
    /// pretence of standing in for one — e.g. the primitive pseudo-classes and
    /// `cratonvm/synthetic/*` allocation shapes. Legitimate in both modes.
    VmInternal,
    /// A fabricated stand-in for a class whose real bytes were **not** found:
    /// the enterprise-prefix fallback, the native-backed JDK stubs, and the
    /// `ensure_synthetic_class` compatibility path.
    ///
    /// This is the single origin `--real-jdk` rejects.
    CompatibilityStub {
        /// Why the stub was minted, for the violation report. Short and
        /// operator-facing, e.g. `"enterprise-prefix fallback: no class file on
        /// any classpath entry"`.
        reason: Arc<str>,
    },
    /// A class compiled into a native image by `cratonvm build-image`.
    /// `original` is where its bytes came from at build time and is never
    /// itself `AotPrecompiled` (see [`ClassOrigin::aot_precompiled`]); every
    /// provenance question delegates to it.
    AotPrecompiled { original: Arc<ClassOrigin> },
}

impl ClassOrigin {
    /// Stable lowercase tag for the census / JSON report.
    ///
    /// This is a wire format: it is the `"origin"` field of every
    /// `--dump-class-origins` row. Do not re-spell it.
    pub fn as_str(&self) -> &'static str {
        match self {
            ClassOrigin::BootImage { .. } => "boot-image",
            ClassOrigin::ApplicationClassPath { .. } => "application-class-path",
            ClassOrigin::UserDefined { .. } => "user-defined",
            ClassOrigin::VmArray => "vm-array",
            ClassOrigin::HiddenClass { .. } => "hidden-class",
            ClassOrigin::GeneratedLambda { .. } => "generated-lambda",
            ClassOrigin::GeneratedProxy { .. } => "generated-proxy",
            ClassOrigin::ReflectionAccessor { .. } => "reflection-accessor",
            ClassOrigin::VmInternal => "vm-internal",
            ClassOrigin::CompatibilityStub { .. } => "compatibility-stub",
            ClassOrigin::AotPrecompiled { .. } => "aot-precompiled",
        }
    }

    /// Whether a class with this origin may exist under `mode`.
    ///
    /// Only [`ClassOrigin::CompatibilityStub`] is rejected under
    /// [`CompatibilityMode::JdkOnly`]. Arrays, hidden classes, lambdas, proxies
    /// and reflection accessors are all products a conforming JVM creates
    /// without any class file, and remain allowed (contract §1 item 6).
    pub fn allowed_in(&self, mode: CompatibilityMode) -> bool {
        match mode {
            CompatibilityMode::Compatible => true,
            CompatibilityMode::JdkOnly => !self.is_compatibility_stub(),
        }
    }

    /// Whether this is the one forbidden origin.
    ///
    /// `Class::is_synthetic_stub` is the derived mirror of this predicate; see
    /// [`Class::set_origin`](crate::Class::set_origin).
    pub fn is_compatibility_stub(&self) -> bool {
        matches!(self.provenance(), ClassOrigin::CompatibilityStub { .. })
    }

    /// The `CompatibilityStub` reason, if this is one.
    pub fn reason(&self) -> Option<&str> {
        match self.provenance() {
            ClassOrigin::CompatibilityStub { reason } => Some(reason),
            _ => None,
        }
    }

    /// Whether real class bytes backed this class.
    ///
    /// True for the three class-file origins plus hidden classes (which are
    /// defined from real, if in-memory, bytes). False for the VM-created and
    /// fabricated origins. Feeds `ClassOriginEntry::real_bytes_found`.
    pub fn has_real_bytes(&self) -> bool {
        matches!(
            self.provenance(),
            ClassOrigin::BootImage { .. }
                | ClassOrigin::ApplicationClassPath { .. }
                | ClassOrigin::UserDefined { .. }
                | ClassOrigin::HiddenClass { .. }
        )
    }

    /// The build-time origin behind an [`ClassOrigin::AotPrecompiled`] layer;
    /// `self` for every other origin.
    pub fn provenance(&self) -> &ClassOrigin {
        match self {
            ClassOrigin::AotPrecompiled { original } => original,
            other => other,
        }
    }

    /// Mark `original` as compiled into a native image. Idempotent: an
    /// already-precompiled origin is returned unchanged, so there is at most
    /// one AOT layer.
    pub fn aot_precompiled(original: ClassOrigin) -> Self {
        match original {
            aot @ ClassOrigin::AotPrecompiled { .. } => aot,
            other => ClassOrigin::AotPrecompiled {
                original: Arc::new(other),
            },
        }
    }

    /// Convenience constructor so call sites do not repeat the `Arc::from`.
    pub fn compatibility_stub(reason: impl AsRef<str>) -> Self {
        ClassOrigin::CompatibilityStub {
            reason: Arc::<str>::from(reason.as_ref()),
        }
    }
}

impl Default for ClassOrigin {
    /// `VmInternal`, not `CompatibilityStub`.
    ///
    /// A `Class` built by a test fixture or a construction site that has not
    /// yet been taught about provenance must not be *counted* as a
    /// compatibility stub — that would make the census (and the CI zero-stub
    /// gate) fire on classes nobody fabricated.
    fn default() -> Self {
        ClassOrigin::VmInternal
    }
}

/// One row of the `--dump-class-origins` census.
///
/// Plain owned strings: the census is written out as JSON by `vm-cli`, which
/// must not hold a borrow of the class store while it renders.
#[derive(Debug, Clone)]
pub struct ClassOriginEntry {
    /// Internal (slash-form) class name.
    pub name: String,
    /// [`ClassOrigin::as_str`].
    pub origin: String,
    /// The [`ClassOrigin::CompatibilityStub`] reason, when the origin is one.
    pub reason: Option<String>,
    /// Who asked for the class, when the load path recorded it
    /// (`"owner/Class.method(Desc)"`).
    pub requested_by: Option<String>,
    /// Whether real class bytes backed this class.
    pub real_bytes_found: bool,
    /// Defining loader, as the flat `ClassLoaderId::to_native_id` wire value.
    pub loader_id: u32,
    /// Direct supertypes — superclass first, then declared interfaces, as
    /// internal names.
    ///
    /// # Why the census carries this
    ///
    /// A native registered on an **abstract** method intercepts every
    /// implementor, including user-defined ones, and that blast radius is the
    /// open question on `register_interface_natives` and on the 308
    /// inherited-abstract rows in
    /// `jdk-only-census-one-class-one-platform-FIXED-20260810.md`.
    /// Answering it needs the loaded class graph: the native census names the
    /// declaring class, and only this column says which loaded classes sit
    /// under it. `scripts/jdk-only-interception.py` does that join.
    ///
    /// Direct supertypes only — the transitive closure is the reader's job,
    /// and computing it here would make the row depend on load order.
    /// A name that no longer resolves in the store is skipped rather than
    /// rendered as a placeholder: a census must not invent a class name.
    pub supertypes: Vec<String>,
}

#[cfg(test)]
mod tests;
