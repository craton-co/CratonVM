// SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0
// Copyright 2024-2026 Craton Software Company

#![deny(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    clippy::undocumented_unsafe_blocks
)]

//! Thin CUDA Driver API bridge.
//!
//! See the crate-level [`README.md`](../../README.md) for the build-mode
//! matrix and a worked example.
//!
//! The crate has two compilation modes:
//!
//! - Default (no features): every fallible entry point returns
//!   [`DeviceError::NoDriver`]. Builds and tests pass on machines
//!   without a CUDA toolkit. Used by the bulk of CI.
//! - `cuda` feature: real driver bindings via `cudarc`. Requires
//!   CUDA Toolkit 12.x (the major version is pinned in `Cargo.toml`).
//!
//! No JVM-specific code lives here — only device discovery, module
//! loading, memory allocation, memcpy, and kernel launch.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DeviceError {
    /// No usable device: either this build has no driver backend
    /// compiled in (the default), or the vendor runtime is not
    /// installed, or there is no device at the requested ordinal.
    ///
    /// The wording names no vendor. It used to say "no CUDA driver
    /// available (crate built without the `cuda` feature ...)", which
    /// was accurate while every backend was CUDA and is actively
    /// misleading on a HIP build -- where the missing thing is ROCm and
    /// the missing feature is `hip`. `--gpu-info` prints the compiled-in
    /// backend's name beside this, so the pair still says which runtime
    /// was looked for.
    #[error("no GPU device available (no driver backend compiled in, or the vendor runtime is not installed)")]
    NoDriver,
    /// A call into the vendor runtime failed. The message is the
    /// runtime's own, prefixed by the entry point that produced it.
    #[error("GPU driver error: {0}")]
    Driver(String),
    /// A kernel image would not load. Named for the stage rather than
    /// the format: on CUDA the driver JITs PTX at load, and on HIP
    /// hiprtc has already compiled and the message carries its build
    /// log.
    #[error("kernel module load failed: {0}")]
    Load(String),
    #[error("kernel `{0}` not found in module")]
    KernelNotFound(String),
    #[error("kernel launch failed: {0}")]
    Launch(String),
    #[error("memory copy failed: {0}")]
    Memcpy(String),
    /// A kernel image was handed to a backend that cannot consume it —
    /// PTX to HIP, or HIP source to CUDA.
    ///
    /// Distinct from [`DeviceError::NoDriver`] on purpose. "There is no
    /// device, run on the CPU" is a normal answer every caller already
    /// handles by falling back; "this kernel was lowered for the other
    /// vendor" is a bug in target selection, and collapsing it into the
    /// former would make that bug look like a machine without a GPU.
    #[error("kernel image not supported by this backend: {0}")]
    UnsupportedImage(&'static str),
}

pub type Result<T> = std::result::Result<T, DeviceError>;

/// Which family of device this is, and the parameters lowering needs
/// from it.
///
/// # Why this is not two more `u32`s
///
/// [`DeviceCaps`] carried `compute_major`/`compute_minor`, which is a
/// CUDA compute capability and the input to `jit_cuda::target`'s
/// `.version`/`.target sm_XY` pairing. AMD has no such number: an
/// architecture is a `gfx` string, it is passed to hiprtc verbatim as
/// `--offload-arch=`, and the parameter that actually changes generated
/// code is the wavefront width. Reporting `(0, 0)` for a Radeon and
/// letting the caller notice would be the silent-fallback shape this
/// subsystem has been bitten by before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceArch {
    /// No device, or a backend that cannot say.
    None,
    /// NVIDIA: lower PTX for `sm_{major}{minor}`.
    Cuda { major: u32, minor: u32 },
    /// AMD: compile HIP C++ for `--offload-arch={gcn_arch_name}`.
    Hip(HipCaps),
    /// OpenCL: compile OpenCL C source in-process.
    OpenCl(OpenClCaps),
    /// Vulkan: load SPIR-V compute shaders.
    Vulkan(VulkanCaps),
}

/// What a Vulkan device reports about itself, filtered to what SPIR-V
/// lowering and launch consume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VulkanCaps {
    /// `VkPhysicalDeviceProperties::apiVersion` as `(major, minor, patch)`.
    pub api_version: (u32, u32, u32),
    pub driver_version: u32,
    pub vendor_id: u32,
    /// `discrete`, `integrated`, `virtual`, `cpu` or `other`.
    pub device_type: &'static str,
    pub subgroup_size: u32,
    /// `shaderFloat64`.
    pub float64: bool,
    /// `shaderInt64`.
    pub int64: bool,
    /// Denormal and signed-zero/Inf/NaN preservation for 32-bit floats
    /// (`VK_KHR_shader_float_controls`).
    pub float_controls_f32: bool,
    /// The same for 64-bit floats.
    pub float_controls_f64: bool,
    pub max_push_constants_size: u32,
    pub max_workgroup_size_x: u32,
    pub max_workgroup_invocations: u32,
}

/// Shared / unified host-device memory capabilities reported by the driver.
///
/// Used to detect AMD Ryzen AI APUs and other integrated/unified-memory GPUs
/// where host DRAM and GPU global memory occupy the same physical memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SharedMemoryCaps {
    /// Device is integrated with the host CPU (APU / SoC sharing system DRAM).
    pub integrated: bool,
    /// Host memory can be mapped into the device address space without copy.
    pub can_map_host_memory: bool,
    /// Device and host share a unified virtual address space.
    pub unified_addressing: bool,
    /// Device can coherently access pageable host memory without registration.
    pub pageable_memory_access: bool,
    /// Device supports managed/unified memory allocations.
    pub managed_memory: bool,
    /// Device supports host-memory registration (`hipHostRegister` / `CL_MEM_USE_HOST_PTR`).
    pub host_register_supported: bool,
}

impl SharedMemoryCaps {
    /// `true` when this device shares physical RAM with the CPU and supports
    /// zero-copy host-mapped buffers.
    pub fn supports_zero_copy_shared_memory(&self) -> bool {
        self.integrated
            && (self.can_map_host_memory
                || self.host_register_supported
                || self.pageable_memory_access)
    }
}

/// What an OpenCL device reports about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenClCaps {
    pub platform_name: String,
    pub device_name: String,
    pub device_version: String,
    pub driver_version: String,
    pub opencl_version: (u32, u32),
    pub max_compute_units: u32,
    pub max_work_group_size: usize,
    pub global_mem_size: u64,
    pub local_mem_size: u64,
    pub fp64: bool,
    pub global_int64_atomics: bool,
    pub warp_size: u32,
    pub host_unified_memory: bool,
    pub svm_capabilities: u64,
}

/// What an AMD device reports about itself, filtered to what lowering
/// and launch actually consume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HipCaps {
    /// `hipDeviceProp_t::gcnArchName`, verbatim — feature suffixes and
    /// all, e.g. `gfx90a:sramecc+:xnack-`.
    ///
    /// Passed to hiprtc as `--offload-arch=<this>` unmodified. The
    /// suffixes are load-bearing: stripping them yields a code object
    /// the runtime refuses to load.
    pub gcn_arch_name: String,
    /// Lanes per wavefront: 64 on CDNA/GCN, 32 on RDNA.
    ///
    /// This is the field that makes the enum worth having. A warp-level
    /// reduction folded for the wrong width does not crash, does not
    /// trip the failure flag and does not deopt — it returns a
    /// plausible number that is wrong by half. See
    /// `docs/gpu/reductions.md` for the PTX-side account of the same
    /// class of defect.
    pub warp_size: u32,
    /// Largest block the device will launch.
    pub max_threads_per_block: u32,
    /// Compute-unit count. Reported only; nothing gates on it yet.
    pub multi_processor_count: u32,
    /// `double` arithmetic is correct on every AMD target, so this is
    /// effectively always true — it is carried because the lowering
    /// asks the question and an answer of "assume yes" should be a
    /// recorded assumption rather than an absent one. Consumer RDNA
    /// runs fp64 at 1/16--1/32 rate, which is a cost model question,
    /// not a correctness one.
    pub fp64: bool,
    /// 64-bit integer atomics in global memory. Gates `long`
    /// reductions, which lower to an atomic add.
    pub global_int64_atomics: bool,
    /// True when the AMD device is an integrated APU (e.g. Ryzen AI).
    pub integrated: bool,
    /// True when host memory can be mapped directly into GPU address space.
    pub can_map_host_memory: bool,
    /// True when device and host share unified addressing.
    pub unified_addressing: bool,
    /// True when device can coherently access pageable host memory (HMM / xnack+).
    pub pageable_memory_access: bool,
    /// True when managed memory (`hipMallocManaged`) is supported.
    pub managed_memory: bool,
    /// True when `hipHostRegister` is supported.
    pub host_register_supported: bool,
}

/// Which backend is compiled in. Reported by [`backend_kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// No driver: every fallible entry point returns
    /// [`DeviceError::NoDriver`].
    Stub,
    /// CUDA Driver API via `cudarc`.
    Cuda,
    /// CUDA Driver API via NVlabs' `cuda-core`.
    CudaOxide,
    /// AMD HIP via `cubecl-hip-sys`.
    Hip,
    /// OpenCL via dynamic runtime library loading.
    OpenCl,
    /// Vulkan compute via `ash` dynamic loading.
    Vulkan,
}

impl BackendKind {
    /// A short lowercase name for logs and `--gpu-info`.
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Stub => "stub",
            BackendKind::Cuda => "cuda",
            BackendKind::CudaOxide => "cuda-oxide",
            BackendKind::Hip => "hip",
            BackendKind::OpenCl => "opencl",
            BackendKind::Vulkan => "vulkan",
        }
    }
}

/// The installed toolchain's version, in whatever terms the backend
/// counts.
///
/// Replaces a bare `u32` that was documented as `cuDriverGetVersion`'s
/// encoding. The two families do not ask the same question of it: a
/// CUDA driver version is a **ceiling** that the emitted PTX ISA must
/// be clamped under, whereas hiprtc either knows a `gfx` target or
/// fails to compile for it with a diagnostic. There is no safe downward
/// target to clamp to on HIP — a `gfx90a` code object does not run on
/// `gfx1100`, unlike an `sm_80` module on an `sm_90` device — so the
/// HIP arm is recorded and reported, never clamped against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolchainVersion {
    /// `cuDriverGetVersion`: `major * 1000 + minor * 10`.
    CudaDriver(u32),
    /// `hipRuntimeGetVersion()`, and `hiprtcVersion()` as `(major, minor)`.
    HipRuntime { runtime: u32, hiprtc: (u32, u32) },
    /// OpenCL platform / device version as `(major, minor)`.
    OpenCl { major: u32, minor: u32 },
    /// The Vulkan loader's instance version.
    Vulkan { major: u32, minor: u32, patch: u32 },
}

/// Static description of an attached GPU. Returned by [`probe`].
#[derive(Clone, Debug)]
pub struct DeviceCaps {
    pub ordinal: u32,
    pub name: String,
    /// CUDA compute capability, or `(0, 0)` on a backend that has none.
    ///
    /// Retained beside [`DeviceCaps::arch`] rather than replaced by it:
    /// four call sites across `vm`, `vm-cli` and `native-builtins`
    /// publish these two numbers, one of them through a Java-visible
    /// native (`NativeContext::gpu_device_info`), and changing that
    /// surface is not this change's business. Read `arch` for anything
    /// that has to be right on more than one vendor.
    pub compute_major: u32,
    pub compute_minor: u32,
    pub total_global_mem: u64,
    /// The vendor-shaped facts lowering needs. See [`DeviceArch`].
    pub arch: DeviceArch,
    /// Shared/unified host-device memory properties (APU / integrated GPU).
    pub shared_memory: SharedMemoryCaps,
}

impl DeviceCaps {
    /// `true` when this device is an integrated shared-memory GPU/APU that
    /// supports zero-copy host-mapped execution.
    pub fn supports_shared_memory(&self) -> bool {
        self.shared_memory.supports_zero_copy_shared_memory()
    }
}

/// Kernel launch configuration. Mirrors `cuLaunchKernel`.
#[derive(Clone, Copy, Debug)]
pub struct LaunchConfig {
    pub grid: (u32, u32, u32),
    pub block: (u32, u32, u32),
    pub shared_bytes: u32,
}

/// Default 1-D block size used by [`LaunchConfig::elementwise`] when no
/// occupancy autotune is available (stub mode, or when the driver query
/// returns nothing). Kept as a named constant so the autotune fallback
/// in [`DeviceModule::elementwise_for_kernel`] uses the same value.
pub(crate) const DEFAULT_ELEMENTWISE_BLOCK: u32 = 256;

impl LaunchConfig {
    /// One-dimensional launch sized to cover `n` elements with the
    /// default block size of 256 threads.
    ///
    /// For an occupancy-tuned block size, use
    /// [`DeviceModule::elementwise_for_kernel`], which queries the driver
    /// for the kernel's optimal block size and falls back to this default.
    pub fn elementwise(n: u32) -> Self {
        Self::elementwise_with_block(n, DEFAULT_ELEMENTWISE_BLOCK)
    }

    /// One-dimensional launch sized to cover `n` elements with an
    /// explicit `block` size. The grid is `ceil(n / block)` (at least
    /// one block). `block` is clamped to at least 1 so a degenerate
    /// `0` never produces a div-by-zero or a zero-thread launch.
    /// Public so a caller that has already paid for the occupancy
    /// query once can rebuild the config for a different element count
    /// without paying for it again — the block size a kernel wants does
    /// not depend on how many elements a particular launch covers.
    pub fn elementwise_with_block(n: u32, block: u32) -> Self {
        let block = block.max(1);
        let grid = n.div_ceil(block).max(1);
        Self {
            grid: (grid, 1, 1),
            block: (block, 1, 1),
            shared_bytes: 0,
        }
    }
}

/// Probe the system for an attached CUDA device.
///
/// Returns `Err(DeviceError::NoDriver)` on machines without a driver
/// or when the crate was built without the `cuda` feature.
/// Shorthand for [`probe_device(0)`](probe_device).
pub fn probe() -> Result<DeviceCaps> {
    probe_device(0)
}

/// Probe a specific device ordinal.
///
/// [`probe`] always described device 0, which was fine while its only
/// caller was `--gpu-info`, but the offload cache needs the compute
/// capability of the device it is actually going to launch on: that is
/// what picks the `sm_XX` its kernels are lowered for. Reporting device
/// 0's capability for a run pinned to `--gpu-device 1` would silently
/// target the wrong architecture.
pub fn probe_device(device_ordinal: u32) -> Result<DeviceCaps> {
    backend::probe_device(device_ordinal)
}

/// The installed driver's CUDA version, as `1000 * major + 10 * minor`
/// (e.g. `12080` for CUDA 12.8).
///
/// This is the ceiling on the PTX ISA version the driver's JIT can
/// parse. A module whose `.version` exceeds it is rejected exactly as a
/// module naming an unknown `.target` is — so the lowering has to know
/// it before it picks either directive. See `jit_cuda::target` for what
/// the caller does with the answer.
///
/// `Err(DeviceError::NoDriver)` when there is no driver, or when the
/// crate was built without the `cuda` feature. The caller reads that as
/// "do not clamp", which leaves the target exactly where the device
/// probe put it.
pub fn driver_cuda_version() -> Result<u32> {
    match toolchain_version()? {
        ToolchainVersion::CudaDriver(v) => Ok(v),
        // A HIP toolchain has no PTX ISA ceiling to report, and the
        // caller reads `Err` as "do not clamp" — which is the right
        // answer, because there is nothing to clamp. Kept as a shim so
        // the VM's existing CUDA target-selection path compiles and
        // behaves identically; the HIP arm selects its target from
        // `DeviceCaps::arch` instead.
        ToolchainVersion::HipRuntime { .. }
        | ToolchainVersion::OpenCl { .. }
        | ToolchainVersion::Vulkan { .. } => {
            Err(DeviceError::NoDriver)
        }
    }
}

/// The installed toolchain's version, in whatever terms the compiled-in
/// backend counts. See [`ToolchainVersion`].
pub fn toolchain_version() -> Result<ToolchainVersion> {
    <backend::Backend as backend_api::BackendApi>::toolchain_version()
}

/// Which backend was compiled in.
///
/// Selection is entirely compile-time (see the backend-selection block
/// at the bottom of this file), so this is a constant for any given
/// binary. It exists so `--gpu-info` and the VM's log lines can say
/// which one without a `cfg` cascade at every site.
pub fn backend_kind() -> BackendKind {
    <backend::Backend as backend_api::BackendApi>::backend_kind()
}

/// A kernel in whatever form the backend that will run it consumes.
///
/// # Why this is an enum and not a `&str`
///
/// `DeviceModuleApi::from_ptx` took `ptx: &str`, and every backend that
/// could ever satisfy that contract was therefore an NVIDIA backend.
/// The seam was otherwise ready for a third one — kernel source arrives
/// as text, resolved by name — but the name and the type said CUDA.
///
/// The variants are not interchangeable and no backend accepts more
/// than one. Handing the wrong one over is a target-selection bug and
/// is reported as [`DeviceError::UnsupportedImage`], never as
/// `NoDriver`.
#[derive(Debug)]
pub enum KernelImage<'a> {
    /// PTX text for the CUDA driver's JIT.
    Ptx(&'a str),
    /// HIP C++ source for hiprtc.
    ///
    /// Compiled **in process**, unlike PTX — so a syntax error is an
    /// error returned from the load call carrying hiprtc's own
    /// diagnostic, rather than an opaque driver code arriving later.
    /// `offload_arch` is `hipDeviceProp_t::gcnArchName` verbatim.
    HipSource {
        source: &'a str,
        offload_arch: &'a str,
    },
    /// An already-compiled HIP code object — hiprtc output, or
    /// `hipcc --genco`. The hook a code-object cache would use.
    HipCodeObject(&'a [u8]),
    /// OpenCL C source code for in-process compilation.
    OpenClSource(&'a str),
    /// A SPIR-V module for Vulkan, one entry point per kernel.
    ///
    /// Launch contract (`jit-vulkan` emits it): pointer arguments are
    /// storage buffers at set 0, binding = their position among the
    /// pointer arguments; every scalar argument, in order, sits in one
    /// push-constant block at the next offset aligned to its own size;
    /// specialization constant 0 is the workgroup size.
    SpirV(&'a [u32]),
}

impl KernelImage<'_> {
    /// A short name for error messages, so a refusal can say what it
    /// was handed as well as what it wanted.
    pub fn kind(&self) -> &'static str {
        match self {
            KernelImage::Ptx(_) => "PTX",
            KernelImage::HipSource { .. } => "HIP source",
            KernelImage::HipCodeObject(_) => "HIP code object",
            KernelImage::OpenClSource(_) => "OpenCL source",
            KernelImage::SpirV(_) => "SPIR-V",
        }
    }
}

/// A CUDA context bound to one device. Cheap to clone; the underlying
/// driver handle is shared via Arc.
#[derive(Clone)]
pub struct DeviceContext(backend::DeviceContextInner);

// cudarc 0.13's `CudaStream` does not impl `Send`/`Sync` because it
// holds a raw `sys::CUstream` (a `*mut CUstream_st`). The CUDA driver
// docs explicitly permit using a stream from any thread that has
// initialized the context, so the raw pointer is logically thread-safe;
// cudarc itself impls `Send`/`Sync` for `CudaDevice`, `CudaModule`, and
// `CudaFunction` on exactly the same grounds, and the missing impls on
// `CudaStream` are an upstream oversight (filed: `coreylowman/cudarc#318`).
//
// The `cuda`-backed `DeviceContextInner` owns four `Arc<CudaStream>`s,
// so it inherits the missing impls. `stream.rs`'s `Stream` wrapper and
// `event.rs`'s `EventCuda` already carry the identical `unsafe impl`
// pair for the same reason; this asserts the same safety condition for
// `DeviceContext` so downstream consumers (notably the VM's
// `OffloadCache`, which is reachable from the `Send + Sync` `SharedVm`)
// can store it across threads.
//
// In stub mode `DeviceContextInner` is a unit struct and is trivially
// `Send + Sync`; these impls are harmless there.
// SAFETY: every driver-backed operation binds the retained owning context on
// the current thread, and stub mode contains no raw handle.
unsafe impl Send for DeviceContext {}
// SAFETY: the identical driver/context-binding argument above also permits
// shared references to be used from bound threads.
unsafe impl Sync for DeviceContext {}

impl DeviceContext {
    /// Create or attach to the primary context on `device_ordinal`.
    pub fn new(device_ordinal: u32) -> Result<Self> {
        backend::DeviceContextInner::new(device_ordinal).map(Self)
    }

    /// Create or attach to the primary context on `device_ordinal` scoped to
    /// `vm_identity` for per-VM / per-GPU suballocator quota enforcement.
    pub fn new_for_vm(device_ordinal: u32, vm_identity: u64) -> Result<Self> {
        backend::DeviceContextInner::new_for_vm(device_ordinal, vm_identity).map(Self)
    }

    /// Probe-and-attach helper used by Phase 2 integration tests.
    ///
    /// Equivalent to [`DeviceContext::new(0)`][Self::new]. In stub
    /// mode this returns `Err(DeviceError::NoDriver)`, which is the
    /// signal `tests/stub_op_log.rs` uses to skip its body on hosts
    /// without a driver. Named to mirror the spec wording so the
    /// integration tests read naturally even when the underlying
    /// backend is stubbed.
    pub fn probe() -> Result<Self> {
        Self::new(0)
    }

    /// Synchronize: wait for all in-flight work on this context to drain.
    pub fn synchronize(&self) -> Result<()> {
        self.0.synchronize()
    }

    /// Shared/unified host-device memory capabilities for this context's device.
    pub fn shared_memory_caps(&self) -> SharedMemoryCaps {
        use crate::backend_api::DeviceContextApi;
        self.0.shared_memory_caps()
    }

    /// `true` when this context runs on an integrated shared-memory GPU/APU
    /// supporting zero-copy host-mapped execution.
    pub fn is_shared_memory_gpu(&self) -> bool {
        self.shared_memory_caps().supports_zero_copy_shared_memory()
    }

    /// Configure Managed / Unified Memory spill-over fallback for persistent Tier-2 OOM.
    pub fn set_spill_config(&self, config: allocator::SpillConfig) {
        #[cfg(feature = "cuda")]
        self.0.set_spill_config(config);
        #[cfg(not(feature = "cuda"))]
        let _ = config;
    }

    /// Snapshot Managed / Unified Memory spill-over statistics for this context.
    pub fn spill_stats(&self) -> allocator::SpillStats {
        #[cfg(feature = "cuda")]
        {
            self.0.spill_stats()
        }
        #[cfg(not(feature = "cuda"))]
        {
            allocator::SpillStats::default()
        }
    }

    /// Crate-internal accessor used by `stream.rs` / `event.rs` /
    /// `async_memcpy.rs` to reach the backend handle without exposing
    /// it publicly. Stream/event constructors pull the
    /// `Arc<CudaDevice>` from here via `DeviceContextInner::device()`.
    #[allow(dead_code)]
    pub(crate) fn inner(&self) -> &backend::DeviceContextInner {
        &self.0
    }

    /// Stub-only test constructor: build a synthetic `DeviceContext`
    /// without going through the driver. Used by the in-crate stub-mode
    /// event-ordering integration tests in `launch.rs`; exposed to the
    /// rest of the crate so sibling test modules can drive
    /// `from_host_async` / `launch_on_stream` / `to_host_async` against
    /// the stub op log without depending on a real `probe()`.
    #[cfg(all(test, not(feature = "gpu-driver")))]
    pub(crate) fn for_test() -> Self {
        // Stub `DeviceContextInner` is a unit struct — costs nothing
        // to construct.
        Self(backend::DeviceContextInner)
    }
}

/// Hard cap on the number of distinct kernel names the process-wide
/// interner will ever leak. Real workloads compile a small, finite set
/// of kernel identifiers (tens to low hundreds), so this bound is far
/// above any legitimate need while capping the worst case at a fixed,
/// bounded amount of leaked memory (≈ this many short boxed strings).
const MAX_INTERNED_KERNEL_NAMES: usize = 4096;

/// `'static` sentinel returned once the interner is saturated. It is a
/// deliberately invalid kernel name: any `get_func` lookup against it
/// fails with [`DeviceError::KernelNotFound`] (a clean, surfaced error)
/// rather than silently growing the process heap without bound.
const INTERN_OVERFLOW_SENTINEL: &str = "__cratonvm_kernel_name_intern_overflow__";

/// Process-wide kernel-name interner.
///
/// AUDIT 2026-05-20 (PERF Fix #2): cudarc 0.13 needs `&'static str`
/// kernel names. Rather than `Box::leak`-ing on every `from_ptx` call
/// (which leaks unboundedly when callers load modules with generated /
/// unique kernel names in a loop), each distinct name is leaked at most
/// once and cached here. Subsequent loads of the same name return the
/// already-interned `'static` slot — zero new allocation, zero leak.
///
/// AUDIT 2026-05-29 (FINDING 5 — bound the leak): the previous "the set
/// only grows by distinct name, so it's bounded" reasoning held only for
/// trusted callers. A caller that loads modules with attacker- or
/// codegen-controlled *unique* kernel names in a loop could leak one
/// boxed string per name without limit — an unbounded-growth DoS vector.
/// The interner now caps the number of distinct names it will leak at
/// [`MAX_INTERNED_KERNEL_NAMES`]. Past the cap it logs once and returns a
/// shared `'static` overflow sentinel ([`INTERN_OVERFLOW_SENTINEL`])
/// instead of leaking further; the subsequent kernel lookup fails
/// cleanly with `KernelNotFound` rather than corrupting state or growing
/// the heap. The cap is far above any legitimate kernel-name count.
fn intern_kernel_name(name: &str) -> &'static str {
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::sync::OnceLock;

    static INTERNED: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    let set = INTERNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut guard = set.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(&existing) = guard.get(name) {
        return existing;
    }
    // First sighting of this name. Refuse to leak past the cap so a
    // caller feeding unbounded distinct names cannot grow the heap
    // without limit.
    if guard.len() >= MAX_INTERNED_KERNEL_NAMES {
        // Log exactly once to avoid spamming on a hot mis-use path.
        if !WARNED.swap(true, Ordering::Relaxed) {
            eprintln!(
                "cuda-bridge: kernel-name interner saturated at {MAX_INTERNED_KERNEL_NAMES} \
                 distinct names; further names are not interned and their loads will fail \
                 with KernelNotFound (possible unbounded-name misuse)"
            );
        }
        return INTERN_OVERFLOW_SENTINEL;
    }
    // Leak exactly one boxed string and record the `'static` reference
    // so future calls reuse it.
    let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
    guard.insert(leaked);
    leaked
}

/// Mint a process-unique PTX module name.
///
/// cudarc registers each loaded module in a per-device/per-context map
/// keyed by the name handed to `load_ptx`, and resolves kernels by that
/// same key. A constant name therefore makes every `DeviceModule` alias
/// the same map slot, so a later load silently overwrites an earlier one.
/// A monotonic counter guarantees every load gets its own slot; `u64`
/// never wraps in practice (one load per nanosecond for ~585 years), so a
/// plain `fetch_add` with no overflow handling is sufficient.
fn next_module_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("cratonvm_mod_{n}")
}

/// A loaded PTX module containing one or more named kernel entry points.
pub struct DeviceModule(backend::DeviceModuleInner);

impl DeviceModule {
    /// Load a PTX text module and resolve the named kernels.
    ///
    /// AUDIT 2026-06-21 (FINDING — unique module name): the module name
    /// previously passed to the backend was the constant `"module"`.
    /// cudarc keys its per-device/per-context module map by that name, so a
    /// second `DeviceModule` loaded with the same constant clobbered the
    /// first — kernels in module B would resolve against module A's PTX (or
    /// fail outright). Each load now mints a process-unique name via a
    /// monotonic counter ([`next_module_name`]); the backend retains it in
    /// `DeviceModuleInner::module_name` so subsequent `get_func` lookups
    /// stay consistent and multiple modules coexist.
    /// # A cubin cache here would duplicate the driver's own
    ///
    /// AUDIT 2026-09-02. This hands PTX text to the driver's JIT, which
    /// was recorded as an opportunity: cache the compiled cubin on disk
    /// and skip the compile on later starts. Measured first, on an RTX
    /// 2060 with a 64-instruction kernel, median of nine:
    ///
    /// ```text
    ///   distinct PTX, driver cache on      0.63 ms
    ///   distinct PTX, CUDA_CACHE_DISABLE=1  12.05 ms
    /// ```
    ///
    /// The 19x is the NVIDIA driver's own persistent compute cache, and
    /// it survives process restarts: text that cost 28 ms to compile in
    /// one process loads in 0.6 ms in the next. A cache in this crate
    /// would reimplement that, with its own invalidation problem, to
    /// save the first run of a never-before-seen kernel on a given
    /// machine.
    ///
    /// Worth knowing rather than acting on: a deployment that sets
    /// `CUDA_CACHE_DISABLE=1`, or one with a read-only or absent cache
    /// directory, pays ~12 ms per kernel per start. That is the case a
    /// cubin cache would be for.
    ///
    /// `cuda-bridge/tests/transfer_bandwidth_it.rs` is the measurement.
    pub fn from_ptx(ctx: &DeviceContext, ptx: &str, kernel_names: &[&str]) -> Result<Self> {
        Self::from_kernel_image(ctx, &KernelImage::Ptx(ptx), kernel_names)
    }

    /// Load a kernel in whatever form the compiled-in backend consumes.
    ///
    /// [`DeviceModule::from_ptx`] is the CUDA-shaped shorthand for this
    /// and is kept because its callers are CUDA-shaped too: they have
    /// PTX text in hand and nothing else. A caller that selects its
    /// target at run time uses this instead and gets
    /// [`DeviceError::UnsupportedImage`] — not `NoDriver` — if it picks
    /// wrong.
    pub fn from_kernel_image(
        ctx: &DeviceContext,
        image: &KernelImage<'_>,
        kernel_names: &[&str],
    ) -> Result<Self> {
        use crate::backend_api::DeviceModuleApi;
        let module_name = next_module_name();
        // cudarc 0.13's `CudaDevice::load_ptx` keeps the kernel-name
        // slice alive for the lifetime of the loaded module, so the
        // backend requires `&[&'static str]`. The public surface stays
        // `&[&str]` for ergonomics; we bridge by interning each name
        // into a `'static` leak.
        //
        // AUDIT 2026-05-20 (PERF Fix #2): the previous comment claimed
        // the leak was "bounded by the total distinct kernel-name count",
        // but it leaked unconditionally on *every* call — a caller that
        // JITs kernels with generated/unique names in a loop, then loads
        // them, leaked one boxed string per name with no dedup. Now each
        // name is interned through a process-wide dedup cache so a given
        // distinct name is leaked at most once; repeat loads of the same
        // kernel name reuse the existing `'static` slot.
        //
        // AUDIT 2026-09-04: this used to be two cfg-gated bodies -- the
        // CUDA one interning, the stub one passing the borrowed slice
        // straight through, because `backend_stub::from_ptx` took
        // `&[&str]` where `backend_cuda`'s took `&[&'static str]`. That
        // divergence was invisible (only one module compiles per build)
        // and meant the stub accepted strictly more than the real
        // backend. `backend_api::DeviceModuleApi` now fixes the stricter
        // signature for every backend, so there is one body.
        let static_names: Vec<&'static str> =
            kernel_names.iter().map(|n| intern_kernel_name(n)).collect();
        backend::DeviceModuleInner::from_kernel_image(&ctx.0, image, &module_name, &static_names)
            .map(Self)
    }

    /// Build a 1-D elementwise [`LaunchConfig`] for `kernel` sized to
    /// cover `n` elements, using the kernel's occupancy-optimal block
    /// size when the driver can report it.
    ///
    /// Round-8 autotune: replaces the hardcoded block size of
    /// [`LaunchConfig::elementwise`] with a per-kernel value queried via
    /// `cuOccupancyMaxPotentialBlockSize` (wrapped by
    /// `DeviceModuleInner::optimal_block_size`). If the query is
    /// unavailable — stub mode has no driver, and the cuda path falls
    /// back when the driver returns nothing — the default block size of
    /// [`crate::DEFAULT_ELEMENTWISE_BLOCK`] (256) is used, so the result
    /// is identical to `LaunchConfig::elementwise(n)` in that case.
    pub fn elementwise_for_kernel(
        &self,
        ctx: &DeviceContext,
        kernel: &str,
        n: u32,
    ) -> LaunchConfig {
        #[cfg(feature = "gpu-driver")]
        let block = self
            .0
            .optimal_block_size(&ctx.0, kernel)
            .unwrap_or(DEFAULT_ELEMENTWISE_BLOCK);
        #[cfg(not(feature = "gpu-driver"))]
        let block = {
            // Stub mode: no driver to query, so the autotune degenerates
            // to the default block size. `ctx` / `kernel` are unused here
            // but kept on the signature for backend parity.
            let _ = (ctx, kernel);
            DEFAULT_ELEMENTWISE_BLOCK
        };
        LaunchConfig::elementwise_with_block(n, block)
    }

    /// Stub-only test constructor — see [`DeviceContext::for_test`].
    /// Builds a synthetic `DeviceModule` whose `launch_on_stream` only
    /// records OpLog ops (no driver call).
    #[cfg(all(test, not(feature = "gpu-driver")))]
    pub(crate) fn for_test() -> Self {
        Self(backend::DeviceModuleInner)
    }
}

/// Builder for a CUDA kernel argument list.
///
/// Each kernel parameter slot in PTX is a fixed-size scalar (pointer,
/// `i32`, `i64`, `f32`, `f64`). This builder accumulates aligned bytes
/// in the order the kernel expects them.
#[derive(Default, Clone)]
pub struct KernelArgs {
    pub(crate) raw: Vec<KernelArg>,
}

impl KernelArgs {
    // (see with_tid_base below for the chunked-launch clone)
    pub fn new() -> Self {
        Self::default()
    }

    /// Clone these args with the trailing `tid_base` slot replaced.
    ///
    /// Every lowered kernel ends with a `.param .s32 tid_base` (see
    /// `jit_cuda::lowering::ptx_params`), and a chunked dispatch launches
    /// the SAME kernel several times over disjoint slices of one iteration
    /// space, differing only in that value. Cloning is cheap: the device
    /// pointer args carry an `Arc` keep-alive and a shared `last_write`
    /// slot, so a clone shares both rather than duplicating anything.
    ///
    /// Returns `None` if the last argument is not an `i32`, which would
    /// mean these args were not built for a `tid_base`-taking kernel.
    pub fn with_tid_base(&self, base: i32) -> Option<Self> {
        let mut cloned = self.clone();
        match cloned.raw.last_mut() {
            Some(KernelArg::I32(slot)) => {
                *slot = base;
                Some(cloned)
            }
            _ => None,
        }
    }

    pub fn push_device_ptr<T: Send + Sync + 'static>(mut self, buf: &DeviceBuffer<T>) -> Self {
        // AUDIT 2026-05-16 (CRIT-1 fix): plumb the device pointer
        // returned by `CudaSlice::device_ptr` into the `KernelArg`.
        // In cudarc 0.13, SyncRecord was removed; stream ordering is
        // now handled via CudaDevice::wait_for and fork_default_stream.
        //
        // AUDIT 2026-05-22 (UAF fix): `device_ptr_arg` now also returns
        // a type-erased keep-alive handle (a clone of the buffer's
        // `Arc<CudaSlice<T>>`). It is stored inside the
        // `KernelArg::DevicePtr` so the device allocation behind `addr`
        // is kept alive for as long as this `KernelArgs` lives — i.e.
        // until `launch_raw` consumes it. Previously only the bare
        // `u64` address was copied in, so dropping the originating
        // `DeviceBuffer` before the launch left the kernel reading
        // freed device memory (use-after-free).
        //
        // AUDIT 2026-05-24 (HIGH correctness — cross-stream ordering):
        // also clone the buffer's `last_write` slot into the
        // `KernelArg`. `launch_on_stream` (1) reads the slot to wait on
        // the buffer's last write before launching the kernel and
        // (2) overwrites it with the kernel-completion event so
        // subsequent `to_host_async` / re-launch calls wait on the
        // kernel rather than the upload.
        let last_write = buf.last_write.clone();
        let (addr, keep_alive) = buf.inner.device_ptr_arg();
        #[cfg(feature = "gpu-driver")]
        self.raw.push(KernelArg::DevicePtr {
            addr,
            _keep_alive: keep_alive,
            last_write,
        });
        #[cfg(not(feature = "gpu-driver"))]
        {
            let _ = keep_alive;
            self.raw.push(KernelArg::DevicePtr { addr, last_write });
        }
        self
    }

    pub fn push_i32(mut self, v: i32) -> Self {
        self.raw.push(KernelArg::I32(v));
        self
    }

    pub fn push_i64(mut self, v: i64) -> Self {
        self.raw.push(KernelArg::I64(v));
        self
    }

    pub fn push_f32(mut self, v: f32) -> Self {
        self.raw.push(KernelArg::F32(v));
        self
    }

    pub fn push_f64(mut self, v: f64) -> Self {
        self.raw.push(KernelArg::F64(v));
        self
    }
}

// AUDIT 2026-05-16 (CRIT-1 fix): under the `cuda` feature, the
// `DevicePtr` variant carries the raw device address.
// In cudarc 0.13, SyncRecord was removed; stream ordering is
// now handled via CudaDevice::wait_for and fork_default_stream.
//
// AUDIT 2026-05-22 (UAF fix): the `cuda`-mode variant also carries a
// type-erased keep-alive handle (`backend::BufferKeepAlive`, an
// `Arc<dyn Any + Send + Sync>` cloned from the buffer's
// `Arc<CudaSlice<T>>`). It is never read — its sole job is to keep the
// device allocation behind `addr` alive for as long as this `KernelArg`
// (and the owning `KernelArgs`) exists, which spans the kernel launch.
// This makes "buffer dropped before launch" a compile-checked
// impossibility instead of a silent use-after-free.
//
// In stub mode (no `cuda` feature) the variant degenerates to a bare
// `u64` since there is no real allocation to guard.
#[derive(Clone)]
pub(crate) enum KernelArg {
    #[cfg(feature = "gpu-driver")]
    DevicePtr {
        addr: u64,
        /// Keep-alive only; not read. See the variant comment above.
        #[allow(dead_code)]
        _keep_alive: backend::BufferKeepAlive,
        /// AUDIT 2026-05-24 (HIGH correctness): shared `last_write`
        /// slot from the originating `DeviceBuffer`. `launch_on_stream`
        /// reads this to wait on the buffer's last write before the
        /// launch and overwrites it with the kernel-completion event
        /// after the launch.
        last_write: LastWriteSlot,
    },
    #[cfg(not(feature = "gpu-driver"))]
    DevicePtr {
        // Never read in stub mode — the stub `launch_raw` returns
        // `NoDriver` without inspecting args. We still carry the field
        // so the variant shape matches the real backend for any future
        // code that pattern-matches across both cfgs.
        #[allow(dead_code)]
        addr: u64,
        /// AUDIT 2026-05-24 (HIGH correctness): see cuda variant.
        /// Active in stub mode too because `launch_on_stream`'s
        /// event-ordering bookkeeping is what the stub-backend op-log
        /// tests assert on.
        last_write: LastWriteSlot,
    },
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
}

/// A typed device-side memory allocation.
///
/// `T` must be `Copy` and have a stable bit pattern (`i32`, `i64`,
/// `f32`, `f64`, `u8`, `i16`). The bridge does no bounds checking on
/// the host side — the kernel is responsible for staying within
/// `len()`.
///
/// AUDIT 2026-05-24 (HIGH correctness — cross-stream ordering): every
/// `DeviceBuffer<T>` now carries a `last_write` event slot. The slot is
/// initially empty; `from_host_async` installs an event recorded on the
/// upload stream, and `launch_on_stream` installs a kernel-completion
/// event recorded on the user stream for every device-pointer arg. The
/// slot is `Arc<Mutex<…>>` because:
///   * `Arc` lets `KernelArgs::push_device_ptr` share the *same* slot
///     with the buffer — `launch_on_stream` updates the slot through the
///     `KernelArg`, and the buffer's `to_host_async` reads it back.
///   * `Mutex` gives interior mutability through the `&self` API of
///     `to_host_async` and the `&KernelArgs` flow of `launch_on_stream`.
///
/// A page-locked ("pinned") host buffer, for chunked writeback staging.
///
/// An async device->host copy only overlaps with kernel execution when its
/// host destination is page-locked. Measured on this box, 11 MB out of an
/// RTX 2060: 12.95 GB/s into page-locked memory against 3.98 GB/s for the
/// async form into ordinary pageable memory. The Java heap arena is
/// pageable, so a chunked writeback has to land somewhere page-locked and
/// be memcpy'd on from there — the memcpy runs at ~26 GB/s and overlaps
/// with the GPU work still queued behind it.
///
/// `cuMemHostRegister` on the Java array itself was measured too and
/// rejected: registering is cheap (0.08 ms for 11 MB) but UNregistering
/// costs 0.69 ms, which is most of the win, and caching a registration
/// across calls would have to survive a moving collector.
///
/// Allocation is one `cuMemAllocHost` and the buffer is reused across
/// dispatches, so the cost is paid once per size class rather than per
/// call. In stub mode this is a plain heap `Vec` and nothing is pinned.
///
/// # Do NOT extend this to the upload path
///
/// AUDIT 2026-09-02. The 12.95-against-3.98 figure above is a D2H
/// measurement of an ASYNC copy, and it does not transfer to H2D, which
/// is synchronous — there the driver stages through its own pinned
/// buffer and is already fast. Measured on the same RTX 2060, median of
/// nine, release build, staging cost included because it is what a
/// caller would wait for:
///
/// ```text
///   MiB    pageable-sync    pinned-staged     ratio
///     1       4.27 GiB/s       3.33 GiB/s     0.78x
///     8       6.11 GiB/s       5.50 GiB/s     0.90x
///    32       5.75 GiB/s       5.15 GiB/s     0.90x
///   128       6.74 GiB/s       5.20 GiB/s     0.77x
/// ```
///
/// Staging is 10-23% SLOWER at every size: the host memcpy into the
/// pinned buffer costs more than the faster DMA saves. The obvious
/// optimisation is a pessimisation here, and the number it would have
/// had to beat had never been taken.
///
/// It stays right for the CHUNKED WRITEBACK it was built for, where the
/// point is not raw bandwidth but that an async D2H can overlap with a
/// kernel at all — which requires a page-locked destination.
///
/// `cuda-bridge/tests/transfer_bandwidth_it.rs` is the measurement.
pub struct PinnedHostBuffer<T: Copy> {
    inner: backend::PinnedHostInner<T>,
}

impl<T: Copy + Default> PinnedHostBuffer<T> {
    /// Allocate `len` page-locked elements.
    pub fn new(ctx: &DeviceContext, len: usize) -> Result<Self> {
        backend::PinnedHostInner::new(ctx, len).map(|inner| Self { inner })
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The staging elements as a mutable slice.
    ///
    /// # Safety
    ///
    /// The caller must not read or write a range that a queued DMA still
    /// owns. Ordering is the caller's job — wait on the event recorded
    /// after the copy that filled the range.
    pub unsafe fn as_mut_slice(&self) -> &mut [T] {
        self.inner.as_mut_slice()
    }
}

/// Device-resident typed buffer backed by the active GPU backend.
pub struct DeviceBuffer<T> {
    pub(crate) inner: backend::DeviceBufferInner<T>,
    /// Owning device context retained so async D2H reads can mint/acquire
    /// a pool-backed completion event without taking `&DeviceContext`.
    #[cfg(feature = "gpu-driver")]
    pub(crate) ctx: DeviceContext,
    /// Per-buffer "last write" event slot. See type-level docs.
    pub(crate) last_write: LastWriteSlot,
    /// Owned host staging buffers that may still be read by queued H2D
    /// copies. The safe async upload path stores its private staging
    /// copy here so the caller's borrowed host slice can be dropped as
    /// soon as `from_host_async` returns.
    pub(crate) _host_uploads: Vec<(
        Option<std::sync::Arc<Event>>,
        std::sync::Arc<dyn std::any::Any + Send + Sync>,
    )>,
}

/// Shared handle to a buffer's last-write event. See [`DeviceBuffer`].
pub(crate) type LastWriteSlot = std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Event>>>>;

/// Allocate a fresh empty [`LastWriteSlot`].
pub(crate) fn new_last_write_slot() -> LastWriteSlot {
    std::sync::Arc::new(std::sync::Mutex::new(None))
}

/// A [`LastWriteSlot`] already holding an event recorded on the stream
/// the allocator's zeroing memset was issued to.
///
/// AUDIT 2026-09-02. `DeviceBuffer::zeros` used to hand back an EMPTY
/// slot, which reads as "nothing has written this buffer yet" — true of
/// the allocation and false of the memset still in flight. A consumer on
/// a user stream then had nothing to wait on, and the zeroing could
/// overwrite the kernel's output. Four threads sharing one context
/// produced `got 0` in 4 of 4 runs at 4 MiB, and passed 5 of 5 at 1 MiB,
/// because the window is the length of the memset.
///
/// A failure to create the event fails the allocation rather than
/// silently returning an unordered buffer: the unordered buffer IS the
/// bug, and a `zeros` that cannot promise its own contents is not one.
fn alloc_last_write_slot(ctx: &DeviceContext) -> Result<LastWriteSlot> {
    let event = Event::new(ctx)?;
    ctx.0.record_alloc_event(&event)?;
    Ok(std::sync::Arc::new(std::sync::Mutex::new(Some(
        std::sync::Arc::new(event),
    ))))
}

// ── Device-element bound ─────────────────────────────────────────────
//
// `DeviceBuffer<T>`'s allocation/transfer methods (`uninit`, `zeros`,
// `from_host`, `to_host`) need different `T` bounds depending on the
// build mode:
//
//   * `cuda`     — cudarc requires `T: DeviceRepr + ValidAsZeroBits +
//                  Unpin` (plus `bytemuck::Pod + Send + Sync + 'static`).
//   * stub       — no driver, so only `bytemuck::Pod + Send + Sync +
//                  'static` is meaningful.
//
// Downstream crates (the VM's `gpu_marshal` wrappers) are generic over
// `T` but cannot name cudarc's traits — `cudarc` is not, and must not
// become, a direct dependency of `cratonvm-vm`. `DeviceElem` is the
// single public bound that bundles whatever the active backend needs,
// so callers write `T: DeviceElem` and stay backend-agnostic.
//
// It is a sealed trait with a blanket impl: any `T` that satisfies the
// underlying per-mode bounds automatically implements `DeviceElem`, and
// no downstream crate can add its own impls.
mod device_elem_seal {
    pub trait Sealed {}
}

/// Marker bound for types that can back a [`DeviceBuffer`].
///
/// Bundles every per-backend trait requirement (`bytemuck::Pod`,
/// `Send`/`Sync`, `'static`, and — under the `cuda` feature — cudarc's
/// `DeviceRepr`/`ValidAsZeroBits`/`Unpin`) behind one name so generic
/// callers do not have to depend on `cudarc` directly. Implemented
/// automatically for every qualifying primitive (`i8`, `i32`, `i64`,
/// `f32`, `f64`, …); sealed so the set cannot be widened downstream.
#[cfg(feature = "cuda")]
pub trait DeviceElem:
    bytemuck::Pod
    + Send
    + Sync
    + 'static
    + cudarc::driver::DeviceRepr
    + cudarc::driver::ValidAsZeroBits
    + std::marker::Unpin
    + device_elem_seal::Sealed
{
}

/// Marker bound for types that can back a [`DeviceBuffer`].
///
/// See the `cuda`-feature variant for the full rationale. In stub mode
/// there is no driver, so the bound collapses to `bytemuck::Pod + Send +
/// Sync + 'static`.
#[cfg(not(feature = "cuda"))]
pub trait DeviceElem: bytemuck::Pod + Send + Sync + 'static + device_elem_seal::Sealed {}

#[cfg(feature = "cuda")]
impl<T> device_elem_seal::Sealed for T where
    T: bytemuck::Pod
        + Send
        + Sync
        + 'static
        + cudarc::driver::DeviceRepr
        + cudarc::driver::ValidAsZeroBits
        + std::marker::Unpin
{
}

#[cfg(feature = "cuda")]
impl<T> DeviceElem for T where
    T: bytemuck::Pod
        + Send
        + Sync
        + 'static
        + cudarc::driver::DeviceRepr
        + cudarc::driver::ValidAsZeroBits
        + std::marker::Unpin
{
}

#[cfg(not(feature = "cuda"))]
impl<T> device_elem_seal::Sealed for T where T: bytemuck::Pod + Send + Sync + 'static {}

#[cfg(not(feature = "cuda"))]
impl<T> DeviceElem for T where T: bytemuck::Pod + Send + Sync + 'static {}

// `DeviceBufferInner<T>` (cuda backend) holds a `CudaSlice<T>` — which
// cudarc *does* mark `Send`/`Sync` for `T: Send`/`T: Sync` — plus a set
// of `Arc<CudaStream>` retained for stream-ordered `to_host`. The
// `CudaStream` fields are the only thing keeping the buffer off the
// `Send`/`Sync` auto-traits; the same `coreylowman/cudarc#318` reasoning
// used for `DeviceContext` (above) and `Stream` applies. We mirror
// `CudaSlice`'s own conditional bounds (`T: Send` / `T: Sync`) so the
// buffer is exactly as thread-safe as its payload type.
//
// In stub mode `DeviceBufferInner<T>` is just a `PhantomData<T>`, so the
// conditional impls reduce to the auto-trait behaviour anyway.
// SAFETY: CudaSlice already permits transfer when T: Send; retained streams
// stay live and are driven only after binding their context.
unsafe impl<T: Send> Send for DeviceBuffer<T> {}
// SAFETY: shared access never mutates host `T`; CUDA ordering is mediated by
// driver streams/events, so Sync follows exactly when `T: Sync`.
unsafe impl<T: Sync> Sync for DeviceBuffer<T> {}

/// Hand the allocation back to the context's pool when the device is
/// already done with it.
///
/// The buffer's `last_write` event names the last launch or copy that
/// touched the memory. If it has fired (or was never recorded), nothing
/// on the device can still be reading or writing the block and the next
/// allocation of that size may have it with no stream ordering at all.
///
/// # This must never WAIT
///
/// AUDIT 2026-09-02, second pass. The first version called
/// `ev.synchronize()` when the query said "not yet", to widen the pool's
/// admission. That is a host block on the dropping thread, and the
/// thread that drops a per-dispatch buffer is the thread submitting the
/// next dispatch — so a chain of launches serialised on it, which is the
/// same defect as the per-launch host callback one file over. Measured
/// on an RTX 2060 (`GpuAsyncChainBench`, 400 launches): 99 us/launch
/// with the wait, 52 without.
///
/// A block whose event has not fired simply takes the ordinary path:
/// `CudaSlice::drop` calls `cuMemFree`, which the driver documents as
/// synchronizing with respect to the device, so it is safe against a
/// running kernel — it is only RECYCLING the block behind a live kernel
/// that would corrupt, and that is exactly what the query rules out.
#[cfg(feature = "gpu-driver")]
impl<T> Drop for DeviceBuffer<T> {
    fn drop(&mut self) {
        let last = self
            .last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();

        // Queued `from_host_async` staging buffers in `_host_uploads` may still
        // be read by in-flight H2D DMA. Previously synchronous `cuMemFree`
        // implicitly drained the stream before `_host_uploads` dropped; with
        // deferred pool retirement (`set_retire_with_fence`), we must ensure the
        // upload event has completed before dropping `_host_uploads`.
        if !self._host_uploads.is_empty() {
            for (upload_ev, buf) in self._host_uploads.drain(..) {
                if let Some(ev) = upload_ev.as_ref().or(last.as_ref()) {
                    match ev.query() {
                        Ok(true) => {}
                        Ok(false) => {
                            allocator::defer_host_upload(std::sync::Arc::clone(ev), buf);
                        }
                        Err(_) => {
                            if ev.synchronize().is_err() {
                                // Keep any still-referenced staging allocations
                                // alive rather than letting DMA read freed host
                                // memory.
                                std::mem::forget(buf);
                            }
                        }
                    }
                }
            }
        }

        let stream_id = last.as_ref().and_then(|ev| ev.recorded_stream_id());
        self.inner.set_retire_with_fence(stream_id, last);
    }
}

#[cfg(feature = "gpu-driver")]
impl<T: DeviceElem> DeviceBuffer<T> {
    // Reject zero-sized types: a `DeviceBuffer<T>` with `size_of::<T>()
    // == 0` would compute a zero-byte allocation and zero-length copies,
    // which the device-transfer paths are not meant to handle. (The
    // `DeviceRepr` bound itself is enforced by the `DeviceElem` trait
    // bound on this impl, not by this assert.)
    const ASSERT_DEVICE_REPR: () = assert!(
        std::mem::size_of::<T>() > 0,
        "DeviceBuffer<T> rejects zero-sized types (size_of::<T>() must be > 0)"
    );
    /// Allocate `len` elements on the device, contents undefined.
    pub fn uninit(ctx: &DeviceContext, len: usize) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        backend::DeviceBufferInner::uninit(&ctx.0, len).map(|inner| Self {
            inner,
            ctx: ctx.clone(),
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate `len` elements tagged as a large read-mostly tensor (eligible
    /// for Managed / Unified Memory spill-over when opt-in spill is enabled and
    /// Tier-2 recovery + VMM compaction still leave physical VRAM exhausted).
    pub fn uninit_read_mostly(ctx: &DeviceContext, len: usize) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        #[cfg(feature = "cuda")]
        let inner = backend::DeviceBufferInner::uninit_with_hint(
            &ctx.0,
            len,
            allocator::AllocHint::ReadMostlyTensor,
        )?;
        #[cfg(not(feature = "cuda"))]
        let inner = backend::DeviceBufferInner::uninit(&ctx.0, len)?;
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate and upload `host` elements tagged as a large read-mostly tensor
    /// (eligible for Managed / Unified Memory spill-over on persistent Tier-2 OOM).
    pub fn from_host_read_mostly(ctx: &DeviceContext, host: &[T]) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        #[cfg(feature = "cuda")]
        let inner = backend::DeviceBufferInner::from_host_with_hint(
            &ctx.0,
            host,
            allocator::AllocHint::ReadMostlyTensor,
        )?;
        #[cfg(not(feature = "cuda"))]
        let inner = backend::DeviceBufferInner::from_host(&ctx.0, host)?;
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate `len` elements, zero-initialised.
    ///
    /// The zeroing is asynchronous, so the buffer comes back carrying a
    /// `last_write` marker for it — exactly as an uploaded buffer does.
    /// Without that marker a following `launch_on_stream` had nothing to
    /// wait on and the memset could land AFTER the kernel's stores; see
    /// `record_alloc_event` in the cuda backend for the measurement.
    pub fn zeros(ctx: &DeviceContext, len: usize) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        let inner = backend::DeviceBufferInner::zeros(&ctx.0, len)?;
        let last_write = alloc_last_write_slot(ctx)?;
        let ev = last_write.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let stream_id = ev.as_ref().and_then(|e| e.recorded_stream_id());
        inner.set_retire_with_fence(stream_id, ev);
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write,
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate and upload from `host` in one shot.
    pub fn from_host(ctx: &DeviceContext, host: &[T]) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        backend::DeviceBufferInner::from_host(&ctx.0, host).map(|inner| Self {
            inner,
            ctx: ctx.clone(),
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Wrap a caller-owned host slice directly as a zero-copy shared-memory
    /// device buffer without allocating VRAM or copying bytes.
    ///
    /// # Safety
    ///
    /// `host` must remain allocated at the same virtual address and must not be
    /// concurrently mutated/freed by the CPU until all GPU work referencing this
    /// buffer has completed and the buffer is dropped. `keep_alive`, if provided,
    /// is retained until GPU work completes.
    pub unsafe fn from_shared_host_unchecked(
        ctx: &DeviceContext,
        host: &[T],
        mapped_dev_ptr: Option<u64>,
        keep_alive: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        // SAFETY: caller upholds `host` lifetime and immutability/pinning
        // across all queued GPU operations on this buffer.
        let inner = unsafe {
            backend::DeviceBufferInner::from_shared_host_unchecked(
                &ctx.0,
                host,
                mapped_dev_ptr,
                keep_alive,
            )?
        };
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate `len` zero-initialized elements in host-coherent shared memory
    /// when supported by the backend/APU, or fall back to [`DeviceBuffer::zeros`].
    pub fn new_shared_zeroed(ctx: &DeviceContext, len: usize) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        let (inner, needs_alloc_event) = backend::DeviceBufferInner::new_shared_zeroed(&ctx.0, len)?;
        let last_write = if needs_alloc_event {
            let slot = alloc_last_write_slot(ctx)?;
            let ev = slot.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let stream_id = ev.as_ref().and_then(|e| e.recorded_stream_id());
            inner.set_retire_with_fence(stream_id, ev);
            slot
        } else {
            new_last_write_slot()
        };
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write,
            _host_uploads: Vec::new(),
        })
    }

    /// `true` when this buffer directly aliases or resides in shared host memory
    /// without discrete VRAM copies.
    pub fn is_shared_host_mapped(&self) -> bool {
        self.inner.is_shared_host_mapped()
    }

    /// Allocate and upload from `host` ordered against `stream`.
    ///
    /// Mirrors [`DeviceBuffer::from_host`] but submits the H→D copy
    /// against an explicit [`Stream`] (Phase 2). The transfer is
    /// recorded as a [`StreamOp::UploadAsync`] on `stream` so stub-mode
    /// callers can inspect the op log; in `cuda` mode `record_op` is a
    /// no-op (the driver owns the queue).
    ///
    /// The H→D copy is
    /// submitted on `stream.raw()` (the user stream) and the buffer's
    /// `last_write` event is recorded on that same stream. Previously
    /// the copy ran on the context's `copy_h2d` stream while the doc
    /// promised a user-stream sync was sufficient — a user-stream sync
    /// does not order a copy on a different stream, so a caller that
    /// dropped `host` after only `stream.synchronize()` left the driver
    /// DMA-reading freed host memory (host-buffer use-after-free).
    ///
    /// The recorded `last_write` event also lets a subsequent
    /// `launch_on_stream` order its kernel behind this upload (via
    /// `cuStreamWaitEvent` on the per-buffer event) without racing.
    ///
    /// Current safety contract: this safe wrapper owns a staging copy
    /// of `host` inside the returned buffer, so the caller may drop or
    /// reuse `host` immediately after return. Use
    /// [`DeviceBuffer::from_host_async_unchecked`] for borrowed-host
    /// non-blocking DMA.
    pub fn from_host_async(ctx: &DeviceContext, host: &[T], stream: &Stream) -> Result<Self> {
        let staging = std::sync::Arc::new(host.to_vec());
        // SAFETY: `staging` owns a stable heap allocation for the host
        // bytes. On success it is stored in the returned buffer; on
        // failure we synchronize before dropping it, and leak it if the
        // cleanup synchronize itself fails.
        match unsafe { Self::from_host_async_unchecked(ctx, staging.as_slice(), stream) } {
            Ok(mut buffer) => {
                let upload_ev = buffer.last_write_event();
                buffer._host_uploads.push((upload_ev, staging));
                Ok(buffer)
            }
            Err(err) => {
                if let Err(sync_err) = stream.synchronize() {
                    std::mem::forget(staging);
                    return Err(DeviceError::Memcpy(format!(
                        "from_host_async failed ({err}); cleanup stream synchronize failed \
                         ({sync_err}); leaked host staging to keep any queued DMA valid"
                    )));
                }
                Err(err)
            }
        }
    }

    /// Allocate and upload `host` on `stream` using a reusable staging buffer
    /// acquired from `pool`.
    ///
    /// Unlike sync [`DeviceBuffer::from_host`] (which stays un-staged), async
    /// H2D transfers into pageable host slices require a stable page-locked
    /// staging buffer for genuine DMA overlap. On success, the staging lease is
    /// returned to `pool` via [`pinned_pool::PinnedHostPool::release_deferred`]
    /// fenced on the buffer's `last_write` event.
    pub fn from_host_async_pooled(
        ctx: &DeviceContext,
        host: &[T],
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        if host.is_empty() {
            // SAFETY: empty slice transfers zero bytes; no host address is read.
            return unsafe { Self::from_host_async_unchecked(ctx, host, stream) };
        }
        let bytes = std::mem::size_of_val(host);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..host.len()];
        staging_slice.copy_from_slice(host);
        // SAFETY: `lease` owns a stable page-locked (or aligned fallback)
        // allocation that remains valid until `last_write` signals completion
        // (checked by `release_deferred`) or until `stream.synchronize()` in the
        // error path.
        match unsafe { Self::from_host_async_unchecked(ctx, staging_slice, stream) } {
            Ok(buffer) => {
                if let Some(ev) = buffer.last_write_event() {
                    pool.release_deferred(lease, stream_id, move || {
                        matches!(ev.query(), Ok(true))
                    });
                } else {
                    pool.release(lease);
                }
                Ok(buffer)
            }
            Err(err) => {
                if let Err(sync_err) = stream.synchronize() {
                    std::mem::forget(lease);
                    return Err(DeviceError::Memcpy(format!(
                        "from_host_async_pooled failed ({err}); cleanup synchronize failed ({sync_err}); leaked staging lease"
                    )));
                }
                pool.release(lease);
                Err(err)
            }
        }
    }

    /// Borrowed-host async upload variant.
    ///
    /// Unlike [`DeviceBuffer::from_host_async`], this function does not
    /// copy `host` into owned staging memory.
    ///
    /// # Safety
    ///
    /// `host` must remain allocated at the same address and unmodified
    /// until `stream.synchronize()` (or an equivalent event wait known
    /// to observe this upload's completion) has returned. This
    /// requirement holds even if this function returns an error after
    /// submitting work to the stream.
    pub unsafe fn from_host_async_unchecked(
        ctx: &DeviceContext,
        host: &[T],
        stream: &Stream,
    ) -> Result<Self> {
        let _ = Self::ASSERT_DEVICE_REPR;
        // H10c: bind the context to this thread before driving any
        // CUDA handle. Cheap per-thread TLS check; required for the
        // `unsafe impl Send + Sync` blocks to be sound off the
        // constructing thread.
        ctx.0.bind_to_thread()?;
        // Allocate the per-buffer last_write event up front so we can
        // record it on the user stream right after the upload DMA.
        let event = std::sync::Arc::new(Event::new(ctx)?);
        let event_for_stamp = std::sync::Arc::clone(&event);
        // Submit the H→D copy AND record `last_write` on the USER
        // stream (see `from_host_async_unchecked` / `upload_on_stream`).
        // SAFETY: this function's caller upholds the documented host lifetime;
        // the event and stream handles are owned by live wrappers above.
        let inner = unsafe {
            backend::DeviceBufferInner::from_host_async_unchecked(
                &ctx.0,
                host,
                stream.raw(),
                event.cu_event_raw(),
            )?
        };
        // `upload_on_stream` recorded `event` on exactly `stream`, but
        // it took the raw handle rather than the wrapper, so stamp the
        // bookkeeping here. Without it every later launch on this same
        // stream issues a `cuStreamWaitEvent` for an ordering the stream
        // already provides -- see `EventCuda::recorded_on`.
        //
        // The gate is `gpu-driver`, not `cuda`. It read `cuda` from the
        // day the oxide backend landed, which is a real defect and not
        // a stylistic one: the wait-elision latch never engaged there,
        // so every upload's `last_write` cost a redundant
        // `cuStreamWaitEvent` on the hottest ordering edge in the
        // dispatch path. Invisible because the answers stay correct --
        // an unnecessary wait is slow, never wrong -- and because no CI
        // job builds that backend at all. Surfaced by auditing this
        // file's `cfg`s for a third backend, which would have inherited
        // the same hole.
        #[cfg(feature = "gpu-driver")]
        event_for_stamp.set_recorded_on(stream.raw());
        // Surface the upload on the user `stream`'s op log for callers
        // that introspect the queue. In cuda mode `record_op` is a
        // no-op so this collapses to nothing.
        stream.record_op(StreamOp::UploadAsync {
            bytes: std::mem::size_of_val(host),
        });
        let last_write = new_last_write_slot();
        *last_write.lock().unwrap_or_else(|p| p.into_inner()) = Some(event);
        Ok(Self {
            inner,
            ctx: ctx.clone(),
            last_write,
            _host_uploads: Vec::new(),
        })
    }

    /// Copy `len()` elements back into `dst` (must be at least
    /// `self.len()` long).
    ///
    /// AUDIT 2026-05-29 (H10b fix): waits on the buffer's own
    /// `last_write` event (not the context-wide `e_k`) so the D→H copy
    /// is ordered behind THIS buffer's producing kernel / upload, even
    /// when concurrent pipelines launch on other buffers.
    /// Overwrite this buffer in place from `host`, keeping the device
    /// pointer.
    ///
    /// [`DeviceBuffer::from_host`] allocates. This does not, and that
    /// is the whole point: a captured CUDA graph bakes each argument
    /// pointer into its nodes, so the only way to hand a replay new
    /// input is to write through the pointer the graph already holds.
    /// Reallocating would leave the graph pointing at freed memory.
    ///
    /// Synchronous. The bytes are on the device when this returns, so
    /// `host` may be reused immediately and a replay submitted
    /// afterwards observes them. Because the host blocks, no event
    /// bookkeeping is needed to order a later kernel behind this
    /// write -- the write already happened.
    ///
    /// `host.len()` must equal [`DeviceBuffer::len`]. A short slice
    /// would leave the buffer half-updated, which is a wrong answer
    /// rather than a failure.
    pub fn copy_from_host(&self, host: &[T]) -> Result<()> {
        let _ = Self::ASSERT_DEVICE_REPR;
        self.inner.copy_from_host(host)
    }

    pub fn to_host(&self, dst: &mut [T]) -> Result<()> {
        // H10c: bind the context to this thread before driving CUDA.
        self.inner.bind_to_thread()?;
        // H10b: hold the buffer's last_write `Arc<Event>` for the whole
        // call so the raw CUevent handle handed to the backend stays
        // valid; pass its raw handle as the D→H wait dependency.
        let last_write = self.last_write_event();
        let wait = last_write.as_ref().map(|ev| ev.cu_event_raw());
        self.inner.to_host(dst, wait)
    }

    /// Copy `len()` elements back into `dst` ordered against `stream`.
    ///
    /// Mirrors [`DeviceBuffer::to_host`] but submits the D→H copy
    /// against an explicit [`Stream`] (Phase 2), recorded as a
    /// [`StreamOp::DownloadAsync`] on `stream`.
    ///
    /// AUDIT 2026-05-29 (H10b fix): waits on the buffer's OWN
    /// `last_write` event (recorded on the stream its producing kernel
    /// / upload actually ran on) before issuing the D→H copy, then
    /// submits a genuinely-async `cuMemcpyDtoHAsync` on `stream`. The
    /// previous code waited on the context-wide singleton `e_k`, which
    /// is clobbered by every launch on any buffer, so the copy could be
    /// released before its own producing kernel retired and read stale
    /// device memory. It also called the host-blocking synchronous
    /// `to_host`, which defeated the async contract.
    ///
    /// Current safety contract: this safe wrapper downloads into owned
    /// staging memory, synchronizes `stream`, then copies into `dst`.
    /// Use [`DeviceBuffer::to_host_async_unchecked`] for borrowed-host
    /// non-blocking DMA.
    pub fn to_host_async(&self, dst: &mut [T], stream: &Stream) -> Result<()> {
        if dst.len() != self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async length mismatch: dst.len()={}, slice.len()={}",
                dst.len(),
                self.len()
            )));
        }
        let mut staging = vec![<T as bytemuck::Zeroable>::zeroed(); dst.len()];
        // SAFETY: `staging` is owned by this function and remains alive
        // until after the stream synchronize below. If synchronization
        // fails, leak the staging buffer rather than invalidating a
        // destination that the driver might still own.
        if let Err(err) = unsafe { self.to_host_async_unchecked(staging.as_mut_slice(), stream) } {
            if let Err(sync_err) = stream.synchronize() {
                std::mem::forget(staging);
                return Err(DeviceError::Memcpy(format!(
                    "to_host_async failed ({err}); cleanup stream synchronize failed \
                     ({sync_err}); leaked host staging to keep any queued DMA valid"
                )));
            }
            return Err(err);
        }
        if let Err(sync_err) = stream.synchronize() {
            std::mem::forget(staging);
            return Err(sync_err);
        }
        dst.copy_from_slice(&staging);
        Ok(())
    }

    /// Async download of `len()` elements on `stream` staged through a
    /// reusable buffer from `pool`.
    ///
    /// Keeps synchronous [`DeviceBuffer::to_host`] untouched while letting
    /// async pageable downloads DMA into cached page-locked staging without a
    /// fresh host allocation on every transfer.
    pub fn to_host_async_pooled(
        &self,
        dst: &mut [T],
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<()> {
        if dst.len() != self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async_pooled length mismatch: dst.len()={}, slice.len()={}",
                dst.len(),
                self.len()
            )));
        }
        if dst.is_empty() {
            // SAFETY: empty slice transfers zero bytes; no host address is written.
            return unsafe { self.to_host_async_unchecked(dst, stream) };
        }
        let bytes = std::mem::size_of_val(dst);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..dst.len()];
        // SAFETY: `lease` remains at a stable address until
        // `stream.synchronize()` returns (or is leaked if sync fails).
        if let Err(err) = unsafe { self.to_host_async_unchecked(staging_slice, stream) } {
            if let Err(sync_err) = stream.synchronize() {
                std::mem::forget(lease);
                return Err(DeviceError::Memcpy(format!(
                    "to_host_async_pooled failed ({err}); cleanup synchronize failed ({sync_err}); leaked staging lease"
                )));
            }
            pool.release(lease);
            return Err(err);
        }
        if let Err(sync_err) = stream.synchronize() {
            std::mem::forget(lease);
            return Err(sync_err);
        }
        dst.copy_from_slice(staging_slice);
        pool.release(lease);
        Ok(())
    }

    /// Borrowed-destination async download variant.
    ///
    /// Unlike [`DeviceBuffer::to_host_async`], this function returns
    /// without synchronizing `stream` and writes directly into `dst`.
    ///
    /// # Safety
    ///
    /// `dst` must remain allocated at the same address and unread by the
    /// CPU until `stream.synchronize()` (or an equivalent event wait
    /// known to observe this download's completion) has returned. This
    /// requirement holds even if this function returns an error after
    /// submitting work to the stream.
    pub unsafe fn to_host_async_unchecked(&self, dst: &mut [T], stream: &Stream) -> Result<()> {
        // H10c: bind the context to this thread before driving CUDA.
        self.inner.bind_to_thread()?;
        let bytes = std::mem::size_of_val(dst);
        if bytes == 0 {
            return Ok(());
        }
        let d2h_done = std::sync::Arc::new(Event::new(&self.ctx)?);
        let last_write = self
            .last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let wait = last_write.as_ref().map(|ev| ev.cu_event_raw());
        // Submit the wait + async D→H on the USER stream.
        self.inner.to_host_async_raw(dst, stream.raw(), wait)?;
        stream.record_op(StreamOp::DownloadAsync { bytes });
        if let Err(err) = stream.record_event(&d2h_done) {
            let _ = stream.synchronize();
            return Err(err);
        }
        let sid = stream.stream_id();
        self.inner
            .add_retire_fence(Some(sid), Some(std::sync::Arc::clone(&d2h_done)));
        Ok(())
    }

    /// Async device->host copy of a SUB-RANGE: `dst.len()` elements
    /// starting at element `offset` of this buffer.
    ///
    /// This is what makes a chunked writeback possible. A whole-buffer
    /// download cannot overlap with anything, because it can only be
    /// issued once the entire kernel has finished; splitting the launch
    /// into chunks and giving each chunk its own slice-sized copy lets
    /// chunk N's DMA run while chunk N+1's kernel is still executing.
    ///
    /// # Safety
    ///
    /// Same contract as [`to_host_async_unchecked`](Self::to_host_async_unchecked):
    /// `dst` must stay allocated at the same address and unread by the CPU
    /// until a synchronize or event wait has observed this download. For a
    /// real overlap `dst` should be page-locked (see [`PinnedHostBuffer`]) —
    /// an async copy into ordinary pageable memory is staged by the driver
    /// and does not overlap.
    pub unsafe fn to_host_async_range_unchecked(
        &self,
        dst: &mut [T],
        offset: usize,
        stream: &Stream,
    ) -> Result<()> {
        self.inner.bind_to_thread()?;
        let bytes = std::mem::size_of_val(dst);
        if bytes == 0 {
            return Ok(());
        }
        let d2h_done = std::sync::Arc::new(Event::new(&self.ctx)?);
        let last_write = self
            .last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let wait = last_write.as_ref().map(|ev| ev.cu_event_raw());
        self.inner
            .to_host_async_range_raw(dst, offset, stream.raw(), wait)?;
        stream.record_op(StreamOp::DownloadAsync { bytes });
        if let Err(err) = stream.record_event(&d2h_done) {
            let _ = stream.synchronize();
            return Err(err);
        }
        let sid = stream.stream_id();
        self.inner
            .add_retire_fence(Some(sid), Some(std::sync::Arc::clone(&d2h_done)));
        Ok(())
    }

    /// Async download of a sub-range (`dst.len()` elements starting at
    /// `offset`) staged through `pool`.
    pub fn to_host_async_range_pooled(
        &self,
        dst: &mut [T],
        offset: usize,
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<()> {
        let end = offset.checked_add(dst.len()).ok_or_else(|| {
            DeviceError::Memcpy("to_host_async_range_pooled: offset + len overflows".into())
        })?;
        if end > self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async_range_pooled out of bounds: offset={offset} len={} buffer={}",
                dst.len(),
                self.len()
            )));
        }
        if dst.is_empty() {
            // SAFETY: empty slice transfers zero bytes; no host address is written.
            return unsafe { self.to_host_async_range_unchecked(dst, offset, stream) };
        }
        let bytes = std::mem::size_of_val(dst);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..dst.len()];
        // SAFETY: `lease` remains at a stable address until
        // `stream.synchronize()` returns (or is leaked if sync fails).
        let copy_res = unsafe { self.to_host_async_range_unchecked(staging_slice, offset, stream) };
        if let Err(err) = copy_res {
            if let Err(sync_err) = stream.synchronize() {
                std::mem::forget(lease);
                return Err(DeviceError::Memcpy(format!(
                    "to_host_async_range_pooled failed ({err}); cleanup synchronize failed ({sync_err}); leaked staging lease"
                )));
            }
            pool.release(lease);
            return Err(err);
        }
        if let Err(sync_err) = stream.synchronize() {
            std::mem::forget(lease);
            return Err(sync_err);
        }
        dst.copy_from_slice(staging_slice);
        pool.release(lease);
        Ok(())
    }

    /// Snapshot the buffer's current `last_write` event, if any.
    ///
    /// Returns a clone of the `Arc<Event>` so the caller can keep the
    /// underlying `CUevent` alive across FFI calls (the raw handle is
    /// only valid while at least one `Arc<Event>` clone lives).
    fn last_write_event(&self) -> Option<std::sync::Arc<Event>> {
        self.last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .cloned()
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(not(feature = "gpu-driver"))]
impl<T: DeviceElem> DeviceBuffer<T> {
    /// Allocate `len` elements on the device, contents undefined.
    pub fn uninit(ctx: &DeviceContext, len: usize) -> Result<Self> {
        backend::DeviceBufferInner::uninit(&ctx.0, len).map(|inner| Self {
            inner,
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate `len` elements, zero-initialised.
    ///
    /// The zeroing is asynchronous, so the buffer comes back carrying a
    /// `last_write` marker for it — exactly as an uploaded buffer does.
    /// Without that marker a following `launch_on_stream` had nothing to
    /// wait on and the memset could land AFTER the kernel's stores; see
    /// `record_alloc_event` in the cuda backend for the measurement.
    pub fn zeros(ctx: &DeviceContext, len: usize) -> Result<Self> {
        let inner = backend::DeviceBufferInner::zeros(&ctx.0, len)?;
        Ok(Self {
            inner,
            last_write: alloc_last_write_slot(ctx)?,
            _host_uploads: Vec::new(),
        })
    }

    /// Allocate and upload from `host` in one shot.
    pub fn from_host(ctx: &DeviceContext, host: &[T]) -> Result<Self> {
        backend::DeviceBufferInner::from_host(&ctx.0, host).map(|inner| Self {
            inner,
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Stub-mode counterpart of [`DeviceBuffer::from_shared_host_unchecked`].
    ///
    /// # Safety
    ///
    /// Stub mode submits no real DMA or GPU work; always returns `NoDriver`.
    pub unsafe fn from_shared_host_unchecked(
        ctx: &DeviceContext,
        host: &[T],
        mapped_dev_ptr: Option<u64>,
        keep_alive: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Self> {
        // SAFETY: stub returns Err(NoDriver) immediately.
        let inner = unsafe {
            backend::DeviceBufferInner::from_shared_host_unchecked(
                &ctx.0,
                host,
                mapped_dev_ptr,
                keep_alive,
            )?
        };
        Ok(Self {
            inner,
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        })
    }

    /// Stub-mode counterpart of [`DeviceBuffer::new_shared_zeroed`].
    pub fn new_shared_zeroed(ctx: &DeviceContext, len: usize) -> Result<Self> {
        Self::zeros(ctx, len)
    }

    /// Stub-mode counterpart of [`DeviceBuffer::is_shared_host_mapped`].
    pub fn is_shared_host_mapped(&self) -> bool {
        false
    }

    /// Stub-mode variant of [`DeviceBuffer::uninit_read_mostly`].
    pub fn uninit_read_mostly(ctx: &DeviceContext, len: usize) -> Result<Self> {
        Self::uninit(ctx, len)
    }

    /// Stub-mode variant of [`DeviceBuffer::from_host_read_mostly`].
    pub fn from_host_read_mostly(ctx: &DeviceContext, host: &[T]) -> Result<Self> {
        Self::from_host(ctx, host)
    }

    /// Allocate and upload from `host` ordered against `stream`.
    ///
    /// Records the H→D copy as a [`StreamOp::UploadAsync`] on `stream`.
    ///
    /// CONTRACT (AUDIT 2026-05-24, HIGH correctness): the host slice
    /// `host` must outlive `stream`'s next synchronization point at
    /// which this upload (and any kernel that consumes the resulting
    /// buffer) completes — i.e. `stream.synchronize()` after the
    /// upload. Concretely: the buffer carries a `last_write` event
    /// recorded on `stream` right after the upload; `host` must remain
    /// valid until that event has fired, which `stream.synchronize()`
    /// guarantees. (In the cuda backend the H→D copy is currently a
    /// synchronous `htod_sync_copy`, so the slice is borrowed only for
    /// the duration of this call — the broader contract is what
    /// downstream async refactors must keep honouring.)
    ///
    /// AUDIT 2026-05-24 (HIGH correctness): also records a synthetic
    /// "upload complete" event on `stream` and stashes it in the
    /// buffer's `last_write` slot. The stub op log surfaces the event
    /// id so the integration tests can assert that a subsequent
    /// `launch_on_stream` waits on this very event before launching.
    /// In stub mode the underlying allocation returns
    /// `Err(DeviceError::NoDriver)` so the event-record and op
    /// bookkeeping are performed *before* the allocation attempt; the
    /// op log thus faithfully reflects the submitted work even when
    /// the no-driver allocation immediately errors.
    pub fn from_host_async(ctx: &DeviceContext, host: &[T], stream: &Stream) -> Result<Self> {
        // SAFETY: stub mode never submits DMA to a real driver, so the
        // borrowed-host lifetime contract is vacuous here.
        unsafe { Self::from_host_async_unchecked(ctx, host, stream) }
    }

    /// Stub-mode counterpart of [`DeviceBuffer::from_host_async_pooled`].
    ///
    /// Acquires and returns a staging lease from `pool` so callers and tests
    /// can exercise pool hit/miss accounting without a GPU driver.
    pub fn from_host_async_pooled(
        ctx: &DeviceContext,
        host: &[T],
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<Self> {
        if host.is_empty() {
            // SAFETY: stub mode submits no real DMA; empty slice reads no bytes.
            return unsafe { Self::from_host_async_unchecked(ctx, host, stream) };
        }
        let bytes = std::mem::size_of_val(host);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..host.len()];
        staging_slice.copy_from_slice(host);
        // SAFETY: stub mode submits no real DMA; `lease` is released after
        // stream completion or cleanup synchronization.
        let res = unsafe { Self::from_host_async_unchecked(ctx, staging_slice, stream) };
        match res {
            Ok(buffer) => {
                if let Some(ev) = buffer
                    .last_write
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .as_ref()
                    .cloned()
                {
                    pool.release_deferred(lease, stream_id, move || matches!(ev.query(), Ok(true)));
                } else {
                    pool.release(lease);
                }
                Ok(buffer)
            }
            Err(err) => {
                let _ = stream.synchronize();
                pool.release(lease);
                Err(err)
            }
        }
    }

    /// Stub-mode counterpart of the borrowed-host async upload API.
    ///
    /// # Safety
    ///
    /// In real cuda builds the host slice must outlive the queued DMA;
    /// in stub mode no DMA is submitted.
    pub unsafe fn from_host_async_unchecked(
        ctx: &DeviceContext,
        host: &[T],
        stream: &Stream,
    ) -> Result<Self> {
        // Allocate the last_write event up front. `Event::new` in stub
        // mode never fails (it allocates a Mutex + atomic id) so this
        // is allowed to succeed even on the no-driver path.
        let event = std::sync::Arc::new(Event::new(ctx)?);
        stream.record_event(&event)?;
        stream.record_op(StreamOp::UploadAsync {
            bytes: std::mem::size_of_val(host),
        });
        let inner = backend::DeviceBufferInner::from_host(&ctx.0, host)?;
        let last_write = new_last_write_slot();
        *last_write.lock().unwrap_or_else(|p| p.into_inner()) = Some(event);
        Ok(Self {
            inner,
            last_write,
            _host_uploads: Vec::new(),
        })
    }

    /// Overwrite this buffer in place from `host`, keeping the device
    /// pointer.
    ///
    /// [`DeviceBuffer::from_host`] allocates. This does not, and that
    /// is the whole point: a captured CUDA graph bakes each argument
    /// pointer into its nodes, so the only way to hand a replay new
    /// input is to write through the pointer the graph already holds.
    /// Reallocating would leave the graph pointing at freed memory.
    ///
    /// Synchronous. The bytes are on the device when this returns, so
    /// `host` may be reused immediately and a replay submitted
    /// afterwards observes them. Because the host blocks, no event
    /// bookkeeping is needed to order a later kernel behind this
    /// write -- the write already happened.
    ///
    /// `host.len()` must equal [`DeviceBuffer::len`]. A short slice
    /// would leave the buffer half-updated, which is a wrong answer
    /// rather than a failure.
    pub fn copy_from_host(&self, host: &[T]) -> Result<()> {
        self.inner.copy_from_host(host)
    }

    /// Copy `len()` elements back into `dst` (must be at least
    /// `self.len()` long).
    pub fn to_host(&self, dst: &mut [T]) -> Result<()> {
        self.inner.to_host(dst)
    }

    /// Copy `len()` elements back into `dst` ordered against `stream`.
    ///
    /// Mirrors [`DeviceBuffer::to_host`] but records the D→H copy as a
    /// [`StreamOp::DownloadAsync`] on `stream`.
    ///
    /// AUDIT 2026-05-24 (HIGH correctness): waits on the buffer's
    /// `last_write` event (recorded by `from_host_async` or the
    /// most recent `launch_on_stream`) before issuing the D→H copy.
    /// The op log thus shows `EventWait { event_id: <last_write> }`
    /// immediately before `DownloadAsync`.
    pub fn to_host_async(&self, dst: &mut [T], stream: &Stream) -> Result<()> {
        // SAFETY: stub mode never submits DMA to a real driver, so the
        // borrowed-destination lifetime contract is vacuous here.
        unsafe { self.to_host_async_unchecked(dst, stream) }
    }

    /// Stub-mode counterpart of [`DeviceBuffer::to_host_async_pooled`].
    pub fn to_host_async_pooled(
        &self,
        dst: &mut [T],
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<()> {
        if dst.len() != self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async_pooled length mismatch: dst.len()={}, slice.len()={}",
                dst.len(),
                self.len()
            )));
        }
        if dst.is_empty() {
            // SAFETY: stub mode submits no real DMA; empty slice writes no bytes.
            return unsafe { self.to_host_async_unchecked(dst, stream) };
        }
        let bytes = std::mem::size_of_val(dst);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..dst.len()];
        // SAFETY: stub mode submits no real DMA; `lease` is released after
        // synchronizing below.
        let res = unsafe { self.to_host_async_unchecked(staging_slice, stream) };
        let _ = stream.synchronize();
        if res.is_ok() {
            dst.copy_from_slice(staging_slice);
        }
        pool.release(lease);
        res
    }

    /// Stub-mode counterpart of the borrowed-destination async
    /// download API.
    ///
    /// # Safety
    ///
    /// In real cuda builds the destination slice must outlive the
    /// queued DMA; in stub mode no DMA is submitted.
    pub unsafe fn to_host_async_unchecked(&self, dst: &mut [T], stream: &Stream) -> Result<()> {
        // Wait on last_write BEFORE the download.
        if let Some(ev) = self
            .last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .cloned()
        {
            stream.wait_event(&ev)?;
        }
        stream.record_op(StreamOp::DownloadAsync {
            bytes: std::mem::size_of_val(dst),
        });
        self.inner.to_host(dst)
    }

    /// Stub-mode counterpart of the chunked-writeback download.
    ///
    /// # Safety
    ///
    /// In real cuda builds the destination slice must outlive the queued
    /// DMA; in stub mode no DMA is submitted.
    pub unsafe fn to_host_async_range_unchecked(
        &self,
        dst: &mut [T],
        offset: usize,
        stream: &Stream,
    ) -> Result<()> {
        let end = offset.checked_add(dst.len()).ok_or_else(|| {
            DeviceError::Memcpy("to_host_async_range: offset + len overflows".into())
        })?;
        if end > self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async_range out of bounds: offset={offset} len={} buffer={}",
                dst.len(),
                self.len()
            )));
        }
        if let Some(ev) = self
            .last_write
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .cloned()
        {
            stream.wait_event(&ev)?;
        }
        stream.record_op(StreamOp::DownloadAsync {
            bytes: std::mem::size_of_val(dst),
        });
        self.inner.to_host_range(dst, offset)    }

    /// Stub-mode counterpart of [`DeviceBuffer::to_host_async_range_pooled`].
    pub fn to_host_async_range_pooled(
        &self,
        dst: &mut [T],
        offset: usize,
        stream: &Stream,
        pool: &pinned_pool::PinnedHostPool,
    ) -> Result<()> {
        let end = offset.checked_add(dst.len()).ok_or_else(|| {
            DeviceError::Memcpy("to_host_async_range_pooled: offset + len overflows".into())
        })?;
        if end > self.len() {
            return Err(DeviceError::Memcpy(format!(
                "to_host_async_range_pooled out of bounds: offset={offset} len={} buffer={}",
                dst.len(),
                self.len()
            )));
        }
        if dst.is_empty() {
            // SAFETY: stub mode submits no real DMA; empty slice writes no bytes.
            return unsafe { self.to_host_async_range_unchecked(dst, offset, stream) };
        }
        let bytes = std::mem::size_of_val(dst);
        let stream_id = stream.stream_id();
        let mut lease = pool.acquire(bytes, stream_id)?;
        let staging_slice = &mut lease.as_typed_mut_slice::<T>()?[..dst.len()];
        // SAFETY: stub mode submits no real DMA; `lease` is released after
        // synchronizing below.
        let res = unsafe { self.to_host_async_range_unchecked(staging_slice, offset, stream) };
        let _ = stream.synchronize();
        if res.is_ok() {
            dst.copy_from_slice(staging_slice);
        }
        pool.release(lease);
        res
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(all(test, not(feature = "gpu-driver")))]
impl<T: DeviceElem> DeviceBuffer<T> {
    /// Stub-only test constructor: build a `DeviceBuffer<T>` without
    /// going through the driver. Mirrors the `for_test` constructors on
    /// `DeviceContext` / `DeviceModule`; needed so the in-crate
    /// stub-mode event-ordering test can stand up a buffer that
    /// `from_host_async` would otherwise refuse to allocate (the stub
    /// backend's `from_host` returns `Err(NoDriver)`).
    ///
    /// The returned buffer has a fresh empty `last_write` slot, so it
    /// behaves like a buffer that has had no prior writes recorded.
    pub(crate) fn for_test() -> Self {
        Self {
            inner: backend::DeviceBufferInner {
                _phantom: std::marker::PhantomData,
            },
            last_write: new_last_write_slot(),
            _host_uploads: Vec::new(),
        }
    }
}

// ── Backend selection ────────────────────────────────────────────────

/// The contract every backend satisfies. See `backend_api.rs` for what
/// is on it, what is deliberately off it, and the drift it already
/// caught between the cudarc and stub backends.
pub(crate) mod backend_api;

// Two real backends and a stub. `cuda` selects cudarc; `cuda-oxide`
// selects NVlabs' `cuda-core` (the host runtime cuda-oxide is built on);
// neither selects the no-driver stub. Both real backends define the same
// module surface, so exactly one may be compiled in.
// Exactly one of the three, checked pairwise. An "at most one" test is
// what this needs to be -- a count would be neater to write and would
// not name the pair that actually collided.
#[cfg(all(feature = "cuda", feature = "cuda-oxide"))]
compile_error!(
    "features `cuda` and `cuda-oxide` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "cuda", feature = "hip"))]
compile_error!(
    "features `cuda` and `hip` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "cuda-oxide", feature = "hip"))]
compile_error!(
    "features `cuda-oxide` and `hip` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);

#[cfg(all(feature = "cuda", feature = "opencl"))]
compile_error!(
    "features `cuda` and `opencl` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "cuda-oxide", feature = "opencl"))]
compile_error!(
    "features `cuda-oxide` and `opencl` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "hip", feature = "opencl"))]
compile_error!(
    "features `hip` and `opencl` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);

#[cfg(all(feature = "cuda", feature = "vulkan"))]
compile_error!(
    "features `cuda` and `vulkan` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "cuda-oxide", feature = "vulkan"))]
compile_error!(
    "features `cuda-oxide` and `vulkan` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "hip", feature = "vulkan"))]
compile_error!(
    "features `hip` and `vulkan` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);
#[cfg(all(feature = "opencl", feature = "vulkan"))]
compile_error!(
    "features `opencl` and `vulkan` are mutually exclusive: both provide the `backend` module. Pick one driver backend."
);

// And the other direction. `gpu-driver` is an internal marker set BY a
// backend feature, never selected directly -- but nothing said so, and
// `--features gpu-driver` alone compiled the stub with every
// driver-only `cfg` switched on, producing a wall of `E0433`s with no
// hint as to the cause.
#[cfg(all(
    feature = "gpu-driver",
    not(any(
        feature = "cuda",
        feature = "cuda-oxide",
        feature = "hip",
        feature = "opencl",
        feature = "vulkan"
    ))
))]
compile_error!(
    "`gpu-driver` is an internal marker set by `cuda` / `cuda-oxide` / `hip` / `opencl` / `vulkan`; select one of those instead."
);

#[cfg(feature = "cuda")]
mod backend_cuda;
#[cfg(feature = "cuda")]
use backend_cuda as backend;

#[cfg(feature = "cuda-oxide")]
mod backend_oxide;
#[cfg(feature = "cuda-oxide")]
use backend_oxide as backend;

#[cfg(feature = "hip")]
mod backend_hip;
#[cfg(feature = "hip")]
use backend_hip as backend;

#[cfg(feature = "opencl")]
mod backend_opencl;
#[cfg(feature = "opencl")]
use backend_opencl as backend;

#[cfg(feature = "vulkan")]
mod backend_vulkan;
#[cfg(feature = "vulkan")]
use backend_vulkan as backend;

#[cfg(not(feature = "gpu-driver"))]
mod backend_stub;
#[cfg(not(feature = "gpu-driver"))]
use backend_stub as backend;

/// The twelve thin driver operations `stream.rs` and `event.rs` call,
/// forwarded to whichever backend is compiled in.
///
/// # What this replaces, and why it had to
///
/// Until 2026-09-21 each backend carried its own `pub(crate) mod drv`
/// with these twelve functions, and a `drvsys` alias here pointed at
/// whichever vendor's `sys` module was selected. The comment on that
/// alias gave the reason it worked: "These are the SAME driver types in
/// both cases" — true while both backends were CUDA, and the whole of
/// its justification.
///
/// A HIP backend has no `CUstream`. So the handles became associated
/// types on [`backend_api::DriverApi`], the twelve functions became
/// trait methods a backend cannot silently get wrong, and the two
/// copies of `drv` collapsed into this one generic forwarding module.
/// Call sites did not move: they still say `drv::event_create()`.
///
/// Gated on `gpu-driver` rather than on a specific backend because the
/// stub has no driver to talk to — `stream.rs` and `event.rs` already
/// gate every one of these calls the same way.
#[cfg(feature = "gpu-driver")]
pub(crate) mod drv {
    use crate::backend_api::DriverApi;
    use crate::Result;

    /// The compiled-in backend, as the type that carries the contract.
    type B = crate::backend::Backend;

    pub(crate) type DeviceHandle = <B as DriverApi>::DeviceHandle;
    pub(crate) type StreamHandle = <B as DriverApi>::StreamHandle;
    pub(crate) type RawStream = <B as DriverApi>::RawStream;
    pub(crate) type RawEvent = <B as DriverApi>::RawEvent;

    pub(crate) fn device_bind(device: &DeviceHandle) -> Result<()> {
        B::device_bind(device)
    }

    pub(crate) fn fork_default_stream(device: &DeviceHandle) -> Result<StreamHandle> {
        B::fork_default_stream(device)
    }

    pub(crate) fn stream_raw(stream: &StreamHandle) -> RawStream {
        B::stream_raw(stream)
    }

    pub(crate) fn stream_token(stream: RawStream) -> usize {
        B::stream_token(stream)
    }

    pub(crate) fn event_create() -> Result<RawEvent> {
        B::event_create()
    }

    /// # Safety
    /// `event` and `stream` must be live and share the bound context.
    pub(crate) unsafe fn event_record(event: RawEvent, stream: RawStream) -> Result<()> {
        // SAFETY: forwarded verbatim. This function is itself
        // `unsafe` with the identical precondition, so the caller
        // has already discharged it; nothing is weakened in between.
        unsafe { B::event_record(event, stream) }
    }

    /// # Safety
    /// `event` must be live and its context bound.
    pub(crate) unsafe fn event_query(event: RawEvent) -> Result<bool> {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition.
        unsafe { B::event_query(event) }
    }

    /// # Safety
    /// `event` must be live and its context bound.
    pub(crate) unsafe fn event_synchronize(event: RawEvent) -> Result<()> {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition.
        unsafe { B::event_synchronize(event) }
    }

    /// # Safety
    /// `event` must be uniquely owned here and its context bound.
    pub(crate) unsafe fn event_destroy(event: RawEvent) {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition.
        unsafe { B::event_destroy(event) }
    }

    /// # Safety
    /// Both handles must be live and share the bound context.
    pub(crate) unsafe fn stream_wait_event(stream: RawStream, event: RawEvent) -> Result<()> {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition.
        unsafe { B::stream_wait_event(stream, event) }
    }

    /// # Safety
    /// `stream` must be live and its context bound.
    pub(crate) unsafe fn stream_synchronize(stream: RawStream) -> Result<()> {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition.
        unsafe { B::stream_synchronize(stream) }
    }

    /// # Safety
    /// `stream` must be live in the bound context.
    pub(crate) unsafe fn launch_host_func(
        stream: RawStream,
        f: Box<dyn FnOnce() + Send>,
    ) -> Result<()> {
        // SAFETY: forwarded verbatim from an `unsafe fn` carrying the
        // identical precondition. Ownership of `f` passes straight
        // through to the backend, which is where the exactly-once
        // and reclaim-on-failure rules are stated and discharged.
        unsafe { B::launch_host_func(stream, f) }
    }
}

// `graph.rs` is cudarc-only (all 26 of its cfgs key on `feature =
// "cuda"` exactly) and reaches the vendor's raw graph types directly,
// so it keeps a vendor path rather than going through `drv`. That is
// the last one; see `backend_api`'s running count.
#[cfg(feature = "cuda")]
pub(crate) use cudarc::driver::sys as drvsys;

pub mod allocator;
pub mod critical;
pub mod event;
#[cfg(test)]
pub(crate) mod fault_mock;
pub mod graph;
pub mod launch;
pub mod pinned_pool;
pub mod stream;
pub mod vmm;

// We need a trivial Pod-trait shim because cudarc requires
// `bytemuck::Pod` for safe transfer. Re-export so callers don't have
// to add bytemuck themselves.
pub use bytemuck;
pub use event::Event;
pub use stream::{Stream, StreamOp};

#[cfg(all(test, not(feature = "gpu-driver")))]
mod stub_tests;

#[cfg(test)]
mod kernel_image_tests;
